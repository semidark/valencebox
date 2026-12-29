# Release Pipeline Runbook

Companion to `.github/workflows/release.yml`. Scope: **self-contained native
Rust bundles** — one per platform, zero-flag `vb` usage — published to GitHub
Releases. Since v0.2.0 the product is the Rust stack only (`vb` CLI +
`vb-workerd` + staged QEMU + guest images); there is **no Electron app, no
desktop terminal**, and the frozen TS oracle (`sandbox/`) is never built or
run by the pipeline. All platforms use the `vb ssh` / `vb attach` flow over
the virtio-serial mux tunnel.

For deeper context: `docs/rewrite/oracle-freeze-build-decoupling.md` (why the
TS tree is frozen), `AGENTS.md` (strict containment, host-dir-canonical
workspace), `CODE_SIGNING.md` (signing policy).

## Honest signing status (read this first)

**All three bundles ship UNSIGNED.** Anyone testing a release on a clean host
must account for this:

| Platform | Artifact | Signing status | Consequence for users |
|---|---|---|---|
| Linux x64 | `valencebox-<tag>-linux-x64.tar.gz` | Unsigned | Runs; no reputation signal |
| Windows x64 | `valencebox-<tag>-win-x64.zip` | **Not signed** — spike F9 blocker OPEN | Smart App Control (when On) blocks the unsigned self-built QEMU on launch; test hosts need SAC off. Authenticode signing via SignPath is planned, not active |
| macOS arm64 | `valencebox-<tag>-mac-arm64.tar.gz` | **Ad-hoc signed only, NOT notarized** | Gatekeeper quarantine must be removed manually (`xattr -dr com.apple.quarantine <dir>`); no Developer ID |

Evidence: `sandbox/docs/win32-results.md` (F9), `CODE_SIGNING.md` (SignPath
pending). The workflow leaves a `P1/SignPath hook` comment block marking where
the signing pass will be inserted once certificates exist (win: bundle →
sign `vb.exe` + staged QEMU binaries → regenerate `MANIFEST.json` → re-verify
→ zip).

## Cutting a release

1. Tag and push (the tag name **is** the version — no manifest bump needed: the
   Rust workspace keeps version `0.0.0`, which is the intentional pin until
   the first *final* release; see `engine-rs/Cargo.toml` comment and
   `engine-rs/review/PARITY-MATRIX-2026-12-24.md` M-36):

   ```sh
   git tag v0.2.0-rc1
   git push origin main --follow-tags   # tag push triggers the workflow
   ```

2. Watch **Actions → Release**. Expect roughly: images ~30-60 min, each
   platform leg 60-120 min (QEMU builds from pinned source dominate; the macOS
   leg is slowest on 3-core M1 runners). Job cap is 6 h; legs are set to 360
   min.
3. When all legs pass, the `publish` job creates a **draft** release with the
   three archives + `SHA256SUMS.txt`, marks it a **pre-release** when the tag
   has a suffix (`-rc1`, `-beta`, …), then flips it **public** automatically.

### What CI does (4 jobs)

- **images** (ubuntu-24.04): `bash scripts/build-guest.sh --arch amd64 &&
  bash scripts/build-guest.sh --arch arm64` builds both guest arch sets
  (amd64 native docker, arm64 via buildx emulation; output `stage/images/`),
  tars the allowlisted files only (`root*.qcow2`, `vmlinuz*.bin`,
  `initramfs*.bin`, `base-manifest*.json` **plus the `vm-debug` keypair** —
  never `workspace*.qcow2`) and uploads a short-lived artifact.
- **linux-x64 / win-x64 / mac-arm64**: each native leg stages the images,
  builds QEMU from the pinned source **natively** (docker on Linux, MSYS2
  UCRT64 on Windows, Homebrew on macOS), builds the Rust binaries
  (`vb-bin` → shipped as `vb` + `vb-workerd`) with the MSRV-pinned toolchain
  (`dtolnay/rust-toolchain@1.93.1`), then assembles a **zero-flag bundle**:

  ```
  valencebox-<tag>/
  ├── README.md
  ├── vb                    # the CLI (vb-bin renamed; .exe on Windows)
  ├── vb-workerd            # worker binary (sibling; .exe on Windows)
  ├── resources/qemu/<platform>/   # MANIFEST.json, pc-bios, qemu-img, qemu-system-*
  └── images/               # both guest arch sets + vm-debug + vm-debug.pub
  ```

  Every assemble step is fail-closed: broken staged inputs abort the leg (the
  `test -f`/`Test-Path` checks per platform). linux/mac tar the bundle
  (`tar czf` into `sandbox/release`-free repo-root path); win zips it (`7z a
  -tzip`, never `Compress-Archive` — large-file bug) and wraps the zip in a
  `-transport.tar.gz` because `download-artifact@v8` extracts a bare `.zip`
  artifact. Each leg uploads its archive as a short-lived artifact.
- **publish** (needs all legs): downloads every `valencebox-*` artifact,
  unwraps the Windows transport wrapper back into the distributable zip,
  computes `SHA256SUMS.txt` over all three archives via explicit `test -f`
  checks (a partial set fails the job — no incomplete releases), publishes
  via `softprops/action-gh-release` (draft → public, `prerelease` for `-rc`
  tags). A failed leg means no release is created.

### Manual post-steps (always, after the release is public)

Boot gates stay **manual** per repo policy — standard runners have no
KVM/VMX, so the release workflow never boots a VM. On a real host per
platform, against the downloaded bundle (zero-flag layout):

```sh
# extract anywhere, then:
./vb create demo
./vb start demo
./vb ssh demo -- 'uname -a'        # mux-tunnel SSH (vm-debug key ships in images/)
./vb attach demo                    # serial console
./vb stop demo && ./vb rm demo --yes
```

Also verify integrity of what you downloaded:

```sh
sha256sum -c SHA256SUMS.txt   # or: shasum -a 256 -c SHA256SUMS.txt on macOS
```

**Windows SSH key ACLs:** zip extraction grants inherited read ACLs and
OpenSSH for Windows refuses a key that is not private. If `vb ssh` reports
"Permissions … are too open", once per extraction:

```bat
icacls images\vm-debug /inheritance:r /grant:r "%USERNAME%":R
```

macOS/Linux tarballs preserve the 0600 mode from the archive — no step there.

**SSH credentials:** the `vm-debug` ED25519 keypair ships in every bundle
`images/`. This is deliberate (owner decision 2026-12-29): the guest has **no
NIC**, strict containment is the only mode, and the mux tunnel is the sole
ingress — so the package must carry the only credential that can reach the
guest, or `vb ssh`/`vb attach` are dead on arrival. `build-guest.sh`
generates a fresh keypair per build and bakes the public half into the guest's
`authorized_keys`. Treat it as a per-build debug/test credential, not a
production secret: the guest cannot reach the network by construction.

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
  artifact upload (see publish job).
- **macos-latest** is now the free M1 arm64 image (3 cores, 7 GB RAM, 14 GB
  SSD) for public repos — the native darwin/arm64 leg. No nested
  virtualization (irrelevant here: the leg never boots a VM). Intel macs are
  opt-in (`-intel`) and not a P0 target.
- **Quotas**: public-repo standard-runner compute is free; artifact storage
  has a 500 MB free quota, so all artifacts use `retention-days: 1` — the
  release assets themselves live on the GitHub Release, not in artifacts.
  Individual release assets must stay < 2 GiB (bundles are ~1-1.5 GB).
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
| any leg | Assemble step `test -f`/`Test-Path` throws | A real fail-closed gate: staged inputs are wrong (missing MANIFEST.json / qemu binary / images / vm-debug). Fix the inputs, do not bypass the validator |
| mac-arm64 | Job "cancelled" with **zero steps listed**, `run_started_at: null` | Hosted arm64 macOS runner was never provisioned (scarce free M1 capacity, ~15 min queue then cancellation). Not a pipeline bug — re-run the job/run; if it repeats, split the run's mac leg into its own rerun window |
| publish | `gh release edit` fails | Fixed: the flip step passes `-R "$GITHUB_REPOSITORY"` — the job has no checkout, so without it `gh` dies with `fatal: not a git repository`. Historical causes: "Immutable Releases" or a permissions hiccup. Fallback: `scripts/release/finalize.sh <tag>` |

**Re-running:**

- Re-run failed jobs from the Actions UI (artifact uploads use
  `overwrite: true` and the release publish step is idempotent per tag).
- Or trigger everything fresh via **Actions → Release → Run workflow**
  (`workflow_dispatch`), entering the existing tag (e.g. `v0.2.0-rc1`) in the
  `tag` input. Without the input it would use the branch name — always fill
  it in for dispatch runs.
- Concurrency is grouped per resolved tag (`publish-release-<tag>`), so two
  runs for the same tag queue instead of racing.

**Fallback helper:** `scripts/release/finalize.sh <tag>` flips a draft release
public when the workflow's flip step failed (or you deliberately kept the
draft). See `scripts/release/README.md`.

## What this pipeline deliberately does NOT do

- No desktop app, no terminal, no Electron, no npm: the bundle is `vb` +
  `vb-workerd` + QEMU + images only. The frozen TS oracle is never built.
- No boot/VM tests in CI (no KVM on standard runners; gates are manual).
- No signing yet (SignPath hook points are marked in the workflow).
- No cross-compilation: three native legs, by construction.
- No Windows `.msi`/SAC-ready distribution: win ships as a plain zip.
