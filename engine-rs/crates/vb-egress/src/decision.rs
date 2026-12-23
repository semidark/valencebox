//! Request-level policy decisions and wire-shape codecs: the pure core of
//! `egress-proxy.ts` `authenticate`, the CHECK ORDER shared by
//! `handleRequest` / `handleConnect` / `injectTransparentConnection`, the
//! CONNECT-target and `tproxy:` target codecs, and `placeholder`-aware
//! rejection mapping.
//!
//! Check order (mirrors the TS handlers exactly):
//!   1. proxy authentication (407),
//!   2. host policy (403 `host … is not allowed`) — skipped when `allow_all`,
//!   3. port policy (403 `port … is not allowed`) — enforced even when
//!      `allow_all` is set.
//!
//! Rate limiting / connection caps are live socket state (per-client counters
//! with wall-clock windows) and deliberately NOT modeled here; the worker
//! applies them around `decide_request`.

use alloc::string::{String, ToString};

use crate::base64;
use crate::host::normalize_host;
use crate::ip::parse_ipv6;
use crate::policy::EgressPolicyConfig;

/// A proxy request as the policy layer sees it (transport-agnostic: the same
/// decision serves explicit-proxy requests, CONNECT tunnels, and transparent
/// tproxy streams).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProxyRequest {
    /// `CONNECT host:port` (`handleConnect`).
    Connect { host: String, port: u16 },
    /// Absolute-form plain-HTTP proxy request (`forwardRequest` with an
    /// `http://` URL; header rewriting is a separate `secrets` step).
    ForwardHttp { host: String, port: u16 },
    /// Transparent tproxy stream (`injectTransparentConnection`).
    Transparent { host: String, port: u16 },
}

impl ProxyRequest {
    pub fn host(&self) -> &str {
        match self {
            ProxyRequest::Connect { host, .. } | ProxyRequest::ForwardHttp { host, .. } | ProxyRequest::Transparent { host, .. } => host,
        }
    }

    pub fn port(&self) -> u16 {
        match self {
            ProxyRequest::Connect { port, .. } | ProxyRequest::ForwardHttp { port, .. } | ProxyRequest::Transparent { port, .. } => *port,
        }
    }
}

/// Why a request was denied (maps to the TS 403/407 responses).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DenyReason {
    /// Auth token configured but `Proxy-Authorization` missing/invalid (407).
    AuthRequired,
    /// Host blocked by policy (403). Carries the normalized host.
    HostBlocked(String),
    /// Port blocked by policy (403).
    PortBlocked(u16),
}

impl DenyReason {
    /// The TS oracle's response body fragment (`Egress denied: …`).
    pub fn message(&self) -> String {
        match self {
            DenyReason::AuthRequired => "Proxy authentication required".to_string(),
            DenyReason::HostBlocked(host) => alloc::format!("host '{host}' is not allowed"),
            DenyReason::PortBlocked(port) => alloc::format!("port {port} is not allowed"),
        }
    }

    /// HTTP status the proxy answers with (407 for auth, 403 otherwise).
    pub fn status_code(&self) -> u16 {
        match self {
            DenyReason::AuthRequired => 407,
            DenyReason::HostBlocked(_) | DenyReason::PortBlocked(_) => 403,
        }
    }
}

/// Policy verdict for one request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Deny(DenyReason),
}

/// Constant-time byte comparison. Pure-std equivalent of the TS
/// `crypto.timingSafeEqual` usage: same-length inputs compared without early
/// exit; different lengths are rejected (the TS dummy-compare trick only
/// masks length timing, which is out of scope without a constant-time
/// scheduler — documented in the crate report).
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut acc = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        acc |= x ^ y;
    }
    acc == 0
}

/// Proxy authentication gate (`egress-proxy.ts` `authenticate`):
///   - empty `auth_token` ⇒ no auth configured, always allow;
///   - otherwise require `Proxy-Authorization: Basic <b64>` where the decoded
///     value is `<anything>:<token>` and the part after the FIRST colon
///     equals the token (constant-time).
///
/// Strictness difference (fail-closed): the base64 here must be strictly
/// valid and UTF-8; Node's tolerant `Buffer.from(…, "base64")` is not
/// reproduced.
pub fn authenticate(proxy_authorization: Option<&str>, auth_token: &str) -> bool {
    if auth_token.is_empty() {
        return true; // no auth configured
    }
    let header = match proxy_authorization {
        Some(h) => h,
        None => return false,
    };
    // Expect exactly two space-separated parts: "Basic <base64>".
    let mut parts = header.split(' ');
    let scheme = match parts.next() {
        Some(s) => s,
        None => return false,
    };
    let b64 = match parts.next() {
        Some(b) => b,
        None => return false,
    };
    if parts.next().is_some() {
        return false; // more than two parts
    }
    if !scheme.eq_ignore_ascii_case("basic") {
        return false;
    }
    let decoded = match base64::decode(b64) {
        Some(d) => d,
        None => return false,
    };
    let decoded = match String::from_utf8(decoded) {
        Ok(s) => s,
        Err(_) => return false,
    };
    let colon_idx = match decoded.find(':') {
        Some(i) => i,
        None => return false,
    };
    let token = &decoded[colon_idx + 1..];
    constant_time_eq(token.as_bytes(), auth_token.as_bytes())
}

/// Full policy decision for one request (auth → host → port, in the TS
/// order). `proxy_authorization` is the raw client header, if any.
pub fn decide_request(
    cfg: &EgressPolicyConfig,
    req: &ProxyRequest,
    proxy_authorization: Option<&str>,
) -> Decision {
    if !authenticate(proxy_authorization, &cfg.auth_token) {
        return Decision::Deny(DenyReason::AuthRequired);
    }
    // Host policy (allow_all bypasses host filtering only).
    if !cfg.host_ok(req.host()) {
        return Decision::Deny(DenyReason::HostBlocked(normalize_host(req.host())));
    }
    // Port policy is enforced even with allow_all.
    if !cfg.port_ok(req.port()) {
        return Decision::Deny(DenyReason::PortBlocked(req.port()));
    }
    Decision::Allow
}

/// Fail-closed parse errors for CONNECT targets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectTargetError {
    /// Empty target (no host part).
    Empty,
    /// Port segment not all-digits.
    InvalidPort(String),
    /// Port outside 1–65535.
    PortOutOfRange(u32),
}

/// Parse a CONNECT target (`host:port`, bracketed IPv6 allowed).
///
/// Hardened vs. the TS oracle: `handleConnect` naively does
/// `req.url.split(":")`, which mishandles bracketed IPv6 and accepts garbage
/// ports (later blocked only by the port policy). This codec fails closed and
/// handles `[::1]:8443` correctly. Port defaults to 443 when absent, like the
/// TS `parseInt(portStr) || 443`.
pub fn parse_connect_target(target: &str) -> Result<(String, u16), ConnectTargetError> {
    let target = target.trim();
    if target.is_empty() {
        return Err(ConnectTargetError::Empty);
    }
    let (host_raw, port_str) = if let Some(rest) = target.strip_prefix('[') {
        let close = rest.find(']').ok_or(ConnectTargetError::Empty)?;
        let inner = &rest[..close];
        // Fail closed: brackets must contain a valid IPv6 literal (the TS
        // oracle would accept garbage here).
        if parse_ipv6(inner).is_none() {
            return Err(ConnectTargetError::Empty);
        }
        let host = alloc::format!("[{inner}]"); // keep brackets (normalize_host semantics)
        let remainder = &rest[close + 1..];
        match remainder.strip_prefix(':') {
            Some(p) => (host, p.to_string()),
            None => {
                if !remainder.is_empty() {
                    return Err(ConnectTargetError::Empty);
                }
                (host, String::new())
            }
        }
    } else {
        match target.split_once(':') {
            Some((h, p)) => (h.to_string(), p.to_string()),
            None => (target.to_string(), String::new()),
        }
    };
    let host = normalize_host(&host_raw);
    if host.is_empty() {
        return Err(ConnectTargetError::Empty);
    }
    if port_str.is_empty() {
        return Ok((host, 443));
    }
    if !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ConnectTargetError::InvalidPort(port_str));
    }
    let port: u32 = port_str.parse().unwrap_or(u32::MAX);
    if !(1..=65535).contains(&port) {
        return Err(ConnectTargetError::PortOutOfRange(port));
    }
    Ok((host, port as u16))
}

/// Fail-closed parse errors for `tproxy:` mux targets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TransparentTargetError {
    /// Missing `tproxy:` prefix.
    MissingPrefix,
    /// No usable `:port` separator.
    MissingPort,
    /// Port segment not all-digits.
    InvalidPort(String),
    /// Port outside 1–65535.
    PortOutOfRange(u32),
    /// Empty host part.
    EmptyHost,
}

/// Parse a `tproxy:<host>:<port>` mux target string (`egress-proxy.ts`
/// `parseTransparentTarget`): IPv4, hostnames, and bracketed IPv6
/// (`tproxy:[::1]:443`). The port is split at the LAST colon (TS
/// `lastIndexOf(":")`); returns fail-closed errors instead of `null`.
pub fn parse_transparent_target(target: &str) -> Result<(String, u16), TransparentTargetError> {
    let rest = target.strip_prefix("tproxy:").ok_or(TransparentTargetError::MissingPrefix)?;
    let colon_idx = rest.rfind(':').ok_or(TransparentTargetError::MissingPort)?;
    if colon_idx == 0 {
        return Err(TransparentTargetError::MissingPort); // TS: colonIdx <= 0
    }
    let raw_host = &rest[..colon_idx];
    let port_str = &rest[colon_idx + 1..];
    if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(TransparentTargetError::InvalidPort(port_str.to_string()));
    }
    let port: u32 = port_str.parse().unwrap_or(u32::MAX);
    if !(1..=65535).contains(&port) {
        return Err(TransparentTargetError::PortOutOfRange(port));
    }
    let host = normalize_host(raw_host);
    if host.is_empty() {
        return Err(TransparentTargetError::EmptyHost);
    }
    Ok((host, port as u16))
}
