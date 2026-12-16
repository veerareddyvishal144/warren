# warren/t3: the warren/claude computer plus a T3 Code server.
#
# The plain Linux computer with the Claude Code, Codex and OpenCode CLIs (from
# warren/claude, which T3 Code discovers on PATH as providers), plus the `t3`
# CLI installed from the official installer. The image entrypoint runs the
# gateway in wrap mode around `t3 serve` (see t3/entrypoint.sh): the gateway
# keeps serving files/exec/health on 3737 and supervises the T3 server on
# 3773, which the template makes the instance's default port, so the bare
# instance URL is the T3 web app. T3 state (threads, projects, settings) lives
# under ~/.t3 in the persistent home. Contract: images/common/README.md.
#
#   docker build -f images/t3/Dockerfile --build-arg WARREN_IMAGE_TAG=dev -t warren/t3:dev images
#
# The T3 runtime is sizable (the version directory is several hundred MB), so
# this image is the largest built-in one; it is installed under
# /usr/local/lib/t3code, outside the home directory the runtime bind-mounts
# over /home/agent. Upgrades come from rebuilding this image (or a template
# update to a new revision), not from `t3 update` inside an instance.

ARG WARREN_IMAGE_TAG=dev
FROM warren/claude:${WARREN_IMAGE_TAG}

# t3 release to install: a version number (for example 0.1.16, the first
# version this image was built and verified against) or `latest` for the
# newest stable release at build time.
ARG T3CODE_VERSION=0.1.16

# The installer drops `<home>/runtime/versions/<version>/` plus a launcher.
# T3CODE_HOME here is only the install location: at runtime the entrypoint
# passes --base-dir ~/.t3, so userdata lands in the persistent home.
# `latest` means "no pin": unset the variable so the installer resolves the
# newest stable release itself (an exact version would be looked up as
# `.../vlatest/...` and 404). The installer moves a root-owned 0700 staging
# directory into place, so the tree is opened up for the agent user who runs
# `t3 serve` at runtime (the entrypoint drops to uid 1000).
# hadolint ignore=DL4006
RUN set -eux; \
    if [ "$T3CODE_VERSION" = latest ]; then unset T3CODE_VERSION; fi; \
    T3CODE_HOME=/usr/local/lib/t3code T3CODE_INSTALL_BIN_DIR=/usr/local/bin \
        sh -c 'curl -fsSL https://t3.codes/install.sh | sh'; \
    chmod -R a+rX /usr/local/lib/t3code; \
    /usr/local/bin/t3 --version; \
    su agent -c 'cd /home/agent && t3 --version && claude --version && codex --version && opencode --version'; \
    rm -rf /root/.t3 /root/.local /home/agent/.t3 /home/agent/.local

COPY t3/entrypoint.sh /usr/local/bin/warren-t3-entrypoint
RUN chmod 0755 /usr/local/bin/warren-t3-entrypoint

# 3737: gateway (files, exec, health). 3773: the T3 Code server.
EXPOSE 3737 3773

# Gateway in wrap mode: serve on 3737 while supervising the T3 server, which
# the entrypoint starts as the agent user on T3CODE_PORT (default 3773).
ENTRYPOINT ["/usr/local/bin/warren-gateway", "--serve", "--wrap", "--", "/usr/local/bin/warren-t3-entrypoint"]
