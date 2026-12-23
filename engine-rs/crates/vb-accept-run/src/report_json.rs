//! JSON serialization of [`vb_accept::RunReport`] + decisions and of the
//! run summary, written with the workspace's dependency-free
//! [`vb_model::json`] writers (`json_escape`/`json_number`) — no serde, like
//! the rest of the model layer.
//!
//! The shape mirrors the report fields (PLAN.md §4) in camelCase; enums get
//! stable lowercase tags so a downstream reader (the M6 gate consumer, a CI
//! annotation, a human) sees one vocabulary: `met/unmet/unknown`,
//! `passed/failed/skipped/notRun`, `known/unknown/missing`, `PASS/FAIL/
//! BLOCKED/N-A`.

use std::collections::BTreeMap;

use vb_accept::{
    Decision, Disposition, EffectiveSettings, PrerequisiteStatus, RunReport, ScenarioOutcome,
};

use crate::runner::{GateRun, RunSummary};

/// Serialize one gate report + its decision.
pub fn report_to_json(report: &RunReport, decision: &Decision) -> String {
    let reasons = decision
        .reasons
        .iter()
        .map(|r| obj(vec![kv("field", str_value(r.field)), kv("detail", str_value(&r.detail))]))
        .collect::<Vec<_>>();
    obj(vec![
        kv("runId", str_value(&report.run_id)),
        kv("disposition", str_value(decision.disposition.tag())),
        kv("reasons", arr(reasons)),
        kv(
            "baseline",
            obj(vec![
                kv("commit", opt_str_value(report.baseline.commit.as_deref())),
                kv("dirty", opt_bool_value(report.baseline.dirty)),
            ]),
        ),
        kv("engineDigest", opt_str_value(report.engine_digest.as_deref())),
        kv("toolVersions", str_map(&report.tool_versions)),
        kv(
            "platform",
            obj(vec![
                kv("os", str_value(&report.platform.os)),
                kv("arch", str_value(&report.platform.arch)),
            ]),
        ),
        kv("command", str_value(&report.command)),
        kv("exitCode", opt_i64_value(report.exit_code)),
        kv("requestedSettings", str_map(&report.requested_settings)),
        kv("effectiveSettings", effective_settings_json(&report.effective_settings)),
        kv("prerequisites", arr(prerequisites_json(report))),
        kv("scenarios", arr(scenarios_json(report))),
        kv("errorOutput", arr(report.error_output.iter().map(|line| str_value(line)).collect())),
        kv("capturedOutput", str_value(&report.captured_output)),
        kv("artifacts", arr(artifacts_json(report))),
        kv(
            "evidenceHandling",
            obj(vec![
                kv("scratchDisposable", bool_value(report.evidence_handling.scratch_disposable)),
                kv(
                    "logsCapturedBeforeCleanup",
                    bool_value(report.evidence_handling.logs_captured_before_cleanup),
                ),
            ]),
        ),
    ])
}

/// Serialize a whole run summary: per-gate entries (with the report file
/// location), the failure/blocking lists with provenance, and the
/// exit-code contract value.
pub fn summary_to_json(summary: &RunSummary) -> String {
    let gates = summary
        .gates
        .iter()
        .map(|gate: &GateRun| {
            obj(vec![
                kv("name", str_value(&gate.name)),
                kv("runId", str_value(&gate.report.run_id)),
                kv("disposition", str_value(gate.decision.disposition.tag())),
                kv("satisfied", bool_value(gate.decision.is_satisfied())),
                kv("reportDir", str_value(&gate.report_dir.display().to_string())),
                kv(
                    "reasons",
                    arr(gate.decision.reasons.iter().map(|r| str_value(&format!("{}: {}", r.field, r.detail))).collect()),
                ),
            ])
        })
        .collect::<Vec<_>>();
    obj(vec![
        kv("gates", arr(gates)),
        kv("failures", arr(failure_entries(summary, Disposition::Fail))),
        kv("blocked", arr(failure_entries(summary, Disposition::Blocked))),
        kv("exitCode", num_value(summary.exit_code() as i64)),
    ])
}

fn failure_entries(summary: &RunSummary, disposition: Disposition) -> Vec<String> {
    summary
        .gates
        .iter()
        .filter(|gate| gate.decision.disposition == disposition)
        .map(|gate| {
            obj(vec![
                kv("gate", str_value(&gate.name)),
                kv(
                    "reasons",
                    arr(gate.decision.reasons.iter().map(|r| str_value(&format!("{}: {}", r.field, r.detail))).collect()),
                ),
            ])
        })
        .collect()
}

fn effective_settings_json(settings: &EffectiveSettings) -> String {
    let (status, map) = match settings {
        EffectiveSettings::Known(map) => ("known", map),
        EffectiveSettings::Unknown => ("unknown", &BTreeMap::new()),
        EffectiveSettings::Missing => ("missing", &BTreeMap::new()),
    };
    obj(vec![kv("status", str_value(status)), kv("settings", str_map(map))])
}

fn prerequisites_json(report: &RunReport) -> Vec<String> {
    report
        .prerequisites
        .iter()
        .map(|p| {
            let status = match p.status {
                PrerequisiteStatus::Met => "met",
                PrerequisiteStatus::Unmet => "unmet",
                PrerequisiteStatus::Unknown => "unknown",
            };
            obj(vec![
                kv("name", str_value(&p.name)),
                kv("required", bool_value(p.required)),
                kv("status", str_value(status)),
                kv("evidence", str_value(&p.evidence)),
            ])
        })
        .collect()
}

fn scenarios_json(report: &RunReport) -> Vec<String> {
    report
        .scenarios
        .iter()
        .map(|s| {
            let outcome = match s.outcome {
                ScenarioOutcome::Passed => "passed",
                ScenarioOutcome::Failed => "failed",
                ScenarioOutcome::Skipped => "skipped",
                ScenarioOutcome::NotRun => "notRun",
            };
            obj(vec![
                kv("name", str_value(&s.name)),
                kv("required", bool_value(s.required)),
                kv("outcome", str_value(outcome)),
                kv("terminalEvidence", bool_value(s.terminal_evidence)),
            ])
        })
        .collect()
}

fn artifacts_json(report: &RunReport) -> Vec<String> {
    report
        .artifacts
        .iter()
        .map(|a| {
            obj(vec![
                kv("name", str_value(&a.name)),
                kv("location", str_value(&a.location)),
                kv("preserved", bool_value(a.preserved)),
            ])
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Tiny JSON writers (vb_model::json is read-oriented; these complete it).
// ---------------------------------------------------------------------------

fn obj(fields: Vec<String>) -> String {
    format!("{{{}}}", fields.join(","))
}

fn arr(items: Vec<String>) -> String {
    format!("[{}]", items.join(","))
}

fn kv(key: &str, value: String) -> String {
    format!("\"{}\":{}", vb_model::json::json_escape(key), value)
}

fn str_value(s: &str) -> String {
    format!("\"{}\"", vb_model::json::json_escape(s))
}

fn opt_str_value(s: Option<&str>) -> String {
    match s {
        Some(s) => str_value(s),
        None => "null".to_string(),
    }
}

fn opt_bool_value(b: Option<bool>) -> String {
    match b {
        Some(b) => bool_value(b),
        None => "null".to_string(),
    }
}

fn opt_i64_value(n: Option<i32>) -> String {
    match n {
        Some(n) => n.to_string(),
        None => "null".to_string(),
    }
}

fn bool_value(b: bool) -> String {
    if b { "true".to_string() } else { "false".to_string() }
}

fn num_value(n: i64) -> String {
    // Exit codes and counters are small non-negative integers; write them
    // directly (no float formatting involved).
    n.to_string()
}

fn str_map(map: &BTreeMap<String, String>) -> String {
    let fields = map
        .iter()
        .map(|(k, v)| kv(k, str_value(v)))
        .collect::<Vec<_>>();
    obj(fields)
}

#[cfg(test)]
mod tests {
    use super::*;
    use vb_accept::{decide, Applicability, Baseline, EvidenceHandling, Platform, Prerequisite, ScenarioEvidence};
    use vb_model::json;

    fn sample_report() -> RunReport {
        RunReport {
            run_id: "gate-a-1".into(),
            baseline: Baseline { commit: Some("deadbeef".into()), dirty: Some(false) },
            engine_digest: Some("sha256:abc".into()),
            tool_versions: BTreeMap::from([("cargo".into(), "1.93.1".into())]),
            platform: Platform { os: "linux".into(), arch: "x86_64".into() },
            command: "npm test".into(),
            exit_code: Some(0),
            requested_settings: BTreeMap::from([("ACCEL".into(), "hvf".into())]),
            effective_settings: EffectiveSettings::Known(BTreeMap::from([("ACCEL".into(), "tcg".into())])),
            prerequisites: vec![Prerequisite {
                name: "staged qemu-img".into(),
                required: true,
                status: PrerequisiteStatus::Met,
                evidence: "exit 0: qemu-img version 9".into(),
            }],
            scenarios: vec![ScenarioEvidence {
                name: "# pass 12".into(),
                required: true,
                outcome: ScenarioOutcome::Passed,
                terminal_evidence: true,
            }],
            error_output: vec!["gate timed out note\nwith newline".into()],
            captured_output: "# pass 12\n".into(),
            artifacts: vec![],
            evidence_handling: EvidenceHandling { scratch_disposable: true, logs_captured_before_cleanup: true },
        }
    }

    #[test]
    fn report_round_trips_through_the_json_parser() {
        let report = sample_report();
        let decision = decide(&report, &Applicability::required());
        assert_eq!(decision.disposition, Disposition::Pass);
        let text = report_to_json(&report, &decision);
        let value = json::parse(&text).expect("output must be valid JSON");

        assert_eq!(value.get("runId").and_then(|v| v.as_str()), Some("gate-a-1"));
        assert_eq!(value.get("disposition").and_then(|v| v.as_str()), Some("PASS"));
        assert_eq!(value.get("exitCode").and_then(|v| v.as_f64()), Some(0.0));
        assert_eq!(
            value.get("engineDigest").and_then(|v| v.as_str()),
            Some("sha256:abc")
        );
        assert_eq!(
            value.get("effectiveSettings").and_then(|v| v.get("status")).and_then(|v| v.as_str()),
            Some("known")
        );
        let prereqs = value.get("prerequisites").unwrap();
        let json::Value::Arr(prereqs) = prereqs else { panic!("array expected") };
        assert_eq!(prereqs.len(), 1);
        assert_eq!(prereqs[0].get("status").and_then(|v| v.as_str()), Some("met"));
        // The error output keeps its newline escaped, not literal.
        let errors = value.get("errorOutput").unwrap();
        let json::Value::Arr(errors) = errors else { panic!("array expected") };
        assert_eq!(errors[0].as_str(), Some("gate timed out note\nwith newline"));
    }

    #[test]
    fn missing_effective_settings_serialize_as_missing() {
        let mut report = sample_report();
        report.effective_settings = EffectiveSettings::Missing;
        let decision = decide(&report, &Applicability::required());
        assert_eq!(decision.disposition, Disposition::Blocked);
        let value = json::parse(&report_to_json(&report, &decision)).unwrap();
        assert_eq!(
            value.get("effectiveSettings").and_then(|v| v.get("status")).and_then(|v| v.as_str()),
            Some("missing")
        );
    }

    #[test]
    fn summary_round_trips_with_exit_code() {
        let report = sample_report();
        let decision = decide(&report, &Applicability::required());
        let summary = RunSummary {
            gates: vec![GateRun {
                name: "gate-a".into(),
                report,
                decision,
                report_dir: "/e/gate-a-1".into(),
            }],
        };
        let value = json::parse(&summary_to_json(&summary)).unwrap();
        assert_eq!(value.get("exitCode").and_then(|v| v.as_f64()), Some(0.0));
        let gates = value.get("gates").unwrap();
        let json::Value::Arr(gates) = gates else { panic!("array expected") };
        assert_eq!(gates[0].get("disposition").and_then(|v| v.as_str()), Some("PASS"));
        assert_eq!(gates[0].get("satisfied").and_then(|v| v.as_bool()), Some(true));
    }
}