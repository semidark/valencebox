# win32 P0 gate — handover for the Windows-side agent

> Read this first. You are running the **Windows/x64 P0 directory-packaging gate**
> on the Windows boot of titan (dual-boot machine — same hardware as the Linux
> side). This is the last unverified P0 platform on this branch; Linux/x64 and
> macOS/arm64 are already green (see `sandbox/docs/packaging.md`).

## Mission

Prove — with real evidence, on Windows — that the P0 directory package builds,
validates, smokes and runs a VM lifecycle on win32/x64. Report defects instead
of hiding them; fail-closed surprises are findings, not failures of the gate.

## Branch / code

- Branch: **`p0-dir-packaging`** (freshly pushed to `origin`, i.e.
  `git@github.com:semidark/valencebox.git`).
- Get it: `git fetch origin p0-dir-packaging` then `git checkout p0-dir-packaging`
  (or clone the repo and check out that branch). If a checkout already exists on
  this Windows side (e.g. `~/Projects/valencebox`), fetch + checkout instead of
  copying from the Linux side.
- Most work runs from `sandbox/`; the QEMU build (Environment below) runs from
  the repo root.
- **No signing, no commits, no installs beyond what the steps require, no
  source edits** — report defects with file:line instead.

## Environment

- Windows on titan (same hardware as the Linux side). Terminal: PowerShell 7 if
  available, else Windows PowerShell.
- **Node 24 LTS is required** (`engines: >=24 <25`). Install the x64 MSI from
  nodejs.org or `winget install OpenJS.NodeJS.LTS`. Verify `node -v` is 24.x.
  Older system Node is not sufficient.
- The win32 QEMU tree is **not staged anywhere** (verified on both other hosts —
  `stage/resources/qemu/win32/` is empty). It MUST be built here:
  `pwsh scripts/build-qemu.ps1` from the repo root (MSYS2 toolchain —
  follow the script's prerequisites; pins in `scripts/qemu.version` +
  `scripts/qemu.sha256`, produces `MANIFEST.json`). This is the long step; run
  it first and in the background if possible.
- Guest **images** are gitignored and not on this machine. The x86-64 set is
  needed: `root.qcow2`, `vmlinuz.bin`, `initramfs.bin`, `base-manifest.json`
  (and for dev-tree boot tests additionally `workspace.qcow2` + `vm-debug` +
  `vm-debug.pub`). Sources, in order:
  1. An existing copy on this Windows boot (same paths as the Linux side:
     `C:\Users\<you>\Projects\valencebox\stage\images\` or wherever a checkout
     lives).
  2. A shared/accessible volume that can reach the Linux side's
     `~/Projects/valencebox/stage/images/`.
  3. `scp`/`rsync` from `semidark@titan.lan:/home/semidark/Projects/valencebox/stage/images/`
     (the Linux side of THIS machine — reachable over the LAN by IP).
- Docker is at `/usr/bin/docker` on the Linux side (v29) if a rebuild ever
  becomes unavoidable — but copying is preferred.

## Steps (record every command + output)

1. `npm ci` from `sandbox/` under Node 24.
   - Caveat: npm `allowScripts` blocked `electron-winstaller@5.4.0`'s install
     script on the Linux side. On Windows the win packager may need that
     script; if `npm ci` fails because of it, say so explicitly (do not force
     scripts blindly without reporting).
2. `pwsh scripts/build-qemu.ps1` (repo root) — expect a populated
   `stage/resources/qemu/win32/` (MANIFEST.json, `qemu-system-x86_64.exe`,
   `qemu-img.exe`, `pc-bios/`, UCRT DLLs). Copy it to
   `sandbox/resources/qemu/win32/` — the frozen packaging validators read
   their staged inputs from `sandbox/`.
3. Copy the x86-64 guest images into `sandbox/images/` (the 4 files above;
   same rule — frozen packaging input path).
4. `npm run build` (tsc + copy-renderer) — must pass.
5. `npm run package:check` — expect `check-package-assets OK — target
   win32/x86_64` (this validates the staged tree including PE format of every
   .exe and the UCRT dll layout).
6. `npm run package:dir` — electron-builder win dir target, output under
   `sandbox/release/`. It will download Electron (network needed).
   - **Known risk:** on mac the builder added top-level license boilerplate
     (`LICENSE.electron.txt` etc.) to `Contents/Resources`. Windows may add its
     own top-level entries in `resources/`. If `package:verify`/`afterPack`
     rejects with "unexpected top-level entry", **report the exact entries and
     the full resources listing** — do not silently edit the validator unless
     the entries are obviously safe builder boilerplate (then record the edit
     and rationale).
7. Find the packaged resources dir: `sandbox/release/win-unpacked/resources`
     (verify; the config resolves it via `packager.getResourcesDir`).
   Then:
   - `npm run package:verify -- "<abs resources dir>"`
   - `npm run test:package:smoke -- "<abs resources dir>"`
   - `node "<resources>/app/dist/cli/vb.js" help` and `ls --state-dir <isolated>`
8. **Packaged VM lifecycle** (mirror the Linux-side run; use an isolated state
   dir and an unrelated empty workspace — do NOT touch any pre-existing
   registry/VM):
   - `vb ls --state-dir <isolated>` → expect "no vms" text.
   - `vb create <id> --state-dir <isolated> --workspace <ws> --yes`
   - `vb start <id> --state-dir <isolated> --yes` → poll `vb ls` until running.
   - File round trip via `vb attach` (serial console): host→guest marker file
     appears in guest `/workspace`; guest→host file appears on the host
     workspace (unison/WebDAV over the mux tunnel).
   - `vb stop <id> --state-dir <isolated>` → worker exits, status `stopped(...)`.
   - `vb ssh` on the packaged build is expected to REFUSE (no vm-debug key
     packaged) — that refusal is a pass, not a defect.
9. Optional but valuable: `GUEST_ARCH=x86_64 ACCEL=whpx npm run
   test:boot:strict:portable` (dev tree; needs the dev images incl.
   workspace.qcow2 + vm-debug in `sandbox/images/`).

## Smart App Control (SAC) — expected landmine

- These executables are **unsigned** (P0 does no signing). If launching QEMU or
  the app is blocked (Smart App Control "On", or SmartScreen), that is the
  **known spike-F9 release blocker (P1), NOT a defect of this branch's
  packaging work**. Report the SAC state and the exact error.
- If a local test really needs SAC off to proceed, you may do that for the test
  run only, and must state it plainly in the report — disabling SAC locally
  does NOT close the release blocker.
- Also report `Get-AuthenticodeSignature` of
  `resources/qemu/win32/qemu-system-x86_64.exe` (compact one-liner).

## Report back

- Node version, MSYS2 presence/version, whether `npm ci` needed workarounds.
- Verbatim tail: package:check / package:dir / package:verify (counts) /
  test:package:smoke / lifecycle commands with exit codes / boot test result if
  run.
- Full top-level listing of the packaged `resources/` dir + `resources/qemu/win32/`.
- Defects with file:line (validator config, docs) — none expected, but the mac
  run found two, so assume at least a surprise or two is possible.
- SAC status + signature status + what was left unverified.

## Constraints

No signing/notarization (P1), no commits, no edits to repo files without
recording the diff, no further delegation, no network beyond what the steps
need. Everything about layout/limits lives in `sandbox/docs/packaging.md` —
read it before concluding anything is wrong.
