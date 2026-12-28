# Release Pipeline Runbook

Companion to `.github/workflows/release.yml`. Scope: P0 **directory packages**
(ordinary unpacked files, no installers, no auto-updates) published to GitHub
Releases. Since C-19c every package leg also builds the native Rust engine
(`vb-bin` + `vb-workerd` from `engine-rs/`) and ships it as
`valencebox-<tag>-<platform>-rust.tar.gz`, so a release carries both the
Electron-era package and the native binaries. Deeper packaging context:
`sandbox/docs/packaging.md`; signing policy: `CODE_SIGNING.md`.

## Honest signing status (read this first)

**All three packages ship UNSIGNED.** Anyone testing a release on a clean host
must account for this:

| Platform | Artifact | Signing status | Consequence for users |
|---|---|---|---|
| Linux x64 | `valencebox-<tag>-linux-x64.tar.gz` | Unsigned (no signing for Linux dir packages) | Runs; no reputation signal |
| Windows x64 | `valencebox-<tag>-win-x64.zip` | **Not signed** — spike F9 blocker OPEN | Smart App Control (when On) blocks the unsigned self-built QEMU on launch; test hosts need SAC off. Authenticode signing via SignPath is planned, not active |
| macOS arm64 | `valencebox-<tag>-mac-arm64.tar.gz` | **Ad-hoc signed only, NOT notarized** | Gatekeeper quarantine must be removed manually (`xattr -dr com.apple.quarantine`); no Developer ID |

Evidence: `sandbox/docs/win32-results.md` (F9), `sandbox/docs/packaging.md`
(macOS ad-hoc), `CODE_SIGNING.md` (SignPath pending). The workflow leaves a
`P1/SignPath hook` comment block marking where the signing pass will be
inserted once certificates exist (win: package → sign → regenerate
`MANIFEST.json` → re-verify → archive).

## Cutting a release

1. **Bump the version** in `sandbox/package.json` to match the tag (the
   packaged `package.json` carries this version; keep it in sync with the tag).
2. Commit, then tag and push:

   ```sh
   git tag v0.1.1
   git push origin main --follow-tags   # tag push triggers the workflow
   ```

3. Watch **Actions → Release**. Expect roughly: images ~30-60 min, each
   package leg 60-120 min (QEMU builds from pinned source dominate; the macOS
   leg is slowest on 3-core M1 runners). Job cap is 6 h; legs are set to 360
   min.
4. When all legs pass, the `publish` job creates a **draft** release with the
   six archives (three platform packages + three native Rust binary
   tarballs) + `SHA256SUMS.txt`, then flips it **public** automatically.

### What CI does (5 jobs)

- **images** (ubuntu-24.04): `bash scripts/build-guest.sh --arch amd64 &&
  bash scripts/build-guest.sh --arch arm64` builds both guest arch sets
  (amd64 native docker, arm64 via buildx emulation; output `stage/images/`),
  tars the allowlisted files only (`root*.qcow2`, `vmlinuz*.bin`,
  `initramfs*.bin`, `base-manifest*.json` — never `workspace*.qcow2` or
  `vm-debug*` keys) and uploads a short-lived artifact.
- **linux-x64 / win-x64 / mac-arm64**: each native leg stages the images,
  builds QEMU from the pinned source **natively** (docker on Linux, MSYS2
  UCRT64 on Windows, Homebrew on macOS — cross-host packaging is impossible
  by construction: `electron-builder.config.js` `beforePack` throws on a
  platform mismatch), then runs `npm run build` → `package:check` →
  `package:dir` → `package:verify` → `test:package:smoke` and uploads the
  archive. Every validator is exit-code-gated: a failed gate fails the leg.
  Each leg then installs the MSRV-pinned Rust toolchain (same pin as the
  ci.yml rust job), runs `cargo build --release -p vb-bin -p vb-workerd` in
  `engine-rs/`, and uploads the binaries as
  `valencebox-<tag>-<platform>-rust.tar.gz` — fail-closed: a missing binary
  fails the leg.
- **publish** (needs all legs): downloads every `valencebox-*` artifact (the
  three package archives and the three Rust binary tarballs), unwraps
  the Windows transport wrapper back into the distributable zip, computes
  `SHA256SUMS.txt` over all of them, publishes via
  `softprops/action-gh-release` (draft →
  public). A failed leg means no release is created.

### Manual post-steps (always, after the release is public)

Boot gates stay **manual** per repo policy — standard runners have no
KVM/VMX, so the release workflow never boots a VM. On a real host per
platform, against the downloaded package:

```sh
# Linux (KVM):
ACCEL=kvm SCRATCH=/tmp/vb-rel npm run test:boot:strict:portable
# macOS (Apple Silicon):
GUEST_ARCH=aarch64 ACCEL=hvf npm run test:boot:strict:portable
# Windows (requires SAC off — see F9 note above):
$env:GUEST_ARCH="x86_64"; $env:ACCEL="whpx"; npm run test:boot:strict:portable
```

Also verify integrity of what you downloaded:

```sh
sha256sum -c SHA256SUMS.txt   # or: shasum -a 256 -c SHA256SUMS.txt on macOS
```

**SSH credential status:** packaged `vb ssh` **refuses by design**. The
`vm-debug` private key is dev-only, never packaged (the public key is baked
into the guest images; the private key stays out by construction). Release
credential provisioning is an open item — do **not** copy the dev key into an
installation to make packaged SSH "work". See `sandbox/docs/packaging.md`
(§ SSH credentials).

## Per-platform limits and runner facts

- **ubuntu-24.04 is pinned** (not `ubuntu-latest`, which already moved to
  26.04): stability + the guest images target ubuntu:24.04. Docker + buildx
  are preinstalled; the QEMU Linux build runs inside a docker build.
- **windows-latest**: MSYS2 preinstalled at `C:\msys64` (not on PATH —
  `build-qemu.ps1` locates it itself and does its own pacman sync). Docker is
  present but its backend is undocumented on the image → **no container
  builds on Windows**; guest images always come from the Linux images leg.
  Zipping uses 7-Zip (`7z a -tzip`), never `Compress-Archive` (large-file bug).
  The zip is then wrapped in `valencebox-*-win-x64-transport.tar.gz` for
  artifact upload: `download-artifact@v8` extracts a bare `.zip` artifact blob
  (the `.tar.gz` blobs arrive as raw files), so the zip must ride inside a tar
  or it lands unpacked in the publish job's `dist/`.
- **macos-latest** is now the free M1 arm64 image (3 cores, 7 GB RAM, 14 GB
  SSD) for public repos — the native darwin/arm64 leg. No nested
  virtualization (irrelevant here: the leg never boots a VM). Intel macs are
  opt-in (`-intel`) and not a P0 target.
- **Quotas**: public-repo standard-runner compute is free; artifact storage
  has a 500 MB free quota, so all artifacts use `retention-days: 1` — the
  release assets themselves live on the GitHub Release, not in artifacts.
  Individual release assets must stay < 2 GiB (packages are ~0.8-1.5 GB).
- **Spike risk (first run)**: arm64 guest build via buildx emulation on the
  x64 runner is the same mechanism verified locally on x64 Linux and Apple
  Silicon, but has no runner evidence yet. If the images leg fails on
  emulation, that is the first thing to suspect.

## Troubleshooting

**Which leg failed, and what it means:**

| Leg | Typical failure | Meaning / first move |
|---|---|---|
| images | docker/buildx error during `build-guest.sh` | Usually the arm64 emulation step; re-run once, then inspect `build-guest.sh` output |
| linux-x64 | `build-qemu.sh` docker build | Network/hash issue against `scripts/qemu.sha256`, or docker image pull failure |
| win-x64 | pacman / MSYS2 step | Let `setup-msys2` + the ps1's own sync re-run; do not pre-touch `C:\msys64` |
| mac-arm64 | brew dependency step | `build-qemu.sh` auto-installs brew deps; a transient brew/network failure is the usual cause |
| any leg | `package:check` / `package:verify` / smoke | A real fail-closed gate: staged inputs or the package are wrong — fix the inputs, do not bypass the validator |
| any leg | `Build app` fails with `TS5108 moduleResolution=node10` | Leg ran without `npm ci`: `tsc` resolved to a global TypeScript (TS6+) from the runner image. The `Install (pinned toolchain)` step (lockfile TS 5.9) must run before `Build app` — never rely on runner globals |
| linux-x64 / mac-arm64 | upload-artifact warns *"No files were found … valencebox-…tar.gz"* | The `Archive package` step wrote the tar into the job-default cwd (`sandbox/`) instead of `sandbox/release/`. The step must set `working-directory: sandbox/release` (win's proven shape) so the upload glob matches |
| mac-arm64 | Job "cancelled" with **zero steps listed**, `run_started_at: null` | Hosted arm64 macOS runner was never provisioned (scarce free M1 capacity, ~15 min queue then cancellation). Not a pipeline bug — re-run the job/run; if it repeats, split the run's mac leg into its own rerun window |
| publish | `gh release edit` fails | Fixed: the flip step passes `-R "$GITHUB_REPOSITORY"` — the job has no checkout, so without it `gh` dies with `fatal: not a git repository`. Historical causes: "Immutable Releases" or a permissions hiccup. Fallback: `scripts/release/finalize.sh <tag>` |

**Re-running:**

- Re-run failed jobs from the Actions UI (artifact uploads use
  `overwrite: true` and the release publish step is idempotent per tag).
- Or trigger everything fresh via **Actions → Release → Run workflow**
  (`workflow_dispatch`), entering the existing tag (e.g. `v0.1.1`) in the
  `tag` input. Without the input it would use the branch name — always fill
  it in for dispatch runs.
- Concurrency is grouped per resolved tag (`publish-release-<tag>`), so two
  runs for the same tag queue instead of racing.

**Fallback helper:** `scripts/release/finalize.sh <tag>` flips a draft release
public when the workflow's flip step failed (or you deliberately kept the
draft). See `scripts/release/README.md`.

## What this pipeline deliberately does NOT do

- No installers, no auto-updates, no bundled Node (the Node requirement is
  Electron-era only: v0.1.x workers need system Node 24 — see
  `sandbox/docs/packaging.md`; the native Rust binaries need no runtime).
- No boot/VM tests in CI (no KVM on standard runners; gates are manual).
- No signing yet (SignPath hook points are marked in the workflow).
- No cross-compilation: three native legs, by construction.
- `--publish never` stays inside `package:dir`; publishing is exclusively the
  `publish` job's job.
