#!/bin/sh
# ValenceBox "mytestvm" reproduction provisioner — idempotent, re-runnable.
#
# Written into /root by cloud-init (write_files) and started by a systemd
# oneshot once the mux tunnel/egress relay is up. Re-run at any time:
#     bash /root/valencebox-provision.sh          # non-fatal per-step
#     tail -f /root/valencebox-provision.log
#
# Pins (frozen from the live mytestvm, 2026-12-26):
#   node      v26.15.1 (nvm 0.42.0)
#   @playwright/mcp 0.0.88 (+ chromium via its bundled playwright-core)
#   opencode  v2.6.7  (anomalyco/opencode release, linux-x64, sha256 pinned)
#   searxng-mcp  rebuilt from sources embedded by cloud-init (npm ci + tsc)
set -u

export NVM_DIR=/root/.nvm
NODE_VERSION=v26.15.1
NVM_TAG=v0.42.0
PLAYWRIGHT_MCP_VERSION=0.0.88
PLAYWRIGHT_CORE_VERSION=1.67.0-alpha-2026-12-17
OPENCODE_TAG=v2.6.7
OPENCODE_SHA256=528ca8f31e1260ac12e3a1898227637fec5254fd0286f0b56dbe740b8ba87217

LOG=/root/valencebox-provision.log
MARK=/root/.valencebox-provisioned
FAILED=0

exec > "$LOG" 2>&1
echo "== $(date -Is) valencebox-provision start (pid $$) =="

export DEBIAN_FRONTEND=noninteractive
export PLAYWRIGHT_BROWSERS_PATH=/root/.cache/ms-playwright

nvm_node_dir() { printf '%s/versions/node/%s/bin' "$NVM_DIR" "$NODE_VERSION"; }

# ---- egress proxy environment (authenticated) ----
# mount-share.sh writes /etc/profile.d/valencebox-proxy.sh from the kernel
# cmdline with the per-VM proxy token (valencebox:TOKEN@127.0.0.1:3128). Use
# it instead of overriding with an unauthenticated proxy URL — the host
# EgressProxy answers 407 to anything missing Proxy-Authorization, which
# previously made every relay check fail with "relay never came up".
if [ -f /etc/profile.d/valencebox-proxy.sh ]; then
  # shellcheck disable=SC1091
  . /etc/profile.d/valencebox-proxy.sh >/dev/null 2>&1
  export HTTP_PROXY HTTPS_PROXY http_proxy https_proxy NO_PROXY no_proxy \
    NODE_EXTRA_CA_CERTS SSL_CERT_FILE REQUESTS_CA_BUNDLE 2>/dev/null || true
elif [ -n "${proxy_port:-}" ] && [ -n "${proxy_token:-}" ]; then
  export HTTP_PROXY="http://valencebox:${proxy_token}@127.0.0.1:${proxy_port}/"
  export HTTPS_PROXY="$HTTP_PROXY"
  export http_proxy="$HTTP_PROXY"
  export https_proxy="$HTTPS_PROXY"
  export no_proxy="127.0.0.1,localhost,::1"
  export NO_PROXY="$no_proxy"
fi
[ -n "${http_proxy:-}" ] && echo "proxy env: set from /etc/profile.d/valencebox-proxy.sh" ||
  echo "proxy env: MISSING (no /etc/profile.d/valencebox-proxy.sh)"

# 0. ---- wait for the egress relay (mux tunnel -> host EgressProxy) ----
# HTTPS through the CONNECT proxy exercises both the tunnel and the wired-in
# CA bundle; a 407 is logged verbatim so auth problems are not misread as
# "relay never came up".
i=0
until curl -fsS -o /dev/null --max-time 6 https://archive.ubuntu.com/ubuntu/ 2>/dev/null; do
  i=$((i + 1))
  if [ "$i" -ge 60 ]; then
    echo "relay never came up after 300s (last attempt: $(curl -sS -o /dev/null --max-time 6 -w '%{http_code} %{errormsg}' https://archive.ubuntu.com/ubuntu/ 2>&1))"
    FAILED=1
    echo "== END FAILED=$FAILED =="
    exit 1
  fi
  sleep 5
done
[ "$i" -gt 0 ] && echo "relay reachable after ~$((i * 5))s"

# 1. ---- apt delta (user packages over the stage base image) ----
if [ ! -f "$MARK.apt" ]; then
  echo "== apt =="
  if apt-get update -y; then
    if apt-get install -y \
      libatomic1 git vim btop xvfb xfonts-cyrillic xfonts-scalable \
      fonts-freefont-ttf fonts-ipafont-gothic fonts-liberation \
      fonts-noto-color-emoji fonts-tlwg-loma-otf fonts-unifont fonts-wqy-zenhei \
      tar xz-utils unzip; then
      touch "$MARK.apt"
    else
      echo 'apt install failed'
      FAILED=1
    fi
  else
    echo 'apt update failed'
    FAILED=1
  fi
fi

# 1b. ---- unminimize (interim workaround for minimized bases) ----
# Durable fix: bases built from guest/Dockerfile after 2026-12-26 bake
# unminimize in (base flavor `ubuntu24.04-unminimized-*`), so this step must
# be a no-op there. Guard on unminimize's own trigger state: dpkg doc
# excludes present (or its .dpkg-tmp leftover) or `man` still diverted means
# the base is minimized and the work is still needed — the seed contract is
# "any stock base + this seed == mytestvm", so the real work path stays for
# older bases; a resolved base skips in milliseconds.
if command -v unminimize >/dev/null 2>&1 && [ ! -f "$MARK.unminimize" ]; then
  if [ -e /etc/dpkg/dpkg.cfg.d/excludes ] || [ -e /etc/dpkg/dpkg.cfg.d/excludes.dpkg-tmp ] \
     || [ "$(dpkg-divert --truename /usr/bin/man 2>/dev/null)" = "/usr/bin/man.REAL" ]; then
    echo "== unminimize (minimized base) =="
    if yes | unminimize >/dev/null 2>&1; then
      touch "$MARK.unminimize"
    else
      echo 'unminimize failed (non-fatal, retried next run)'
    fi
  else
    echo "== unminimize: base already unminimized — skipping =="
    touch "$MARK.unminimize"
  fi
fi

# 1c. ---- SSH host keys (interim workaround for the 0-byte-key base defect) ----
# Durable fix: guest/Dockerfile now deletes every shipped host key and runs
# ssh-keygen -A at base build time, so bases `ubuntu24.04-unminimized-*`
# arrive with a valid key set and this step is a no-op (all keys non-zero).
# Older stage bases shipped 0-byte /etc/ssh/ssh_host_*_key files and sshd
# failed with "no hostkeys available" — against those, regenerate any
# empty/missing key and (re)start sshd once the mux tunnel is up (this unit
# runs after valencebox-mux.service). Idempotent: non-zero keys are left alone.
echo "== ssh host keys =="
need_keys=0
for f in /etc/ssh/ssh_host_*_key; do
  [ -s "$f" ] || need_keys=1
done
if [ "$need_keys" -eq 1 ]; then
  rm -f /etc/ssh/ssh_host_*_key /etc/ssh/ssh_host_*_key.pub
  ssh-keygen -A || { echo 'ssh-keygen -A failed'; FAILED=1; }
  # Clear any start-limit-hit from sshd's failed early starts, then restart.
  systemctl reset-failed ssh.service 2>/dev/null || true
  systemctl restart ssh.service 2>/dev/null || systemctl start ssh.service 2>/dev/null \
    || { echo 'sshd restart failed'; FAILED=1; }
else
  echo 'host keys already present'
fi

# 2. ---- nvm + node ----
echo "== nvm + node =="
# The official installer's `git clone` path failed silently under the systemd
# service (worked interactively; zero git output reached the log), while plain
# curl is proven reliable through the mux relay (apt/curl/opencode all succeed
# there). So install nvm from its release tarball via curl instead of git,
# with retries for transient relay drops. The tarball path skips the
# installer's profile wiring, so append the NVM_DIR lines ourselves.
bootstrap_nvm() {
  local attempt=0
  while [ "$attempt" -lt 5 ]; do
    attempt=$((attempt + 1))
    if curl -fsSL --max-time 120 \
        "https://github.com/nvm-sh/nvm/archive/refs/tags/$NVM_TAG.tar.gz" \
        -o /tmp/nvm.tar.gz \
       && mkdir -p "$NVM_DIR" \
       && tar xzf /tmp/nvm.tar.gz -C "$NVM_DIR" --strip-components=1 \
       && [ -s "$NVM_DIR/nvm.sh" ]; then
      grep -qs 'NVM_DIR=' /root/.bashrc || cat >> /root/.bashrc <<'EOF'
export NVM_DIR="$HOME/.nvm"
[ -s "$NVM_DIR/nvm.sh" ] && \. "$NVM_DIR/nvm.sh"  # This loads nvm
EOF
      return 0
    fi
    echo "nvm bootstrap attempt $attempt/5 failed (will retry in 5s)"
    sleep 5
  done
  return 1
}
if [ ! -x "$(nvm_node_dir)/node" ]; then
  if bootstrap_nvm; then
    . "$NVM_DIR/nvm.sh"
    nvm install "$NODE_VERSION" || { echo 'node install failed'; FAILED=1; }
    nvm alias default "$NODE_VERSION" || true
  else
    echo 'nvm install failed (5 attempts)'
    FAILED=1
  fi
fi
. "$NVM_DIR/nvm.sh" >/dev/null 2>&1
NODE="$(nvm_node_dir)/node"
[ -x "$NODE" ] || { echo 'node still missing'; FAILED=1; }

# 3. ---- searxng-mcp: npm ci + build (sources embedded by cloud-init) ----
echo "== searxng-mcp =="
cd /root/searxng-mcp || { echo 'searxng dir missing'; FAILED=1; }
if [ ! -d node_modules ]; then
  PATH="$(nvm_node_dir):$PATH" npm ci --no-fund --no-audit || { echo 'searxng npm ci failed'; FAILED=1; }
fi
PATH="$(nvm_node_dir):$PATH" npm run build || { echo 'searxng build failed'; FAILED=1; }
[ -f dist/index.js ] || { echo 'searxng dist missing'; FAILED=1; }

# 4. ---- @playwright/mcp + chromium ----
echo "== playwright =="
PW_MCP="$NVM_DIR/versions/node/$NODE_VERSION/lib/node_modules/@playwright/mcp"
if [ ! -d "$PW_MCP" ]; then
  PATH="$(nvm_node_dir):$PATH" npm install -g "@playwright/mcp@$PLAYWRIGHT_MCP_VERSION" --no-fund --no-audit \
    || { echo 'playwright-mcp install failed'; FAILED=1; }
fi
if [ ! -d "$PLAYWRIGHT_BROWSERS_PATH" ]; then
  PW_CORE="$PW_MCP/node_modules/playwright-core/cli.js"
  if [ -f "$PW_CORE" ]; then
    ( cd /root && "$NODE" "$PW_CORE" install chromium ) \
      || { echo 'chromium install (bundled playwright-core) failed'; FAILED=1; }
  else
    PATH="$(nvm_node_dir):$PATH" npx -y "playwright-core@$PLAYWRIGHT_CORE_VERSION" install chromium \
      || { echo 'chromium install (npx playwright-core) failed'; FAILED=1; }
  fi
fi
[ -d "$PLAYWRIGHT_BROWSERS_PATH" ] || { echo 'chromium cache still missing'; FAILED=1; }

# 5. ---- opencode v2.6.7 ----
echo "== opencode =="
if [ ! -x /root/.opencode/bin/opencode ]; then
  curl -fsSL "https://github.com/anomalyco/opencode/releases/download/$OPENCODE_TAG/opencode-linux-x64.tar.gz" \
    -o /tmp/opencode.tar.gz || { echo 'opencode download failed'; FAILED=1; }
  echo "$OPENCODE_SHA256  /tmp/opencode.tar.gz" | sha256sum -c - \
    || { echo 'opencode sha mismatch'; FAILED=1; rm -f /tmp/opencode.tar.gz; }
fi
if [ -f /tmp/opencode.tar.gz ] && [ ! -x /root/.opencode/bin/opencode ]; then
  rm -rf /tmp/opencode-unzip && mkdir -p /tmp/opencode-unzip
  tar -xzf /tmp/opencode.tar.gz -C /tmp/opencode-unzip || { echo 'opencode extract failed'; FAILED=1; }
  BIN=$(find /tmp/opencode-unzip -type f -name opencode -perm -111 | head -1)
  [ -n "$BIN" ] || BIN=$(find /tmp/opencode-unzip -type f -size +20M | head -1)
  if [ -n "$BIN" ]; then
    install -m 0755 "$BIN" /root/.opencode/bin/opencode
  else
    echo 'opencode binary not found in tarball'
    FAILED=1
  fi
fi
[ -x /root/.opencode/bin/opencode ] || { echo 'opencode still missing'; FAILED=1; }

# 6. ---- perms + PATH wiring ----
echo "== path =="
chmod 0755 /root/.opencode/bin/opencode2 /root/.local/bin/searxng-mcp \
  /root/.local/bin/playwright-mcp 2>/dev/null || true
grep -qs 'opencode/bin' /root/.bashrc || cat >> /root/.bashrc <<'EOF'

# opencode
export PATH=/root/.opencode/bin:$PATH
EOF

# 7. ---- smoke ----
echo "== smoke =="
echo "node $("$NODE" -v)"
echo "opencode $(/root/.opencode/bin/opencode --version 2>/dev/null | head -1)"
if [ -f /root/searxng-mcp/dist/index.js ]; then
  ( cd /root/searxng-mcp && PATH="$(nvm_node_dir):$PATH" npm run --silent smoke ) \
    >/dev/null 2>&1 || echo 'searxng smoke failed (instance unreachable?)'
  echo 'searxng dist present'
fi
BW=$(ls "$PLAYWRIGHT_BROWSERS_PATH" 2>/dev/null | head -3)
echo "ms-playwright cache: ${BW:-(empty)}"

# Only a fully-successful run records the overall marker (the per-step
# markers gate idempotent re-runs; the overall marker gates re-runs too).
if [ "$FAILED" -eq 0 ]; then
  touch "$MARK"
fi
echo "== $(date -Is) END FAILED=$FAILED =="
exit "$FAILED"
