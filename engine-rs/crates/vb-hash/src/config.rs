//! Config-generation boundary: `resolveHostConfig` + `configGenerationOf`
//! (`sandbox/src/core/spec.ts:155-189`), the 12-hex `configGeneration` digest.
//!
//! The hash input is the compact serialization of the **resolved** `HostConfig`
//! (unknown top-level fields are dropped by construction — HASH-C2 — while the
//! whole `egress` subtree is retained — HASH-C3); there is **no domain
//! separator** (`docs/rewrite/hash-boundary.md` §2.1).

use crate::parse::parse;
use crate::serialize::stable_stringify;
use crate::value::Value;

/// `HOST_CONFIG_VERSION` (`spec.ts:25`).
pub const HOST_CONFIG_VERSION: i32 = 1;
/// `DEFAULT_BALLOON_FLOOR_MB` (`spec.ts:29`).
pub const DEFAULT_BALLOON_FLOOR_MB: f64 = 512.0;
/// `DEFAULT_STOP_GRACE_MS` (`spec.ts:35`).
pub const DEFAULT_STOP_GRACE_MS: f64 = 120_000.0;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError {
    pub message: String,
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for ConfigError {}

/// The first 12 lowercase hex chars of SHA-256 of the stable serialization.
pub const CONFIG_GENERATION_HEX_LEN: usize = 12;

/// `resolveHostConfig(raw)` → `HostConfig` as a `Value`.
///
/// Mirrors `spec.ts:155-165`:
/// - fixed `schemaVersion: 1`;
/// - `accel` passthrough (absent/`undefined` input leaves the member
///   `undefined`, which the serializer omits);
/// - `defaultMemMb`/`defaultSmp`/`balloonFloorMb` with `??` defaults;
/// - `stopGraceMs` resolved via `resolveStopGraceMs` (fail-closed);
/// - `egress` retained wholesale (`cfg.egress ?? {}`).
pub fn resolve_host_config(raw: &Value) -> Result<Value, ConfigError> {
    let raw_obj = match raw {
        Value::Object(_) => raw,
        _ => {
            return Err(ConfigError {
                message: "host config must be an object".to_string(),
            })
        }
    };

    // JS `??` semantics: the value is used unless it is null or undefined.
    let raw_or = |key: &str| -> Option<&Value> {
        match raw_obj.get(key) {
            Some(Value::Null | Value::Undefined) => None,
            other => other,
        }
    };
    // `cfg.<key> ?? <default>` — pass the member through untouched (a
    // non-number survives, exactly like resolveHostConfig does in TS).
    let mem_or = |key: &str, dflt: Value| -> Value {
        match raw_or(key) {
            Some(v) => v.clone(),
            None => dflt,
        }
    };

    let accel = match raw_obj.get("accel") {
        // `accel: cfg.accel` (no `??`): null is retained, absent/undefined
        // leaves an `undefined` member the serializer omits.
        Some(v) if !v.is_undefined() => Some(v.clone()),
        _ => None,
    };

    // `egress: cfg.egress ?? {}` — null/undefined both fall through to {}.
    let egress = match raw_or("egress") {
        Some(v) => v.clone(),
        None => Value::Object(Vec::new()),
    };

    let stop_grace_ms = match raw_obj.get("stopGraceMs") {
        Some(v) if !matches!(v, Value::Null | Value::Undefined) => resolve_stop_grace_ms_value(v)?,
        _ => DEFAULT_STOP_GRACE_MS,
    };

    let mut members: Vec<(crate::jsstr::JsStr, Value)> = Vec::with_capacity(7);
    let obj = |k: &str, v: Value| (crate::jsstr::JsStr::from_utf8(k), v);

    members.push(obj(
        "schemaVersion",
        Value::Number(HOST_CONFIG_VERSION as f64),
    ));
    match accel {
        Some(v) => members.push(obj("accel", v)),
        None => members.push(obj("accel", Value::Undefined)),
    }
    members.push(obj("defaultMemMb", mem_or("memMb", Value::Number(4096.0))));
    members.push(obj("defaultSmp", mem_or("smp", Value::Number(2.0))));
    members.push(obj("stopGraceMs", Value::Number(stop_grace_ms)));
    members.push(obj(
        "balloonFloorMb",
        mem_or("balloonFloorMb", Value::Number(DEFAULT_BALLOON_FLOOR_MB)),
    ));
    members.push(obj("egress", egress));

    Ok(Value::Object(members))
}

/// `resolveStopGraceMs` (`spec.ts:133-142`): integer in 1000..=600000 or error.
pub fn resolve_stop_grace_ms(v: f64) -> Result<f64, ConfigError> {
    if v.fract() == 0.0 && (1000.0..=600_000.0).contains(&v) {
        Ok(v)
    } else {
        Err(ConfigError {
            message: format!(
                "stopGraceMs must be an integer between 1000 and 600000 (ms), got {}",
                v
            ),
        })
    }
}

fn resolve_stop_grace_ms_value(v: &Value) -> Result<f64, ConfigError> {
    match v {
        // TS: `typeof v !== "number" || !Number.isInteger(v) || ...` throws,
        // rendering the offending value with JSON.stringify(v).
        Value::Number(n) => resolve_stop_grace_ms(*n),
        other => Err(ConfigError {
            message: format!(
                "stopGraceMs must be an integer between 1000 and 600000 (ms), got {}",
                crate::serialize::stable_stringify(other)
            ),
        }),
    }
}

/// `configGenerationOf(host)`: SHA-256 of the stable serialization, first 12
/// hex chars (`spec.ts:175-189`).
///
/// `host` is the **resolved** `HostConfig` value (use `resolve_host_config`
/// for raw configs).
pub fn config_generation_of(host: &Value) -> String {
    let serialized = stable_stringify(host);
    let digest = crate::sha256_hex(serialized.as_bytes());
    digest[..CONFIG_GENERATION_HEX_LEN].to_string()
}

/// The stable serialization bytes of a resolved host config (the exact hash
/// input). Exposed for golden comparison against captured `serializedUtf8`.
pub fn config_generation_serialized(host: &Value) -> String {
    stable_stringify(host)
}

/// Convenience: raw config JSON text → 12-hex digest, end to end.
pub fn config_generation_of_json(raw_json: &str) -> Result<String, ConfigError> {
    let raw = parse(raw_json).map_err(|e| ConfigError { message: e.message })?;
    let host = resolve_host_config(&raw)?;
    Ok(config_generation_of(&host))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host_from(raw: &str) -> Value {
        resolve_host_config(&parse(raw).unwrap()).unwrap()
    }

    #[test]
    fn c1_reordered_keys_same_digest() {
        let a = host_from(
            r#"{"memMb":4096,"egress":{"policy":"allowlist","allowHosts":["a.com","b.com"],"vendor":{"color":"blue","size":3}}}"#,
        );
        let b = host_from(
            r#"{"memMb":4096,"egress":{"vendor":{"color":"blue","size":3},"allowHosts":["a.com","b.com"],"policy":"allowlist"}}"#,
        );
        assert_eq!(config_generation_of(&a), config_generation_of(&b));
        assert_eq!(config_generation_of(&a), "c355ee0477e4");
        assert_eq!(
            config_generation_serialized(&a),
            r#"{"balloonFloorMb":512,"defaultMemMb":4096,"defaultSmp":2,"egress":{"allowHosts":["a.com","b.com"],"policy":"allowlist","vendor":{"color":"blue","size":3}},"schemaVersion":1,"stopGraceMs":120000}"#
        );
    }

    #[test]
    fn c2_unknown_top_level_omitted() {
        let a = host_from(r#"{"egress":{"policy":"denylist","denyHosts":["bad.example"]}}"#);
        let b =
            host_from(r#"{"zzz":123,"egress":{"policy":"denylist","denyHosts":["bad.example"]}}"#);
        assert_eq!(config_generation_of(&a), config_generation_of(&b));
        assert_eq!(config_generation_of(&a), "ef973eed6ecb");
    }

    #[test]
    fn c3_egress_extension_changes_digest() {
        let base = host_from(r#"{"egress":{"policy":"allowlist","allowHosts":["pypi.org"]}}"#);
        let ext = host_from(
            r#"{"egress":{"policy":"allowlist","allowHosts":["pypi.org"],"vendorTunable":true}}"#,
        );
        assert_eq!(config_generation_of(&base), "668a76f6d96a");
        assert_eq!(config_generation_of(&ext), "b112d76f4a04");
        assert!(config_generation_of(&base) != config_generation_of(&ext));
    }

    #[test]
    fn null_egress_falls_back_to_empty_object() {
        // `egress: cfg.egress ?? {}` — null (like undefined) yields {}.
        let base = host_from(r#"{"memMb":4096}"#);
        let null_egress = host_from(r#"{"memMb":4096,"egress":null}"#);
        assert_eq!(
            config_generation_of(&base),
            config_generation_of(&null_egress)
        );
        assert!(config_generation_serialized(&null_egress).contains("\"egress\":{}"));
    }

    #[test]
    fn mem_mb_null_uses_default_and_non_number_passes_through() {
        // `cfg.memMb ?? 4096`: null -> default; a string passes through (TS
        // resolveHostConfig does not type-check memMb).
        let a = host_from(r#"{"memMb":null}"#);
        assert!(config_generation_serialized(&a).contains("\"defaultMemMb\":4096"));
        let b = host_from(r#"{"memMb":"x"}"#);
        assert!(config_generation_serialized(&b).contains("\"defaultMemMb\":\"x\""));
    }

    #[test]
    fn bad_stop_grace_ms_errors_like_ts() {
        let raw = parse(r#"{"stopGraceMs":500}"#).unwrap();
        let e = resolve_host_config(&raw).unwrap_err();
        assert!(e
            .message
            .contains("stopGraceMs must be an integer between 1000 and 600000 (ms)"));
        assert!(e.message.ends_with("500"));
        let raw2 = parse(r#"{"stopGraceMs":"x"}"#).unwrap();
        let e2 = resolve_host_config(&raw2).unwrap_err();
        assert!(
            e2.message.ends_with("got \"x\""),
            "JSON.stringify render: {}",
            e2.message
        );
    }
}
