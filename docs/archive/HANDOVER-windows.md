# Handover: Windows leg of the engine-decoupling gate (first worker-era pass)

**Branch:** `feat/engine-decoupling-multi-vm`
**HEAD at handover:** `a715020`
**You are here to:** run the first full verification of the worker-era engine on
Windows (win32, WHPX). The only prior Windows evidence
(`docs/spike-strict-portability/RESULTS-windows.md`) predates the entire worker
rework — nothing in the current control plane (`worker.sock` lock + RPC, `vb`
CLI, port-forward sockets, the hardened mux channel, the fixed guest daemon)
has ever executed on Windows. Read this top to bottom before running anything.

## 0. Current status

- **macOS leg: DONE** — full gate green on Apple M4 Pro (aarch64/HVF) at
  `b381125`; details in `HANDOVER-linux-retest.md` §3.
- **Linux leg: DONE** — full gate green on KVM at `7733e8f` plus walkthrough
  results in `docs/manual-inspection-checklist.md` §7.
- **Windows leg: OPEN (you).** Deliverables, in priority order:
  1. `test:worker.integration` — the win32 path is **brand new** (staged
     node.exe copy + TCP fake QEMU + spawn hook, `a715020`); it has never run
     anywhere. If it fails, suspect the staging/hook before the product.
  2. `test:boot:strict:portable` with `ACCEL=whpx` — the Windows boot gate.
     The tproxy-deny step must print **403** (pre-`6fc3a4f` it showed `000`).
  3. The **AF_UNIX control plane** — the key unknown this whole leg exists to
     answer (§4 item 1), via the manual walkthrough
     (`manual-inspection-checklist.md` §4).
  4. The rest of the gate (§3) for completeness.

## 1. What you inherit since the spike (newest first)

| Commit | What | Windows relevance |
|---|---|---|
| `a715020` | win32 worker-suite support (`VALENCEBOX_TEST_QEMU_NODE_SCRIPT` hook, TCP-capable fake QEMU, node.exe staging); containerized `build-guest.sh` (spike F2/F3 fixed — `npm run images:all` now works on Windows); SAC/Node facts corrected | direct |
| `92f2fb3` | `windowsHide` on worker spawn; concrete Windows preflight | direct |
| `56e3a82` | Linux + macOS results written into the checklist | context |
| `7733e8f`–`b381125` | macOS round: **`afdd618` is a real product fix** — worker queued nothing before its RPC listener existed → dropped frames → `mux open timeout (30000ms) for 'rpc'`. If you see that timeout, check `worker.log` for the `rpc op=… vm.hello` line: absent = accept-path issue (this bug regressing), present = different bug | direct |
| `6fc3a4f` | quiet RESET on detached streams (worker no longer dies on a blocked curl), tproxy deny = 403 for plaintext, guest POLLHUP-after-FIN fix | needs current images |
| `8d32741` | `vb create` interactive gate; clean `__sshbridge` errors | walkthrough |
| `0b4e92c`/`cdef58f` | mux credit fixes (u64, read()-path grants), win32 ProxyCommand quoting (`%%` doubling, cmd.exe quoting), BOOT_NEVER plain `stopped`, Electron `VALENCEBOX_STATE_DIR`/`RUNTIME_DIR` support | direct |
| `7b7083f` | guest davfs PrivateMounts isolation (guest-side) | images |

## 2. Environment setup (order matters)

1. **SAC: temporarily Off.** Windows Security → App & browser control → Smart
   App Control → Off (immediate, no reboot). On current Windows this is
   reversible without a clean install (spike F9) — **turn it back On when the
   leg is done**; the unsigned staged QEMU will be blocked again, which is the
   known release blocker (§7).
2. **Node 24.x — not 26.** `engines` is `>=24 <25` with `engine-strict`, and
   that pin is load-bearing: electron's install script silently produces a
   broken dist on Node 26 (spike F4, re-confirmed on 26.15.1 + electron
   38.8.6: only `locales/` extracts, no `electron` binary). Use
   `scoop install nodejs-lts` or nvm-windows.
3. Enable **Windows Hypervisor Platform** (optional feature), reboot.
4. Install **Git Bash**, **MSYS2 UCRT64** (with `git` and `diffutils`),
   **Docker Desktop**, and an `openssl` on PATH (for `test:egress:integration`).
5. `scripts\build-qemu.ps1` → stages `sandbox/resources/qemu/win32/`
   (`qemu-system-x86_64.exe`, `qemu-img.exe`, UCRT DLLs, `pc-bios/`,
   `MANIFEST.json`). No system-QEMU fallback exists anywhere.
6. **Guest images** — two options:
   - `npm run images:all` (works now — the rootfs→qcow2 pipeline runs entirely
     in Docker containers; requires Docker Desktop), or
   - copy `sandbox/images/` from the Linux box (x86-64 assets are
     host-independent). Current Linux digests: `root.qcow2`
     `7a446beb314b6c7f6069d1c09f5171bc0981dd7b7d6cf9f6077d08ba949ca948`.
   Stale images silently produce confusing mux failures — verify
   `base-manifest.json` matches the files you got.
7. `cd sandbox && npm install && npm run build`.

## 3. Gate checklist (Windows)

All commands from `sandbox/`:

```powershell
npm test                                   # 17 fast suites
npm run test:worker.integration            # NEW win32 path — run 3×
cargo test --release --manifest-path guest/guest-mux/Cargo.toml   # if rustup present
npx tsx test/guest-mux.integration.ts      # needs the cargo build above
NODE_TLS_REJECT_UNAUTHORIZED=0 npm run test:egress:integration    # test-only override
npm run test:qmp
$env:ACCEL="whpx"; npm run test:boot:strict:portable              # THE Windows gate
npm run test:boot                          # default tcg (pc mapping)
npm run test:shutdown
npm run test:ui
```

`test:multi-vm-isolation` self-skips (Linux/KVM by design). Then walk
`manual-inspection-checklist.md` §4 manually — §4 item 1 below is the point.

Expected on green: `ALL * PASSED` per suite; strict boot's tproxy-deny prints
**403**; never-started VMs show plain `stopped` (no `(worker-crash)` suffix —
`cdef58f`, don't "fix" it back).

## 4. Key unknowns — capture evidence either way

1. **AF_UNIX control plane (the headline question).** `worker.sock` (per-VM
   lock + RPC) and the port-forward sockets (`<runtimeDir>/<name>.sock`) are
   plain Unix sockets on win32 — Node supports AF_UNIX since Win10 1803, but
   this was never exercised. Verify explicitly:
   - `vb create` + `vb start` → worker binds `worker.sock` under
     `%LOCALAPPDATA%\valencebox\run\<id>\`; `vb ls`/`vb attach`/`vb ssh`
     connect through it.
   - Kill the worker hard (`taskkill /F`) → `vb start` again must handle the
     stale socket file (Windows cannot unlink a bound socket the way POSIX
     does — this is a plausible failure point).
   - `vb ssh <id>` end-to-end (exercises the forward socket + the `cdef58f`
     win32 ProxyCommand quoting — also untested).
   Failure signatures: `mux open timeout (30000ms) for 'rpc'` (see §1
   `afdd618` note), `EADDRINUSE`/`EACCES`/`ENOENT` on `worker.sock`, zombie
   client sockets. **Plan B if AF_UNIX is broken:** named pipes
   (`\\.\pipe\…`) for worker.sock + forwards — Node↔Node only, so the QEMU
   chardev named-pipe bug does not apply. Capture `worker.log` either way.
2. **New win32 worker-suite path.** Staged `qemu-system-x86_64.exe` is a copy
   of node.exe; the fake runs via `VALENCEBOX_TEST_QEMU_NODE_SCRIPT` and binds
   loopback TCP for `-qmp tcp:…` / `socket,…,port=…` specs. If the suite fails
   at staging or the fake never answers, check the hook env actually reached the
   worker (`sanitizeWorkerEnv` is a denylist — it passes).
3. **Detached worker survival.** Workers spawn `detached` + `windowsHide`;
   verify the VM outlives the closing terminal (`vb start`, close terminal,
   `vb ls` still running) — Windows console-attachment semantics differ from
   POSIX.
4. **Firewall.** All QEMU chardevs are loopback TCP on win32. The spike saw no
   prompts; confirm none appear (Domain/Private/Public profiles).
5. **Reconcile enumeration.** `Get-CimInstance` QEMU discovery + orphan reap
   after `taskkill /F` on the QEMU pid.

## 5. Known sensitivities / gotchas

- Boot suites delete their entire `SCRATCH` on cleanup — omit `SCRATCH` or use
  a disposable dir, never a project or shared temp root.
- `NODE_TLS_REJECT_UNAUTHORIZED=0` is for `test:egress:integration` only.
- Keep VM ids short — state/runtime paths live under `%LOCALAPPDATA%` and
  AF_UNIX paths have length limits.
- `test:egress` no longer needs `C:\tmp` (spike F1 fixed — tests use
  `os.tmpdir()`).
- Never leave a stray file named `electron.exe` (or any bin name) in
  `sandbox/` — cmd.exe resolves it before `node_modules\.bin` (spike F7).
- When done: **re-enable SAC** and note that the staged QEMU is then blocked
  again (expected — release blocker F9).

## 6. Where results live

Write the Windows column back into `docs/manual-inspection-checklist.md`
(§7 — add a `7.4 Windows leg` block with environment, matrix, and any defects
found; update the §1 table). File findings per checklist §6 (platform +
accel + exact command + `[vm:<id>]` log lines + Linux-repro status).

## 7. Open items beyond this leg

- **win32 release blocker (F9):** unsigned self-built QEMU is blocked by SAC on
  end-user machines; a release needs Authenticode signing of the staged
  `resources/qemu/win32/` tree or a documented SAC-off requirement. Out of
  scope here (SAC is off for this dev pass).
- **Snapshots:** not implemented anywhere.
- If the AF_UNIX control plane holds and the gate goes green, Windows joins
  Linux + macOS as verified for the eventual PR/RC conversation.
