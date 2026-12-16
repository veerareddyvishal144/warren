#!/bin/sh
# Entrypoint helper for warren/t3, run by the gateway in wrap mode
# (`warren-gateway --serve --wrap -- warren-t3-entrypoint`).
#
# The gateway runs as root (it supervises ttyd and drops privileges for exec
# children), and the wrapped child inherits that user. The T3 Code server must
# not: it spawns the provider CLIs and writes project and state files, all of
# which belong to the `agent` user who owns the persistent home. So this
# script re-executes `t3 serve` as agent (uid/gid 1000 in warren/base) with
# setpriv, which replaces this process instead of forking, so the gateway's
# SIGTERM still reaches the server. Falls back to runuser when setpriv is
# unavailable.
#
# State and runtime downloads live under T3CODE_HOME (default ~/.t3, the
# template's env points it at /home/agent/.t3), inside the persistent home, so
# threads, projects and settings survive sleep, stop and template updates.
# The t3 binary itself is image-managed under /usr/local/lib/t3code: upgrade
# it by rebuilding the image, not with `t3 update` inside the instance.
set -eu

home="${WARREN_HOME:-/home/agent}"
base_dir="${T3CODE_HOME:-$home/.t3}"
port="${T3CODE_PORT:-3773}"
export HOME="$home"
export T3CODE_HOME="$base_dir"
export PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:$home/.local/bin"

cd "$home"
# The gateway runs this script as root; anything created here must be handed
# to the agent user, who owns the home and everything the server writes.
if [ "$(id -u)" = 0 ]; then
    mkdir -p "$base_dir"
    chown 1000:1000 "$base_dir"
fi

if [ "$(id -u)" = 0 ]; then
    if command -v setpriv >/dev/null 2>&1; then
        exec setpriv --reuid=1000 --regid=1000 --clear-groups \
            env HOME="$home" T3CODE_HOME="$base_dir" PATH="$PATH" \
            /usr/local/bin/t3 serve \
            --host 0.0.0.0 --port "$port" --base-dir "$base_dir" --no-browser
    fi
    exec runuser -u agent -- \
        env HOME="$home" T3CODE_HOME="$base_dir" PATH="$PATH" \
        /usr/local/bin/t3 serve \
        --host 0.0.0.0 --port "$port" --base-dir "$base_dir" --no-browser
fi

exec /usr/local/bin/t3 serve \
    --host 0.0.0.0 --port "$port" --base-dir "$base_dir" --no-browser
