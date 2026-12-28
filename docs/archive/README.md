# docs/archive — process artifacts from the engine-decoupling / multi-VM effort

One-time process artifacts, kept for provenance. Content here is historical:
it documents *how* the work in `docs/designs/` and the verification in
`docs/manual-inspection-checklist.md` came to be. Do not treat it as live
documentation.

| Artifact | What it is |
|---|---|
| `2026-12-17_DRIFT_REPORT.md` | Drift report: the 19 findings from verifying the design against `main` (2026-12-17, base `9fe6263`). |
| `egm-artifacts/` | The EGM review trail: `design_draft.md`, the brainstorm/critic/goldfish/zoom-out review reports, and `concepts_brief.md` (decision ledger, decisions 1–9). The merged design is `docs/designs/engine-decoupling-multi-vm.md`. |
| `HANDOVER-linux-retest.md` | Agent run-sheet for the Linux re-verification; results in checklist §7.3/§7.5. |
| `HANDOVER-macos-reverify.md` | Agent run-sheet for the macOS leg (re-verification at the Windows-leg HEAD + TCG/HVF re-gates at the sync-stall fix); results in checklist §7.6. |
| `HANDOVER-windows.md` | Agent run-sheet for the Windows leg (named-pipe control plane, WHPX); results in checklist §7.4. |
| `HANDOVER-rust-rewrite.md` | Pre-implementation handover for the TS→Rust rewrite (2026-12-19/22); superseded by the merged `engine-rs/` implementation and `docs/rewrite/PLAN.md`. |

Cross-references: the checklist and design cite these files; links inside this
directory are relative and remain valid after the move.
