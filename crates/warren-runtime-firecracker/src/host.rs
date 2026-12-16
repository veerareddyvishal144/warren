//! Privileged host operations: root and tool checks, the `warren-fc0` bridge with
//! forwarding and NAT, tap devices, per-tap anti-spoofing and per-guest egress
//! rules. Everything shells out to `ip` and `iptables`, which is what the
//! kernel netlink API looks like from a daemon that must also run unprivileged
//! for development.
//!
//! Guest isolation: every tap is a *isolated* bridge port, so frames are only
//! forwarded between a tap and the bridge itself, never tap to tap, and guests
//! cannot reach each other. Every tap also carries two `raw PREROUTING` drops
//! ([`antispoof_rules`]) that pin the packets arriving through it to the
//! guest's own address and MAC, and the host's neighbour entry for the guest
//! is static ([`neigh_pin`]), so a root user inside a guest can neither claim
//! another address to slip past its egress rule or impersonate a neighbour
//! toward the broker, nor ARP-poison the host. Forwarded traffic from the guest
//! subnet to the link-local range (the cloud metadata service) is dropped
//! always, and to the RFC1918 ranges unless `Config::allow_private_egress`;
//! new connections from the guest subnet to the host's own addresses are
//! dropped in `INPUT` under the same flag (traffic to a local address never
//! traverses `FORWARD`). The rules are checked with `-C` before they are
//! inserted; the subnet-wide ones are left in place on shutdown, the per-tap
//! ones go with the tap.

use std::{
    net::Ipv4Addr,
    path::{Path, PathBuf},
    process::Output,
};

use warren_core::{Error, Result};

use crate::net::{BRIDGE, HOST_IP, PREFIX_LEN, SUBNET};

/// The effective uid, from the `Uid:` line of `/proc/self/status` (real,
/// effective, saved, filesystem) with the owner of `/proc/self` as fallback.
pub fn effective_uid() -> u32 {
    let from_status = std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|text| {
            let line = text.lines().find(|l| l.starts_with("Uid:"))?;
            line.split_ascii_whitespace().nth(2)?.parse::<u32>().ok()
        });
    from_status.unwrap_or_else(|| {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata("/proc/self")
            .map(|m| m.uid())
            .unwrap_or(u32::MAX)
    })
}

/// Effective uid 0.
pub fn is_root() -> bool {
    effective_uid() == 0
}

/// A clear error when a privileged step is attempted without root.
pub fn require_root(action: &str) -> Result<()> {
    if is_root() {
        Ok(())
    } else {
        Err(Error::not_supported(format!(
            "the firecracker runtime needs root to {action} (running as uid {})",
            effective_uid()
        )))
    }
}

/// Directories searched after `PATH`; the sbin ones are missing from many user
/// shells but hold `mkfs.ext4`, `debugfs`, `ip` and `iptables`.
const EXTRA_DIRS: [&str; 6] = [
    "/usr/local/sbin",
    "/usr/sbin",
    "/sbin",
    "/usr/local/bin",
    "/usr/bin",
    "/bin",
];

/// Locate an executable on `PATH` or in the usual system directories.
pub fn find_tool(name: &str) -> Option<PathBuf> {
    let from_path = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
        .unwrap_or_default();
    from_path
        .iter()
        .map(|d| d.join(name))
        .chain(EXTRA_DIRS.iter().map(|d| Path::new(d).join(name)))
        .find(|candidate| is_executable(candidate))
}

/// Locate a tool or fail with a message naming it.
pub fn tool(name: &str) -> Result<PathBuf> {
    find_tool(name)
        .ok_or_else(|| Error::not_supported(format!("{name} is not installed or not on PATH")))
}

/// A regular file with any execute bit set.
pub fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

/// `String::from_utf8_lossy` without the trailing newline.
pub fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim_end().to_string()
}

/// Run a command to completion and capture its output; a non-zero exit is an
/// internal error carrying the command line and stderr.
pub async fn run(program: &Path, args: &[&str]) -> Result<Output> {
    let out = tokio::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .map_err(|e| Error::internal(format!("{}: {e}", program.display())))?;
    if out.status.success() {
        Ok(out)
    } else {
        Err(Error::internal(format!(
            "{} {} failed ({}): {}",
            program.display(),
            args.join(" "),
            out.status,
            lossy(&out.stderr)
        )))
    }
}

/// Run a command and report whether it succeeded; only a failure to launch it
/// is an error. Used for `iptables -C` style existence checks.
pub async fn succeeds(program: &Path, args: &[&str]) -> Result<bool> {
    let status = tokio::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await
        .map_err(|e| Error::internal(format!("{}: {e}", program.display())))?;
    Ok(status.success())
}

/// True when a network interface of that name exists.
pub fn link_exists(name: &str) -> bool {
    Path::new("/sys/class/net").join(name).exists()
}

/// Link-local range, which holds the cloud metadata service (169.254.169.254).
pub const LINK_LOCAL: &str = "169.254.0.0/16";
/// RFC1918 ranges guests may not reach unless `Config::allow_private_egress`.
pub const PRIVATE_RANGES: [&str; 3] = ["10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16"];

/// `ip link set dev <tap> type bridge_slave isolated on`: the arguments that make
/// a tap an isolated bridge port (no tap-to-tap forwarding).
pub fn tap_isolate_args(tap: &str) -> [&str; 8] {
    [
        "link",
        "set",
        "dev",
        tap,
        "type",
        "bridge_slave",
        "isolated",
        "on",
    ]
}

/// The egress policy rules for the guest subnet (chain first, no operation
/// flag). Link-local is always dropped in `FORWARD`; with private egress
/// disallowed the RFC1918 ranges join it and new connections to each host
/// address are dropped in `INPUT`.
pub fn egress_policy_rules(
    allow_private_egress: bool,
    host_addrs: &[Ipv4Addr],
) -> Vec<Vec<String>> {
    let forward_drop = |dest: &str| -> Vec<String> {
        [
            "FORWARD", "-i", BRIDGE, "-s", SUBNET, "-d", dest, "-j", "DROP",
        ]
        .map(String::from)
        .to_vec()
    };
    let mut rules = vec![forward_drop(LINK_LOCAL)];
    if allow_private_egress {
        return rules;
    }
    rules.extend(PRIVATE_RANGES.iter().map(|r| forward_drop(r)));
    for addr in host_addrs {
        let dest = format!("{addr}/32");
        rules.push(
            [
                "INPUT",
                "-i",
                BRIDGE,
                "-s",
                SUBNET,
                "-d",
                &dest,
                "-m",
                "conntrack",
                "--ctstate",
                "NEW",
                "-j",
                "DROP",
            ]
            .map(String::from)
            .to_vec(),
        );
    }
    rules
}

/// The rule letting guests reach the daemon's egress broker on the bridge
/// address: new TCP connections from the guest subnet to `HOST_IP:port` are
/// accepted in `INPUT`. Inserted after [`egress_policy_rules`], so `-I`
/// places it ahead of the host-address drops. Forwarding stays as
/// [`set_egress`] left it: `deny-all` and `allowlist` guests reach the host
/// and nothing beyond it.
pub fn broker_accept_rule(port: u16) -> Vec<String> {
    let dest = format!("{HOST_IP}/32");
    let port = port.to_string();
    [
        "INPUT",
        "-i",
        BRIDGE,
        "-s",
        SUBNET,
        "-d",
        &dest,
        "-p",
        "tcp",
        "--dport",
        &port,
        "-m",
        "conntrack",
        "--ctstate",
        "NEW",
        "-j",
        "ACCEPT",
    ]
    .map(String::from)
    .to_vec()
}

/// Addresses from the JSON of `ip -j -4 addr`: every `inet` address whose scope
/// is not `host`, deduplicated, loopback excluded.
pub fn parse_ip_addr_json(text: &str) -> Vec<Ipv4Addr> {
    let Ok(serde_json::Value::Array(links)) = serde_json::from_str::<serde_json::Value>(text)
    else {
        return Vec::new();
    };
    let mut out: Vec<Ipv4Addr> = Vec::new();
    for info in links
        .iter()
        .filter_map(|l| l.get("addr_info")?.as_array())
        .flatten()
    {
        if info.get("family").and_then(|f| f.as_str()) != Some("inet")
            || info.get("scope").and_then(|s| s.as_str()) == Some("host")
        {
            continue;
        }
        if let Some(addr) = info
            .get("local")
            .and_then(|l| l.as_str())
            .and_then(|l| l.parse::<Ipv4Addr>().ok())
            && !addr.is_loopback()
            && !out.contains(&addr)
        {
            out.push(addr);
        }
    }
    out
}

/// The host's non-loopback IPv4 addresses, via `ip -j -4 addr`.
pub async fn host_addresses(ip: &Path) -> Result<Vec<Ipv4Addr>> {
    let out = run(ip, &["-j", "-4", "addr"]).await?;
    Ok(parse_ip_addr_json(&String::from_utf8_lossy(&out.stdout)))
}

/// Bring the guest network up: the bridge with the host address, IPv4
/// forwarding, MASQUERADE for the subnet, FORWARD accepts for the bridge
/// (Docker sets the FORWARD policy to DROP), above them the egress policy
/// drops of [`egress_policy_rules`] and, with a broker port, the
/// [`broker_accept_rule`] above those. Idempotent; needs root.
pub async fn ensure_network(allow_private_egress: bool, broker_port: Option<u16>) -> Result<()> {
    require_root("configure the guest network")?;
    let ip = tool("ip")?;
    let iptables = tool("iptables")?;

    if !link_exists(BRIDGE) {
        tracing::info!(bridge = BRIDGE, "creating bridge");
        run(&ip, &["link", "add", BRIDGE, "type", "bridge"]).await?;
    }
    let cidr = format!("{HOST_IP}/{PREFIX_LEN}");
    let addrs = run(&ip, &["-4", "-o", "addr", "show", "dev", BRIDGE]).await?;
    if !lossy(&addrs.stdout).contains(&cidr) {
        run(&ip, &["addr", "add", &cidr, "dev", BRIDGE]).await?;
    }
    run(&ip, &["link", "set", BRIDGE, "up"]).await?;

    let forward = Path::new("/proc/sys/net/ipv4/ip_forward");
    if std::fs::read_to_string(forward)
        .map(|v| v.trim() != "1")
        .unwrap_or(true)
    {
        std::fs::write(forward, "1\n")
            .map_err(|e| Error::internal(format!("enable ip_forward: {e}")))?;
    }

    let nat = ["-t", "nat", "POSTROUTING", "-s", SUBNET, "-j", "MASQUERADE"];
    ensure_rule(&iptables, &nat).await?;
    ensure_rule(&iptables, &["FORWARD", "-i", BRIDGE, "-j", "ACCEPT"]).await?;
    ensure_rule(&iptables, &["FORWARD", "-o", BRIDGE, "-j", "ACCEPT"]).await?;
    // Inserted after the accepts, so `-I` places them ahead.
    let host_addrs = host_addresses(&ip).await?;
    if host_addrs.is_empty() && !allow_private_egress {
        tracing::warn!("no host addresses found; guests are not kept from reaching the host");
    }
    for rule in egress_policy_rules(allow_private_egress, &host_addrs) {
        let parts: Vec<&str> = rule.iter().map(String::as_str).collect();
        ensure_rule(&iptables, &parts).await?;
    }
    if let Some(port) = broker_port {
        let rule = broker_accept_rule(port);
        let parts: Vec<&str> = rule.iter().map(String::as_str).collect();
        ensure_rule(&iptables, &parts).await?;
    }
    Ok(())
}

/// `iptables -C <rule>` then `-I` when missing. `rule` starts with optional
/// `-t <table>` followed by the chain and the match.
async fn ensure_rule(iptables: &Path, rule: &[&str]) -> Result<()> {
    if !succeeds(iptables, &with_op(rule, "-C")).await? {
        run(iptables, &with_op(rule, "-I")).await?;
    }
    Ok(())
}

/// Delete a rule if present.
async fn remove_rule(iptables: &Path, rule: &[&str]) -> Result<()> {
    if succeeds(iptables, &with_op(rule, "-C")).await? {
        run(iptables, &with_op(rule, "-D")).await?;
    }
    Ok(())
}

/// Insert the operation flag before the chain name (after any `-t <table>`).
fn with_op<'a>(rule: &[&'a str], op: &'a str) -> Vec<&'a str> {
    let mut out = Vec::with_capacity(rule.len() + 1);
    let mut i = 0;
    if rule.first() == Some(&"-t") && rule.len() >= 2 {
        out.extend_from_slice(&rule[..2]);
        i = 2;
    }
    out.push(op);
    out.extend_from_slice(&rule[i..]);
    out
}

/// `ip tuntap add <tap> mode tap [user <uid> group <gid>]`: a tap owned by
/// `owner` may be attached to by a process with that uid without
/// `CAP_NET_ADMIN`, which is how a jailed Firecracker opens it.
pub fn tap_add_args(tap: &str, owner: Option<(u32, u32)>) -> Vec<String> {
    let mut args: Vec<String> = ["tuntap", "add", tap, "mode", "tap"]
        .map(String::from)
        .to_vec();
    if let Some((uid, gid)) = owner {
        args.extend([
            "user".into(),
            uid.to_string(),
            "group".into(),
            gid.to_string(),
        ]);
    }
    args
}

/// Create a tap device attached to the bridge; an existing one is recreated so
/// a stale device from a crashed VM never lingers. With `owner` (uid, gid)
/// the device belongs to that user, for a VM that runs unprivileged inside
/// the jailer. Needs root.
pub async fn tap_create_owned(name: &str, owner: Option<(u32, u32)>) -> Result<()> {
    require_root("create tap devices")?;
    let ip = tool("ip")?;
    if link_exists(name) {
        run(&ip, &["link", "del", name]).await?;
    }
    let add = tap_add_args(name, owner);
    let add: Vec<&str> = add.iter().map(String::as_str).collect();
    run(&ip, &add).await?;
    run(&ip, &["link", "set", name, "master", BRIDGE, "up"]).await?;
    // Isolated port: the kernel never forwards frames between two isolated
    // ports, so guests cannot reach each other even on the same bridge.
    run(&ip, &tap_isolate_args(name)).await?;
    if !tap_is_isolated(name).await? {
        let _ = run(&ip, &["link", "del", name]).await;
        return Err(Error::internal(format!(
            "tap {name} did not become an isolated bridge port; guests could reach each other"
        )));
    }
    Ok(())
}

/// True when the bridge port `name` is isolated (from `ip -d -j link show`).
pub async fn tap_is_isolated(name: &str) -> Result<bool> {
    let ip = tool("ip")?;
    let out = run(&ip, &["-d", "-j", "link", "show", "dev", name]).await?;
    let text = String::from_utf8_lossy(&out.stdout);
    let parsed: serde_json::Value = serde_json::from_str(&text)
        .map_err(|e| Error::internal(format!("ip -d -j link show {name}: {e}")))?;
    Ok(parsed
        .as_array()
        .and_then(|a| a.first())
        .and_then(|l| l.get("linkinfo")?.get("info_slave_data")?.get("isolated"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false))
}

/// Delete a tap device if it exists. Needs root only when there is one.
pub async fn tap_delete(name: &str) -> Result<()> {
    if !link_exists(name) {
        return Ok(());
    }
    require_root("delete tap devices")?;
    let ip = tool("ip")?;
    run(&ip, &["link", "del", name]).await?;
    Ok(())
}

fn egress_block_rule(guest: &str) -> [&str; 7] {
    ["FORWARD", "-i", BRIDGE, "-s", guest, "-j", "DROP"]
}

/// Block or allow forwarding from one guest; `deny-all` and `allowlist`
/// instances get a DROP rule ahead of the bridge accept (the broker on the
/// host is reached through `INPUT`, which this does not touch). Needs root.
pub async fn set_egress(guest: Ipv4Addr, allow: bool) -> Result<()> {
    require_root("change guest egress rules")?;
    let iptables = tool("iptables")?;
    let guest = guest.to_string();
    let rule = egress_block_rule(&guest);
    if allow {
        remove_rule(&iptables, &rule).await
    } else {
        ensure_rule(&iptables, &rule).await
    }
}

/// The anti-spoofing rules for one tap (table selector and chain first, no
/// operation flag): in the `raw` table's `PREROUTING` chain, drop every packet
/// that entered through `tap` with a source address other than `ip`, and every
/// one with a source MAC other than `mac`.
///
/// Why `raw PREROUTING`: the guest's `agent` user has passwordless sudo, so a
/// guest can give its interface any address it likes, and [`set_egress`]
/// matches on the source address alone. `PREROUTING` is the one hook every
/// packet from the tap crosses, whether it is then forwarded to the internet
/// (`FORWARD`, where the egress drop and the MASQUERADE for the subnet live)
/// or delivered to the host (`INPUT`, where the broker identifies instances
/// by source address), so one pair of rules covers both; `raw` runs before
/// conntrack, so a spoofed packet never even opens a connection entry.
///
/// Why `physdev`: the tap is a port of the bridge, and by the time iptables
/// sees the packet `-i` names the bridge (`warren-fc0`), the same for every
/// guest; `-m physdev --physdev-in <tap>` names the port the frame came in
/// on. The `xt_physdev` match needs the `br_netfilter` module (it also makes
/// bridged frames traverse iptables at all, `bridge-nf-call-iptables`), which
/// every Docker host has loaded and which the image export already relies on.
pub fn antispoof_rules(tap: &str, ip: &str, mac: &str) -> Vec<Vec<String>> {
    let prefix = [
        "-t",
        "raw",
        "PREROUTING",
        "-m",
        "physdev",
        "--physdev-in",
        tap,
    ];
    let by_ip = prefix
        .iter()
        .copied()
        .chain(["!", "-s", ip, "-j", "DROP"])
        .map(String::from)
        .collect();
    let by_mac = prefix
        .iter()
        .copied()
        .chain(["-m", "mac", "!", "--mac-source", mac, "-j", "DROP"])
        .map(String::from)
        .collect();
    vec![by_ip, by_mac]
}

/// Insert (`on`) or remove the [`antispoof_rules`] for `tap`, so only packets
/// from `ip` with source MAC `mac` get past it. Applies to every guest
/// whatever its network mode; idempotent like [`set_egress`]. Needs root.
pub async fn tap_antispoof(tap: &str, ip: Ipv4Addr, mac: &str, on: bool) -> Result<()> {
    require_root("change guest anti-spoofing rules")?;
    let iptables = tool("iptables")?;
    let ip = ip.to_string();
    for rule in antispoof_rules(tap, &ip, mac) {
        let parts: Vec<&str> = rule.iter().map(String::as_str).collect();
        if on {
            ensure_rule(&iptables, &parts).await.map_err(|e| {
                Error::internal(format!(
                    "{}; the anti-spoofing rules need the physdev match, which needs the \
                     br_netfilter kernel module (modprobe br_netfilter)",
                    e.cause().unwrap_or(&e.message)
                ))
            })?;
        } else {
            remove_rule(&iptables, &parts).await?;
        }
    }
    Ok(())
}

/// `ip neigh replace <ip> lladdr <mac> dev warren-fc0 nud permanent`: the
/// arguments that pin the host's neighbour entry for a guest.
pub fn neigh_pin_args<'a>(ip: &'a str, mac: &'a str) -> [&'a str; 9] {
    [
        "neigh",
        "replace",
        ip,
        "lladdr",
        mac,
        "dev",
        BRIDGE,
        "nud",
        "permanent",
    ]
}

/// Give the host a static neighbour entry for `ip` at `mac` on the bridge,
/// so no guest can ARP-poison the host's view of another guest (the
/// [`antispoof_rules`] see IPv4 packets, not ARP). Replaces any entry the
/// kernel learned; idempotent. Needs root.
pub async fn neigh_pin(ip: Ipv4Addr, mac: &str) -> Result<()> {
    require_root("pin guest neighbour entries")?;
    let ip_tool = tool("ip")?;
    let addr = ip.to_string();
    run(&ip_tool, &neigh_pin_args(&addr, mac)).await?;
    Ok(())
}

/// Forget the neighbour entry of [`neigh_pin`] (`ip neigh del <ip> dev
/// warren-fc0`); an entry that is already gone is not an error. Needs root.
pub async fn neigh_unpin(ip: Ipv4Addr) -> Result<()> {
    require_root("remove guest neighbour entries")?;
    let ip_tool = tool("ip")?;
    let addr = ip.to_string();
    let _ = succeeds(&ip_tool, &["neigh", "del", &addr, "dev", BRIDGE]).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn broker_rule_accepts_the_host_port_from_the_subnet() {
        assert_eq!(
            broker_accept_rule(7349),
            [
                "INPUT",
                "-i",
                "warren-fc0",
                "-s",
                "172.30.0.0/24",
                "-d",
                "172.30.0.1/32",
                "-p",
                "tcp",
                "--dport",
                "7349",
                "-m",
                "conntrack",
                "--ctstate",
                "NEW",
                "-j",
                "ACCEPT"
            ]
        );
    }

    #[test]
    fn op_goes_after_table_selector() {
        assert_eq!(
            with_op(&["FORWARD", "-i", "x", "-j", "ACCEPT"], "-C"),
            vec!["-C", "FORWARD", "-i", "x", "-j", "ACCEPT"]
        );
        assert_eq!(
            with_op(
                &[
                    "-t",
                    "nat",
                    "POSTROUTING",
                    "-s",
                    "10.0.0.0/8",
                    "-j",
                    "MASQUERADE"
                ],
                "-I"
            ),
            vec![
                "-t",
                "nat",
                "-I",
                "POSTROUTING",
                "-s",
                "10.0.0.0/8",
                "-j",
                "MASQUERADE"
            ]
        );
    }

    #[test]
    fn tap_isolation_command_is_composed() {
        assert_eq!(
            tap_isolate_args("tap-ab12cd34").join(" "),
            "link set dev tap-ab12cd34 type bridge_slave isolated on"
        );
    }

    #[test]
    fn tap_creation_names_the_jail_owner_when_given() {
        assert_eq!(
            tap_add_args("tap-ab12cd34", None).join(" "),
            "tuntap add tap-ab12cd34 mode tap"
        );
        assert_eq!(
            tap_add_args("tap-ab12cd34", Some((61000, 61000))).join(" "),
            "tuntap add tap-ab12cd34 mode tap user 61000 group 61000"
        );
    }

    #[test]
    fn antispoof_rules_pin_the_tap_to_its_address_and_mac() {
        let rules = antispoof_rules("tap-ab12cd34", "172.30.0.2", "06:00:ac:1e:00:02");
        assert_eq!(rules.len(), 2);
        assert_eq!(
            rules[0],
            [
                "-t",
                "raw",
                "PREROUTING",
                "-m",
                "physdev",
                "--physdev-in",
                "tap-ab12cd34",
                "!",
                "-s",
                "172.30.0.2",
                "-j",
                "DROP"
            ]
        );
        assert_eq!(
            rules[1],
            [
                "-t",
                "raw",
                "PREROUTING",
                "-m",
                "physdev",
                "--physdev-in",
                "tap-ab12cd34",
                "-m",
                "mac",
                "!",
                "--mac-source",
                "06:00:ac:1e:00:02",
                "-j",
                "DROP"
            ]
        );
        // The operation flag lands after the table selector, before the chain.
        for rule in &rules {
            let parts: Vec<&str> = rule.iter().map(String::as_str).collect();
            assert_eq!(
                with_op(&parts, "-I")[..4],
                ["-t", "raw", "-I", "PREROUTING"]
            );
            assert_eq!(
                with_op(&parts, "-D")[..4],
                ["-t", "raw", "-D", "PREROUTING"]
            );
        }
        assert_eq!(
            neigh_pin_args("172.30.0.2", "06:00:ac:1e:00:02").join(" "),
            "neigh replace 172.30.0.2 lladdr 06:00:ac:1e:00:02 dev warren-fc0 nud permanent"
        );
    }

    #[test]
    fn egress_policy_covers_metadata_private_ranges_and_host() {
        let host = [Ipv4Addr::new(10, 0, 0, 13), Ipv4Addr::new(172, 30, 0, 1)];
        let rules = egress_policy_rules(false, &host);
        assert_eq!(rules.len(), 1 + PRIVATE_RANGES.len() + host.len());
        assert_eq!(
            rules[0].join(" "),
            "FORWARD -i warren-fc0 -s 172.30.0.0/24 -d 169.254.0.0/16 -j DROP"
        );
        for (rule, range) in rules[1..].iter().zip(PRIVATE_RANGES) {
            assert_eq!(
                rule.join(" "),
                format!("FORWARD -i warren-fc0 -s 172.30.0.0/24 -d {range} -j DROP")
            );
        }
        assert_eq!(
            rules[1 + PRIVATE_RANGES.len()].join(" "),
            "INPUT -i warren-fc0 -s 172.30.0.0/24 -d 10.0.0.13/32 -m conntrack --ctstate NEW -j DROP"
        );
        // `-C`/`-I` go in front of the chain name.
        let parts: Vec<&str> = rules[0].iter().map(String::as_str).collect();
        assert_eq!(with_op(&parts, "-C")[..2], ["-C", "FORWARD"]);
        // Private egress allowed: only the metadata range is dropped.
        let open = egress_policy_rules(true, &host);
        assert_eq!(open.len(), 1);
        assert!(open[0].contains(&LINK_LOCAL.to_string()));
    }

    #[test]
    fn parses_ip_addr_json() {
        let json = r#"[
          {"ifname":"lo","addr_info":[{"family":"inet","local":"127.0.0.1","scope":"host"}]},
          {"ifname":"eth0","addr_info":[
             {"family":"inet","local":"10.0.0.13","scope":"global"},
             {"family":"inet6","local":"fe80::1","scope":"link"}]},
          {"ifname":"warren-fc0","addr_info":[{"family":"inet","local":"172.30.0.1","scope":"global"},
                                              {"family":"inet","local":"172.30.0.1","scope":"global"}]}
        ]"#;
        assert_eq!(
            parse_ip_addr_json(json),
            vec![Ipv4Addr::new(10, 0, 0, 13), Ipv4Addr::new(172, 30, 0, 1)]
        );
        assert!(parse_ip_addr_json("nope").is_empty());
    }

    #[test]
    fn finds_common_tools() {
        assert!(find_tool("sh").is_some());
        assert!(find_tool("definitely-not-a-tool-zzz").is_none());
        assert!(!is_executable(Path::new("/etc/hostname")));
        let err = tool("definitely-not-a-tool-zzz").unwrap_err();
        assert_eq!(err.code, warren_core::errors::CODE_NOT_SUPPORTED);
    }

    #[tokio::test]
    async fn run_reports_failures_with_stderr() {
        let sh = find_tool("sh").unwrap();
        let out = run(&sh, &["-c", "echo hi"]).await.unwrap();
        assert_eq!(lossy(&out.stdout), "hi");
        let err = run(&sh, &["-c", "echo bad >&2; exit 3"]).await.unwrap_err();
        assert!(err.is_internal());
        let cause = err.details.unwrap()["cause"].as_str().unwrap().to_string();
        assert!(
            cause.contains("bad") && cause.contains("exit status: 3"),
            "{cause}"
        );
        assert!(succeeds(&sh, &["-c", "true"]).await.unwrap());
        assert!(!succeeds(&sh, &["-c", "false"]).await.unwrap());
        assert!(run(Path::new("/nonexistent/bin"), &[]).await.is_err());
    }

    #[test]
    #[cfg(target_os = "linux")] // reads /proc/self
    fn effective_uid_matches_the_process_owner() {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(
            effective_uid(),
            std::fs::metadata("/proc/self").unwrap().uid()
        );
    }

    #[test]
    fn root_requirement_is_clear_when_unprivileged() {
        if is_root() {
            require_root("test").unwrap();
        } else {
            let err = require_root("create tap devices").unwrap_err();
            assert_eq!(err.code, warren_core::errors::CODE_NOT_SUPPORTED);
            assert!(err.message.contains("needs root to create tap devices"));
        }
    }

    #[tokio::test]
    async fn network_setup_requires_root_or_works() {
        if !is_root() {
            let err = ensure_network(false, None).await.unwrap_err();
            assert!(err.message.contains("needs root"));
            assert!(tap_create_owned("tap-test0", None).await.is_err());
            // Deleting a tap that does not exist needs no privilege.
            tap_delete("tap-does-not-exist").await.unwrap();
            eprintln!("skipping the live bridge, tap isolation and iptables checks: needs root");
            return;
        }
        ensure_network(false, Some(7349)).await.unwrap();
        ensure_network(false, Some(7349)).await.unwrap();
        assert!(link_exists(BRIDGE));
        let iptables = tool("iptables").unwrap();
        let ip = tool("ip").unwrap();
        let host_addrs = host_addresses(&ip).await.unwrap();
        assert!(!host_addrs.is_empty());
        for rule in egress_policy_rules(false, &host_addrs) {
            let parts: Vec<&str> = rule.iter().map(String::as_str).collect();
            assert!(
                succeeds(&iptables, &with_op(&parts, "-C")).await.unwrap(),
                "rule present: {}",
                rule.join(" ")
            );
        }
        tap_create_owned("tap-wtest0", None).await.unwrap();
        tap_create_owned("tap-wtest0", None).await.unwrap();
        assert!(link_exists("tap-wtest0"));
        assert!(
            tap_is_isolated("tap-wtest0").await.unwrap(),
            "the tap is an isolated bridge port"
        );
        tap_delete("tap-wtest0").await.unwrap();
        assert!(!link_exists("tap-wtest0"));
        let guest = Ipv4Addr::new(172, 30, 0, 253);
        set_egress(guest, false).await.unwrap();
        set_egress(guest, false).await.unwrap();
        set_egress(guest, true).await.unwrap();
        set_egress(guest, true).await.unwrap();
        // Anti-spoofing on a scratch tap: both rules appear once, and are gone
        // after removal, however often either is asked for.
        let mac = crate::net::guest_mac(guest);
        tap_create_owned("tap-wtest1", None).await.unwrap();
        tap_antispoof("tap-wtest1", guest, &mac, true)
            .await
            .unwrap();
        tap_antispoof("tap-wtest1", guest, &mac, true)
            .await
            .unwrap();
        for rule in antispoof_rules("tap-wtest1", &guest.to_string(), &mac) {
            let parts: Vec<&str> = rule.iter().map(String::as_str).collect();
            assert!(
                succeeds(&iptables, &with_op(&parts, "-C")).await.unwrap(),
                "rule present: {}",
                rule.join(" ")
            );
        }
        neigh_pin(guest, &mac).await.unwrap();
        neigh_pin(guest, &mac).await.unwrap();
        let shown = run(&ip, &["neigh", "show", "dev", BRIDGE]).await.unwrap();
        let shown = lossy(&shown.stdout);
        assert!(
            shown.contains(&format!("{guest} lladdr {mac} PERMANENT")),
            "static neighbour entry present: {shown}"
        );
        neigh_unpin(guest).await.unwrap();
        neigh_unpin(guest).await.unwrap();
        tap_antispoof("tap-wtest1", guest, &mac, false)
            .await
            .unwrap();
        tap_antispoof("tap-wtest1", guest, &mac, false)
            .await
            .unwrap();
        for rule in antispoof_rules("tap-wtest1", &guest.to_string(), &mac) {
            let parts: Vec<&str> = rule.iter().map(String::as_str).collect();
            assert!(
                !succeeds(&iptables, &with_op(&parts, "-C")).await.unwrap(),
                "rule removed: {}",
                rule.join(" ")
            );
        }
        tap_delete("tap-wtest1").await.unwrap();
    }
}
