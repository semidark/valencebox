//! [`decide`] — compute the final disposition from a [`RunReport`] with
//! per-field provenance (which fields made it PASS/FAIL/BLOCKED/N-A).
//!
//! # Precedence (PLAN.md §4)
//!
//! 1. **Approved N/A applicability** — the only route to
//!    [`Disposition::Na`]. Evidence is irrelevant once an approved
//!    milestone/platform applicability rule excludes the gate.
//! 2. **BLOCKED** — the environment was not established: a required
//!    prerequisite is unmet or unknown, effective-configuration evidence is
//!    unknown/missing, no engine identity was recorded, or no actual
//!    tool/runtime versions were recorded. BLOCKED is checked before FAIL:
//!    when prerequisites are missing the run's outcome cannot be trusted
//!    either way (this also covers suites that print skip wording and exit
//!    0 on missing prerequisites — the recognized skip phrase is recorded
//!    as FAIL evidence for any *other* deficiency, but the missing
//!    prerequisite is the decisive blocker).
//! 3. **FAIL** — the run happened (or claimed to) but execution/evidence is
//!    deficient: nonzero exit, no exit status, missing command, zero-marker
//!    success (exit 0 without named scenario evidence), failed assertions
//!    (even after some successes), required scenarios skipped/not-run or
//!    passed without complete terminal evidence, recognized skip phrases in
//!    captured output, or unsafe scratch/evidence handling (disposable
//!    scratch cleaned without pre-cleanup log capture).
//! 4. **PASS** — everything above is clean; provenance then records each
//!    satisfied field, because "a single checkmark is not sufficient".

use crate::disposition::{Applicability, Disposition};
use crate::report::{EffectiveSettings, PrerequisiteStatus, RunReport, ScenarioOutcome};
use crate::skip::{SkipRecognition, SkipVerdict};

/// One provenance entry: the field that decided (or contributed to) the
/// disposition, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reason {
    /// Field path in the [`RunReport`] (or `applicability`), e.g.
    /// `prerequisites`, `effective_settings`, `scenarios`, `exit_code`,
    /// `captured_output`, `evidence_handling`, `engine_digest`,
    /// `tool_versions`, `command`.
    pub field: &'static str,
    /// Human-readable explanation.
    pub detail: String,
}

impl Reason {
    fn new(field: &'static str, detail: impl Into<String>) -> Self {
        Reason {
            field,
            detail: detail.into(),
        }
    }
}

/// The computed decision: disposition plus provenance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    /// Final disposition.
    pub disposition: Disposition,
    /// Provenance: the fields that made this disposition. For PASS this
    /// enumerates every satisfied requirement (a single checkmark is not
    /// sufficient); for BLOCKED/FAIL it names the offending fields.
    pub reasons: Vec<Reason>,
}

impl Decision {
    /// Whether the gate counts as satisfied for adoption purposes.
    pub fn is_satisfied(&self) -> bool {
        self.disposition.is_satisfied()
    }

    /// Reasons whose field matches `field`.
    pub fn reasons_for(&self, field: &str) -> Vec<&Reason> {
        self.reasons.iter().filter(|r| r.field == field).collect()
    }
}

/// Compute the disposition for `report` under `applicability`.
pub fn decide(report: &RunReport, applicability: &Applicability) -> Decision {
    // 1. Approved N/A applicability — the only route to N-A.
    if let Some(rule) = applicability.approved_rule() {
        return Decision {
            disposition: Disposition::Na,
            reasons: vec![Reason::new(
                "applicability",
                format!("approved milestone/platform applicability rule excludes this gate: {rule}"),
            )],
        };
    }

    // 2. BLOCKED — environment/evidence not established.
    let mut blocked = Vec::new();
    for prerequisite in &report.prerequisites {
        if !prerequisite.required {
            continue;
        }
        match prerequisite.status {
            PrerequisiteStatus::Met => {}
            PrerequisiteStatus::Unmet => blocked.push(Reason::new(
                "prerequisites",
                format!(
                    "required prerequisite '{}' is unmet (evidence: {})",
                    prerequisite.name,
                    or_unknown(&prerequisite.evidence)
                ),
            )),
            PrerequisiteStatus::Unknown => blocked.push(Reason::new(
                "prerequisites",
                format!("required prerequisite '{}' status is unknown", prerequisite.name),
            )),
        }
    }
    match &report.effective_settings {
        EffectiveSettings::Known(_) => {}
        EffectiveSettings::Unknown => blocked.push(Reason::new(
            "effective_settings",
            "effective settings are unknown; effective-configuration evidence is missing",
        )),
        EffectiveSettings::Missing => blocked.push(Reason::new(
            "effective_settings",
            "effective settings were never collected; effective-configuration evidence is missing",
        )),
    }
    if report
        .engine_digest
        .as_deref()
        .map(str::trim)
        .unwrap_or("")
        .is_empty()
    {
        blocked.push(Reason::new(
            "engine_digest",
            "no engine executable/entry digest recorded; the run cannot be attributed",
        ));
    }
    if report.tool_versions.is_empty() {
        blocked.push(Reason::new(
            "tool_versions",
            "no actual tool/runtime versions recorded",
        ));
    }
    if !blocked.is_empty() {
        return Decision {
            disposition: Disposition::Blocked,
            reasons: blocked,
        };
    }

    // 3. FAIL — execution/evidence deficiencies.
    let mut failed = Vec::new();
    match report.exit_code {
        Some(0) => {}
        Some(code) => failed.push(Reason::new(
            "exit_code",
            format!("nonzero exit status {code}"),
        )),
        None => failed.push(Reason::new(
            "exit_code",
            "command produced no exit status; execution evidence is missing",
        )),
    }
    if report.command.trim().is_empty() {
        failed.push(Reason::new(
            "command",
            "no command recorded; execution evidence is missing",
        ));
    }
    if report.scenarios.is_empty() {
        failed.push(Reason::new(
            "scenarios",
            "no named scenario evidence recorded; a single checkmark is not sufficient",
        ));
    }
    let recognition = SkipRecognition::standard();
    let verdict =
        recognition.classify(&report.captured_output, report.exit_code, report.scenarios.len());
    match &verdict {
        SkipVerdict::SkippedByPhrase { .. } => failed.push(Reason::new(
            "captured_output",
            format!(
                "recognized skip phrase(s): {} — a required gate cannot pass from exit status alone",
                verdict.hit_descriptions().join("; ")
            ),
        )),
        SkipVerdict::ZeroMarkerSuccess => failed.push(Reason::new(
            "captured_output",
            "zero-marker success: exit 0 without any named scenario evidence",
        )),
        SkipVerdict::NoSkip => {}
    }
    for scenario in &report.scenarios {
        match scenario.outcome {
            ScenarioOutcome::Failed => failed.push(Reason::new(
                "scenarios",
                format!(
                    "scenario '{}' failed assertions — failure after any successes is still FAIL",
                    scenario.name
                ),
            )),
            ScenarioOutcome::Passed if !scenario.terminal_evidence => failed.push(Reason::new(
                "scenarios",
                format!(
                    "scenario '{}' passed but complete named terminal evidence is missing",
                    scenario.name
                ),
            )),
            ScenarioOutcome::Skipped | ScenarioOutcome::NotRun if scenario.required => {
                let outcome = match scenario.outcome {
                    ScenarioOutcome::Skipped => "skipped",
                    _ => "never run",
                };
                failed.push(Reason::new(
                    "scenarios",
                    format!("required scenario '{outcome}' is incomplete expected evidence: {}", scenario.name),
                ));
            }
            _ => {}
        }
    }
    if report.evidence_handling.scratch_disposable
        && !report.evidence_handling.logs_captured_before_cleanup
    {
        failed.push(Reason::new(
            "evidence_handling",
            "unsafe scratch/evidence handling: disposable scratch cleanup occurred without \
             pre-cleanup log capture; deleted artifacts are not recoverable",
        ));
    }
    if !failed.is_empty() {
        return Decision {
            disposition: Disposition::Fail,
            reasons: failed,
        };
    }

    // 4. PASS — enumerate every satisfied requirement (provenance).
    let required_count = report.required_scenario_count();
    Decision {
        disposition: Disposition::Pass,
        reasons: vec![
            Reason::new(
                "prerequisites",
                "all required prerequisites established with evidence",
            ),
            Reason::new(
                "effective_settings",
                "effective settings recorded (requested settings are comparison context only)",
            ),
            Reason::new("exit_code", "exit status 0"),
            Reason::new(
                "scenarios",
                format!(
                    "all {required_count} required scenario(s) passed with complete named \
                     terminal evidence; no required scenario skipped"
                ),
            ),
            Reason::new(
                "captured_output",
                "no recognized skip phrase in captured output",
            ),
            Reason::new(
                "evidence_handling",
                "evidence preserved deliberately (no unpreserved disposable-scratch loss)",
            ),
        ],
    }
}

fn or_unknown(text: &str) -> &str {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        "none recorded"
    } else {
        trimmed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::*;
    use std::collections::BTreeMap;

    fn clean_report() -> RunReport {
        RunReport {
            run_id: "run-1".into(),
            baseline: Baseline {
                commit: Some("abc1234".into()),
                dirty: Some(false),
            },
            engine_digest: Some("deadbeef".into()),
            tool_versions: BTreeMap::from([("cargo".to_string(), "1.93.1".to_string())]),
            platform: Platform {
                os: "linux".into(),
                arch: "x86_64".into(),
            },
            command: "cargo test -q".into(),
            exit_code: Some(0),
            requested_settings: BTreeMap::new(),
            effective_settings: EffectiveSettings::Known(BTreeMap::new()),
            prerequisites: vec![],
            scenarios: vec![ScenarioEvidence {
                name: "gate".into(),
                required: true,
                outcome: ScenarioOutcome::Passed,
                terminal_evidence: true,
            }],
            error_output: vec![],
            captured_output: "1 passed".into(),
            artifacts: vec![],
            evidence_handling: EvidenceHandling::default(),
        }
    }

    #[test]
    fn clean_report_passes_with_full_provenance() {
        let decision = decide(&clean_report(), &Applicability::required());
        assert_eq!(decision.disposition, Disposition::Pass);
        assert!(decision.is_satisfied());
        for field in [
            "prerequisites",
            "effective_settings",
            "exit_code",
            "scenarios",
            "captured_output",
            "evidence_handling",
        ] {
            assert!(
                !decision.reasons_for(field).is_empty(),
                "missing provenance for {field}"
            );
        }
    }

    #[test]
    fn nonzero_exit_fails() {
        let mut report = clean_report();
        report.exit_code = Some(2);
        let decision = decide(&report, &Applicability::required());
        assert_eq!(decision.disposition, Disposition::Fail);
        assert!(decision.reasons_for("exit_code")[0].detail.contains("nonzero"));
    }

    #[test]
    fn missing_prerequisite_blocks_even_with_skip_wording_and_exit_zero() {
        let mut report = clean_report();
        report.exit_code = Some(0);
        report.captured_output = "SKIPPING worker integration tests".into();
        report.prerequisites = vec![Prerequisite {
            name: "staged qemu-img".into(),
            required: true,
            status: PrerequisiteStatus::Unmet,
            evidence: String::new(),
        }];
        let decision = decide(&report, &Applicability::required());
        assert_eq!(decision.disposition, Disposition::Blocked);
        assert!(decision
            .reasons_for("prerequisites")[0]
            .detail
            .contains("staged qemu-img"));
    }

    #[test]
    fn approved_na_overrides_everything() {
        let decision = decide(
            &clean_report(),
            &Applicability::approved_not_applicable("platform matrix: linux-only run"),
        );
        assert_eq!(decision.disposition, Disposition::Na);
        assert!(!decision.is_satisfied());
        assert!(decision.reasons_for("applicability")[0]
            .detail
            .contains("platform matrix"));
    }

    #[test]
    fn effective_settings_unknown_blocks() {
        let mut report = clean_report();
        report.effective_settings = EffectiveSettings::Unknown;
        let decision = decide(&report, &Applicability::required());
        assert_eq!(decision.disposition, Disposition::Blocked);
        assert!(!decision.reasons_for("effective_settings").is_empty());
    }

    #[test]
    fn partial_success_then_failure_fails() {
        let mut report = clean_report();
        report.scenarios.push(ScenarioEvidence {
            name: "second".into(),
            required: false,
            outcome: ScenarioOutcome::Failed,
            terminal_evidence: true,
        });
        let decision = decide(&report, &Applicability::required());
        assert_eq!(decision.disposition, Disposition::Fail);
        assert!(decision.reasons_for("scenarios")[0].detail.contains("second"));
    }
}
