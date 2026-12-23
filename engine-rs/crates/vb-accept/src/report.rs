//! The run-report evidence model: every field PLAN.md §4 "Report fields and
//! disposition" requires to be recorded, plus the evidence-handling facts the
//! fixture list demands tests for (unsafe scratch/evidence handling).
//!
//! Record fields (PLAN.md §4, verbatim): run ID, baseline commit/dirty
//! state, engine executable/entry digest, actual tool/runtime versions,
//! platform/architecture, command, requested settings, **effective** settings
//! or explicitly unknown, prerequisite checks, named scenario/terminal
//! evidence, skip/error output, artifact locations and final disposition.
//! The final disposition is computed by [`crate::decide`], not stored here.

use std::collections::BTreeMap;

/// Git baseline state the run was measured against.
///
/// `None` means explicitly not recorded (unknown); the model never invents a
/// commit or a dirty flag (PLAN.md §2 M0: "unresolved values are not
/// invented").
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Baseline {
    /// Baseline commit the run is measured against, if recorded.
    pub commit: Option<String>,
    /// Whether the tree was dirty at run time, if recorded.
    pub dirty: Option<bool>,
}

/// Host platform the run executed on. Default = empty (not recorded).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Platform {
    /// Operating system name (e.g. `linux`, `darwin`, `windows`).
    pub os: String,
    /// CPU architecture (e.g. `x86_64`, `aarch64`).
    pub arch: String,
}

/// Effective settings of the run, or explicitly unknown.
///
/// PLAN.md §4 requires recording "requested settings, **effective** settings
/// or explicitly unknown". `test:qmp`'s row adds the sharp case: the
/// requested accelerator may differ from the effective one, so a requested
/// value never substitutes for effective evidence. An unknown or missing
/// effective setting blocks a required gate (never PASS).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum EffectiveSettings {
    /// Effective settings were observed and recorded (possibly empty when
    /// the gate has no knobs — the observation itself is the evidence).
    Known(BTreeMap<String, String>),
    /// The run attempted to determine effective settings but the evidence
    /// was not recorded (e.g. an unknown effective accelerator).
    Unknown,
    /// Effective settings were never collected.
    #[default]
    Missing,
}

/// One prerequisite check with its establishment evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prerequisite {
    /// Prerequisite name (e.g. `staged qemu-img`, `Linux KVM`,
    /// `guest executable present`).
    pub name: String,
    /// Whether the gate declares this prerequisite required. Non-required
    /// prerequisites are recorded context; they never block or fail a run.
    pub required: bool,
    /// Establishment status.
    pub status: PrerequisiteStatus,
    /// How the status was established/observed (free text). Empty is
    /// tolerated but suspicious for [`PrerequisiteStatus::Met`].
    pub evidence: String,
}

/// Establishment status of a prerequisite check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrerequisiteStatus {
    /// Established with evidence.
    Met,
    /// Established as not present (e.g. missing staged `qemu-img`).
    Unmet,
    /// The check could not be determined. Unknown is not established: a
    /// required prerequisite with unknown status blocks (PLAN.md §4:
    /// "BLOCKED: a required prerequisite or effective-configuration evidence
    /// is missing; never count as PASS").
    Unknown,
}

/// Outcome of a named scenario within the run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScenarioOutcome {
    /// The scenario ran and its assertions passed.
    Passed,
    /// The scenario ran and an assertion failed.
    Failed,
    /// The scenario was explicitly skipped (the runner recognized a skip
    /// condition; see [`crate::skip`]).
    Skipped,
    /// The scenario was never run (e.g. the suite aborted early). Expected
    /// execution evidence is missing for this scenario.
    NotRun,
}

/// Named scenario evidence: a scenario with its outcome and whether complete
/// terminal evidence was captured for it.
///
/// PLAN.md §4: "expected named scenario/terminal evidence complete" is a
/// PASS requirement, and "a single checkmark is not sufficient" — a bare
/// passed flag without terminal evidence does not satisfy a required
/// scenario. For `test:guest-mux`, "Cargo-test success alone is not
/// wire-interoperability evidence": the interop scenario must be named and
/// carry its own terminal evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScenarioEvidence {
    /// Scenario name, derived from source or an approved captured baseline
    /// manifest — never invented (PLAN.md §4).
    pub name: String,
    /// Whether the gate manifest declares this scenario required.
    pub required: bool,
    /// Observed outcome.
    pub outcome: ScenarioOutcome,
    /// Whether complete named terminal evidence (output/terminal capture)
    /// was recorded for this scenario.
    pub terminal_evidence: bool,
}

/// A recorded artifact location.
///
/// `preserved` records whether the artifact still exists at decision time.
/// PLAN.md §4: "Preserve logs deliberately before disposable scratch
/// cleanup; do not promise already-deleted artifacts are recoverable." The
/// flag is recorded metadata; the unsafe-handling rule lives in
/// [`EvidenceHandling`] and [`crate::decide`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Artifact {
    /// Artifact name (e.g. `serial.log`, `qemu-img-output.txt`).
    pub name: String,
    /// Location of the artifact (path or URI).
    pub location: String,
    /// Whether the artifact is still present/preserved at decision time.
    pub preserved: bool,
}

/// Facts about how the run's evidence was handled around scratch cleanup.
///
/// The disposable-suite hazard (PLAN.md §4 + fixture list "unsafe
/// scratch/evidence handling"): suites such as the boot/QMP tests delete
/// their entire scratch directory during cleanup, so logs must be captured
/// before cleanup or they are gone — and a deleted artifact is never
/// promised recoverable.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EvidenceHandling {
    /// The run used a disposable scratch directory that cleanup deletes.
    pub scratch_disposable: bool,
    /// Logs/output were deliberately captured before the scratch cleanup.
    pub logs_captured_before_cleanup: bool,
}

/// The full acceptance-evidence record for one gate run (PLAN.md §4 report
/// fields). Constructed by the (future) live gate runner from captured
/// suite output; this crate decides from it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunReport {
    /// Run ID (unique per gate execution).
    pub run_id: String,
    /// Git baseline state the run was measured against.
    pub baseline: Baseline,
    /// Digest of the engine executable/entry under test. `None` means no
    /// engine identity was recorded — a required gate without engine
    /// identity cannot be attributed and blocks.
    pub engine_digest: Option<String>,
    /// **Actual** tool/runtime versions observed for the run (e.g. cargo,
    /// rustc, node, qemu). Empty means no versions were recorded.
    pub tool_versions: BTreeMap<String, String>,
    /// Platform/architecture the run executed on.
    pub platform: Platform,
    /// The command that was run (suite name or full command line).
    pub command: String,
    /// Exit status the command produced, if any. `None` means the run
    /// produced no exit status (execution evidence is missing).
    pub exit_code: Option<i32>,
    /// Requested settings (e.g. `ACCEL=tcg`). Recorded for comparison only —
    /// requested never substitutes for effective evidence.
    pub requested_settings: BTreeMap<String, String>,
    /// **Effective** settings or explicitly unknown (see
    /// [`EffectiveSettings`]).
    pub effective_settings: EffectiveSettings,
    /// Prerequisite checks with establishment evidence.
    pub prerequisites: Vec<Prerequisite>,
    /// Named scenario/terminal evidence.
    pub scenarios: Vec<ScenarioEvidence>,
    /// Recognized error output lines (free text, as captured).
    pub error_output: Vec<String>,
    /// Captured command output the skip recognition runs against. The
    /// runner decides truncation policy; this crate never truncates.
    pub captured_output: String,
    /// Artifact locations (logs, captures, generated fixtures).
    pub artifacts: Vec<Artifact>,
    /// Evidence-handling facts around disposable scratch cleanup.
    pub evidence_handling: EvidenceHandling,
}

impl RunReport {
    /// Number of scenarios the manifest declares required.
    pub fn required_scenario_count(&self) -> usize {
        self.scenarios.iter().filter(|s| s.required).count()
    }

    /// Requested setting by key, if present.
    pub fn requested(&self, key: &str) -> Option<&str> {
        self.requested_settings.get(key).map(String::as_str)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effective_settings_default_is_missing() {
        assert_eq!(EffectiveSettings::default(), EffectiveSettings::Missing);
    }

    #[test]
    fn required_scenario_count_ignores_optional() {
        let report = RunReport {
            scenarios: vec![
                ScenarioEvidence {
                    name: "a".into(),
                    required: true,
                    outcome: ScenarioOutcome::Passed,
                    terminal_evidence: true,
                },
                ScenarioEvidence {
                    name: "b".into(),
                    required: false,
                    outcome: ScenarioOutcome::NotRun,
                    terminal_evidence: false,
                },
            ],
            ..Default::default()
        };
        assert_eq!(report.required_scenario_count(), 1);
    }

    #[test]
    fn requested_lookup_is_by_key() {
        let report = RunReport {
            requested_settings: BTreeMap::from([("ACCEL".into(), "tcg".into())]),
            ..Default::default()
        };
        assert_eq!(report.requested("ACCEL"), Some("tcg"));
        assert_eq!(report.requested("accel"), None);
    }
}
