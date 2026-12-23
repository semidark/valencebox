//! # vb-accept — acceptance-evidence and RUN-REPORT model (M6 gates)
//!
//! Deterministic evidence model for the skip-aware required-gate
//! specification in `docs/rewrite/PLAN.md` §4. The M6 complete-core
//! adoption gates consume this model: every gate run is captured as a
//! [`RunReport`] with all PLAN-mandated fields, and [`decide`] computes the
//! final [`Disposition`] from the evidence with per-field provenance.
//!
//! ## What this crate is NOT
//!
//! It is not a live gate runner. It does not execute commands, read logs,
//! or clean scratch directories; a future runner adapter captures suite
//! output and builds a `RunReport`, then this crate decides. "Suite output
//! is data, not permission to relax requiredness" (PLAN.md §4).
//!
//! ## Dispositions (PLAN.md §4, verbatim semantics)
//!
//! - **PASS** — relevant prerequisites established, exit 0, expected named
//!   scenario/terminal evidence complete, no required scenarios skipped.
//!   *A single checkmark is not sufficient.*
//! - **FAIL** — nonzero exit, missing/incomplete expected execution
//!   evidence, or failed assertions, *even after some successes*.
//! - **BLOCKED** — a required prerequisite or effective-configuration
//!   evidence is missing; never counts as PASS.
//! - **N/A** — excluded by an approved milestone/platform applicability
//!   rule ([`Applicability::ApprovedNotApplicable`]), **never** by absent
//!   Cargo/QEMU/KVM/tooling or missing assets.
//!
//! [`decide`] encodes the precedence: approved N/A applicability first, then
//! BLOCKED (environment not established), then FAIL (execution/evidence
//! deficiencies), then PASS. A gate whose required prerequisites are
//! missing blocks even if the command also exited nonzero or printed exit-0
//! skip wording — the environment was not established, so the run's outcome
//! cannot be trusted either way.
//!
//! ## Skip recognition
//!
//! PLAN.md §4: "Recognize actual skip phrases, not only `SKIP:`." The
//! observed suite wordings are modeled:
//!
//! | Command | Observed prerequisite behavior (PLAN.md §4 table) |
//! | --- | --- |
//! | `test:worker.integration` | missing staged `qemu-img` prints `SKIPPING worker integration tests` and exits 0 |
//! | `test:multi-vm-isolation` | missing Linux/KVM/assets/build prerequisites print `SKIP:` and return 0 |
//! | `test:guest-mux` | integration can skip if the expected guest executable is absent; Cargo-test success alone is not wire-interop evidence |
//!
//! [`skip::SkipRecognition`] matches these (case-insensitively) and
//! [`skip::SkipVerdict::classify`] detects the exit-0-without-evidence
//! (zero-marker success) case that the PLAN's fixture list requires tests to
//! reject.
//!
//! ## Module map
//!
//! - [`disposition`] — [`Disposition`], [`Applicability`].
//! - [`report`] — [`RunReport`] and every evidence field type.
//! - [`skip`] — [`SkipRecognition`], [`SkipHit`], [`SkipVerdict`].
//! - [`decide`] — [`decide`], [`Decision`], [`Reason`].

#![forbid(unsafe_code)]

pub mod decide;
pub mod disposition;
pub mod report;
pub mod skip;

pub use decide::{decide, Decision, Reason};
pub use disposition::{Applicability, Disposition};
pub use report::{
    Artifact, Baseline, EffectiveSettings, EvidenceHandling, Platform, Prerequisite,
    PrerequisiteStatus, RunReport, ScenarioEvidence, ScenarioOutcome,
};
pub use skip::{SkipHit, SkipRecognition, SkipVerdict};
