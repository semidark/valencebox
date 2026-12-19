# Handover: macOS re-verification — COMPLETED at `b65c294`, TCG re-gate pending at `b9ca436`

**Branch:** `feat/engine-decoupling-multi-vm`

**Status (2026-12-19, evening):** the macOS gate re-run completed at base
`b65c294` (§7.6 in `docs/manual-inspection-checklist.md`): every fast suite
green, aarch64/**HVF** portable strict boot green **×2** (boot-to-login 2.1 s),
manual walkthrough clean, and the host→guest sync stall observed on
aarch64/**TCG** was **independently root-caused as the same unison × davfs2
deadlock** found on Linux. The stall is fixed by the heartbeat in `b9ca436`
(2 s davfs `opendir` poke in `workspace-sync.sh`; Linux portable gate 6/6
after the fix), but **macOS has not yet executed the fixed image**.

**Remaining action — aarch64/TCG re-gate at `b9ca436`:** rebuild the arm64
guest image (`./scripts/build-guest.sh --arch arm64`) and run
`GUEST_ARCH=aarch64 ACCEL=tcg npm run test:boot:strict:portable` (boot ≈ 34 s;
the sync phase was the only failure at `b65c294` — expect it to pass
deterministically now, then egress/tproxy/ssh checks that follow it will run
for the first time on TCG macOS). Optionally rerun the HVF gate once too.
Record the result in checklist §7.6.

**Do NOT run at `149c301`:** that HEAD contains the host→guest sync stall
(unison `dirFastCheck` × davfs2 attribute-cache deadlock, root-caused in
checklist §7.5) which makes `test:boot:strict:portable` fail intermittently
(host file never reaches `/workspace`, zero PROPFINDs in the share log).
`b9ca436` fixes it with a 2 s davfs heartbeat in `workspace-sync.sh`.
If a portable run still stalls at `b9ca436`, your guest image is stale:
rebuild it.

## 0. The delta you are verifying (newest first)

| Commit | What | macOS relevance |
|---|---|---|
| `b9ca436` | **Sync-stall fix**: `workspace-sync.sh` heartbeat (`ls /host-workspace` every 2 s keeps davfs2's dir mtime fresh so unison's dirFastCheck can never freeze); checklist §7.5 rewrite | guest-image-only change — covered by the mandatory image rebuild below; the portable gate is now expected to pass deterministically |
| `149c301` | `-cpu host` under WHPX (pinned QEMU 11.1.4 accepts it); golden-args + guest-profile mapping updates | golden-args/guest-profile unit coverage only (HVF mapping unchanged) |
| `8757fca` | **Guest Dockerfile fixes**: cloud-init `apt_preserve_sources_list` + `manage_etc_hosts` (cloud-init 26.2 rendered `Suites: UNAVAILABLE` without lsb-release → apt 404s), `UsePAM yes` (pam_env → `LANG=C.UTF-8` reaches ssh sessions; btop needs it), debconf Noninteractive preseed, `TERM=xterm-256color` on agetty + pty-daemon, never ship a `machine-id` | **you MUST rebuild the guest images** — the old images do not contain these fixes and the base digest changed |
| `51df115` | win32 named-pipe control plane + **nonce-auth RPC** + boot-time + misc | see below — this is the big one |

`51df115` in detail (what touches macOS):
- **Nonce authentication on the control plane — now enforced on ALL
  platforms.** The worker writes a random nonce into its 0600 `worker.pid`;
  every client must present it in `vm.hello` before ANY request (`vm.stop`
  included; the protocol-mismatch escape hatch survives because mismatch is
  only reachable post-auth). On POSIX this is defense-in-depth behind the
  0600 socket; on win32 it is the actual boundary (named pipes, no per-pipe
  SDDL hook in libuv). Timing-safe compare, ~330 ns/connection.
  → every connect path changed: `vb`, Electron, worker suite.
- `core/sock.ts` `controlSocket()`: POSIX path unchanged
  (`<runtimeDir>/<name>.sock`); win32 maps to named pipes. macOS behavior
  should be byte-identical to before — verify that.
- **`noresume` on BOTH profile cmdlines** (x86_64 + aarch64): kills a 30 s
  initramfs hibernation probe that burned time on WHPX. Expect equal-or-
  faster boot on HVF; golden-args updated.
- `PtyChannel` keeps an error handler installed post-connect (latent
  unhandled-`'error'` worker crash on all platforms; win32-reproducible).
- `vb ssh` now passes `-i <imagesDir>/vm-debug -o IdentitiesOnly=yes`.
- win32-only (ignore): `findNodeBinary` PATH casing, detached QEMU spawn,
  CIM argv split, `checkWhpx` prelaunch probe, pipe rebind backoff.

## 1. Gate checklist (macOS)

Environment as in the previous leg (Node 24 with `engine-strict`, Docker
Desktop, Tizen-free). All commands from `sandbox/`:

```sh
git pull && npm install && npm run build
npm test                                  # 17 fast suites (nonce-auth units included)
cargo test --release --manifest-path guest/guest-mux/Cargo.toml
npx tsx test/guest-mux.integration.ts
NODE_TLS_REJECT_UNAUTHORIZED=0 npm run test:egress:integration   # test-only override
npm run test:worker.integration           # run ×3 — nonce-auth on AF_UNIX is the headline check
npm run test:qmp
./scripts/build-guest.sh --arch arm64     # REQUIRED: new Dockerfile fixes
ACCEL=hvf npm run test:boot:strict:portable   # THE macOS gate (aarch64/HVF)
npm run test:boot                         # default tcg (pc mapping)
npm run test:shutdown
npm run test:ui
```

`test:multi-vm-isolation` self-skips (Linux/KVM by design).

Expected on green: `ALL * PASSED` per suite; strict boot tproxy-deny prints
**403**; never-started VMs show plain `stopped`; boot login time should be
**faster than the `b381125` leg** if the HVF resume probe was costing time
(log the number either way).

## 2. Manual walkthrough spot-checks (checklist §4 subset)

- `vb create` + `vb start` + `vb ls` + `vb attach` — exercises nonce-auth
  through the real CLI on AF_UNIX.
- `vb ssh <id>` end-to-end — now with the baked `-i vm-debug -o
  IdentitiesOnly=yes` (no `~/.ssh/config` entry needed).
- Kill the worker hard (`kill -9`), then `vb ls` → reconcile reaps the orphan
  QEMU, records `stopped(reaped)`.
- One `apt-get update` inside the guest — proves the cloud-init
  `apt_preserve_sources_list` fix (before: suites became `UNAVAILABLE`, every
  Release fetch 404'd through the egress proxy). Needs an allowlist entry
  for the Ubuntu mirrors or `allowAll` in the sandbox config.
- `btop` (or any UTF-8 TUI) over `vb ssh` — proves `UsePAM yes` delivers
  `LANG=C.UTF-8`.

## 3. Gotchas

- Boot suites delete their entire `SCRATCH` on cleanup — omit `SCRATCH` or
  use a disposable dir.
- `NODE_TLS_REJECT_UNAUTHORIZED=0` is for `test:egress:integration` only.
- Stale images produce confusing mux failures — after the rebuild, verify
  `images/base-manifest-arm64.json` matches the files.
- If you see `mux open timeout (30000ms) for 'rpc'`, check `worker.log` for
  the `rpc op=… vm.hello` line (accept-path regression check, `afdd618`).
  A new variant to watch for: `auth-required` errors — means a client path
  failed to read the pidfile nonce (permissions, stale pidfile).

## 4. Where results live

The completed leg is recorded in
`docs/manual-inspection-checklist.md` **§7.6 macOS re-verification**
(environment, matrix table, boot-time comparison vs `b381125`, the sync-stall
defect with evidence). Append the aarch64/TCG re-gate outcome at `b9ca436`
into that same §7.6 (update the `ACCEL=tcg` row + fix-status bullet). File any
new defect per checklist §6 (platform + accel + exact command + `[vm:<id>]` log
lines + Linux-repro status).
