# Manual Inspection Checklist — engine-decoupling / multi-VM

Branch: `feat/engine-decoupling-multi-vm` (pushed; results in section 7).
Date: 2026-12-17, results written back 2026-12-19.
Companion docs: `docs/designs/engine-decoupling-multi-vm.md` (design + P2 implementation
amendments), `2026-12-17_DRIFT_REPORT.md` (the 19 findings), `egm-artifacts/` (the EGM
review that produced them).

This is a pre-flight + walkthrough for a **human** to manually inspect the QEMU/multi-VM
rework on Linux, macOS, and Windows. Read section 2 first so you do not file documented
simplifications as bugs.

---

## 1. Verification status at a glance

| Check | Linux (KVM) | macOS | Windows |
|---|---|---|---|
| Umbrella `npm test` (17 fast suites) | ✅ run | ❌ not run | ❌ not run |
| `test:boot` (strict boot, by-id root) | ✅ run | ❌ not run | ❌ not run |
| `test:worker.integration` | ✅ run | ❌ not run | ❌ not run |
| `test:multi-vm-isolation` (4 VMs) | ✅ run | ❌ not run | ❌ not run |
| `test:egress:integration` | ✅ run (TLS override) | ❌ not run | ❌ not run |
| Electron app (`npm start`) | ❌ never run | ❌ never run | ❌ never run |
| by-id `root=` on aarch64 | ❌ not run | ❌ not run | n/a |

**Bottom line:** Linux x86-64/KVM is well covered. macOS and Windows have had **none** of
the drift-fix changes executed. The Electron GUI has not been launched at all in this effort
(the UI suite is a stub that does not exercise live VM lifecycle).

*(Snapshot as of 2026-12-17 — superseded for Linux and macOS by the results in section 7.)*

---

## 2. Read first — known-blocked and known-simplified

Do **not** file these as new bugs; they are deliberate or already documented.

### Hard blockers (will stop a manual pass)
- **Windows — Smart App Control / signing (spike F9).** Unsigned self-built QEMU is blocked
  at launch. A Windows pass needs the staged `resources/qemu/win32/` tree Authenticode-signed
  or SAC disabled, or the app dies before it runs. See `docs/spike-strict-portability/RESULTS-windows.md`.
- **Windows — control socket has no fallback.** The worker binds AF_UNIX on win32, which the
  design itself flags as *unverified for this use*; the loopback-TCP fallback was never built
  (deferred, section 5). If AF_UNIX misbehaves there is no path and no diagnostic.

### Known-simplified (documented in the design amendments)
- **Lock protocol:** the `worker.sock` bind + pidfile + liveness ping is the lock. The design's
  separate `O_EXCL` lockfile and post-bind nonce re-verify were **not** built. Residual
  pid-recycling race is accepted for v1 and named in the design.
- **Reconcile identity matcher:** matches the VM dir path in QEMU argv, **not** a nonce
  handle-match. Per-OS enumeration uses `/proc` (Linux), `ps` without `lsof` (macOS),
  `Get-CimInstance` (Windows) — functionally equivalent to the design's named mechanisms.
- **Umbrella fast set** is `test:unit` + `test:egress` + `test:share` + `test:cli`; the
  unit-level suites are files inside the `test:unit` chain, not top-level scripts.
- **Cloud-init 3× boot gate** is enforced on KVM/HVF only; TCG/WHPX boot times are logged,
  not gated.
- **Snapshots are not implemented** (design P1 deleted the v86-era surface).

---

## 3. Pre-flight per platform

Run these **before** the manual walkthrough. If a pre-flight step fails, stop and record it
as a platform finding rather than continuing.

### Linux (x86-64, KVM)
```sh
bash scripts/build-qemu.sh          # mandatory staged QEMU
cd sandbox && npm install && npm run images:all && npm run build
npm test                            # 17 fast suites
ACCEL=kvm npm run test:boot         # by-id root boot + workspace by-id mount
npm run test:worker.integration
ACCEL=kvm npm run test:multi-vm-isolation
```
If Electron's chrome-sandbox SUID helper is inconvenient, use `npm run start:no-sandbox`.

### macOS
```sh
bash scripts/build-qemu.sh          # native build
cd sandbox && npm install && npm run images:all && npm run build
# Apple Silicon (aarch64/HVF) — the by-id root change is UNVERIFIED here, smoke it first:
GUEST_ARCH=aarch64 ACCEL=hvf npm run test:boot:strict:portable
# Intel x86-64 (HVF):
ACCEL=hvf npm run test:boot
npm test
```
The single highest-risk item on macOS is the by-id `root=` (`virtio-vbroot`) resolving in the
initramfs. If `test:boot` reaches the login prompt, that risk is retired.

### Windows
```powershell
# SAC must be OFF for the self-built toolchain + QEMU (spike F9). Current Windows updates
# (spike host: 26H2) allow re-enabling SAC afterwards WITHOUT a clean install — the
# historical one-way penalty no longer applies (RESULTS-windows.md F9). Plan on
# temporarily disabling SAC during development; re-enable it when done.
# Enable Windows Hypervisor Platform (optional feature) for whpx.
# Node must be 24.x (engines >=24 <25, engine-strict). Node 26 is NOT usable:
# electron's install script silently produces a broken dist on Node 26 (spike F4;
# re-confirmed on Node 26.15.1 + electron 38.8.6 — only locales/ extracts, the
# electron binary is missing). Install 24 via scoop (nodejs-lts) or nvm-windows.
# Git Bash + MSYS2 UCRT64 (with git and diffutils) for the build scripts.
scripts\build-qemu.ps1              # via MSYS2
# npm run images:all now works on Windows (Docker Desktop only) — the rootfs→qcow2
# pipeline moved entirely into a container (spike F2/F3 fixed: no host tar, no
# host qemu-img, atomic image replacement). Copying sandbox/images/ from the Linux
# box remains a valid shortcut; it MUST contain the current root.qcow2.
cd sandbox; npm install; npm run build
npm test
# strict boot is parameterized by GUEST_ARCH/ACCEL:
$env:ACCEL="whpx"; npm run test:boot:strict:portable   # the Windows gate; tproxy deny must print 403
npm run test:qmp; npm run test:shutdown; npm run test:ui
```
Expect loopback-TCP transports for all QEMU chardevs (serial/QMP/pty/mux — named-pipe
chardev bug workaround, `core/transports.ts`). The **key unverified item** is the worker-era
AF_UNIX control plane: `worker.sock` (lock + RPC) and the port-forward sockets are plain
Unix sockets on win32 (Node supports AF_UNIX since Win10 1803, never exercised here). If
`vb start` hangs with `mux open timeout for 'rpc'` or worker.sock bind errors, capture
`worker.log` — that is the AF_UNIX boundary; the fallback would be named pipes (Node↔Node
only, unlike QEMU chardevs). `test:worker.integration` self-skips on win32 (fake QEMU is a
Node script + staged symlinks need elevation); `test:multi-vm-isolation` self-skips by
design. Verify `worker.sock` behaviour explicitly (section 2 blocker note predates the
transports split — the QEMU-side transports do have a win32 path; the control plane is the
open question).

---

## 4. Manual walkthrough (all platforms)

Use the `vb` CLI and the Electron app as the two peer clients of the per-VM workers.

### 4.1 `vb` CLI verbs
- [ ] `vb ls` — enumerate; shows one-line effective egress policy (`allowlist(N)` /
      `denylist(M)` / `OPEN`).
- [ ] `vb create <id> --workspace <dir> [--mem N] [--cpus N] [--egress allowlist:h1,h2|none] [--guest x86_64|aarch64]`
      — `--guest` selects the base image arch (aarch64 needs that base imported).
- [ ] `vb start <id>` — spawns a detached worker + connects. Confirm the VM outlives the CLI
      process (quit the terminal; `vb ls` still shows it running).
- [ ] `vb start <id>` again while running → refuses (exit 5).
- [ ] `vb attach <id>` / `vb logs <id> -f` — serial console + per-VM log tail.
- [ ] `vb ssh <id>` — debug SSH over the mux socket bridge.
- [ ] `vb rebuild <id>` on a **running** VM → refuses without `--force` (exit 5). With
      `--force` it runs the **full** stop-grace (not the 15 s registry kill) — watch a slow
      final flush complete.
- [ ] `vb rm <id>` on a running VM → refuses without `--force`; confirmation text states the
      VM is running and will be stopped.
- [ ] `vb doctor` — reconcile/repair pass; `--repair` runs `qemu-img check -r all`.
- [ ] Dirty-overlay gate: after an unclean host shutdown, `vb start` refuses until
      `vb doctor --repair` passes or `--allow-unclean` is passed.

### 4.2 Electron app (`npm start`) — never exercised in this effort
- [ ] App enumerates VMs from the state dir (reconcile-on-touch); shows VM list, egress
      summary, serial console, start/stop gating.
- [ ] Quitting Electron does **not** stop a running VM (workers are detached).
- [ ] VM conditions (e.g. a port-forward bind failure) surface in the UI, not only in logs.

### 4.3 Egress / containment
- [ ] Guest boots `-nic none` (no NIC). All egress rides the mux tunnel through `EgressProxy`.
- [ ] Allowlist/denylist host filtering; port policy; per-session token auth (407/401 on bad token).
- [ ] Optional MITM (`enableMitm`) injects secrets for matched hosts; guest CA installed via fw_cfg.
- [ ] Port forwards bind per-VM Unix sockets (socket inversion); `protocol: "udp"` rejected at config load.

### 4.4 Per-VM log attribution (new tagged logger)
- [ ] Each worker log line carries `[vm:<id>][subsystem]`; one VM's log is free of another's id.
- [ ] Operation-id trail (`op=<id>`) is greppable in the per-VM `worker.log`.

### 4.5 Multi-VM (Linux/KVM has the automated suite; spot-check elsewhere)
- [ ] Several VMs concurrently: distinct sockets/ports, egress isolation, disk isolation.
- [ ] Crash one worker's QEMU → reconcile reaps the orphan; the others keep serving.

---

## 5. Deferred (bucket C) — not implemented, expect gaps
- **Peer-credential uid check** (`SO_PEERCRED`/`LOCAL_PEERCRED`) on control-socket accept —
  needs a native dep; today enforcement is 0700 dirs + 0600 socket mode only.
- **Windows loopback-TCP control-socket fallback** + Windows worker-era verification evidence.
- **Nightly CI workflow** for `test:worker.integration` / `test:multi-vm-isolation` — needs a
  self-hosted KVM runner; only the push/PR fast job (`ci.yml`) exists.

---

## 6. When filing a finding, capture
- Platform + guest arch + accelerator (`kvm`/`hvf`/`whpx`/`tcg`).
- Exact command + full error, and the relevant `[vm:<id>]` log lines.
- Whether it reproduces on Linux (the only platform with automated coverage) — a Linux repro
  is far more actionable than macOS/Windows-only.
- Whether it maps to a section-2 known-simplified item (if so, it is expected, not a bug).

---

## 7. Results (written back 2026-12-19)

### 7.1 Linux walkthrough (x86-64, KVM) — 2026-12-18, base `7b7083f`
All of §4.1–§4.5 executed by hand and **passed**: egress allowlist enforcement, `-nic none`
verified, PID-1-clean mountinfo (after `7b7083f` PrivateMounts fix), sync both directions,
exit-5 refusal contracts, rebuild flush, orphan reap, `vb doctor`, Electron as peer client
(quit never stops a VM). Five consecutive graceful stops: `stopped(user-stop)` at ~7.1 s
with workspace flush intact, no `workspace-sync` timeout.

Defects the walkthrough uncovered — all fixed, all with regression tests:
- `vb create` refused in a TTY instead of prompting at the workspace-conflict gate →
  now prompts (`8d32741`).
- `vb __sshbridge` dumped a Node stack trace on failure → clean one-line error (`8d32741`).
- **Blocked curl killed the whole worker** (dropped every ssh forward + share): a peer
  RESET for an already-detached stream hit `destroy(err)` with no `'error'` listener →
  unhandled `'error'` (`6fc3a4f`, host + guest fix; guest fix needs the image rebuild).
- tproxy-path policy denies reset silently; plaintext-HTTP clients now get a real
  `403` + reason body (`6fc3a4f`). TLS/raw clients keep the reset (correct).
- The `stopped(user-stop)` seen once during the walkthrough was traced to a Stop-button
  click (Electron quit never stops VMs) — not a defect.

### 7.2 macOS leg (Apple M4 Pro, aarch64/HVF) — 2026-12-19, base `b381125`
Full gate green — matrix and details in `docs/HANDOVER-linux-retest.md` §3. Two fixes
landed there: `afdd618` (worker accepted `worker.sock` connections before the RPC listener
was registered → dropped frames → `mux open timeout for 'rpc'`; queued pre-listener
connections instead — real product bug, macOS-reproducible 3/3) and `b381125`
(test-only pty fallback chain for the interactive-gate test).

### 7.3 Linux retest gate — 2026-12-19, base `7733e8f`
Guest image rebuilt with both daemon fixes (`unacked` u64 + POLLHUP-after-FIN):
`root.qcow2` sha256 `a1065de0…`.

| Suite | Result |
|---|---|
| `npm test` (17 fast suites) | ✅ green |
| guest-mux cargo unit + `test:guest-mux` integration | ✅ green |
| `test:egress:integration` (TLS override) | ✅ green |
| `test:qmp` | ✅ green |
| `test:worker.integration` ×3 (`afdd618` race check) | ✅ 3/3 green |
| `test:shutdown` (tsx part) | ✅ green |
| `test:shutdown.electron.js` | ✅ green via `--no-sandbox` (dev box lacks the SUID helper; use `sudo chown root:root … && chmod 4755` to run the plain script) |
| `test:multi-vm-isolation` (4 VMs, KVM) | ✅ green — mux RTT under 8-way load ≤ 2× baseline, crash-reap survived |
| `test:ui:no-sandbox` | ✅ green |
| `test:boot` (default tcg) | ✅ green |
| `ACCEL=kvm test:boot:strict` | ✅ green — tproxy deny prints **403** |
| `ACCEL=tcg test:boot:strict` | ✅ green — pc mapping boots, tproxy deny prints **403** |
| `GUEST_ARCH=x86_64 ACCEL=kvm test:boot:strict:portable` | ✅ green — base + workspace image sha guards unchanged |

**Windows: not attempted** — section-2 blockers (SAC/signing, no control-socket fallback)
stand. After the last two boot paths go green, the branch is release-candidate material for
Linux + macOS; rebuild + re-hash guest images as the last step before tagging.
