# Spike: strict-network containment on macOS and Windows

**Branch:** `spike/strict-net-portability`
**You are here to:** determine whether ValenceBox's strict network containment mode actually
works on macOS and Windows, or whether "Linux-only" is a verification gap rather than an
architecture gap. You are expected to have **zero prior knowledge** of this project. Read this
file top to bottom before touching anything.

## 0. Current status

- **Windows: DONE.** Gate passed on x86_64/WHPX against the **self-built pinned
  QEMU 11.1.4** (`scripts\build-qemu.ps1`, MSYS2 UCRT64), and the §5.3 app-path
  check re-passed against the same binary. See `RESULTS-windows.md` (findings
  F1–F9). Two build-script fixes landed on this branch (git + diffutils for the
  MSYS2 recipe). **F9 is a confirmed release blocker, not spike work:** SAC on
  end-user machines blocks the unsigned bundled QEMU (reproduced: re-enabling
  SAC blocked the self-built `qemu-system-x86_64.exe` on launch) → the win32
  release needs Authenticode signing of the whole staged `resources/qemu/win32/`
  tree, or a documented SAC-off requirement.
- **macOS: DONE.** Gate passed on aarch64/HVF against the self-built 11.1.4
  (boot 0.9s). See `RESULTS-macos.md` (F-M1–M5; darwin recipe needs
  `-Dpvg=disabled`, already committed).
- **Linux: DONE.** Re-verification against the pinned build-centred flow
  passed: `test:boot:strict:portable` (KVM/microvm, boot 3.4s),
  `test:boot:strict` (KVM and ACCEL=tcg pc-mapping, boot 28.5s), and the §5.3
  app check — all against the self-built 11.1.4. See `RESULTS-linux.md`
  (notes L1–L3). The three build-script fixes this branch produced
  (git + diffutils, `-Dpvg=disabled`) were cherry-picked onto
  `feat/qemu-build-unification` (PR #8) so the merged main ships the
  field-verified pipeline. **All three spike legs are complete.**

---

## 1. What ValenceBox is

ValenceBox (`sandbox/`, an Electron app) runs a Linux VM (QEMU, direct kernel boot, Ubuntu 24.04
guest) as a sandboxed workspace for AI coding agents. The host directory is mounted into the
guest as `/workspace` (mirrored via WebDAV + unison, not a passthrough mount), and guest network
egress is mediated by a host-side HTTP proxy with an allow/deny policy.

All development work happens in `sandbox/`:

```sh
cd sandbox
npm install
```

## 2. What "strict mode" is, and why it might not work off-Linux

Two network modes exist (config: `egress.enforce`, default `true` on Linux):

- **Legacy SLIRP mode:** the guest gets a normal emulated NIC (QEMU user networking). Guest
  processes that ignore proxy environment variables can reach the internet freely. The proxy is
  advisory. This mode works everywhere but contains nothing.
- **Strict mode:** the VM boots with `-nic none` — **no NIC at all**. The only host↔guest path is
  a framed, multiplexed **virtio-serial tunnel** ("mux"): QEMU chardev sockets on the host, a
  Rust daemon (`sandbox/guest/guest-mux/`, systemd unit `valencebox-mux.service`) inside the
  guest. Everything rides this tunnel: egress streams injected into the host's `EgressProxy`,
  the WebDAV share, SSH port forwards. Non-proxy-aware guest programs are forced through the
  proxy by a **transparent redirect that runs entirely inside the guest**: a Fake-DNS server
  (answers `198.18.0.0/15`), a default route on `lo`, and `iptables -t nat OUTPUT REDIRECT`
  into a local relay port ("tproxy"). Protocol spec: `sandbox/docs/mux-protocol.md`.

Strict mode is currently **only boot-tested on Linux**. The app hard-refuses it elsewhere
(`strictNetSupportedForPlatform()` in `sandbox/src/main/main.ts`) and silently falls back to
legacy SLIRP with a warning.

**The hypothesis of this spike:** the fallback is a *verification* gap, not an architecture gap.
The tunnel host side is pure Node; the chardev transports are unix sockets (Linux/macOS) or
loopback TCP (Windows, because QEMU named pipes are broken on Windows — `qemu.ts` already
switches to TCP there); and the entire tproxy layer is guest-side, hence host-independent. If
that's true, the platform capability matrix collapses to "strict works everywhere we build",
which matters because the product is being decoupled from Electron and multi-VM support is being
designed on top of these assumptions.

**What varies per host OS and is therefore the actual test target:**

| Layer | Linux (known) | macOS (unknown) | Windows (unknown) |
|---|---|---|---|
| chardev transports | unix sockets | unix sockets | loopback TCP |
| accelerator | KVM, TCG | HVF (Apple Silicon), TCG | WHPX, TCG |
| guest arch used | x86_64 | aarch64 (Apple Silicon auto-selects) | x86_64 |
| image build | Docker | Docker Desktop | Docker Desktop + Git Bash |

## 3. The gate you are trying to pass

The existing Linux gate is `sandbox/test/boot-strict.test.ts` (x86_64-only, KVM/TCG). This
branch adds **`sandbox/test/boot-strict-portable.test.ts`** — the same assertions, parameterized
by `GUEST_ARCH` and `ACCEL`, plus a host→guest sync check. It drives `VmManager` directly with
`strictNet: true`, so it **bypasses the app's platform gate**; no override needed. Passing it on
your machine is the spike's primary deliverable.

It asserts, in order:

1. VM boots with `-nic none` to a root login prompt (chardevs connect: QMP, serial, mux).
2. Only `lo` exists inside the guest (no NIC leaked).
3. `valencebox-mux` service is active and the host receives the mux **HELLO** (tunnel up).
4. `/workspace` mounted from the second virtio-blk disk.
5. `mount-share` + `workspace-sync` reach `active` (WebDAV share over the tunnel, both sync
   directions verified with real files).
6. Egress round trip: guest `curl` → local proxy relay (127.0.0.1:3128) → mux → host
   `EgressProxy` → host WebDAV server → HTTP 207.
7. **tproxy:** Fake-DNS resolves a synthetic hostname into `198.18.0.0/15`; an env-stripped
   `curl` (no proxy variables at all) still reaches the host through the iptables REDIRECT path;
   a denied host fails closed (000/403).
8. SSH debug access over a host-initiated mux forward (raw banner probe + real `ssh` login).

If all 8 pass on your platform, strict containment is verified there.

## 4. Prerequisites

- **Node ≥ 20** and npm.
- **Docker** (Docker Desktop on macOS/Windows) — used only to build the guest images.
- **QEMU built by the shared build flow** — each OS builds QEMU natively from the
  tarball pinned in `scripts/qemu.version` (currently **11.1.4**), hash-verified
  against `scripts/qemu.sha256`. Output lands in
  `sandbox/resources/qemu/<platform>/` with a `MANIFEST.json` recording version +
  target list. **There is no system-QEMU fallback anywhere**:
  `qemuBinaryPath()`/`firmwareDir()` throw when the staged build is missing, so
  you must build before running anything. Do not install QEMU from a package
  manager for this spike.
  - macOS: `bash scripts/build-qemu.sh` (from the repo root; the darwin recipe
    defaults to `x86_64-softmmu,aarch64-softmmu` so one staged dir serves any Mac —
    Apple Silicon needs `qemu-system-aarch64`). The script bundles dylibs and
    ad-hoc signs with the checked-in HVF entitlement, and passes `-Dpvg=disabled`
    because QEMU 11.1.4's apple-gfx device does not compile against the macOS 27
    SDK (ParavirtualizedGraphics obsoleted; see RESULTS-macos.md F-M2).
    Homebrew is used only for **build-time** deps
    (meson, ninja, pkg-config, pixman, glib) — never as a runtime QEMU source.
  - Linux: `./scripts/build-qemu.sh linux` (static build with KVM; includes `qemu-img`).
  - Windows: `scripts\build-qemu.ps1` — native MSYS2 UCRT64 build (needs MSYS2,
    `winget install MSYS2.MSYS2`, and PowerShell 7); produces
    `qemu-system-x86_64.exe`, `qemu-img.exe`, DLLs, and `MANIFEST.json`.
  - `qemu-img` (needed by `build-guest.sh`) comes from the same build on every
    platform.
- **An `ssh` client on PATH** (OpenSSH ships with macOS and Windows 10+).
- **Windows only:** **Git Bash** — `scripts/build-guest.sh` is POSIX shell and will not run in
  PowerShell. Run the image build from Git Bash; the tests themselves run in any shell.
- Disk: ~15 GB free (images are multi-GB). RAM: the test VM uses 512 MB.

## 5. Step-by-step

### 5.1 Build the guest images (each machine builds its own)

```sh
cd sandbox
npm install
```

macOS (Apple Silicon — build the arm64 guest, that is the supported combo):

```sh
./scripts/build-guest.sh --arch arm64
```

Windows (x86_64 guest; run in **Git Bash**):

```sh
./scripts/build-guest.sh --arch amd64
```

This is a Docker-based build (`guest/Dockerfile`); it produces `images/root.qcow2` (+
`vmlinuz*.bin`, `initramfs*.bin`, `workspace.qcow2`) and generates the `images/vm-debug` SSH
keypair used by the test. It takes a while (apt layers + qemu-img conversion). If the build
itself fails on your platform, **that is a spike result too** — record it and stop.

### 5.2 Run the automated gate

**Pre-flight first** (seconds, no VM): the pure-Node suites catch platform issues with sockets,
paths, and framing before you spend time on the expensive boot test:

```sh
npm run test:unit && npm run test:egress && npm run test:share
```

These are expected to pass on every OS. If one fails, capture the output verbatim in your
report; you may still continue with the boot test, but note it in the matrix.

macOS (Apple Silicon):

```sh
GUEST_ARCH=aarch64 ACCEL=hvf SCRATCH=/tmp/vb-spike npm run test:boot:strict:portable
```

`SCRATCH` **must be a short path on macOS** (e.g. `/tmp/vb-spike`): the default
`$TMPDIR` (`/var/folders/…/T/`) pushes the serial/mux unix-socket paths past
macOS's 104-byte `sun_path` limit and QEMU exits immediately (see RESULTS-macos.md F-M1).

Windows (try WHPX first):

```sh
set GUEST_ARCH=x86_64 && set ACCEL=whpx && npm run test:boot:strict:portable
```

(pwsh: `$env:GUEST_ARCH="x86_64"; $env:ACCEL="whpx"; npm run test:boot:strict:portable`)

If WHPX is unavailable/fails, retry with `ACCEL=tcg` — slow (minutes, not seconds) but a valid
pass/fail for the tunnel. Add `VERBOSE=1` when you need to see the serial console.
`LOGIN_TIMEOUT=600000` helps on slow TCG hosts; `SYNC_TIMEOUT` (default 180000 ms) scales the
unison sync-wait windows.

**Expected output:** a sequence of `✓` lines ending in
`ALL PORTABLE STRICT BOOT TESTS PASSED`. Every `✓` line maps to a row in the results table
below. On failure, re-run with `VERBOSE=1` and capture where it hung — the log shows exactly
which layer died.

### 5.3 Manual app check (secondary, only if 5.2 passed)

Confirms the Electron app path (not just the test harness) honors strict mode with the spike
override:

```sh
# config dir: macOS ~/Library/Application Support/ValenceBox/, Windows %APPDATA%\ValenceBox\
# write sandbox.config.json there:
#   { "egress": { "policy": "none", "enforce": true } }
VALENCEBOX_FORCE_STRICT=1 npm start        # Windows: $env:VALENCEBOX_FORCE_STRICT="1"; npm start
```

In the app's serial terminal:

```sh
ip -o link show                      # only lo
systemctl is-active valencebox-mux   # active
env -i PATH=/usr/bin:/bin curl -sI http://example.com | head -1   # must NOT hang forever;
                                                                   # with policy:none expect a
                                                                   # real HTTP response (egress
                                                                   # allowed) — the point is it
                                                                   # went through the proxy path
```

Also check the main-process log for the line
`[network] mode: strict (virtio-serial mux tunnel, no NIC)` and the absence of the
`platform ... does not support ... falling back` warning.

### 5.4 Known traps (do not debug these)

- **macOS x86_64 + TCG:** `guest-profile.ts` maps bare `tcg` to `microvm`, which is wrong for
  TCG (known mapping gap, documented in `AGENTS.md`). Use **aarch64 + HVF** on Apple Silicon.
  Do not try to "fix" the x86_64/TCG combo during this spike.
- **Windows named pipes:** QEMU 9.2.4 named-pipe chardevs are broken; the code already uses
  loopback TCP on Windows. If you see TCP sockets in the logs, that is by design, not a bug.
- **macOS code signing:** `build-qemu.sh darwin` ad-hoc signs the built binaries
  (with the HVF entitlement for `qemu-system-aarch64`), so Gatekeeper prompts are
  not expected. If macOS refuses to launch the binary, re-run the build script —
  do not "fix" it by approving a Homebrew or downloaded QEMU.
- **Windows firewall** may prompt for `qemu-system-x86_64.exe` on first boot (loopback TCP).
  Allow private networks.
- The test **deletes its scratch dir** (`SCRATCH` env, default OS temp dir)
  during cleanup — including the `SCRATCH` directory itself, so **re-create it
  before every re-run** (`mkdir -p "$SCRATCH"`) or omit `SCRATCH` to let the
  test auto-create a fresh temp dir each time. Never point `SCRATCH` at anything
  you care about. On **macOS** the default is unusable: the per-user
  `$TMPDIR` exceeds the 104-byte unix-socket path limit once `serial.sock` is
  appended and QEMU dies at startup — always set a short `SCRATCH` like `/tmp/vb-spike`.
- **Electron install silently no-ops on Node 26** (both OSes): npm's install-script gating
  blocks electron's postinstall, and after approving it, `install.js` exits 0 without
  extracting anything (the `extract-zip` promise never settles). The app path (`npm start`)
  then fails. Workaround: extract the cached zip (`~/Library/Caches/electron/…` or
  `%LOCALAPPDATA%\electron\Cache\…`) into `node_modules/electron/dist/` and write
  `path.txt` with the binary's relative path, **no trailing newline**. The automated gate
  runs under tsx and is unaffected. See RESULTS-macos.md F-M3 / RESULTS-windows.md F4.
- **Orphaned QEMU after a hard kill:** Ctrl-C or externally killing the test skips cleanup; the
  QEMU process keeps running (RAM + the qcow2 stay held) and a later run may fail confusingly.
  Before each run make sure no stray QEMU is alive: `pgrep -fl qemu-system` (macOS) or
  `tasklist | findstr qemu` (Windows); kill leftovers before retrying.
- **Windows ssh "UNPROTECTED PRIVATE KEY FILE":** OpenSSH for Windows refuses `images/vm-debug`
  if its ACLs are loose (can happen when Git Bash created it). Fix in PowerShell:
  `icacls sandbox\images\vm-debug /inheritance:r /grant:r "${env:USERNAME}:R"`.
- **`/workspace` state persists across runs:** the test uses `images/workspace*.qcow2` in place
  (no overlay), so files accumulate in the guest disk between runs. The sync checks use a unique
  per-run nonce so this cannot fake a pass, but if guest-side state looks strange, rebuild the
  image (`./scripts/build-guest.sh --arch …`, Docker cache makes it fast).
- `npm run images:all` builds both arches; you only need yours.

### 5.5 Linux re-verification checklist (DONE — see RESULTS-linux.md)

Linux strict mode passed pre-spike, but with the **old** QEMU staging. The goal
here is narrower: prove the pinned build-centred flow (identical to what macOS
and Windows now ship) works on Linux, then re-pass the gate against it.

```sh
# from the repo root
bash scripts/build-qemu.sh linux     # Docker-based static build of the pinned
                                     # version (scripts/qemu.version = 11.1.4),
                                     # sha256-verified, emits MANIFEST.json
                                     # verify: sandbox/resources/qemu/linux/MANIFEST.json
                                     # shows qemuVersion 11.1.4 + binary hashes
cd sandbox
npm install
npm run images:all                   # rebuild guest images after ANY guest-code pull;
                                     # the gate silently uses stale images/ otherwise
npm run test:unit && npm run test:egress && npm run test:share   # pre-flight
ACCEL=kvm SCRATCH=/tmp/vb-spike npm run test:boot:strict:portable  # x86_64 guest
mkdir -p /tmp/vb-spike               # cleanup deletes SCRATCH entirely — recreate between runs
ACCEL=kvm npm run test:boot:strict   # the shipped-path suite (Linux reference gate)
```

Linux-specific notes:

- `test:egress` writes to `/tmp` — present by default (the Windows F1 issue does
  not apply).
- For the §5.3 app check: Electron's `chrome-sandbox` helper needs root-owned
  mode-4755 SUID; on dev machines without it use `npm run start:no-sandbox`.
  Config dir: `~/.config/ValenceBox/sandbox.config.json`.
- `pgrep -fl qemu-system` before each run; kill strays (a hard-killed test leaves
  QEMU holding RAM + the qcow2).
- Optional completeness: `ACCEL=tcg npm run test:boot:strict` covers the pc/TCG
  mapping path (slow; minutes).

Record the outcome as a short `RESULTS-linux.md` (environment, MANIFEST
verification, matrix, boot timing) so the honest matrix spans all three
platforms against the same pinned QEMU.

## 6. What to report back

Create `docs/spike-strict-portability/RESULTS-<macos|windows|linux>.md` on this branch
containing (macOS and Windows are already written — for the Linux leg, follow the same
structure):

1. **Environment:** OS version, chip/arch, QEMU version (`qemu-system-<arch> --version`), Node
   version, accelerator used (`hvf`/`whpx`/`tcg`).
2. **The matrix** — one row per automated check, plus the manual app check:

   | Check | Result | Notes |
   |---|---|---|
   | Node pre-flight (unit/egress/share) | pass/fail | |
   | images build (Docker) | pass/fail | |
   | boot to login (`-nic none`) | pass/fail | time taken |
   | only `lo` interface | pass/fail | |
   | mux HELLO received (tunnel up) | pass/fail | |
   | workspace mount | pass/fail | |
   | workspace-sync active + both file directions | pass/fail | |
   | proxy round trip (207) | pass/fail | |
   | Fake-DNS → 198.18.x.x | pass/fail | |
   | tproxy allow (207) | pass/fail | |
   | tproxy deny (000/403) | pass/fail | |
   | SSH over mux forward | pass/fail | |
   | manual app check (5.3) | pass/fail/skipped | |

3. **Boot timing** (the test prints `boot to login prompt in Xs`) — needed to set realistic
   multi-VM boot budgets.
4. **Any warnings** from the test or the app log verbatim.
5. If something failed: where it hung (last `✓` + first error), the `VERBOSE=1` tail (~50
   lines), and whether a retry changed anything.

Do **not** fix product code on this branch to make things pass unless the fix is trivial and
obviously correct (e.g., a missing file-exists check for your arch); record findings instead.
The spike's value is the honest matrix, not green checkmarks.

## 7. Reading list (only as needed)

- `AGENTS.md` (repo root) — project constraints; note it describes strict mode as Linux-verified
  **without this spike override**; this branch adds the override and the portable test.
- `sandbox/docs/NET-CONTAINMENT.md` — strict-mode architecture and decisions.
- `sandbox/docs/mux-protocol.md` — the tunnel wire protocol.
- `sandbox/docs/CONFIG.md` — full `sandbox.config.json` reference.
- `sandbox/test/boot-strict-portable.test.ts` — the gate itself; its header documents the env
  knobs.
