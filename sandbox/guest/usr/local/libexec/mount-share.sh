#!/bin/sh
# Format workspace qcow2 if needed, write WebDAV secrets from QEMU fw_cfg,
# configure egress proxy and secret env vars, install MITM CA cert, and mount
# /workspace.
set -e

mkdir -p /workspace /host-workspace

# ---- Resolve block devices by stable virtio serial (design item 27) ----
# The host attaches root/workspace/seed with virtio serials vbroot/vbws/vbseed
# (qemu.ts block graph), so udev exposes /dev/disk/by-id/virtio-<serial>
# symlinks that do not depend on kernel enumeration order. Resolve those so a
# change in attach order can never make the guest format/mount/resize the wrong
# disk. Fall back to the legacy fixed names if the by-id link never appears
# (e.g. udev not yet settled), so the guest still boots. The seed is discovered
# by cloud-init via the CIDATA label, so it is not resolved here.
resolve_disk() {
  # $1 = by-id link name (e.g. virtio-vbws), $2 = legacy fallback (e.g. /dev/vdb)
  link="/dev/disk/by-id/$1"
  i=0
  while [ ! -e "$link" ] && [ "$i" -lt 60 ]; do
    sleep 0.5
    i=$((i + 1))
  done
  if [ -e "$link" ]; then
    readlink -f "$link"
  else
    printf '%s\n' "$2"
  fi
}

ROOT_DEV=$(resolve_disk virtio-vbroot /dev/vda)
WS_DEV=$(resolve_disk virtio-vbws /dev/vdb)

# Format workspace disk safely ONLY if not already formatted (prevents data
# loss on reboot). blkid exits non-zero when no filesystem is detected.
if [ -b "$WS_DEV" ]; then
  if ! blkid "$WS_DEV" >/dev/null 2>&1; then
    echo "Formatting $WS_DEV as ext4..."
    mkfs.ext4 -F -q "$WS_DEV"
  fi
fi

# Explicitly mount /workspace if not already mounted. On a subsequent boot
# systemd may mount it early via the fstab-generated workspace.mount, but on
# the very first boot (disk unformatted at fstab parse time) we must handle it.
if [ -b "$WS_DEV" ] && ! mountpoint -q /workspace; then
  echo "Mounting $WS_DEV on /workspace..."
  mount -o noatime "$WS_DEV" /workspace
fi

# ---- Strict network containment (the only mode, design P1 item 15) ----
# The VM boots with -nic none: no SLIRP, no 10.0.2.2. Host services are
# reached through the valencebox-mux daemon's guest-loopback relays (proxy on
# valencebox.proxy_port, share on valencebox.share_port — the fw_cfg share
# config carries the relay port as well). A missing mux port means the host
# never established the tunnel: wait briefly for device enumeration, then fail
# closed — there is no fallback path anymore.
i=0
while [ ! -e /dev/virtio-ports/mux ] && [ "$i" -lt 60 ]; do
  sleep 0.5
  i=$((i + 1))
done
if [ ! -e /dev/virtio-ports/mux ]; then
  echo "FATAL: /dev/virtio-ports/mux missing — strict tunnel not established" >&2
  exit 1
fi
SHARE_HOST="127.0.0.1"
PROXY_HOST="127.0.0.1"

# ---- Grow filesystems if the qcow2 was resized larger on the host ----
# resize2fs with no size argument grows the fs to the device size and is a
# no-op (exit 0) when already full. Online resize is supported for mounted
# ext4. Grow-only: never shrinks, never reformats. Failures are logged, not
# fatal — the existing filesystem still mounts and works.
if [ -b "$ROOT_DEV" ]; then
  resize2fs "$ROOT_DEV" >/dev/null 2>&1 || echo "WARNING: resize2fs $ROOT_DEV failed (root fs unchanged)" >&2
fi
if [ -b "$WS_DEV" ] && mountpoint -q /workspace; then
  resize2fs "$WS_DEV" >/dev/null 2>&1 || echo "WARNING: resize2fs $WS_DEV failed (workspace fs unchanged)" >&2
fi

# ---- Read kernel cmdline parameters ----
# These are set by the host in qemu.ts -append.
proxy_port=$(sed -n 's/.*valencebox\.proxy_port=\([0-9]*\).*/\1/p' /proc/cmdline)
proxy_token=$(sed -n 's/.*valencebox\.proxy_token=\([^ ]*\).*/\1/p' /proc/cmdline)
secrets_raw=$(sed -n 's/.*valencebox\.secrets=\([^ ]*\).*/\1/p' /proc/cmdline)
tproxy_port=$(sed -n 's/.*valencebox\.tproxy_port=\([0-9]*\).*/\1/p' /proc/cmdline)
[ -n "$tproxy_port" ] || tproxy_port=3129
dns_port=$(sed -n 's/.*valencebox\.dns_port=\([0-9]*\).*/\1/p' /proc/cmdline)
[ -n "$dns_port" ] || dns_port=53

# ---- Transparent proxy (Fake-DNS + lo OUTPUT REDIRECT) ----
# Non-proxy-aware clients resolve hostnames via valencebox-mux's Fake-DNS on
# 127.0.0.1:53 (receiving synthetic 198.18.0.0/15 addresses) and connect().
# A default route over `lo` prevents ENETUNREACH under `-nic none`, and
# netfilter OUTPUT REDIRECT steers non-loopback TCP connections to
# valencebox-mux's transparent listener (127.0.0.1:3129), which recovers the
# original destination via SO_ORIGINAL_DST and opens `tproxy:<host>:<port>`.
rm -f /etc/resolv.conf
printf 'nameserver 127.0.0.1\noptions ndots:1\n' > /etc/resolv.conf
chmod 0644 /etc/resolv.conf

ip link set lo up 2>/dev/null || true
ip addr add 198.18.0.1/32 dev lo 2>/dev/null || true
ip route replace default dev lo src 198.18.0.1

if command -v iptables >/dev/null 2>&1; then
  iptables -t nat -F OUTPUT 2>/dev/null || true
  iptables -t nat -A OUTPUT -d 127.0.0.0/8 -j RETURN
  iptables -t nat -A OUTPUT -d 198.18.0.1/32 -j RETURN
  iptables -t nat -A OUTPUT -p udp --dport 53 -j REDIRECT --to-ports "$dns_port"
  iptables -t nat -A OUTPUT -p tcp -j REDIRECT --to-ports "$tproxy_port"
fi

# ---- Read QEMU fw_cfg config ----
# The host writes these files before boot; they are not visible on the command line.
modprobe qemu_fw_cfg 2>/dev/null || true

FW_CFG_BASE="/sys/firmware/qemu_fw_cfg/by_name"

share_config_path="${FW_CFG_BASE}/opt/org.valencebox.config/raw"
if [ -f "$share_config_path" ]; then
  SHARE_RAW=$(cat "$share_config_path")
  port=$(echo "$SHARE_RAW" | sed -n 's/.*"port":\([0-9]*\).*/\1/p')
  token=$(echo "$SHARE_RAW" | sed -n 's/.*"token":"\([^"]*\)".*/\1/p')
fi

# ---- WebDAV share ----
if [ -n "$port" ] && [ -n "$token" ]; then
  mkdir -p /etc/davfs2
  echo "http://${SHARE_HOST}:${port}/ valence ${token}" > /etc/davfs2/secrets
  chmod 0600 /etc/davfs2/secrets
  chown 0:0 /etc/davfs2/secrets 2>/dev/null || true
  chown 0:0 /etc/davfs2 2>/dev/null || true

  mkdir -p /var/cache/davfs2
  chmod 0700 /var/cache/davfs2
fi

# ---- MITM CA certificate (if provided via fw_cfg) ----
mitm_ca_path="${FW_CFG_BASE}/opt/org.valencebox.mitm-ca/raw"
if [ -f "$mitm_ca_path" ]; then
  CA_CERT=$(cat "$mitm_ca_path")
  if [ -n "$CA_CERT" ]; then
    echo "$CA_CERT" > /usr/local/share/ca-certificates/valencebox-mitm.crt
    chmod 0644 /usr/local/share/ca-certificates/valencebox-mitm.crt
    update-ca-certificates 2>/dev/null || true
    echo "Installed MITM CA certificate"
  fi
fi

# ---- Egress proxy environment ----
if [ -n "$proxy_port" ] && [ -n "$proxy_token" ]; then
  cat > /etc/profile.d/valencebox-proxy.sh <<'PROXYEOF'
# ValenceBox egress proxy configuration.
# Set by mount-share.sh from kernel cmdline parameters.
HTTP_PROXY="http://valencebox:PROXY_TOKEN@PROXY_HOST:PROXY_PORT/"
HTTPS_PROXY="http://valencebox:PROXY_TOKEN@PROXY_HOST:PROXY_PORT/"
# curl honors only lowercase http_proxy for plain-HTTP URLs; export both cases.
http_proxy="$HTTP_PROXY"
https_proxy="$HTTPS_PROXY"
NO_PROXY="127.0.0.1,localhost,::1"
no_proxy="$NO_PROXY"
NODE_EXTRA_CA_CERTS=/usr/local/share/ca-certificates/valencebox-mitm.crt
# Python (requests/httpx/uv/litellm) and Rust/Go tools that ignore the system
# trust store read these instead of /etc/ssl/certs. Point them at the merged
# bundle so the MITM CA installed via update-ca-certificates is honored.
SSL_CERT_FILE=/etc/ssl/certs/ca-certificates.crt
REQUESTS_CA_BUNDLE=/etc/ssl/certs/ca-certificates.crt
export HTTP_PROXY HTTPS_PROXY http_proxy https_proxy NO_PROXY no_proxy NODE_EXTRA_CA_CERTS SSL_CERT_FILE REQUESTS_CA_BUNDLE
PROXYEOF

  # Substitute actual values sed -i is portable across Linux distros.
  sed -i "s/PROXY_TOKEN/${proxy_token}/g; s/PROXY_PORT/${proxy_port}/g; s/PROXY_HOST/${PROXY_HOST}/g" /etc/profile.d/valencebox-proxy.sh
  chmod 0644 /etc/profile.d/valencebox-proxy.sh

  # Also export for the current shell (mount-share runs as root from systemd).
  export HTTP_PROXY="http://valencebox:${proxy_token}@${PROXY_HOST}:${proxy_port}/"
  export HTTPS_PROXY="http://valencebox:${proxy_token}@${PROXY_HOST}:${proxy_port}/"
  export NO_PROXY="127.0.0.1,localhost,::1"
  export NODE_EXTRA_CA_CERTS="/usr/local/share/ca-certificates/valencebox-mitm.crt"
  export http_proxy="$HTTP_PROXY"
  export https_proxy="$HTTPS_PROXY"
  export no_proxy="$NO_PROXY"
fi

# ---- Secret placeholders ----
if [ -n "$secrets_raw" ]; then
  {
    echo "# ValenceBox secret placeholders (injected by host egress proxy)"
    echo "# Real values are never exposed to the guest."
    echo "# This file is generated by mount-share.sh from kernel cmdline."

    # Format from host: "ENV1=placeholder1,ENV2=placeholder2"
    # env_name is validated against [a-zA-Z_][a-zA-Z0-9_]* on the host side
    # (resolveSecrets in egress-proxy.ts), and env_val is always a hex placeholder,
    # so shell injection is not possible here.
    IFS=","
    for pair in $secrets_raw; do
      env_name="${pair%%=*}"
      env_val="${pair#*=}"
      printf 'export %s="%s"\n' "${env_name}" "${env_val}"
      export "${env_name}=${env_val}"
    done
  } > /etc/profile.d/valencebox-secrets.sh
  chmod 0644 /etc/profile.d/valencebox-secrets.sh
fi
