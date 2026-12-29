//! Strict JSON gate-manifest parsing (fail-closed).
//!
//! The manifest is the runner's only input surface. Every key is validated:
//! unknown keys are rejected everywhere, required fields must be present and
//! well-typed, and nothing is silently discarded (the same
//! load-app-config fail-closed philosophy the TS sandbox used, carried into
//! the Rust rewrite). A malformed manifest is a hard error (exit 3 from the
//! binary), never a partial run.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use vb_accept::{Applicability, Baseline, EffectiveSettings};
use vb_model::json;

use crate::spec::{CommandCheck, FileCheck, GateSpec, PrerequisiteCheck, RequiredCheck, DEFAULT_GATE_TIMEOUT};

/// Largest accepted per-gate timeout: 24 h in milliseconds.
const MAX_TIMEOUT_MS: u64 = 86_400_000;

/// Placeholder for the `engine-rs/` workspace root (the checkout under test).
pub const PLACEHOLDER_ENGINE_RS: &str = "{engineRs}";
/// Placeholder for the repository root (parent of `engine-rs/`, holds `stage/`).
pub const PLACEHOLDER_REPO_ROOT: &str = "{repoRoot}";

/// Roots that manifest path placeholders anchor to.
///
/// The committed manifests live at `<repoRoot>/engine-rs/gates/<name>.json`,
/// so the roots derive from the manifest file's own location: a manifest is
/// portable with the checkout instead of pinning one author's absolute path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestRoots {
    /// The `engine-rs/` workspace directory.
    pub engine_rs: PathBuf,
    /// The repository root (parent of `engine-rs/`).
    pub repo_root: PathBuf,
}

impl ManifestRoots {
    /// Derive the roots from a manifest file location (lexically absolute;
    /// the file need not exist). Anchors only the committed
    /// `<repoRoot>/engine-rs/gates/<name>.json` layout — a manifest anywhere
    /// else has no anchor and its placeholders fail closed.
    pub fn from_manifest_path(path: &std::path::Path) -> Option<Self> {
        let absolute = std::path::absolute(path).ok()?;
        let gates = absolute.parent()?;
        let engine_rs = gates.parent()?;
        let repo_root = engine_rs.parent()?;
        if gates.file_name()? != "gates" || engine_rs.file_name()? != "engine-rs" {
            return None;
        }
        Some(Self { engine_rs: engine_rs.to_path_buf(), repo_root: repo_root.to_path_buf() })
    }
}

/// Replace the known placeholder tokens in every string value of the parsed
/// document. Only the exact tokens are touched — shell bodies (`${VAR:?…}`,
/// awk `{f=1}`) keep their braces. Object keys are schema names and never
/// expanded.
fn expand_placeholders(value: &mut json::Value, roots: &ManifestRoots) {
    match value {
        json::Value::Str(text) => {
            if text.contains(PLACEHOLDER_ENGINE_RS) || text.contains(PLACEHOLDER_REPO_ROOT) {
                *text = text
                    .replace(PLACEHOLDER_ENGINE_RS, &roots.engine_rs.display().to_string())
                    .replace(PLACEHOLDER_REPO_ROOT, &roots.repo_root.display().to_string());
            }
        }
        json::Value::Arr(items) => {
            for item in items {
                expand_placeholders(item, roots);
            }
        }
        json::Value::Obj(fields) => {
            for (_, item) in fields {
                expand_placeholders(item, roots);
            }
        }
        _ => {}
    }
}

/// First string still containing a placeholder token after expansion (i.e. an
/// unanchored placeholder), with its document context for the error message.
fn find_placeholder(value: &json::Value, context: &str) -> Option<String> {
    match value {
        json::Value::Str(text) if text.contains(PLACEHOLDER_ENGINE_RS) || text.contains(PLACEHOLDER_REPO_ROOT) => {
            Some(context.to_string())
        }
        json::Value::Arr(items) => items
            .iter()
            .enumerate()
            .find_map(|(i, item)| find_placeholder(item, &format!("{context}[{i}]"))),
        json::Value::Obj(fields) => fields
            .iter()
            .find_map(|(key, item)| find_placeholder(item, &format!("{context}.{key}"))),
        _ => None,
    }
}

/// A parsed run plan: where evidence goes and which gates to run, in order.
#[derive(Debug, Clone)]
pub struct RunPlan {
    /// Evidence directory; one `<runId>/` subdirectory per gate run holds
    /// `output.log` (written BEFORE any cleanup) and `report.json`.
    pub evidence_dir: PathBuf,
    /// Gates to run, in declaration order (sequential execution).
    pub gates: Vec<GateSpec>,
}

/// Manifest parsing failure (hard error; the runner never guesses past it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestError {
    message: String,
}

impl ManifestError {
    fn new(message: impl fmt::Display) -> Self {
        Self { message: message.to_string() }
    }
}

impl fmt::Display for ManifestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ManifestError {}

/// Read and parse a manifest file.
///
/// Path placeholders ([`PLACEHOLDER_ENGINE_RS`], [`PLACEHOLDER_REPO_ROOT`])
/// anchor to the manifest's own location: the roots derive from the file path
/// (see [`ManifestRoots::from_manifest_path`]), so a committed manifest stays
/// portable with the checkout.
pub fn parse_manifest_file(path: &std::path::Path) -> Result<RunPlan, ManifestError> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| ManifestError::new(format!("cannot read manifest {}: {e}", path.display())))?;
    parse_manifest_str_anchored(&text, ManifestRoots::from_manifest_path(path).as_ref())
}

/// Parse a manifest document without a file anchor: placeholders are a hard
/// error because nothing exists to expand them against.
pub fn parse_manifest_str(input: &str) -> Result<RunPlan, ManifestError> {
    parse_manifest_str_anchored(input, None)
}

/// Parse a manifest document with explicit placeholder roots.
pub fn parse_manifest_str_with_roots(input: &str, roots: &ManifestRoots) -> Result<RunPlan, ManifestError> {
    parse_manifest_str_anchored(input, Some(roots))
}

/// Shared parse path. Expansion happens on the parsed document BEFORE the
/// strict structural validation, and any placeholder that could not be
/// anchored is a hard error (fail-closed: the runner never executes a
/// command with a literal `{engineRs}` in it).
fn parse_manifest_str_anchored(input: &str, roots: Option<&ManifestRoots>) -> Result<RunPlan, ManifestError> {
    let mut value = json::parse(input)
        .map_err(|e| ManifestError::new(format!("manifest is not valid JSON: {e:?}")))?;
    if let Some(roots) = roots {
        expand_placeholders(&mut value, roots);
    }
    if let Some(context) = find_placeholder(&value, "manifest") {
        return Err(ManifestError::new(format!(
            "{context} contains an unanchored path placeholder ({PLACEHOLDER_ENGINE_RS}/{PLACEHOLDER_REPO_ROOT}); \
             parse the manifest from a file under engine-rs/gates/ or pass explicit roots"
        )));
    }
    parse_anchored_value(&value)
}

/// Structural validation of an (already placeholder-expanded) document.
///
/// Top-level schema (all keys required unless optional):
///
/// ```text
/// { "evidenceDir": "<dir>",
///   "gates": [ { "name", "command": [argv],
///                "env"?, "cwd"?, "timeoutMs"?, "prerequisites"?,
///                "expectedMarkers"?, "skipPhrases"?, "applicable"?,
///                "notApplicableRule"?, "engineDigest"?, "toolVersions"?,
///                "requestedSettings"?, "effectiveSettings"?, "baseline"?,
///                "scratchDisposable"? } ] }
/// ```
fn parse_anchored_value(value: &json::Value) -> Result<RunPlan, ManifestError> {
    let root = expect_obj(value, "manifest")?;
    reject_unknown(root, &["evidenceDir", "gates"], "manifest")?;

    let evidence_dir = req_str(root, "evidenceDir", "manifest")?;
    let gates_value = root.get("gates").ok_or_else(|| ManifestError::new("manifest missing required key 'gates'"))?;
    let gate_list = expect_arr(gates_value, "manifest.gates")?;
    if gate_list.is_empty() {
        return Err(ManifestError::new("manifest 'gates' must declare at least one gate"));
    }
    let mut gates = Vec::with_capacity(gate_list.len());
    for (index, gate) in gate_list.iter().enumerate() {
        gates.push(parse_gate(gate, &format!("manifest.gates[{index}]"))?);
    }
    Ok(RunPlan { evidence_dir: PathBuf::from(evidence_dir), gates })
}

/// Parse one gate object into a [`GateSpec`].
fn parse_gate(value: &json::Value, context: &str) -> Result<GateSpec, ManifestError> {
    let obj = expect_obj(value, context)?;
    reject_unknown(
        obj,
        &[
            "name",
            "command",
            "env",
            "cwd",
            "timeoutMs",
            "prerequisites",
            "expectedMarkers",
            "skipPhrases",
            "applicable",
            "notApplicableRule",
            "engineDigest",
            "toolVersions",
            "requestedSettings",
            "effectiveSettings",
            "baseline",
            "scratchDisposable",
        ],
        context,
    )?;

    let name = req_str(obj, "name", context)?;
    let command_value = obj.get("command").ok_or_else(|| {
        ManifestError::new(format!("{context} missing required key 'command'"))
    })?;
    let command = req_str_array(command_value, context, 1)?;

    let env = match obj.get("env") {
        None => Vec::new(),
        Some(v) => parse_str_pairs(v, context, "env")?.into_iter().collect(),
    };
    let cwd = opt_str(obj, "cwd").map(PathBuf::from);

    let timeout = match obj.get("timeoutMs") {
        None => DEFAULT_GATE_TIMEOUT,
        Some(v) => {
            let ms = number_as_u64(v).ok_or_else(|| {
                ManifestError::new(format!("{context}.timeoutMs must be an integer >= 1"))
            })?;
            if !(1..=MAX_TIMEOUT_MS).contains(&ms) {
                return Err(ManifestError::new(format!(
                    "{context}.timeoutMs must be between 1 and 86400000"
                )));
            }
            Duration::from_millis(ms)
        }
    };

    let prerequisites = match obj.get("prerequisites") {
        None => Vec::new(),
        Some(v) => {
            let list = expect_arr(v, &format!("{context}.prerequisites"))?;
            let mut out = Vec::with_capacity(list.len());
            for (index, prereq) in list.iter().enumerate() {
                out.push(parse_prerequisite(prereq, &format!("{context}.prerequisites[{index}]"))?);
            }
            out
        }
    };

    let expected_markers = match obj.get("expectedMarkers") {
        None => Vec::new(),
        Some(v) => req_str_array(v, &format!("{context}.expectedMarkers"), 0)?,
    };
    let skip_phrases = match obj.get("skipPhrases") {
        None => Vec::new(),
        Some(v) => req_str_array(v, &format!("{context}.skipPhrases"), 0)?,
    };

    // Applicability: `applicable: false` requires an approved rule text —
    // the N/A route is auditable, never invented (decide.rs docstring).
    let applicable = match obj.get("applicable") {
        None => Applicability::required(),
        Some(v) => {
            let flag = opt_bool(v).ok_or_else(|| {
                ManifestError::new(format!("{context}.applicable must be a boolean"))
            })?;
            if flag {
                Applicability::required()
            } else {
                let rule = req_str(obj, "notApplicableRule", context)?;
                Applicability::approved_not_applicable(rule)
            }
        }
    };

    // Empty/blank digests are filtered by opt_str; decide() blocks any gate
    // without a usable engine digest, so absent stays absent (never invented).
    let engine_digest = opt_str(obj, "engineDigest");
    let tool_versions = match obj.get("toolVersions") {
        None => BTreeMap::new(),
        Some(v) => parse_str_map(v, context, "toolVersions")?,
    };
    let requested_settings = match obj.get("requestedSettings") {
        None => None,
        Some(v) => Some(parse_str_map(v, context, "requestedSettings")?),
    };
    // Effective settings: an empty object is a valid observation ("the gate
    // has no knobs"); ABSENT stays Missing, which blocks a required gate.
    let effective_settings = match obj.get("effectiveSettings") {
        None => EffectiveSettings::Missing,
        Some(v) => EffectiveSettings::Known(parse_str_map(v, context, "effectiveSettings")?),
    };
    let baseline = match obj.get("baseline") {
        None => Baseline::default(),
        Some(v) => {
            let bo = expect_obj(v, &format!("{context}.baseline"))?;
            reject_unknown(bo, &["commit", "dirty"], &format!("{context}.baseline"))?;
            Baseline {
                commit: opt_str(bo, "commit"),
                dirty: bo.get("dirty").and_then(opt_bool),
            }
        }
    };
    let scratch_disposable = match obj.get("scratchDisposable") {
        None => false,
        Some(v) => opt_bool(v).ok_or_else(|| {
            ManifestError::new(format!("{context}.scratchDisposable must be a boolean"))
        })?,
    };

    Ok(GateSpec {
        name,
        command,
        env,
        cwd,
        timeout,
        prerequisites,
        expected_markers,
        skip_phrases,
        applicable,
        engine_digest,
        tool_versions,
        requested_settings,
        effective_settings,
        baseline,
        scratch_disposable,
    })
}

/// Parse one prerequisite object.
///
/// Kinds: `{"kind":"file","path":...}` or
/// `{"kind":"command","program":...,"args":[...]}`; both accept an optional
/// `required` boolean (default true).
fn parse_prerequisite(value: &json::Value, context: &str) -> Result<RequiredCheck, ManifestError> {
    let obj = expect_obj(value, context)?;
    let kind = req_str(obj, "kind", context)?;
    let required = match obj.get("required") {
        None => true,
        Some(v) => opt_bool(v).ok_or_else(|| {
            ManifestError::new(format!("{context}.required must be a boolean"))
        })?,
    };
    let check: Box<dyn PrerequisiteCheck> = match kind.as_str() {
        "file" => {
            reject_unknown(obj, &["kind", "path", "required"], context)?;
            let path = req_str(obj, "path", context)?;
            Box::new(FileCheck::new(path))
        }
        "command" => {
            reject_unknown(obj, &["kind", "program", "args", "required"], context)?;
            let program = req_str(obj, "program", context)?;
            let args = match obj.get("args") {
                None => Vec::new(),
                Some(v) => req_str_array(v, &format!("{context}.args"), 0)?,
            };
            Box::new(CommandCheck::new(program, args))
        }
        other => {
            return Err(ManifestError::new(format!(
                "{context}.kind must be \"file\" or \"command\", got \"{other}\""
            )))
        }
    };
    Ok(RequiredCheck { check: check.into(), required })
}

// ---------------------------------------------------------------------------
// Strict helpers: every one rejects the wrong shape instead of coercing.
// ---------------------------------------------------------------------------

fn expect_obj<'a>(value: &'a json::Value, context: &str) -> Result<&'a json::Value, ManifestError> {
    match value {
        json::Value::Obj(_) => Ok(value),
        _ => Err(ManifestError::new(format!("{context} must be a JSON object"))),
    }
}

fn expect_arr<'a>(value: &'a json::Value, context: &str) -> Result<&'a [json::Value], ManifestError> {
    match value {
        json::Value::Arr(items) => Ok(items),
        _ => Err(ManifestError::new(format!("{context} must be a JSON array"))),
    }
}

fn reject_unknown(value: &json::Value, allowed: &[&str], context: &str) -> Result<(), ManifestError> {
    if let json::Value::Obj(fields) = value {
        for (key, _) in fields {
            if !allowed.contains(&key.as_str()) {
                return Err(ManifestError::new(format!(
                    "{context} has unknown key '{key}' (fail-closed: nothing is silently discarded)"
                )));
            }
        }
    }
    Ok(())
}

fn req_str(value: &json::Value, key: &str, context: &str) -> Result<String, ManifestError> {
    let v = value
        .get(key)
        .ok_or_else(|| ManifestError::new(format!("{context} missing required key '{key}'")))?;
    let s = v
        .as_str()
        .ok_or_else(|| ManifestError::new(format!("{context}.{key} must be a string")))?;
    if s.is_empty() {
        return Err(ManifestError::new(format!("{context}.{key} must be non-empty")));
    }
    Ok(s.to_string())
}

fn opt_str(value: &json::Value, key: &str) -> Option<String> {
    value.get(key).and_then(|v| v.as_str()).map(str::to_string).filter(|s| !s.is_empty())
}

fn opt_bool(value: &json::Value) -> Option<bool> {
    match value {
        json::Value::Bool(b) => Some(*b),
        _ => None,
    }
}

/// Integer-valued JSON number as `u64`, or `None` for floats/bools/strings.
///
/// Routes through `json_number` so `30000` parses while `30.5` does not
/// (integer-valued floats like `30000.0` are accepted — they round-trip
/// through the same formatting JSON uses).
fn number_as_u64(value: &json::Value) -> Option<u64> {
    match value {
        json::Value::Number(n) => {
            let text = json::json_number(*n);
            text.parse::<u64>().ok()
        }
        _ => None,
    }
}

fn req_str_array(value: &json::Value, context: &str, min_len: usize) -> Result<Vec<String>, ManifestError> {
    let items = expect_arr(value, context)?;
    if items.len() < min_len {
        return Err(ManifestError::new(format!(
            "{context} must contain at least {min_len} element(s)"
        )));
    }
    let mut out = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let s = item
            .as_str()
            .ok_or_else(|| ManifestError::new(format!("{context}[{index}] must be a string")))?;
        if s.is_empty() {
            return Err(ManifestError::new(format!("{context}[{index}] must be non-empty")));
        }
        out.push(s.to_string());
    }
    Ok(out)
}

/// A JSON object of string→string values as an ordered pair list (env) or a
/// sorted map (settings maps).
fn parse_str_pairs(value: &json::Value, context: &str, key: &str) -> Result<Vec<(String, String)>, ManifestError> {
    let obj = expect_obj(value, &format!("{context}.{key}"))?;
    let mut out = Vec::new();
    if let json::Value::Obj(fields) = obj {
        for (k, v) in fields {
            let s = v.as_str().ok_or_else(|| {
                ManifestError::new(format!("{context}.{key} value for '{k}' must be a string"))
            })?;
            out.push((k.clone(), s.to_string()));
        }
    }
    Ok(out)
}

fn parse_str_map(value: &json::Value, context: &str, key: &str) -> Result<BTreeMap<String, String>, ManifestError> {
    Ok(parse_str_pairs(value, context, key)?.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use vb_accept::PrerequisiteStatus;

    const MINIMAL: &str = r#"{
        "evidenceDir": "/tmp/evidence",
        "gates": [{
            "name": "gate-a",
            "command": ["/bin/sh", "-c", "echo ok"],
            "expectedMarkers": ["ok"],
            "engineDigest": "sha256:abc",
            "toolVersions": {"cargo": "1.93.1"},
            "effectiveSettings": {}
        }]
    }"#;

    #[test]
    fn minimal_manifest_parses_with_defaults() {
        let plan = parse_manifest_str(MINIMAL).unwrap();
        assert_eq!(plan.evidence_dir, PathBuf::from("/tmp/evidence"));
        assert_eq!(plan.gates.len(), 1);
        let gate = &plan.gates[0];
        assert_eq!(gate.name, "gate-a");
        assert_eq!(gate.timeout, DEFAULT_GATE_TIMEOUT);
        assert_eq!(gate.applicable, Applicability::required());
        assert_eq!(gate.effective_settings, EffectiveSettings::Known(BTreeMap::new()));
        assert!(gate.prerequisites.is_empty());
    }

    #[test]
    fn full_gate_parses_every_field() {
        let text = r##"{
            "evidenceDir": "/e",
            "gates": [{
                "name": "full",
                "command": ["npm", "test"],
                "env": {"ACCEL": "tcg"},
                "cwd": "/work",
                "timeoutMs": 60000,
                "prerequisites": [
                    {"kind": "file", "path": "/staged/qemu-img"},
                    {"kind": "command", "program": "qemu-img", "args": ["--version"], "required": false}
                ],
                "expectedMarkers": ["# pass 12"],
                "skipPhrases": ["GATE-SKIPPED"],
                "engineDigest": "sha256:def",
                "toolVersions": {"node": "24.0.0"},
                "requestedSettings": {"ACCEL": "hvf"},
                "effectiveSettings": {"ACCEL": "tcg"},
                "baseline": {"commit": "deadbeef", "dirty": false},
                "scratchDisposable": true
            }]
        }"##;
        let plan = parse_manifest_str(text).unwrap();
        let gate = &plan.gates[0];
        assert_eq!(gate.env, vec![("ACCEL".to_string(), "tcg".to_string())]);
        assert_eq!(gate.cwd, Some(PathBuf::from("/work")));
        assert_eq!(gate.timeout, Duration::from_millis(60_000));
        assert_eq!(gate.prerequisites.len(), 2);
        assert!(gate.prerequisites[0].required);
        assert!(!gate.prerequisites[1].required);
        assert_eq!(gate.effective_settings, EffectiveSettings::Known(BTreeMap::from([
            ("ACCEL".to_string(), "tcg".to_string())
        ])));
        assert_eq!(gate.requested_settings, Some(BTreeMap::from([
            ("ACCEL".to_string(), "hvf".to_string())
        ])));
        assert_eq!(gate.baseline.commit.as_deref(), Some("deadbeef"));
        assert_eq!(gate.baseline.dirty, Some(false));
        assert!(gate.scratch_disposable);
    }

    #[test]
    fn unknown_keys_are_rejected_everywhere() {
        let bad = r#"{
            "evidenceDir": "/e", "gates": [], "extra": true
        }"#;
        assert!(parse_manifest_str(bad).is_err());
        let bad_gate = r#"{
            "evidenceDir": "/e",
            "gates": [{"name": "g", "command": ["/bin/true"], "surprise": 1}]
        }"#;
        assert!(parse_manifest_str(bad_gate).is_err());
    }

    #[test]
    fn structural_errors_are_hard_errors() {
        // Not JSON at all.
        assert!(parse_manifest_str("{").is_err());
        // Missing gates.
        assert!(parse_manifest_str(r#"{"evidenceDir": "/e"}"#).is_err());
        // Empty gate list.
        assert!(parse_manifest_str(r#"{"evidenceDir": "/e", "gates": []}"#).is_err());
        // Empty command.
        assert!(parse_manifest_str(
            r#"{"evidenceDir": "/e", "gates": [{"name": "g", "command": []}]}"#
        )
        .is_err());
        // Fractional timeout.
        assert!(parse_manifest_str(
            r#"{"evidenceDir": "/e", "gates": [{"name": "g", "command": ["/bin/true"], "timeoutMs": 1.5}]}"#
        )
        .is_err());
        // Timeout out of range.
        assert!(parse_manifest_str(
            r#"{"evidenceDir": "/e", "gates": [{"name": "g", "command": ["/bin/true"], "timeoutMs": 0}]}"#
        )
        .is_err());
        // applicable:false without an approved rule.
        assert!(parse_manifest_str(
            r#"{"evidenceDir": "/e", "gates": [{"name": "g", "command": ["/bin/true"], "applicable": false}]}"#
        )
        .is_err());
    }

    #[test]
    fn not_applicable_requires_rule_and_yields_approved_rule() {
        let text = r#"{
            "evidenceDir": "/e",
            "gates": [{"name": "g", "command": ["/bin/true"], "applicable": false,
                        "notApplicableRule": "M6 platform matrix row 3"}]
        }"#;
        let plan = parse_manifest_str(text).unwrap();
        assert_eq!(
            plan.gates[0].applicable.approved_rule(),
            Some("M6 platform matrix row 3")
        );
    }

    #[test]
    fn effective_settings_absent_is_missing_empty_is_known() {
        let absent = parse_manifest_str(
            r#"{"evidenceDir": "/e", "gates": [{"name": "g", "command": ["/bin/true"]}]}"#,
        )
        .unwrap();
        assert_eq!(absent.gates[0].effective_settings, EffectiveSettings::Missing);
        let empty = parse_manifest_str(
            r#"{"evidenceDir": "/e", "gates": [{"name": "g", "command": ["/bin/true"], "effectiveSettings": {}}]}"#,
        )
        .unwrap();
        assert_eq!(empty.gates[0].effective_settings, EffectiveSettings::Known(BTreeMap::new()));
    }

    #[test]
    fn prerequisite_kind_validation() {
        let bad_kind = r#"{
            "evidenceDir": "/e",
            "gates": [{"name": "g", "command": ["/bin/true"],
                       "prerequisites": [{"kind": "qemu", "path": "/x"}]}]
        }"#;
        assert!(parse_manifest_str(bad_kind).is_err());
        let good = r#"{
            "evidenceDir": "/e",
            "gates": [{"name": "g", "command": ["/bin/true"],
                       "prerequisites": [{"kind": "file", "path": "/x"}]}]
        }"#;
        let plan = parse_manifest_str(good).unwrap();
        let prereq = &plan.gates[0].prerequisites[0];
        assert!(prereq.required);
        // The FileCheck name mentions the path.
        assert!(prereq.name().contains("/x"));
        let _ = PrerequisiteStatus::Met; // vocabulary sanity
    }

    #[test]
    fn placeholders_expand_from_explicit_roots() {
        let roots = ManifestRoots {
            engine_rs: PathBuf::from("/work/checkout/engine-rs"),
            repo_root: PathBuf::from("/work/checkout"),
        };
        let text = r#"{
            "evidenceDir": "/e",
            "gates": [{
                "name": "g",
                "command": ["/bin/sh", "-c", "cd {engineRs} && cargo test -p x; test -d {repoRoot}/stage"],
                "cwd": "{engineRs}",
                "env": {"VB_ACCEPT_VB": "{engineRs}/target/release/vb-bin"},
                "prerequisites": [{"kind": "file", "path": "{repoRoot}/stage/images/root.qcow2"}]
            }]
        }"#;
        let plan = parse_manifest_str_with_roots(text, &roots).unwrap();
        let gate = &plan.gates[0];
        assert_eq!(gate.cwd, Some(PathBuf::from("/work/checkout/engine-rs")));
        assert!(gate.command[2].contains("cd /work/checkout/engine-rs"));
        assert!(gate.command[2].contains("test -d /work/checkout/stage"));
        assert_eq!(
            gate.env.iter().find(|(k, _)| k == "VB_ACCEPT_VB").unwrap().1,
            "/work/checkout/engine-rs/target/release/vb-bin"
        );
        assert!(gate.prerequisites[0].name().contains("/work/checkout/stage/images/root.qcow2"));
    }

    #[test]
    fn unanchored_placeholder_is_a_hard_error() {
        // No file anchor and no explicit roots: the runner must never carry a
        // literal placeholder into a command (fail-closed).
        let text = r#"{
            "evidenceDir": "/e",
            "gates": [{"name": "g", "command": ["/bin/true"], "cwd": "{engineRs}"}]
        }"#;
        let err = parse_manifest_str(text).unwrap_err();
        assert!(err.to_string().contains("unanchored path placeholder"), "{err}");
    }

    #[test]
    fn shell_braces_survive_expansion() {
        // Gate bodies are shell: `${VAR:?…}` and awk `{f=1}` must not be
        // touched — only the exact placeholder tokens expand.
        let roots = ManifestRoots {
            engine_rs: PathBuf::from("/e-rs"),
            repo_root: PathBuf::from("/"),
        };
        let text = r#"{"evidenceDir": "/e", "gates": [{"name": "g",
            "command": ["/bin/sh", "-c", "V=${S:?need}; awk '{f=1}' {engineRs}/x"]}]}"#;
        let plan = parse_manifest_str_with_roots(text, &roots).unwrap();
        assert_eq!(plan.gates[0].command[2], "V=${S:?need}; awk '{f=1}' /e-rs/x");
    }

    #[test]
    fn roots_derive_only_from_the_committed_layout() {
        // The anchor input is `/repo/engine-rs/gates/…`, but the contract is
        // the *committed layout shape*, not unix literals: the anchor logic
        // re-roots the manifest path through `std::path::absolute`, which on
        // Windows drive-qualifies the root-relative input (`C:\repo\…`), so
        // a hard-coded `/repo/engine-rs` expectation failed the hosted
        // windows leg. The expectations below are derived from the same
        // normalized input the anchor runs on, and the layout contract is
        // asserted by the leaf names.
        let manifest = std::path::Path::new("/repo/engine-rs/gates/m6-gates.json");
        let mut want_engine_rs = std::path::absolute(manifest).expect("absolute");
        want_engine_rs.pop(); // gates/
        want_engine_rs.pop(); // engine-rs/
        let mut want_repo_root = want_engine_rs.clone();
        want_repo_root.pop(); // repo/
        let roots = ManifestRoots::from_manifest_path(manifest)
            .expect("committed layout anchors");
        assert_eq!(roots.engine_rs, want_engine_rs);
        assert_eq!(roots.repo_root, want_repo_root);
        assert_eq!(roots.engine_rs.file_name().and_then(|s| s.to_str()), Some("engine-rs"));
        assert_eq!(roots.repo_root.file_name().and_then(|s| s.to_str()), Some("repo"));
        // Anywhere else there is no anchor.
        assert!(ManifestRoots::from_manifest_path(std::path::Path::new("/elsewhere/m6-gates.json")).is_none());
        assert!(ManifestRoots::from_manifest_path(std::path::Path::new("/repo/engine-rs/other/m.json")).is_none());
    }
}