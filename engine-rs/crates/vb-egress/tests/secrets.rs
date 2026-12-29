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

// ---- StreamingBodyRewriter (native-runtime body rewrite, see secrets.rs) --

use vb_egress::secrets::StreamingBodyRewriter;

/// Run the rewriter over `chunks`, then `finish`; returns the rewritten body.
fn rewrite_body(secrets: &[ResolvedSecret], host: &str, chunks: &[&[u8]]) -> Vec<u8> {
    let mut rw = StreamingBodyRewriter::new(secrets, host);
    let mut out = Vec::new();
    for c in chunks {
        rw.push(c, &mut out).expect("no violation in authorized rewrite");
    }
    rw.finish(&mut out);
    out
}

const PH: &str = "psbx-sec-0123456789abcdef01234567"; // 33 chars
const VAL: &str = "sk-live-secret";

#[test]
fn body_rewriter_replaces_placeholder_in_one_chunk() {
    let secrets = vec![secret("OPENAI_KEY", VAL, PH, &["api.openai.com"])];
    let body = format!("grant_type=client_credentials&key={PH}&scope=read").into_bytes();
    let out = rewrite_body(&secrets, "api.openai.com", &[&body]);
    let expected = format!("grant_type=client_credentials&key={VAL}&scope=read");
    assert_eq!(String::from_utf8(out).unwrap(), expected);
}

#[test]
fn body_rewriter_is_chunk_boundary_safe_at_every_split() {
    // A placeholder split across any chunk boundary must still be rewritten
    // exactly once (bounded carry, no partial emission).
    let secrets = vec![secret("OPENAI_KEY", VAL, PH, &["api.openai.com"])];
    let body = format!("a={PH}&b={PH}&c=plain&d={PH}").into_bytes();
    let mut rewritten: Option<Vec<u8>> = None;
    for split in 0..=body.len() {
        let (l, r) = body.split_at(split);
        let out = rewrite_body(&secrets, "api.openai.com", &[l, r]);
        if let Some(prev) = &rewritten {
            assert_eq!(&out, prev, "split at {split} differs");
        }
        rewritten = Some(out);
    }
    let all_ph = rewritten.unwrap();
    let text = String::from_utf8(all_ph).unwrap();
    assert_eq!(text.matches(VAL).count(), 3);
    assert!(!text.contains(PH));
}

#[test]
fn body_rewriter_handles_finer_grained_chunking() {
    let secrets = vec![secret("OPENAI_KEY", VAL, PH, &["api.openai.com"])];
    let body = format!("prefix[{PH}]suffix").into_bytes();
    // Feed one byte at a time — the hardest segmentation.
    let mut rw = StreamingBodyRewriter::new(&secrets, "api.openai.com");
    let mut out = Vec::new();
    for b in &body {
        rw.push(std::slice::from_ref(b), &mut out).unwrap();
    }
    rw.finish(&mut out);
    assert_eq!(String::from_utf8(out).unwrap(), "prefix[sk-live-secret]suffix");
}

#[test]
fn body_rewriter_rejects_unauthorized_host() {
    let secrets = vec![secret("OPENAI_KEY", VAL, PH, &["api.openai.com"])];
    let body = format!("key={PH}").into_bytes();
    let mut rw = StreamingBodyRewriter::new(&secrets, "evil.example");
    let mut out = Vec::new();
    let err = rw.push(&body, &mut out).unwrap_err();
    assert_eq!(err, PlaceholderViolation { env_names: vec!["OPENAI_KEY".to_string()] });
    // Only the placeholder-free prefix was emitted; the violating
    // placeholder itself (and no secret value) ever left the rewriter.
    let emitted = String::from_utf8_lossy(&out).to_string();
    assert_eq!(emitted, "key=");
    assert!(!emitted.contains(PH));
    assert!(!emitted.contains(VAL));
}

#[test]
fn body_rewriter_violation_in_later_chunk_still_fails() {
    let secrets = vec![secret("OPENAI_KEY", VAL, PH, &["api.openai.com"])];
    let secret_split: &[&[u8]] = &[&PH.as_bytes()[..PH.len() - 4], &PH.as_bytes()[PH.len() - 4..]];
    let mut rw = StreamingBodyRewriter::new(&secrets, "bad.host");
    let mut out = Vec::new();
    assert!(rw.push(secret_split[0], &mut out).is_ok());
    // The carried prefix can still complete into a violation.
    let err = rw.push(secret_split[1], &mut out).unwrap_err();
    assert_eq!(err.env_names, vec!["OPENAI_KEY".to_string()]);
}

#[test]
fn body_rewriter_emits_carry_literally_at_eof() {
    let secrets = vec![secret("OPENAI_KEY", VAL, PH, &["api.openai.com"])];
    // Body ends mid-placeholder: EOF means it can never complete.
    let truncated = &PH.as_bytes()[..PH.len() - 6];
    let mut rw = StreamingBodyRewriter::new(&secrets, "api.openai.com");
    let mut out = Vec::new();
    rw.push(b"begin:", &mut out).unwrap();
    rw.push(truncated, &mut out).unwrap();
    rw.finish(&mut out);
    let emitted = String::from_utf8(out).unwrap();
    assert_eq!(emitted, format!("begin:{}", String::from_utf8_lossy(truncated)));
}

#[test]
fn body_rewriter_passthrough_without_secrets_or_placeholders() {
    let empty: Vec<ResolvedSecret> = vec![];
    assert_eq!(rewrite_body(&empty, "x.example", &[b"no secrets"]), b"no secrets");
    let secrets = vec![secret("OPENAI_KEY", VAL, PH, &["api.openai.com"])];
    let plain = b"plain text without any placeholder".to_vec();
    assert_eq!(rewrite_body(&secrets, "api.openai.com", &[&plain]), plain);
    // Multiple secrets in one body, both rewritten.
    let s2 = vec![
        secret("A_KEY", "val-a", "psbx-sec-aaa", &["h.example"]),
        secret("B_KEY", "val-b", "psbx-sec-bbb", &["h.example"]),
    ];
    let out = rewrite_body(&s2, "h.example", &[b"a=psbx-sec-aaa b=psbx-sec-bbb"]);
    assert_eq!(String::from_utf8(out).unwrap(), "a=val-a b=val-b");
}
