//! Fail-closed parsing of the `egress` config block into validated policy
//! input — the pure subset of `config.ts` `validateNetworkConfig` +
//! `spec.ts` `buildProxyConfig` defaults that does not touch the filesystem.
//!
//! Rules (mirroring the TS oracle):
//!   - the `egress` value must be a JSON object;
//!   - unknown keys are rejected (a typo'd knob must not silently boot the VM
//!     with less containment — same spirit as the dropped-knob rejections);
//!   - the dropped strict-mode knobs `listenPort` / `listenHost` / `enforce`
//!     are rejected with actionable removal messages;
//!   - `policy` must be one of `allowlist|denylist|none` (default `none`);
//!   - `allowPorts` default `[80, 443]` (spec.ts `buildProxyConfig`);
//!     entries must be integers 1–65535;
//!   - `upstreamProxy` / `upstreamNoProxy` are parsed EAGERLY so a bad value
//!     fails at config load, not on first request;
//!   - `maxConnections` / `rateLimitPerMin` are stored as validated
//!     `Option`s when present (`None` = key absent; the spec.ts
//!     `buildProxyConfig` defaults 256 / 0 are applied downstream by the
//!     consumer, not here). The oracle's `validateNetworkConfig` checks
//!     NEITHER key — H-08 (REVIEW-2026-12-28) adds fail-closed hardening:
//!     integers only, `maxConnections >= 1`, `rateLimitPerMin >= 0`.
//!   - secrets validate env-name charset, hosts, and the
//!     value/fromFile/fromEnv source shape (value resolution is I/O, out of
//!     scope here; the native runtime has implemented MITM TLS interception +
//!     secret injection in vb-egress-io, so `enableMitm` and nonempty
//!     `secrets` are honored on the proxy path).

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use core::fmt;

use crate::no_proxy::{parse_upstream_no_proxy_entries, parse_upstream_no_proxy, UpstreamNoProxySet};
use crate::policy::EgressPolicyConfig;
use crate::secrets::{validate_secret_spec_shape, SecretSpecShape};
use crate::upstream::{parse_upstream_proxy, UpstreamProxy, UpstreamProxyError};
use vb_model::domain::EgressPolicy;
use vb_model::json::Value;

/// A secret as declared in config (pure shape; value resolution happens in
/// the I/O layer — `value`/`from_file`/`from_env` selectors, at most the
/// TS oracle's priority `value` > `fromFile` > `fromEnv`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecretSpec {
    pub env: String,
    pub value: Option<String>,
    pub from_file: Option<String>,
    pub from_env: Option<String>,
    pub hosts: Vec<String>,
}

/// Validated `egress` config input with `buildProxyConfig` defaults applied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EgressConfigInput {
    pub policy: EgressPolicy,
    pub allow_hosts: Vec<String>,
    pub deny_hosts: Vec<String>,
    /// Default `[80, 443]` when the key is absent.
    pub allow_ports: Vec<u16>,
    pub allow_all: bool,
    pub enable_mitm: bool,
    pub secrets: Vec<SecretSpec>,
    pub upstream_proxy: Option<UpstreamProxy>,
    pub upstream_no_proxy: Option<UpstreamNoProxySet>,
    /// `maxConnections` when the key is present (`None` = key absent; the
    /// spec.ts `buildProxyConfig` default 256 is applied downstream, not
    /// here — H-08: validated integer >= 1).
    ///
    /// P15 handoff: the worker boot path (`vb-workerd`) consumes this field
    /// when it wires `ProxyConfig`; until then the test-code struct literals
    /// in `vb-workerd` must add `max_connections: None` to keep compiling.
    pub max_connections: Option<usize>,
    /// `rateLimitPerMin` when the key is present (`None` = key absent; the
    /// spec.ts `buildProxyConfig` default 0 is applied downstream, not
    /// here — H-08: validated integer >= 0).
    ///
    /// P15 handoff: same as [`EgressConfigInput::max_connections`].
    pub rate_limit_per_min: Option<u32>,
}

/// Fail-closed config error (message surfaces verbatim, like the TS throws).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigError(pub String);

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl ConfigError {
    fn new(msg: impl ToString) -> Self {
        ConfigError(msg.to_string())
    }
}

const KNOWN_KEYS: [&str; 13] = [
    "policy",
    "allowHosts",
    "denyHosts",
    "allowPorts",
    "allowAll",
    "enableMitm",
    "secrets",
    "upstreamProxy",
    "upstreamNoProxy",
    "caCertFile",
    "guestCaFile",
    "maxConnections",
    "rateLimitPerMin",
];

/// Parse and validate an `egress` JSON object (already unwrapped from the app
/// config). Fail-closed: any unexpected shape or unknown key is an error.
pub fn egress_config_from_json(value: &Value) -> Result<EgressConfigInput, ConfigError> {
    let fields = match value {
        Value::Obj(f) => f,
        _ => return Err(ConfigError::new("\"egress\" must be an object")),
    };

    // Dropped knobs + unknown keys (fail-closed on both).
    for (key, _) in fields {
        match key.as_str() {
            "listenPort" | "listenHost" | "enforce" => {
                return Err(ConfigError::new(format!(
                    "egress.{key} is no longer supported: strict network containment is the \
                     only mode (the proxy binds 127.0.0.1 and all guest egress rides the mux \
                     tunnel). Remove \"egress.{key}\" from sandbox.config.json."
                )))
            }
            known if KNOWN_KEYS.contains(&known) => {}
            other => {
                return Err(ConfigError::new(format!(
                    "egress.{other} is not a recognized config key (fail-closed: a typo'd \
                     knob must not boot with less containment)"
                )))
            }
        }
    }

    // policy
    let policy = match value.get("policy") {
        None => EgressPolicy::None,
        Some(v) => {
            let s = v.as_str().ok_or_else(|| ConfigError::new("egress.policy must be a string"))?;
            EgressPolicy::parse(s)
                .ok_or_else(|| ConfigError::new(format!("egress.policy must be allowlist|denylist|none (got '{s}')")))?
        }
    };

    let allow_hosts = string_array(value, "allowHosts")?;
    let deny_hosts = string_array(value, "denyHosts")?;

    // allowPorts: default [80, 443]; integers 1–65535.
    let allow_ports = match value.get("allowPorts") {
        None => vec![80, 443],
        Some(v) => {
            let arr = v_arr(v, "allowPorts")?;
            let mut out = Vec::with_capacity(arr.len());
            for (i, item) in arr.iter().enumerate() {
                let n = item
                    .as_f64()
                    .ok_or_else(|| ConfigError::new(format!("egress.allowPorts[{i}] must be a number")))?;
                let port = as_integer(n)
                    .ok_or_else(|| ConfigError::new(format!("egress.allowPorts[{i}] must be an integer 1-65535")))?;
                if !(1..=65535).contains(&port) {
                    return Err(ConfigError::new(format!(
                        "egress.allowPorts[{i}] must be an integer 1-65535"
                    )));
                }
                out.push(port as u16);
            }
            out
        }
    };

    let allow_all = bool_field(value, "allowAll")?;
    let enable_mitm = bool_field(value, "enableMitm")?;

    // secrets
    let mut secrets = Vec::new();
    if let Some(v) = value.get("secrets") {
        let arr = v_arr(v, "secrets")?;
        for (i, item) in arr.iter().enumerate() {
            secrets.push(secret_spec(item, i)?);
        }
    }

    // upstreamProxy: parsed eagerly (validateNetworkConfig behavior).
    let mut upstream_proxy: Option<UpstreamProxy> = None;
    if let Some(v) = value.get("upstreamProxy") {
        let s = v.as_str().ok_or_else(|| ConfigError::new("egress.upstreamProxy must be a string"))?;
        upstream_proxy = Some(parse_upstream_proxy(s).map_err(|e: UpstreamProxyError| ConfigError(e.to_string()))?);
    }

    // upstreamNoProxy: string or string[]; parsed eagerly.
    let mut upstream_no_proxy: Option<UpstreamNoProxySet> = None;
    if let Some(v) = value.get("upstreamNoProxy") {
        upstream_no_proxy = Some(match v {
            Value::Str(s) => parse_upstream_no_proxy(s).map_err(|e| ConfigError(e.to_string()))?,
            Value::Arr(_) => {
                let arr = v_arr(v, "upstreamNoProxy")?;
                let entries: Vec<String> = arr
                    .iter()
                    .map(|item| {
                        item.as_str()
                            .map(String::from)
                            .ok_or_else(|| ConfigError::new("egress.upstreamNoProxy entries must be strings"))
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                parse_upstream_no_proxy_entries(&entries).map_err(|e| ConfigError(e.to_string()))?
            }
            _ => return Err(ConfigError::new("egress.upstreamNoProxy must be a string or array of strings")),
        });
    }

    // caCertFile / guestCaFile: shape-only validation (content reading is
    // I/O, out of scope for this crate).
    for key in ["caCertFile", "guestCaFile"] {
        if let Some(v) = value.get(key) {
            if v.as_str().is_none() {
                return Err(ConfigError::new(format!("egress.{key} must be a string")));
            }
        }
    }
    // maxConnections / rateLimitPerMin: stored, not dropped (H-08). The
    // oracle's validateNetworkConfig checks neither; these are the
    // fail-closed hardening the review asked for (a zero/negative or
    // non-integer connection cap must not reach the runtime). Defaults
    // (spec.ts buildProxyConfig: 256 / 0) are applied by the consumer.
    let max_connections = match value.get("maxConnections") {
        None => None,
        Some(v) => {
            let n = int_field(v, "maxConnections")?;
            if n < 1 {
                return Err(ConfigError::new("egress.maxConnections must be >= 1"));
            }
            Some(usize::try_from(n).map_err(|_| {
                ConfigError::new("egress.maxConnections is too large for this platform")
            })?)
        }
    };
    let rate_limit_per_min = match value.get("rateLimitPerMin") {
        None => None,
        Some(v) => {
            let n = int_field(v, "rateLimitPerMin")?;
            if n < 0 {
                return Err(ConfigError::new("egress.rateLimitPerMin must be >= 0"));
            }
            Some(u32::try_from(n).map_err(|_| {
                ConfigError::new("egress.rateLimitPerMin is too large (must fit u32)")
            })?)
        }
    };

    Ok(EgressConfigInput {
        policy,
        allow_hosts,
        deny_hosts,
        allow_ports,
        allow_all,
        enable_mitm,
        secrets,
        upstream_proxy,
        upstream_no_proxy,
        max_connections,
        rate_limit_per_min,
    })
}

impl EgressConfigInput {
    /// The pure policy state for `decision::decide_request`. The auth token
    /// is generated per boot by the caller (`spec.ts` `generatePlaceholder`);
    /// it is not part of the config file, so it starts empty here.
    pub fn to_policy_config(&self) -> EgressPolicyConfig {
        EgressPolicyConfig {
            policy: self.policy,
            allow_hosts: self.allow_hosts.clone(),
            deny_hosts: self.deny_hosts.clone(),
            allow_ports: self.allow_ports.clone(),
            allow_all: self.allow_all,
            auth_token: String::new(),
        }
    }

    /// The parsed `upstreamNoProxy` set re-serialized to raw entry strings,
    /// for the service layer which re-parses raw entries (M1 wiring: the
    /// `EgressProxy` constructor re-parses `[LOOPBACK, ...entries]`; here the
    /// entries are re-materialized from the validated set, so round-tripping
    /// cannot reintroduce malformed text). Empty when no set was configured.
    ///
    /// Domains were normalized at parse (lowercased, leading dot stripped)
    /// and CIDR prefixes are canonicalized via [`crate::ip::format_ip`];
    /// both re-parse to the same matching semantics.
    #[must_use]
    pub fn upstream_no_proxy_entries(&self) -> Vec<String> {
        let Some(set) = &self.upstream_no_proxy else {
            return Vec::new();
        };
        let mut entries = Vec::new();
        if set.wildcard {
            entries.push("*".to_string());
        }
        entries.extend(set.domains.iter().cloned());
        entries.extend(set.ips.iter().cloned());
        for cidr in &set.cidrs {
            entries.push(alloc::format!("{}/{}", crate::ip::format_ip(&cidr.prefix), cidr.bits));
        }
        entries
    }
}

fn v_arr<'a>(v: &'a Value, key: &str) -> Result<&'a [Value], ConfigError> {
    match v {
        Value::Arr(items) => Ok(items),
        _ => Err(ConfigError::new(format!("egress.{key} must be an array"))),
    }
}

fn string_array(value: &Value, key: &str) -> Result<Vec<String>, ConfigError> {
    match value.get(key) {
        None => Ok(Vec::new()),
        Some(v) => {
            let arr = v_arr(v, key)?;
            arr.iter()
                .map(|item| {
                    item.as_str()
                        .map(String::from)
                        .ok_or_else(|| ConfigError::new(format!("egress.{key} entries must be strings")))
                })
                .collect()
        }
    }
}

fn bool_field(value: &Value, key: &str) -> Result<bool, ConfigError> {
    match value.get(key) {
        None => Ok(false),
        Some(v) => v
            .as_bool()
            .ok_or_else(|| ConfigError::new(format!("egress.{key} must be a boolean"))),
    }
}

fn int_field(v: &Value, key: &str) -> Result<i64, ConfigError> {
    let n = v
        .as_f64()
        .ok_or_else(|| ConfigError::new(format!("egress.{key} must be a number")))?;
    as_integer(n).ok_or_else(|| ConfigError::new(format!("egress.{key} must be an integer")))
}

/// True when an f64 is an exactly representable integer (saturating-cast
/// round-trip; `fract()` is std-only, this crate is no_std). NaN/inf fail.
fn as_integer(n: f64) -> Option<i64> {
    let i = n as i64; // saturating cast (core)
    if (i as f64) == n {
        Some(i)
    } else {
        None
    }
}

fn secret_spec(v: &Value, i: usize) -> Result<SecretSpec, ConfigError> {
    let fields = match v {
        Value::Obj(f) => f,
        _ => return Err(ConfigError::new(format!("egress.secrets[{i}] must be an object"))),
    };
    let mut env = None;
    let mut value = None;
    let mut from_file = None;
    let mut from_env = None;
    let mut hosts = None;
    for (key, val) in fields {
        match key.as_str() {
            "env" => {
                env = Some(
                    val.as_str()
                        .ok_or_else(|| ConfigError::new(format!("egress.secrets[{i}].env must be a string")))?
                        .to_string(),
                )
            }
            "value" => {
                value = Some(
                    val.as_str()
                        .ok_or_else(|| ConfigError::new(format!("egress.secrets[{i}].value must be a string")))?
                        .to_string(),
                )
            }
            "fromFile" => {
                from_file = Some(
                    val.as_str()
                        .ok_or_else(|| ConfigError::new(format!("egress.secrets[{i}].fromFile must be a string")))?
                        .to_string(),
                )
            }
            "fromEnv" => {
                from_env = Some(
                    val.as_str()
                        .ok_or_else(|| ConfigError::new(format!("egress.secrets[{i}].fromEnv must be a string")))?
                        .to_string(),
                )
            }
            "hosts" => {
                let arr = v_arr(val, &format!("secrets[{i}].hosts"))?;
                hosts = Some(
                    arr.iter()
                        .map(|item| {
                            item.as_str()
                                .map(String::from)
                                .ok_or_else(|| ConfigError::new(format!("egress.secrets[{i}].hosts entries must be strings")))
                        })
                        .collect::<Result<Vec<_>, _>>()?,
                )
            }
            other => {
                return Err(ConfigError::new(format!(
                    "egress.secrets[{i}].{other} is not a recognized config key"
                )))
            }
        }
    }
    let env = env.ok_or_else(|| ConfigError::new(format!("egress.secrets[{i}]: must specify 'env'")))?;
    let hosts = hosts.ok_or_else(|| ConfigError::new(format!("egress.secrets[{i}]: must specify 'hosts'")))?;
    let shape = SecretSpecShape {
        env: env.clone(),
        has_value: value.is_some(),
        has_from_file: from_file.is_some(),
        has_from_env: from_env.is_some(),
        hosts: hosts.len(),
    };
    validate_secret_spec_shape(&shape).map_err(ConfigError::new)?;    Ok(SecretSpec {
        env,
        value,
        from_file,
        from_env,
        hosts,
    })
}
