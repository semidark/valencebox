//! Disposition-coverage integration tests for the M6 acceptance-gate runner.
//!
//! Every disposition and every PLAN.md §4 fixture case is exercised through
//! the real runner (`run_gate`/`run_all`) with `/bin/sh -c` fake gates, plus
//! the binary's exit-code contract and artifact-preservation-before-cleanup:
//!
//! - pass-with-markers → PASS (artifact + report.json preserved)
//! - zero-marker exit 0 → FAIL (both the declared-but-missing and the
//!   zero-declared variants; PLAN fixture "zero-marker successes")
//! - standard skip phrase → FAIL; manifest-declared custom phrase → FAIL via
//!   the runner's Pass→Fail override ("all actual skip forms")
//! - nonzero exit → FAIL; timeout → FAIL (killed, timeout note)
//! - missing required prereq → BLOCKED, command never spawned
//! - approved N/A applicability → N-A, command never spawned
//! - disposable scratch deleted by the gate → artifact content survives,
//!   scratch is gone, `preserved`/`logs_captured_before_cleanup` true
//! - malformed manifest → hard rejection (parser unit tests + binary exit 3)

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use vb_accept::{Applicability, Disposition, EffectiveSettings};
use vb_accept_run::manifest::parse_manifest_file;
use vb_accept_run::runner::run_all;
use vb_accept_run::spec::{FileCheck, GateSpec};
use vb_accept_run::{run_gate, RunPlan};

/// Unique-per-test temp directory with a Drop guard (parallel-safe: the name
/// carries pid + a process-local counter + nanos).
struct TempDir {
    path: PathBuf,
}

static COUNTER: AtomicU64 = AtomicU64::new(0);

impl TempDir {
    fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "vb-accept-run-{}-{tag}-{}-{n}",
            std::process::id(),
            nanos
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// A fake gate: `/bin/sh -c <script>`.
fn sh_gate(script: &str) -> Vec<String> {
    vec!["/bin/sh".to_string(), "-c".to_string(), script.to_string()]
}

/// A spec that can PASS: engine identity + tool versions + observed (empty)
/// effective settings are all recorded, so decide() has nothing to block on.
fn passing_spec(name: &str, script: &str, markers: &[&str]) -> GateSpec {
    let mut spec = GateSpec::new(name, sh_gate(script));
    spec.engine_digest = Some("sha256:test-digest".to_string());
    spec.tool_versions =
        std::collections::BTreeMap::from([("sh".to_string(), "fake".to_string())]);
    spec.effective_settings = EffectiveSettings::Known(std::collections::BTreeMap::new());
    spec.expected_markers = markers.iter().map(|m| m.to_string()).collect();
    spec
}

/// The single report artifact of a gate run.
fn read_output_log(gate_run: &vb_accept_run::GateRun) -> String {
    let location = gate_run.report.artifacts[0].location.clone();
    std::fs::read_to_string(location).expect("output.log must exist")
}

fn read_report_json(gate_run: &vb_accept_run::GateRun) -> vb_model::json::Value {
    let text = std::fs::read_to_string(gate_run.report_dir.join("report.json"))
        .expect("report.json must exist");
    vb_model::json::parse(&text).expect("report.json must be valid JSON")
}

// ---------------------------------------------------------------------------
// PASS
// ---------------------------------------------------------------------------

#[tokio::test]
async fn pass_with_markers_produces_report_and_preserved_artifact() {
    let dir = TempDir::new("pass");
    let spec = passing_spec("gate-a", "echo scenario-alpha-done; echo trailing", &["scenario-alpha"]);
    let gate = run_gate(&spec, dir.path()).await.expect("run");
    assert_eq!(gate.decision.disposition, Disposition::Pass);
    assert!(gate.decision.is_satisfied());
    // Every marker became a named scenario with terminal evidence.
    assert_eq!(gate.report.scenarios.len(), 1);
    assert_eq!(gate.report.scenarios[0].outcome, vb_accept::ScenarioOutcome::Passed);
    assert!(gate.report.scenarios[0].terminal_evidence);
    // The artifact was written before anything else and still exists.
    let log = read_output_log(&gate);
    assert!(log.contains("scenario-alpha-done"));
    assert!(gate.report.artifacts[0].preserved);
    assert!(gate.report.evidence_handling.logs_captured_before_cleanup);
    // report.json sits beside output.log and parses.
    let report_json = read_report_json(&gate);
    assert_eq!(report_json.get("disposition").and_then(|v| v.as_str()), Some("PASS"));
}

// ---------------------------------------------------------------------------
// FAIL: zero-marker success (PLAN fixture "zero-marker successes")
// ---------------------------------------------------------------------------

#[tokio::test]
async fn exit_zero_without_markers_is_fail() {
    let dir = TempDir::new("zero-marker");
    // Variant 1: markers declared but never printed.
    let spec = passing_spec("gate-no-marker", "echo nothing relevant", &["expected-line"]);
    let gate = run_gate(&spec, dir.path()).await.expect("run");
    assert_eq!(gate.decision.disposition, Disposition::Fail);
    assert_eq!(gate.report.scenarios[0].outcome, vb_accept::ScenarioOutcome::NotRun);

    // Variant 2: no markers declared at all (zero named scenarios).
    let spec = passing_spec("gate-zero-declared", "echo all good", &[]);
    let gate = run_gate(&spec, dir.path()).await.expect("run");
    assert_eq!(gate.decision.disposition, Disposition::Fail);
    assert!(gate.report.scenarios.is_empty());
    let reasons: Vec<&str> = gate
        .decision
        .reasons
        .iter()
        .map(|r| r.detail.as_str())
        .collect();
    assert!(reasons.iter().any(|d| d.contains("zero-marker success")));
}

// ---------------------------------------------------------------------------
// FAIL: skip phrases (PLAN fixture "all actual skip forms")
// ---------------------------------------------------------------------------

#[tokio::test]
async fn standard_skip_phrase_exits_zero_and_is_fail() {
    let dir = TempDir::new("skip-standard");
    // The observed test:worker.integration behavior: missing prerequisite
    // prints SKIPPING wording and exits 0.
    let spec = passing_spec("gate-skip", "echo 'SKIPPING worker integration tests'", &["never"]);
    let gate = run_gate(&spec, dir.path()).await.expect("run");
    assert_eq!(gate.decision.disposition, Disposition::Fail);
    let reasons: Vec<String> = gate
        .decision
        .reasons
        .iter()
        .map(|r| r.detail.clone())
        .collect();
    assert!(reasons.iter().any(|d| d.contains("SKIPPING")));
}

#[tokio::test]
async fn custom_skip_phrase_overrides_a_would_be_pass() {
    let dir = TempDir::new("skip-custom");
    // decide() alone sees exit 0 + the marker present + no STANDARD skip
    // phrase ("GATE-WAIVED-HERE" deliberately contains no "skip" substring)
    // → Pass. The manifest-declared custom phrase must force FAIL.
    let mut spec =
        passing_spec("gate-custom-skip", "echo 'GATE-WAIVED-HERE'; echo marker", &["marker"]);
    spec.skip_phrases = vec!["GATE-WAIVED-HERE".to_string()];
    let gate = run_gate(&spec, dir.path()).await.expect("run");
    assert_eq!(gate.decision.disposition, Disposition::Fail);
    let reasons: Vec<String> = gate
        .decision
        .reasons
        .iter()
        .map(|r| format!("{}: {}", r.field, r.detail))
        .collect();
    assert!(
        reasons.iter().any(|d| d.contains("custom skip phrase") && d.contains("GATE-WAIVED-HERE")),
        "expected the custom-skip override reason, got: {reasons:?}"
    );
}

// ---------------------------------------------------------------------------
// FAIL: nonzero exit and timeout
// ---------------------------------------------------------------------------

#[tokio::test]
async fn nonzero_exit_is_fail() {
    let dir = TempDir::new("nonzero");
    let spec = passing_spec("gate-fail", "echo boom; exit 3", &["boom"]);
    let gate = run_gate(&spec, dir.path()).await.expect("run");
    assert_eq!(gate.decision.disposition, Disposition::Fail);
    assert_eq!(gate.report.exit_code, Some(3));
    let reasons: Vec<String> = gate
        .decision
        .reasons
        .iter()
        .map(|r| r.detail.clone())
        .collect();
    assert!(reasons.iter().any(|d| d.contains("nonzero exit status 3")));
}

#[tokio::test]
async fn timeout_kills_the_gate_and_is_fail() {
    let dir = TempDir::new("timeout");
    let mut spec = passing_spec("gate-timeout", "exec sleep 5", &["never"]);
    spec.timeout = Duration::from_millis(300);
    let gate = run_gate(&spec, dir.path()).await.expect("run");
    assert_eq!(gate.decision.disposition, Disposition::Fail);
    assert_eq!(gate.report.exit_code, None);
    let errors = gate.report.error_output.join("\n");
    assert!(errors.contains("timed out"), "timeout note expected, got: {errors}");
    assert!(errors.contains("killed"));
    // The timeout note is preserved in the artifact even though partial
    // output is not (documented gap).
    assert!(read_output_log(&gate).contains("timed out"));
}

// ---------------------------------------------------------------------------
// BLOCKED: missing prerequisite, command never spawned
// ---------------------------------------------------------------------------

#[tokio::test]
async fn missing_required_prerequisite_blocks_without_running() {
    let dir = TempDir::new("blocked");
    let side_effect = dir.join("gate-ran.txt");
    let missing = dir.join("no-such-file");
    let mut spec = passing_spec(
        "gate-blocked",
        &format!("touch {}", side_effect.display()),
        &["never"],
    );
    spec.prerequisites = vec![vb_accept_run::spec::RequiredCheck::new(FileCheck::new(&missing), true)];
    let gate = run_gate(&spec, dir.path()).await.expect("run");
    assert_eq!(gate.decision.disposition, Disposition::Blocked);
    assert!(!side_effect.exists(), "command must not be spawned when a required prereq is unmet");
    let errors = gate.report.error_output.join("\n");
    assert!(errors.contains("BLOCKED before execution"));
    // The prereq is recorded with its unmet evidence.
    assert_eq!(gate.report.prerequisites.len(), 1);
    assert_eq!(gate.report.prerequisites[0].status, vb_accept::PrerequisiteStatus::Unmet);
}

// ---------------------------------------------------------------------------
// N-A: approved applicability, command never spawned
// ---------------------------------------------------------------------------

#[tokio::test]
async fn approved_not_applicable_is_na_and_never_runs() {
    let dir = TempDir::new("na");
    let side_effect = dir.join("gate-ran.txt");
    let mut spec = passing_spec("gate-na", &format!("touch {}", side_effect.display()), &["never"]);
    spec.applicable = Applicability::approved_not_applicable("M6 platform matrix row 3");
    let gate = run_gate(&spec, dir.path()).await.expect("run");
    assert_eq!(gate.decision.disposition, Disposition::Na);
    assert!(!side_effect.exists(), "an N-A gate must never execute");
    let errors = gate.report.error_output.join("\n");
    assert!(errors.contains("not executed"));
    assert!(errors.contains("M6 platform matrix row 3"));
}

// ---------------------------------------------------------------------------
// Artifact preservation before disposable scratch cleanup (PLAN fixture
// "unsafe scratch/evidence handling")
// ---------------------------------------------------------------------------

#[tokio::test]
async fn artifact_survives_gate_scratch_cleanup() {
    let dir = TempDir::new("scratch");
    let scratch = dir.join("disposable-scratch");
    let scratch_str = scratch.display().to_string();
    let script = format!(
        "mkdir -p '{scratch_str}' && echo 'inner-evidence-42' > '{scratch_str}/inner.log' && \
         cat '{scratch_str}/inner.log' && rm -rf '{scratch_str}'"
    );
    let mut spec = passing_spec("gate-scratch", &script, &["inner-evidence-42"]);
    spec.scratch_disposable = true;
    spec.env = vec![("SCRATCH".to_string(), scratch.display().to_string())];
    let gate = run_gate(&spec, dir.path()).await.expect("run");
    assert_eq!(gate.decision.disposition, Disposition::Pass);
    // The gate deleted its scratch...
    assert!(!scratch.exists(), "the gate's cleanup must have run");
    // ...but the log was captured BEFORE that cleanup and is preserved.
    let log = read_output_log(&gate);
    assert!(log.contains("inner-evidence-42"));
    assert!(gate.report.artifacts[0].preserved);
    assert!(gate.report.evidence_handling.scratch_disposable);
    assert!(gate.report.evidence_handling.logs_captured_before_cleanup);
    let report_json = read_report_json(&gate);
    let handling = report_json.get("evidenceHandling").expect("evidenceHandling");
    assert_eq!(
        handling.get("logsCapturedBeforeCleanup").and_then(|v| v.as_bool()),
        Some(true)
    );
}

// ---------------------------------------------------------------------------
// run_all + summary
// ---------------------------------------------------------------------------

#[tokio::test]
async fn run_all_collects_every_disposition_and_exit_code_contract() {
    let dir = TempDir::new("run-all");
    let evidence = dir.join("evidence");
    let blocked_prereq = dir.join("absent-prereq");
    let plan = RunPlan {
        evidence_dir: evidence.clone(),
        gates: vec![
            passing_spec("passing", "echo plan-marker", &["plan-marker"]),
            passing_spec("failing", "exit 1", &[]),
            {
                let mut spec = passing_spec("blocked", "echo x", &["x"]);
                spec.prerequisites =
                    vec![vb_accept_run::spec::RequiredCheck::new(FileCheck::new(&blocked_prereq), true)];
                spec
            },
        ],
    };
    let summary = run_all(&plan).await.expect("run_all");
    assert_eq!(summary.gates.len(), 3);
    assert_eq!(summary.failures().len(), 1);
    assert_eq!(summary.blocked().len(), 1);
    assert_eq!(summary.exit_code(), 1, "any FAIL wins over BLOCKED");
    // Per-gate artifacts exist under the evidence dir.
    for gate in &summary.gates {
        assert!(gate.report_dir.join("output.log").exists());
        assert!(gate.report_dir.join("report.json").exists());
    }
}

// ---------------------------------------------------------------------------
// Malformed manifest: parser rejection + binary exit 3
// ---------------------------------------------------------------------------

#[test]
fn malformed_manifest_is_a_hard_error() {
    let dir = TempDir::new("manifest");
    let bad = dir.join("bad.json");
    std::fs::write(&bad, "{ not json").unwrap();
    let err = parse_manifest_file(&bad).expect_err("must reject");
    assert!(err.to_string().contains("not valid JSON"));

    let unknown_key = dir.join("unknown.json");
    std::fs::write(
        &unknown_key,
        r#"{"evidenceDir": "/e", "gates": [{"name": "g", "command": ["/bin/true"], "oops": 1}]}"#,
    )
    .unwrap();
    let err = parse_manifest_file(&unknown_key).expect_err("must reject unknown keys");
    assert!(err.to_string().contains("unknown key"));
}

// ---------------------------------------------------------------------------
// Binary CLI: exit-code contract + summary/report artifacts
// ---------------------------------------------------------------------------

fn binary() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_vb-accept-run"))
}

fn write_manifest(dir: &TempDir, gates_json: &str) -> PathBuf {
    let manifest = dir.join("manifest.json");
    std::fs::write(
        &manifest,
        format!(r#"{{"evidenceDir": "{}", "gates": [{gates_json}]}}"#, dir.join("evidence").display()),
    )
    .unwrap();
    manifest
}

fn run_binary(manifest: &Path, summary: Option<&Path>) -> std::process::Output {
    let mut cmd = std::process::Command::new(binary());
    cmd.arg(manifest);
    if let Some(summary) = summary {
        cmd.arg("--summary").arg(summary);
    }
    cmd.output().expect("spawn binary")
}

#[test]
fn binary_valid_passing_manifest_exits_zero_and_writes_reports() {
    let dir = TempDir::new("bin-pass");
    let manifest = write_manifest(
        &dir,
        r#"{"name": "bin-gate", "command": ["/bin/sh", "-c", "echo bin-marker"],
            "expectedMarkers": ["bin-marker"], "engineDigest": "sha256:x",
            "toolVersions": {"sh": "fake"}, "effectiveSettings": {}}"#,
    );
    let summary_path = dir.join("summary.json");
    let out = run_binary(&manifest, Some(&summary_path));
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(out.status.code(), Some(0));
    // summary.json written where asked, with the exit-code contract value.
    let summary_text = std::fs::read_to_string(&summary_path).unwrap();
    let summary = vb_model::json::parse(&summary_text).unwrap();
    assert_eq!(summary.get("exitCode").and_then(|v| v.as_f64()), Some(0.0));
    // Per-gate report.json + output.log under the evidence dir.
    let evidence = dir.join("evidence");
    let mut entries = std::fs::read_dir(&evidence).unwrap().map(|e| e.unwrap().path());
    let run_dir = entries.next().expect("one run dir");
    assert!(entries.next().is_none());
    assert!(run_dir.join("report.json").exists());
    assert!(run_dir.join("output.log").exists());
    let log = std::fs::read_to_string(run_dir.join("output.log")).unwrap();
    assert!(log.contains("bin-marker"));
}

#[test]
fn binary_failing_gate_exits_one() {
    let dir = TempDir::new("bin-fail");
    let manifest = write_manifest(
        &dir,
        r#"{"name": "bin-fail", "command": ["/bin/sh", "-c", "exit 7"],
            "expectedMarkers": ["never"], "engineDigest": "sha256:x",
            "toolVersions": {"sh": "fake"}, "effectiveSettings": {}}"#,
    );
    let out = run_binary(&manifest, None);
    assert_eq!(out.status.code(), Some(1));
    // Default summary location: <evidenceDir>/summary.json.
    assert!(dir.join("evidence").join("summary.json").exists());
}

#[test]
fn binary_blocked_gate_exits_two() {
    let dir = TempDir::new("bin-blocked");
    let missing = dir.join("absent");
    let manifest = write_manifest(
        &dir,
        &format!(
            r#"{{"name": "bin-blocked", "command": ["/bin/sh", "-c", "echo x"],
                "expectedMarkers": ["x"], "engineDigest": "sha256:x",
                "toolVersions": {{"sh": "fake"}}, "effectiveSettings": {{}},
                "prerequisites": [{{"kind": "file", "path": "{}"}}]}}"#,
            missing.display()
        ),
    );
    let out = run_binary(&manifest, None);
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn binary_malformed_manifest_exits_three_with_manifest_error() {
    let dir = TempDir::new("bin-bad");
    let manifest = dir.join("bad.json");
    std::fs::write(&manifest, "{ broken").unwrap();
    let out = run_binary(&manifest, None);
    assert_eq!(out.status.code(), Some(3));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("manifest error"), "stderr: {stderr}");
}

#[test]
fn binary_without_manifest_exits_three() {
    let out = run_binary(Path::new("/nonexistent/manifest.json"), None);
    assert_eq!(out.status.code(), Some(3));
}