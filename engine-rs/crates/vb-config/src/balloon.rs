//! `balloon` config block: parsing + fail-closed validation (Rust-only).
//!
//! Contract: `docs/designs/host-memory-overcommit-ballooning.md` §Option B →
//! "Shared contract". The TS oracle does NOT implement this block (oracle-freeze
//! doctrine), so there is no oracle error text to mirror; the wording follows
//! this crate's own fail-closed conventions instead — every message names the
//! full config key path (`balloon.<key>`) and renders the offending value with
//! `JSON.stringify` semantics, like the `egress.<knob>` rejections in
//! [`crate::validate`].
//!
//! Semantics (contract, verbatim):
//!   - absent block → contract defaults (`enabled: true`);
//!   - present but not an object → error (`null` included — a present-but-
//!     mangled block never silently defaults; fail-closed);
//!   - unknown keys inside the block → error (stricter than the top-level
//!     CD-04 tolerance, per the contract: a typo'd key would silently change
//!     controller behavior);
//!   - wrong types → error (`null` is a wrong type, not a `??` default);
//!   - `pollMs`/`stepMb`/`guestReserveMb` must be integers ≥ 1;
//!     `hostLowWatermarkPct` ∈ 1..=100, `hostHighWatermarkPct` ∈ 0..=99, and
//!     low must be strictly greater than high (else error).

use crate::defaults::default_balloon_config;
use crate::error::ConfigError;
use crate::js::{js_is_integer, stringify};
use vb_balloon::BalloonConfig;
use vb_model::json::Value;

/// The seven contract keys, in canonical order. Anything else inside the
/// block is rejected before per-key checks run.
const KNOWN_KEYS: [&str; 7] = [
    "enabled",
    "pollMs",
    "stepMb",
    "hostLowWatermarkPct",
    "hostHighWatermarkPct",
    "guestReserveMb",
    "logAdjustments",
];

/// Largest f64 that casts losslessly into `u64` (values above it are rejected
/// with the same "integer ≥ 1" message — fail-closed, no saturating cast).
const MAX_U64_AS_F64: f64 = u64::MAX as f64;

/// Resolve the `balloon` block of the loaded app config into the
/// [`BalloonConfig`] policy struct consumed by the worker controller.
///
/// This is the integration API named by the design contract — other
/// workstreams call it verbatim; do not rename. Absent block → defaults;
/// any mangled block → [`ConfigError`] naming the offending `balloon.*`
/// key path and the offending value.
pub fn resolve_balloon(cfg: &Value) -> Result<BalloonConfig, ConfigError> {
    let defaults = default_balloon_config();
    let fields: &[(String, Value)] = match cfg.get("balloon") {
        None => return Ok(defaults),
        Some(Value::Obj(fields)) => fields,
        Some(other) => {
            return Err(ConfigError::new(format!(
                "balloon must be an object (got {}).",
                stringify(other)
            )))
        }
    };

    // Unknown keys fail closed (checked in document order before per-key
    // type checks, so a mangled block reports the schema violation first).
    for (key, _) in fields {
        if !KNOWN_KEYS.contains(&key.as_str()) {
            return Err(ConfigError::new(format!(
                "balloon.{key} is not a recognized balloon option: \
                 remove \"balloon.{key}\" from sandbox.config.json."
            )));
        }
    }

    let resolved = BalloonConfig {
        enabled: opt_bool(fields, "enabled", defaults.enabled)?,
        poll_ms: opt_u64(fields, "pollMs", defaults.poll_ms)?,
        step_mb: opt_u64(fields, "stepMb", defaults.step_mb)?,
        host_low_watermark_pct: opt_pct(
            fields,
            "hostLowWatermarkPct",
            1,
            100,
            defaults.host_low_watermark_pct,
        )?,
        host_high_watermark_pct: opt_pct(
            fields,
            "hostHighWatermarkPct",
            0,
            99,
            defaults.host_high_watermark_pct,
        )?,
        guest_reserve_mb: opt_u64(fields, "guestReserveMb", defaults.guest_reserve_mb)?,
        log_adjustments: opt_bool(fields, "logAdjustments", defaults.log_adjustments)?,
    };
    // Cross-field rule from the contract: the hysteresis band is only
    // meaningful with a strict gap (equal watermarks would flap).
    if resolved.host_low_watermark_pct <= resolved.host_high_watermark_pct {
        return Err(ConfigError::new(format!(
            "balloon.hostLowWatermarkPct must be strictly greater than \
             balloon.hostHighWatermarkPct (got low {}, high {}).",
            resolved.host_low_watermark_pct, resolved.host_high_watermark_pct
        )));
    }
    Ok(resolved)
}

/// Fail-closed validation entry point, mirroring how
/// [`crate::validate::validate_network_config`] rejects mangled blocks so the
/// VM refuses to start: resolve the block and discard the value.
pub fn validate_balloon(cfg: &Value) -> Result<(), ConfigError> {
    resolve_balloon(cfg).map(|_| ())
}

/// Last-duplicate-wins lookup, matching `Value::get` / JS `JSON.parse`.
fn get<'a>(fields: &'a [(String, Value)], key: &str) -> Option<&'a Value> {
    fields.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v)
}

fn type_error(key: &str, expected: &str, got: &Value) -> ConfigError {
    ConfigError::new(format!(
        "balloon.{key} must be {expected} (got {}).",
        stringify(got)
    ))
}

fn opt_bool(fields: &[(String, Value)], key: &str, default: bool) -> Result<bool, ConfigError> {
    match get(fields, key) {
        None => Ok(default),
        Some(Value::Bool(b)) => Ok(*b),
        Some(other) => Err(type_error(key, "a boolean", other)),
    }
}

/// Integer ≥ 1 knob (`pollMs` / `stepMb` / `guestReserveMb`).
fn opt_u64(fields: &[(String, Value)], key: &str, default: u64) -> Result<u64, ConfigError> {
    match get(fields, key) {
        None => Ok(default),
        Some(Value::Number(n)) if js_is_integer(*n) && (1.0..=MAX_U64_AS_F64).contains(n) => {
            // Range-checked above: exact integral cast.
            Ok(*n as u64)
        }
        Some(other) => Err(type_error(key, "an integer >= 1", other)),
    }
}

/// Integer percentage knob with an inclusive `[lo, hi]` range.
fn opt_pct(
    fields: &[(String, Value)],
    key: &str,
    lo: u32,
    hi: u32,
    default: u32,
) -> Result<u32, ConfigError> {
    match get(fields, key) {
        None => Ok(default),
        Some(Value::Number(n))
            if js_is_integer(*n) && (f64::from(lo) <= *n && *n <= f64::from(hi)) =>
        {
            // Range-checked above: exact integral cast.
            Ok(*n as u32)
        }
        Some(other) => Err(type_error(key, &format!("an integer {}-{}", lo, hi), other)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::validate::validate_network_config;
    use vb_model::json::parse;

    fn cfg(json: &str) -> Value {
        parse(json).unwrap()
    }

    fn resolved(json: &str) -> BalloonConfig {
        resolve_balloon(&cfg(json)).expect("expected acceptance")
    }

    fn err_of(json: &str) -> String {
        resolve_balloon(&cfg(json))
            .expect_err("expected rejection")
            .message()
            .to_string()
    }

    // ---- absent block → contract defaults ----

    #[test]
    fn absent_block_uses_defaults() {
        let expected = BalloonConfig {
            enabled: true,
            poll_ms: 15_000,
            step_mb: 256,
            host_low_watermark_pct: 25,
            host_high_watermark_pct: 10,
            guest_reserve_mb: 256,
            log_adjustments: true,
        };
        assert_eq!(resolve_balloon(&cfg("{}")).unwrap(), expected);
        // Other top-level keys do not affect resolution.
        assert_eq!(
            resolve_balloon(&cfg(r#"{"memMb": 1024, "zzz": true}"#)).unwrap(),
            expected
        );
    }

    // ---- full contract block parses verbatim ----

    #[test]
    fn full_contract_block_parses() {
        let b = resolved(
            r#"{"balloon": {"enabled": true, "pollMs": 15000, "stepMb": 256,
                            "hostLowWatermarkPct": 25, "hostHighWatermarkPct": 10,
                            "guestReserveMb": 256, "logAdjustments": true}}"#,
        );
        assert_eq!(
            b,
            BalloonConfig {
                enabled: true,
                poll_ms: 15_000,
                step_mb: 256,
                host_low_watermark_pct: 25,
                host_high_watermark_pct: 10,
                guest_reserve_mb: 256,
                log_adjustments: true,
            }
        );
    }

    #[test]
    fn partial_block_merges_with_defaults() {
        let b = resolved(r#"{"balloon": {"enabled": false, "pollMs": 5000}}"#);
        assert!(!b.enabled);
        assert_eq!(b.poll_ms, 5_000);
        // Untouched keys keep the contract defaults.
        assert_eq!(b.step_mb, 256);
        assert_eq!(b.host_low_watermark_pct, 25);
        assert_eq!(b.host_high_watermark_pct, 10);
        assert_eq!(b.guest_reserve_mb, 256);
        assert!(b.log_adjustments);
    }

    #[test]
    fn empty_block_is_defaults() {
        assert_eq!(
            resolved(r#"{"balloon": {}}"#),
            resolve_balloon(&cfg("{}")).unwrap()
        );
    }

    // ---- present but not an object ----

    #[test]
    fn nonobject_block_rejected() {
        for (raw, got) in [
            (r#""x""#, "\"x\""),
            ("5", "5"),
            ("true", "true"),
            ("[]", "[]"),
            // null is present-but-mangled, not a `??` default (fail-closed).
            ("null", "null"),
        ] {
            let msg = err_of(&format!(r#"{{"balloon":{raw}}}"#));
            assert_eq!(
                msg,
                format!("balloon must be an object (got {got})."),
                "{msg}"
            );
        }
    }

    // ---- unknown keys ----

    #[test]
    fn unknown_keys_rejected() {
        let msg = err_of(r#"{"balloon": {"pollIntervalMs": 1000}}"#);
        assert_eq!(
            msg,
            "balloon.pollIntervalMs is not a recognized balloon option: \
             remove \"balloon.pollIntervalMs\" from sandbox.config.json."
        );
        // Even alongside valid keys, and even with a valid value type.
        assert!(err_of(r#"{"balloon": {"enabled": true, "poll_ms": 1000}}"#)
            .contains("balloon.poll_ms is not a recognized balloon option"));
        // Unknown-key errors take precedence over per-key type errors.
        assert!(err_of(r#"{"balloon": {"pollMs": 0, "zzz": 1}}"#).contains("balloon.zzz"));
    }

    // ---- wrong types ----

    #[test]
    fn wrong_types_rejected() {
        for bad in ["\"yes\"", "1", "null", "[]", "{}"] {
            let msg = err_of(&format!(r#"{{"balloon": {{"enabled": {bad}}}}}"#));
            assert_eq!(
                msg,
                format!("balloon.enabled must be a boolean (got {bad})."),
                "{msg}"
            );
        }
        // logAdjustments uses the same boolean contract.
        assert!(err_of(r#"{"balloon": {"logAdjustments": "on"}}"#)
            .starts_with("balloon.logAdjustments must be a boolean (got \"on\")"));
        // Integers: strings, floats, zero, negatives, null, booleans, objects.
        for key in ["pollMs", "stepMb", "guestReserveMb"] {
            for bad in ["\"15000\"", "1500.5", "0", "-1", "null", "true", "{}", "[]"] {
                let msg = err_of(&format!(r#"{{"balloon": {{"{key}": {bad}}}}}"#));
                assert!(
                    msg.starts_with(&format!("balloon.{key} must be an integer >= 1 (got ")),
                    "{key}={bad}: {msg}"
                );
            }
        }
        // Percentages: wrong type or out of range.
        for key in ["hostLowWatermarkPct", "hostHighWatermarkPct"] {
            for bad in ["\"25\"", "25.5", "null", "true", "{}"] {
                let msg = err_of(&format!(r#"{{"balloon": {{"{key}": {bad}}}}}"#));
                assert!(
                    msg.starts_with(&format!("balloon.{key} must be an integer ")),
                    "{key}={bad}: {msg}"
                );
            }
        }
    }

    // ---- numeric ranges ----

    #[test]
    fn integer_knob_lower_bound_is_one() {
        for key in ["pollMs", "stepMb", "guestReserveMb"] {
            let b = resolved(&format!(r#"{{"balloon": {{"{key}": 1}}}}"#));
            let v = match key {
                "pollMs" => b.poll_ms,
                "stepMb" => b.step_mb,
                _ => b.guest_reserve_mb,
            };
            assert_eq!(v, 1);
            assert!(err_of(&format!(r#"{{"balloon": {{"{key}": 0}}}}"#)).contains(">= 1"));
        }
    }

    #[test]
    fn watermark_ranges_are_enforced() {
        // hostLowWatermarkPct ∈ 1..=100 (with a strictly greater-than-high
        // companion, so pair the boundary values with a valid high).
        assert_eq!(
            resolved(r#"{"balloon": {"hostLowWatermarkPct": 100, "hostHighWatermarkPct": 0}}"#)
                .host_low_watermark_pct,
            100
        );
        assert_eq!(
            resolved(r#"{"balloon": {"hostLowWatermarkPct": 2, "hostHighWatermarkPct": 1}}"#)
                .host_low_watermark_pct,
            2
        );
        assert!(err_of(r#"{"balloon": {"hostLowWatermarkPct": 0}}"#)
            .starts_with("balloon.hostLowWatermarkPct must be an integer 1-100 (got 0)."));
        assert!(err_of(r#"{"balloon": {"hostLowWatermarkPct": 101}}"#)
            .starts_with("balloon.hostLowWatermarkPct must be an integer 1-100 (got 101)."));
        // hostHighWatermarkPct ∈ 0..=99.
        assert_eq!(
            resolved(r#"{"balloon": {"hostHighWatermarkPct": 0}}"#).host_high_watermark_pct,
            0
        );
        assert_eq!(
            resolved(r#"{"balloon": {"hostLowWatermarkPct": 100, "hostHighWatermarkPct": 99}}"#)
                .host_high_watermark_pct,
            99
        );
        assert!(err_of(r#"{"balloon": {"hostHighWatermarkPct": 100}}"#)
            .starts_with("balloon.hostHighWatermarkPct must be an integer 0-99 (got 100)."));
        assert!(err_of(r#"{"balloon": {"hostHighWatermarkPct": -1}}"#)
            .starts_with("balloon.hostHighWatermarkPct must be an integer 0-99 (got -1)."));
    }

    #[test]
    fn low_must_strictly_exceed_high() {
        // Equal watermarks are rejected (strict gap required).
        let msg = err_of(r#"{"balloon": {"hostLowWatermarkPct": 10, "hostHighWatermarkPct": 10}}"#);
        assert_eq!(
            msg,
            "balloon.hostLowWatermarkPct must be strictly greater than \
             balloon.hostHighWatermarkPct (got low 10, high 10)."
        );
        // Inverted band is rejected too.
        assert!(
            err_of(r#"{"balloon": {"hostLowWatermarkPct": 5, "hostHighWatermarkPct": 20}}"#)
                .contains("(got low 5, high 20).")
        );
        // The check also covers defaults crossed by an explicit override:
        // default low is 25, so raising high to 25 or above fails.
        assert!(err_of(r#"{"balloon": {"hostHighWatermarkPct": 25}}"#).contains("strictly greater"));
        // Minimal legal gap.
        let b = resolved(r#"{"balloon": {"hostLowWatermarkPct": 1, "hostHighWatermarkPct": 0}}"#);
        assert_eq!(
            (b.host_low_watermark_pct, b.host_high_watermark_pct),
            (1, 0)
        );
    }

    // ---- wiring into the fail-closed validation entry point ----

    #[test]
    fn validate_network_config_refuses_mangled_balloon_block() {
        // A bad balloon block refuses VM start through the same entry point
        // as every other rejected knob.
        for bad in [
            r#"{"balloon": "on"}"#,
            r#"{"balloon": {"zzz": 1}}"#,
            r#"{"balloon": {"pollMs": 0}}"#,
            r#"{"balloon": {"hostLowWatermarkPct": 10, "hostHighWatermarkPct": 10}}"#,
        ] {
            let err = validate_network_config(&cfg(bad)).expect_err("expected rejection");
            assert!(
                err.message().starts_with("balloon"),
                "{bad}: {}",
                err.message()
            );
        }
        // Valid and absent blocks pass.
        validate_network_config(&cfg("{}")).unwrap();
        validate_network_config(&cfg(r#"{"balloon": {"enabled": false}}"#)).unwrap();
        validate_network_config(&cfg(
            r#"{"balloon": {"enabled": true, "pollMs": 15000, "stepMb": 256,
                                 "hostLowWatermarkPct": 25, "hostHighWatermarkPct": 10,
                                 "guestReserveMb": 256, "logAdjustments": true}}"#,
        ))
        .unwrap();
    }

    #[test]
    fn validate_balloon_matches_resolve() {
        assert!(validate_balloon(&cfg(r#"{"balloon": {"pollMs": 0}}"#)).is_err());
        assert!(validate_balloon(&cfg(r#"{"balloon": {"pollMs": 100}}"#)).is_ok());
    }
}
