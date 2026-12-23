//! Fail-closed `egress` config parsing (oracle: `config.ts`
//! `validateNetworkConfig` + `spec.ts` `buildProxyConfig` defaults).

use vb_egress::config::egress_config_from_json;
use vb_egress::EgressPolicy;
use vb_model::json;

fn parse(s: &str) -> vb_model::json::Value {
    json::parse(s).expect("test input must be valid JSON")
}

#[test]
fn empty_block_gets_spec_defaults() {
    let cfg = egress_config_from_json(&parse("{}")).unwrap();
    assert_eq!(cfg.policy, EgressPolicy::None); // spec.ts default
    assert_eq!(cfg.allow_ports, vec![80, 443]); // spec.ts default
    assert!(!cfg.allow_all);
    assert!(!cfg.enable_mitm);
    assert!(cfg.upstream_proxy.is_none());
    assert!(cfg.upstream_no_proxy.is_none());
    assert!(cfg.secrets.is_empty());
}

#[test]
fn full_block_round_trips() {
    let v = parse(
        r#"{
            "policy": "allowlist",
            "allowHosts": ["pypi.org", "*.pythonhosted.org"],
            "denyHosts": ["evil.example"],
            "allowPorts": [443],
            "allowAll": false,
            "enableMitm": true,
            "secrets": [
                { "env": "OPENAI_KEY", "fromEnv": "OPENAI_API_KEY", "hosts": ["api.openai.com"] }
            ],
            "upstreamProxy": "http://user:pass@proxy.corp:8080",
            "upstreamNoProxy": ".corp.example, 10.0.0.0/8"
        }"#,
    );
    let cfg = egress_config_from_json(&v).unwrap();
    assert_eq!(cfg.policy, EgressPolicy::Allowlist);
    assert_eq!(cfg.allow_hosts, vec!["pypi.org".to_string(), "*.pythonhosted.org".to_string()]);
    assert_eq!(cfg.allow_ports, vec![443]);
    assert!(cfg.enable_mitm);
    assert_eq!(cfg.secrets.len(), 1);
    assert_eq!(cfg.secrets[0].env, "OPENAI_KEY");
    assert_eq!(cfg.secrets[0].from_env.as_deref(), Some("OPENAI_API_KEY"));
    let up = cfg.upstream_proxy.as_ref().unwrap();
    assert_eq!(up.host, "proxy.corp");
    assert_eq!(up.port, 8080);
    assert_eq!(up.auth_header.as_deref(), Some("Basic dXNlcjpwYXNz"));
    let np = cfg.upstream_no_proxy.as_ref().unwrap();
    assert!(np.domains.contains(&"corp.example".to_string()));
    assert_eq!(np.cidrs.len(), 1);
}

#[test]
fn rejects_non_object() {
    assert!(egress_config_from_json(&parse("[]")).is_err());
    assert!(egress_config_from_json(&parse("\"allowlist\"")).is_err());
}

#[test]
fn rejects_unknown_key_fail_closed() {
    // A typo'd knob must not boot with less containment.
    let err = egress_config_from_json(&parse(r#"{ "alowHosts": ["x"] }"#)).unwrap_err();
    assert!(err.to_string().contains("alowHosts"), "{err}");
}

#[test]
fn rejects_dropped_strict_knobs_with_messages() {
    for key in ["listenPort", "listenHost", "enforce"] {
        let v = parse(&format!(r#"{{ "{key}": 1 }}"#));
        let err = egress_config_from_json(&v).unwrap_err();
        assert!(err.to_string().contains("no longer supported"), "{key}: {err}");
    }
}

#[test]
fn rejects_bad_policy() {
    let err = egress_config_from_json(&parse(r#"{ "policy": "ALLOW" }"#)).unwrap_err();
    assert!(err.to_string().contains("allowlist|denylist|none"), "{err}");
    assert!(egress_config_from_json(&parse(r#"{ "policy": 42 }"#)).is_err());
}

#[test]
fn rejects_bad_allow_ports() {
    assert!(egress_config_from_json(&parse(r#"{ "allowPorts": [0] }"#)).is_err());
    assert!(egress_config_from_json(&parse(r#"{ "allowPorts": [65536] }"#)).is_err());
    assert!(egress_config_from_json(&parse(r#"{ "allowPorts": [80.5] }"#)).is_err());
    assert!(egress_config_from_json(&parse(r#"{ "allowPorts": ["443"] }"#)).is_err());
    assert!(egress_config_from_json(&parse(r#"{ "allowPorts": "443" }"#)).is_err());
    // Empty array is legal (TS: [] = unrestricted).
    let cfg = egress_config_from_json(&parse(r#"{ "allowPorts": [] }"#)).unwrap();
    assert!(cfg.allow_ports.is_empty());
}

#[test]
fn rejects_bad_secret_shape() {
    // No source at all.
    assert!(egress_config_from_json(&parse(r#"{ "secrets": [{ "env": "K", "hosts": ["a"] }] }"#)).is_err());
    // Invalid env name.
    assert!(egress_config_from_json(&parse(r#"{ "secrets": [{ "env": "9K", "value": "v", "hosts": ["a"] }] }"#)).is_err());
    // Missing hosts.
    assert!(egress_config_from_json(&parse(r#"{ "secrets": [{ "env": "K", "value": "v" }] }"#)).is_err());
    // Not an array.
    assert!(egress_config_from_json(&parse(r#"{ "secrets": {} }"#)).is_err());
}

#[test]
fn rejects_bad_upstream_eagerly() {
    // Eager parse: bad upstream fails at config load, not first request.
    let err = egress_config_from_json(&parse(r#"{ "upstreamProxy": "https://proxy" }"#)).unwrap_err();
    assert!(err.to_string().contains("upstreamProxy"), "{err}");
    let err = egress_config_from_json(&parse(r#"{ "upstreamNoProxy": "10.0.0.0/99" }"#)).unwrap_err();
    assert!(err.to_string().contains("10.0.0.0/99"), "{err}");
    assert!(egress_config_from_json(&parse(r#"{ "upstreamProxy": 3128 }"#)).is_err());
}
