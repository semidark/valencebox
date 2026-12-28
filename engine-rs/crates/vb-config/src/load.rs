//! Fail-closed config loading and source precedence (oracle:
//! `loadAppConfigFromPath` / `resolveAppConfig`, `sandbox/src/config.ts:463-520`).
//!
//! Pure slice: no filesystem or environment access. The file-loading
//! contract (missing file = ENOENT = `{}`; unreadable file =
//! `ConfigLoadError`) is expressed by taking the file contents as an
//! argument — a later adapter maps `fs` errors onto [`load_app_config_from_path`]'s
//! `contents: Option` (None = missing) and [`resolve_app_config`]'s
//! `read_file` callback (Err = the OS error message).
//!
//! A missing file means "no config" (documented defaults). A file that
//! exists but is not valid JSON, is not a JSON object, or carries a mangled
//! `egress`/`portForwards` block THROWS with the file path — it never
//! silently returns `{}`, because `{}` means "open egress, no policy".
//!
//! Note (CD-04): unknown top-level keys are TOLERATED by the oracle loader;
//! blanket strict validation is not part of this slice.

use crate::error::ConfigLoadError;
use crate::jsonpos::json_error_offset;
use vb_model::json::{self, Value};

/// The config file name joined onto a root/state dir (oracle:
/// `path.join(root, "sandbox.config.json")`).
pub const CONFIG_FILE_NAME: &str = "sandbox.config.json";

/// Oracle `loadAppConfigFromPath(p)` without fs I/O: `contents` is the
/// file's UTF-8 text; `None` models ENOENT (missing file → empty object).
pub fn load_app_config_from_path(path: &str, contents: Option<&str>) -> Result<Value, ConfigLoadError> {
    let raw = match contents {
        None => return Ok(Value::Obj(vec![])),
        Some(raw) => raw,
    };
    let parsed = match json::parse(raw) {
        Ok(v) => v,
        Err(e) => {
            // V8 SyntaxErrors carry "in JSON at position N" — keep it: the
            // user needs the exact spot in the file, not just "invalid
            // JSON". The position comes from the position scanner; the
            // detail text is mapped from the vb-model error (documented
            // divergence — V8's exact wording is not reproducible here).
            let where_ = match json_error_offset(raw) {
                Some(pos) => format!(" at position {pos}"),
                None => String::new(),
            };
            return Err(ConfigLoadError::new(
                format!("{path}: invalid JSON{where_}: {}", parse_error_detail(e)),
                path,
            ));
        }
    };
    let obj = match parsed {
        Value::Obj(fields) => Value::Obj(fields),
        other => {
            let got = match other {
                Value::Arr(_) => "array",
                // JS quirk preserved: `typeof null === "object"`.
                Value::Null => "object",
                Value::Bool(_) => "boolean",
                Value::Number(_) => "number",
                Value::Str(_) => "string",
                Value::Obj(_) => "object",
            };
            return Err(ConfigLoadError::new(
                format!("{path}: config must be a JSON object (got {got})"),
                path,
            ));
        }
    };
    // Light shape checks: a mangled `egress` block must not boot with
    // policy=none, and a mangled `portForwards` must not silently drop.
    if obj.get("egress").is_some_and(|v| !matches!(v, Value::Obj(_))) {
        return Err(ConfigLoadError::new(
            format!("{path}: \"egress\" must be an object"),
            path,
        ));
    }
    if obj.get("portForwards").is_some_and(|v| !matches!(v, Value::Arr(_))) {
        return Err(ConfigLoadError::new(
            format!("{path}: \"portForwards\" must be an array"),
            path,
        ));
    }
    Ok(obj)
}

/// Map a [`vb_model::json::Error`] to its loader detail text. The observable
/// contract is the `": invalid JSON"` prefix plus the position suffix; the
/// detail wording below is this crate's own (V8's exact messages are not
/// reproducible without a V8-compatible parser).
fn parse_error_detail(e: vb_model::json::Error) -> &'static str {
    use vb_model::json::Error;
    match e {
        Error::Unclosed => "Unexpected end of JSON input",
        Error::TrailingInput => "Unexpected non-whitespace character after JSON",
        Error::InvalidSyntax => "Unexpected token in JSON",
        Error::ExpectedColon => "Expected ':' after property key in JSON",
        Error::ExpectedComma => "Expected ',' or ']' or '}' in JSON",
        Error::InvalidNumber => "Bad number in JSON",
        Error::NestingTooDeep => "JSON nesting too deep",
        Error::InvalidEscape => "Bad escape sequence in JSON string",
        Error::InvalidUnicode => "Invalid Unicode escape in JSON string",
        Error::Utf8 => "Invalid UTF-8 in JSON string",
    }
}

/// Host-level config source precedence (design "HostConfig"): `--config`
/// flag > `VALENCEBOX_CONFIG` env > `<state-dir>/sandbox.config.json`.
///
/// Returns the chosen path for error messages. The caller supplies the env
/// value (no environment access here); path joining is plain `/` concatenation
/// with a trailing-slash trim (a later fs adapter may normalize).
pub fn resolve_app_config_path(config_flag: Option<&str>, env_config: Option<&str>, state_dir: &str) -> String {
    if let Some(p) = config_flag.or(env_config) {
        return p.to_string();
    }
    if state_dir.is_empty() {
        return CONFIG_FILE_NAME.to_string();
    }
    format!("{}/{}", state_dir.trim_end_matches('/'), CONFIG_FILE_NAME)
}

/// A resolved config plus the source path it came from (oracle:
/// `resolveAppConfig` return shape).
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedAppConfig {
    /// The loaded (validated-shape) config object.
    pub cfg: Value,
    /// The source path the config was loaded from.
    pub source: String,
}

/// Oracle `resolveAppConfig(opts)` without fs/env access: `read_file` maps a
/// path to its contents (`Ok(None)` = missing file, `Err(msg)` = an OS read
/// error whose message is embedded in the `ConfigLoadError` verbatim, as the
/// oracle does with `err.message`).
pub fn resolve_app_config(
    config_flag: Option<&str>,
    env_config: Option<&str>,
    state_dir: &str,
    read_file: &dyn Fn(&str) -> Result<Option<String>, String>,
) -> Result<ResolvedAppConfig, ConfigLoadError> {
    let source = resolve_app_config_path(config_flag, env_config, state_dir);
    let contents = read_file(&source).map_err(|e| {
        ConfigLoadError::new(format!("{source}: cannot read config file: {e}"), &source)
    })?;
    let cfg = load_app_config_from_path(&source, contents.as_deref())?;
    Ok(ResolvedAppConfig { cfg, source })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(contents: Option<&str>) -> Result<Value, ConfigLoadError> {
        load_app_config_from_path("/x/sandbox.config.json", contents)
    }

    // ---- cfg-missing-defaults (loader side) ----

    #[test]
    fn missing_file_is_empty_object() {
        let cfg = load(None).unwrap();
        assert_eq!(cfg, Value::Obj(vec![]));
    }

    // ---- cfg-invalid-json ----

    #[test]
    fn invalid_json_names_file_and_position() {
        // docs/rewrite/m0-corpus.md cfg-invalid-json shape: unclosed object
        // with trailing whitespace (V8/Node 24 report position 37 = len).
        let err = load(Some("{ \"egress\": {\"policy\": \"allowlist\" } ")).unwrap_err();
        assert!(err.message().contains("/x/sandbox.config.json: invalid JSON"), "{}", err.message());
        assert!(err.message().contains("position 37"), "{}", err.message());
        assert_eq!(err.file_path(), "/x/sandbox.config.json");
    }

    #[test]
    fn invalid_json_variants() {
        for (raw, pos) in [
            ("{", 1usize),
            ("{\"a\": 1,}", 8),
            ("[1,] x", 3),
            ("\"unterminated", 13),
        ] {
            let err = load(Some(raw)).unwrap_err();
            assert!(err.message().contains(": invalid JSON"), "{raw}: {}", err.message());
            assert!(err.message().contains(&format!("position {pos}")), "{raw}: {}", err.message());
        }
        // Empty input is invalid JSON too.
        assert!(load(Some("")).unwrap_err().message().contains("invalid JSON"));
    }

    #[test]
    fn m05_depth_cap_and_nonfinite_via_loader() {
        // M-05 (REVIEW-2026-12-28): 129 nested objects — the parser caps at
        // MAX_DEPTH (128) and the loader reports the position of the
        // offending (129th) `{` plus the detail text.
        let raw = format!("{}1{}", "{\"a\":".repeat(129), "}".repeat(129));
        let err = load(Some(&raw)).unwrap_err();
        assert!(err.message().contains(": invalid JSON"), "{}", err.message());
        assert!(err.message().contains("position 640"), "{}", err.message());
        assert!(err.message().contains("JSON nesting too deep"), "{}", err.message());
        // 128 deep is fine (top level is an object here).
        let ok = format!("{}1{}", "{\"a\":".repeat(128), "}".repeat(128));
        assert!(load(Some(&ok)).is_ok());
        // Non-finite numbers are rejected with a position too
        // (`1e999` starts at byte 16).
        let err = load(Some("{\"stopGraceMs\": 1e999}")).unwrap_err();
        assert!(err.message().contains("position 16"), "{}", err.message());
        assert!(err.message().contains("Bad number in JSON"), "{}", err.message());
    }

    // ---- cfg-nonobject ----

    #[test]
    fn nonobject_documents_rejected() {
        let cases = [
            ("[]", "array"),
            ("\"hi\"", "string"),
            // JS quirk: typeof null === "object".
            ("null", "object"),
            ("5", "number"),
            ("true", "boolean"),
        ];
        for (raw, got) in cases {
            let err = load(Some(raw)).unwrap_err();
            assert_eq!(
                err.message(),
                format!("/x/sandbox.config.json: config must be a JSON object (got {got})")
            );
        }
    }

    // ---- cfg-egress-nonobject / cfg-forwards-nonarray ----

    #[test]
    fn mangled_blocks_rejected() {
        let err = load(Some(r#"{"egress": "allowlist"}"#)).unwrap_err();
        assert_eq!(err.message(), "/x/sandbox.config.json: \"egress\" must be an object");
        // null egress is also rejected (the loader checks `!== undefined`).
        assert!(load(Some(r#"{"egress":null}"#)).is_err());
        assert!(load(Some(r#"{"egress":[]}"#)).is_err());

        let err = load(Some(r#"{"portForwards": {"2222": 22}}"#)).unwrap_err();
        assert_eq!(err.message(), "/x/sandbox.config.json: \"portForwards\" must be an array");
        assert!(load(Some(r#"{"portForwards": {}}"#)).is_err());
    }

    // ---- valid pass-through + CD-04 unknown-key tolerance ----

    #[test]
    fn valid_configs_pass_through() {
        let raw = r#"{"egress":{"policy":"allowlist","allowHosts":["pypi.org"]},"portForwards":[],"zzUnknown":42}"#;
        let cfg = load(Some(raw)).unwrap();
        assert_eq!(cfg.get("egress").and_then(|e| e.get("policy")).and_then(|p| p.as_str()), Some("allowlist"));
        // Unknown top-level keys are tolerated (CD-04) — the loader keeps
        // them; resolution drops them (defaults.rs).
        assert!(cfg.get("zzUnknown").is_some());
        // Missing optional blocks are fine.
        load(Some("{}")).unwrap();
    }

    // ---- cfg-precedence ----

    #[test]
    fn source_precedence_flag_env_statedir() {
        assert_eq!(
            resolve_app_config_path(Some("/flag/cfg.json"), Some("/env/cfg.json"), "/state"),
            "/flag/cfg.json"
        );
        assert_eq!(
            resolve_app_config_path(None, Some("/env/cfg.json"), "/state"),
            "/env/cfg.json"
        );
        assert_eq!(
            resolve_app_config_path(None, None, "/state"),
            "/state/sandbox.config.json"
        );
        assert_eq!(
            resolve_app_config_path(None, None, "/state/dir/"),
            "/state/dir/sandbox.config.json"
        );
    }

    #[test]
    fn resolve_app_config_end_to_end() {
        // Missing file (ENOENT) → {} with the statedir source.
        let res = resolve_app_config(None, None, "/state", &|_p| Ok(None)).unwrap();
        assert_eq!(res.source, "/state/sandbox.config.json");
        assert_eq!(res.cfg, Value::Obj(vec![]));
        // Flag wins and its contents are loaded.
        let res = resolve_app_config(
            Some("/flag/cfg.json"),
            Some("/env/cfg.json"),
            "/state",
            &|p| Ok(Some(format!("{{\"memMb\": {}}}", if p == "/flag/cfg.json" { 1024 } else { 2048 }))),
        )
        .unwrap();
        assert_eq!(res.source, "/flag/cfg.json");
        assert_eq!(res.cfg.get("memMb").and_then(|v| v.as_f64()), Some(1024.0));
        // Read errors are wrapped with the path + OS message.
        let err = resolve_app_config(None, None, "/state", &|_| {
            Err("EACCES: permission denied".to_string())
        })
        .unwrap_err();
        assert_eq!(
            err.message(),
            "/state/sandbox.config.json: cannot read config file: EACCES: permission denied"
        );
        assert_eq!(err.file_path(), "/state/sandbox.config.json");
    }
}