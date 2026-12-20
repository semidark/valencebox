# Manual Inspection Checklist — engine-decoupling / multi-VM

Branch: `feat/engine-decoupling-multi-vm` (pushed; results in section 7).
Date: 2026-12-17, results written back 2026-12-19.
Companion docs: `docs/designs/engine-decoupling-multi-vm.md` (design + P2 implementation
amendments), `docs/archive/2026-12-17_DRIFT_REPORT.md` (the 19 findings),
`docs/archive/egm-artifacts/` (the EGM review that produced them). The pre-merge
handovers live in `docs/archive/HANDOVER-*.md` (results folded into section 7).

This is a pre-flight + walkthrough for a **human** to manually inspect the QEMU/multi-VM
rework on Linux, macOS, and Windows. Read section 2 first so you do not file documented
simplifications as bugs.

---

## 1. Verification status at a glance

| Check | Linux (KVM) | macOS | Windows |
|---|---|---|---|
| Umbrella `npm test` (17 fast suites) | ✅ run | ✅ run (§7.6) | ✅ run (§7.4) |
| `test:boot` (strict boot, by-id root) | ✅ run | ✅ HVF ×2 + TCG re-gate at fix (§7.6) | ✅ run (whpx, §7.4) |
| `test:worker.integration` | ✅ run | ✅ run (§7.6) | ✅ run ×3 (§7.4) |
| `test:multi-vm-isolation` (4 VMs) | ✅ run | ⏭️ self-skips by design | ⏭️ self-skips by design |
| `test:egress:integration` | ✅ run (TLS override) | ✅ run (TLS override, §7.6) | ✅ run (TLS override, §7.4) |
| Electron app (`npm start`) | ❌ never run | ❌ never run (`test:ui` stub ✅ §7.6) | ❌ never run (`test:ui` stub ✅) |
| by-id `root=` on aarch64 | ❌ not run | ✅ run (HVF reaches login, §7.6) | n/a |

**Bottom line (updated 2026-12-19):** Linux x86-64/KVM is well covered (§7.3, re-gated at
`149c301` — §7.5). The Windows gate is green (§7.4), with the remaining F9 signing blocker.
macOS has been re-verified at HEAD (§7.6): the aarch64/HVF gate is green and the by-id `root=`
risk is resolved, but host→guest workspace sync is subject to an intermittent stall once
unison's mtime-skip arms — confirmed unison×davfs2 deadlock, guest-side, cross-platform
(§7.5 / §7.6), fixed by the `workspace-sync.sh` heartbeat in `b9ca436`. The Electron GUI
has never been launched in this effort (the UI suite is a stub that does not exercise the
live VM lifecycle).

*(Snapshot as of 2026-12-17 — superseded for Linux and macOS by the results in section 7,
and for Windows by §7.4: the win32 gate is now green, with a named-pipe control plane
replacing the AF_UNIX assumption flagged below. Linux was re-gated at `149c301` after the
Windows-leg commits — §7.5; macOS was re-verified at `b65c294` — §7.6 (earlier macOS legs:
§7.2 at base `b381125`). The portable host→guest sync stall root-caused in §7.5/§7.6 is
fixed by the davfs2/unison cache-coherence heartbeat in `b9ca436`.)*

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
  **Resolved 2026-12-19:** Node/libuv has no AF_UNIX on Windows at all (§7.4); the control
  plane now uses named pipes on win32 via `core/sock.ts`.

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
**Update (2026-12-19):** the "AF_UNIX since 1803" claim is false for Node/libuv — bind/connect
on `.sock` paths fails `EACCES` on win32. The control plane now uses named pipes
(`core/sock.ts`, §7.4), `test:worker.integration` runs on win32 (no self-skip), and the
paragraph above is kept as historical context only.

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
Full gate green — matrix and details in `docs/archive/HANDOVER-linux-retest.md` §3. Two fixes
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

**Windows gate green — §7.4.** The remaining Windows release blocker is spike F9 signing
(SAC was disabled for the §7.4 run and must be re-enabled; a release needs Authenticode on
the staged `resources/qemu/win32/` tree). Rebuild + re-hash guest images as the last step
before tagging.

### 7.4 Windows leg (win32 x86-64, WHPX) — 2026-12-19, base `3325546` + win32 fixes

Environment: Windows build 26300, Windows Hypervisor Platform, self-built QEMU 11.1.4
(`resources/qemu/win32`, WHPX init verified), Node 24.24.0 (scoop `nodejs-lts` is 26 —
unusable per spike F4, re-confirmed), SAC disabled for the run, guest images rebuilt at
HEAD via Docker Desktop (`vb create` base `0338bc6061c0`).

**Headline — the §4 AF_UNIX unknown: answered, and the named-pipe fallback (the deferred
"Plan B") is now implemented.** Node/libuv has **no AF_UNIX support on Windows**: `net`
listen/connect on a filesystem `.sock` path fails `EACCES` on every path tried (Node
24.24.0 and 26.5.0, libuv 1.52.1). Root cause: libuv `src/win/pipe.c` `uv_pipe_bind2`
maps the bind to `CreateNamedPipeW`; a filesystem path yields
`ERROR_PATH_NOT_FOUND`/`ERROR_INVALID_NAME` → `UV_EACCES`. ("Node supports AF_UNIX since
Win10 1803" is an OS/.NET capability, not a libuv one — the OS does support AF_UNIX; Node
does not surface it.) The control plane now uses `controlSocket()` (`src/core/sock.ts`):
POSIX `<runtimeDir>/<name>.sock`; win32 `\\.\pipe\valencebox-<sha256(runtimeDir)[0:16]>-<name>`.
Lock semantics preserved: libuv binds with `FILE_FLAG_FIRST_PIPE_INSTANCE` (second bind →
`EADDRINUSE`), and pipes vanish with the process — no stale-file case. All call sites
repointed: worker lock + RPC, port-forward sockets, `vb __sshbridge`, reconcile probe and
stale-socket cleanup.

| Suite | Result |
|---|---|
| `npm test` (17 fast suites) | ✅ green (win32 skips: `reconcile.unit` by design; pty-gate test has no win32 pty helper) |
| `test:worker.integration` ×3 | ✅ 3/3 green — first win32 runs; needed the fixes below (it no longer self-skips) |
| guest-mux cargo unit | ✅ green in `rust:1-alpine` (the crate is POSIX-only — cannot compile on a win32 host) |
| `test:guest-mux` integration | ⏭️ self-skips (Linux daemon binary); covered end-to-end by the boot suite |
| `test:egress:integration` (TLS override + Git-bash openssl) | ✅ green |
| `test:qmp` | ✅ green (whpx detected, QMP handshake, clean stop) |
| `ACCEL=whpx test:boot:strict:portable` | ✅ green — microvm/WHPX boot to login 45.9 s, `-nic none`, tunnel + share + sync, tproxy deny prints **403**, real ssh login over the mux forward, base/workspace image shas unchanged |
| `test:boot` (`ACCEL=whpx`) | ✅ green — login 44.1 s, fw_cfg share read, sync round-trips |
| `test:shutdown` | ✅ green |
| `test:ui` | ✅ green (stub contract; live Electron app still not exercised) |
| `test:multi-vm-isolation` | ⏭️ self-skips by design (Linux/KVM suite) |

Defects found and fixed on win32 (product code):
- **AF_UNIX control plane** — see headline; win32-only.
- **`findNodeBinary` missed `Path`** (win32 env-key case): a spread copy of `process.env`
  keeps the stored casing, so the strict `env.PATH` lookup found nothing and workers
  refused to spawn. PATH is now resolved case-insensitively (`core/client.ts`). win32-only.
- **`PtyChannel` dropped its socket error handler on connect** and never installed a
  replacement → force-killing QEMU on win32 (TCP loopback delivers RST where POSIX unix
  sockets deliver a clean EOF) crashed the worker with an unhandled `'error'` ECONNRESET
  before it could record `failed(qemu-exit)`. Latent on all platforms; win32-reproducible.
- **QEMU spawn is now `detached: true` (+`windowsHide`) on win32**: a non-detached child
  dies with the worker on `TerminateProcess`, so the orphan-reap design could never fire
  on win32 and reconcile's CIM enumeration never saw the QEMU. win32-only.
- **`enumerateQemuWindows` strips the double quotes** CIM keeps in `CommandLine`, so
  argv[0] matches the staged-QEMU reap guard. win32-only.
- **WHPX auto-detect probe was a startup-speed race → silent TCG fallback** (found in the
  first live `npm start`/`vb` session, not by the suites — every gate run passed `ACCEL`
  explicitly, which bypasses the probe). `checkWhpx` ran `-accel whpx -machine none` and
  read "alive at 300 ms" as available; but `-machine none` never initializes the accel
  (x86 fail-fast aborts the X86_MACHINE cast at 317–394 ms), so the probe measured process
  startup and flipped to a false negative on warm caches — the VM then booted under
  `tcg,thread=multi` (multi-minute boot) with only a log line to show for it. Fixed: probe a
  real machine held in prelaunch with `-incoming defer` (working accel → never exits;
  unavailable accel → non-zero exit in ~150 ms). win32-only; Linux-repro: n/a.
- **WHPX boot spent ~30 s in the initramfs resume probe** (found via the live app: ~45 s to
  login even with WHPX active; `systemd-analyze` said 32.9 s "kernel", but dmesg showed the
  kernel silent from `Run /init` (1.2 s) to root mount (32.5 s) — the initramfs counts as
  "kernel" time). `break=mountroot` on the serial console localized it:
  `scripts/local-premount/resume` (Ubuntu hibernation probe) burned 31 s
  (`Gave up waiting for suspend/resume device`) while `wait-for-root`, `fsck` and the mount
  itself all measured 0 s. The guest has no swap and no `resume=` cmdline, but the script
  still runs its device-wait loop; on KVM the same probe gives up in ~2 s, on WHPX it burns
  the full timeout. Fixed: `noresume` added to the profile `kernelCmdline`
  (`core/guest-profile.ts`) — verified in the break-shell (`RESUME_TOOK=0`) and end-to-end:
  `mytest1` boot 37.6 s → **7.1 s** (kernel phase 32.9 s → 2.2 s). All platforms benefit;
  the VM can never hibernate-resume anyway (disposable disks).
- **`vb ssh` never passed the debug key**: it relied on ssh's default identity search, so
  with no `~/.ssh/config` entry for `<vm-id>` the guest rejected publickey auth (the manual
  walkthrough had used the explicit `-i images/vm-debug` recipe). `verbSsh` now passes
  `-i <imagesDir>/vm-debug -o IdentitiesOnly=yes`. All platforms.

Review follow-ups (post-gate review, same day): win32 rebind after a dead-worker
`EADDRINUSE` now retries with backoff (the pipe name can stay registered briefly after
`TerminateProcess`; a single immediate re-listen could fail with no recovery); `checkWhpx`
memoizes its probe per process (was up to 2×1.5 s of blocked event loop per start);
`enumerateQemuWindows` now splits CommandLine with a CommandLineToArgvW-equivalent parser
(whitespace split mangled quoted paths containing spaces); `noresume` also added to the
aarch64 profile cmdline. **Named-pipe DACL exposure closed with protocol auth, not docs:**
every control connection must present the worker's 0600-pidfile nonce in `vm.hello` before
ANY request (`authNonce` in `core/mux-rpc.ts`, timing-safe compare, `vm.stop` included —
the mismatch escape hatch survives because mismatch is only reachable post-auth). On win32
this is the actual boundary (libuv has no per-pipe SDDL hook); on POSIX it is
defense-in-depth behind the 0600 socket. Measured cost: ~330 ns per connection, zero
per-byte crypto on streams. Unit + worker-integration coverage added; `HARDENING.md`
rewritten accordingly.

Test-side win32 fixes: `registry.unit` (NTFS ignores mkdir mode → skip the 0700 assert; no
`sleep` binary → spawn `node -e`; fake worker socket via `controlSocket`); `cli.test`
(`qemu-img.exe`, pty-gate skip, cmd.exe ProxyCommand quoting); both boot tests
(`forwardSocketPath` for the ssh forward, and the ProxyCommand was built with
`JSON.stringify`, which doubles the backslashes of `\\.\pipe\` paths → ssh
`Connection closed by UNKNOWN port 65535`; now cmd.exe-style double quotes);
`worker.integration` (pipe-aware liveness probes, `qemu-img.exe` + sibling-DLL staging,
scratch-cleanup retry against lingering file handles).

One timing note (not a defect): right after `TerminateProcess`, `kill(pid, 0)` can briefly
answer `EPERM`, which the registry's `pidAlive` reads as *alive* (fail-safe). The suite now
waits for the registry itself to stop reporting a live worker before demanding the reap —
the same eventual consistency a real client's reconcile-on-touch has.

Manual walkthrough (§4.1 + §4.3–§4.5 spot checks) — all passed over named pipes:
`vb create/start/ls`; the worker outlived the spawning CLI process; `vb attach` gave an
interactive serial console (`root@m1:~#`); a plain `ssh` login via the `__sshbridge`
ProxyCommand worked; workspace sync verified both directions (host→guest and guest→host);
`taskkill /F` on the worker → the next `vb ls` enumerated the orphan QEMU via CIM, reaped
it, and recorded `stopped(reaped)`; `vb stop`/`vb rm` clean. No Windows Firewall prompt was
observed (every host↔guest transport is loopback TCP or a named pipe). Not exercised:
`vb rebuild --force` slow-flush watch and the dirty-overlay gate (both covered by
`test:cli`), and a full `npm start` Electron session.

**Post-gate delta (merged without a Windows re-run, decision recorded 2026-12-20):**
since this leg passed at `149c301`, the only non-doc changes to land are (a) the
host→guest sync-stall fix in `workspace-sync.sh` (`b9ca436` — guest-side heartbeat,
host-agnostic: verified Linux 6/6 + macOS TCG/HVF re-gates at the fix HEAD, §7.5/§7.6)
and (b) failure-path diagnostics in `test/boot-strict-portable.test.ts` (`751fea7`/
`082df5d` — pass-path behavior unchanged). No win32 host-side code changed. This pass
also ran the **pre-fix image**, so its sync-green was subject to the same pass-2 timing
race §7.5 root-causes; the fix removes that race, making the Windows sync evidence
structurally stronger at `e74207e` than at `149c301`.

### 7.5 Linux re-verification at `149c301` — 2026-12-19 (post-Windows-leg delta)

The Windows-leg commits (`51df115`–`149c301`) touch cross-platform code the Linux
gate at `7733e8f` never executed: nonce-auth RPC (now enforced on ALL platforms,
`worker-main.ts` sets `authNonce` unconditionally), `noresume` on both profile
cmdlines, `PtyChannel` post-connect error handler, `vb ssh -i vm-debug`, and the
guest Dockerfile fixes (`8757fca`). Full re-gate on this box (Ubuntu 24.04,
KVM, self-built QEMU 11.1.4), guest images **rebuilt with the new Dockerfile**
(`root.qcow2` sha256 `ed5d0a59c000e57d07e1fa1d086ae1413776315e217bcac7753b379e392b6e98`):

| Suite | Result |
|---|---|
| `npm test` (17 fast suites) | ✅ green (nonce-auth units included) |
| `test:worker.integration` ×2 | ✅ green — nonce-auth over AF_UNIX |
| guest-mux cargo unit + `test:guest-mux` integration | ✅ green |
| `test:egress:integration` (TLS override) | ✅ green |
| `test:qmp` | ✅ green |
| `ACCEL=kvm test:boot` | ✅ green — sync round-trips, base image sha guards unchanged |
| `ACCEL=kvm test:boot:strict` | ✅ green — login **7.2 s** (`noresume` benefit on KVM), tproxy deny **403** |
| `ACCEL=tcg test:boot:strict` | ✅ green — login 82.2 s, tproxy deny **403** |
| `GUEST_ARCH=x86_64 ACCEL=kvm test:boot:strict:portable` | ⚠️ 4/7 early runs stalled — root-caused and fixed below |
| `test:shutdown` (tsx + electron `--no-sandbox`) | ✅ green |
| `test:ui:no-sandbox` | ✅ green |
| `test:multi-vm-isolation` (4 VMs, KVM) | ✅ green |

**Intermittent defect (fixed): portable host→guest sync stall — root cause pinned.**
Early runs failed with `host file never appeared in guest /workspace within 180000ms`:
unison was running and logged "Nothing to do" for the whole window, and the share
server logged **zero PROPFINDs** after the initial passes. (The earlier note here
claimed a Run-4 ssh probe saw a stale davfs2 listing — that probe ran in the **init
mount namespace**, where `/host-workspace` is not mounted at all (`PrivateMounts=yes`),
so the davfs2 "cache mode after keep-alive stall" theory it fed was invalid.)

The cause is a **cache-coherence deadlock between unison 2.53.3 `dirFastCheck`
and davfs2 1.7.0's attribute cache** — independently root-caused on macOS
aarch64/TCG in §7.6:

1. From its 2nd pass, unison skips `opendir()` on a directory whose `stat()`
   mtime+inode match its archive (`update.ml:dirContentsClearlyUnchanged`; the
   dirChangeFlag is dirStamp+inode, `props.ml`). Pass 2 is therefore the **last full
   scan** of `/host-workspace`.
2. davfs2 `dav_getattr` never refreshes a directory's cached mtime on `stat` (it
   only issues a PROPFIND when `node->utime == 0`, or on `opendir`/`lookup`).
3. Deadlock: unison won't `opendir` because davfs2's frozen stat says "unchanged";
   davfs2 never PROPFINDs because nobody `opendir`s. A host file created after
   pass 2 is invisible **forever**.

Evidence: deterministic repro (write 8 s after pass 1's "Nothing to do" → stalls
with zero PROPFINDs; `nsenter -t $(systemctl show workspace-sync -p MainPID --value)
-m ls -la /host-workspace` unstucks it in 2 s — opendir → PROPFIND → mtime refresh →
unison rescans). A Docker stealth test (create file + restore parent dir mtime)
showed stock unison misses it while `-fastcheck false` catches it, isolating the
mechanism. The original 4-fail/29-pass pattern was a race: whether the test's
`host-to-guest.txt` write landed before unison's pass 2 finished; slow boots
(7.2–7.6 s) lost. This was a **real product bug** — any host file edit after boot
was invisible to the guest until something touched the davfs dir.

**Fix** (`guest/usr/local/libexec/workspace-sync.sh`): a heartbeat loop that runs a
plain `ls /host-workspace` (opendir only) every 2 s, forcing one cheap PROPFIND per
cycle so davfs2's root mtime stays honest and unison's dirFastCheck can never
freeze. Plain `ls` (not `ls -la`) keeps it O(1): `ls -la` stats every child and
davfs2 PROPFINDs each one — O(n) per cycle on large workspaces. `-fastcheck false`
was rejected: it re-digests every file every pass over WebDAV. `shutdown-flush.sh`
is unaffected (one-shot unison with a rebuilt archive = full scan). Host→guest
sync latency is now bounded at ~4 s (2 s heartbeat + 2 s unison repeat).

Verified: the deterministic repro now syncs naturally at +4 s with no rescue, and
`GUEST_ARCH=x86_64 ACCEL=kvm test:boot:strict:portable` passed **6/6 consecutive
runs** on the rebuilt image. `guestSyncDiag` (`751fea7`) remains in the test as
failure-time evidence.

### 7.6 macOS re-verification (Apple M4 Pro, aarch64) — 2026-12-19, base `b65c294` (one docs commit past `149c301`)

Full macOS gate re-run per `docs/archive/HANDOVER-macos-reverify.md` on a freshly built tree: `dist`
rebuilt from HEAD (20:04) after the historical failure window, guest image
`ubuntu24.04-2026.12.19` rebuilt + sha-verified (root.qcow2 `4f4b4c15…`), base/workspace image
shas unchanged across every portable boot run. Environment: macOS 27.2.1 (26B131), Apple M4
Pro, Node v24.24.0, self-built QEMU 11.1.4.

| Suite | Result |
|---|---|
| `npm test` (17 fast suites) | ✅ green |
| guest-mux cargo unit + `test:guest-mux` integration | ✅ green |
| `test:egress:integration` (TLS override) | ✅ green |
| `test:qmp` | ✅ green |
| `test:worker.integration` | ✅ green at HEAD — all phases; the pre-`afdd618` phase-5 `mux open timeout for 'rpc'` hang does not reproduce (verified on a live 5-phase run) |
| `test:shutdown` | ✅ green |
| `test:ui` | ✅ green (stub contract; live Electron app still not exercised) |
| `test:multi-vm-isolation` | ⏭️ self-skips by design (Linux/KVM suite) |
| `GUEST_ARCH=aarch64 ACCEL=hvf test:boot:strict:portable` | ✅ green ×2 — boot-to-login 2.1 s, `-nic none`, tunnel + share + **sync both directions** (~2–9 s), tproxy deny prints **403**, real ssh login over the mux forward, image shas unchanged |
| `GUEST_ARCH=aarch64 ACCEL=tcg test:boot:strict:portable` | ❌ at `b65c294` (sync stall — defect below) → ✅ **re-gated green at `b9ca436`** with the rebuilt image: boot/login 31.0 s, **sync both directions**, egress round trip, Fake-DNS, tproxy allow + deny **403**, SSH over mux — the egress/tproxy/ssh checks ran for the first time on TCG macOS and all passed (`ALL PORTABLE STRICT BOOT TESTS PASSED`) |

`npm run test:boot` (x86_64 image names) cannot run on this arm64 host; the aarch64 portable
gate is the macOS substitute for both accelerators.

**Boot-time comparison vs `b381125`:** the §3 baseline leg measured HVF boot-to-login at **1.7 s**
(`boot-rerun.log`, 11:35); HEAD measures **2.1 s** (x2 runs) — run-to-run noise, not a
regression. The aarch64 profile gained `noresume` at `51df115`, but the ~30 s resume-probe
waste was WHPX-specific (§7.4), so there was no probe time to reclaim on HVF; the handover's
"faster than the `b381125` leg" condition is moot on aarch64/HVF. TCG boot-to-login ≈ 33.7–33.9 s
(logged, not gated per §2).

**Manual walkthrough (§4 subset, all on a detached worker VM via `VALENCEBOX_STATE_DIR`):**
`vb create`/`start`/`ls`/`attach` (nonce-auth over AF_UNIX), `vb ssh <id>` end-to-end with the
baked `-i vm-debug -o IdentitiesOnly=yes`, hard `kill -9` on the worker → next `vb ls` reaped
the orphan QEMU and recorded `stopped(reaped)`, `apt-get update` inside the guest (cloud-init
apt guard holds), workspace sync verified both directions on HVF, `vb stop`/`vb rm` clean.

**Defect — portable host→guest sync stall (root cause confirmed; same deadlock as §7.5).**
- **Observed on:** macOS 27.2.1, Apple M4 Pro, guest **aarch64**, accelerator **TCG**
  (aarch64 + `virt` machine); the identical symptom occurred on Linux x86-64/KVM (§7.5).
  Not a §2 known-simplified item (its only TCG note is boot-time gating, not sync).
- **Exact command:** `GUEST_ARCH=aarch64 ACCEL=tcg npm run test:boot:strict:portable` →
  boot 33.7 s, sync reaches `active`, image shas OK, then
  `FAIL: host file never appeared in guest /workspace within 180000ms` (EXIT 1 — only the
  host→guest propagation phase fails).
- **Confirmed root cause (guest-side, cross-platform — unison 2.53.3 × davfs2 1.7.0
  deadlock):**
  1. after unison pass 2 (~4 s in), the archive matches `/host-workspace`'s `st_mtime`,
     so unison skips `opendir` and only `stat`s the directory (1 s mtime granularity);
  2. davfs2 (`src/cache.c`) never issues a PROPFIND from `dav_getattr` once the node has
     an inode (`node->utime != 0`) — the listing refreshes only on `dav_open`
     (`opendir`) or `dav_lookup`;
  3. result: unison polls `stat` every 2 s → davfs2 returns the cached mtime with **zero
     HTTP requests** → unison skips `opendir` → davfs2 never refreshes → new host files
     never reach `/workspace` (also affects real VMs after initial boot, and subdirectories).
- **Deterministic repro:** wait 8–12 s after unison pass 1 before writing the host file
  → the stall reproduces every time. `stat /host-workspace` does **not** unstick it; an
  external `opendir` (`nsenter … ls -la /host-workspace`) forces FUSE_OPENDIR → PROPFIND
  `207` → mtime update → unison syncs within ~2 s (this supersedes the earlier "`ls` +
  `stat` poke" phrasing — the revalidation comes from the `opendir`, not the stat).
- **Why it looked platform/accel-specific:** it is boot timing. The gate writes
  `host-to-guest.txt` right after sync reaches `active`: fast boots (HVF 2.1 s) write
  inside pass 1–2 and always passed (5/5); slow boots put the write after the mtime-skip
  arms → stall (macOS TCG 33.7 s: 4/4 failed; the three Linux early failures were also
  slow boots, then 29 fast runs passed, §7.5).
- **Evidence captured (this run):** the share server logged **zero guest requests for the
  whole 180 s window** (only the test's two host-side probe GETs, `[share] GET
  /host-to-guest.txt -> 200`); in-guest diag at fail time: unison (pid 414, `S`/`do_select`)
  cycling `Nothing to do: replicas have not changed since last sync.` every 2 s; the davfs
  mount present inside unison's ns (`http://127.0.0.1:8081/ /host-workspace fuse`);
  `mount.davfs` (pid 410) alive/idle; `dmesg` clean of FUSE/mount errors; the `nsenter ls`
  poke forced a PROPFIND burst and sync completed.
- **Fix status:** **landed in `b9ca436`** (the second candidate — a guest-side periodic
  `opendir` poke). `workspace-sync.sh` now runs a heartbeat loop doing a plain
  `ls /host-workspace` (opendir only, one PROPFIND per cycle) every 2 s, keeping davfs2's
  root mtime honest so unison's `dirFastCheck` can never freeze (bare `stat` is **not**
  sufficient — confirmed by the Linux repro). Linux verification: deterministic repro
  syncs naturally at +4 s; the x86-64/KVM portable gate passed **6/6 consecutive runs** on
  the rebuilt image. **macOS re-gate at `b9ca436` (rebuilt image, root.qcow2
  `cd5ae321…`): aarch64/TCG green — `ALL PORTABLE STRICT BOOT TESTS PASSED`** — boot/login
  31.0 s, host→guest sync landed within one poll cycle (share log: 2 s heartbeat PROPFINDs
  throughout, then a refresh burst after the host write; egress round trip, Fake-DNS, tproxy
  allow + deny **403**, and SSH over the mux forward ran for the first time on TCG macOS and
  all passed), and the aarch64/HVF re-gate on the same image also green (boot-to-login 1.9 s,
  full suite incl. **403** + SSH). No sync stall remains on either accelerator. `dir_refresh 1`
  does **not** fix the stall — davfs2.conf(5) explicitly says `dir_refresh` "does not
  affect opening of files or reading directories by an application" (the guest Dockerfile
  comment claiming it does is inaccurate). Pre-fix, the macOS HVF gate only looked green
  because of its fast boot (a slow HVF boot with a late host write would have hit the same
  deadlock); the heartbeat removes that dependence.

### 7.7 CI post-merge: typecheck gate + required check — 2026-12-20

**PR #11 merged with red CI** (no required check existed on `main`): all 4 CI
runs (3 on the PR, 1 post-merge) failed in `npm test` → `test:typecheck`:

```
test/boot-strict-portable.test.ts(309,51): error TS18048: 'share' is possibly 'undefined'.
```

- **Root cause:** the host-side share probe from `082df5d` reads `share.port`
  inside its `probeShare` closure, but `share` is declared
  `let share: HttpShare | undefined` and TS cannot narrow captured variables
  across closures. `082df5d` was pushed from the macOS leg without a local
  `npm test` at that commit (the §7.6 gate ran at base `b65c294`, before it).
  No platform ever typechecked it; CI caught it every time, but nothing
  enforced CI.
- **Fix 1 (`8107840`):** the probe now uses `shareCfg.port` — provably the same
  value (`HttpShare.start()` resolves `{ port: this.port, token: this.token }`)
  and typed non-null.
- **Fix 2 (`5d7e234`):** `client.unit.ts` was the only `test:unit` member that
  hard-threw on the absent staged QEMU build (`registry`/`reconcile`/
  `arbitration` already skip). Wrapped in the same try/catch-skip pattern;
  verified by hiding the local QEMU build (prints "staged qemu-img missing —
  SKIPPING client lifecycle tests", exit 0). The connect-refusal + RPC
  contract half of the suite still runs everywhere.
- **Merge record:** PR #12 (both fixes) merged `f2b16c2`; CI green on the PR
  and on the post-merge `main` run (run 50600734957).
- **Protection (now enforced):** `main` requires the `fast` CI check, strict
  up-to-date base, admins not exempt. The first-config context `CI / fast` did
  not match the registered check name `fast` — PR #12 showed
  `mergeStateStatus: BLOCKED` until corrected, which proved the gate actually
  blocks. Direct pushes to `main` are rejected; all changes go through PRs.
