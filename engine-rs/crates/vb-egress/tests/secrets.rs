//! Secret/placeholder handling boundaries (oracle: `egress-proxy.ts`
//! `rewriteHeaders`, `sanitizeResponseHeaders`, `isSecretHost`,
//! `resolveSecrets` env-name validation, `generatePlaceholder` format).

use vb_egress::secrets::{
    is_secret_host, is_valid_env_name, placeholder_from_seed, rewrite_headers,
    sanitize_response_headers, validate_secret_spec_shape, PlaceholderViolation, ResolvedSecret,
    SecretSpecShape, STRIPPED_RESPONSE_HEADERS,
};

fn secret(env: &str, value: &str, placeholder: &str, hosts: &[&str]) -> ResolvedSecret {
    ResolvedSecret {
        env: env.to_string(),
        value: value.to_string(),
        placeholder: placeholder.to_string(),
        hosts: hosts.iter().map(|s| s.to_string()).collect(),
    }
}

fn hdrs(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
}

#[test]
fn placeholder_format() {
    let seed = [0xde, 0xad, 0xbe, 0xef, 0, 1, 2, 3, 4, 5, 6, 7];
    let p = placeholder_from_seed(&seed);
    assert!(p.starts_with("psbx-sec-"));
    assert_eq!(p.len(), "psbx-sec-".len() + 24);
    assert_eq!(&p[9..], "deadbeef0001020304050607");
}

#[test]
fn env_name_validation() {
    assert!(is_valid_env_name("OPENAI_API_KEY"));
    assert!(is_valid_env_name("_private"));
    assert!(is_valid_env_name("a1"));
    assert!(!is_valid_env_name("1abc"));
    assert!(!is_valid_env_name("has-dash"));
    assert!(!is_valid_env_name("has space"));
    assert!(!is_valid_env_name(""));
    assert!(!is_valid_env_name("Ünicode"));
}

#[test]
fn secret_shape_requires_source() {
    let base = SecretSpecShape {
        env: "KEY".into(),
        has_value: false,
        has_from_file: false,
        has_from_env: false,
        hosts: 1,
    };
    assert!(validate_secret_spec_shape(&base).is_err()); // no source ⇒ TS throws
    let mut with_value = base.clone();
    with_value.has_value = true;
    assert!(validate_secret_spec_shape(&with_value).is_ok());
    let mut bad_env = base.clone();
    bad_env.has_value = true;
    bad_env.env = "9bad".into();
    let err = validate_secret_spec_shape(&bad_env).unwrap_err();
    assert!(err.contains("invalid environment variable name"), "{err}");
}

#[test]
fn rewrite_replaces_authorized_placeholders() {
    let secrets = vec![secret("OPENAI_KEY", "sk-real-value", "psbx-sec-aaaa", &["api.openai.com", "*.openai.com"])];
    let headers = hdrs(&[
        ("Authorization", "Bearer psbx-sec-aaaa"),
        ("X-Other", "untouched"),
    ]);
    let out = rewrite_headers(&headers, &secrets, "api.openai.com").unwrap();
    assert_eq!(out[0], ("Authorization".to_string(), "Bearer sk-real-value".to_string()));
    assert_eq!(out[1], ("X-Other".to_string(), "untouched".to_string()));
    // Wildcard secret host also matches subdomains.
    let out2 = rewrite_headers(&headers, &secrets, "sub.openai.com").unwrap();
    assert_eq!(out2[0].1, "Bearer sk-real-value");
}

#[test]
fn rewrite_rejects_unauthorized_placeholder_hosts() {
    let secrets = vec![secret("OPENAI_KEY", "sk-real", "psbx-sec-aaaa", &["api.openai.com"])];
    let headers = hdrs(&[("Authorization", "Bearer psbx-sec-aaaa")]);
    let err = rewrite_headers(&headers, &secrets, "evil.example").unwrap_err();
    assert_eq!(
        err,
        PlaceholderViolation { env_names: vec!["OPENAI_KEY".to_string()] }
    );
    assert!(err.to_string().contains("OPENAI_KEY"));
    // Sorted + de-duplicated across multiple secrets.
    let secrets2 = vec![
        secret("B_KEY", "b", "psbx-sec-b", &["b.example"]),
        secret("A_KEY", "a", "psbx-sec-a", &["a.example"]),
    ];
    let headers2 = hdrs(&[("X-1", "psbx-sec-b psbx-sec-a"), ("X-2", "psbx-sec-a")]);
    let err2 = rewrite_headers(&headers2, &secrets2, "nowhere.example").unwrap_err();
    assert_eq!(err2.env_names, vec!["A_KEY".to_string(), "B_KEY".to_string()]);
}

#[test]
fn rewrite_strips_proxy_headers() {
    let secrets: Vec<ResolvedSecret> = vec![];
    let headers = hdrs(&[
        ("Proxy-Authorization", "Basic clientcreds"),
        ("PROXY-CONNECTION", "keep-alive"),
        ("Host", "api.example.com"),
    ]);
    let out = rewrite_headers(&headers, &secrets, "api.example.com").unwrap();
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].0, "Host");
}

#[test]
fn secret_host_detection() {
    let secrets = vec![secret("K", "v", "p", &["*.openai.com"])];
    assert!(is_secret_host("api.openai.com", &secrets));
    assert!(is_secret_host("OPENAI.COM", &secrets));
    assert!(!is_secret_host("openai.com.evil.net", &secrets));
    assert!(!is_secret_host("api.anthropic.com", &secrets));
}

#[test]
fn sanitize_response_headers_strips_pinning() {
    let headers = hdrs(&[
        ("Strict-Transport-Security", "max-age=31536000"),
        ("Public-Key-Pins", "pins"),
        ("Public-Key-Pins-Report-Only", "pins"),
        ("Expect-CT", "max-age=0"),
        ("Content-Type", "application/json"),
        ("Server", "nginx"),
    ]);
    let out = sanitize_response_headers(&headers);
    let names: Vec<&str> = out.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, vec!["Content-Type", "Server"]);
    assert_eq!(STRIPPED_RESPONSE_HEADERS.len(), 4);
}
