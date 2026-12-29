//! Upstream (corporate/parent) HTTP proxy URL parsing — M-06 consolidation:
//! this is the SINGLE oracle-faithful `parseUpstreamProxy` (oracle:
//! `config.ts` `parseUpstreamProxy`, WHATWG URL subset). `vb-config`
//! delegates here (REVIEW-2026-12-28 M-06), so config-load and worker-boot
//! accept exactly the same URLs.
//!
//! Only `http://` CONNECT proxies are supported; everything else fails
//! closed (`validateNetworkConfig` parses eagerly at config load so a bad
//! URL aborts startup instead of failing on first request).
//!
//! The parser mirrors the WHATWG URL Standard subset that Node 24's
//! `new URL(...)` applies to `http://[user:pass@]host:port` inputs: tab/LF/CR
//! removal, C0/space trimming, case-insensitive scheme, special-scheme
//! authority parsing (slashes/backslash skipping, `?`/`#` termination),
//! last-`@` userinfo split, first-`:` user/password split, bracketed IPv6
//! (validated/serialized with [`crate::ip::whatwg_ipv6_host`]), WHATWG
//! IPv4-or-domain hosts (with [`crate::ip::whatwg_ipv4_host`]), and the
//! digit-only port rule (ports above 65535 fail the URL). Credentials are
//! decoded with [`crate::js::decode_uri_component`] (the oracle's uncaught
//! `URIError` is modeled as [`UpstreamProxyError::BadUserinfoEscape`], whose
//! message is the JS `URIError` text "URI malformed").
//!
//! Documented divergences (zero-deps, realistic-input scope):
//!   - Non-ASCII (IDNA/punycode) hosts are rejected as invalid URLs instead
//!     of being punycoded (Node would accept e.g. `bücher.example`).
//!   - Percent-escapes inside a domain host are neither IDNA-decoded nor
//!     percent-decoded; `%` is a forbidden host char (probe:
//!     `foo%bar.com` is an invalid URL), so such hosts are rejected.
//!   - Non-http schemes are reported as a protocol error without fully
//!     parsing their authority (the oracle would `new URL(...)` them first;
//!     a malformed non-http URL could surface as "invalid URL" there).
//!
//! Error-shape changes vs. the pre-M-06 parser (all fail-closed):
//!   - `InvalidPort` is GONE — a WHATWG URL parse failure of the port is an
//!     [`UpstreamProxyError::InvalidUrl`] (the oracle's `new URL` rejects
//!     non-digit / > 65535 ports at construction).
//!   - [`UpstreamProxyError::MissingHost`] carries the original URL
//!     (oracle text: `missing host in '<url>'`).
//!   - [`UpstreamProxyError::BadUserinfoEscape`] renders the bare JS
//!     `URIError` message "URI malformed" (the oracle does not wrap it).

use alloc::format;
use alloc::string::{String, ToString};
use core::fmt;

use crate::base64;
use crate::ip::{ipv4_u32_to_string, whatwg_ipv4_host, whatwg_ipv6_host, WhatWgIpv4};
use crate::js::{decode_uri_component, js_lowercase};

/// Parsed upstream proxy (`config.ts` `UpstreamProxy`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpstreamProxy {
    /// Upstream proxy hostname (WHATWG-serialized: lowercased domain,
    /// dotted-quad IPv4, or bracketed compressed IPv6 — Node 24's
    /// `URL.hostname` KEEPS the brackets for IPv6, probed).
    pub host: String,
    /// Upstream proxy port (default 80; `0` also maps to 80 via the
    /// oracle's `parseInt(port) || 80`).
    pub port: u16,
    /// Pre-rendered `"Basic ..."` Proxy-Authorization header value, or None.
    pub auth_header: Option<String>,
}

/// Fail-closed parse errors (message shapes mirror the TS throws;
/// [`UpstreamProxyError::BadUserinfoEscape`] mirrors the uncaught JS
/// `URIError`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpstreamProxyError {
    /// Not a parseable absolute URL at all (TS: `invalid URL '<url>'`).
    /// WHATWG port failures (non-digits, > 65535) land here too — the
    /// oracle's `new URL` rejects them at construction.
    InvalidUrl { url: String },
    /// Parsed but not `http:` (TS: `only http:// upstream proxies are …`).
    NotHttp { scheme: String },
    /// `http://` with no host (TS: `missing host in '<url>'`).
    MissingHost { url: String },
    /// Percent-escape in the userinfo was malformed or not valid UTF-8
    /// (JS `URIError: URI malformed`, which the oracle lets propagate).
    BadUserinfoEscape,
}

impl fmt::Display for UpstreamProxyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            UpstreamProxyError::InvalidUrl { url } => write!(f, "egress.upstreamProxy: invalid URL '{url}'"),
            UpstreamProxyError::NotHttp { scheme } => write!(
                f,
                "egress.upstreamProxy: only http:// upstream proxies are supported (got '{scheme}:')"
            ),
            UpstreamProxyError::MissingHost { url } => write!(f, "egress.upstreamProxy: missing host in '{url}'"),
            // The oracle does not wrap the URIError from decodeURIComponent.
            UpstreamProxyError::BadUserinfoEscape => f.write_str("URI malformed"),
        }
    }
}

/// WHATWG "forbidden host code points" (subset relevant to ASCII input),
/// plus Node 24 probe findings: `%`, DEL and non-ASCII make the host
/// invalid; everything else printable-ASCII is kept verbatim as a domain
/// (non-ASCII is rejected — see module docs). `#`, `/`, `:`, `?`, `@`,
/// `\` terminate the authority before host parsing, so they cannot
/// actually reach here.
fn forbidden_host_char(c: char) -> bool {
    (c as u32) <= 0x20
        || c == '\u{7f}'
        || !c.is_ascii()
        || matches!(
            c,
            '%' | '#' | '/' | ':' | '<' | '>' | '?' | '@' | '[' | '\\' | ']' | '^' | '|'
        )
}

/// Oracle `parseUpstreamProxy(url)`: parse an `http://[user:pass@]host:port`
/// upstream proxy URL. Only http CONNECT proxies are supported.
pub fn parse_upstream_proxy(url: &str) -> Result<UpstreamProxy, UpstreamProxyError> {
    let invalid = || UpstreamProxyError::InvalidUrl { url: url.to_string() };

    // WHATWG preprocessing: strip ALL tab/LF/CR, then leading/trailing
    // C0-control-or-space.
    let squashed: String = url
        .chars()
        .filter(|c| !matches!(c, '\t' | '\n' | '\r'))
        .collect();
    let cleaned = squashed.trim_matches(|c: char| (c as u32) <= 0x20);

    // Scheme: ASCII alpha, then [alnum/+/-/.]*, then ':'.
    let colon = match scheme_colon(cleaned) {
        Some(i) => i,
        None => return Err(invalid()),
    };
    let scheme = cleaned[..colon].to_ascii_lowercase();
    if scheme != "http" {
        // The oracle's URL succeeded (or failed — see module docs); the
        // protocol always renders with its trailing colon.
        return Err(UpstreamProxyError::NotHttp { scheme });
    }

    // Special scheme: skip any run of '/'/'\' after the colon, then the
    // authority ends at the first '/', '\' , '?' or '#'.
    let after_slashes = cleaned[colon + 1..].trim_start_matches(['/', '\\']);
    let authority = after_slashes.split(['/', '\\', '?', '#']).next().unwrap_or("");
    if authority.is_empty() {
        // Special schemes require a non-empty host ("http://" is a URL
        // constructor failure, which the oracle reports as invalid URL).
        return Err(invalid());
    }

    // Userinfo: split at the LAST '@' in the authority.
    let (userinfo, hostport) = match authority.rfind('@') {
        Some(i) => (Some(&authority[..i]), &authority[i + 1..]),
        None => (None, authority),
    };

    // Host (and optional port).
    let hostname: String;
    let port_str: Option<&str>;
    if let Some(rest) = hostport.strip_prefix('[') {
        let bracket_end = rest.find(']').ok_or_else(invalid)?;
        let serialized = whatwg_ipv6_host(&rest[..bracket_end]).ok_or_else(invalid)?;
        // WHATWG `hostname` keeps the brackets for IPv6 (probed: Node 24
        // returns "[::1]"), and the oracle copies `parsed.hostname` verbatim.
        let serialized = format!("[{serialized}]");
        let tail = &rest[bracket_end + 1..];
        port_str = match tail.strip_prefix(':') {
            Some(p) => Some(p),
            None if tail.is_empty() => None,
            None => return Err(invalid()),
        };
        hostname = serialized;
    } else {
        let (h, p) = match hostport.find(':') {
            Some(i) => (&hostport[..i], Some(&hostport[i + 1..])),
            None => (hostport, None),
        };
        port_str = p;
        if h.is_empty() {
            return Err(invalid());
        }
        // WHATWG: try IPv4-number parsing; a domain fallback is a domain;
        // a hard failure invalidates the URL.
        match whatwg_ipv4_host(h) {
            WhatWgIpv4::Success(v) => hostname = ipv4_u32_to_string(v),
            WhatWgIpv4::DomainFallback => {
                let lower = js_lowercase(h);
                if lower.chars().any(forbidden_host_char) {
                    return Err(invalid());
                }
                hostname = lower;
            }
            WhatWgIpv4::HardFail => return Err(invalid()),
        }
    }

    // Port: digits only (empty allowed); > 65535 fails the URL. The oracle
    // then applies `parseInt(port) || 80` (so "0"/"000000"/"" → 80; probes:
    // "000000" parses to 0, "65536"/"123456"/"8x"/" 80" fail the URL).
    let port: u16 = match port_str {
        None => 80,
        Some(p) => {
            if !p.chars().all(|c| c.is_ascii_digit()) {
                return Err(invalid());
            }
            let mut v: u64 = 0;
            for c in p.bytes() {
                v = v * 10 + u64::from(c - b'0');
                if v > 65535 {
                    return Err(invalid());
                }
            }
            if v == 0 {
                80
            } else {
                v as u16
            }
        }
    };

    if hostname.is_empty() {
        // Unreachable for special schemes (empty host fails above); kept for
        // oracle fidelity (`if (!parsed.hostname)`).
        return Err(UpstreamProxyError::MissingHost { url: url.to_string() });
    }

    // Credentials: first ':' splits username/password; both are decoded with
    // decodeURIComponent (a URIError propagates in the oracle — modeled as
    // BadUserinfoEscape with the JS message). The auth header is set only
    // when username OR password is non-empty (oracle: `parsed.username ||
    // parsed.password`; a non-empty encoded string always decodes to a
    // non-empty one, so checking after decoding is equivalent).
    let mut auth_header = None;
    if let Some(ui) = userinfo {
        let (username, password) = match ui.find(':') {
            Some(i) => (&ui[..i], &ui[i + 1..]),
            None => (ui, ""),
        };
        let u = decode_uri_component(username).ok_or(UpstreamProxyError::BadUserinfoEscape)?;
        let p = decode_uri_component(password).ok_or(UpstreamProxyError::BadUserinfoEscape)?;
        if !u.is_empty() || !p.is_empty() {
            auth_header = Some(format!("Basic {}", base64::encode(format!("{u}:{p}").as_bytes())));
        }
    }

    Ok(UpstreamProxy { host: hostname, port, auth_header })
}

/// Index of the `:` terminating a syntactically valid URL scheme, or None.
fn scheme_colon(s: &str) -> Option<usize> {
    let mut chars = s.char_indices();
    let (_, first) = chars.next()?;
    if !first.is_ascii_alphabetic() {
        return None;
    }
    for (i, c) in chars {
        if c == ':' {
            return Some(i);
        }
        if !(c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')) {
            return None;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proxy(url: &str) -> UpstreamProxy {
        parse_upstream_proxy(url).unwrap_or_else(|e| panic!("{url} should parse: {e}"))
    }

    #[test]
    fn parse_upstream_proxy_matches_oracle_vectors() {
        // Vectors from sandbox/test/config.unit.ts.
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
            .to_string()
            .contains("http://"));
        assert!(parse_upstream_proxy("not a url").unwrap_err().to_string().contains("invalid URL"));
        assert!(parse_upstream_proxy("http://").unwrap_err().to_string().contains("egress.upstreamProxy"));
        assert!(parse_upstream_proxy("socks5://proxy:1080")
            .unwrap_err()
            .to_string()
            .contains("http://"));
    }

    #[test]
    fn parse_upstream_proxy_url_shapes() {
        // WHATWG behaviors mirrored.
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
        // Empty userinfo → no auth header; password-only creds.
        assert_eq!(proxy("http://@example.com").auth_header, None);
        let up = proxy("http://:pw@example.com");
        assert_eq!(up.auth_header.as_deref(), Some("Basic OnB3"));
        // Empty username AND empty password → no auth header (oracle:
        // `parsed.username || parsed.password` is falsy for both).
        assert_eq!(proxy("http://:@example.com").auth_header, None);
        // Password may contain colons (split at FIRST colon).
        let up = proxy("http://user:pa:ss@example.com");
        assert_eq!(up.auth_header.as_deref(), Some("Basic dXNlcjpwYTpzcw=="));
        // The URL password getter stays percent-encoded (probed); the
        // oracle's decodeURIComponent decodes exactly once.
        let up = proxy("http://user:p%2540ss@example.com");
        assert_eq!(up.auth_header.as_deref(), Some("Basic dXNlcjpwJTQwc3M="));
        // Tab/newline stripping (WHATWG removes them everywhere).
        assert_eq!(proxy("http://pro\nxy\t.corp.example").host, "proxy.corp.example");
        // Leading/trailing C0/space trimming.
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
        assert_eq!(err.to_string(), "URI malformed");
        assert_eq!(err, UpstreamProxyError::BadUserinfoEscape);
    }

    #[test]
    fn error_display_shapes() {
        // Oracle error texts (config.ts parseUpstreamProxy throws).
        assert_eq!(
            UpstreamProxyError::InvalidUrl { url: "x".into() }.to_string(),
            "egress.upstreamProxy: invalid URL 'x'"
        );
        assert_eq!(
            UpstreamProxyError::NotHttp { scheme: "https".into() }.to_string(),
            "egress.upstreamProxy: only http:// upstream proxies are supported (got 'https:')"
        );
        assert_eq!(
            UpstreamProxyError::MissingHost { url: "http://".into() }.to_string(),
            "egress.upstreamProxy: missing host in 'http://'"
        );
        assert_eq!(UpstreamProxyError::BadUserinfoEscape.to_string(), "URI malformed");
        // M-06: port failures are InvalidUrl now (InvalidPort is gone).
        assert!(matches!(
            parse_upstream_proxy("http://h:abc"),
            Err(UpstreamProxyError::InvalidUrl { .. })
        ));
        assert!(matches!(
            parse_upstream_proxy("http://h:99999"),
            Err(UpstreamProxyError::InvalidUrl { .. })
        ));
        assert!(matches!(
            parse_upstream_proxy("http://"),
            Err(UpstreamProxyError::InvalidUrl { .. })
        ));
    }
}