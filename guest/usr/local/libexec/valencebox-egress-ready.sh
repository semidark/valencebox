#!/bin/sh
# Bounded proof that the guest egress path is actually USABLE — not merely
# configured — before cloud-init's package-install and user-script stages
# run. Device presence (/dev/virtio-ports/mux) and "listeners bound" do not
# prove the guest -> mux -> host-proxy round trip works, so this probes the
# real path:
#   1. egress prep landed (resolv.conf steered to 127.0.0.1, lo default route),
#   2. Fake-DNS answers 127.0.0.1:53 with a synthetic 198.18.0.0/15 record,
#   3. the mux relay listeners (proxy + tproxy) accept TCP connections,
#   4. an unauthenticated explicit-proxy request is answered with HTTP 407.
#      The host EgressProxy gates on its per-VM token before any policy or
#      dial, so 407 proves the full round trip without needing any allowed
#      external destination and without embedding any secret in the probe.
# Retries until VB_EGRESS_READY_TIMEOUT seconds (default 90) have elapsed,
# then fails visibly (non-zero exit + journal diagnostics).
set -eu

TIMEOUT="${VB_EGRESS_READY_TIMEOUT:-90}"
DEADLINE=$(( $(date +%s) + TIMEOUT ))

proxy_port=$(sed -n 's/.*valencebox\.proxy_port=\([0-9]*\).*/\1/p' /proc/cmdline)
[ -n "$proxy_port" ] || proxy_port=3128
tproxy_port=$(sed -n 's/.*valencebox\.tproxy_port=\([0-9]*\).*/\1/p' /proc/cmdline)
[ -n "$tproxy_port" ] || tproxy_port=3129
dns_port=$(sed -n 's/.*valencebox\.dns_port=\([0-9]*\).*/\1/p' /proc/cmdline)
[ -n "$dns_port" ] || dns_port=53

# Fake-DNS A query for a name that can never be real; the daemon must answer
# NOERROR with one synthetic 198.18.0.0/15 record.
probe_dns() {
  python3 - "$dns_port" <<'PYEOF'
import socket, struct, sys
port = int(sys.argv[1])
q = struct.pack(">HHHHHH", 0x5642, 0x0100, 1, 0, 0, 0)
for label in "vb-egress-probe.invalid".split("."):
    q += bytes((len(label),)) + label.encode()
q += b"\x00" + struct.pack(">HH", 1, 1)  # qtype A, qclass IN
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
s.settimeout(2)
s.sendto(q, ("127.0.0.1", port))
data, _ = s.recvfrom(2048)
if len(data) < 12:
    raise SystemExit("fake-dns: short response")
flags = struct.unpack(">H", data[2:4])[0]
ancount = struct.unpack(">H", data[6:8])[0]
if not (flags & 0x8000) or (flags & 0x000F) != 0 or ancount < 1:
    raise SystemExit("fake-dns: bad response (flags=0x%04x ancount=%d)" % (flags, ancount))
if data[-4] != 198 or data[-3] not in (18, 19):
    raise SystemExit("fake-dns: answer not in 198.18.0.0/15")
PYEOF
}

probe_listeners() {
  python3 - "$1" "$2" <<'PYEOF'
import socket, sys
for port in sys.argv[1:]:
    s = socket.socket()
    s.settimeout(2)
    try:
        s.connect(("127.0.0.1", int(port)))
    except OSError as e:
        raise SystemExit("relay 127.0.0.1:%s not accepting: %s" % (port, e))
    finally:
        s.close()
PYEOF
}

# Unauthenticated explicit-proxy request; expects HTTP 407 (auth gate runs
# before host/port policy and before any dial). curl exits 0 on a 407
# response (no -f), reporting it via %{http_code}.
probe_proxy_auth() {
  code=$(curl -s -o /dev/null -m 5 -w '%{http_code}' \
    -x "http://127.0.0.1:${proxy_port}/" "http://vb-egress-probe.invalid/" 2>/dev/null || true)
  [ "$code" = "407" ] || { echo "proxy relay 127.0.0.1:${proxy_port} answered '${code}' (expected 407)"; return 1; }
}

run_probes() {
  grep -q '^nameserver 127.0.0.1' /etc/resolv.conf 2>/dev/null \
    || { echo "resolv.conf not steered to 127.0.0.1 (egress prep did not run?)"; return 1; }
  # H-35: `ip route list ...` exits 0 even with no route, so the check must
  # test the OUTPUT, not the exit status.
  [ -n "$(ip route list default dev lo 2>/dev/null)" ] \
    || { echo "no default route over lo (egress prep did not run?)"; return 1; }
  probe_dns || return 1
  probe_listeners "$proxy_port" "$tproxy_port" || return 1
  probe_proxy_auth || return 1
}

attempt=0
err=""
while :; do
  attempt=$((attempt + 1))
  if err=$(run_probes 2>&1); then
    echo "valencebox-egress-ready: egress path verified (attempt ${attempt}): fake-dns ok, relay listeners up, proxy answered 407 to an unauthenticated request"
    exit 0
  fi
  now=$(date +%s)
  [ "$now" -lt "$DEADLINE" ] || break
  sleep 2
done

echo "FATAL: valencebox-egress-ready: egress not usable after ${TIMEOUT}s (${attempt} attempts). Last failure: ${err}" >&2
echo "  diagnostics: resolv.conf: $(tr '\n' ' ' < /etc/resolv.conf 2>/dev/null)" >&2
ip route list 2>&1 | sed 's/^/  route: /' >&2 || true
ss -ltn 2>/dev/null | sed 's/^/  listen: /' >&2 || true
exit 1
