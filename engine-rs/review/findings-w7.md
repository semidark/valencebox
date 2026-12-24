# W7 — Baseline / claim verification (executor)

Route: `llama-cpp/qwen-4-35b#xhigh` · Executor — the only agent allowed to build/run. Strict sequencing (single cargo/target-lock consumer). No source edits; no live-registry access.

## Verified baseline at HEAD `9a9dd00`

| Claim | Method | Observed | Match | Evidence |
|---|---|---|---|---|
| c1: `cargo test --workspace` → 1403/0 | suite run (exit via PIPESTATUS) | exit 0, **1403 passed / 0 failed / 0 ignored** (126 result lines) | ✅ exact | `/tmp/opencode/w7-cargo-test-workspace.log` |
| c2: clippy `-D warnings` clean | full workspace clippy | exit 0, zero output | ✅ exact | `/tmp/opencode/w7-clippy.log` |
| c3: gate manifest → 17/17 PASS | `vb-accept-run gates/m6-gates.json` | exit 0, **17/17 PASS** (summary JSON parsed) | ✅ exact | `/tmp/opencode/vb-accept-m6/run-review.log`, `summary-review.json` |

### Supporting runs
- Release rebuild of `vb-bin`/`vb-workerd`/`vb-accept-run` → exit 0.
- Focused regression `vb-cli` + `vb-bin` → exit 0, 127 passed / 0 failed (7 result lines).

## Discrepancies

None. Minor observation: the evidence dir accumulates per-gate report dirs from prior runs (85 dirs) — the summary file itself is unambiguous.

## Optional M6-R1 live spot-check

Skipped by design (conditional on doubt after step 5; none remained). The
strict-boot + cli-blackbox gates already exercise stop → `rm --yes`
(VM-dir-removed) and the rm running-refusal marker at HEAD.

## Integrity confirmation

- `git status --short` → **empty** (no source/config/doc changes attributable to W7).
- Live registry untouched (`~/.local/share/valencebox` mtime 2026-12-21, predates session); every command used disposable state dirs under `/tmp/opencode`.
- No stray QEMU/worker processes remain from the gate run.
- No commits, no pushes, no delegation.

**Verdict: recorded baseline (c1, c2, c3) fully VERIFIED at HEAD `9a9dd00`.**
