//! Host-config default resolution (oracle: `resolveHostConfig` /
//! `resolveStopGraceMs`, `sandbox/src/core/spec.ts:133-165`).
//!
//! Pure string→value mapping: the loaded app config in, the effective
//! [`HOST_CONFIG_VERSION`] HostConfig out. No I/O, no VM involvement.
//!
//! Faithfulness notes:
//!   - `??` (nullish coalescing) semantics: missing OR `null` → default;
//!     any other value passes through VERBATIM — the oracle does not type-
//!     check `memMb`/`smp`/`balloonFloorMb` here, so e.g. a string
//!     `memMb` survives resolution (fail-closed validation lives in
//!     `validate` / the QEMU-args layer, not here).
//!   - `accel: cfg.accel` — a missing key stays missing (the oracle's
//!     `JSON.stringify` drops `undefined`-valued keys); a present value,
//!     including `null`, is carried through.
//!   - CD-05: unknown top-level fields are OMITTED from the resolved output,
//!     but the entire `egress` object is retained verbatim — nested unknown
//!     fields ride along and change the config-generation hash.

use crate::error::ConfigError;
use crate::js::stringify;
use vb_balloon::BalloonConfig;
use vb_model::json::Value;

/// HostConfig schema version (oracle: `HOST_CONFIG_VERSION`).
pub const HOST_CONFIG_VERSION: i32 = 1;
/// Balloon floor default (design decision C18; oracle:
/// `DEFAULT_BALLOON_FLOOR_MB`).
pub const DEFAULT_BALLOON_FLOOR_MB: f64 = 512.0;
/// Default outer stop grace (design item 21; oracle:
/// `DEFAULT_STOP_GRACE_MS`).
pub const DEFAULT_STOP_GRACE_MS: u64 = 120_000;
/// Default guest memory (oracle: `cfg.memMb ?? 4096`).
pub const DEFAULT_MEM_MB: f64 = 4096.0;
/// Default guest vCPUs (oracle: `cfg.smp ?? 2`).
pub const DEFAULT_SMP: f64 = 2.0;

/// Contract defaults for the `balloon` controller block
/// (`docs/designs/host-memory-overcommit-ballooning.md` §Option B → "Shared
/// contract"). Rust-only feature — the TS oracle has no counterpart, so this
/// is the single source of the "Defaults as shown" values (default-ON per
/// product decision).
pub fn default_balloon_config() -> BalloonConfig {
    BalloonConfig {
        enabled: true,
        poll_ms: 15_000,
        step_mb: 256,
        host_low_watermark_pct: 25,
        host_high_watermark_pct: 10,
        guest_reserve_mb: 256,
        log_adjustments: true,
    }
}

/// Oracle `resolveStopGraceMs(cfg)`: fail-closed knob resolution — must be
/// an integer in 1000–600000 ms, or the error is thrown (a nonsensical value
/// is a config error, not a silent default).
pub fn resolve_stop_grace_ms(cfg: &Value) -> Result<u64, ConfigError> {
    let v = match cfg.get("stopGraceMs") {
        None => return Ok(DEFAULT_STOP_GRACE_MS),
        Some(v) => v,
    };
    // typeof v !== "number" || !Number.isInteger(v) || v < 1000 || v > 600000
    let n = match v {
        Value::Number(n) if n.is_finite() && n.fract() == 0.0 && (1_000.0..=600_000.0).contains(n) => *n,
        _ => {
            return Err(ConfigError::new(format!(
                "stopGraceMs must be an integer between 1000 and 600000 (ms), got {}",
                stringify(v)
            )))
        }
    };
    // Range-checked above: safe integral cast.
    Ok(n as u64)
}

/// Oracle `resolveHostConfig(cfg)`: map the loaded app config to the
/// effective HostConfig. Key order is the oracle's construction order
/// (config-generation hashing relies on a stable serialization).
pub fn resolve_host_config(cfg: &Value) -> Result<Value, ConfigError> {
    let mut fields: Vec<(String, Value)> = Vec::with_capacity(7);
    fields.push((
        "schemaVersion".to_string(),
        Value::Number(f64::from(HOST_CONFIG_VERSION)),
    ));
    // `accel: cfg.accel` — missing stays missing (JSON.stringify drops
    // `undefined`); anything present, including null, is carried through.
    if let Some(v) = cfg.get("accel") {
        fields.push(("accel".to_string(), v.clone()));
    }
    fields.push((
        "defaultMemMb".to_string(),
        nullish_or(cfg.get("memMb"), Value::Number(DEFAULT_MEM_MB)),
    ));
    fields.push((
        "defaultSmp".to_string(),
        nullish_or(cfg.get("smp"), Value::Number(DEFAULT_SMP)),
    ));
    fields.push((
        "stopGraceMs".to_string(),
        Value::Number(resolve_stop_grace_ms(cfg)? as f64),
    ));
    fields.push((
        "balloonFloorMb".to_string(),
        nullish_or(cfg.get("balloonFloorMb"), Value::Number(DEFAULT_BALLOON_FLOOR_MB)),
    ));
    // CD-05: the entire egress object is retained verbatim.
    fields.push((
        "egress".to_string(),
        nullish_or(cfg.get("egress"), Value::Obj(vec![])),
    ));
    Ok(Value::Obj(fields))
}

/// JS `x ?? default`: `None` or `Value::Null` → `default`, else clone.
fn nullish_or(v: Option<&Value>, default: Value) -> Value {
    match v {
        Some(v) if !matches!(v, Value::Null) => v.clone(),
        _ => default,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vb_model::json::parse;

    #[test]
    fn defaults_from_empty_config() {
        let cfg = parse("{}").unwrap();
        let host = resolve_host_config(&cfg).unwrap();
        assert_eq!(
            stringify(&host),
            "{\"schemaVersion\":1,\"defaultMemMb\":4096,\"defaultSmp\":2,\"stopGraceMs\":120000,\"balloonFloorMb\":512,\"egress\":{}}"
        );
        // accel absent → key omitted (JSON.stringify drops undefined).
        assert!(host.get("accel").is_none());
    }

    #[test]
    fn overrides_and_nullish_semantics() {
        let cfg = parse(
            r#"{
                "accel": "tcg",
                "memMb": 8192,
                "smp": 4,
                "balloonFloorMb": null,
                "stopGraceMs": 30000,
                "egress": { "policy": "allowlist", "allowHosts": ["pypi.org"], "zzNested": true }
            }"#,
        )
        .unwrap();
        let host = resolve_host_config(&cfg).unwrap();
        assert_eq!(host.get("accel").and_then(|v| v.as_str()), Some("tcg"));
        assert_eq!(host.get("defaultMemMb").and_then(|v| v.as_f64()), Some(8192.0));
        assert_eq!(host.get("defaultSmp").and_then(|v| v.as_f64()), Some(4.0));
        // balloonFloorMb null → `??` default.
        assert_eq!(host.get("balloonFloorMb").and_then(|v| v.as_f64()), Some(512.0));
        assert_eq!(host.get("stopGraceMs").and_then(|v| v.as_f64()), Some(30000.0));
        // CD-05: egress retained verbatim, nested unknown fields included.
        let egress = host.get("egress").unwrap();
        assert_eq!(egress.get("policy").and_then(|v| v.as_str()), Some("allowlist"));
        assert!(egress.get("zzNested").is_some());
    }

    #[test]
    fn cd05_unknown_top_level_keys_omitted() {
        let cfg = parse(r#"{"zzz": 123, "guest": "x86_64", "memMb": 1024}"#).unwrap();
        let host = resolve_host_config(&cfg).unwrap();
        assert!(host.get("zzz").is_none());
        assert!(host.get("guest").is_none());
        assert_eq!(
            stringify(&host),
            "{\"schemaVersion\":1,\"defaultMemMb\":1024,\"defaultSmp\":2,\"stopGraceMs\":120000,\"balloonFloorMb\":512,\"egress\":{}}"
        );
    }

    #[test]
    fn stop_grace_ms_boundaries() {
        for ok in ["1000", "600000", "120000", "30000"] {
            let cfg = parse(&format!(r#"{{"stopGraceMs":{ok}}}"#)).unwrap();
            assert_eq!(resolve_stop_grace_ms(&cfg).unwrap(), ok.parse::<u64>().unwrap());
        }
        assert_eq!(
            resolve_stop_grace_ms(&parse("{}").unwrap()).unwrap(),
            DEFAULT_STOP_GRACE_MS
        );
        // Rejected: out of range, non-integer, wrong type.
        for bad in [
            "0", "999", "600001", "1500.5", "-1", "\"x\"", "null", "true", "{}", "[]",
        ] {
            let cfg = parse(&format!(r#"{{"stopGraceMs":{bad}}}"#)).unwrap();
            let err = resolve_stop_grace_ms(&cfg).unwrap_err();
            assert!(
                err.message()
                    .starts_with("stopGraceMs must be an integer between 1000 and 600000 (ms), got "),
                "{bad}: {}",
                err.message()
            );
        }
        // M-05 (REVIEW-2026-12-28): non-finite literals like 1e400 are
        // rejected at PARSE time now (Rust's f64 parse saturates them to
        // ±Infinity), so the loader fails before resolution ever sees them.
        assert!(parse(r#"{"stopGraceMs":1e400}"#).is_err());
        // JSON.stringify rendering in the message (exact oracle text).
        let cfg = parse(r#"{"stopGraceMs":"x"}"#).unwrap();
        assert!(resolve_stop_grace_ms(&cfg).unwrap_err().message().ends_with("got \"x\""));
        let cfg = parse(r#"{"stopGraceMs":null}"#).unwrap();
        assert!(resolve_stop_grace_ms(&cfg).unwrap_err().message().ends_with("got null"));
    }

    #[test]
    fn accel_null_is_carried_through() {
        // `accel: cfg.accel` — null is a present value (not undefined), so
        // the key survives resolution.
        let cfg = parse(r#"{"accel": null}"#).unwrap();
        let host = resolve_host_config(&cfg).unwrap();
        assert_eq!(host.get("accel"), Some(&Value::Null));
    }

    #[test]
    fn non_numeric_mem_mb_passes_through_verbatim() {
        // The oracle does not type-check here; the value survives resolution
        // (fail-closed typing lives in a later layer).
        let cfg = parse(r#"{"memMb": "123", "smp": true}"#).unwrap();
        let host = resolve_host_config(&cfg).unwrap();
        assert_eq!(host.get("defaultMemMb").and_then(|v| v.as_str()), Some("123"));
        assert_eq!(host.get("defaultSmp"), Some(&Value::Bool(true)));
    }
}