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
| `HANDOVER-P11-egress-plain-http.md` | Branch report for the P11 plain-HTTP forwarding remediation (`vb-egress-io`: C-08/C-09/C-10, M-01–M-04); code merged at `f7221fa`, outer visibility in `docs/archive/HANDOVER-pre-merge-fixes.md`. |
| `HANDOVER-windows-ci.md` | Run-sheet for the native Windows 11 session closing the §3 merge gates (fully green windows leg); superseded by the round-1/2 remediation ledgers. |
| `HANDOVER-pre-merge-fixes.md` | The pre-merge remediation ledger for the SOTA-2 R1 review (C-01…M-37 + R2 slices): per-item branch/commit/verification rows incl. the box-5 3-OS live smoke evidence. Archived at R2 final sign-off (2026-12-29) per M18.2. |
| `HANDOVER-round2-pre-merge.md` | The SOTA-2 R2 review plan & cleanup pass (slices S1–S5, R2-H*/M* items, owner decisions); the immediate predecessor to the `main` merge of PR #18. Archived alongside the ledger at final sign-off (2026-12-29) per M18.2. |

Cross-references: the checklist and design cite these files; links inside this
directory are relative and remain valid after the move.
