//! `warren t3`: a T3 Code server inside a `warren-t3` instance.
//!
//! The instance is the T3 *environment*: its `t3 serve` (started by the image
//! entrypoint in gateway wrap mode, state under `<mount_path>/.t3`) owns the
//! project, the provider processes (claude/codex/opencode from the image) and
//! the threads. This command binds the current directory to such an instance
//! exactly like `warren run` does (`.warren/instance.json`, sync push),
//! wakes it, and mints a pairing link with `t3 pair` inside the instance.
//! The link's host is rewritten to a Warren signed URL for the T3 port, so
//! the web client pairs through the edge (signed URL -> session cookie ->
//! same-origin WebSocket). For the desktop/mobile apps the supported route is
//! T3 Connect (`warren t3 connect`), which dials outbound from the instance;
//! see docs/t3code.md.

use std::{collections::BTreeMap, path::Path};

use serde_json::{Value, json};
use warren_cli::{
    Failure,
    cli::{RunArgs, T3Cmd, T3ConnectArgs, T3DownArgs, T3PairArgs, T3UpArgs},
    util::shell_quote,
};
use warren_core::{ExecRequest, ExecResult, InstanceType, T3_PORT};

use super::{
    Ctx,
    api::Api,
    runcmd, status_line,
    sync::{self, Binding},
};

/// Exec timeout for `t3 pair`/`t3 status`: the server is already running, so
/// these answer at once; the bound only guards a wedged instance.
const T3_EXEC_TIMEOUT_SEC: u32 = 120;
/// How long `warren t3 up|pair` waits for the T3 server to accept `t3 pair`:
/// the instance reads `running` as soon as the gateway answers on 3737, while
/// the wrapped `t3 serve` may still be booting.
const SERVER_READY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);
/// Poll interval while the T3 server starts.
const SERVER_READY_POLL: std::time::Duration = std::time::Duration::from_secs(2);
/// Exec timeout for `t3 connect`: a headless sign-in can wait on the user.
const T3_CONNECT_TIMEOUT_SEC: u32 = 600;
/// Lifetime of the signed URL wrapped around a pairing link.
const SIGNED_URL_TTL_SEC: u32 = 3600;
/// The template `warren t3 up` creates instances from unless `--template` says otherwise.
const DEFAULT_TEMPLATE: &str = "warren-t3";

/// `warren t3 <up|pair|status|connect|down>`.
pub async fn run(ctx: &Ctx, cmd: T3Cmd) -> Result<i32, Failure> {
    match cmd {
        T3Cmd::Up(args) => up(ctx, &args).await,
        T3Cmd::Pair(args) => pair(ctx, &args).await,
        T3Cmd::Status => status(ctx).await,
        T3Cmd::Connect(args) => connect(ctx, &args).await,
        T3Cmd::Down(args) => down(ctx, &args).await,
    }
}

async fn up(ctx: &Ctx, args: &T3UpArgs) -> Result<i32, Failure> {
    let template = effective_template(args.template.as_deref());
    validate_kind(args.kind, &template)?;
    let cwd = current_dir()?;
    let api = ctx.api()?;
    let run_args = up_run_args(args, &template, &sync::dir_name(&cwd));
    let (binding, inst) = runcmd::bind(&api, &cwd, &run_args).await?;
    let inst = runcmd::ensure_running(&api, &binding.id, inst).await?;
    ensure_t3_instance(&api, &binding.id, &inst).await?;
    if !args.no_sync {
        let report = sync::push(
            &api,
            &binding.id,
            &cwd,
            &binding.remote_root,
            &sync::excludes(&[]),
        )
        .await?;
        eprintln!(
            "warren: pushed {} files to {}:{}",
            report.files.len(),
            binding.id,
            binding.remote_root
        );
    }
    emit_pairing(ctx, &api, &binding, &inst, args.port, &args.pair_ttl).await
}

async fn pair(ctx: &Ctx, args: &T3PairArgs) -> Result<i32, Failure> {
    let cwd = current_dir()?;
    let binding = bound(&cwd)?;
    let api = ctx.api()?;
    let inst = api.get_instance(&binding.id).await?;
    let inst = runcmd::ensure_running(&api, &binding.id, inst).await?;
    ensure_t3_instance(&api, &binding.id, &inst).await?;
    emit_pairing(ctx, &api, &binding, &inst, args.port, &args.pair_ttl).await
}

async fn status(ctx: &Ctx) -> Result<i32, Failure> {
    let cwd = current_dir()?;
    let binding = bound(&cwd)?;
    let api = ctx.api()?;
    let inst = api.get_instance(&binding.id).await?;
    let base = base_dir(&inst);
    let (t3, t3_error) = match exec_t3(
        &api,
        &binding.id,
        &base,
        &status_command(&base),
        T3_EXEC_TIMEOUT_SEC,
    )
    .await
    {
        Ok(result) => {
            let parsed: Value = serde_json::from_str(result.stdout.trim())
                .unwrap_or_else(|_| json!({ "raw": result.stdout.trim() }));
            (Some(parsed), None)
        }
        Err(e) => (None, Some(e.render(false).trim().to_string())),
    };
    let v = json!({
        "instance_id": binding.id,
        "status": runcmd::str_field(&inst, "status"),
        "template": runcmd::str_field(&inst, "template_name"),
        "url": runcmd::str_field(&inst, "url"),
        "remote_root": binding.remote_root,
        "t3": t3,
        "t3_error": t3_error,
    });
    ctx.emit(&v, || {
        let mut s = format!(
            "instance {}\nstatus {}\ntemplate {}\nurl {}\nremote root {}\n",
            binding.id,
            runcmd::str_field(&inst, "status"),
            empty_dash(runcmd::str_field(&inst, "template_name")),
            runcmd::str_field(&inst, "url"),
            binding.remote_root,
        );
        match &v["t3"] {
            Value::Null => {
                s.push_str(&format!(
                    "t3 status: {}\n",
                    v["t3_error"].as_str().unwrap_or("unavailable")
                ));
            }
            t3 => {
                s.push_str("t3 status:\n");
                s.push_str(&serde_json::to_string_pretty(t3).unwrap_or_default());
                s.push('\n');
            }
        }
        s
    })
}

async fn connect(ctx: &Ctx, args: &T3ConnectArgs) -> Result<i32, Failure> {
    let cwd = current_dir()?;
    let binding = bound(&cwd)?;
    let api = ctx.api()?;
    let inst = api.get_instance(&binding.id).await?;
    let inst = runcmd::ensure_running(&api, &binding.id, inst).await?;
    let base = base_dir(&inst);
    let command = connect_command(&base, args.for_email.as_deref());
    let result = exec_t3(&api, &binding.id, &base, &command, T3_CONNECT_TIMEOUT_SEC).await?;
    let output = result.stdout.trim().to_string();
    let mut restarted = false;
    if args.restart {
        api.restart_instance(&binding.id).await?;
        let inst = api.get_instance(&binding.id).await?;
        runcmd::ensure_running(&api, &binding.id, inst).await?;
        restarted = true;
    }
    let v = json!({
        "instance_id": binding.id,
        "for": args.for_email,
        "restarted": restarted,
        "output": output,
    });
    ctx.emit(&v, || {
        let mut s = String::new();
        if !output.is_empty() {
            s.push_str(&output);
            s.push('\n');
        }
        if restarted {
            s.push_str(&format!(
                "instance {} restarted; pair a device with 'warren t3 pair'\n",
                binding.id
            ));
        } else {
            s.push_str(&format!(
                "restart the instance so the T3 server picks T3 Connect up: \
                 'warren instances restart {}' (or re-run with --restart)\n",
                binding.id
            ));
        }
        s
    })
}

async fn down(ctx: &Ctx, args: &T3DownArgs) -> Result<i32, Failure> {
    let cwd = current_dir()?;
    let binding = bound(&cwd)?;
    let api = ctx.api()?;
    if args.delete {
        let mut deleted = false;
        match api.delete_instance(&binding.id).await {
            Ok(_) => deleted = true,
            Err(Failure::Api(e)) if e.status == 404 => {
                eprintln!("warren: instance {} was already gone", binding.id);
            }
            Err(e) => return Err(e),
        }
        Binding::remove(&cwd)?;
        let v = json!({ "id": binding.id, "deleted": deleted, "unbound": true });
        return ctx.emit(&v, || {
            format!(
                "deleted instance {}{}\n",
                binding.id,
                if deleted {
                    " and unbound this directory"
                } else {
                    " (was already gone); unbound this directory"
                }
            )
        });
    }
    let ack = api.sleep_instance(&binding.id).await?;
    ctx.emit(&ack, || status_line(&ack))
}

fn current_dir() -> Result<std::path::PathBuf, Failure> {
    std::env::current_dir().map_err(|e| Failure::local(format!("current directory: {e}")))
}

/// The binding for `cwd`, or a usage error naming the fix.
fn bound(cwd: &Path) -> Result<Binding, Failure> {
    Binding::load(cwd)?.ok_or_else(|| {
        Failure::usage("this directory is not bound to an instance (no .warren/instance.json); run 'warren t3 up' first")
    })
}

/// Refuse to drive an instance that is not a T3 one (a `.warren` binding can
/// point at any instance, e.g. one `warren run` made): the `t3` CLI must be
/// on PATH inside, else every later step would fail obscurely.
async fn ensure_t3_instance(api: &Api, id: &str, inst: &Value) -> Result<(), Failure> {
    let template = empty_dash(runcmd::str_field(inst, "template_name"));
    let req = ExecRequest {
        command: "command -v t3".to_string(),
        timeout_seconds: T3_EXEC_TIMEOUT_SEC,
        ..Default::default()
    };
    let result = api.exec(id, &req).await?;
    if result.exit_code != 0 {
        return Err(Failure::usage(format!(
            "instance {id} (template {template}) is bound to this directory but has no t3 CLI; \
             it is not a T3 Code instance. Run 'warren t3 up --new' to create one, or \
             'warren run --unbind' first"
        )));
    }
    Ok(())
}

/// Mint a pairing link inside the instance and emit it (human or `--json`),
/// retrying while the wrapped T3 server is still starting.
async fn emit_pairing(
    ctx: &Ctx,
    api: &Api,
    binding: &Binding,
    inst: &Value,
    port_flag: Option<u16>,
    ttl: &str,
) -> Result<i32, Failure> {
    let base = base_dir(inst);
    let command = pair_command(&base, ttl);
    let deadline = std::time::Instant::now() + SERVER_READY_TIMEOUT;
    let result = loop {
        match exec_t3(api, &binding.id, &base, &command, T3_EXEC_TIMEOUT_SEC).await {
            Ok(result) => break result,
            Err(e) if std::time::Instant::now() < deadline => {
                eprintln!("warren: the T3 server is not answering yet, retrying: {e}");
                tokio::time::sleep(SERVER_READY_POLL).await;
            }
            Err(e) => return Err(e),
        }
    };
    let info = parse_pair_output(&result.stdout).ok_or_else(|| {
        Failure::local(format!(
            "could not find a pairing URL in `t3 pair` output from instance {}:\n{}",
            binding.id,
            result.stdout.trim()
        ))
    })?;
    let port = t3_port(port_flag, inst);
    let signed = api
        .signed_url(&binding.id, Some(port), Some(SIGNED_URL_TTL_SEC))
        .await?;
    let signed_url = runcmd::str_field(&signed, "url");
    let web_url = if signed_url.is_empty() {
        info.pairing_url.clone()
    } else {
        rewrite_pairing_url(signed_url, &info.pairing_url)
    };
    let v = json!({
        "instance_id": binding.id,
        "remote_root": binding.remote_root,
        "port": port,
        "pairing_url": web_url,
        "expires": info.expires,
        "local_pairing_url": info.pairing_url,
    });
    ctx.emit(&v, || {
        let mut s = format!(
            "T3 Code in instance {} ({}), project at {}\n",
            binding.id,
            empty_dash(runcmd::str_field(inst, "template_name")),
            binding.remote_root,
        );
        s.push_str(&format!(
            "Pairing URL (web): {}\n",
            v["pairing_url"].as_str().unwrap_or_default()
        ));
        if let Some(expires) = info.expires.as_deref() {
            s.push_str(&format!("Expires: {expires}\n"));
        }
        if port != t3_port(None, inst) {
            s.push_str(&format!(
                "Note: --port {port} was signed, but this template runs T3 on {} unless its image moved it.\n",
                t3_port(None, inst)
            ));
        }
        s.push_str("The web link goes through Warren (signed URL, then the T3 pairing token).\n");
        s.push_str("For the desktop/mobile apps, link this environment to your T3 account with 'warren t3 connect' (direct app pairing through the edge is not supported).\n");
        s.push_str(&format!(
            "Add the project in T3 Code: {}\n",
            binding.remote_root
        ));
        s
    })
}

/// Run one `t3 ...` command inside the instance as the home owner, with
/// `T3CODE_HOME` pointing at the persistent state directory. A non-zero exit
/// becomes a local failure carrying the command's own output.
async fn exec_t3(
    api: &Api,
    id: &str,
    base_dir: &str,
    command: &str,
    timeout_seconds: u32,
) -> Result<ExecResult, Failure> {
    let req = ExecRequest {
        command: command.to_string(),
        timeout_seconds,
        env: BTreeMap::from([("T3CODE_HOME".to_string(), base_dir.to_string())]),
        ..Default::default()
    };
    let result = api.exec(id, &req).await?;
    if result.exit_code != 0 {
        let mut detail = result.stderr.trim().to_string();
        if detail.is_empty() {
            detail = result.stdout.trim().to_string();
        }
        return Err(Failure::local(format!(
            "`{command}` in instance {id} exited {}: {detail}",
            result.exit_code
        )));
    }
    Ok(result)
}

// ----- planning (pure) -------------------------------------------------------------

fn empty_dash(s: &str) -> &str {
    if s.is_empty() { "-" } else { s }
}

fn effective_template(template: Option<&str>) -> String {
    template
        .map(str::to_string)
        .unwrap_or_else(|| DEFAULT_TEMPLATE.to_string())
}

/// The instance types `warren t3 up` may ask for. `warren-t3` itself is
/// `default`-only (its server starts from the Docker entrypoint, which
/// Firecracker init mode does not run for system images) and there is no
/// macOS variant; a custom template takes responsibility for its own entrypoint.
fn validate_kind(kind: Option<InstanceType>, template: &str) -> Result<(), Failure> {
    // `warren-t3@1` is still the built-in template: compare without the pin.
    let name = template.split('@').next().unwrap_or(template);
    match kind {
        Some(InstanceType::Mac) => Err(Failure::usage(
            "--type mac is not supported by `warren t3` yet: there is no macOS warren-t3 template (install t3 in a warren-macos instance by hand; see docs/t3code.md)",
        )),
        Some(InstanceType::Vm) if name == DEFAULT_TEMPLATE => Err(Failure::usage(
            "--type vm is not supported by warren-t3 yet: its T3 server starts from the Docker entrypoint, which Firecracker init mode does not run for system images; use --type default",
        )),
        _ => Ok(()),
    }
}

/// The `RunArgs` that makes [`super::runcmd::bind`] create (or reuse) the
/// instance `warren t3 up` wants: same binding file, same naming, `t3:` prefix.
fn up_run_args(args: &T3UpArgs, template: &str, dir_name: &str) -> RunArgs {
    RunArgs {
        new: args.new,
        kind: args.kind,
        template: Some(template.to_string()),
        name: Some(
            args.name
                .clone()
                .unwrap_or_else(|| format!("t3: {dir_name}")),
        ),
        remote_root: args.remote_root.clone(),
        no_sync: false,
        no_tty: false,
        unbind: false,
        delete: false,
        command: Vec::new(),
    }
}

/// The T3 state directory inside the instance: the template's `T3CODE_HOME`
/// when it sets one (the instance env carries template defaults), else
/// `<mount_path>/.t3` under the persistent home. Falls back to the Linux
/// template's `/home/agent/.t3`.
fn base_dir(inst: &Value) -> String {
    if let Some(home) = inst
        .get("env")
        .and_then(Value::as_object)
        .and_then(|env| env.get("T3CODE_HOME"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|h| !h.is_empty())
    {
        return home.trim_end_matches('/').to_string();
    }
    let mount = runcmd::str_field(inst, "mount_path").trim_end_matches('/');
    if mount.is_empty() {
        "/home/agent/.t3".to_string()
    } else {
        format!("{mount}/.t3")
    }
}

/// The port the pairing link targets: the flag, else the instance's
/// `default_port`, else the well-known T3 port.
fn t3_port(flag: Option<u16>, inst: &Value) -> u16 {
    if let Some(p) = flag {
        return p;
    }
    inst.get("default_port")
        .and_then(Value::as_u64)
        .and_then(|d| u16::try_from(d).ok())
        .filter(|p| *p != 0)
        .unwrap_or(T3_PORT)
}

fn pair_command(base_dir: &str, ttl: &str) -> String {
    format!(
        "t3 pair --base-dir {} --ttl {} --label warren",
        shell_quote(base_dir),
        shell_quote(ttl)
    )
}

fn status_command(base_dir: &str) -> String {
    format!("t3 status --base-dir {} --json", shell_quote(base_dir))
}

fn connect_command(base_dir: &str, for_email: Option<&str>) -> String {
    match for_email {
        Some(email) => format!(
            "t3 connect --base-dir {} --for {} --json",
            shell_quote(base_dir),
            shell_quote(email)
        ),
        None => format!("t3 connect --base-dir {} --json", shell_quote(base_dir)),
    }
}

/// What `t3 pair` printed that matters: the pairing URL (with its `#token`
/// fragment) and the expiry, picked out of the QR code and decoration around
/// them. (`t3` also prints a `t3code://` app link for the un-rewritten URL;
/// it is not used because through the edge the desktop app cannot pair.)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairInfo {
    pub pairing_url: String,
    pub expires: Option<String>,
}

pub fn parse_pair_output(stdout: &str) -> Option<PairInfo> {
    let mut info = PairInfo {
        pairing_url: String::new(),
        expires: None,
    };
    for line in stdout.lines() {
        let line = line.trim();
        if let Some(url) = line.strip_prefix("Pairing URL:") {
            info.pairing_url = url.trim().to_string();
        } else if let Some(when) = line.strip_prefix("Expires:") {
            info.expires = Some(when.trim().to_string());
        }
    }
    if info.pairing_url.is_empty() {
        None
    } else {
        Some(info)
    }
}

/// `pairing_url` (a loopback URL only reachable inside the instance) rebased
/// onto the origin of a Warren signed URL for the T3 port. The signed URL's
/// query (`?warren_token=...`, when present) is kept, merged with any query
/// the pairing URL already has, ahead of its `#token` fragment: the edge
/// verifies the token, sets the session cookie and redirects to the same
/// path, after which the web client pairs same-origin over its WebSocket.
pub fn rewrite_pairing_url(signed_url: &str, pairing_url: &str) -> String {
    let trimmed = signed_url.trim().trim_end_matches('/');
    let Some(scheme_end) = pairing_url.find("://") else {
        return pairing_url.to_string();
    };
    let after_authority = &pairing_url[scheme_end + 3..];
    let Some(slash) = after_authority.find('/') else {
        return trimmed.to_string();
    };
    let suffix = &after_authority[slash..];
    let (path, fragment) = match suffix.split_once('#') {
        Some((p, f)) => (p, Some(f)),
        None => (suffix, None),
    };

    let (signed_base, signed_query) = match trimmed.split_once('?') {
        Some((b, q)) => (b, Some(q.split('#').next().unwrap_or(q))),
        None => (trimmed.split('#').next().unwrap_or(trimmed), None),
    };
    let signed_base = signed_base.trim_end_matches('/');
    let signed_query = signed_query.filter(|q| !q.is_empty());

    let mut out = format!("{signed_base}{path}");
    if let Some(q) = signed_query {
        out.push(if path.contains('?') { '&' } else { '?' });
        out.push_str(q);
    }
    if let Some(f) = fragment {
        out.push('#');
        out.push_str(f);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAIR_OUTPUT: &str = "\
Pairing with warren (http://127.0.0.1:3773).

  █▀▀▀▀▀█ ▀▄▄█  █ █
  █ ███ █  QR junk the parser must skip

Pairing URL: http://127.0.0.1:3773/pair#token=V4Q28M4FRZ44
App link: t3code://pair?pairingUrl=http%3A%2F%2F127.0.0.1%3A3773%2Fpair%23token%3DV4Q28M4FRZ44
Token: V4Q28M4FRZ44
Expires: 2026-12-14T04:06:56.809Z

Note: This URL is only reachable from this machine.
";

    #[test]
    fn parses_t3_pair_output() {
        let info = parse_pair_output(PAIR_OUTPUT).expect("a pairing URL");
        assert_eq!(
            info.pairing_url,
            "http://127.0.0.1:3773/pair#token=V4Q28M4FRZ44"
        );
        assert_eq!(info.expires.as_deref(), Some("2026-12-14T04:06:56.809Z"));
        assert!(parse_pair_output("no pairing here\n").is_none());
        assert!(parse_pair_output("").is_none());
    }

    #[test]
    fn rewrites_the_pairing_host_onto_the_signed_url() {
        // The edge token rides along, ahead of the T3 #token fragment.
        assert_eq!(
            rewrite_pairing_url(
                "http://ab12cd34ef-3773.warren.localhost:7337/?warren_token=signed-token",
                "http://127.0.0.1:3773/pair#token=V4Q28M4FRZ44",
            ),
            "http://ab12cd34ef-3773.warren.localhost:7337/pair?warren_token=signed-token#token=V4Q28M4FRZ44"
        );
        // No token in the signed URL: plain rebase.
        assert_eq!(
            rewrite_pairing_url(
                "http://ab12cd34ef-3773.warren.localhost:7337",
                "http://127.0.0.1:3773/pair#token=V4Q28M4FRZ44",
            ),
            "http://ab12cd34ef-3773.warren.localhost:7337/pair#token=V4Q28M4FRZ44"
        );
        // A pairing URL with its own query merges instead of replacing.
        assert_eq!(
            rewrite_pairing_url(
                "https://ab12cd34ef-3773.example.com/?warren_token=t",
                "http://10.0.0.9:3773/pair?scope=web#token=x",
            ),
            "https://ab12cd34ef-3773.example.com/pair?scope=web&warren_token=t#token=x"
        );
        // Not a URL: returned as given.
        assert_eq!(rewrite_pairing_url("http://h/", "junk"), "junk");
    }

    #[test]
    fn commands_quote_their_arguments() {
        assert_eq!(
            pair_command("/home/agent/.t3", "15m"),
            "t3 pair --base-dir /home/agent/.t3 --ttl 15m --label warren"
        );
        assert_eq!(
            pair_command("/Users/lume/my dir/.t3", "1h"),
            "t3 pair --base-dir '/Users/lume/my dir/.t3' --ttl 1h --label warren"
        );
        assert_eq!(
            status_command("/home/agent/.t3"),
            "t3 status --base-dir /home/agent/.t3 --json"
        );
        assert_eq!(
            connect_command("/home/agent/.t3", Some("you@example.com")),
            "t3 connect --base-dir /home/agent/.t3 --for you@example.com --json"
        );
        assert_eq!(
            connect_command("/home/agent/.t3", None),
            "t3 connect --base-dir /home/agent/.t3 --json"
        );
    }

    #[test]
    fn base_dir_and_port_come_from_the_template() {
        let inst = json!({ "mount_path": "/home/agent", "default_port": 3773 });
        assert_eq!(base_dir(&inst), "/home/agent/.t3");
        // The template's T3CODE_HOME wins over the mount-path guess.
        let moved = json!({
            "mount_path": "/home/agent",
            "env": { "T3CODE_HOME": "/srv/t3-state/" },
        });
        assert_eq!(base_dir(&moved), "/srv/t3-state");
        assert_eq!(t3_port(None, &inst), 3773);
        assert_eq!(t3_port(Some(4000), &inst), 4000);
        let mac = json!({ "mount_path": "/Users/lume/", "default_port": 0 });
        assert_eq!(base_dir(&mac), "/Users/lume/.t3");
        assert_eq!(t3_port(None, &mac), T3_PORT);
        assert_eq!(base_dir(&json!({})), "/home/agent/.t3");
        assert_eq!(t3_port(None, &json!({})), T3_PORT);
    }

    #[test]
    fn kinds_are_validated_against_the_template() {
        assert!(validate_kind(None, "warren-t3").is_ok());
        assert!(validate_kind(Some(InstanceType::Default), "warren-t3").is_ok());
        assert!(validate_kind(Some(InstanceType::Vm), "warren-t3").is_err());
        // A pinned built-in template is still the built-in template.
        assert!(validate_kind(Some(InstanceType::Vm), "warren-t3@1").is_err());
        assert!(validate_kind(Some(InstanceType::Vm), "my-t3-image").is_ok());
        assert!(validate_kind(Some(InstanceType::Mac), "warren-t3").is_err());
        assert!(validate_kind(Some(InstanceType::Mac), "my-t3-image").is_err());
        let e = validate_kind(Some(InstanceType::Vm), "warren-t3").unwrap_err();
        assert_eq!(e.exit_code(), 2);
    }

    #[test]
    fn up_args_build_the_bind_request() {
        let args = T3UpArgs {
            new: false,
            kind: Some(InstanceType::Default),
            template: None,
            name: None,
            remote_root: None,
            no_sync: false,
            port: None,
            pair_ttl: "15m".to_string(),
        };
        let r = up_run_args(&args, "warren-t3", "my-app");
        assert_eq!(r.template.as_deref(), Some("warren-t3"));
        assert_eq!(r.name.as_deref(), Some("t3: my-app"));
        assert_eq!(r.kind, Some(InstanceType::Default));
        assert!(r.command.is_empty() && !r.unbind && !r.delete);
    }
}
