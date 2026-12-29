//! Host normalization and pattern matching, mirroring
//! `egress-proxy.ts` `normalizeHost` and `hostMatchesPattern` exactly.

use alloc::format;
use alloc::string::{String, ToString};

/// Normalize a host string: lowercase, strip a `:port` suffix, strip ALL
/// trailing dots. Port stripping reproduces the TS branching:
///   - `[::1]:443` → `[::1]` (bracketed IPv6 with port);
///   - `example.com:443` → `example.com` (single colon → host:port);
///   - bare IPv6 (`::1`, multiple colons) is left untouched.
///
/// Note the TS quirk kept intentionally: bracketed IPv6 keeps its brackets.
///
/// H-05 (REVIEW-2026-12-28): the TS oracle strips only ONE trailing dot
/// before the port logic, so `evil.com..` normalizes to `evil.com.` and
/// bypasses `denyHosts: ["evil.com"]` (it still resolves as the valid FQDN
/// `evil.com.`). This port strips ALL trailing dots AFTER the port logic
/// (`evil.com..` → `evil.com`, `evil.com..:443` → `evil.com`) — an
/// intentional, review-authorized divergence that closes the bypass.
pub fn normalize_host(host: &str) -> String {
    let mut h = host.to_ascii_lowercase();
    if let Some(colon_idx) = h.rfind(':') {
        if colon_idx > 0 {
            let prev_is_bracket = h.as_bytes()[colon_idx - 1] == b']';
            let single_colon = h.find(':') == Some(colon_idx);
            if (prev_is_bracket && colon_idx < h.len() - 1) || (!prev_is_bracket && single_colon) {
                h.truncate(colon_idx);
            }
            // Otherwise bare IPv6 — leave untouched (matches the TS comment).
        }
    }
    // H-05: every trailing dot goes (the TS one-dot quirk is the bug).
    h.trim_end_matches('.').to_string()
}

/// Check whether `host` matches a pattern. Pattern forms (TS oracle):
///   - `*`              — matches everything
///   - `*.example.com`  — matches any subdomain AND `example.com` itself
///   - `example.com`    — exact match
///
/// Patterns are compared as-is (the TS oracle assumes lowercase patterns;
/// the host side is normalized before matching).
pub fn host_matches_pattern(host: &str, pattern: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    if let Some(rest) = pattern.strip_prefix("*.") {
        // TS: host.endsWith(".example.com") || host === "example.com"
        return host.ends_with(&format!(".{rest}")) || host == rest;
    }
    host == pattern
}

/// True when the (possibly bracketed) host is an IPv4/IPv6 literal — the
/// `egress-proxy.ts` `isIpAddress` check (`net.isIP` on the bracket-stripped
/// host).
pub fn is_ip_address(host: &str) -> bool {
    let bare = host.strip_prefix('[').unwrap_or(host);
    let bare = bare.strip_suffix(']').unwrap_or(bare);
    crate::ip::parse_ip(bare).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize() {
        assert_eq!(normalize_host("EXAMPLE.com"), "example.com");
        assert_eq!(normalize_host("example.com."), "example.com");
        assert_eq!(normalize_host("example.com:443"), "example.com");
        assert_eq!(normalize_host("[::1]:443"), "[::1]");
        assert_eq!(normalize_host("[::1]"), "[::1]");
        assert_eq!(normalize_host("::1"), "::1"); // bare IPv6 untouched
        assert_eq!(normalize_host("2001:db8::1:8080"), "2001:db8::1:8080");
        assert_eq!(normalize_host(""), "");
        assert_eq!(normalize_host(":443"), ":443"); // colon_idx == 0, untouched
    }

    #[test]
    fn normalize_strips_all_trailing_dots_h05() {
        // H-05 (REVIEW-2026-12-28): the TS one-dot quirk let `evil.com..`
        // normalize to `evil.com.` and bypass denyHosts. All trailing dots
        // must go, with and without a port suffix.
        assert_eq!(normalize_host("evil.com.."), "evil.com");
        assert_eq!(normalize_host("evil.com..."), "evil.com");
        assert_eq!(normalize_host("evil.com..:443"), "evil.com");
        assert_eq!(normalize_host("EVIL.COM..:443"), "evil.com");
        assert_eq!(normalize_host("evil.com.:443"), "evil.com");
        // Internal/leading dots are untouched.
        assert_eq!(normalize_host("a..b.example"), "a..b.example");
        assert_eq!(normalize_host(".example.com"), ".example.com");
    }

    #[test]
    fn pattern_forms() {
        assert!(host_matches_pattern("anything.at.all", "*"));
        assert!(host_matches_pattern("api.openai.com", "*.openai.com"));
        assert!(host_matches_pattern("openai.com", "*.openai.com"));
        assert!(!host_matches_pattern("notopenai.com", "*.openai.com"));
        assert!(!host_matches_pattern("openai.com.evil.net", "*.openai.com"));
        assert!(host_matches_pattern("api.github.com", "api.github.com"));
        assert!(!host_matches_pattern("api.github.com", "github.com"));
    }

    #[test]
    fn ip_detection() {
        assert!(is_ip_address("127.0.0.1"));
        assert!(is_ip_address("[::1]"));
        assert!(is_ip_address("::1"));
        assert!(!is_ip_address("example.com"));
        assert!(!is_ip_address("example.com:443"));
    }
}
