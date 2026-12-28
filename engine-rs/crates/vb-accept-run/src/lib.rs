//! # vb-accept-run — the M6 acceptance-gate RUNNER (PLAN.md §4)
//!
//! PLAN.md §4 defines the skip-aware required-gate specification and says
//! "The runner is not implemented". This crate implements it: it executes
//! gate commands declared in a strict JSON gate manifest, captures the
//! combined output into an evidence dir **before any cleanup** (PLAN:
//! "Preserve logs deliberately before disposable scratch cleanup"), builds
//! one [`vb_accept::RunReport`] per gate with every PLAN-mandated field, and
//! delegates the final PASS/FAIL/BLOCKED/N-A disposition to
//! [`vb_accept::decide`] — the runner never re-invents disposition rules.
//!
//! ## Module map
//!
//! - [`spec`] — [`GateSpec`] and the prerequisite-check vocabulary
//!   (`FileCheck`, `CommandCheck`, `FnCheck`).
//! - [`manifest`] — strict, fail-closed JSON manifest parsing
//!   (`parse_manifest_file`/`parse_manifest_str` → [`RunPlan`]).
//! - [`runner`] — [`run_gate`]/[`run_all`]: prerequisites → spawn under
//!   deadline → artifact-first capture → decide → custom-skip override.
//! - [`report_json`] — [`report_to_json`]/[`summary_to_json`] writers
//!   (dependency-free, via `vb_model::json`).
//! - the `vb-accept-run` binary — CLI: `vb-accept-run <manifest.json>
//!   [--summary <path>]`; exit codes 0 (no FAIL/BLOCKED), 1 (any FAIL),
//!   2 (any BLOCKED, no FAIL), 3 (manifest/usage/IO/runner failure).
//!
//! ## Disposition mapping (how evidence becomes a verdict)
//!
//! - **N-A** — manifest `applicable: false` with an approved
//!   `notApplicableRule`; the command is never executed.
//! - **BLOCKED** — a required prerequisite is unmet/unknown (the run is not
//!   even spawned), or effective settings are unknown/missing, or engine
//!   digest/tool versions were never recorded (decide precedence 2; the
//!   runner never invents these values).
//! - **FAIL** — nonzero/absent exit, spawn failure, timeout (killed), zero
//!   markers, missing markers (scenario `NotRun`), standard OR
//!   manifest-declared custom skip phrases in the captured output, or
//!   disposable-scratch handling without pre-cleanup capture.
//! - **PASS** — exit 0, every declared marker present in the combined
//!   output (each becomes a named scenario with terminal evidence), no
//!   recognized skip wording, prerequisites established, engine identity
//!   and effective settings recorded.
//!
//! ## Known gaps (deliberate, documented)
//!
//! - On timeout the partial output is lost (`wait_with_output` owns the
//!   pipes); only the timeout note is preserved.
//! - Engine digest / tool versions are operator-declared in the manifest;
//!   the runner does not probe them itself.
//! - The N/A rule text is provenance supplied by the manifest; the runner
//!   cannot verify the rule was actually approved.
//! - Gates run sequentially; there is no parallel gate execution.

#![forbid(unsafe_code)]

pub mod manifest;
pub mod report_json;
pub mod runner;
pub mod spec;

pub use manifest::{
    parse_manifest_file, parse_manifest_str, parse_manifest_str_with_roots, ManifestError,
    ManifestRoots, RunPlan, PLACEHOLDER_ENGINE_RS, PLACEHOLDER_REPO_ROOT,
};
pub use report_json::{report_to_json, summary_to_json};
pub use runner::{run_all, run_gate, GateRun, RunSummary, RunnerError};
pub use spec::{
    CommandCheck, FileCheck, FnCheck, GateSpec, PrerequisiteCheck, PrerequisiteOutcome,
    RequiredCheck, DEFAULT_GATE_TIMEOUT,
};