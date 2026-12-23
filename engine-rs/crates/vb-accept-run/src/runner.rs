//! The gate runner: executes [`GateSpec`]s, captures evidence BEFORE any
//! cleanup, builds [`vb_accept::RunReport`]s and delegates every disposition
//! to [`vb_accept::decide`] (the runner never re-invents disposition rules).
//!
//! # Flow per gate (PLAN.md §4)
//!
//! 1. **Applicability first.** An approved N/A rule means the command is
//!    NEVER executed; the report records the exclusion and decide() returns
//!    N-A via its precedence 1.
//! 2. **Prerequisites.** Each check runs off the async runtime
//!    (`spawn_blocking`). Unmet/unknown REQUIRED prerequisites BLOCK the run
//!    without spawning (decide precedence 2); the blocking reasons are
//!    recorded in `error_output` and the `prerequisites` field.
//! 3. **Spawn under deadline.** `kill_on_drop(true)` + `tokio::time::timeout`
//!    (the vb-qemu-img precedent): on expiry the child is killed and the gate
//!    FAILs with a timeout note. Partial output is NOT preserved on timeout
//!    (documented gap — `wait_with_output` owns the pipes).
//! 4. **Artifact first.** The combined stdout+stderr is written to
//!    `<evidenceDir>/<runId>/output.log` before anything else (PLAN: "Preserve
//!    logs deliberately before disposable scratch cleanup"); `report.json`
//!    lands beside it. `Artifact.preserved` records existence at decision
//!    time; `EvidenceHandling.logs_captured_before_cleanup` is always true
//!    here — that is the whole point of the ordering.
//! 5. **Classify.** Named scenario markers found in the output become
//!    `ScenarioOutcome::Passed` with `terminal_evidence: true`; missing
//!    markers become `NotRun` (decide FAILs required NotRun). Then
//!    `decide(&report, &spec.applicable)`; finally a custom-skip-phrase
//!    override: decide() only knows the STANDARD skip patterns, so a Pass
//!    whose output matches a manifest-declared phrase is forced to FAIL.
//!
//! # Env hygiene
//!
//! Gate commands receive `env_clear()` + exactly the manifest's `env` pairs
//! (the vb-qemu-img precedent): no inherited proxy variables or anything else
//! leak into a run, and the recorded evidence matches what was given.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use vb_accept::{
    decide, Artifact, Decision, Disposition, EvidenceHandling, Platform, Prerequisite,
    PrerequisiteStatus, Reason, RunReport, ScenarioEvidence, ScenarioOutcome, SkipRecognition,
};

use crate::manifest::RunPlan;
use crate::report_json;
use crate::spec::{GateSpec, PrerequisiteCheck};

/// Infrastructure failure (evidence dir unwritable, artifact unwritable).
/// Gate-level problems are outcomes (FAIL/BLOCKED), not runner errors: the
/// only true failures here are "the evidence contract itself broke".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunnerError {
    message: String,
}

impl RunnerError {
    fn new(message: impl fmt::Display) -> Self {
        Self { message: message.to_string() }
    }
}

impl fmt::Display for RunnerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RunnerError {}

/// One executed gate: its report and the decision computed from it.
#[derive(Debug, Clone)]
pub struct GateRun {
    /// Gate name (from the spec).
    pub name: String,
    /// The evidence record produced for this run.
    pub report: RunReport,
    /// The disposition computed by [`vb_accept::decide`] (plus the runner's
    /// custom-skip-phrase override when it applies).
    pub decision: Decision,
    /// Directory holding this run's `output.log` and `report.json`.
    pub report_dir: PathBuf,
}

/// All gates of one run plan, in execution order.
#[derive(Debug, Clone)]
pub struct RunSummary {
    /// Per-gate outcomes.
    pub gates: Vec<GateRun>,
}

impl RunSummary {
    /// Gates whose disposition is FAIL.
    pub fn failures(&self) -> Vec<&GateRun> {
        self.gates.iter().filter(|g| g.decision.disposition == Disposition::Fail).collect()
    }

    /// Gates whose disposition is BLOCKED.
    pub fn blocked(&self) -> Vec<&GateRun> {
        self.gates.iter().filter(|g| g.decision.disposition == Disposition::Blocked).collect()
    }

    /// The binary's exit-code contract: 1 if any gate FAILed, else 2 if any
    /// gate is BLOCKED (no FAIL), else 0 (all PASS/N-A).
    pub fn exit_code(&self) -> u8 {
        if !self.failures().is_empty() {
            1
        } else if !self.blocked().is_empty() {
            2
        } else {
            0
        }
    }
}

/// Execute every gate of `plan` sequentially (documented gap: gates are not
/// parallel; evidence ordering stays deterministic). Returns
/// [`RunnerError`] only when the evidence contract itself breaks; gate
/// outcomes are always collected.
pub async fn run_all(plan: &RunPlan) -> Result<RunSummary, RunnerError> {
    std::fs::create_dir_all(&plan.evidence_dir).map_err(|e| {
        RunnerError::new(format!(
            "cannot create evidence dir {}: {e}",
            plan.evidence_dir.display()
        ))
    })?;
    let mut gates = Vec::with_capacity(plan.gates.len());
    for spec in &plan.gates {
        gates.push(run_gate(spec, &plan.evidence_dir).await?);
    }
    Ok(RunSummary { gates })
}

/// Execute one gate and produce its report + decision.
pub async fn run_gate(spec: &GateSpec, evidence_dir: &Path) -> Result<GateRun, RunnerError> {
    let run_id = generate_run_id(&spec.name);
    let report_dir = evidence_dir.join(&run_id);
    std::fs::create_dir_all(&report_dir).map_err(|e| {
        RunnerError::new(format!("cannot create run dir {}: {e}", report_dir.display()))
    })?;

    // 1. Approved N/A applicability: never execute, record the exclusion.
    if let Some(rule) = spec.approved_exclusion() {
        let note = format!("not executed: approved applicability rule excludes this gate: {rule}");
        let report = base_report(spec, &run_id, Vec::new(), None, String::new(), vec![note.clone()]);
        let report = with_prerequisites(report, Vec::new());
        let artifact = write_artifact(&report_dir, &note)?;
        let report = with_artifact(report, artifact);
        let decision = decide(&report, &spec.applicable);
        return finalize(spec.name.clone(), report_dir, report, decision);
    }

    // 2. Prerequisites (off the async runtime; checks may block).
    let mut prerequisites = Vec::with_capacity(spec.prerequisites.len());
    for prereq in &spec.prerequisites {
        let check: Arc<dyn PrerequisiteCheck> = Arc::clone(&prereq.check);
        let outcome = tokio::task::spawn_blocking(move || check.check()).await.map_err(|e| {
            RunnerError::new(format!("prerequisite check task failed: {e}"))
        })?;
        prerequisites.push(Prerequisite {
            name: prereq.name(),
            required: prereq.required,
            status: outcome.status,
            evidence: outcome.evidence,
        });
    }
    let blocking: Vec<String> = prerequisites
        .iter()
        .filter(|p| p.required && p.status != PrerequisiteStatus::Met)
        .map(|p| match p.status {
            PrerequisiteStatus::Unmet => format!(
                "BLOCKED before execution: required prerequisite '{}' is unmet (evidence: {})",
                p.name, p.evidence
            ),
            PrerequisiteStatus::Unknown => format!(
                "BLOCKED before execution: required prerequisite '{}' status is unknown (evidence: {})",
                p.name, p.evidence
            ),
            PrerequisiteStatus::Met => unreachable!(),
        })
        .collect();

    // 3. Unmet/unknown REQUIRED prerequisites block without spawning.
    if !blocking.is_empty() {
        let mut report = base_report(spec, &run_id, Vec::new(), None, String::new(), blocking);
        report = with_prerequisites(report, prerequisites);
        let artifact = write_artifact(&report_dir, &report.error_output.join("\n"))?;
        let report = with_artifact(report, artifact);
        let decision = decide(&report, &spec.applicable);
        return finalize(spec.name.clone(), report_dir, report, decision);
    }

    // 4. Spawn under the per-gate deadline.
    let mut cmd = tokio::process::Command::new(&spec.command[0]);
    cmd.args(&spec.command[1..])
        .env_clear()
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    for (key, value) in &spec.env {
        cmd.env(key, value);
    }
    if let Some(cwd) = &spec.cwd {
        cmd.current_dir(cwd);
    }

    let mut error_output: Vec<String> = Vec::new();
    let (exit_code, captured) = match cmd.spawn() {
        Err(e) => {
            // A missing/unspawnable binary is a FAIL (execution evidence is
            // missing), not a BLOCKED: the manifest can declare the binary as
            // a prerequisite if it wants BLOCKED semantics.
            error_output.push(format!("spawn failed: {e}"));
            (None, String::new())
        }
        Ok(child) => match tokio::time::timeout(spec.timeout, child.wait_with_output()).await {
            Ok(Ok(output)) => (output.status.code(), combine(&output)),
            Ok(Err(e)) => {
                error_output.push(format!("execution failed: {e}"));
                (None, String::new())
            }
            Err(_elapsed) => {
                // The future (and the Child inside) was dropped; kill_on_drop
                // killed and tokio reaped the process. Partial output is not
                // preserved (documented gap).
                error_output.push(format!(
                    "gate timed out after {} ms; process killed",
                    spec.timeout.as_millis()
                ));
                (None, String::new())
            }
        },
    };

    // 5. Build the report; the artifact is written BEFORE anything else.
    let mut report = base_report(spec, &run_id, scenario_outcomes(spec, &captured), exit_code, captured, error_output);
    report = with_prerequisites(report, prerequisites);
    // With no captured output (spawn failure, timeout) the artifact carries
    // the error notes instead of an empty log — the run stays auditable.
    let artifact_content = if report.captured_output.is_empty() {
        report.error_output.join("\n")
    } else {
        report.captured_output.clone()
    };
    let artifact = write_artifact(&report_dir, &artifact_content)?;
    let report = with_artifact(report, artifact);

    // 6. Decide, then apply the custom-skip-phrase override.
    let decision = decide(&report, &spec.applicable);
    let decision = apply_custom_skip_override(decision, spec, &report.captured_output);
    finalize(spec.name.clone(), report_dir, report, decision)
}

/// Assemble the common report fields shared by every gate path.
fn base_report(
    spec: &GateSpec,
    run_id: &str,
    scenarios: Vec<ScenarioEvidence>,
    exit_code: Option<i32>,
    captured_output: String,
    error_output: Vec<String>,
) -> RunReport {
    let requested_settings = spec.requested_settings.clone().unwrap_or_else(|| {
        spec.env.iter().cloned().collect::<BTreeMap<_, _>>()
    });
    RunReport {
        run_id: run_id.to_string(),
        baseline: spec.baseline.clone(),
        engine_digest: spec.engine_digest.clone(),
        tool_versions: spec.tool_versions.clone(),
        platform: Platform {
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
        },
        command: spec.command_line(),
        exit_code,
        requested_settings,
        effective_settings: spec.effective_settings.clone(),
        prerequisites: Vec::new(),
        scenarios,
        error_output,
        captured_output,
        artifacts: Vec::new(),
        evidence_handling: EvidenceHandling {
            scratch_disposable: spec.scratch_disposable,
            logs_captured_before_cleanup: true,
        },
    }
}

fn with_prerequisites(mut report: RunReport, prerequisites: Vec<Prerequisite>) -> RunReport {
    report.prerequisites = prerequisites;
    report
}

fn with_artifact(mut report: RunReport, artifact: Artifact) -> RunReport {
    report.artifacts.push(artifact);
    report
}

/// Write `<runId>/output.log` with `content` and return its artifact record.
/// Called before any cleanup can touch the scratch (the gate itself may have
/// deleted its scratch already — that is exactly why the log is written now).
fn write_artifact(report_dir: &Path, content: &str) -> Result<Artifact, RunnerError> {
    let log_path = report_dir.join("output.log");
    std::fs::write(&log_path, content).map_err(|e| {
        RunnerError::new(format!(
            "cannot preserve gate output before cleanup ({}): {e}",
            log_path.display()
        ))
    })?;
    Ok(Artifact {
        name: "output.log".to_string(),
        location: log_path.display().to_string(),
        preserved: log_path.exists(),
    })
}

/// One named scenario per declared marker: found in the output → passed with
/// terminal evidence; missing → not run (decide FAILs required NotRun).
/// Zero markers → zero scenarios → decide rejects the zero-marker success.
fn scenario_outcomes(spec: &GateSpec, captured: &str) -> Vec<ScenarioEvidence> {
    spec.expected_markers
        .iter()
        .map(|marker| ScenarioEvidence {
            name: marker.clone(),
            required: true,
            outcome: if captured.contains(marker.as_str()) {
                ScenarioOutcome::Passed
            } else {
                ScenarioOutcome::NotRun
            },
            terminal_evidence: captured.contains(marker.as_str()),
        })
        .collect()
}

/// decide() only knows the STANDARD skip patterns; manifest-declared custom
/// phrases add coverage. A Pass whose captured output matches a custom
/// phrase is forced to FAIL (suite output is data, not permission to relax).
fn apply_custom_skip_override(
    mut decision: Decision,
    spec: &GateSpec,
    captured_output: &str,
) -> Decision {
    if decision.disposition != Disposition::Pass || spec.skip_phrases.is_empty() {
        return decision;
    }
    let recognition = SkipRecognition::with_patterns(spec.skip_phrases.iter());
    let hits = recognition.recognize(captured_output);
    if hits.is_empty() {
        return decision;
    }
    let descriptions = hits
        .iter()
        .map(|h| format!("\"{}\" at line {}", h.pattern, h.line))
        .collect::<Vec<_>>()
        .join("; ");
    decision.disposition = Disposition::Fail;
    decision.reasons.push(Reason {
        field: "captured_output",
        detail: format!(
            "manifest-declared custom skip phrase(s) matched: {descriptions} — a required gate \
             cannot pass from exit status alone"
        ),
    });
    decision
}

/// Persist `report.json` beside the artifact and assemble the [`GateRun`].
/// A failed report write is a runner error: the evidence contract broke.
fn finalize(
    name: String,
    report_dir: PathBuf,
    report: RunReport,
    decision: Decision,
) -> Result<GateRun, RunnerError> {
    let report_path = report_dir.join("report.json");
    let json = report_json::report_to_json(&report, &decision);
    std::fs::write(&report_path, json).map_err(|e| {
        RunnerError::new(format!(
            "cannot write report {}: {e}",
            report_path.display()
        ))
    })?;
    Ok(GateRun { name, report, decision, report_dir })
}

/// Concatenate stdout + stderr (lossy UTF-8) into the combined output.
fn combine(output: &std::process::Output) -> String {
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !stderr.is_empty() {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&stderr);
    }
    text
}

/// Unique run ID: sanitized gate name + nanosecond timestamp + process-local
/// counter (collision-safe even for rapid sequential runs).
fn generate_run_id(gate_name: &str) -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{}-{}-{n}", sanitize_name(gate_name), nanos)
}

/// Replace anything outside `[A-Za-z0-9._-]` with `_` (safe directory names).
fn sanitize_name(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_ids_are_unique_and_sanitized() {
        let a = generate_run_id("gate one/a");
        let b = generate_run_id("gate one/a");
        assert_ne!(a, b);
        assert!(a.starts_with("gate_one_a-"));
        assert!(a.contains('-'));
    }

    #[test]
    fn sanitize_keeps_safe_chars_only() {
        assert_eq!(sanitize_name("a.b-c_d"), "a.b-c_d");
        assert_eq!(sanitize_name("a b:c"), "a_b_c");
    }
}