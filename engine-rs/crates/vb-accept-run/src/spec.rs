//! Gate specification: everything one acceptance-gate run needs, declared up
//! front (PLAN.md §4 "skip-aware required-gate specification").
//!
//! A [`GateSpec`] is the runner's input unit: the command argv, the env it
//! receives, its timeout, its prerequisite checks, the named scenario markers
//! that MUST appear in the combined output for a PASS, the known skip
//! phrases, and the report-identity fields (engine digest, tool versions,
//! requested/effective settings, baseline) that [`vb_accept::decide`] requires
//! for a required gate to PASS. Unresolved identity fields are left empty or
//! [`vb_accept::EffectiveSettings::Missing`] — the runner never invents them
//! (PLAN.md §2 M0: "unresolved values are not invented"), and decide() then
//! BLOCKS the gate instead of passing it.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use vb_accept::{Applicability, Baseline, EffectiveSettings, PrerequisiteStatus};

/// Default per-gate timeout when the manifest declares none: 30 s, matching
/// the per-call deadline floor the vb-qemu-img spike settled on.
pub const DEFAULT_GATE_TIMEOUT: Duration = Duration::from_secs(30);

/// Outcome of one prerequisite check with its establishment evidence.
///
/// The status vocabulary is exactly [`vb_accept::PrerequisiteStatus`]:
/// a check that cannot be determined yields [`PrerequisiteStatus::Unknown`],
/// which blocks a required gate (never silently passes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrerequisiteOutcome {
    /// Establishment status of the check.
    pub status: PrerequisiteStatus,
    /// How the status was established/observed (free text, e.g. the check's
    /// first output line or the missing path).
    pub evidence: String,
}

impl PrerequisiteOutcome {
    /// Established with evidence.
    pub fn met(evidence: impl Into<String>) -> Self {
        PrerequisiteOutcome { status: PrerequisiteStatus::Met, evidence: evidence.into() }
    }

    /// Established as not present (e.g. missing staged file, nonzero check
    /// exit).
    pub fn unmet(evidence: impl Into<String>) -> Self {
        PrerequisiteOutcome { status: PrerequisiteStatus::Unmet, evidence: evidence.into() }
    }

    /// The check could not be determined (e.g. it timed out). Unknown is not
    /// established: a required prerequisite with unknown status blocks.
    pub fn unknown(evidence: impl Into<String>) -> Self {
        PrerequisiteOutcome { status: PrerequisiteStatus::Unknown, evidence: evidence.into() }
    }
}

/// One prerequisite check the runner can establish before executing a gate.
///
/// Checks are synchronous and run off the async runtime (the runner spawns
/// them with `tokio::task::spawn_blocking`); implementors must be `Send +
/// Sync` so the same check can be shared across gates.
pub trait PrerequisiteCheck: Send + Sync {
    /// Human-readable prerequisite name (e.g. `staged qemu-img`).
    fn name(&self) -> String;

    /// Establish the prerequisite. Must not panic; undeterminable outcomes
    /// return [`PrerequisiteStatus::Unknown`] via
    /// [`PrerequisiteOutcome::unknown`].
    fn check(&self) -> PrerequisiteOutcome;
}

/// A file-existence prerequisite (`{"kind":"file","path":...}`).
#[derive(Debug, Clone)]
pub struct FileCheck {
    /// Path whose existence establishes the prerequisite.
    pub path: PathBuf,
}

impl FileCheck {
    /// Construct a file-existence check for `path`.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }
}

impl PrerequisiteCheck for FileCheck {
    fn name(&self) -> String {
        format!("file: {}", self.path.display())
    }

    fn check(&self) -> PrerequisiteOutcome {
        match std::fs::metadata(&self.path) {
            Ok(meta) if meta.is_file() => {
                PrerequisiteOutcome::met(format!("file exists: {}", self.path.display()))
            }
            Ok(_) => PrerequisiteOutcome::unmet(format!(
                "path exists but is not a regular file: {}",
                self.path.display()
            )),
            Err(e) => PrerequisiteOutcome::unmet(format!(
                "no such file: {} ({e})",
                self.path.display()
            )),
        }
    }
}

/// A command-version prerequisite (`{"kind":"command","program":...}`), e.g.
/// `qemu-img --version`: the program must exist, exit 0 within the check
/// timeout, and its first output line becomes the evidence.
#[derive(Debug, Clone)]
pub struct CommandCheck {
    /// Program to run.
    pub program: String,
    /// Arguments passed to the program.
    pub args: Vec<String>,
    /// How long the check may run before it is killed and reported unknown.
    pub timeout: Duration,
}

impl CommandCheck {
    /// Construct a command check with the default 5 s check timeout.
    pub fn new(program: impl Into<String>, args: Vec<String>) -> Self {
        Self { program: program.into(), args, timeout: Duration::from_secs(5) }
    }
}

impl PrerequisiteCheck for CommandCheck {
    fn name(&self) -> String {
        let mut name = format!("command: {}", self.program);
        for arg in &self.args {
            name.push(' ');
            name.push_str(arg);
        }
        name
    }

    fn check(&self) -> PrerequisiteOutcome {
        let mut cmd = std::process::Command::new(&self.program);
        cmd.args(&self.args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child = match cmd.spawn() {
            Ok(child) => child,
            // A missing check program is "not present", not "unknown": the
            // prerequisite is established as unmet (e.g. staged qemu-img
            // absent prints SKIPPING and exits 0 — here the runner itself
            // establishes the fact).
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return PrerequisiteOutcome::unmet(format!("program not found: {}", self.program));
            }
            Err(e) => return PrerequisiteOutcome::unknown(format!("spawn failed: {e}")),
        };
        // Bounded wait: poll try_wait so a hanging check is killed and reaped
        // instead of leaking a thread or blocking forever (RS-04).
        let poll = Duration::from_millis(25);
        let mut waited = Duration::ZERO;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    let mut out = String::new();
                    if let Some(mut stdout) = child.stdout.take() {
                        let _ = std::io::Read::read_to_string(&mut stdout, &mut out);
                    }
                    let mut err = String::new();
                    if let Some(mut stderr) = child.stderr.take() {
                        let _ = std::io::Read::read_to_string(&mut stderr, &mut err);
                    }
                    let evidence = first_line(out.trim()).or_else(|| first_line(err.trim()));
                    if status.success() {
                        return PrerequisiteOutcome::met(evidence
                            .map(|line| format!("exit 0: {line}"))
                            .unwrap_or_else(|| "exit 0".to_string()));
                    }
                    return PrerequisiteOutcome::unmet(format!(
                        "exit status {}{}",
                        status.code().unwrap_or(-1),
                        evidence.map(|line| format!(": {line}")).unwrap_or_default()
                    ));
                }
                Ok(None) => {
                    if waited >= self.timeout {
                        let _ = child.kill();
                        let _ = child.wait();
                        return PrerequisiteOutcome::unknown(format!(
                            "check timed out after {} ms; process killed",
                            self.timeout.as_millis()
                        ));
                    }
                    std::thread::sleep(poll);
                    waited += poll;
                }
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return PrerequisiteOutcome::unknown(format!("wait failed: {e}"));
                }
            }
        }
    }
}

/// A closure-backed check for tests and caller-supplied establishment logic.
#[derive(Clone)]
pub struct FnCheck {
    name: String,
    f: Arc<dyn Fn() -> PrerequisiteOutcome + Send + Sync>,
}

impl FnCheck {
    /// Construct a named check backed by `f`.
    pub fn new(
        name: impl Into<String>,
        f: impl Fn() -> PrerequisiteOutcome + Send + Sync + 'static,
    ) -> Self {
        Self { name: name.into(), f: Arc::new(f) }
    }
}

impl std::fmt::Debug for FnCheck {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FnCheck").field("name", &self.name).finish_non_exhaustive()
    }
}

impl PrerequisiteCheck for FnCheck {
    fn name(&self) -> String {
        self.name.clone()
    }

    fn check(&self) -> PrerequisiteOutcome {
        (self.f)()
    }
}

/// One declared prerequisite plus whether the gate requires it.
///
/// Non-required prerequisites are recorded context: they appear in the
/// report but never block or fail the run (decide() skips them).
#[derive(Clone)]
pub struct RequiredCheck {
    /// The check itself.
    pub check: Arc<dyn PrerequisiteCheck>,
    /// Whether the gate declares this prerequisite required.
    pub required: bool,
}

impl fmt::Debug for RequiredCheck {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RequiredCheck")
            .field("name", &self.name())
            .field("required", &self.required)
            .finish()
    }
}

impl RequiredCheck {
    /// Wrap `check` with its requiredness.
    pub fn new(check: impl PrerequisiteCheck + 'static, required: bool) -> Self {
        Self { check: Arc::new(check), required }
    }

    /// The check's declared name.
    pub fn name(&self) -> String {
        self.check.name()
    }
}

/// One acceptance gate: the full declared specification of a single run.
///
/// Built by the manifest parser (`crate::manifest`) or directly by library
/// callers (tests). The runner consumes it, captures evidence, and hands the
/// resulting [`vb_accept::RunReport`] to [`vb_accept::decide`].
#[derive(Debug, Clone)]
pub struct GateSpec {
    /// Gate name (unique within a run plan; used for artifact directory
    /// naming).
    pub name: String,
    /// Command argv. Element 0 is the program; the rest are arguments. Must
    /// be non-empty (the manifest parser enforces this).
    pub command: Vec<String>,
    /// Environment the command receives. The runner CLEARS the inherited
    /// environment and applies exactly these pairs (env hygiene, the
    /// vb-qemu-img precedent): gates that need a variable must declare it.
    pub env: Vec<(String, String)>,
    /// Working directory; `None` inherits the runner's cwd.
    pub cwd: Option<PathBuf>,
    /// Per-gate execution deadline; on expiry the child is killed and the
    /// gate FAILs with a timeout note (default 30 s).
    pub timeout: Duration,
    /// Prerequisite checks run before the command; unmet/unknown REQUIRED
    /// prerequisites block the run without spawning.
    pub prerequisites: Vec<RequiredCheck>,
    /// Named scenario markers: strings that MUST appear in the combined
    /// stdout+stderr for the corresponding named scenario to count as
    /// passed-with-terminal-evidence. Zero markers means zero named
    /// scenarios, which decide() rejects (zero-marker success is FAIL).
    pub expected_markers: Vec<String>,
    /// Additional skip phrases the manifest declares for this gate, on top
    /// of [`vb_accept::SkipRecognition::standard()`]. A Pass whose output
    /// matches one of these is forced to FAIL by the runner (decide() only
    /// knows the standard patterns).
    pub skip_phrases: Vec<String>,
    /// Applicability of the gate (default: required). An approved N/A rule
    /// means the command is never executed.
    pub applicable: Applicability,
    /// Digest of the engine executable/entry under test; `None` blocks a
    /// required gate (decide: "no engine identity recorded").
    pub engine_digest: Option<String>,
    /// Actual tool/runtime versions observed for the run; empty blocks a
    /// required gate.
    pub tool_versions: BTreeMap<String, String>,
    /// Requested settings (e.g. `ACCEL=tcg`). `None` makes the runner derive
    /// them from `env`; recorded for comparison only — requested never
    /// substitutes for effective evidence.
    pub requested_settings: Option<BTreeMap<String, String>>,
    /// Effective settings or explicitly unknown; absent/`Missing` blocks a
    /// required gate (fail-closed).
    pub effective_settings: EffectiveSettings,
    /// Git baseline state, if recorded (never invented).
    pub baseline: Baseline,
    /// Whether the gate's scratch directory is disposable (cleanup deletes
    /// it). Paired with the runner's pre-cleanup log capture; if logs were
    /// NOT captured first, decide() FAILs the run as unsafe evidence
    /// handling.
    pub scratch_disposable: bool,
}

impl GateSpec {
    /// Construct a spec with defaults: no env, no cwd, default timeout, no
    /// prerequisites, no markers, no skip phrases, required applicability,
    /// no engine identity, no tool versions, no settings, empty baseline,
    /// non-disposable scratch.
    pub fn new(name: impl Into<String>, command: Vec<String>) -> Self {
        Self {
            name: name.into(),
            command,
            env: Vec::new(),
            cwd: None,
            timeout: DEFAULT_GATE_TIMEOUT,
            prerequisites: Vec::new(),
            expected_markers: Vec::new(),
            skip_phrases: Vec::new(),
            applicable: Applicability::required(),
            engine_digest: None,
            tool_versions: BTreeMap::new(),
            requested_settings: None,
            effective_settings: EffectiveSettings::Missing,
            baseline: Baseline::default(),
            scratch_disposable: false,
        }
    }

    /// Append a prerequisite check.
    pub fn with_prerequisite(mut self, check: impl PrerequisiteCheck + 'static, required: bool) -> Self {
        self.prerequisites.push(RequiredCheck::new(check, required));
        self
    }

    /// Whether an approved milestone/platform applicability rule excludes
    /// this gate (the only route to N-A).
    pub fn approved_exclusion(&self) -> Option<&str> {
        self.applicable.approved_rule()
    }

    /// The command line as a display string (shell-quoted argv join) recorded
    /// in the report.
    pub fn command_line(&self) -> String {
        self.command
            .iter()
            .map(|arg| quote_arg(arg))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// Shell-quote one argv element for the recorded `command` display string.
fn quote_arg(arg: &str) -> String {
    const SAFE: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789@%+=:,./-_";
    if !arg.is_empty() && arg.chars().all(|c| SAFE.contains(c)) {
        return arg.to_string();
    }
    format!("'{}'", arg.replace('\'', "'\\''"))
}

/// First line of `text`, truncated to 200 chars (check-evidence hygiene).
fn first_line(text: &str) -> Option<String> {
    let line = text.lines().next()?.trim();
    if line.is_empty() {
        return None;
    }
    Some(line.chars().take(200).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_fail_closed() {
        let spec = GateSpec::new("g", vec!["/bin/true".into()]);
        assert_eq!(spec.timeout, DEFAULT_GATE_TIMEOUT);
        assert!(spec.prerequisites.is_empty());
        assert!(spec.expected_markers.is_empty());
        assert_eq!(spec.applicable, Applicability::required());
        assert_eq!(spec.engine_digest, None);
        assert!(spec.tool_versions.is_empty());
        assert_eq!(spec.effective_settings, EffectiveSettings::Missing);
        assert!(!spec.scratch_disposable);
    }

    #[test]
    fn quoting_only_wraps_when_needed() {
        assert_eq!(quote_arg("npm"), "npm");
        assert_eq!(quote_arg("./run.sh"), "./run.sh");
        assert_eq!(quote_arg("a b"), "'a b'");
        assert_eq!(quote_arg("it's"), "'it'\\''s'");
        assert_eq!(quote_arg(""), "''");
    }

    #[test]
    fn file_check_establishes_either_way() {
        let dir = std::env::temp_dir().join(format!("vb-accept-run-spec-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let existing = dir.join("present.txt");
        std::fs::write(&existing, b"x").unwrap();
        let outcome = FileCheck::new(&existing).check();
        assert_eq!(outcome.status, PrerequisiteStatus::Met);
        let missing = FileCheck::new(dir.join("absent.txt")).check();
        assert_eq!(missing.status, PrerequisiteStatus::Unmet);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn fn_check_carries_caller_logic() {
        let check = FnCheck::new("kvm", || PrerequisiteOutcome::met("dev/kvm present"));
        assert_eq!(check.name(), "kvm");
        assert_eq!(check.check().status, PrerequisiteStatus::Met);
    }
}