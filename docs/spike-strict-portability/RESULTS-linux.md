# Spike results: strict-network containment on Linux (re-verification)

**Branch:** `spike/strict-net-portability` @ 4cdcdb1 (build fixes cherry-picked
from this branch onto `feat/qemu-build-unification` @ 08aba4b before the run)
**Gate:** `ACCEL=kvm SCRATCH=/tmp/vb-spike npm run test:boot:strict:portable`
(x86_64 guest) + `ACCEL=kvm npm run test:boot:strict` (shipped-path suite)
**Outcome:** `ALL PORTABLE STRICT BOOT TESTS PASSED` and
`ALL STRICT BOOT TESTS PASSED` — the pinned build-centred flow (identical
pipeline to what macOS and Windows now ship) works on Linux against the same
QEMU **11.1.4**. The three-platform matrix against one pinned QEMU is complete.

This leg is a **re-verification**, not new ground: Linux was the reference
platform all along. The point was to retire the old ad-hoc QEMU staging and
prove the pinned flow here too (HANDOVER §5.5).

## 1. Environment

- OS: Ubuntu 24.04.5 LTS, kernel 7.0.0-44-generic (custom), x86_64 host, KVM
  available (`/dev/kvm` present)
- QEMU: **built by the pinned flow** — `bash scripts/build-qemu.sh linux`
  (Docker-based static build), version **11.1.4**, staged at
  `sandbox/resources/qemu/linux/` with `MANIFEST.json` (`qemuVersion: 11.1.4`,
  `targetList: x86_64-softmmu`, tarball sha256-verified, binaries
  statically linked, hashes recorded). Re-run on this branch was cached-green.
- Guest image: built fresh on this machine from clean guest code (2026-12-13);
  `git diff` of `sandbox/guest/` + `scripts/build-guest.sh` between
  `feat/qemu-build-unification` and this branch is **empty**, so no image
  rebuild was required.
- Node v24.13.1, npm 11.x — the electron-on-Node-26 trap (F4/F-M3) does not
  apply here.
- Accelerator: **kvm** (machine `microvm`, resolved automatically)

## 2. Matrix

| Check | Result |
| --- | --- |
| `test:unit` / `test:egress` / `test:share` (pre-flight) | PASS |
| `test:boot:strict:portable` (KVM, x86_64) | PASS |
| `test:boot:strict` (shipped-path suite, KVM) | PASS |
| `test:boot:strict` (ACCEL=tcg, `pc` machine mapping) | PASS (boot 28.5s) |
| §5.3 manual app check (`enforce: true` config) | PASS |

Gate coverage (all ✓): serial login, `-nic none` (no guest NIC), mux HELLO /
tunnel up, `valencebox-mux` + `workspace-sync` services, /workspace mount,
host↔guest sync round-trip, egress round trip (curl → proxy relay → mux →
EgressProxy → WebDAV, 207), Fake-DNS → 198.18.0.2, transparent tproxy path,
tproxy policy deny, SSH-over-mux debug forward.

## 3. Boot timing

- `boot to login prompt in 3.4s` (KVM, microvm, pinned 11.1.4) — matches the
  pre-spike Linux timing; the version pin costs nothing.
- `boot to login prompt in 28.5s` (TCG multi-thread, `pc` machine) — the
  pc/TCG mapping path also passes on the pinned binary.

## 4. Findings

None platform-specific. Linux produced no new friction against the pinned
flow — expected, since every recipe and protocol detail was originally
developed here. Notes:

- **L1** — `SCRATCH=/tmp/vb-spike` was used per HANDOVER, but the default
  SCRATCH has no problem on Linux (the macOS sun_path limit, F-M1, is
  darwin-only). Cleanup deletes SCRATCH entirely; recreate between runs.
- **L2** — the three build-script fixes that this branch produced during the
  macOS/Windows legs (`git` + `diffutils` for MSYS2, `-Dpvg=disabled` for the
  darwin recipe) were cherry-picked onto `feat/qemu-build-unification`
  (PR #8 @ 08aba4b) so the merged main ships the field-verified pipeline.
  None of them touch the Linux recipe.
- **L3** — do not run the §5.3 app check concurrently with a boot test: both
  use `sandbox/images/root.qcow2` and QEMU's qcow2 write lock makes the app
  VM die at startup with `Failed to get "write" lock` (reproduced, then
  confirmed clean after the test finished).

## 5. Verbatim log tail (gate)

```
✓ mount-share service started
✓ workspace-sync active (WebDAV over the mux tunnel)
✓ host→guest sync (file written on host visible in guest)
✓ guest→host sync (file written in guest visible on host)
[egress-proxy] HTTP-SECRET PROPFIND 127.0.0.1:38303 upstream responded 207
✓ egress round trip: curl → proxy relay → mux → EgressProxy → WebDAV (207)
✓ Fake-DNS resolved tproxy.valencebox.test → 198.18.0.2
✓ transparent proxy: env-stripped curl → Fake-DNS → iptables REDIRECT → tproxy → WebDAV (207)
[egress-proxy] DENY TPROXY blocked.valencebox.test:38303 host blocked by policy
✓ transparent proxy policy: denied host blocked (000)
✓ SSH banner received over host-initiated mux forward
✓ SSH debug access over host-initiated mux forward
ALL PORTABLE STRICT BOOT TESTS PASSED
[mux] CHANNEL CLOSED
[qemu] process exited: exit code 0
[egress-proxy] stopped
```

## 5b. Manual app check (§5.3)

`~/.config/ValenceBox/sandbox.config.json`: `{ "egress": { "policy": "none",
"enforce": true } }`, launched with `VALENCEBOX_FORCE_STRICT=1 npm run
start:no-sandbox` (chrome-sandbox not root-owned on this dev machine).
Main-process log (key lines):

```
[network] mode: strict (virtio-serial mux tunnel, no NIC)
[qemu] binary: .../sandbox/resources/qemu/linux/qemu-system-x86_64
[qemu] accel: kvm
[qemu] machine: microvm
[qemu] version: QEMU emulator version 11.1.4
[qemu] QMP handshake complete (218ms)
[port-forwards] SSH debug access listening
```

No `falling back` warning (zero matches in the log). Guest checks over the
SSH mux forward (`ssh -p 2222 root@127.0.0.1`):

- `ip -o link show` → only `lo` ✓ (no NIC)
- `systemctl is-active valencebox-mux` → `active` ✓
- `env -i PATH=/usr/bin:/bin curl -sI http://example.com` → `HTTP/1.1 200 OK`
  ✓, and the proxy log confirms the transit:
  `[egress-proxy] HTTP-SECRET HEAD example.com:80 upstream responded 200`

## 6. Conclusion

Strict containment on Linux is confirmed against the pinned, built-in QEMU
11.1.4 — same binary provenance as the macOS and Windows spike legs. With
`RESULTS-macos.md` and `RESULTS-windows.md`, the verification matrix is
complete on all three target platforms, and the "strict is Linux-only"
platform gate in `main.ts` is now demonstrably a verification artifact.
