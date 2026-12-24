# vb-accept — acceptance-evidence and RUN-REPORT model

Deterministic evidence model for the skip-aware required-gate
specification in `docs/rewrite/PLAN.md` §4, consumed by the M6
complete-core adoption gates. Workspace member of `engine-rs` (listed in
the root `members` list; no standalone `[workspace]` table). Zero third-party
dependencies — std only.

## What it contains

- `RunReport` — every report field PLAN.md §4 requires: run ID, baseline
  commit/dirty state, engine executable/entry digest, actual tool/runtime
  versions, platform/architecture, command, requested settings, **effective**
  settings or explicitly unknown, prerequisite checks, named
  scenario/terminal evidence, skip/error output, artifact locations.
- `Disposition` (`PASS`/`FAIL`/`BLOCKED`/`N-A`) with the PLAN's exact
  semantics, and `Applicability` — the only route to N/A is an approved
  milestone/platform applicability rule, never absent tooling/assets.
- `SkipRecognition`/`SkipVerdict` — recognizes the actual observed skip
  wordings (`SKIP:`, `SKIPPING worker integration tests`, `SKIPPED`, bare
  `SKIP`), case-insensitively, plus zero-marker-success detection (exit 0
  without named scenario evidence).
- `decide()` — computes the disposition with per-field provenance (`Reason`
  entries naming the field that decided). Precedence: approved N/A →
  BLOCKED (environment not established) → FAIL (execution/evidence
  deficiencies) → PASS (all requirements enumerated in provenance).

## What it is not

Not a live gate runner. It executes nothing and reads no logs; a future
runner adapter captures suite output, builds a `RunReport`, and calls
`decide()`. "Suite output is data, not permission to relax requiredness."

## Verification

```sh
cargo test -q --manifest-path engine-rs/crates/vb-accept/Cargo.toml
cargo clippy -q --manifest-path engine-rs/crates/vb-accept/Cargo.toml \
    --all-targets -- -D warnings
```
