//! Acceptance-matrix tests for the vb-accept evidence model.
//!
//! Every case comes from `docs/rewrite/PLAN.md` §4:
//! - the disposition definitions (PASS/FAIL/BLOCKED/N-A),
//! - the §4 suite table (skip wordings, requested-vs-effective accelerator,
//!   guest-mux "cargo-test success alone is not interop evidence"),
//! - the fixture list ("rejection of zero-marker successes, incomplete
//!   scenarios, partial successes followed by failure, all actual skip
//!   forms, unknown effective accelerators, and unsafe scratch/evidence
//!   handling").

use std::collections::BTreeMap;
use vb_accept::report::*;
use vb_accept::{decide, Applicability, Disposition, SkipRecognition, SkipVerdict};

/// A clean, fully-evidenced PASS-shaped report. Mutate per case.
fn report() -> RunReport {
    RunReport {
        run_id: "run-m6-001".into(),
        baseline: Baseline {
            commit: Some("b069f1f3aa42b3179278b1134f46866e27181486".into()),
            dirty: Some(false),
        },
        engine_digest: Some("9f2c…".into()),
        tool_versions: BTreeMap::from([
            ("cargo".to_string(), "1.93.1".to_string()),
            ("rustc".to_string(), "1.93.1".to_string()),
        ]),
        platform: Platform {
            os: "linux".into(),
            arch: "x86_64".into(),
        },
        command: "npm run test:boot:strict:portable".into(),
        exit_code: Some(0),
        requested_settings: BTreeMap::from([("ACCEL".to_string(), "tcg".to_string())]),
        effective_settings: EffectiveSettings::Known(BTreeMap::from([(
            "accel".to_string(),
            "tcg,thread=multi".to_string(),
        )])),
        prerequisites: vec![Prerequisite {
            name: "staged guest assets".into(),
            required: true,
            status: PrerequisiteStatus::Met,
            evidence: "images/vm-debug and vmlinuz.bin present".into(),
        }],
        scenarios: vec![ScenarioEvidence {
            name: "strict-boot-serial-login".into(),
            required: true,
            outcome: ScenarioOutcome::Passed,
            terminal_evidence: true,
        }],
        error_output: vec![],
        captured_output: "test result: ok. 4 passed; 0 failed".into(),
        artifacts: vec![Artifact {
            name: "serial.log".into(),
            location: "/tmp/vb-accept/run-m6-001/serial.log".into(),
            preserved: true,
        }],
        evidence_handling: EvidenceHandling {
            scratch_disposable: false,
            logs_captured_before_cleanup: false,
        },
    }
}

fn decided(r: &RunReport) -> vb_accept::Decision {
    decide(r, &Applicability::required())
}

// ---------------------------------------------------------------------
// PASS
// ---------------------------------------------------------------------

#[test]
fn full_evidence_passes_with_field_provenance() {
    let decision = decided(&report());
    assert_eq!(decision.disposition, Disposition::Pass);
    assert!(decision.is_satisfied());
    // "A single checkmark is not sufficient": every PASS requirement must
    // appear in the provenance.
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
            "PASS provenance missing field {field}"
        );
    }
}

#[test]
fn optional_scenario_skipped_does_not_block_pass() {
    let mut r = report();
    r.scenarios.push(ScenarioEvidence {
        name: "optional-extra".into(),
        required: false,
        outcome: ScenarioOutcome::Skipped,
        terminal_evidence: false,
    });
    let decision = decided(&r);
    assert_eq!(decision.disposition, Disposition::Pass);
}

#[test]
fn requested_vs_effective_accelerator_uses_effective() {
    // PLAN §4 test:qmp row: requested accelerator may differ from effective.
    // The model records both; PASS/FAIL keys off the effective evidence.
    let mut r = report();
    r.requested_settings.insert("ACCEL".into(), "tcg".into());
    r.effective_settings = EffectiveSettings::Known(BTreeMap::from([(
        "accel".into(),
        "kvm".to_string(),
    )]));
    assert_eq!(decided(&r).disposition, Disposition::Pass);
}

// ---------------------------------------------------------------------
// FAIL — nonzero exit / missing execution evidence
// ---------------------------------------------------------------------

#[test]
fn nonzero_exit_fails_even_with_complete_scenario_evidence() {
    let mut r = report();
    r.exit_code = Some(1);
    let decision = decided(&r);
    assert_eq!(decision.disposition, Disposition::Fail);
    assert!(decision.reasons_for("exit_code")[0].detail.contains("nonzero"));
}

#[test]
fn missing_exit_status_fails() {
    let mut r = report();
    r.exit_code = None;
    assert_eq!(decided(&r).disposition, Disposition::Fail);
}

#[test]
fn missing_command_fails() {
    let mut r = report();
    r.command = "   ".into();
    let decision = decided(&r);
    assert_eq!(decision.disposition, Disposition::Fail);
    assert!(!decision.reasons_for("command").is_empty());
}

#[test]
fn zero_marker_success_is_rejected() {
    // Exit 0, clean output, but zero named scenario evidence.
    let mut r = report();
    r.scenarios = vec![];
    r.captured_output = "test result: ok. 0 passed; 0 failed".into();
    let decision = decided(&r);
    assert_eq!(decision.disposition, Disposition::Fail);
    assert!(decision.reasons_for("scenarios")[0].detail.contains("single checkmark"));
    // And the skip classifier independently flags it.
    assert_eq!(
        SkipRecognition::standard().classify(&r.captured_output, r.exit_code, 0),
        SkipVerdict::ZeroMarkerSuccess
    );
}

#[test]
fn partial_success_then_failure_fails() {
    let mut r = report();
    r.scenarios.push(ScenarioEvidence {
        name: "later-assertion".into(),
        required: true,
        outcome: ScenarioOutcome::Failed,
        terminal_evidence: true,
    });
    let decision = decided(&r);
    assert_eq!(decision.disposition, Disposition::Fail);
    assert!(decision
        .reasons_for("scenarios")
        .iter()
        .any(|reason| reason.detail.contains("later-assertion")));
}

#[test]
fn optional_scenario_failure_is_still_failed_assertion() {
    let mut r = report();
    r.scenarios.push(ScenarioEvidence {
        name: "advisory-check".into(),
        required: false,
        outcome: ScenarioOutcome::Failed,
        terminal_evidence: true,
    });
    assert_eq!(decided(&r).disposition, Disposition::Fail);
}

#[test]
fn required_scenario_skipped_fails() {
    let mut r = report();
    r.scenarios[0].outcome = ScenarioOutcome::Skipped;
    let decision = decided(&r);
    assert_eq!(decision.disposition, Disposition::Fail);
    assert!(decision.reasons_for("scenarios")[0].detail.contains("strict-boot-serial-login"));
}

#[test]
fn required_scenario_not_run_fails() {
    let mut r = report();
    r.scenarios[0].outcome = ScenarioOutcome::NotRun;
    assert_eq!(decided(&r).disposition, Disposition::Fail);
}

#[test]
fn passed_scenario_without_terminal_evidence_fails() {
    let mut r = report();
    r.scenarios[0].terminal_evidence = false;
    let decision = decided(&r);
    assert_eq!(decision.disposition, Disposition::Fail);
    assert!(decision.reasons_for("scenarios")[0].detail.contains("terminal evidence"));
}

#[test]
fn guest_mux_cargo_success_alone_is_not_interop_evidence() {
    // PLAN §4 test:guest-mux row: Cargo-test success alone is not
    // wire-interoperability evidence. The interop scenario is required but
    // never ran (only cargo tests passed).
    let mut r = report();
    r.command = "npm run test:guest-mux".into();
    r.scenarios = vec![
        ScenarioEvidence {
            name: "cargo-unit-tests".into(),
            required: false,
            outcome: ScenarioOutcome::Passed,
            terminal_evidence: true,
        },
        ScenarioEvidence {
            name: "guest-daemon-wire-interop".into(),
            required: true,
            outcome: ScenarioOutcome::NotRun,
            terminal_evidence: false,
        },
    ];
    assert_eq!(decided(&r).disposition, Disposition::Fail);
}

#[test]
fn skip_phrase_in_output_fails_despite_exit_zero_and_passed_scenarios() {
    // A required gate cannot pass from exit status alone: the recognized
    // skip wording is decisive evidence even when scenarios look clean.
    let mut r = report();
    r.captured_output = "SKIP: isolation prerequisites missing\n".into();
    let decision = decided(&r);
    assert_eq!(decision.disposition, Disposition::Fail);
    assert!(decision
        .reasons_for("captured_output")[0]
        .detail
        .contains("SKIP:"));
}

#[test]
fn skipping_worker_wording_is_recognized_as_skip_evidence() {
    let mut r = report();
    r.captured_output = "SKIPPING worker integration tests\n".into();
    assert_eq!(decided(&r).disposition, Disposition::Fail);
    assert!(decided(&r)
        .reasons_for("captured_output")[0]
        .detail
        .contains("SKIPPING"));
}

#[test]
fn unsafe_scratch_handling_fails() {
    // Disposable scratch cleaned without pre-cleanup log capture: logs are
    // gone and must never be promised recoverable.
    let mut r = report();
    r.evidence_handling = EvidenceHandling {
        scratch_disposable: true,
        logs_captured_before_cleanup: false,
    };
    let decision = decided(&r);
    assert_eq!(decision.disposition, Disposition::Fail);
    assert!(decision
        .reasons_for("evidence_handling")[0]
        .detail
        .contains("disposable scratch"));
}

#[test]
fn scratch_with_pre_cleanup_capture_still_passes() {
    let mut r = report();
    r.evidence_handling = EvidenceHandling {
        scratch_disposable: true,
        logs_captured_before_cleanup: true,
    };
    assert_eq!(decided(&r).disposition, Disposition::Pass);
}

// ---------------------------------------------------------------------
// BLOCKED — environment / effective-config evidence missing
// ---------------------------------------------------------------------

#[test]
fn missing_prerequisite_blocks_even_when_suite_exits_zero_with_skip_wording() {
    // PLAN §4 test:worker.integration row: missing staged qemu-img prints
    // SKIPPING and exits 0; the required gate blocks on the missing
    // prerequisite, it never passes from exit status.
    let mut r = report();
    r.exit_code = Some(0);
    r.captured_output = "SKIPPING worker integration tests".into();
    r.prerequisites = vec![Prerequisite {
        name: "staged qemu-img".into(),
        required: true,
        status: PrerequisiteStatus::Unmet,
        evidence: String::new(),
    }];
    let decision = decided(&r);
    assert_eq!(decision.disposition, Disposition::Blocked);
    assert!(!decision.is_satisfied());
    assert!(decision
        .reasons_for("prerequisites")[0]
        .detail
        .contains("staged qemu-img"));
}

#[test]
fn missing_prerequisite_blocks_even_when_exit_nonzero() {
    // Precedence: environment not established blocks before FAIL is
    // attributed — the run's outcome cannot be trusted either way.
    let mut r = report();
    r.exit_code = Some(2);
    r.prerequisites[0].status = PrerequisiteStatus::Unmet;
    assert_eq!(decided(&r).disposition, Disposition::Blocked);
}

#[test]
fn unknown_prerequisite_blocks() {
    let mut r = report();
    r.prerequisites[0].status = PrerequisiteStatus::Unknown;
    let decision = decided(&r);
    assert_eq!(decision.disposition, Disposition::Blocked);
    assert!(decision.reasons_for("prerequisites")[0].detail.contains("unknown"));
}

#[test]
fn optional_prerequisite_unmet_does_not_block() {
    let mut r = report();
    r.prerequisites.push(Prerequisite {
        name: "advisory tool".into(),
        required: false,
        status: PrerequisiteStatus::Unmet,
        evidence: "not present".into(),
    });
    assert_eq!(decided(&r).disposition, Disposition::Pass);
}

#[test]
fn unknown_effective_accelerator_blocks() {
    // PLAN §4 fixture list: "unknown effective accelerators".
    let mut r = report();
    r.effective_settings = EffectiveSettings::Unknown;
    let decision = decided(&r);
    assert_eq!(decision.disposition, Disposition::Blocked);
    assert!(decision
        .reasons_for("effective_settings")[0]
        .detail
        .contains("unknown"));
}

#[test]
fn missing_effective_settings_block() {
    let mut r = report();
    r.effective_settings = EffectiveSettings::Missing;
    assert_eq!(decided(&r).disposition, Disposition::Blocked);
}

#[test]
fn missing_engine_digest_blocks() {
    let mut r = report();
    r.engine_digest = None;
    let decision = decided(&r);
    assert_eq!(decision.disposition, Disposition::Blocked);
    assert!(!decision.reasons_for("engine_digest").is_empty());
}

#[test]
fn empty_tool_versions_block() {
    let mut r = report();
    r.tool_versions = BTreeMap::new();
    let decision = decided(&r);
    assert_eq!(decision.disposition, Disposition::Blocked);
    assert!(!decision.reasons_for("tool_versions").is_empty());
}

// ---------------------------------------------------------------------
// N/A — only via approved applicability, never missing tooling/assets
// ---------------------------------------------------------------------

#[test]
fn approved_applicability_rule_yields_na() {
    let decision = decide(
        &report(),
        &Applicability::approved_not_applicable("M6 platform matrix: Windows gate excluded"),
    );
    assert_eq!(decision.disposition, Disposition::Na);
    assert!(!decision.is_satisfied());
    assert!(decision
        .reasons_for("applicability")[0]
        .detail
        .contains("Windows gate excluded"));
}

#[test]
fn na_overrides_even_complete_pass_evidence() {
    // Applicability is decided before evidence: an approved rule excludes
    // the gate regardless of how clean the report is.
    let decision = decide(
        &report(),
        &Applicability::approved_not_applicable("milestone scope: pre-M4 run"),
    );
    assert_eq!(decision.disposition, Disposition::Na);
}

#[test]
fn missing_tooling_assets_never_produce_na() {
    // PLAN §4: N/A is "excluded by an approved milestone/platform
    // applicability rule, not by absent Cargo/QEMU/KVM/tooling or missing
    // assets". Under Required applicability the same missing evidence is
    // BLOCKED — the model offers no other N/A route.
    let mut r = report();
    r.prerequisites = vec![Prerequisite {
        name: "KVM capability".into(),
        required: true,
        status: PrerequisiteStatus::Unmet,
        evidence: "/dev/kvm absent".into(),
    }];
    r.captured_output = "SKIP: no KVM".into();
    let decision = decided(&r);
    assert_eq!(decision.disposition, Disposition::Blocked);
    assert_ne!(decision.disposition, Disposition::Na);
}

#[test]
fn blocked_never_counts_as_pass() {
    // Every BLOCKED route above must never satisfy the gate.
    let cases: Vec<RunReport> = vec![
        {
            let mut r = report();
            r.prerequisites[0].status = PrerequisiteStatus::Unmet;
            r
        },
        {
            let mut r = report();
            r.effective_settings = EffectiveSettings::Unknown;
            r
        },
        {
            let mut r = report();
            r.engine_digest = None;
            r
        },
        {
            let mut r = report();
            r.tool_versions = BTreeMap::new();
            r
        },
    ];
    for r in cases {
        let decision = decided(&r);
        assert_eq!(decision.disposition, Disposition::Blocked);
        assert!(!decision.is_satisfied());
    }
}
