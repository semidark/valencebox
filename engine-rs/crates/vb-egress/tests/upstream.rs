//! Upstream proxy URL parsing + base64 codec (oracle: `config.ts`
//! `parseUpstreamProxy`).

use vb_egress::base64;
use vb_egress::upstream::{parse_upstream_proxy, UpstreamProxyError};

#[test]
fn parse_plain() {
    let p = parse_upstream_proxy("http://proxy.corp.example:8080").unwrap();
    assert_eq!(p.host, "proxy.corp.example");
    assert_eq!(p.port, 8080);
    assert_eq!(p.auth_header, None);
}

#[test]
fn parse_defaults_and_case() {
    let p = parse_upstream_proxy("http://Proxy.Corp.Example").unwrap();
    assert_eq!(p.host, "proxy.corp.example");
    assert_eq!(p.port, 80); // parseInt("") || 80
    let p0 = parse_upstream_proxy("http://h:0").unwrap();
    assert_eq!(p0.port, 80); // parseInt("0") || 80 — oracle quirk kept
    // Path/query/fragment irrelevant to chaining (ignored, like the oracle).
    let p2 = parse_upstream_proxy("http://h:3128/some/path?x=1").unwrap();
    assert_eq!(p2.port, 3128);
}

#[test]
fn parse_ipv6_authority() {
    let p = parse_upstream_proxy("http://[::1]:3128").unwrap();
    assert_eq!(p.host, "::1");
    assert_eq!(p.port, 3128);
}

#[test]
fn parse_credentials() {
    let p = parse_upstream_proxy("http://user:pass@proxy:3128").unwrap();
    assert_eq!(p.host, "proxy");
    assert_eq!(p.port, 3128);
    // "Basic " + base64("user:pass") — RFC 4648 known vector.
    assert_eq!(p.auth_header.as_deref(), Some("Basic dXNlcjpwYXNz"));
    // Password containing '@': userinfo splits at the LAST '@'.
    let p2 = parse_upstream_proxy("http://user:p@ss@proxy:3128").unwrap();
    assert_eq!(p2.auth_header.as_deref(), Some("Basic dXNlcjpwQHNz"));
    // Percent-decoded credentials (decodeURIComponent equivalent).
    let p3 = parse_upstream_proxy("http://us%65r:p%40ss@proxy").unwrap();
    assert_eq!(p3.auth_header.as_deref(), Some("Basic dXNlcjpwQHNz"));
    // Empty userinfo ⇒ no auth header (TS falsy checks).
    let p4 = parse_upstream_proxy("http://@proxy:3128").unwrap();
    assert_eq!(p4.auth_header, None);
    // Password-only userinfo.
    let p5 = parse_upstream_proxy("http://:secret@proxy").unwrap();
    assert_eq!(p5.auth_header.as_deref(), Some("Basic OnNlY3JldA=="));
}

#[test]
fn rejects_non_http_and_malformed() {
    assert_eq!(
        parse_upstream_proxy("https://proxy:8080"),
        Err(UpstreamProxyError::NotHttp { scheme: "https".into() })
    );
    assert_eq!(
        parse_upstream_proxy("socks5://proxy:1080"),
        Err(UpstreamProxyError::NotHttp { scheme: "socks5".into() })
    );
    assert!(matches!(
        parse_upstream_proxy("proxy.corp.example:8080"),
        Err(UpstreamProxyError::InvalidUrl { .. })
    ));
    assert!(matches!(
        parse_upstream_proxy("http://"),
        Err(UpstreamProxyError::MissingHost)
    ));
    assert!(matches!(
        parse_upstream_proxy("http://h:99999"),
        Err(UpstreamProxyError::InvalidPort { .. })
    ));
    assert!(matches!(
        parse_upstream_proxy("http://h:abc"),
        Err(UpstreamProxyError::InvalidPort { .. })
    ));
    assert!(matches!(
        parse_upstream_proxy("http://[not-ipv6]:80"),
        Err(UpstreamProxyError::InvalidUrl { .. })
    ));
    assert!(matches!(
        parse_upstream_proxy("http://us%er@proxy"),
        Err(UpstreamProxyError::BadUserinfoEscape)
    ));
    // Error messages quote the oracle's phrasing.
    let e = parse_upstream_proxy("https://x").unwrap_err();
    assert!(e.to_string().starts_with("egress.upstreamProxy:"), "{e}");
}

#[test]
fn base64_codec() {
    assert_eq!(base64::encode(b""), "");
    assert_eq!(base64::encode(b"f"), "Zg==");
    assert_eq!(base64::encode(b"foobar"), "Zm9vYmFy");
    assert_eq!(base64::decode("Zm9vYmFy").as_deref(), Some(b"foobar".as_slice()));
    // Strict: rejects what Node's tolerant decoder would accept.
    assert!(base64::decode("Zm9v!mFy").is_none());
    assert!(base64::decode("Zg").is_none());
}
