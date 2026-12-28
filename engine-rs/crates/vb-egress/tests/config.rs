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
            "enableMitm": false,
            "upstreamProxy": "http://user:pass@proxy.corp:8080",
            "upstreamNoProxy": ".corp.example, 10.0.0.0/8, 2001:db8::/32"
        }"#,
    );
    let cfg = egress_config_from_json(&v).unwrap();
    assert_eq!(cfg.policy, EgressPolicy::Allowlist);
    assert_eq!(cfg.allow_hosts, vec!["pypi.org".to_string(), "*.pythonhosted.org".to_string()]);
    assert_eq!(cfg.allow_ports, vec![443]);
    assert!(!cfg.enable_mitm);
    assert!(cfg.secrets.is_empty());
    let up = cfg.upstream_proxy.as_ref().unwrap();
    assert_eq!(up.host, "proxy.corp");
    assert_eq!(up.port, 8080);
    assert_eq!(up.auth_header.as_deref(), Some("Basic dXNlcjpwYXNz"));
    let np = cfg.upstream_no_proxy.as_ref().unwrap();
    assert!(np.domains.contains(&"corp.example".to_string()));
    assert_eq!(np.cidrs.len(), 2);
}

#[test]
fn accepts_enable_mitm() {
    // MITM is implemented in the native runtime: the knob must parse. The
    // fail-closed I/O checks stay where they can fail a boot: proxy start
    // requires `mitm_ca_dir`, and the upstream-TLS trust setup is validated
    // there too.
    let cfg = egress_config_from_json(&parse(r#"{ "enableMitm": true }"#)).unwrap();
    assert!(cfg.enable_mitm);
    // false (or absent) stays accepted.
    assert!(egress_config_from_json(&parse(r#"{ "enableMitm": false }"#)).is_ok());
    assert!(egress_config_from_json(&parse(r#"{}"#)).is_ok());
    // Non-boolean is still a shape error, not a silent default.
    let err = egress_config_from_json(&parse(r#"{ "enableMitm": "yes" }"#)).unwrap_err();
    assert!(err.to_string().contains("must be a boolean"), "{err}");
}

#[test]
fn accepts_nonempty_secrets() {
    // A well-formed secret list parses into specs; value resolution (value >
    // fromFile > fromEnv) runs in the worker at pre-spawn, not at config
    // load (it touches the filesystem/environment).
    let v = parse(
        r#"{ "secrets": [
            { "env": "OPENAI_KEY", "fromEnv": "OPENAI_API_KEY", "hosts": ["api.openai.com"] }
        ] }"#,
    );
    let cfg = egress_config_from_json(&v).unwrap();
    assert_eq!(cfg.secrets.len(), 1);
    assert_eq!(cfg.secrets[0].env, "OPENAI_KEY");
    assert_eq!(cfg.secrets[0].from_env.as_deref(), Some("OPENAI_API_KEY"));
    assert_eq!(cfg.secrets[0].hosts, vec!["api.openai.com".to_string()]);
    // An empty array stays accepted.
    let cfg = egress_config_from_json(&parse(r#"{ "secrets": [] }"#)).unwrap();
    assert!(cfg.secrets.is_empty());
    // A malformed entry still reports its own shape error first.
    let err = egress_config_from_json(&parse(r#"{ "secrets": [{ "env": "9K", "value": "v", "hosts": ["a"] }] }"#)).unwrap_err();
    assert!(err.to_string().contains("env"), "{err}");
}

#[test]
fn upstream_no_proxy_entries_round_trip() {
    // M1: the parsed set re-serializes to raw entries the service layer can
    // re-parse (with the always-loopback set) to the same matching behavior.
    use vb_egress::no_proxy::{parse_upstream_no_proxy_entries, matches_upstream_no_proxy};

    let cfg = egress_config_from_json(&parse(
        r#"{ "upstreamNoProxy": ".corp.example, 10.0.0.0/8, 2001:db8::/32, 198.51.100.7, *" }"#,
    ))
    .unwrap();
    let entries = cfg.upstream_no_proxy_entries();
    // Domains: normalized (leading dot stripped); wildcard first; IP literals
    // verbatim; CIDR prefixes canonicalized.
    assert_eq!(
        entries,
        vec![
            "*".to_string(),
            "corp.example".to_string(),
            "198.51.100.7".to_string(),
            "10.0.0.0/8".to_string(),
            "2001:db8:0:0:0:0:0:0/32".to_string(),
        ]
    );
    // Re-parsing the entries yields an equivalent set (matches the same
    // hosts; the loopback set is appended by the service layer itself).
    let re = parse_upstream_no_proxy_entries(&entries).expect("re-parse entries");
    assert!(re.wildcard);
    assert_eq!(re.domains, vec!["corp.example".to_string()]);
    assert_eq!(re.ips, vec!["198.51.100.7".to_string()]);
    assert_eq!(re.cidrs.len(), 2);
    assert!(matches_upstream_no_proxy("10.2.3.4", &re));
    assert!(matches_upstream_no_proxy("2001:db8::1", &re));
    assert!(matches_upstream_no_proxy("api.corp.example", &re));
    assert!(!re.cidrs[0].family.eq(&vb_egress::ip::IpFamily::V6));
    assert_eq!(re.cidrs[0].bits, 8);
    assert_eq!(re.cidrs[1].bits, 32);

    // No set configured → empty (the proxy then only has the loopback set).
    let plain = egress_config_from_json(&parse(r#"{}"#)).unwrap();
    assert!(plain.upstream_no_proxy_entries().is_empty());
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

#[test]
fn h08_max_connections_and_rate_limit_stored() {
    // H-08 (REVIEW-2026-12-28): both keys were parsed-then-dropped (shape
    // check only). They are now stored as validated Options; None = key
    // absent, and the spec.ts buildProxyConfig defaults (256 / 0) are
    // applied downstream by the consumer — not hardcoded here.
    let cfg = egress_config_from_json(&parse("{}")).unwrap();
    assert_eq!(cfg.max_connections, None);
    assert_eq!(cfg.rate_limit_per_min, None);

    // Present → stored verbatim.
    let cfg =
        egress_config_from_json(&parse(r#"{ "maxConnections": 512, "rateLimitPerMin": 30 }"#)).unwrap();
    assert_eq!(cfg.max_connections, Some(512));
    assert_eq!(cfg.rate_limit_per_min, Some(30));

    // Boundaries: 1 and 0 are the minimal valid values (H-08 hardening:
    // maxConnections >= 1, rateLimitPerMin >= 0).
    let cfg =
        egress_config_from_json(&parse(r#"{ "maxConnections": 1, "rateLimitPerMin": 0 }"#)).unwrap();
    assert_eq!(cfg.max_connections, Some(1));
    assert_eq!(cfg.rate_limit_per_min, Some(0));

    // 0 connections rejected (the oracle checks neither key; H-08 does).
    let err = egress_config_from_json(&parse(r#"{ "maxConnections": 0 }"#)).unwrap_err();
    assert!(err.to_string().contains("maxConnections must be >= 1"), "{err}");
    // Negative values rejected for both.
    let err = egress_config_from_json(&parse(r#"{ "maxConnections": -5 }"#)).unwrap_err();
    assert!(err.to_string().contains("maxConnections must be >= 1"), "{err}");
    let err = egress_config_from_json(&parse(r#"{ "rateLimitPerMin": -1 }"#)).unwrap_err();
    assert!(err.to_string().contains("rateLimitPerMin must be >= 0"), "{err}");

    // Non-integer / non-number shapes rejected (fail closed, no silent
    // coercion of "512" or true).
    assert!(egress_config_from_json(&parse(r#"{ "maxConnections": 2.5 }"#)).is_err());
    assert!(egress_config_from_json(&parse(r#"{ "maxConnections": "512" }"#)).is_err());
    assert!(egress_config_from_json(&parse(r#"{ "rateLimitPerMin": true }"#)).is_err());

    // Overflow: rateLimitPerMin must fit the u32 counter width.
    let err =
        egress_config_from_json(&parse(r#"{ "rateLimitPerMin": 4294967296 }"#)).unwrap_err();
    assert!(err.to_string().contains("must fit u32"), "{err}");
}
