//! Upstream proxy chaining: `parseUpstreamProxy`, `parseUpstreamNoProxy` and
//! `matchesUpstreamNoProxy` (oracle `sandbox/src/config.ts:212-316`).
//!
//! M-06 (REVIEW-2026-12-28): the parsers themselves live in `vb-egress`
//! (the single oracle-faithful stack shared with the worker boot path —
//! config-load must accept exactly what the runtime accepts; the two
//! divergent parsers WERE the review finding: configs accepted here failed
//! at worker boot, and vice versa). This module is the thin `vb-config`
//! facade: it keeps the `ConfigError` return shape the loader/validator
//! uses, handles the `Value`-level inputs the oracle would raise `TypeError`
//! on, and re-exports the parsed types.
//!
//! Documented divergences (inherited from `vb-egress`, listed in its module
//! docs): non-ASCII (IDNA/punycode) hosts are rejected as invalid URLs;
//! percent-escapes in domain hosts are rejected (`%` is a forbidden host
//! char); non-http schemes are reported without fully parsing their
//! authority. Here additionally: `parseUpstreamNoProxy` accepts only
//! strings / string arrays — a non-string entry or spec throws a JS
//! `TypeError` in the oracle, while here it fails closed with a clear
//! `ConfigError`.

use crate::error::ConfigError;
use crate::js::to_display_string;
use vb_model::json::Value;

pub use vb_egress::no_proxy::{
    matches_upstream_no_proxy, CidrRule, NoProxyError, UpstreamNoProxySet,
};
pub use vb_egress::upstream::{UpstreamProxy, UpstreamProxyError};

/// Loopback entries that are always direct (cannot be overridden) — the
/// oracle's `UPSTREAM_NO_PROXY_LOOPBACK`, kept under its oracle name for
/// the vb-config API surface.
pub const UPSTREAM_NO_PROXY_LOOPBACK: &str = vb_egress::no_proxy::LOOPBACK_NO_PROXY;

/// Oracle `parseUpstreamProxy(url)`: parse an `http://[user:pass@]host:port`
/// upstream proxy URL. Delegates to the shared faithful WHATWG parser; the
/// error message is carried through verbatim (including the bare
/// "URI malformed" for credential decode failures, which the oracle's
/// uncaught `URIError` produces).
pub fn parse_upstream_proxy(url: &str) -> Result<UpstreamProxy, ConfigError> {
    vb_egress::upstream::parse_upstream_proxy(url).map_err(|e| ConfigError::new(e.to_string()))
}

/// Oracle `parseUpstreamNoProxy(spec)`: parse a no_proxy-style exception
/// list (string or string array) for upstream chaining. Delegates to the
/// shared faithful parser; non-string entries/specs fail closed with a
/// clear message (oracle: `TypeError`).
pub fn parse_upstream_no_proxy(spec: &Value) -> Result<UpstreamNoProxySet, ConfigError> {
    let result = match spec {
        Value::Str(s) => vb_egress::no_proxy::parse_upstream_no_proxy(s),
        Value::Arr(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Value::Str(s) => out.push(s.clone()),
                    // Oracle: `entryRaw.trim()` on a non-string throws a
                    // TypeError; fail closed with a clear message instead.
                    other => {
                        return Err(ConfigError::new(format!(
                            "egress.upstreamNoProxy: entries must be strings (got {})",
                            to_display_string(other)
                        )))
                    }
                }
            }
            vb_egress::no_proxy::parse_upstream_no_proxy_entries(&out)
        }
        // Oracle: `.split` on a non-string throws a TypeError; fail closed.
        other => {
            return Err(ConfigError::new(format!(
                "egress.upstreamNoProxy: expected a string or string array (got {})",
                to_display_string(other)
            )))
        }
    };
    result.map_err(|e| ConfigError::new(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use vb_egress::ip::{format_ip, IpFamily};
    use vb_model::json::parse;

    fn proxy(url: &str) -> UpstreamProxy {
        parse_upstream_proxy(url).unwrap_or_else(|e| panic!("{url} should parse: {}", e.message()))
    }

    // M-06 equivalence evidence: the oracle vectors from
    // sandbox/test/config.unit.ts now run through the SHARED vb-egress
    // parser (the worker boots the very same code), so config-load and
    // runtime cannot diverge on these inputs anymore.

    #[test]
    fn parse_upstream_proxy_matches_oracle_vectors() {
        let up = proxy("http://user:p%40ss@proxy.corp.example:8080");
        assert_eq!(up.host, "proxy.corp.example");
        assert_eq!(up.port, 8080);
        assert_eq!(
            up.auth_header.as_deref(),
            Some("Basic dXNlcjpwQHNz"),
            "Basic base64(\"user:p@ss\")"
        );

        let up2 = proxy("http://proxy.corp.example");
        assert_eq!(up2.port, 80);
        assert_eq!(up2.auth_header, None);

        // Invalid URLs / protocols.
        assert!(parse_upstream_proxy("https://proxy.corp.example")
            .unwrap_err()
            .message()
            .contains("http://"));
        assert!(parse_upstream_proxy("not a url").unwrap_err().message().contains("invalid URL"));
        assert!(parse_upstream_proxy("http://").unwrap_err().message().contains("egress.upstreamProxy"));
        assert!(parse_upstream_proxy("socks5://proxy:1080")
            .unwrap_err()
            .message()
            .contains("http://"));
    }

    #[test]
    fn parse_upstream_proxy_url_shapes() {
        // WHATWG behaviors mirrored (see vb-egress/src/upstream.rs).
        assert_eq!(proxy("HTTP://EXAMPLE.COM").host, "example.com");
        assert_eq!(proxy("http://example.com:0").port, 80); // parseInt||80
        assert_eq!(proxy("http://example.com:0080").port, 80);
        assert_eq!(proxy("http://example.com:0000").port, 80);
        assert_eq!(proxy("http://example.com:").port, 80);
        assert_eq!(proxy("http:proxy.corp.example:8080").host, "proxy.corp.example");
        assert_eq!(proxy("http:///proxy.corp.example").host, "proxy.corp.example");
        // Path/query/fragment terminate the authority.
        assert_eq!(proxy("http://proxy.corp.example/p?x#y").host, "proxy.corp.example");
        // WHATWG IPv4-number hosts.
        assert_eq!(proxy("http://127.300:80").host, "127.0.1.44");
        assert_eq!(proxy("http://0x7f.1").host, "127.0.0.1");
        // Bracketed IPv6, serialized compressed — WHATWG `hostname` KEEPS
        // the brackets (probed: Node 24 returns "[::1]").
        assert_eq!(proxy("http://[::1]:8080").host, "[::1]");
        assert_eq!(proxy("http://[fe80::1]:80").host, "[fe80::1]");
        assert!(parse_upstream_proxy("http://[::ffff:127.300]").is_err());
        // Empty userinfo → no auth header; password-only creds; empty
        // username AND password → no auth header (oracle falsy check).
        assert_eq!(proxy("http://@example.com").auth_header, None);
        assert_eq!(proxy("http://:@example.com").auth_header, None);
        let up = proxy("http://:pw@example.com");
        assert_eq!(up.auth_header.as_deref(), Some("Basic OnB3"));
        // Password may contain colons (split at FIRST colon).
        let up = proxy("http://user:pa:ss@example.com");
        assert_eq!(up.auth_header.as_deref(), Some("Basic dXNlcjpwYTpzcw=="));
        // The URL password getter stays percent-encoded (probed); the
        // oracle's decodeURIComponent decodes exactly once.
        let up = proxy("http://user:p%2540ss@example.com");
        assert_eq!(up.auth_header.as_deref(), Some("Basic dXNlcjpwJTQwc3M="));
        // Tab/newline stripping (WHATWG removes them everywhere).
        assert_eq!(proxy("http://pro\nxy\t.corp.example").host, "proxy.corp.example");
        // Leading/trailing C0/space trimming (M-06: this input used to be
        // accepted here but rejected at worker boot — now identical).
        assert_eq!(proxy("  http://proxy.corp.example  ").host, "proxy.corp.example");
    }

    #[test]
    fn parse_upstream_proxy_failures() {
        // "http:x" → authority "x" (special-authority slash skipping).
        assert_eq!(proxy("http:x").host, "x");
        for bad in [
            "not a url",
            "http://",
            "http:// ",       // empty after trim
            "http://:8080",   // empty host
            "http://[]",      // empty IPv6
            "http://[::1",    // unterminated bracket
            "http://[::1]x",  // junk after bracket
            "http://example.com:80x", // non-digit port
            "http://example.com:65536", // port overflow
            "http://1.2.3.4.5",       // >4 IPv4 parts
            "http://exa mple.com",    // space in host
            "http://foo%bar.com",     // % is a forbidden host char (probe)
            "1.2.3.4",                  // no scheme
            "://x",                     // no scheme
            "9http://x",                // scheme must start alpha
        ] {
            assert!(
                parse_upstream_proxy(bad).is_err(),
                "expected invalid URL for {bad:?}"
            );
        }
        // URIError surface for malformed percent-escapes in credentials:
        // the bare JS message, unwrapped (the oracle does not wrap it).
        let err = parse_upstream_proxy("http://us%zz:er@example.com").unwrap_err();
        assert_eq!(err.message(), "URI malformed");
    }

    #[test]
    fn parse_no_proxy_matches_oracle_vectors() {
        // sandbox/test/config.unit.ts:126 vector. M-06: CIDR entries are
        // now `CidrRule { family, prefix: IpValue, bits }` (the vb-egress
        // shape vb-proxy/vb-workerd consume); the prefix re-serializes via
        // `format_ip` for comparison.
        let np = parse_upstream_no_proxy(&parse(
            "\"localhost, .corp.example , 192.168.10.28, 127.0.0.0/8, fe80::/10\"",
        )
        .unwrap())
        .unwrap();
        assert!(!np.wildcard);
        assert_eq!(np.domains, vec!["localhost".to_string(), "corp.example".to_string()]);
        assert_eq!(np.ips, vec!["192.168.10.28".to_string()]);
        assert_eq!(np.cidrs.len(), 2);
        assert_eq!(np.cidrs[0].family, IpFamily::V4);
        assert_eq!(format_ip(&np.cidrs[0].prefix), "127.0.0.0");
        assert_eq!(np.cidrs[0].bits, 8);
        assert_eq!(np.cidrs[1].family, IpFamily::V6);
        assert_eq!(format_ip(&np.cidrs[1].prefix), "fe80:0:0:0:0:0:0:0");
        assert_eq!(np.cidrs[1].bits, 10);

        // Array form + bracketed IPv6 + wildcard.
        let np2 = parse_upstream_no_proxy(&parse(r#"["web.internal", "192.168.0.0/16"]"#).unwrap()).unwrap();
        assert_eq!(np2.domains, vec!["web.internal".to_string()]);
        assert_eq!(np2.cidrs.len(), 1);
        let np3 = parse_upstream_no_proxy(&parse("\"[::1]\"").unwrap()).unwrap();
        assert_eq!(np3.ips, vec!["::1".to_string()]);
        // M-06: "*" sets the dedicated wildcard flag (the re-serialization
        // in EgressConfigInput emits "*" first; behavior-identical).
        let np4 = parse_upstream_no_proxy(&parse("\"*\"").unwrap()).unwrap();
        assert!(np4.wildcard);
        assert!(np4.domains.is_empty());
        // Empty entries collapse (oracle: `if (!entry) continue`).
        let np5 = parse_upstream_no_proxy(&parse("\" , , \"").unwrap()).unwrap();
        assert_eq!(np5, UpstreamNoProxySet::default());
    }

    #[test]
    fn parse_no_proxy_errors() {
        let err = |spec: &str| {
            parse_upstream_no_proxy(&parse(&format!("\"{spec}\"")).unwrap())
                .unwrap_err()
                .message()
                .to_string()
        };
        assert!(err("10.0.0.0/64").contains("exceeds /32 for IPv4"));
        assert!(err("fe80::/129").contains("exceeds /128 for IPv6"));
        // The oracle splits string specs on /[,\s]+/: "not a host!" becomes
        // entries "not", "a", "host!"; the first bad entry is quoted.
        assert!(err("not a host!").contains("invalid host entry 'host!'"));
        assert!(err("1.2.3.4/-1").contains("invalid CIDR '1.2.3.4/-1'"));
        assert!(err("1.2.3.4/xx").contains("invalid CIDR"));
        // Error text quotes the ORIGINAL trimmed entry (not lowercased).
        assert!(err("1.2.3.4/xx").contains("'1.2.3.4/xx'"));
        // M-06: node-gated IP recognition — leading-zero IPv4 is a hostname,
        // never a CIDR prefix.
        assert!(err("01.2.3.4/8").contains("invalid CIDR '01.2.3.4/8'"));
        // Non-string entries fail closed (oracle: TypeError).
        assert!(parse_upstream_no_proxy(&parse("[5]").unwrap()).is_err());
        assert!(parse_upstream_no_proxy(&parse("5").unwrap()).is_err());
    }

    #[test]
    fn matches_no_proxy_semantics() {
        // Vectors from sandbox/test/config.unit.ts:126-150.
        let np = parse_upstream_no_proxy(&parse(
            "\"localhost, .corp.example , 192.168.10.28, 127.0.0.0/8, fe80::/10\"",
        )
        .unwrap())
        .unwrap();
        assert!(matches_upstream_no_proxy("svc.corp.example", &np));
        assert!(matches_upstream_no_proxy("corp.example", &np));
        assert!(matches_upstream_no_proxy("CORP.EXAMPLE:8080", &np));
        assert!(!matches_upstream_no_proxy("notcorp.example", &np));
        let np2 = parse_upstream_no_proxy(&parse("\"registry.internal\"").unwrap()).unwrap();
        assert!(matches_upstream_no_proxy("registry.internal", &np2));
        assert!(matches_upstream_no_proxy("mirror.registry.internal", &np2));
        assert!(!matches_upstream_no_proxy("registryXinternal", &np2));
        assert!(matches_upstream_no_proxy("192.168.10.28", &np));
        assert!(matches_upstream_no_proxy("127.200.1.2", &np));
        assert!(!matches_upstream_no_proxy("128.0.0.1", &np));
        assert!(matches_upstream_no_proxy("fe80::1234", &np));
        assert!(!matches_upstream_no_proxy("fec0::1", &np));
        assert!(matches_upstream_no_proxy(
            "[::1]:8081",
            &parse_upstream_no_proxy(&parse("\"::1\"").unwrap()).unwrap()
        ));
        // M-06: match-time gate is node-gated — "01.2.3.4" is a hostname
        // and must not match 1.0.0.0/8.
        let np3 = parse_upstream_no_proxy(&parse("\"1.0.0.0/8\"").unwrap()).unwrap();
        assert!(!matches_upstream_no_proxy("01.2.3.4", &np3));
        assert!(matches_upstream_no_proxy("1.2.3.4", &np3));
        // Loopback default.
        let loopback =
            parse_upstream_no_proxy(&parse(&format!("\"{UPSTREAM_NO_PROXY_LOOPBACK}\"")).unwrap()).unwrap();
        assert!(matches_upstream_no_proxy("localhost", &loopback));
        assert!(matches_upstream_no_proxy("127.0.0.1", &loopback));
        assert!(matches_upstream_no_proxy("[::1]", &loopback));
        assert!(!matches_upstream_no_proxy("example.com", &loopback));
        // Wildcard.
        let star = parse_upstream_no_proxy(&parse("\"*\"").unwrap()).unwrap();
        assert!(matches_upstream_no_proxy("anything.example", &star));
    }

    #[test]
    fn cidr_bits_use_js_number_coercion() {
        // Number("0x10") === 16 → valid /16.
        let np = parse_upstream_no_proxy(&parse("\"10.0.0.0/0x10\"").unwrap()).unwrap();
        assert_eq!(np.cidrs[0].bits, 16);
        // Number("") === 0 → "10.0.0.0/" is a valid /0 CIDR (oracle quirk).
        let np = parse_upstream_no_proxy(&parse("\"10.0.0.0/\"").unwrap()).unwrap();
        assert_eq!(np.cidrs[0].bits, 0);
        // Number("Infinity") is not an integer → invalid CIDR.
        assert!(parse_upstream_no_proxy(&parse("\"10.0.0.0/Infinity\"").unwrap()).is_err());
        // Bits segment ends at the next '/': "a/b/c" → bits "b".
        let np = parse_upstream_no_proxy(&parse("\"10.0.0.0/8/8\"").unwrap()).unwrap();
        assert_eq!(np.cidrs[0].bits, 8);
    }
}