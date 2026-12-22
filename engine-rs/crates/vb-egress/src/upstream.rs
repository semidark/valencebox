//! Upstream (corporate/parent) HTTP proxy URL parsing — pure port of
//! `config.ts` `parseUpstreamProxy` and its `UpstreamProxy` type.
//!
//! Only `http://` CONNECT proxies are supported; everything else fails
//! closed (`validateNetworkConfig` parses eagerly at config load so a bad
//! URL aborts startup instead of failing on first request).
//!
//! The TS oracle delegates to WHATWG `new URL`; this is a hand-rolled strict
//! parser covering the shapes the oracle accepts for this field (authority +
//! optional userinfo, optional port, ignored path). Differences are noted on
//! each error variant and are all fail-closed (rejects where the oracle may
//! have coerced).

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::fmt;

use crate::{base64, ip::parse_ipv6};

/// Parsed upstream proxy (`config.ts` `UpstreamProxy`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpstreamProxy {
    /// Upstream proxy hostname (lowercased; IPv6 kept bracketed-free).
    pub host: String,
    /// Upstream proxy port (empty URL port ⇒ 80, mirroring `parseInt(...) || 80`).
    pub port: u16,
    /// Pre-rendered `"Basic …"` Proxy-Authorization value, or `None`.
    pub auth_header: Option<String>,
}

/// Fail-closed parse errors (message shapes mirror the TS throws).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpstreamProxyError {
    /// Not a parseable absolute URL at all (TS: `invalid URL '<url>'`).
    InvalidUrl { url: String },
    /// Parsed but not `http:` (TS: `only http:// upstream proxies are …`).
    NotHttp { scheme: String },
    /// `http://` with no host (TS: `missing host in '<url>'`).
    MissingHost,
    /// Port segment present but not a usable port number/range.
    InvalidPort { port: String },
    /// Percent-escape in the userinfo was malformed or not valid UTF-8.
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
            UpstreamProxyError::MissingHost => write!(f, "egress.upstreamProxy: missing host"),
            UpstreamProxyError::InvalidPort { port } => write!(f, "egress.upstreamProxy: invalid port '{port}'"),
            UpstreamProxyError::BadUserinfoEscape => write!(f, "egress.upstreamProxy: invalid percent-escape in userinfo"),
        }
    }
}

/// Parse an `http://[user:pass@]host[:port][/ignored-path]` upstream proxy URL.
pub fn parse_upstream_proxy(url: &str) -> Result<UpstreamProxy, UpstreamProxyError> {
    // Scheme: everything before "://" (case-insensitive, per WHATWG).
    let sep = find_scheme_sep(url).ok_or_else(|| UpstreamProxyError::InvalidUrl { url: url.to_string() })?;
    let scheme = url[..sep].to_ascii_lowercase();
    if !is_scheme_charset(&scheme) {
        return Err(UpstreamProxyError::InvalidUrl { url: url.to_string() });
    }
    if scheme != "http" {
        return Err(UpstreamProxyError::NotHttp { scheme });
    }
    let rest = &url[sep + 3..];

    // Authority runs to the first '/', '?' or '#'; the rest (path/query/
    // fragment) is irrelevant to chaining and ignored (as in the TS oracle,
    // which only reads protocol/host/port/credentials).
    let authority = rest
        .find(['/', '?', '#'])
        .map_or(rest, |i| &rest[..i]);
    if authority.is_empty() {
        return Err(UpstreamProxyError::MissingHost);
    }

    // Userinfo: split at the LAST '@' (WHATWG rule).
    let (userinfo, hostport) = match authority.rfind('@') {
        Some(at) => (Some(&authority[..at]), &authority[at + 1..]),
        None => (None, authority),
    };

    // Host (+ optional port).
    let (host, port_str) = if let Some(inner) = hostport.strip_prefix('[') {
        // Bracketed IPv6 literal.
        let close = inner.find(']').ok_or_else(|| UpstreamProxyError::InvalidUrl { url: url.to_string() })?;
        let v6 = &inner[..close];
        if parse_ipv6(v6).is_none() {
            return Err(UpstreamProxyError::InvalidUrl { url: url.to_string() });
        }
        let remainder = &inner[close + 1..];
        match remainder.strip_prefix(':') {
            Some(p) => (v6.to_ascii_lowercase(), p.to_string()),
            None => {
                if !remainder.is_empty() {
                    return Err(UpstreamProxyError::InvalidUrl { url: url.to_string() });
                }
                (v6.to_ascii_lowercase(), String::new())
            }
        }
    } else {
        match hostport.split_once(':') {
            Some((h, p)) => (h.to_ascii_lowercase(), p.to_string()),
            None => (hostport.to_ascii_lowercase(), String::new()),
        }
    };
    if host.is_empty() {
        return Err(UpstreamProxyError::MissingHost);
    }

    // Port: empty ⇒ 80 (TS `parseInt(parsed.port) || 80`). "0" also coerces
    // to 80 in the oracle (`0 || 80`); anything non-numeric or out of range
    // is rejected here (fail-closed; WHATWG `new URL` also rejects those).
    let port = if port_str.is_empty() {
        80
    } else {
        if !port_str.bytes().all(|b| b.is_ascii_digit()) {
            return Err(UpstreamProxyError::InvalidPort { port: port_str.clone() });
        }
        let n: u32 = port_str.parse().map_err(|_| UpstreamProxyError::InvalidPort { port: port_str.clone() })?;
        if n == 0 {
            80 // mirrors `parseInt("0") || 80`
        } else if n > 65535 {
            return Err(UpstreamProxyError::InvalidPort { port: port_str });
        } else {
            n as u16
        }
    };

    // Credentials → Basic auth header (percent-decoded, per decodeURIComponent).
    let mut auth_header = None;
    if let Some(ui) = userinfo {
        let (user, pass) = match ui.split_once(':') {
            Some((u, p)) => (u, p),
            None => (ui, ""),
        };
        let user = percent_decode(user).ok_or(UpstreamProxyError::BadUserinfoEscape)?;
        let pass = percent_decode(pass).ok_or(UpstreamProxyError::BadUserinfoEscape)?;
        if !user.is_empty() || !pass.is_empty() {
            auth_header = Some(alloc::format!("Basic {}", base64::encode(format!("{user}:{pass}").as_bytes())));
        }
    }

    Ok(UpstreamProxy { host, port, auth_header })
}

/// Find the `"://"` separator; returns its index or `None`.
fn find_scheme_sep(url: &str) -> Option<usize> {
    url.find("://")
}

/// WHATWG scheme charset (ASCII subset sufficient here): ALPHA *( ALPHA / DIGIT / "+" / "-" / "." ).
fn is_scheme_charset(s: &str) -> bool {
    let mut it = s.chars();
    match it.next() {
        Some(c) if c.is_ascii_alphabetic() => {}
        _ => return false,
    }
    it.all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '-' || c == '.')
}

/// `decodeURIComponent` equivalent for the userinfo (ASCII percent-escapes;
/// result must be valid UTF-8). `None` on malformed escapes.
fn percent_decode(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            if i + 2 >= b.len() {
                return None;
            }
            let hi = hex_val(b[i + 1])?;
            let lo = hex_val(b[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn hex_val(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_parse() {
        let p = parse_upstream_proxy("http://proxy.corp.example:8080").unwrap();
        assert_eq!(p.host, "proxy.corp.example");
        assert_eq!(p.port, 8080);
        assert_eq!(p.auth_header, None);
    }

    #[test]
    fn default_port_and_case() {
        let p = parse_upstream_proxy("http://PROXY.CORP").unwrap();
        assert_eq!(p.host, "proxy.corp");
        assert_eq!(p.port, 80);
    }

    #[test]
    fn credentials() {
        let p = parse_upstream_proxy("http://user:pass@proxy:3128").unwrap();
        assert_eq!(p.port, 3128);
        assert_eq!(p.auth_header.as_deref(), Some("Basic dXNlcjpwYXNz"));
    }

    #[test]
    fn rejects() {
        assert_eq!(
            parse_upstream_proxy("https://proxy:8080"),
            Err(UpstreamProxyError::NotHttp { scheme: "https".into() })
        );
        assert!(matches!(
            parse_upstream_proxy("proxy:8080"),
            Err(UpstreamProxyError::InvalidUrl { .. })
        ));
        assert!(matches!(
            parse_upstream_proxy("http://"),
            Err(UpstreamProxyError::MissingHost)
        ));
        assert!(matches!(
            parse_upstream_proxy("http://h:notaport"),
            Err(UpstreamProxyError::InvalidPort { .. })
        ));
        assert!(matches!(
            parse_upstream_proxy("http://h:70000"),
            Err(UpstreamProxyError::InvalidPort { .. })
        ));
    }
}
