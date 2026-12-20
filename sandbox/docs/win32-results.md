# win32 P0 gate — RESULTS (titan, Windows/x64, 2026-12-20)

Executed top-to-bottom per `docs/win32-handover.md` on branch `p0-dir-packaging`
(commit `83f8218`). **Verdict: PASS.** The P0 directory package builds, validates,
smokes and ran a full VM lifecycle on win32/x64. No packaging defects found.
SAC was disabled locally for the test run only — this does **not** close the
spike-F9 release blocker.

## Environment

- Host: titan, Windows x64 (10.0.26300), dual-boot with the Linux side.
- System Node was **v26.5.0** (scoop) — incompatible with `engines: >=24 <25` +
  `engine-strict=true`. Installed **portable Node v24.24.0** (official nodejs.org
  zip, SHA256 verified against `SHASUMS256.txt`) under `C:\Users\semidark\tools\`;
  all gate steps ran under it via PATH. No system-wide install.
- npm 11.21.3, git 2.47.1, MSYS2 present (`C:\msys64`, bash 5.3.20).
- Smart App Control: initially **On** — it blocked `qemu-system-x86_64.exe`
  launch ("blocked by your organization's Device Guard policy", exit 4551) while
  `qemu-img.exe` ran, i.e. per-file hash-reputation decisions, matching the F9
  symptom. User disabled SAC for the test run; state during testing: **Off**.

## Deviations from the handover (recorded; no source edits)

1. **Step 2 (`build:qemu:win`) not re-run:** `sandbox/resources/qemu/win32/` was
   already built on this boot (2026-12-14, QEMU 11.1.4, MANIFEST matches the
   `scripts/qemu.version` + `scripts/qemu.sha256` pins). The handover's "not
   staged anywhere" was stale for this host. `package:check` independently
   verified hashes/PE format, satisfying the step's intent.
2. **Step 3 (images) already satisfied:** full x86-64 set present in
   `sandbox/images/` (handover source #1).
3. Bonus: ran the packaging.md spaced-path relocation gate at validator+CLI level
   (copy to a path containing spaces → `package:verify` + `vb ls`, both OK).

## Step results

| Step | Result |
| --- | --- |
| 1 `npm ci` | exit 0, 449 pkgs. `install-scripts` blocked `electron-winstaller@5.4.0` (`select-7z-arch.js`) — reported, not approved; irrelevant to the `--dir` target (NSIS-only). 19 audit findings (13 mod / 5 high / 1 crit) — separate release review per packaging.md. |
| 4 `npm run build` | exit 0 |
| 5 `package:check` | `check-package-assets OK — target win32/x86_64, 23 checks` |
| 6 `package:dir` | exit 0 — electron-builder 26.18.0, Electron 38.8.6, `release\win-unpacked`. No "unexpected top-level entry" issue: the win builder places `LICENSE.electron.txt` / `LICENSES.chromium.html` at `win-unpacked` top level, not inside `resources/` (unlike mac). Cosmetic warning: "author is missed in the package.json". |
| 7 `package:verify` | `check-packaged-app OK — target win32/x86_64, 101 checks` |
| 7 `test:package:smoke` | `packaged smoke PASS: CLI help/list, version 0.1.0, system-Node worker imports, packaged layout precedence` |
| 7 `vb help` / `vb ls` | exit 0 / `no vms — create one: vb create <id> --workspace <dir>` |
| 8 lifecycle | `create` 0 → `start` 0 → `ls`: `p0gate running OPEN (policy none) 4096MiB/2cpu` → file round trip ✓ → `stop`: `stopped(user-stop)` 0; QEMU + worker processes gone (0/0) |
| 8 round trip | host→guest: `host-to-guest.txt` visible in guest `/workspace` ✓ (latency >35 s, ≤4 min — davfs2 attribute-cache; observation, not defect). guest→host: `guest-to-host.txt` on host workspace in ~10 s ✓ |
| 8 `vb ssh` | refused, exit 1 — "debug key not found … Packaged releases never ship the vm-debug private key…" → expected pass |
| 9 `test:boot:strict:portable` (x86_64/WHPX) | `ALL PORTABLE STRICT BOOT TESTS PASSED` exit 0 — microvm/WHPX, login in 12.7 s, lo-only containment, mux tunnel, both sync directions, egress + Fake-DNS/tproxy + policy deny, SSH over mux, base images unchanged |
| Packaged UI (manual) | `release\win-unpacked\ValenceBox.exe` launched; window rendered; start/stop/refresh, serial console, quit-survives and reconnect all verified by the operator. Note: the UI is create-less **by design** (IPC surface is `getStatus/refresh/select/start/stop/serialInput/clipboard*` only, `main.ts:355-376`; the renderer's empty state prints the `vb create` command, `renderer.ts:115`). packaging.md acceptance says "Create/start a VM via the packaged CLI **or** UI" — satisfied via the packaged CLI. |

## Packaged tree

- `resources/` top level: `app`, `images`, `licenses`, `qemu` — exactly the four
  expected entries.
- `resources/images/`: only the four allowlisted files (`base-manifest.json`,
  `initramfs.bin`, `root.qcow2`, `vmlinuz.bin`) — no workspace disk, no debug
  keys.
- `resources/licenses/`: `LICENSE`, `THIRD_PARTY_LICENSES.md`.
- `resources/qemu/win32/`: `MANIFEST.json`, `qemu-system-x86_64.exe`
  (83,430,439 B), `qemu-img.exe` (12,907,427 B), `pc-bios/`, 14 DLLs
  (glib stack, pixman, slirp, zstd, winpthread, …).

## Signing / SAC

`Get-AuthenticodeSignature`: staged `qemu-system-x86_64.exe` → **NotSigned**;
packaged copy → **NotSigned**; `ValenceBox.exe` → **NotSigned**. SAC was
disabled locally for this test run only; the F9 blocker (unsigned self-built
QEMU blocked by Smart App Control on a SAC-On host) remains open for release.

## Findings (no code defects)

1. Handover premise stale for this host (QEMU tree already built) —
   `docs/win32-handover.md` "Environment" section.
2. Cosmetic electron-builder warning: `author` missing in `sandbox/package.json`.
3. Host→guest sync latency on win32 observed >35 s (≤4 min) for a file created
   after unison's last scan — davfs2 attribute-cache behavior; the §7.5
   heartbeat keeps it bounded. Guest→host ~10 s.
4. `findNodeBinary` does not enforce the Node-24 pin at runtime (picks any
   PATH `node.exe`); workers ran under Node 26 in one dev-tree session without
   complaint. Pin is policy, not enforcement — worth a follow-up decision.

## Left unverified

- Full VM lifecycle from the spaced-path copy (only `package:verify` + `vb ls`
  were run there).
- Clean-credential release SSH, Authenticode signing / SAC-off-free launch,
  notarization analogues — all P1.
