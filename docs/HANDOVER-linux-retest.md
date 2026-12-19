# Handover: full-gate verification round (macOS done → Linux retest)

**Branch:** `feat/engine-decoupling-multi-vm`
**HEAD at handover:** `b381125`
**You are here to:** re-run the full test gate on the Linux box (KVM host) to
confirm the macOS-verified state holds on Linux, and to cover the two
Linux-only suites macOS could not run. Read this top to bottom before running
anything — several suites have destructive or environment-specific gotchas.

## 0. Current status

- **macOS leg: DONE.** Full gate green on Apple M4 Pro (arm64, HVF) at
  `b381125` — see §3 for the exact matrix and §4 for the two fixes that
  landed during this round. Evidence details in §6.
- **Linux leg: OPEN (you).** Prior Linux evidence (`cdef58f` era, verified by
  the developer on Linux/KVM) is green, but two commits landed after that
  (`afdd618`, `b381125`) and the Linux-only suites were never run in this
  round. Your primary deliverables, in priority order:
  1. `test:worker.integration` ×3 (the macOS race fixed in `afdd618` must not
     regress on Linux; it is timing-sensitive by nature — see §5).
  2. `test:multi-vm-isolation` (Linux/KVM only, self-skips elsewhere — never
     executed on macOS in any round).
  3. `test:boot:strict` with `ACCEL=kvm` (microvm path) and `ACCEL=tcg`
     (pc mapping), plus `GUEST_ARCH=x86_64 ACCEL=kvm
     test:boot:strict:portable`.
  4. The rest of the gate (§2 checklist) for completeness.
- **Guest images: rebuild before the boot suites.** Two guest-daemon fixes are
  committed but NOT yet baked into any shipped image: the stray-RESET
  suppression (`6fc3a4f`) and the `unacked` u32→u64 credit fix (`cdef58f`).
  The macOS boot gate ran against the OLD daemon (host side is wire-compatible
  with both), so the new daemon has never been exercised in a guest. On Linux
  run `./scripts/build-guest.sh --arch amd64` (or `npm run images:all`) and
  then the boot suites — that is the first real coverage of the new daemon.

## 1. What this round changed (commits you inherit)

Newest first; everything below `6fc3a4f` was already Linux-verified by the
developer, `6fc3a4f`/`8d32741` are the developer's own fixes (Linux-verified),
the last two are this round's macOS fixes (**unverified on Linux**):

| Commit | What |
|---|---|
| `b381125` | `test/cli.test.ts`: pty fallback chain for the interactive-gate test (GNU `script -qec` → BSD `script -q` → python3 `pty.fork`). On Linux the first path is taken, same as the original intent. |
| `afdd618` | `src/core/worker-main.ts`: **real product bug.** `worker.sock` (the instance lock) bound before `server.on("connection")` was registered; connections accepted during the `imageInfo`/`runArbitration` awaits had their `connection` event silently dropped by Node (no listener yet) → client zombie socket → `mux open timeout (30000ms) for 'rpc'`. Failed `test:worker.integration` step 5 deterministically on macOS (3/3). Fix queues early connections and drains them when the RPC surface is ready. |
| `6fc3a4f` | (dev) quiet RESET survival on detached streams in `mux-channel.ts`, 403+body for tproxy plaintext denies, guest RESET suppression after FIN (needs image rebuild). |
| `8d32741` | (dev) interactive workspace-gate prompts in `vb create`; `__sshbridge` clean failure. |
| `0b4e92c` | (dev) docs only. |
| `cdef58f` | (this project's earlier review batch) mux flow-control deadlock fix (credit granted from `read()`, not only `_read()`), guest `unacked` u64, plain `stopped` for never-booted VMs, Electron `VALENCEBOX_STATE_DIR`/`VALENCEBOX_RUNTIME_DIR` support, `allowScripts` pinning. |

## 2. Gate checklist (Linux)

All commands from `sandbox/`. Use the pinned Node 24 (`engines` is
`>=24 <25` with `engine-strict` — a system Node 26 fails `npm install`).

```sh
npm install && npm run build
npm test                                  # 17 fast suites
cargo test --release --manifest-path guest/guest-mux/Cargo.toml
npx tsx test/guest-mux.integration.ts     # needs the cargo build above
NODE_TLS_REJECT_UNAUTHORIZED=0 npm run test:egress:integration   # needs openssl; test-only override
npm run test:qmp
npm run test:worker.integration           # run 3× — see §5
npm run test:shutdown
npm run test:multi-vm-isolation           # Linux/KVM only — YOUR key suite
./scripts/build-guest.sh --arch amd64     # bake the new guest daemon first!
npm run test:boot                         # strict-only x86-64 gate
ACCEL=kvm  npm run test:boot:strict
ACCEL=tcg  npm run test:boot:strict       # pc-mapping fallback path
GUEST_ARCH=x86_64 ACCEL=kvm npm run test:boot:strict:portable
npm run test:ui                           # needs display/no-sandbox prerequisites
```

Expected on green: `ALL * PASSED` per suite; the boot gate's tproxy-deny step
must print **403** (the `6fc3a4f` behavior — pre-fix it showed `000`).

## 3. macOS baseline (what green looked like at `b381125`)

- `npm test`: 17/17 suites.
- guest-mux: cargo unit tests + 10/10 integration stress (30/30 earlier at
  `cdef58f`).
- `test:egress:integration` (with the TLS override), `test:qmp`: green.
- `test:worker.integration`: 3/3 after `afdd618` (3/3 FAIL before it).
- `test:shutdown`, `test:ui`: green.
- `GUEST_ARCH=aarch64 ACCEL=hvf test:boot:strict:portable`: green, boot 1.7 s,
  tproxy deny = 403, base-image sha256 guard unchanged.

## 4. Fixes landed this round (details)

1. **Worker control-connection race** (`afdd618`) — root cause, repro and
   verification are in the commit message. If you see
   `mux open timeout (30000ms) for 'rpc'` anywhere on Linux, it is either this
   bug regressing or a new variant: check whether the worker's `worker.log`
   shows the RPC arriving (`rpc op=… vm.hello` line). No line = frame never
   reached the channel = accept-path problem; line present = different bug.
2. **CLI pty test fallback** (`b381125`) — test-only. On Linux util-linux
   `script -qec` is used; if your box lacks util-linux, the python3
   `pty.fork` fallback covers it (needs `python3` on PATH).

## 5. Known sensitivities / gotchas

- **`test:worker.integration` is timing-sensitive.** It spawns 4 fake-QEMU
  workers; on a loaded box the connect-during-setup window it used to hit is
  exactly what `afdd618` fixed. Run it 3× to trust it. `MUX_DEBUG=1` adds
  frame-level logs to the per-VM `worker.log` (kept under `SCRATCH` on
  failure).
- **Boot suites delete their entire `SCRATCH` on cleanup.** Omit `SCRATCH`
  (auto temp dir) or point it at a dedicated disposable dir — never a project
  or shared temp root.
- **`NODE_TLS_REJECT_UNAUTHORIZED=0` is for `test:egress:integration` only**
  (self-signed fixture). Never set it for app use.
- **`test:multi-vm-isolation` expects 4 simultaneous real VMs on KVM** — the
  design's falsifiable criterion. Close other heavy workloads.
- **Electron suites** (`test:shutdown`, `test:ui`) honor
  `VALENCEBOX_STATE_DIR`/`VALENCEBOX_RUNTIME_DIR` since `cdef58f`; the suites
  set their own, but this is the knob if you want to point a manual Electron
  at a disposable registry.
- **Never-started VMs show plain `stopped`** (no `(worker-crash)` suffix) since
  `cdef58f` — `test:cli`/`test:ui` assertions encode this; don't "fix" them
  back.

## 6. Where the macOS evidence lives

- Mux deadlock regression test: `sandbox/test/mux-channel.unit.ts` (proven to
  fail 100% without the `cdef58f` fix, deterministic deadlock at exactly
  262144/1048576 bytes).
- Race repro harness (throwaway, outside the repo): a `net.Server` listener
  registration race demo confirming Node drops pre-listener `connection`
  events — the commit message of `afdd618` carries the conclusion; no repo
  artifact needed.
- Kept scratch dirs from failed runs (macOS, disposable):
  `/var/folders/.../T/worker-int-*`, `/tmp/vbrt-*` — safe to ignore/delete.

## 7. Open items beyond this retest

- **win32 release blocker (F9):** Smart App Control blocks unsigned
  self-built QEMU — unchanged, tracked in `docs/spike-strict-portability/RESULTS-windows.md`.
- **Snapshot support:** not implemented (QMP migration is a proposal only).
- After the Linux leg goes green, the branch is release-candidate material for
  Linux + macOS; the guest images should be rebuilt and re-hashed as the last
  step before tagging.
