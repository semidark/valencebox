#!/bin/sh
# POSIX (dash-runnable) regression tests for the 2026-12-28 pre-merge review
# fixes in the guest workspace-sync path. Run with:
#
#     sh guest/tests/shutdown-flush-guard.sh
#
# M17.2: the shell used to run the scripts under test is parameterized via
# TEST_SH (default: dash when on PATH, else /bin/sh) so the suite also runs
# on hosts that ship no dash (Fedora/macOS).
#
# Covers:
#   C-02  shutdown-flush.sh must not use `-force /workspace` and must skip the
#         flush unless BOTH a sync marker AND a unison archive exist.
#   H-35  valencebox-egress-ready.sh default-route check must test the ip
#         OUTPUT, not the exit status.
#   M-32  valencebox-egress.sh must export NODE_EXTRA_CA_CERTS only when the
#         MITM CA file actually exists.
#
# The flush/egress scripts are driven against a scratch sandbox with fake
# PATH binaries (unison, mountpoint, ls, mount, umount, ip, iptables, sed,
# ...): nothing touches real mounts, routes, netfilter, /etc, or host state.
set -u

GUEST_DIR=$(cd "$(dirname "$0")/.." && pwd)
GUEST_LIBEXEC=$GUEST_DIR/usr/local/libexec
REAL_SED=$(command -v sed || echo /bin/sed)
# M17.2: parameterized test shell — dash preferred (the scripts under test
# are POSIX/dash-clean), /bin/sh fallback for hosts without dash.
TEST_SH="${TEST_SH:-$(command -v dash 2>/dev/null || echo /bin/sh)}"

fails=0
checks=0
SB=$(mktemp -d)
trap 'rm -rf "$SB"' EXIT

fail() { echo "FAIL: $*" >&2; fails=$((fails + 1)); }
note() { echo "  + $*"; }

# ---- sandbox layout ----
SB_HOME=$SB/home
SB_HOST=$SB/host-workspace
SB_WS=$SB/workspace
SB_LOG_DIR=$SB/log
SB_BIN=$SB/bin
SB_BIN_EGRESS=$SB/bin-egress
mkdir -p "$SB_HOME/.unison" "$SB_HOST" "$SB_WS" "$SB_LOG_DIR" "$SB_BIN" "$SB_BIN_EGRESS"

# ---- fake PATH binaries for shutdown-flush.sh ----
# mountpoint: everything is "mounted"
printf '#!/bin/sh\nexit 0\n' > "$SB_BIN/mountpoint"
# ls: usable unless FAKE_LS_STALE=1 (simulates a stale davfs mount that
# passes mountpoint -q but fails I/O with ENOTCONN)
cat > "$SB_BIN/ls" <<'EOF'
#!/bin/sh
[ -n "${FAKE_LS_STALE:-}" ] && exit 1
exit 0
EOF
# grep: pretend /etc/davfs2/secrets has no usable entries (share_url empty)
printf '#!/bin/sh\nexit 0\n' > "$SB_BIN/grep"
printf '#!/bin/sh\nexit 0\n' > "$SB_BIN/mount"
printf '#!/bin/sh\nexit 0\n' > "$SB_BIN/umount"
# unison: record argv verbatim (one arg per line), then succeed
cat > "$SB_BIN/unison" <<'EOF'
#!/bin/sh
printf '%s\n' "$@" > "${VB_TEST_UNISON_ARGV:?unittest: VB_TEST_UNISON_ARGV unset}"
exit 0
EOF
chmod +x "$SB_BIN"/*

# ---- fake PATH binaries for valencebox-egress.sh ----
printf '#!/bin/sh\nexit 0\n' > "$SB_BIN_EGRESS/ip"
printf '#!/bin/sh\nexit 0\n' > "$SB_BIN_EGRESS/iptables"
printf '#!/bin/sh\nexit 0\n' > "$SB_BIN_EGRESS/modprobe"
printf '#!/bin/sh\nexit 0\n' > "$SB_BIN_EGRESS/update-ca-certificates"
# sed: answer /proc/cmdline reads with a mock guest cmdline; delegate every
# other call (incl. the profile substitution) to the real sed
cat > "$SB_BIN_EGRESS/sed" <<EOF
#!/bin/sh
case " \$* " in
  *" /proc/cmdline "*)
    echo "valencebox.proxy_port=3128 valencebox.proxy_token=testtoken tproxy_port=3129 dns_port=53"
    exit 0
    ;;
esac
exec $REAL_SED "\$@"
EOF
chmod +x "$SB_BIN_EGRESS"/*

# run_flush [VAR=value ...]: run the real shutdown-flush.sh against the
# sandbox with the fake PATH and the test VB_* overrides baked in.
run_flush() {
  env \
    VB_FLUSH_HOME="$SB_HOME" \
    VB_FLUSH_LOG="$SB_LOG_DIR/flush.log" \
    VB_FLUSH_MARKER="$SB_HOST/.valence-sync-marker" \
    VB_TEST_UNISON_ARGV="$SB_LOG_DIR/unison-argv.txt" \
    FAKE_LS_STALE= \
    PATH="$SB_BIN:$PATH" \
    "$@" \
    "$TEST_SH" "$GUEST_LIBEXEC/shutdown-flush.sh"
}

flush_prep() {
  rm -f "$SB_LOG_DIR/flush.log" "$SB_LOG_DIR/unison-argv.txt"
}

# host-workspace snapshot (should never change on skip paths)
host_snapshot() {
  find "$SB_HOST" -mindepth 1 2>/dev/null | sort
}

echo "== C-02: shutdown-flush.sh flush guard =="

# --- case 1: no marker, no archive -> flush SKIPPED, exit 0, host untouched ---
checks=$((checks + 1))
flush_prep
rm -f "$SB_HOST/.valence-sync-marker" "$SB_HOME"/.unison/ar*
before=$(host_snapshot)
run_flush
rc=$?
if [ "$rc" -ne 0 ]; then fail "case 1: expected exit 0, got $rc"; fi
if [ -e "$SB_LOG_DIR/unison-argv.txt" ]; then fail "case 1: unison must not be invoked"; fi
grep -q 'final flush skipped' "$SB_LOG_DIR/flush.log" 2>/dev/null \
  || fail "case 1: skip warning not logged"
[ "$before" = "$(host_snapshot)" ] || fail "case 1: host workspace changed"
note "case 1 (no marker, no archive): skipped, exit $rc, unison not invoked, host dir unchanged"

# --- case 1b: marker present, archive absent -> flush SKIPPED (the
# conservative archive proof), with the specific archive warning ---
checks=$((checks + 1))
flush_prep
: > "$SB_HOST/.valence-sync-marker"
rm -f "$SB_HOME"/.unison/ar*
before=$(host_snapshot)
run_flush
rc=$?
if [ "$rc" -ne 0 ]; then fail "case 1b: expected exit 0, got $rc"; fi
if [ -e "$SB_LOG_DIR/unison-argv.txt" ]; then fail "case 1b: unison must not be invoked"; fi
grep -qF 'final flush skipped: no unison archive — host workspace is canonical and untouched' \
  "$SB_LOG_DIR/flush.log" 2>/dev/null \
  || fail "case 1b: archive-specific warning not logged"
[ "$before" = "$(host_snapshot)" ] || fail "case 1b: host workspace changed"
note "case 1b (archive absent): skipped with the archive warning, exit $rc"

# --- case 2: marker + archive present -> flushes; -force ABSENT, -prefer
# /workspace PRESENT, roots correct ---
checks=$((checks + 1))
flush_prep
: > "$SB_HOST/.valence-sync-marker"
: > "$SB_HOME/.unison/ar_case2"
run_flush
rc=$?
if [ "$rc" -ne 0 ]; then fail "case 2: expected exit 0, got $rc (log: $(cat "$SB_LOG_DIR/flush.log" 2>/dev/null))"; fi
if [ ! -e "$SB_LOG_DIR/unison-argv.txt" ]; then fail "case 2: unison was not invoked"; fi
argv_line1=$(sed -n '1p' "$SB_LOG_DIR/unison-argv.txt")
argv_line2=$(sed -n '2p' "$SB_LOG_DIR/unison-argv.txt")
if [ "$argv_line1" != "/host-workspace" ] || [ "$argv_line2" != "/workspace" ]; then
  fail "case 2: unison roots wrong ('$argv_line1' '$argv_line2')"
fi
if ! grep -qx -- '-prefer' "$SB_LOG_DIR/unison-argv.txt"; then
  fail "case 2: -prefer missing from unison argv"
fi
if grep -qx -- '-force' "$SB_LOG_DIR/unison-argv.txt"; then
  fail "case 2: -force must NOT be in unison argv"
fi
if ! grep -qx -- '/workspace' "$SB_LOG_DIR/unison-argv.txt"; then
  fail "case 2: /workspace missing as prefer/root arg"
fi
if ! grep -qx -- '-batch' "$SB_LOG_DIR/unison-argv.txt" || ! grep -qx -- '-auto' "$SB_LOG_DIR/unison-argv.txt"; then
  fail "case 2: -batch/-auto missing"
fi
grep -q 'shutdown-flush: done' "$SB_LOG_DIR/flush.log" 2>/dev/null || fail "case 2: 'done' not logged"
note "case 2 (marker+archive): flushed, argv has '-prefer /workspace' and no '-force'"

# --- case 2b: marker absent, archive present -> still SKIPPED (ALL-of proof) ---
checks=$((checks + 1))
flush_prep
rm -f "$SB_HOST/.valence-sync-marker"
: > "$SB_HOME/.unison/ar_case2b"
before=$(host_snapshot)
run_flush
rc=$?
if [ "$rc" -ne 0 ]; then fail "case 2b: expected exit 0, got $rc"; fi
if [ -e "$SB_LOG_DIR/unison-argv.txt" ]; then fail "case 2b: unison must not be invoked"; fi
grep -q 'final flush skipped' "$SB_LOG_DIR/flush.log" 2>/dev/null \
  || fail "case 2b: skip warning not logged"
[ "$before" = "$(host_snapshot)" ] || fail "case 2b: host workspace changed"
note "case 2b (marker absent, archive present): skipped, exit $rc"

# --- case 3: unusable host mount -> clean skip, even with full proof ---
checks=$((checks + 1))
flush_prep
: > "$SB_HOST/.valence-sync-marker"
: > "$SB_HOME/.unison/ar_case3"
before=$(host_snapshot)
run_flush FAKE_LS_STALE=1
rc=$?
if [ "$rc" -ne 0 ]; then fail "case 3: expected exit 0, got $rc"; fi
if [ -e "$SB_LOG_DIR/unison-argv.txt" ]; then fail "case 3: unison must not be invoked"; fi
grep -q 'not usable' "$SB_LOG_DIR/flush.log" 2>/dev/null || fail "case 3: unusable-mount warning not logged"
[ "$before" = "$(host_snapshot)" ] || fail "case 3: host workspace changed"
note "case 3 (unusable mount): skipped, exit $rc, unison not invoked"

echo "== H-35: valencebox-egress-ready.sh route check =="

egress_ready=$GUEST_LIBEXEC/valencebox-egress-ready.sh
[ -f "$egress_ready" ] || fail "H-35: missing $egress_ready"

# static: the guard line in the script is the fixed output-testing form
h35_line=$(grep -F 'ip route list default dev lo' "$egress_ready" | head -1)
if [ -z "$h35_line" ]; then
  fail "H-35 static: no route check line found"
else
  checks=$((checks + 1))
  case "$h35_line" in
    *'[ -n "$(ip route list default dev lo 2>/dev/null)" ]'*) : ;;
    *) fail "H-35 static: guard line is not the fixed form: $h35_line" ;;
  esac
  case "$h35_line" in
    *'list default dev lo >/dev/null'*) fail "H-35 static: old exit-status-only form still present" ;;
    *) : ;;
  esac
  # functional fragment: drop leading whitespace and the trailing ' \'
  h35_expr=${h35_line#"${h35_line%%[![:space:]]*}"}
  h35_expr=${h35_expr% \\}
  [ -n "$h35_expr" ] || fail "H-35 static: could not extract the guard expression (line: $h35_line)"
  note "H-35 static: script guard line is the fixed form"
fi

# functional: the file's exact condition must trip on empty ip output (exit 0,
# no route — the bug) and pass when a route is actually printed
checks=$((checks + 1))
SB_BIN_EMPTY=$SB/bin-ip-empty
SB_BIN_ROUTE=$SB/bin-ip-route
mkdir -p "$SB_BIN_EMPTY" "$SB_BIN_ROUTE"
printf '#!/bin/sh\nexit 0\n' > "$SB_BIN_EMPTY/ip"          # ip exits 0 but prints nothing
cat > "$SB_BIN_ROUTE/ip" <<'EOF'
#!/bin/sh
echo "default dev lo scope link src 198.18.0.1"
EOF
chmod +x "$SB_BIN_EMPTY/ip" "$SB_BIN_ROUTE/ip"

# old broken form with the same fake ip: exits 0 without a route -> the OLD
# check wrongly passed (this is exactly H-35's bug)
if PATH="$SB_BIN_EMPTY:$PATH" "$TEST_SH" -c 'ip route list default dev lo >/dev/null 2>&1'; then
  note "H-35 demo: old exit-status-only form passes with no route (the bug)"
else
  fail "H-35 demo: expected old form to pass (bug demo did not reproduce)"
fi

# fixed form: empty output must FAIL the guard
if PATH="$SB_BIN_EMPTY:$PATH" "$TEST_SH" -c 'eval "$1"' sh "$h35_expr"; then
  fail "H-35 functional: guard accepted empty route output (should fail)"
fi
# fixed form: real route must PASS the guard
if PATH="$SB_BIN_ROUTE:$PATH" "$TEST_SH" -c 'eval "$1"' sh "$h35_expr"; then
  note "H-35 functional: guard accepts a real default route over lo"
else
  fail "H-35 functional: guard rejected a real route"
fi

echo "== M-32: valencebox-egress.sh NODE_EXTRA_CA_CERTS gating =="

egress_sh=$GUEST_LIBEXEC/valencebox-egress.sh
[ -f "$egress_sh" ] || fail "M-32: missing $egress_sh"

# static: generated profile must carry the CA-path guard, not a bare export
checks=$((checks + 1))
grep -q '^if \[ -f "MITM_CA_CERT_PATH" \]; then$' "$egress_sh" \
  || fail "M-32 static: guarded NODE_EXTRA_CA_CERTS block missing in heredoc"
grep -q '^export HTTP_PROXY HTTPS_PROXY http_proxy https_proxy NO_PROXY no_proxy SSL_CERT_FILE REQUESTS_CA_BUNDLE$' "$egress_sh" \
  || fail "M-32 static: NODE_EXTRA_CA_CERTS still exported unconditionally"
grep -q 's|MITM_CA_CERT_PATH|' "$egress_sh" \
  || fail "M-32 static: profile path substitution missing from sed"
note "M-32 static: guarded block present, no unconditional export, sed substitution present"

# functional: run a sandboxed copy of the script (only the /etc writes are
# remapped to the sandbox) under mocked PATH + mocked fw_cfg, then source the
# generated profile and assert the export is present/absent with the CA file.
SB_ETC=$SB/etc-egress
SB_FWCFG=$SB/fwcfg
SB_CERTS=$SB/certs
mkdir -p "$SB_ETC/profile.d" "$SB_FWCFG" "$SB_CERTS"
SB_RESOLV=$SB_ETC/resolv.conf
SB_PROFILE=$SB_ETC/profile.d/valencebox-proxy.sh
SB_SECRETS=$SB_ETC/profile.d/valencebox-secrets.sh
sed -e "s#/etc/resolv.conf#$SB_RESOLV#g" \
    -e "s#/etc/profile.d/valencebox-proxy.sh#$SB_PROFILE#g" \
    -e "s#/etc/profile.d/valencebox-secrets.sh#$SB_SECRETS#g" \
    "$egress_sh" > "$SB/egress-sandbox.sh"

run_egress() {
  # run_egress <fwcfg-dir> <cert-path>: run the sandboxed egress script
  env \
    PATH="$SB_BIN_EGRESS:$PATH" \
    VALENCEBOX_FW_CFG_BASE="$1" \
    VALENCEBOX_MITM_CA_CERT="$2" \
    "$TEST_SH" "$SB/egress-sandbox.sh"
}

# --- M-32 case A: NO CA delivered -> profile must never set the var ---
checks=$((checks + 1))
rm -rf "$SB_FWCFG/missing" "$SB_CERTS/mitm.crt"
mkdir -p "$SB_FWCFG/missing"
run_egress "$SB_FWCFG/missing" "$SB_CERTS/mitm.crt" >"$SB_LOG_DIR/egress-a.out" 2>&1
rc=$?
if [ "$rc" -ne 0 ]; then fail "M-32 A: egress script failed rc=$rc ($(cat "$SB_LOG_DIR/egress-a.out"))"; fi
[ -e "$SB_PROFILE" ] || fail "M-32 A: profile not generated"
grep -qF "NODE_EXTRA_CA_CERTS=\"$SB_CERTS/mitm.crt\"" "$SB_PROFILE" \
  || fail "M-32 A: profile lacks the guarded NODE_EXTRA_CA_CERTS block"
if "$TEST_SH" -c ". \"$SB_PROFILE\"; [ -n \"\${NODE_EXTRA_CA_CERTS:-}\" ]"; then
  fail "M-32 A: NODE_EXTRA_CA_CERTS set even though the CA file is absent"
fi
if "$TEST_SH" -c ". \"$SB_PROFILE\"; env | grep -q '^NODE_EXTRA_CA_CERTS='"; then
  fail "M-32 A: NODE_EXTRA_CA_CERTS exported even though the CA file is absent"
fi
note "M-32 A (no CA): profile sourced, NODE_EXTRA_CA_CERTS unset, not exported"

# --- M-32 case B: CA delivered -> install runs, export present ---
checks=$((checks + 1))
mkdir -p "$SB_FWCFG/present/opt/org.valencebox.mitm-ca"
printf '%s\n' '-----BEGIN CERTIFICATE-----' 'MIIBfake...' '-----END CERTIFICATE-----' \
  > "$SB_FWCFG/present/opt/org.valencebox.mitm-ca/raw"
rm -f "$SB_CERTS/mitm.crt"
run_egress "$SB_FWCFG/present" "$SB_CERTS/mitm.crt" >"$SB_LOG_DIR/egress-b.out" 2>&1
rc=$?
if [ "$rc" -ne 0 ]; then fail "M-32 B: egress script failed rc=$rc ($(cat "$SB_LOG_DIR/egress-b.out"))"; fi
[ -f "$SB_CERTS/mitm.crt" ] || fail "M-32 B: CA not installed to \$VALENCEBOX_MITM_CA_CERT"
grep -qF "NODE_EXTRA_CA_CERTS=\"$SB_CERTS/mitm.crt\"" "$SB_PROFILE" \
  || fail "M-32 B: profile lacks the populated NODE_EXTRA_CA_CERTS block"
if ! "$TEST_SH" -c ". \"$SB_PROFILE\"; [ \"\${NODE_EXTRA_CA_CERTS:-}\" = \"$SB_CERTS/mitm.crt\" ]"; then
  fail "M-32 B: NODE_EXTRA_CA_CERTS not set to the CA path when the file exists"
fi
if ! "$TEST_SH" -c ". \"$SB_PROFILE\"; env | grep -q '^NODE_EXTRA_CA_CERTS='"; then
  fail "M-32 B: NODE_EXTRA_CA_CERTS not exported when the file exists"
fi
# --- M-32 case B2: cert later removed -> sourcing the profile unsets it ---
rm -f "$SB_CERTS/mitm.crt"
if "$TEST_SH" -c ". \"$SB_PROFILE\"; [ -n \"\${NODE_EXTRA_CA_CERTS:-}\" ]"; then
  fail "M-32 B2: NODE_EXTRA_CA_CERTS set after CA file removal"
fi
note "M-32 B (CA delivered): cert installed, profile sets+exports NODE_EXTRA_CA_CERTS; removed later -> unset"

echo
if [ "$fails" -eq 0 ]; then
  echo "ALL PASS ($checks checks); host/netfilter/routes untouched (fake PATH)"
  exit 0
else
  echo "$fails/$checks checks FAILED"
  exit 1
fi
