# T3 Code in a Warren instance

Warren can be the sandbox a [T3 Code](https://t3.codes) environment runs in: the `warren-t3` template is a Linux computer (the `warren-claude` image: Claude Code, Codex and OpenCode CLIs) with a headless **T3 Code server** installed and started for you. T3 Code clients (desktop, web, mobile) connect to that server as one environment among yours, but everything the agents do — provider processes, terminals, Git, checkpoints, files — happens inside the instance, on its persistent disk, behind Warren's edge. This is different from `warren connect <agent>`, which registers the Warren MCP server with an agent that keeps running on your host: here the T3 server itself, and therefore the agents it drives, are inside the sandbox.

```
your desktop / browser / phone  (T3 clients)
        │ pairing: web through a Warren signed URL, or T3 Connect
        ▼
warrend edge ──► warren-t3 instance (type default)
                   ├─ warren-gateway :3737   files, exec, health, PTY (the Agent API)
                   ├─ t3 serve       :3773   threads, worktrees, checkpoints, providers
                   ├─ claude/codex/opencode  provider CLIs on PATH for T3
                   └─ /home/agent/.t3        T3 state (persistent home)
```

## Quickstart

Needs a running daemon (`warren up`), Docker on the host, and the template images built from a checkout:

```bash
make images            # warren/base, agent, opencode, claude and t3 (tag dev)
cd ~/my-project
warren t3 up           # create (or wake) the instance, push this directory, print a pairing link
```

`warren t3 up` prints a **Pairing URL (web)** — a Warren signed URL for port 3773 whose path and `#token` fragment are the one `t3 pair` minted inside the instance. Open it in a browser: the edge verifies the signed token, sets the session cookie and redirects to the same path, and the T3 web app then pairs same-origin over its WebSocket. In T3 Code, add the project at the remote root the command prints (`<mount_path>/work/<directory name>`, e.g. `/home/agent/work/my-project` — the directory was pushed there), enable the providers you use under Settings → Providers, and authenticate them (below).

The binding is the same `.warren/instance.json` `warren run` uses, in the current directory; add `.warren/` to your `.gitignore`. Later runs reuse the instance. Edits made inside the instance come back with `warren sync pull` (push/pull are the `warren run` semantics: one tarball, `.gitignore` honoured, `node_modules` & friends stay inside, deletions are not mirrored).

## Commands

| Command | What it does |
|---|---|
| `warren t3 up [--type default] [--template warren-t3] [--name N] [--remote-root PATH] [--new] [--no-sync] [--port N] [--pair-ttl TTL]` | Bind/create and wake the instance, push the directory (unless `--no-sync`), mint a pairing link and print it. `--new` creates a fresh instance even when bound. `--pair-ttl` is passed to `t3 pair --ttl` (default `15m`); `--port` overrides the signed URL's port (default: the instance's `default_port`, else 3773). |
| `warren t3 pair [--port N] [--pair-ttl TTL]` | Mint a fresh pairing link for the bound instance (wakes it). |
| `warren t3 status` | The bound instance plus `t3 status --json` from inside it (service/Connect/LAN state). |
| `warren t3 connect [--for EMAIL] [--restart]` | Authorize T3 Connect inside the instance (see below). With `--restart`, restart the instance afterwards so the server picks it up. |
| `warren t3 down [--delete]` | Sleep the bound instance. `--delete` destroys it and forgets the binding. |

`--json` works as everywhere: `up`/`pair` answer `{instance_id, remote_root, port, pairing_url, app_link, expires, local_pairing_url}`.

## Reaching it from devices

Warren instances publish no ports; everything enters through the edge, which authenticates with the workspace key, a signed URL or the session cookie it sets. T3's own routes assume a reachable host, so:

- **Web client (works through the edge):** the pairing URL above. The signed Warren token (one hour) gets the browser its session cookie; the T3 pairing token in the fragment is single-purpose and short-lived. Re-run `warren t3 pair` for a fresh one. Treat pairing links as passwords until used.
- **Desktop and mobile apps:** use **T3 Connect** — the instance dials outbound to T3's relay, so no inbound route is needed. Run `warren t3 connect` (sign-in link/code printed for any device), or `warren t3 connect --for you@example.com` to ask a signed-in device on your T3 account to add this environment (approve it there; the instance never sees your account sign-in). Then restart the instance (`warren t3 connect --restart` does both): the environment appears in your T3 account like any other machine. This needs normal egress (`allow-all`, the template default); the HTTP-only egress allowlist is not a promised fit for the Connect tunnel.
- **Direct desktop pairing to the edge host is not a supported route.** The desktop app's WebSocket client cannot present Warren's cookie, so a `t3code://pair?...` link whose host is the instance URL will not pair through the edge. The app link `warren t3 up` prints is the pairing URL T3 would hand a reachable host; use the web route or T3 Connect.

Inside T3, this environment is a full environment: threads, worktrees (Git worktrees under the project's remote root), checkpoints, terminals and provider settings all live in the instance, and linked-environment delegation from your other machines can target it like any VPS.

## Providers and credentials

T3 discovers the provider CLIs `warren/claude` installs on PATH (`claude`, `codex`, `opencode` — the same versions warren-claude was built with). Authenticate them **inside** the instance, once; the credentials persist in the home (`~/.claude`, `~/.codex`, `~/.local/share/opencode`):

```bash
warren shell <id> -- 'claude auth login'   # or codex login / opencode auth login
warren shell <id> -- 'command -v claude codex opencode && t3 --version'
```

For API-key providers, prefer the instance `env` at create time for ordinary keys, or a write-only broker secret ([security-model.md](security-model.md)) when the key must stay unreadable inside: broker secrets inject the credential on the way out and never appear in the instance. Either way the workspace key never enters the instance. `T3CODE_HOME` and `T3CODE_PORT` are set by the template (`/home/agent/.t3`, `3773`); `warren t3` also passes `--base-dir` explicitly.

## How the template works

- **Image** (`images/t3/Dockerfile`): `FROM warren/claude`, then the official T3 installer with `T3CODE_VERSION` pinned (default the version the image was verified against; `WARREN_T3CODE_VERSION=latest scripts/build-images.sh t3` moves). The runtime (several hundred MB) installs under `/usr/local/lib/t3code`, outside the home the runtime bind-mounts over `/home/agent`, so it is present on every boot without copying. It makes `warren/t3` the largest built-in image.
- **Entrypoint** (`images/t3/entrypoint.sh`): the gateway runs in wrap mode (`--serve --wrap -- warren-t3-entrypoint`), serving files/exec/health on 3737 while supervising the T3 server. The helper drops privileges to the `agent` user (the gateway runs as root) and execs `t3 serve --host 0.0.0.0 --port ${T3CODE_PORT:-3773} --base-dir ~/.t3 --no-browser`. `GET /v1/health` on the gateway reports the wrapped server under `wrapped`. If the T3 server dies, the gateway keeps serving and the instance stays manageable; restart the instance to bring T3 back.
- **Ports:** the template's `default_port` is 3773, so the bare instance URL is the T3 web app and `<id>-3737.<base>` is the gateway. Clients that speak the Agent API to the instance (SDKs, MCP, CLI `shell`, dashboard) address the gateway host explicitly when the default port is not 3737 — `agent_for`/`agent()` handle this for you.
- **Updates:** rebuild the image (new tag or same tag) and `warren instances update <id> --template warren-t3`, or create fresh instances. Do not use `t3 update` inside an instance: the binary is image-managed and the persistent state it would update beside is the home, not the install tree.
- **No Agent API driver:** `agent: false`; `POST /v1/responses` on the gateway answers `404 not_supported`. T3's own agent API is the T3 server on 3773, not Warren's.

## Lifecycle notes

- **Type `default` only.** The server auto-starts from the Docker entrypoint; Firecracker `vm` init mode does not run image entrypoints for system images, and there is no macOS template yet (a `warren-macos` instance can run the same steps by hand: install `t3` in the guest, `t3 serve --base-dir ~/.t3`, then pair — the SSH-to-guest route is host-local only). `--type vm|mac` is refused with an explanation; a custom `--template` image is allowed to take responsibility for its own entrypoint.
- **Sleep/stop** stop the container and keep the disk: T3 threads, projects and settings (in `~/.t3/userdata`) survive, an in-flight turn does not. Waking (any request to the instance URL, `warren t3 up`, exec) cold-starts the entrypoint and T3 with it. `vm`/`mac` sleep-with-memory would preserve the running server, hence the type restriction above.
- **Fork/backup** copy the whole disk including `~/.t3`: a fork is a second environment with the same projects and threads — pair it separately rather than pointing two clients at one server's state. Server-already-running errors mean a `t3 serve` is already bound to the same `--base-dir` (e.g. one started by hand in a shell); stop it or use the running one with `warren t3 pair`.
- Shapes follow the template default (2 vCPU / 4 GB / 12 GB); resize like any instance. Remember the awake quota counts a running T3 server as awake.

## Troubleshooting

- `warren t3 status` — instance state plus the server's own Connect/service view.
- `curl -H "X-Warren-Key: $KEY" http://<id>-3737.<base>/v1/health` — gateway health; `wrapped.running` says whether `t3 serve` is up, `wrapped.error` why not. `warren instances logs <id>` shows the entrypoint's output (the server logs to stdout).
- Pairing expired or unknown: `warren t3 pair` mints a new one (default TTL 15m). Signed Warren URLs last an hour; minting a pair does not extend the signed part, so re-run `warren t3 up --no-sync` for a fresh signed link (plain `up` would also push the local directory over the instance, overwriting edits made inside since the last `warren sync pull`).
- Providers missing in T3 settings: check PATH inside (`warren shell <id>`), then refresh provider status in T3. The CLIs are under `/usr/local/bin` for every user.

## Limits

- Linux `default` instances on a Docker host only (see above); single node.
- The sync model is `warren run`'s: directory-level tarballs, deletions not mirrored, generated trees stay inside. This is not a filesystem mount; very large trees are slow to push the first time.
- Direct desktop-app pairing through the edge is unsupported (use web or T3 Connect); T3 Connect through the egress allowlist is not a promised fit.
- The image carries the full T3 runtime and all three provider CLIs (each hundreds of MB). Building it needs network access to t3.codes/npm at build time, like the other images' downloads.
- Warren is 0.2.0 and T3 Code moves fast; the CLI surface used here (`serve`, `pair`, `status`, `connect`, `--base-dir`) is the documented headless one and was verified against t3 0.1.16.
