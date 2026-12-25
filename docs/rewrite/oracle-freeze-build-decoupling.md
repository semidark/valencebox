# Rust-Only Transition: Oracle Freeze + TS-Free Build

* **Author:** Nico Thomaier + agent workstream
* **Status:** In planning — Workstream A runs on `plan/rust-rewrite`; Workstream B runs on `phase/build-decouple`
* **Date:** 2026-12-25
* **Decision:** `sandbox/` (TS oracle + Electron app) is on its way out. It stays in the repo **as a frozen behavioral reference only**; new features are **Rust-only**. The product is `engine-rs/` + the `vb` CLI + the staged QEMU/images assets. Agents working on the rewrite must not treat TS parity as a requirement for new features (parity obligations apply only to historically shipped TS verbs, recorded in `engine-rs/review/PARITY-MATRIX-2026-12-24.md`).

## Goal

1. Agents doing Rust work stop "caring about TS" beyond citing its behavior — achieved by doctrine (A), not by deletion (deletion stays a later milestone, gated on the build decoupling).
2. Image/QEMU/guest-tree builds stop living inside `sandbox/` and stop flowing through `npm` — achieved by relocation (B). No Node/TS exists inside the recipes today (`sandbox/scripts/build-guest.sh` = pure POSIX sh + Docker; `scripts/build-qemu.{sh,ps1}` = bash/PowerShell; `sandbox/guest/` = Dockerfiles + shell + the zero-dependency `guest-mux` Rust crate); the TS-ness is only the npm wrapper (`npm run images:all`), the location, and the staging paths.

---

## Workstream A — `plan/rust-rewrite` (this branch)

### A1. Option B balloon controller (separate feature, see `docs/designs/host-memory-overcommit-ballooning.md` §Option B)
Rust-only, worker-embedded, default-enabled per user decision. Not detailed here.

### A2. Oracle freeze (doctrine, small doc commits)
1. **`AGENTS.md`** — rewrite the top section: product = `engine-rs/`; `sandbox/` = frozen TS oracle reference; explicit agent rules: never modify `sandbox/**`, never port features to/from it, cite it only for behavior, new features are Rust-only. Keep the bootstrap/dev instructions but point them at the new build flow (after B lands).
2. **`sandbox/README.md`** — add a prominent freeze banner: "ORACLE REFERENCE — frozen. Do not maintain, port, run, or build. Read-only behavioral reference. (Doctrine: `docs/rewrite/oracle-freeze-build-decoupling.md`.)"
3. **`engine-rs/review/PARITY-MATRIX-2026-12-24.md`** — dated appendix: TS frozen as reference; new features Rust-only by product decision; matrix is a historical record of the TS-parity work.

---

## Workstream B — branch `phase/build-decouple` (parallel branch, created)

### B1. Relocate the build tree (mechanical; recipes unchanged in behavior)

| From | To |
|---|---|
| `sandbox/scripts/build-guest.sh` | `scripts/build-guest.sh` |
| `sandbox/guest/` (Dockerfile, Dockerfile.alpine, `etc/`, `usr/`, `guest-mux/`) | `guest/` (repo root) |
| staging: `sandbox/images/*` → | `stage/images/*` |
| staging: `sandbox/resources/qemu/<platform>/*` | `stage/resources/qemu/<platform>/*` |
| `scripts/build-qemu.sh` / `.ps1` `RESOURCE_DIR="sandbox/resources/qemu"` | `RESOURCE_DIR="stage/resources/qemu"` |
| `base-manifest.json` (in images dir) | `stage/images/base-manifest.json` |

Rules:
- `build-guest.sh`: output dir `images/` → `stage/images/` (it resolves relative to its own file location; adjust accordingly); Docker contexts stay the owning directory (`docker build guest/`), all COPY paths inside the Dockerfiles are context-relative → move the whole `guest/` tree atomically.
- Output file names must NOT change (`root.qcow2`, `vmlinuz.bin`, `initramfs.bin`, `workspace.qcow2`, `vm-debug`/`.pub`, `*-arm64.*` variants, `MANIFEST.json` provenance in `stage/resources/qemu/<platform>/`).
- `guest-mux` is a zero-crate Cargo project (`Cargo.toml` + `Cargo.lock` + `src/`, built with `cargo build --release --offline` inside the container) — move the whole directory; no vendoring exists.

### B2. Kill the npm entrypoints in product docs
- `npm run images:all` → `bash scripts/build-guest.sh --arch amd64 && bash scripts/build-guest.sh --arch arm64`
- `npm run images` → `bash scripts/build-guest.sh`
- `npm run build:qemu`/`build:qemu:win` → `bash scripts/build-qemu.sh` / `pwsh scripts/build-qemu.ps1`
- Leave `sandbox/package.json` as-is (oracle's own entrypoints, frozen reference).

### B3. Fix Rust fixtures + live docs that cite old paths / npm flow
- Fixtures (engine-rs, already known): `crates/vb-bin/tests/create.rs`, `crates/vb-bin/tests/create_confirm.rs`, `crates/vb-qemu-img/tests/qemu_img.rs` (reference `../sandbox/images` etc.).
- Live product docs (rewrite citations to the new flow):
  - `AGENTS.md` (bootstrap section: `npm install`, `npm run images:all`, `npm run build` → `cargo build` + scripts)
  - `docs/release-pipeline.md`
  - `sandbox/docs/qemu.md`, `sandbox/docs/build-from-source.md`, `sandbox/docs/packaging.md`, `sandbox/docs/win32-handover.md` — these are oracle-era but live docs; update paths/entrypoints
  - `sandbox/README.md` bootstrap bits (same pass as A2 banner)
- Historical records, dated appendices, and archives (`docs/archive/**`, `engine-rs/review/EVIDENCE-*.md`, `docs/designs/*`): **do not rewrite**; only add a dated pointer where it aids newcomers.

### B4. Dev-path story
- Packaged defaults are unchanged (`exe_dir/resources` + `exe_dir/images`, `vb-bin/src/paths.rs:62-78`).
- Dev flow: alias/env `VALENCEBOX_IMAGES_ROOT`/`VALENCEBOX_RESOURCES_ROOT` → `stage/images` / `stage/resources`, or pass `--images-root stage/images --resources-root stage/resources`.

### B5. Validation & gates (report actual output)
- Linux full rebuild: `bash scripts/build-qemu.sh`, `bash scripts/build-guest.sh --arch amd64` (+ `--arch arm64` if Docker buildx/binfmt available; else document the skip).
- `cargo test --workspace` exit 0; clippy `--workspace --all-targets -D warnings` clean.
- Boot smoke: scratch VM via the new `stage/` paths (like `docs/designs/host-memory-overcommit-ballooning.md` verification), `vb ssh` works (vm-debug key must land in `stage/images`).
- macOS/Windows recipes: compile/verify on those hosts (existing gating model — state it honestly).

### B6. Constraints (mandatory)
- Do NOT modify anything under `sandbox/src/**`, `sandbox/test/**`, `sandbox/scripts/check-*.js` (oracle app source/fixtures stay frozen).
- Do NOT delete `sandbox/` and do NOT remove the npm wrappers from `sandbox/package.json`.
- No new dependencies; no `unsafe`; no dependency on Node at build time anywhere new.
- Do NOT push; commit at green on `phase/build-decouple` only.

### B7. Deliverables
- Clean commits on `phase/build-decouple` (relocate, entrypoints, fixtures, docs) with evidence in the commit messages.
- AGENTS.md bootstrap section rewritten so a fresh Rust agent can go from a clean tree to a running `vb` with bash/cargo only.
- After landing: `sandbox/` contains only the frozen Electron app + behavior reference; nothing a Rust agent must build.

---

## Branching, sequencing, and the deletion milestone

- Branches: `plan/rust-rewrite` (A) and `phase/build-decouple` (B), both local, never pushed. B diverges from A's HEAD at creation; A and B both touch `AGENTS.md` but in disjoint sections (A: top doctrine; B: bootstrap) — standard merge, minor conflicts only. Land in either order.
- If both agents must run in the same working directory, run them sequentially, or give B its own worktree: `git worktree add /tmp/opencode/vb-b-decouple phase/build-decouple` and run the fresh agent with that as its working directory.
- **Deletion milestone (later, separate decision):** once B lands and TS is truly shuttered, delete `sandbox/` in one commit, strip/minimize TS citations, mark the matrix "historical". Git history keeps the oracle recoverable.

## Fresh-agent kickoff (workstream B)

```bash
# in the fresh agent session (this repo):
cd /home/semidark/Projects/valencebox-plan-rust-rewrite
git checkout phase/build-decouple        # branch already exists locally
# Then: read the plan (this file) §Workstream B and implement it end-to-end.
# Constraints: see B6. Gates: see B5. Deliverables: see B7. No push.
```
Suggested one-line prompt for the fresh agent:
> "Implement Workstream B of `docs/rewrite/oracle-freeze-build-decoupling.md` on the existing local branch `phase/build-decouple` (check it out first): relocate the TS-free build tree out of `sandbox/` (scripts, `guest/`, staging to root `stage/`), remove npm from the flow, fix the listed Rust fixtures and live docs, keep recipes byte-behavior-identical, respect the B6 constraints, run the B5 gates, commit at green on that branch, don't push."
