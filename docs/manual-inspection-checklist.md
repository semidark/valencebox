# Manual Inspection Checklist — engine-decoupling / multi-VM

Branch: `feat/engine-decoupling-multi-vm` (34 commits ahead of `origin/main`, not pushed).
Date: 2026-12-17.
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
scripts\build-qemu.ps1              # via MSYS2
# Resolve the SAC/signing question FIRST (section 2) or nothing will launch.
cd sandbox; npm install; npm run images:all; npm run build
npm test
# strict boot is parameterized by GUEST_ARCH/ACCEL:
#   $env:ACCEL="whpx"; npm run test:boot:strict:portable
```
Expect the control socket to use loopback-TCP transports on Windows; verify `worker.sock`
behaviour explicitly (section 2 blocker).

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
