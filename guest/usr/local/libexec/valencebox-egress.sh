#!/bin/sh
# Base-level egress preparation for strict network containment (design P1
# item 15), split out of mount-share.sh so it never waits on workspace disk
# discovery/format/mount. Configures the transparent egress path (Fake-DNS
# resolv.conf, loopback default route, netfilter OUTPUT redirects), installs
# the optional MITM CA from fw_cfg, and generates the proxy/secret profile
# files. The proof that the guest -> mux -> host-proxy path is actually
# usable lives in valencebox-egress-ready.sh.
#
# The VM boots with -nic none: no SLIRP, no 10.0.2.2. Host services are
# reached through the valencebox-mux daemon's guest-loopback relays (proxy on
# valencebox.proxy_port, share on valencebox.share_port — the fw_cfg share
# config carries the relay port as well). There is no fallback path.
set -eu

# ---- Read kernel cmdline parameters ----
# These are set by the host in the QEMU -append string (vb-workerd).
proxy_port=$(sed -n 's/.*valencebox\.proxy_port=\([0-9]*\).*/\1/p' /proc/cmdline)
proxy_token=$(sed -n 's/.*valencebox\.proxy_token=\([^ ]*\).*/\1/p' /proc/cmdline)
secrets_raw=$(sed -n 's/.*valencebox\.secrets=\([^ ]*\).*/\1/p' /proc/cmdline)
tproxy_port=$(sed -n 's/.*valencebox\.tproxy_port=\([0-9]*\).*/\1/p' /proc/cmdline)
[ -n "$tproxy_port" ] || tproxy_port=3129
dns_port=$(sed -n 's/.*valencebox\.dns_port=\([0-9]*\).*/\1/p' /proc/cmdline)
[ -n "$dns_port" ] || dns_port=53
PROXY_HOST="127.0.0.1"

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

# ---- MITM CA certificate (if provided via fw_cfg) ----
modprobe qemu_fw_cfg 2>/dev/null || true

# Test-only overrides (guest/tests drives this script + the generated profile
# without a guest rootfs or live fw_cfg); defaults are the production paths.
# Same convention as VB_EGRESS_READY_TIMEOUT in valencebox-egress-ready.sh.
FW_CFG_BASE="${VALENCEBOX_FW_CFG_BASE:-/sys/firmware/qemu_fw_cfg/by_name}"
MITM_CA_CERT="${VALENCEBOX_MITM_CA_CERT:-/usr/local/share/ca-certificates/valencebox-mitm.crt}"

mitm_ca_path="${FW_CFG_BASE}/opt/org.valencebox.mitm-ca/raw"
if [ -f "$mitm_ca_path" ]; then
  CA_CERT=$(cat "$mitm_ca_path")
  if [ -n "$CA_CERT" ]; then
    echo "$CA_CERT" > "$MITM_CA_CERT"
    chmod 0644 "$MITM_CA_CERT"
    # Fail closed: a supplied CA that silently fails to install would break
    # TLS verification for every guest client while pretending to work. The
    # old mount-share.sh swallowed the failure and still logged "Installed".
    if ! update-ca-certificates; then
      echo "FATAL: MITM CA payload present but update-ca-certificates failed" >&2
      exit 1
    fi
    echo "Installed MITM CA certificate"
  fi
fi

# ---- Egress proxy environment ----
if [ -n "$proxy_port" ] && [ -n "$proxy_token" ]; then
  cat > /etc/profile.d/valencebox-proxy.sh <<'PROXYEOF'
# ValenceBox egress proxy configuration.
# Set by valencebox-egress.sh from kernel cmdline parameters.
HTTP_PROXY="http://valencebox:PROXY_TOKEN@PROXY_HOST:PROXY_PORT/"
HTTPS_PROXY="http://valencebox:PROXY_TOKEN@PROXY_HOST:PROXY_PORT/"
# curl honors only lowercase http_proxy for plain-HTTP URLs; export both cases.
http_proxy="$HTTP_PROXY"
https_proxy="$HTTPS_PROXY"
NO_PROXY="127.0.0.1,localhost,::1"
no_proxy="$NO_PROXY"
# M-32: NODE_EXTRA_CA_CERTS is exported only when the MITM CA was actually
# delivered via fw_cfg (the file exists). An unconditional export to a
# nonexistent file made every `node` run warn on stderr.
if [ -f "MITM_CA_CERT_PATH" ]; then
  NODE_EXTRA_CA_CERTS="MITM_CA_CERT_PATH"
  export NODE_EXTRA_CA_CERTS
fi
# Python (requests/httpx/uv/litellm) and Rust/Go tools that ignore the system
# trust store read these instead of /etc/ssl/certs. Point them at the merged
# bundle so the MITM CA installed via update-ca-certificates is honored.
SSL_CERT_FILE=/etc/ssl/certs/ca-certificates.crt
REQUESTS_CA_BUNDLE=/etc/ssl/certs/ca-certificates.crt
export HTTP_PROXY HTTPS_PROXY http_proxy https_proxy NO_PROXY no_proxy SSL_CERT_FILE REQUESTS_CA_BUNDLE
PROXYEOF

  # Substitute actual values sed -i is portable across Linux distros.
  sed -i "s/PROXY_TOKEN/${proxy_token}/g; s/PROXY_PORT/${proxy_port}/g; s/PROXY_HOST/${PROXY_HOST}/g; s|MITM_CA_CERT_PATH|${MITM_CA_CERT}|g" /etc/profile.d/valencebox-proxy.sh
  chmod 0644 /etc/profile.d/valencebox-proxy.sh
fi

# ---- Secret placeholders ----
if [ -n "$secrets_raw" ]; then
  {
    echo "# ValenceBox secret placeholders (injected by host egress proxy)"
    echo "# Real values are never exposed to the guest."
    echo "# This file is generated by valencebox-egress.sh from kernel cmdline."

    # Format from host: "ENV1=placeholder1,ENV2=placeholder2"
    # env_name is validated against [a-zA-Z_][a-zA-Z0-9_]* on the host side,
    # and env_val is always a hex placeholder, so shell injection is not
    # possible here.
    IFS=","
    for pair in $secrets_raw; do
      env_name="${pair%%=*}"
      env_val="${pair#*=}"
      printf 'export %s="%s"\n' "${env_name}" "${env_val}"
    done
  } > /etc/profile.d/valencebox-secrets.sh
  chmod 0644 /etc/profile.d/valencebox-secrets.sh
fi

echo "valencebox-egress: egress preparation complete (proxy relay :${proxy_port:-3128}, tproxy :${tproxy_port}, dns :${dns_port})"
