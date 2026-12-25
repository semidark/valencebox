//! Fail-closed network config validation (oracle:
//! `validateNetworkConfig`, `sandbox/src/config.ts:532-586`).
//!
//! Runs on the loaded config before the VM starts. Strict-only (design P1
//! item 11): the dropped knobs (`egress.listenPort`, `egress.listenHost`,
//! `egress.enforce`, `balloonMinMb`) are rejected with actionable
//! removal/rename messages, and UDP port forwards are always a config error
//! (strict mode has no UDP path). Upstream chaining knobs are parsed eagerly
//! so a bad URL/entry fails at config load, not on first request.
//!
//! Note (CD-04): the oracle does NOT blanket-reject unknown keys — accepted
//! inputs are preserved; only the specific removed knobs and malformed
//! fields below are rejected.

use crate::error::ConfigError;
use crate::js::{js_is_integer, stringify_opt, to_display_string};
use crate::upstream::{parse_upstream_no_proxy, parse_upstream_proxy};
use vb_model::json::Value;

/// Oracle `validateNetworkConfig(cfg)`: throws when the configuration cannot
/// be honored — the VM refuses to start. Check order matches the oracle:
/// dropped knobs → balloonMinMb → balloon block (Rust-only addition, no
/// oracle counterpart) → portForwards → upstreamProxy →
/// upstreamNoProxy (an earlier failure masks later ones).
pub fn validate_network_config(cfg: &Value) -> Result<(), ConfigError> {
    // `cfg.egress ?? {}` — absent/null egress is the empty object. A
    // non-object egress has no readable properties in JS (and the loader
    // rejects it before validation anyway), so only real objects are
    // inspected.
    let egress = match cfg.get("egress") {
        Some(v @ Value::Obj(_)) => Some(v),
        _ => None,
    };

    // 1. Dropped knobs (strict containment is the only mode).
    if let Some(egress) = egress {
        for dropped in ["listenPort", "listenHost", "enforce"] {
            if egress.get(dropped).is_some() {
                return Err(ConfigError::new(format!(
                    "egress.{dropped} is no longer supported: strict network containment is the only mode \
                     (the proxy binds 127.0.0.1 and all guest egress rides the mux tunnel). \
                     Remove \"egress.{dropped}\" from sandbox.config.json."
                )));
            }
        }
    }

    // 2. balloonMinMb rename.
    if cfg.get("balloonMinMb").is_some() {
        return Err(ConfigError::new(format!(
            "balloonMinMb was renamed to balloonFloorMb (default 512). \
             Replace \"balloonMinMb\": {} with \"balloonFloorMb\" in sandbox.config.json.",
            stringify_opt(cfg.get("balloonMinMb"))
        )));
    }

    // 2b. `balloon` controller block (Rust-only, design Option B): a
    // mangled block must refuse VM start through this same fail-closed
    // entry point, exactly like the checks above.
    crate::balloon::validate_balloon(cfg)?;

    // 3. Port forwards. (`cfg.portForwards ?? []`; the loader already
    // rejects a non-array, so only a real array is iterated here.)
    if let Some(Value::Arr(fwds)) = cfg.get("portForwards") {
        for fwd in fwds {
            validate_forward(fwd)?;
        }
    }

    // 4./5. Upstream chaining, parsed eagerly so a bad URL/entry fails at
    // config load, not on first request.
    if let Some(egress) = egress {
        if let Some(v) = egress.get("upstreamProxy") {
            // The oracle's `new URL(x)` coerces non-strings via ToString.
            let s = match v {
                Value::Str(s) => s.clone(),
                other => to_display_string(other),
            };
            parse_upstream_proxy(&s)?;
        }
        if let Some(v) = egress.get("upstreamNoProxy") {
            parse_upstream_no_proxy(v)?;
        }
    }

    Ok(())
}

/// Fail-closed shape checks on one port-forward rule (item 28: the socket
/// name is the forward's identity, so it must be a safe file-name component).
///
/// JS property access on a primitive yields `undefined`, so a non-object
/// forward fails the guestPort check with `(got undefined)`; a `null`
/// forward would throw a `TypeError` in JS — here it fails closed with the
/// same guestPort error (documented divergence).
fn validate_forward(fwd: &Value) -> Result<(), ConfigError> {
    let get = |key: &str| -> Option<&Value> {
        match fwd {
            Value::Obj(_) => fwd.get(key),
            _ => None,
        }
    };

    // `(fwd.protocol ?? "tcp") !== "tcp"` — any non-"tcp" protocol (the
    // only realistic one is "udp") is rejected.
    if let Some(protocol) = get("protocol").filter(|v| !matches!(v, Value::Null)) {
        if !matches!(protocol, Value::Str(s) if s == "tcp") {
            let guest = get("guestPort")
                .map(to_display_string)
                .unwrap_or_else(|| "undefined".to_string());
            let host_part = get("hostPort")
                .map(|hp| format!(", hostPort {}", to_display_string(hp)))
                .unwrap_or_default();
            return Err(ConfigError::new(format!(
                "protocol: \"udp\" port forwards are not supported: strict network containment has no UDP path \
                 (guestPort {guest}{host_part}). Remove the rule."
            )));
        }
    }

    match get("guestPort") {
        None => {
            return Err(ConfigError::new(
                "portForwards: guestPort must be an integer 1-65535 (got undefined).".to_string(),
            ))
        }
        Some(v) => {
            let ok = matches!(v, Value::Number(n) if js_is_integer(*n) && (1.0..=65535.0).contains(n));
            if !ok {
                return Err(ConfigError::new(format!(
                    "portForwards: guestPort must be an integer 1-65535 (got {}).",
                    stringify_opt(Some(v))
                )));
            }
        }
    }

    if let Some(v) = get("hostPort") {
        let ok = matches!(v, Value::Number(n) if js_is_integer(*n) && (1.0..=65535.0).contains(n));
        if !ok {
            return Err(ConfigError::new(format!(
                "portForwards: hostPort must be an integer 1-65535 when present (got {}).",
                stringify_opt(Some(v))
            )));
        }
    }

    if let Some(v) = get("name") {
        // Regex `.test` coerces via ToString.
        if !forward_name_ok(&to_display_string(v)) {
            return Err(ConfigError::new(format!(
                "portForwards: name must match ^[a-z0-9-]{{1,64}}$ (got {}); \
                 it names the forward's Unix socket in the VM runtime dir.",
                stringify_opt(Some(v))
            )));
        }
    }

    Ok(())
}

/// The oracle's forward-name regex `^[a-z0-9-]{1,64}$` applied to a
/// ToString-coerced name.
fn forward_name_ok(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

#[cfg(test)]
mod tests {
    use super::*;
    use vb_model::json::parse;

    fn cfg(json: &str) -> Value {
        parse(json).unwrap()
    }

    fn err_of(json: &str) -> String {
        validate_network_config(&cfg(json))
            .expect_err("expected rejection")
            .message()
            .to_string()
    }

    // ---- empty / valid configs ----

    #[test]
    fn empty_and_valid_configs_pass() {
        validate_network_config(&cfg("{}")).unwrap();
        validate_network_config(&cfg(r#"{"egress":{}}"#)).unwrap();
        // egress: null → `?? {}` (loader rejects it earlier; validate is
        // tolerant the same way the oracle is).
        validate_network_config(&cfg(r#"{"egress":null}"#)).unwrap();
        validate_network_config(&cfg(r#"{"portForwards":[]}"#)).unwrap();
        validate_network_config(
            &cfg(r#"{"portForwards":[{"hostPort":2222,"guestPort":22,"name":"ssh","label":"SSH debug access"}]}"#),
        )
        .unwrap();
        // Unknown keys are tolerated (CD-04).
        validate_network_config(&cfg(r#"{"zzz":123,"guest":"x86_64"}"#)).unwrap();
        // protocol "tcp" explicit is fine; missing protocol defaults to tcp.
        validate_network_config(&cfg(r#"{"portForwards":[{"guestPort":22,"protocol":"tcp"}]}"#)).unwrap();
    }

    // ---- cfg-dropped-egress-knob ----

    #[test]
    fn dropped_egress_knobs_rejected_with_exact_text() {
        let msg = err_of(r#"{"egress":{"listenPort":8888}}"#);
        assert_eq!(
            msg,
            "egress.listenPort is no longer supported: strict network containment is the only mode \
             (the proxy binds 127.0.0.1 and all guest egress rides the mux tunnel). \
             Remove \"egress.listenPort\" from sandbox.config.json."
        );
        for key in ["listenHost", "enforce"] {
            let msg = err_of(&format!(r#"{{"egress":{{"{key}":true}}}}"#));
            assert!(msg.contains(&format!("egress.{key} is no longer supported")), "{msg}");
            assert!(msg.contains(&format!("Remove \"egress.{key}\"")), "{msg}");
        }
        // A null value still counts as present (`!== undefined`).
        assert!(err_of(r#"{"egress":{"enforce":null}}"#).contains("egress.enforce"));
    }

    // ---- cfg-balloon-rename ----

    #[test]
    fn balloon_rename_message() {
        let msg = err_of(r#"{"balloonMinMb":2048}"#);
        assert_eq!(
            msg,
            "balloonMinMb was renamed to balloonFloorMb (default 512). \
             Replace \"balloonMinMb\": 2048 with \"balloonFloorMb\" in sandbox.config.json."
        );
        assert!(err_of(r#"{"balloonMinMb":"x"}"#).contains("\"balloonMinMb\": \"x\""));
        // The NEW key is accepted.
        validate_network_config(&cfg(r#"{"balloonFloorMb":1024}"#)).unwrap();
    }

    // ---- cfg-udp-forward-reject ----

    #[test]
    fn udp_forward_rejected() {
        let msg = err_of(r#"{"portForwards":[{"hostPort":5353,"guestPort":53,"protocol":"udp"}]}"#);
        assert_eq!(
            msg,
            "protocol: \"udp\" port forwards are not supported: strict network containment has no UDP path \
             (guestPort 53, hostPort 5353). Remove the rule."
        );
        // Without hostPort the suffix is omitted; guestPort ToString-coerced.
        let msg = err_of(r#"{"portForwards":[{"guestPort":"53","protocol":"udp"}]}"#);
        assert!(msg.contains("(guestPort 53)."), "{msg}");
        // Any non-"tcp" protocol triggers the udp message (oracle: !== "tcp").
        assert!(err_of(r#"{"portForwards":[{"guestPort":22,"protocol":5}]}"#).contains("protocol: \"udp\""));
        // protocol null → defaults to tcp (?? semantics).
        validate_network_config(&cfg(r#"{"portForwards":[{"guestPort":22,"protocol":null}]}"#)).unwrap();
    }

    // ---- cfg-guestport-range / cfg-hostport-range ----

    #[test]
    fn port_range_checks() {
        for bad in ["0", "-1", "65536", "22.5", "\"22\"", "null", "true", "{}"] {
            let json = format!(r#"{{"portForwards":[{{"guestPort":{bad}}}]}}"#);
            let msg = err_of(&json);
            assert!(msg.starts_with("portForwards: guestPort must be an integer 1-65535 (got "), "{msg}");
        }
        assert!(err_of(r#"{"portForwards":[{"guestPort":0}]}"#).ends_with("(got 0)."));
        assert!(err_of(r#"{"portForwards":[{}]}"#).ends_with("(got undefined)."));
        // hostPort checks only apply when present.
        assert!(err_of(r#"{"portForwards":[{"guestPort":22,"hostPort":70000}]}"#)
            .contains("hostPort must be an integer 1-65535 when present (got 70000)."));
        assert!(err_of(r#"{"portForwards":[{"guestPort":22,"hostPort":0}]}"#).contains("(got 0)."));
        validate_network_config(&cfg(r#"{"portForwards":[{"guestPort":1,"hostPort":65535}]}"#)).unwrap();
        // A mangled (non-object) forward fails closed on guestPort.
        assert!(err_of(r#"{"portForwards":[5]}"#).contains("(got undefined)."));
    }

    // ---- cfg-fwd-name ----

    #[test]
    fn forward_name_checks() {
        let mut bads: Vec<String> = vec![
            "\"Bad Name\"".into(),
            "\"../escape\"".into(),
            "\"SSH\"".into(),
            "\"\"".into(),
            "\"a b\"".into(),
        ];
        bads.push(format!("\"{}\"", "x".repeat(65)));
        for bad in bads {
            let msg = err_of(&format!(r#"{{"portForwards":[{{"guestPort":22,"name":{bad}}}]}}"#));
            assert!(msg.contains("portForwards: name must match ^[a-z0-9-]{1,64}$ (got "), "{msg}");
            assert!(msg.contains("it names the forward's Unix socket in the VM runtime dir."), "{msg}");
        }
        // Valid names.
        let mut goods: Vec<String> = vec!["\"ssh\"".into(), "\"fwd-2222\"".into(), "\"a\"".into()];
        goods.push(format!("\"{}\"", "-".repeat(64)));
        for good in goods {
            validate_network_config(&cfg(&format!(
                r#"{{"portForwards":[{{"guestPort":22,"name":{good}}}]}}"#
            )))
            .unwrap();
        }
        // ToString coercion: the number 5353 stringifies to "5353" and passes.
        validate_network_config(&cfg(r#"{"portForwards":[{"guestPort":22,"name":5353}]}"#)).unwrap();
    }

    // ---- cfg-upstream-proxy-error / cfg-upstream-noproxy-error ----

    #[test]
    fn upstream_parsed_eagerly() {
        validate_network_config(
            &cfg(r#"{"egress":{"upstreamProxy":"http://proxy.corp.example:3128"}}"#),
        )
        .unwrap();
        let msg = err_of(r#"{"egress":{"upstreamProxy":"socks5://proxy:1080"}}"#);
        assert!(msg.contains("http://"), "{msg}");
        assert!(err_of(r#"{"egress":{"upstreamProxy":"not a url"}}"#).contains("invalid URL"));
        // Non-string coerced via ToString (oracle: new URL(x)).
        assert!(err_of(r#"{"egress":{"upstreamProxy":8080}}"#).contains("invalid URL '8080'"));

        validate_network_config(
            &cfg(r#"{"egress":{"upstreamNoProxy":"localhost, .corp.example ,10.0.0.0/8, ::1"}}"#),
        )
        .unwrap();
        validate_network_config(
            &cfg(r#"{"egress":{"upstreamNoProxy":["web.internal","192.168.0.0/16"]}}"#),
        )
        .unwrap();
        assert!(err_of(r#"{"egress":{"upstreamNoProxy":"10.0.0.0/64"}}"#).contains("exceeds /32"));
        assert!(err_of(r#"{"egress":{"upstreamNoProxy":"not a host!"}}"#).contains("invalid host entry"));
    }
}