//! `resolveVmSpec` (`sandbox/src/core/spec.ts:191-206`) — the per-VM spec
//! payload persisted into `meta.json`, resolved from the host config plus
//! the CLI's per-VM flag overrides. The `HostConfig` resolution and the
//! `configGeneration` digest are delegated to `vb-hash` (the hash-boundary
//! port); this module assembles the ordered JSON object with the oracle's
//! exact key order and `??` semantics.
//!
//! `JSON.stringify` drops members whose value is `undefined` (`guest`,
//! `workspaceDir`, `accel` when unset), so those are simply not inserted.

use vb_model::json::Value;

/// `VM_SPEC_VERSION` (`spec.ts:26`).
pub const VM_SPEC_VERSION: f64 = 1.0;

/// Per-VM `--mem` / `--cpus` / `--egress` overrides applied after resolution
/// (the oracle mutates the resolved spec in place).
#[derive(Default)]
pub struct SpecOverrides {
    pub mem_mb: Option<f64>,
    pub cpus: Option<f64>,
    /// The `--egress` flag's JSON shape (`{policy}` / `{policy,allowHosts}`),
    /// already grammar-validated by `vb-cli`.
    pub egress: Option<Value>,
}

/// `vb_hash::Value` ↔ `vb_model::json::Value` bridge: the config layer and
/// the DTO layer use different JSON models; the hash boundary needs its own
/// order-preserving model (`vb_hash::Value`).
fn to_hash_value(value: &Value) -> vb_hash::Value {
    match value {
        Value::Null => vb_hash::Value::Null,
        Value::Bool(b) => vb_hash::Value::Bool(*b),
        Value::Number(n) => vb_hash::Value::Number(*n),
        Value::Str(s) => vb_hash::Value::Str(vb_hash::JsStr::from_utf8(s)),
        Value::Arr(items) => vb_hash::Value::Array(items.iter().map(to_hash_value).collect()),
        Value::Obj(fields) => vb_hash::Value::Object(
            fields
                .iter()
                .map(|(k, v)| (vb_hash::JsStr::from_utf8(k), to_hash_value(v)))
                .collect(),
        ),
    }
}

fn hash_number(host: &vb_hash::Value, key: &str) -> f64 {
    match host.get(key) {
        Some(vb_hash::Value::Number(n)) => *n,
        _ => f64::NAN,
    }
}

fn hash_accel(host: &vb_hash::Value) -> Option<Value> {
    match host.get("accel") {
        Some(v) if !v.is_undefined() => Some(from_hash_value(v)),
        _ => None,
    }
}

/// Convert a `vb_hash::Value` back to the model JSON (used for `accel`,
/// which the spec carries through verbatim from the host config).
fn from_hash_value(value: &vb_hash::Value) -> Value {
    match value {
        vb_hash::Value::Null => Value::Null,
        vb_hash::Value::Undefined => Value::Null, // never emitted (guarded by caller)
        vb_hash::Value::Bool(b) => Value::Bool(*b),
        vb_hash::Value::Number(n) => Value::Number(*n),
        vb_hash::Value::Str(s) => Value::Str(s.to_utf8_lossy()),
        vb_hash::Value::Array(items) => {
            Value::Arr(items.iter().map(from_hash_value).collect())
        }
        vb_hash::Value::Object(members) => Value::Obj(
            members
                .iter()
                .map(|(k, v)| (k.to_utf8_lossy(), from_hash_value(v)))
                .collect(),
        ),
    }
}

/// `resolveVmSpec(cfg, host)` + the CLI's flag overrides, as an ordered
/// `vb_model` JSON object. Errors surface `resolveHostConfig`'s fail-closed
/// message (e.g. an out-of-range `stopGraceMs`).
pub fn resolve_vm_spec(cfg: &Value, overrides: &SpecOverrides) -> Result<Value, String> {
    let host = vb_hash::resolve_host_config(&to_hash_value(cfg)).map_err(|e| e.to_string())?;
    let config_generation = vb_hash::config_generation_of(&host);

    let num = |key: &str| cfg.get(key).and_then(Value::as_f64);
    let mem_mb = overrides.mem_mb.or_else(|| num("memMb").or_else(|| Some(hash_number(&host, "defaultMemMb"))));
    let smp = overrides.cpus.or_else(|| num("smp").or_else(|| Some(hash_number(&host, "defaultSmp"))));

    let mut members: Vec<(String, Value)> = Vec::new();
    members.push((
        "schemaVersion".to_string(),
        Value::Number(VM_SPEC_VERSION),
    ));
    if let Some(guest) = cfg.get("guest") {
        members.push(("guest".to_string(), guest.clone()));
    }
    members.push(("memMb".to_string(), Value::Number(mem_mb.unwrap_or(4096.0))));
    members.push(("smp".to_string(), Value::Number(smp.unwrap_or(2.0))));
    if let Some(ws) = cfg.get("workspaceDir") {
        members.push(("workspaceDir".to_string(), ws.clone()));
    }
    // `structuredClone(host.egress)` — host.egress is `cfg.egress ?? {}`.
    let egress = overrides
        .egress
        .clone()
        .or_else(|| cfg.get("egress").cloned())
        .unwrap_or_else(|| Value::Obj(Vec::new()));
    members.push(("egress".to_string(), egress));
    // `resolvePortForwards`: the config list verbatim, else the SSH default.
    let port_forwards = cfg.get("portForwards").cloned().unwrap_or_else(|| {
        Value::Arr(vec![Value::Obj(vec![
            ("hostPort".to_string(), Value::Number(2222.0)),
            ("guestPort".to_string(), Value::Number(22.0)),
            ("name".to_string(), Value::Str("ssh".to_string())),
            (
                "label".to_string(),
                Value::Str("SSH debug access".to_string()),
            ),
        ])])
    });
    members.push(("portForwards".to_string(), port_forwards));
    members.push((
        "stopGraceMs".to_string(),
        Value::Number(hash_number(&host, "stopGraceMs")),
    ));
    members.push((
        "balloonFloorMb".to_string(),
        Value::Number(hash_number(&host, "balloonFloorMb")),
    ));
    if let Some(accel) = hash_accel(&host) {
        members.push(("accel".to_string(), accel));
    }
    members.push((
        "configGeneration".to_string(),
        Value::Str(config_generation),
    ));
    Ok(Value::Obj(members))
}

/// The `--egress` flag's JSON shape (`parseEgressFlag` return values):
/// `{policy:"none"}` or `{policy:"allowlist",allowHosts:[…]}`.
pub fn egress_flag_value(egress: &vb_cli::egress::EgressConfig) -> Value {
    let policy = match egress.policy {
        vb_model::domain::EgressPolicy::Allowlist => "allowlist",
        vb_model::domain::EgressPolicy::Denylist => "denylist",
        vb_model::domain::EgressPolicy::None => "none",
    };
    let mut members = vec![("policy".to_string(), Value::Str(policy.to_string()))];
    if !egress.allow_hosts.is_empty() {
        members.push((
            "allowHosts".to_string(),
            Value::Arr(
                egress
                    .allow_hosts
                .iter()
                .map(|h| Value::Str(h.clone()))
                .collect(),
            ),
        ));
    }
    Value::Obj(members)
}

#[cfg(test)]
mod tests {
    use super::*;
    use vb_model::json::parse;

    fn cfg(raw: &str) -> Value {
        parse(raw).unwrap()
    }

    #[test]
    fn defaults_match_the_oracle_shape() {
        let spec = resolve_vm_spec(&cfg("{}"), &SpecOverrides::default()).unwrap();
        let keys: Vec<&str> = match &spec {
            Value::Obj(fields) => fields.iter().map(|(k, _)| k.as_str()).collect(),
            _ => panic!("object"),
        };
        assert_eq!(
            keys,
            [
                "schemaVersion",
                "memMb",
                "smp",
                "egress",
                "portForwards",
                "stopGraceMs",
                "balloonFloorMb",
                "configGeneration"
            ]
        );
        assert_eq!(spec.get("memMb").and_then(Value::as_f64), Some(4096.0));
        assert_eq!(spec.get("smp").and_then(Value::as_f64), Some(2.0));
        assert_eq!(spec.get("egress"), Some(&Value::Obj(vec![])));
        let default_pf = r#"[{"hostPort":2222,"guestPort":22,"name":"ssh","label":"SSH debug access"}]"#;
        assert_eq!(
            spec.get("portForwards"),
            parse(default_pf).ok().as_ref()
        );
    }

    #[test]
    fn overrides_apply_like_the_flag_mutations() {
        let cfgv = cfg(r#"{"memMb":2048,"smp":3,"egress":{"policy":"allowlist","allowHosts":["pypi.org"]}}"#);
        let spec = resolve_vm_spec(
            &cfgv,
            &SpecOverrides {
                mem_mb: Some(1024.0),
                cpus: Some(4.0),
                egress: Some(egress_flag_value(
                    &vb_cli::egress::parse_egress_flag("allowlist:a.com,b.com").unwrap(),
                )),
            },
        )
        .unwrap();
        assert_eq!(spec.get("memMb").and_then(Value::as_f64), Some(1024.0));
        assert_eq!(spec.get("smp").and_then(Value::as_f64), Some(4.0));
        assert_eq!(
            spec.get("egress"),
            parse(r#"{"policy":"allowlist","allowHosts":["a.com","b.com"]}"#)
                .ok()
                .as_ref()
        );
    }
}
