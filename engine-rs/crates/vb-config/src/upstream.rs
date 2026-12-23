//! Upstream proxy chaining: `parseUpstreamProxy`, `parseUpstreamNoProxy` and
//! `matchesUpstreamNoProxy` (oracle `sandbox/src/config.ts:212-316`).
//!
//! `parseUpstreamProxy` mirrors the WHATWG URL Standard subset that Node 24's
//! `new URL(...)` applies to `http://[user:pass@]host:port` inputs (the
//! authority `parseUpstreamProxy` relies on): tab/LF/CR removal, C0/space
//! trimming, case-insensitive scheme, special-scheme authority parsing
//! (slashes/backslash skipping, `?`/`#` termination), last-`@` userinfo
//! split, first-`:` user/password split, bracketed IPv6 (validated/serialized
//! with [`crate::ip::whatwg_ipv6_host`]), WHATWG IPv4-or-domain hosts (with
//! [`crate::ip::whatwg_ipv4_host`]), and the digit-only port rule (ports
//! above 65535 fail the URL). Credentials are decoded with
//! [`crate::js::decode_uri_component`] (the oracle's uncaught `URIError` is
//! modeled as [`ConfigError`] `"URI malformed"`).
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
//!   - `parseUpstreamNoProxy` accepts only strings / string arrays; a
//!     non-string entry or spec throws a JS `TypeError` in the oracle, while
//!     here it fails closed with a clear `ConfigError`.

use crate::error::ConfigError;
use crate::ip::{
    bigint_shr, ipv4_u32_to_string, ip_to_bigint, whatwg_ipv4_host, whatwg_ipv6_host, WhatWgIpv4,
};
use crate::js::{
    base64_encode, decode_uri_component, hostname_re, js_is_integer, js_lowercase, js_number,
    js_trim, split_comma_ws, to_display_string,
};
use vb_model::json::Value;

/// Parsed upstream proxy for host-side chaining (oracle: `UpstreamProxy`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpstreamProxy {
    /// Upstream proxy hostname (WHATWG-serialized: lowercased domain,
    /// dotted-quad IPv4, or compressed IPv6 without brackets).
    pub host: String,
    /// Upstream proxy port (default 80; `0` also maps to 80 via the
    /// oracle's `parseInt(port) || 80`).
    pub port: u16,
    /// Pre-rendered `"Basic ..."` Proxy-Authorization header value, or None.
    pub auth_header: Option<String>,
}

/// One CIDR range in a no_proxy set (oracle: `cidrs` entries).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CidrRange {
    /// Address family: 4 or 6.
    pub family: u8,
    /// The prefix as written (lowercased, brackets stripped).
    pub prefix: String,
    /// Prefix length in bits.
    pub bits: u32,
}

/// Parsed no_proxy exception set (oracle: `UpstreamNoProxySet`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UpstreamNoProxySet {
    /// Lowercase domains (leading dot stripped); match host and `*.host`.
    /// `"*"` = everything bypasses the upstream proxy.
    pub domains: Vec<String>,
    /// IP literals (lowercased, brackets stripped).
    pub ips: Vec<String>,
    /// CIDR ranges (v4 and v6).
    pub cidrs: Vec<CidrRange>,
}

/// Loopback entries that are always direct (cannot be overridden).
pub const UPSTREAM_NO_PROXY_LOOPBACK: &str = "localhost,127.0.0.0/8,::1";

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
pub fn parse_upstream_proxy(url: &str) -> Result<UpstreamProxy, ConfigError> {
    let invalid = || ConfigError::new(format!("egress.upstreamProxy: invalid URL '{url}'"));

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
        return Err(ConfigError::new(format!(
            "egress.upstreamProxy: only http:// upstream proxies are supported (got '{scheme}:')"
        )));
    }

    // Special scheme: skip any run of '/'/'\' after the colon, then the
    // authority ends at the first '/', '\' , '?' or '#'.
    let after_slashes = cleaned[colon + 1..].trim_start_matches(['/', '\\']);
    let authority = after_slashes
        .split(['/', '\\', '?', '#'])
        .next()
        .unwrap_or("");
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
        return Err(ConfigError::new(format!(
            "egress.upstreamProxy: missing host in '{url}'"
        )));
    }

    // Credentials: first ':' splits username/password; both are decoded with
    // decodeURIComponent (a URIError propagates in the oracle — modeled as a
    // ConfigError with the JS message).
    let mut auth_header = None;
    if let Some(ui) = userinfo.filter(|u| !u.is_empty()) {
        let (username, password) = match ui.find(':') {
            Some(i) => (&ui[..i], &ui[i + 1..]),
            None => (ui, ""),
        };
        let u = decode_uri_component(username).ok_or_else(|| ConfigError::new("URI malformed"))?;
        let p = decode_uri_component(password).ok_or_else(|| ConfigError::new("URI malformed"))?;
        auth_header = Some(format!("Basic {}", base64_encode(&format!("{u}:{p}"))));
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

/// Oracle `parseUpstreamNoProxy(spec)`: parse a no_proxy-style exception
/// list for upstream chaining. Throws with a clear message on malformed
/// entries (fail-closed config load).
pub fn parse_upstream_no_proxy(spec: &Value) -> Result<UpstreamNoProxySet, ConfigError> {
    let raw: Vec<String> = match spec {
        Value::Str(s) => split_comma_ws(s),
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
            out
        }
        // Oracle: `.split` on a non-string throws a TypeError; fail closed.
        other => {
            return Err(ConfigError::new(format!(
                "egress.upstreamNoProxy: expected a string or string array (got {})",
                to_display_string(other)
            )))
        }
    };

    let mut out = UpstreamNoProxySet::default();
    for entry_raw in raw {
        // entry = trim().toLowerCase(), one leading '[' and one trailing ']'
        // stripped (oracle: replace(/^\[/, "") / replace(/\]$/, "")).
        let mut entry = js_lowercase(js_trim(&entry_raw));
        if let Some(rest) = entry.strip_prefix('[') {
            entry = rest.to_string();
        }
        if let Some(rest) = entry.strip_suffix(']') {
            entry = rest.to_string();
        }
        if entry.is_empty() {
            continue;
        }
        if entry == "*" {
            out.domains.push("*".to_string());
            continue;
        }
        if let Some(slash) = entry.find('/') {
            let prefix_raw = &entry[..slash];
            // JS `entry.split("/")` destructured to [prefix, bits]: the bits
            // segment runs to the NEXT '/' (missing trailing segment is "",
            // and Number("") === 0).
            let after = &entry[slash + 1..];
            let bits_raw = match after.find('/') {
                Some(j) => &after[..j],
                None => after,
            };
            let bits = js_number(bits_raw);
            let ip = ip_to_bigint(prefix_raw);
            if ip.is_none() || !js_is_integer(bits) || bits < 0.0 {
                return Err(ConfigError::new(format!(
                    "egress.upstreamNoProxy: invalid CIDR '{}'",
                    js_trim(&entry_raw)
                )));
            }
            let family = ip.map(|n| n.family).unwrap_or(4);
            let max_bits: u32 = if family == 4 { 32 } else { 128 };
            if bits > f64::from(max_bits) {
                return Err(ConfigError::new(format!(
                    "egress.upstreamNoProxy: CIDR '{}' exceeds /{max_bits} for IPv{family}",
                    js_trim(&entry_raw)
                )));
            }
            out.cidrs.push(CidrRange {
                family,
                prefix: prefix_raw.to_string(),
                bits: bits as u32,
            });
            continue;
        }
        if ip_to_bigint(&entry).is_some() {
            out.ips.push(entry);
            continue;
        }
        let domain = entry.strip_prefix('.').unwrap_or(&entry);
        if !hostname_re(domain) {
            return Err(ConfigError::new(format!(
                "egress.upstreamNoProxy: invalid host entry '{}'",
                js_trim(&entry_raw)
            )));
        }
        out.domains.push(domain.to_string());
    }
    Ok(out)
}

/// Strip brackets/port and lowercase a host for no_proxy matching (oracle:
/// `noProxyHost`).
fn no_proxy_host(host: &str) -> String {
    let h = js_lowercase(host);
    // Bracketed IPv6 ([::1]:8080) — everything inside the brackets is the host.
    if let Some(rest) = h.strip_prefix('[') {
        return match rest.find(']') {
            Some(end) => rest[..end].to_string(),
            None => rest.to_string(),
        };
    }
    // Strip a trailing :port when present (bare IPv6 has multiple colons).
    if h.matches(':').count() == 1 {
        if let Some((head, _)) = h.split_once(':') {
            return head.to_string();
        }
    }
    h
}

/// True when `host` (host[:port], brackets allowed) must bypass the upstream
/// proxy (oracle: `matchesUpstreamNoProxy`).
pub fn matches_upstream_no_proxy(host: &str, set: &UpstreamNoProxySet) -> bool {
    if set.domains.iter().any(|d| d == "*") {
        return true;
    }
    let h = no_proxy_host(host);
    if set.ips.iter().any(|ip| ip == &h) {
        return true;
    }
    for d in &set.domains {
        if h == *d || h.ends_with(&format!(".{d}")) {
            return true;
        }
    }
    if let Some(ip) = ip_to_bigint(&h) {
        for c in &set.cidrs {
            let Some(base) = ip_to_bigint(&c.prefix) else { continue };
            if base.family != ip.family {
                continue;
            }
            let bits = if ip.family == 4 { 32 } else { 128 };
            let shift = bits - c.bits;
            if bigint_shr(ip.value, shift) == bigint_shr(base.value, shift) {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use vb_model::json::parse;

    fn proxy(url: &str) -> UpstreamProxy {
        parse_upstream_proxy(url).unwrap_or_else(|e| panic!("{url} should parse: {}", e.message()))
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
            "1.2.3.4",                  // no scheme
            "://x",                     // no scheme
            "9http://x",                // scheme must start alpha
        ] {
            assert!(
                parse_upstream_proxy(bad).is_err(),
                "expected invalid URL for {bad:?}"
            );
        }
        // URIError surface for malformed percent-escapes in credentials.
        let err = parse_upstream_proxy("http://us%zz:er@example.com").unwrap_err();
        assert_eq!(err.message(), "URI malformed");
    }

    #[test]
    fn parse_no_proxy_matches_oracle_vectors() {
        // sandbox/test/config.unit.ts:126 vector.
        let np = parse_upstream_no_proxy(&parse(
            "\"localhost, .corp.example , 192.168.10.28, 127.0.0.0/8, fe80::/10\"",
        )
        .unwrap())
        .unwrap();
        assert_eq!(np.domains, vec!["localhost".to_string(), "corp.example".to_string()]);
        assert_eq!(np.ips, vec!["192.168.10.28".to_string()]);
        assert_eq!(
            np.cidrs,
            vec![
                CidrRange { family: 4, prefix: "127.0.0.0".into(), bits: 8 },
                CidrRange { family: 6, prefix: "fe80::".into(), bits: 10 },
            ]
        );

        // Array form + bracketed IPv6 + wildcard.
        let np2 = parse_upstream_no_proxy(&parse(r#"["web.internal", "192.168.0.0/16"]"#).unwrap()).unwrap();
        assert_eq!(np2.domains, vec!["web.internal".to_string()]);
        assert_eq!(np2.cidrs.len(), 1);
        let np3 = parse_upstream_no_proxy(&parse("\"[::1]\"").unwrap()).unwrap();
        assert_eq!(np3.ips, vec!["::1".to_string()]);
        let np4 = parse_upstream_no_proxy(&parse("\"*\"").unwrap()).unwrap();
        assert_eq!(np4.domains, vec!["*".to_string()]);
        // Empty entries collapse.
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
        assert!(matches_upstream_no_proxy("[::1]:8081", &parse_upstream_no_proxy(&parse("\"::1\"").unwrap()).unwrap()));
        // Loopback default.
        let loopback = parse_upstream_no_proxy(&parse(&format!("\"{UPSTREAM_NO_PROXY_LOOPBACK}\"")).unwrap()).unwrap();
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