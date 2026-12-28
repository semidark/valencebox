//! Upstream proxy URL parsing + base64 codec (oracle: `config.ts`
//! `parseUpstreamProxy`).
//!
//! M-06 (REVIEW-2026-12-28): assertions updated where the pre-M-06 parser
//! diverged from the WHATWG-faithful one — noted inline.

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
    // M-06: WHATWG `URL.hostname` KEEPS the brackets for IPv6 (probed:
    // Node 24 returns "[::1]"); the oracle copies `parsed.hostname`
    // verbatim, so the faithful parser does too. The pre-M-06 parser
    // stripped them.
    let p = parse_upstream_proxy("http://[::1]:3128").unwrap();
    assert_eq!(p.host, "[::1]");
    assert_eq!(p.port, 3128);
    // Compressed serialization (WHATWG re-derives the longest zero run).
    let p2 = parse_upstream_proxy("http://[0:0:0:0:0:0:0:1]:80").unwrap();
    assert_eq!(p2.host, "[::1]");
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
    // M-06: empty username AND empty password ⇒ no auth header (oracle:
    // `parsed.username || parsed.password` is falsy for both). The
    // pre-M-06 vb-config parser set "Basic Og==" here (divergence fixed by
    // the delegation).
    let p6 = parse_upstream_proxy("http://:@proxy").unwrap();
    assert_eq!(p6.auth_header, None);
}

#[test]
fn parse_whatswg_url_shapes() {
    // M-06 regression vectors: the faithful parser mirrors Node 24's
    // `new URL` on the shapes the oracle's field can carry.
    // Whitespace-padded URL (C0/space trim) — the pre-M-06 parser rejected
    // it (no "://" found after the leading spaces).
    let p = parse_upstream_proxy("  http://proxy.corp.example  ").unwrap();
    assert_eq!(p.host, "proxy.corp.example");
    // Tab/LF/CR are removed EVERYWHERE before parsing (WHATWG).
    let p = parse_upstream_proxy("http://pro\nxy\t.corp.example").unwrap();
    assert_eq!(p.host, "proxy.corp.example");
    // Special-scheme authority parsing: "http:x" and "http:///x" both give
    // host "x" (slash/backslash skipping).
    assert_eq!(parse_upstream_proxy("http:x").unwrap().host, "x");
    assert_eq!(parse_upstream_proxy("http:///proxy.corp.example").unwrap().host, "proxy.corp.example");
    // WHATWG IPv4-number hosts serialize to dotted-quad.
    assert_eq!(parse_upstream_proxy("http://127.300:80").unwrap().host, "127.0.1.44");
    assert_eq!(parse_upstream_proxy("http://0x7f.1").unwrap().host, "127.0.0.1");
    // `%` is a forbidden host char (probe: foo%bar.com is an invalid URL) —
    // the pre-M-06 parser accepted it as a plain domain.
    assert!(matches!(
        parse_upstream_proxy("http://foo%bar.com"),
        Err(UpstreamProxyError::InvalidUrl { .. })
    ));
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
    // M-06: "proxy.corp.example:8080" is a VALID WHATWG URL with a
    // non-http scheme (dots are legal scheme chars) — the oracle's
    // `new URL` succeeds and parseUpstreamProxy reports the protocol
    // mismatch. The pre-M-06 parser (looking for "://") called it an
    // invalid URL.
    assert_eq!(
        parse_upstream_proxy("proxy.corp.example:8080"),
        Err(UpstreamProxyError::NotHttp { scheme: "proxy.corp.example".into() })
    );
    // M-06: "http://" is a URL CONSTRUCTOR failure (special schemes require
    // a non-empty host) — the oracle reports "invalid URL". The
    // MissingHost variant is unreachable for special schemes now (kept for
    // oracle fidelity; it carries the original URL).
    assert!(matches!(
        parse_upstream_proxy("http://"),
        Err(UpstreamProxyError::InvalidUrl { .. })
    ));
    // M-06: InvalidPort is GONE — WHATWG rejects non-digit / > 65535 ports
    // at URL construction (InvalidUrl), matching the oracle.
    assert!(matches!(
        parse_upstream_proxy("http://h:99999"),
        Err(UpstreamProxyError::InvalidUrl { .. })
    ));
    assert!(matches!(
        parse_upstream_proxy("http://h:abc"),
        Err(UpstreamProxyError::InvalidUrl { .. })
    ));
    assert!(matches!(
        parse_upstream_proxy("http://[not-ipv6]:80"),
        Err(UpstreamProxyError::InvalidUrl { .. })
    ));
    assert_eq!(
        parse_upstream_proxy("http://us%er@proxy"),
        Err(UpstreamProxyError::BadUserinfoEscape)
    );
    // Error messages quote the oracle's phrasing.
    let e = parse_upstream_proxy("https://x").unwrap_err();
    assert!(e.to_string().starts_with("egress.upstreamProxy:"), "{e}");
    // M-06: the URIError surface is the bare JS message (the oracle does
    // not wrap it in "egress.upstreamProxy: ...").
    assert_eq!(parse_upstream_proxy("http://us%er@proxy").unwrap_err().to_string(), "URI malformed");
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