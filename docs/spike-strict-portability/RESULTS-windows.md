# Spike results: strict-network containment on Windows

**Branch:** `spike/strict-net-portability` @ a718b21 (initial gate); re-passed
after QEMU build unification + build-script fixes @ c22099d
**Gate:** `npm run test:boot:strict:portable` with `GUEST_ARCH=x86_64 ACCEL=whpx`
**Outcome:** `ALL PORTABLE STRICT BOOT TESTS PASSED` — strict containment works on Windows.
The "Linux-only" status is a verification gap, not an architecture gap.

## 1. Environment

- OS: Windows 11 Pro, 10.0.26200 (build 26200), x86_64 host, Hyper-V hypervisor present
- QEMU: initial gate run used the bundled `sandbox/resources/qemu/win32/qemu-system-x86_64.exe`,
  version 11.0.50 (v11.0.0-12631-g54e84cdc7a) — no provenance, see F8. After the
  unified build flow was merged, `scripts\build-qemu.ps1` built the pinned **11.1.4**
  natively (MSYS2 UCRT64) and the gate was re-passed against it (F8 closure).
  Firmware dir `resources/qemu/win32/pc-bios`
- Node v26.5.0, npm 11.17.0 (scoop), Git Bash (C:\Program Files\Git), OpenSSH_for_Windows_9.5p2
- Docker Desktop 29.6.1 (WSL2 backend); WSL distro `Ubuntu` (2)
- Accelerator: **whpx** (machine `microvm`, resolved automatically); no stray-QEMU or firewall
  prompt issues observed

### Setup notes

- `node_modules` on the checked-out branch was stale (missing `selfsigned`);
  `npm install` was required before the pre-flight suites passed.
- The pre-existing `sandbox/images/` assets dated from July — **before** the
  strict-mode guest code on this branch — and had to be rebuilt. The gate
  silently uses whatever is in `images/`, so a stale root image would produce
  confusing mux failures; always rebuild after pulling guest-side changes.
- Smart App Control was `On` and blocked the MSYS2 toolchain needed by
  `scripts\build-qemu.ps1`; it had to be toggled off manually — see finding F9.

## 2. Matrix

| Check | Result | Notes |
|---|---|---|
| QEMU build (`scripts\build-qemu.ps1`, MSYS2 UCRT64) | pass | native build of pinned 11.1.4; `MANIFEST.json` emitted with binary hashes; needed 2 script fixes (git, diffutils) + SAC off — see F8 closure, F9 |
| Node pre-flight (unit/egress/share) | pass | `test:egress` needed `C:\tmp` to exist — see finding F1 |
| images build (Docker) | partial | `docker build` + `docker export` pass; host-side steps of `build-guest.sh` fail on Windows — see findings F2–F4. Completed manually in WSL (root) |
| boot to login (`-nic none`) | pass | **34.5 s** (WHPX, microvm) |
| only `lo` interface | pass | |
| mux HELLO received (tunnel up) | pass | `valencebox-mux` service active |
| workspace mount | pass | ext4, second virtio-blk disk |
| workspace-sync active + both file directions | pass | host→guest and guest→host verified with per-run nonce files |
| proxy round trip (207) | pass | curl → 127.0.0.1:3128 relay → mux → EgressProxy → WebDAV |
| Fake-DNS → 198.18.x.x | pass | resolved `tproxy.valencebox.test` → 198.18.0.2 |
| tproxy allow (207) | pass | env-stripped curl, iptables OUTPUT REDIRECT path |
| tproxy deny (000/403) | pass | 000; proxy log: `DENY TPROXY blocked.valencebox.test:49673 host blocked by policy` |
| SSH over mux forward | pass | banner `SSH-2.0-OpenSSH_9.6p1 Ubuntu-3ubuntu13.20` + real login |
| manual app check (5.3) | pass | `VALENCEBOX_FORCE_STRICT=1 npm start`: override line present, strict mode engaged, only `lo` in guest, `valencebox-mux` active, `curl semidark.net` produced `CONNECT semidark.net:443 tunnel established` in the host proxy log (see §5b); re-run against the self-built 11.1.4 — pass (see §5b) |

Chardev transports used loopback TCP (by design on Windows, see HANDOVER §5.4) — the tunnel
worked over them without issues.

## 3. Boot timing

`✓ boot to login prompt in 34.5s` (WHPX + microvm, 512 MB RAM, cold qcow2).
Full gate wall time ≈ 2 min including sync round trips.

Re-run against the self-built 11.1.4 (see F8 closure): `✓ boot to login prompt
in 59.4s` — same hardware and accelerator; not isolated whether the delta is
cold disk cache or the newer QEMU build. Both well within the gate timeout.

## 4. Findings

### F1 — `test/egress-proxy.unit.ts` hardcodes `/tmp` (test bug)

`test/egress-proxy.unit.ts:239` writes the fromFile secret fixture to
`/tmp/test-secret-…`, which on Windows resolves to `C:\tmp\…` and fails with
`ENOENT` unless that directory exists. Workaround: `mkdir C:\tmp`. Fix would be
`os.tmpdir()`.

### F2 — `build-guest.sh` host-side steps fail on Windows/Git Bash

- Line 99 extracts the exported rootfs tar **on the host** with GNU tar (Git Bash).
  Unprivileged Windows processes cannot create symlinks, so extraction dies with
  `tar: usr/sbin/iptables: Cannot create symlink to '/etc/alternatives/iptables':
  No such file or directory` (and ~60 similar). Needs Developer Mode or an
  elevated shell — neither is documented in HANDOVER §4.
- Worse: line 91 (`rm -f images/root.qcow2`) runs **before** the extraction, so a
  failed build destroys the previously good image.
- Workaround used (reproducible): `docker build` + `docker export` on Windows
  (both pass, producing `images/rootfs.tar`), then as root in WSL
  (`wsl -d Ubuntu -u root`): extract the tar with `--numeric-owner`; write
  `etc/hostname` + `etc/hosts`; inject `images/vm-debug.pub` into
  `/root/.ssh/authorized_keys` (700/600); remove `.dockerenv` and
  `usr/sbin/policy-rc.d`; copy `boot/vmlinuz-*`/`initrd.img-*` to
  `images/vmlinuz.bin`/`initramfs.bin`; `dd` a sparse 25 GiB raw image;
  `mkfs.ext4 -q -d <stage> -L sandboxroot`; `apt-get install qemu-utils`;
  `qemu-img convert -f raw -O qcow2` → `images/root.qcow2`;
  `qemu-img create -f qcow2 images/workspace.qcow2 10240M`.

### F3 — no `qemu-img` for win32

`build-guest.sh:62` looks for `resources/qemu/<platform>/qemu-img` and falls back
to PATH. Neither exists on Windows (`resources/qemu/win32/` ships
`qemu-system-x86_64.exe` but no `qemu-img.exe`), so the convert step could not
have succeeded even if F2 were solved. Either bundle `qemu-img.exe` or document
installing QEMU on PATH.

### F4 — Electron binary cannot be installed on Node 26.5.0 (tooling)

npm 11.17's install-script gating blocked `electron`'s postinstall
(`npm approve-scripts electron` is the sanctioned path). Running
`node_modules/electron/install.js` directly exits **silently with code 0** without
extracting: the `extract-zip` (yauzl) promise never settles on Node 26.5.0 —
same silent non-resolution as `@electron/get`'s downloader inside the script,
even though both APIs work when called standalone and the cached zip is valid
(verified with .NET ZipFile: 75 entries, `electron.exe` present). Workaround:
extracted the cached zip (`%LOCALAPPDATA%\electron\Cache\<sha>\electron-v38.8.6-win32-x64.zip`)
with `Expand-Archive` into `node_modules/electron/dist` and wrote
`node_modules/electron/path.txt` containing exactly `electron.exe`
(**no trailing newline** — `index.js` concatenates it into the path verbatim).
This blocks `npm start` (app path), not the automated gate beyond the `electron`
module resolution in `asset-paths.ts`.

### F5 — `vm-debug` key ACL

Applied the documented fix proactively before the SSH check:
`icacls sandbox\images\vm-debug /inheritance:r /grant:r "${env:USERNAME}:R"`.
The SSH-over-mux check passed with it; whether it was strictly required was not
isolated.

### F6 — HANDOVER §5.3 quotes a log line the app doesn't print

HANDOVER §5.3 says to look for
`[network] strict containment: virtio-serial mux tunnel (no guest NIC)`, but the
app actually prints `[network] mode: strict (virtio-serial mux tunnel, no NIC)`.
Same meaning; doc nit only. The absence-of-fallback-warning check works as
described.

### F7 — a stray file in `sandbox/` shadows npm bin commands (misleading error)

`npm start` failed with *"This version of …\sandbox\electron.exe is not
compatible with the version of Windows you're running"*. Cause: a 30-byte text
file named `electron.exe` sat in `sandbox/` (created accidentally during the F4
workaround by a `Set-Content` with misordered arguments — self-inflicted, but
the mechanism is general). `npm run` resolves bin names through cmd.exe, which
searches the **current directory before `node_modules\.bin`**, so the junk file
hijacked `electron` — and Windows reports a text file as an incompatible binary
rather than "not a valid exe". Lesson: keep stray executables out of the package
root; if npm-run bin resolution acts bizarrely, check for same-named files in the
package directory before suspecting the real binary.

### F8 — bundled win32 QEMU predates the unified build flow (no provenance)

The gate ran against the bundled `resources/qemu/win32/qemu-system-x86_64.exe`,
which reports **11.0.50 (v11.0.0-12631-g54e84cdc7a)** and has **no
`MANIFEST.json`** — it predates the unified build flow (merged into this branch
from `feat/qemu-build-unification`: `scripts/qemu.version` pins **11.1.4**,
hash-verified via `scripts/qemu.sha256`, native win32 build via
`scripts/build-qemu.ps1` on MSYS2 UCRT64). Consequences: (a) this spike verified
the tunnel against an unprovenanced 11.0.50 snapshot, not the pinned 11.1.4;
(b) the Windows column should be re-verified by running `scripts\build-qemu.ps1`
and re-running the gate against the built binary before treating it as verified
for the shipped artifact. (The runtime no longer falls back to system QEMU at
all, so the bundled binary is the only thing the app can use — which makes its
provenance matter more, not less.)

**Closure (same session):** `scripts\build-qemu.ps1` now builds the pinned
**11.1.4** natively on this host (MSYS2 UCRT64). The staged
`resources/qemu/win32/MANIFEST.json` reports `qemuVersion: 11.1.4`, the pinned
tarball sha256, and per-binary sha256; `qemu-system-x86_64.exe --version` and
`qemu-img --version` both report 11.1.4. Two build-script gaps surfaced and
were fixed on this branch (both Windows-only, absent in the Linux recipe):
`git` was not installed (meson fetches the `dtc`/libfdt subproject via
`wrap-git`; the tarball doesn't bundle it and MSYS2 has no UCRT64 dtc package)
and `diff` was missing (the qapi-schema tests need it; Linux containers ship
diffutils). The gate was then re-run against the self-built binary:
`ALL PORTABLE STRICT BOOT TESTS PASSED` (boot 59.4s, WHPX + microvm). The
Windows column is now verified against the pinned, provenanced QEMU — F8
resolved. SAC had to be disabled first (see F9).

### F9 — Smart App Control blocks the MSYS2 build toolchain; Developer Mode does not disable it

`scripts\build-qemu.ps1` could not get past the pacman dependency step: pacman
reported `GPGME error: Invalid crypto engine` and freshly installed binaries
(`vercmp.exe`, `gpg.exe`) failed silently with exit status `0xC0E90002`. The
Code Integrity operational log (events 3077/3033) named the cause: **Smart App
Control** was blocking unsigned MSYS2 binaries (`gpg.exe` attempting to load
`msys-sqlite3-0.dll` failed the signing level check). SAC state was `On`
(`VerifiedAndReputablePolicyState=1`).

The Microsoft SAC FAQ implies Developer Mode turns SAC off ("Your device is
enterprise-managed or developer-mode has been configured"), but that is a
heuristic detection ("*if we detect* that you're one of those users") and it did
**not** fire here: Developer Mode was enabled (`AllowDevelopmentWithoutDevLicense=1`)
and the machine rebooted, yet SAC remained `On`. The manual toggle — Windows
Security → App & browser control → Smart App Control settings → **Off** — took
effect immediately (no reboot), after which `gpg` ran, the pacman keyring
initialized cleanly, and the build proceeded. Per the same FAQ, recent Windows
updates (this host: 26H2) allow SAC to be re-enabled afterwards without a clean
installation, so the historical one-way penalty no longer applies.

**Product-level consequence (confirmed):** SAC blocks unsigned binaries on
end-user machines, and the win32 release bundles a self-built, unsigned QEMU
(`qemu-system-x86_64.exe` + `qemu-img.exe` + 15 UCRT DLLs, all `NotSigned` per
`Get-AuthenticodeSignature`). This is not hypothetical: after the build, SAC was
re-enabled on this host and `qemu-system-x86_64.exe` was **blocked on launch** —
the same "not trusted, no valid signature → block" rule that stopped MSYS2's
binaries applies verbatim to our staged artifact. (The older bundled 11.0.50
happened to pass SAC's cloud-reputation check earlier the same day, so the
outcome is a per-hash lottery with no user-facing allowlist — which is worse
than a deterministic block, not better.) End users on a SAC-enforcing machine
therefore cannot launch the app. The Windows release must Authenticode-sign the
bundled QEMU tree (or ship an explicitly documented SAC-off requirement). There
is no per-app allowlist in SAC ("There is currently no way to bypass Smart App
Control protection for individual apps"), so signing is the only clean answer.

## 5. Verbatim log tail (gate)

```
✓ boot to login prompt in 34.5s
✓ root login (bash)
✓ hostname set
✓ no network interfaces except lo (strict containment)
✓ valencebox-mux service active
✓ mux HELLO received (tunnel up)
✓ /workspace mounted from second disk (ext4)
✓ mount-share service started
✓ workspace-sync active (WebDAV over the mux tunnel)
✓ host→guest sync (file written on host visible in guest)
✓ guest→host sync (file written in guest visible on host)
✓ egress round trip: curl → proxy relay → mux → EgressProxy → WebDAV (207)
✓ Fake-DNS resolved tproxy.valencebox.test → 198.18.0.2
✓ transparent proxy: env-stripped curl → Fake-DNS → iptables REDIRECT → tproxy → WebDAV (207)
✓ transparent proxy policy: denied host blocked (000)
✓ SSH banner received over host-initiated mux forward
✓ SSH debug access over host-initiated mux forward
ALL PORTABLE STRICT BOOT TESTS PASSED
```

No warnings from the gate. No `platform … falling back` warning (the test bypasses
the app platform gate by design).

## 5b. Manual app check (§5.3) — verbatim main-process log

```
[network] VALENCEBOX_FORCE_STRICT=1 — strict-mode platform gate bypassed on 'win32' (spike override: platform is UNVERIFIED, no SLIRP fallback).
[network] mode: strict (virtio-serial mux tunnel, no NIC)
[share] WebDAV on 127.0.0.1:52635, token=30d405fa...
[share] workspace: C:\Users\semidark\AppData\Roaming\valencebox\workspace
[egress-proxy] listening on 127.0.0.1:52636 (policy=none, mitm=false)
[qemu] accel: whpx
[qemu] machine: microvm
[qemu] QMP handshake complete (982ms)
[port-forwards] SSH debug access listening
[qemu] serial connected
[egress-proxy] 2026-12-14T08:34:33.697Z CONNECT  semidark.net:443 tunnel established
```

In-guest checks: `ip -o link show` → only `lo`; `systemctl is-active
valencebox-mux` → `active`; `curl https://semidark.net` (guest terminal) →
CONNECT tunnel established on the host proxy, i.e. egress rode the mux tunnel
into `EgressProxy` as designed. No `platform ... falling back` warning appeared.

*Note:* the log above was captured against the then-bundled 11.0.50. The check
was later **re-run against the self-built 11.1.4** (after the F8 closure) with
the same result: strict mode engaged, `accel: whpx`, `machine: microvm`,
`[qemu] version: QEMU emulator version 11.1.4`, QMP handshake 1653 ms, serial
connected, SSH port-forward listening, clean shutdown (`exit=0`). Two benign
`host doesn't support requested feature: CPUID…svm [bit 2]` warnings appeared
(CPUID feature query on a non-AMD host; cosmetic, boot unaffected).

```
[network] mode: strict (virtio-serial mux tunnel, no NIC)
[qemu] binary: C:\Users\semidark\src\valencebox\sandbox\resources\qemu\win32\qemu-system-x86_64.exe
[qemu] accel: whpx
[qemu] machine: microvm
[qemu] version: QEMU emulator version 11.1.4
[qemu] QMP handshake complete (1653ms)
[port-forwards] SSH debug access listening
[qemu] serial connected
...
[shutdown] finished after 10113ms (exit=0)
```

## 6. Conclusion

Strict containment is **verified on Windows x86_64 + WHPX** end to end, including
the loopback-TCP chardev transport, via both the automated gate and the Electron
app path (`VALENCEBOX_FORCE_STRICT=1`). The platform capability matrix can treat
Windows as strict-capable once the image-build ergonomics (F2/F3) and the
Node-26 Electron install issue (F4) are addressed.

**Scope of the findings:** F1–F4 and F7 affect the **Windows developer workflow
only**. F8 (win32 QEMU provenance/version drift) was a release-engineering gap
and is now **resolved on this branch**: `scripts\build-qemu.ps1` produces a
hash-verified 11.1.4 and the gate re-passed against it. F9 (Smart App Control)
is a **confirmed** release-engineering blocker — re-enabling SAC on this host
blocked the freshly built unsigned `qemu-system-x86_64.exe` on launch, so the
bundled win32 QEMU must be Authenticode-signed or the app must document a
SAC-off requirement; SAC has no per-app bypass. The shipped app bundles QEMU and pre-built guest
images and requires none of those tools at runtime — no WSL, Docker, Git Bash, or
`qemu-img` (nothing in the TS source invokes `qemu-img`). The only runtime
variable is the accelerator: WHPX needs the "Virtual Machine Platform" feature;
machines without it fall back to TCG (functional, much slower boots). Corollary
for release engineering: guest images must be built in Linux CI from the release
commit — Windows build hosts cannot produce them without elevation/dev-mode
workarounds (F2), and the boot gate will happily pass on stale images (see Setup
notes).
