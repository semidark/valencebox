//! IP address parsing, CIDR containment, and the oracle's IP authorities.
//!
//! Four distinct parsers live here because the oracle uses four different
//! authorities (M-06 consolidation — `vb-config` delegates to this module):
//!
//! 1. [`node_is_ipv4`] / [`node_is_ipv6`] mirror Node's `net.isIPv4` /
//!    `net.isIPv6` — the gate the oracle's `ipToBigInt` applies (and thus
//!    what `parseUpstreamNoProxy` + `matchesUpstreamNoProxy` use).
//!
//! 2. [`whatwg_ipv4_host`] / [`whatwg_ipv6_host`] mirror Node 24's `URL`
//!    host parsing (the authority `parseUpstreamProxy` uses). Node 24
//!    punycodes non-ASCII hosts; the callers reject them as invalid
//!    (documented divergence, zero deps). Embedded IPv4 inside a
//!    bracketed IPv6 host is validated with [`node_is_ipv4`] (probe:
//!    `[::ffff:127.300]` is INVALID, which the WHATWG IPv4 parser would
//!    accept).
//!
//! 3. [`parse_ipv4`] / [`parse_ipv6`] / [`parse_ip`] are the crate's own
//!    permissive converters (leading-zero IPv4 octets accepted, zone
//!    stripped, embedded IPv4 rejected); [`parse_ip_node_gated`] applies
//!    the oracle's `net.isIPv4`/`net.isIPv6` gates first and is the entry
//!    point every oracle-faithful caller must use (it is equivalent to the
//!    oracle's `ipToBigInt` on all inputs).
//!
//! 4. [`ip_in_cidr`] performs the CIDR containment check from
//!    `matchesUpstreamNoProxy` (same-family required; shifts never exceed
//!    the family width).

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IpFamily {
    V4,
    V6,
}

impl IpFamily {
    /// Address width in bits (32 / 128).
    pub fn bits(self) -> u8 {
        match self {
            IpFamily::V4 => 32,
            IpFamily::V6 => 128,
        }
    }
}

impl fmt::Display for IpFamily {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            IpFamily::V4 => f.write_str("IPv4"),
            IpFamily::V6 => f.write_str("IPv6"),
        }
    }
}

/// A parsed address as an unsigned integer (family + value), the Rust form of
/// `config.ts`'s `{ family, value: bigint }`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IpValue {
    pub family: IpFamily,
    pub value: u128,
}

/// Parse a dotted-quad IPv4 address. `None` when malformed.
pub fn parse_ipv4(s: &str) -> Option<u32> {
    let mut it = s.split('.');
    let mut v: u32 = 0;
    for _ in 0..4 {
        let part = it.next()?;
        if part.is_empty() || part.len() > 3 || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let n: u32 = part.parse().ok()?;
        if n > 255 {
            return None;
        }
        v = (v << 8) | n;
    }
    if it.next().is_some() {
        return None; // more than four octets
    }
    Some(v)
}

fn parse_ipv6_group(g: &str) -> Option<u16> {
    if g.is_empty() || g.len() > 4 || !g.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u16::from_str_radix(g, 16).ok()
}

/// Parse an IPv6 address (zone suffix `%…` stripped). `None` when malformed.
pub fn parse_ipv6(s: &str) -> Option<u128> {
    let bare = match s.split_once('%') {
        Some((head, _)) => head,
        None => s,
    };
    if !bare.contains(':') {
        return None;
    }
    let mut halves = bare.split("::");
    let head_s = halves.next()?;
    let tail_s = match halves.next() {
        None => {
            // No "::" — exactly eight groups required.
            let groups: Vec<&str> = head_s.split(':').collect();
            if groups.len() != 8 {
                return None;
            }
            let mut v = 0u128;
            for g in groups {
                v = (v << 16) | u128::from(parse_ipv6_group(g)?);
            }
            return Some(v);
        }
        Some(t) => t,
    };
    if halves.next().is_some() {
        return None; // more than one "::"
    }
    let head: Vec<&str> = if head_s.is_empty() { Vec::new() } else { head_s.split(':').collect() };
    let tail: Vec<&str> = if tail_s.is_empty() { Vec::new() } else { tail_s.split(':').collect() };
    let fill = 8i64 - head.len() as i64 - tail.len() as i64;
    if fill < 1 {
        return None;
    }
    let mut v = 0u128;
    for g in &head {
        v = (v << 16) | u128::from(parse_ipv6_group(g)?);
    }
    for _ in 0..fill {
        v <<= 16;
    }
    for g in &tail {
        v = (v << 16) | u128::from(parse_ipv6_group(g)?);
    }
    Some(v)
}

/// Parse an IP literal of either family (IPv4 first, matching the order in
/// `config.ts` `ipToBigInt`).
pub fn parse_ip(s: &str) -> Option<IpValue> {
    if let Some(v) = parse_ipv4(s) {
        return Some(IpValue {
            family: IpFamily::V4,
            value: u128::from(v),
        });
    }
    if let Some(v) = parse_ipv6(s) {
        return Some(IpValue {
            family: IpFamily::V6,
            value: v,
        });
    }
    None
}

/// True when `ip` falls inside the CIDR `base/bits` (same family required;
/// bits beyond the family width never match — callers must validate first).
pub fn ip_in_cidr(ip: &IpValue, base: &IpValue, bits: u8) -> bool {
    if ip.family != base.family {
        return false;
    }
    let total = u32::from(ip.family.bits());
    if u32::from(bits) > total {
        return false;
    }
    let shift = total - u32::from(bits);
    if bits == 0 {
        return true; // /0: whole family matches; also avoids a 128-bit shift
    }
    (ip.value >> shift) == (base.value >> shift)
}

/// Format a parsed [`IpValue`] back to text (the inverse of [`parse_ip`]):
/// IPv4 as dotted octets, IPv6 fully expanded to eight 1–4 hex-digit groups.
/// The output always re-parses to the same value, so it is safe to round-trip
/// (used to re-serialize parsed `upstreamNoProxy` CIDR entries for the
/// service layer, which re-parses raw entries).
#[must_use]
pub fn format_ip(ip: &IpValue) -> String {
    match ip.family {
        IpFamily::V4 => {
            let v = ip.value as u32;
            format!(
                "{}.{}.{}.{}",
                (v >> 24) & 0xff,
                (v >> 16) & 0xff,
                (v >> 8) & 0xff,
                v & 0xff
            )
        }
        IpFamily::V6 => {
            let mut out = String::new();
            for g in 0..8 {
                let group = ((ip.value >> (16 * (7 - g))) & 0xffff) as u16;
                if g > 0 {
                    out.push(':');
                }
                out.push_str(&format!("{group:x}"));
            }
            out
        }
    }
}

// ---- Node `net.isIPv4` / `net.isIPv6` (the oracle's ipToBigInt gate) ----

/// Node `net.isIPv4`: dotted-quad, each part `^(0|[1-9][0-9]{0,2})$` and
/// ≤ 255 (no leading zeros; `1.2.3.04` is false, `0.1.2.3` is true).
pub fn node_is_ipv4(s: &str) -> bool {
    let parts: Vec<&str> = s.split('.').collect();
    parts.len() == 4 && parts.iter().all(|p| valid_ipv4_part(p))
}

fn valid_ipv4_part(p: &str) -> bool {
    if p.is_empty() || p.len() > 3 {
        return false;
    }
    if !p.chars().all(|c| c.is_ascii_digit()) {
        return false;
    }
    if p.len() > 1 && p.starts_with('0') {
        return false;
    }
    match p.parse::<u16>() {
        Ok(v) => v <= 255,
        Err(_) => false,
    }
}

/// Node `net.isIPv6` (probed against Node 24): optional `%zone` suffix
/// (non-empty, no further `%`; the zone may contain `:`), then a
/// colon-separated address with at most one `::` compression. Embedded
/// IPv4 is allowed only as the very last group and must pass
/// [`node_is_ipv4`] (counts as two groups). With `::`: head+tail ≤ 7
/// groups. Without: exactly 8 groups.
pub fn node_is_ipv6(s: &str) -> bool {
    let mut addr = s;
    if let Some(pct) = s.find('%') {
        let zone = &s[pct + 1..];
        if zone.is_empty() || zone.contains('%') {
            return false;
        }
        addr = &s[..pct];
    }
    if addr.is_empty() {
        return false;
    }
    match find_double_colon(addr) {
        Some(idx) => {
            let rest = &addr[idx + 2..];
            if find_double_colon(rest).is_some() {
                return false; // more than one "::"
            }
            // Head: embedded IPv4 never valid here (the "::" after it
            // means its group is not the last group of the address).
            // Tail: last group may be embedded IPv4.
            match (parse_ipv6_side(&addr[..idx], false), parse_ipv6_side(rest, true)) {
                (Some(head), Some(tail)) => head + tail <= 7, // "::" represents at least one group
                _ => false,
            }
        }
        None => count_ipv6_side(addr, true) == Some(8),
    }
}

/// Count IPv6 groups in a colon-separated side. An embedded IPv4 token
/// (only allowed as the last token when `allow_ipv4_last`) counts as two
/// groups. `None` on any invalid token.
fn count_ipv6_side(side: &str, allow_ipv4_last: bool) -> Option<usize> {
    if side.is_empty() {
        return Some(0);
    }
    let tokens: Vec<&str> = side.split(':').collect();
    let mut count = 0usize;
    for (i, tok) in tokens.iter().enumerate() {
        if tok.is_empty() {
            return None;
        }
        let is_last = i == tokens.len() - 1;
        if tok.contains('.') {
            if allow_ipv4_last && is_last && node_is_ipv4(tok) {
                count += 2;
            } else {
                return None;
            }
        } else if tok.len() <= 4 && tok.chars().all(|c| c.is_ascii_hexdigit()) {
            count += 1;
        } else {
            return None;
        }
    }
    Some(count)
}

/// Like [`count_ipv6_side`] but returns the parsed group values (for the
/// WHATWG IPv6 host parser). Embedded IPv4 expands to two hex groups.
fn parse_ipv6_values(side: &str, allow_ipv4_last: bool) -> Option<Vec<u16>> {
    if side.is_empty() {
        return Some(vec![]);
    }
    let tokens: Vec<&str> = side.split(':').collect();
    let mut out: Vec<u16> = vec![];
    for (i, tok) in tokens.iter().enumerate() {
        if tok.is_empty() {
            return None;
        }
        let is_last = i == tokens.len() - 1;
        if tok.contains('.') {
            if !(allow_ipv4_last && is_last && node_is_ipv4(tok)) {
                return None;
            }
            let mut it = tok.split('.');
            let a: u32 = it.next().and_then(|x| x.parse().ok())?;
            let b: u32 = it.next().and_then(|x| x.parse().ok())?;
            let c: u32 = it.next().and_then(|x| x.parse().ok())?;
            let d: u32 = it.next().and_then(|x| x.parse().ok())?;
            let val = (a << 24) | (b << 16) | (c << 8) | d;
            out.push((val >> 16) as u16);
            out.push((val & 0xffff) as u16);
        } else if tok.len() <= 4 && tok.chars().all(|c| c.is_ascii_hexdigit()) {
            out.push(u16::from_str_radix(tok, 16).ok()?);
        } else {
            return None;
        }
    }
    Some(out)
}

/// Count groups via [`count_ipv6_side`], `None` on invalid.
fn parse_ipv6_side(side: &str, allow_ipv4_last: bool) -> Option<usize> {
    count_ipv6_side(side, allow_ipv4_last)
}

fn find_double_colon(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    if b.len() < 2 {
        return None;
    }
    (0..b.len() - 1).find(|&i| b[i] == b':' && b[i + 1] == b':')
}

/// The oracle-faithful IP gate: [`node_is_ipv4`] / [`node_is_ipv6`] first,
/// then the crate converters — equivalent to the oracle's `ipToBigInt` on
/// all inputs (v4: the node gate implies [`parse_ipv4`] success and is
/// stricter on leading zeros; v6: embedded IPv4 passes the gate but fails
/// [`parse_ipv6`], exactly like the oracle's group parser, and `%zone`
/// suffixes are stripped identically).
///
/// M-06: every oracle-faithful caller (no_proxy CIDR prefixes, IP-literal
/// entries, match-time host gates) must use THIS, not [`parse_ip`] — the
/// ungated converter accepts `01.2.3.4`, which the oracle rejects as an IP
/// (it then falls through to the hostname branch).
pub fn parse_ip_node_gated(s: &str) -> Option<IpValue> {
    if node_is_ipv4(s) {
        let v = parse_ipv4(s)?;
        return Some(IpValue {
            family: IpFamily::V4,
            value: u128::from(v),
        });
    }
    if node_is_ipv6(s) {
        let v = parse_ipv6(s)?;
        return Some(IpValue {
            family: IpFamily::V6,
            value: v,
        });
    }
    None
}

// ---- WHATWG URL host parsers (Node 24 URL behavior) ----

/// Outcome of the WHATWG IPv4 parser for a URL host string.
#[derive(Debug, PartialEq, Eq)]
pub enum WhatWgIpv4 {
    /// Parsed to a 32-bit address (serialized back to dotted-quad for
    /// the hostname).
    Success(u32),
    /// Not an IPv4 number; the host is kept verbatim as a domain.
    DomainFallback,
    /// Hard parse failure — the URL is invalid.
    HardFail,
}

/// WHATWG IPv4 parser (probed against Node 24).
///
/// Split on `.`; ONE trailing empty part is removed (`1.2.3.` →
/// `1.2.0.3`). With 1..=4 parts, try the numeric parse: each part is
/// `0x`/`0X` + hex digits, or leading `0` + octal digits, or decimal
/// digits (`0x` alone is 0; empty parts fail); non-last parts must be
/// ≤ 255, the last part fills the remaining `8*(5-n)` bits. On success
/// → [`WhatWgIpv4::Success`].
///
/// When the parse fails (or is impossible, > 4 parts), Node 24 hard-fails
/// iff the LAST part is number-like (pure ASCII digits — including
/// invalid-octal forms like `08` — or `0x`/`0X` + hex digits); otherwise
/// the host falls back to a domain ([`WhatWgIpv4::DomainFallback`]).
/// Probes: `1.2.3.4.5z`/`999.foo`/`08.foo` → domain, but `1.2.3.4.5`,
/// `1.2.3.4.05`, `1.2.3.4.0x1`, `08` → invalid URL.
pub fn whatwg_ipv4_host(input: &str) -> WhatWgIpv4 {
    let mut parts: Vec<&str> = input.split('.').collect();
    if parts.last() == Some(&"") {
        parts.pop();
    }
    if !parts.is_empty() && parts.len() <= 4 {
        if let Some(v) = whatwg_ipv4_parse(&parts) {
            return WhatWgIpv4::Success(v);
        }
    }
    let last = parts.last().copied().unwrap_or("");
    if number_like(last) {
        WhatWgIpv4::HardFail
    } else {
        WhatWgIpv4::DomainFallback
    }
}

/// Numeric IPv4 parse: `Some(u32)` on success, `None` on any invalid or
/// overflowing part. Non-last parts occupy octet `3-i` from the top
/// (probe: `127.300` → `127.0.1.44`, `1.2.3` → `1.2.0.3`); the last part
/// fills the remaining low bits.
fn whatwg_ipv4_parse(parts: &[&str]) -> Option<u32> {
    let n = parts.len();
    let mut ipv4: u32 = 0;
    for (i, part) in parts.iter().enumerate() {
        let val = parse_whatwg_number(part)?;
        let bits = if i < n - 1 { 8 } else { 8 * (5 - n) };
        let max = if bits >= 32 { u32::MAX } else { (1u32 << bits) - 1 };
        if val > u64::from(max) {
            return None;
        }
        let shift = if i < n - 1 { 8 * (3 - i) } else { 0 };
        ipv4 += (val as u32) << shift;
    }
    Some(ipv4)
}

/// Parse one WHATWG IPv4 number part. `0x`/`0X` prefix (len ≥ 2) → hex;
/// leading `0` (len ≥ 2) → octal; else decimal. `0x`/`0X` alone is 0;
/// an empty part is invalid.
fn parse_whatwg_number(part: &str) -> Option<u64> {
    if part.is_empty() {
        return None;
    }
    let (radix, digits) = if part.len() >= 2 && (part.starts_with("0x") || part.starts_with("0X")) {
        (16u32, &part[2..])
    } else if part.len() >= 2 && part.starts_with('0') {
        (8, &part[1..])
    } else {
        (10, part)
    };
    if digits.is_empty() {
        return Some(0);
    }
    u64::from_str_radix(digits, radix).ok()
}

/// True when a host part is "number-like" for Node 24's hard-fail gate:
/// pure ASCII digits (covers invalid-octal forms like `08`), or `0x`/`0X`
/// followed by valid hex digits.
fn number_like(part: &str) -> bool {
    if !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()) {
        return true;
    }
    if part.len() >= 2 && (part.starts_with("0x") || part.starts_with("0X")) {
        return part[2..].chars().all(|c| c.is_ascii_hexdigit());
    }
    false
}

/// WHATWG IPv6 host parser for the content INSIDE brackets (no brackets
/// in the input). Returns the serialized form WITHOUT brackets, or
/// `None` when invalid. `%` (zone id) is forbidden. Embedded IPv4 in the
/// last group is validated with [`node_is_ipv4`] and expanded to two hex
/// groups. Compression: the parsed `::` position is discarded; the
/// serializer re-derives the longest zero run (≥ 2, first wins on ties).
pub fn whatwg_ipv6_host(input: &str) -> Option<String> {
    if input.contains('%') {
        return None;
    }
    let mut groups: Vec<u16>;
    let compress_at: Option<usize>;
    match find_double_colon(input) {
        Some(idx) => {
            let rest = &input[idx + 2..];
            if find_double_colon(rest).is_some() {
                return None;
            }
            // Embedded IPv4 is never valid in the head (the "::" after it
            // means it is not the last group).
            let head = parse_ipv6_values(&input[..idx], false)?;
            let tail = parse_ipv6_values(rest, true)?;
            if head.len() + tail.len() > 7 {
                return None;
            }
            compress_at = Some(head.len());
            groups = head;
            groups.extend(tail);
        }
        None => {
            groups = parse_ipv6_values(input, true)?;
            if groups.len() != 8 {
                return None;
            }
            compress_at = None;
        }
    }

    // Rebuild the full 8 groups, inserting the zero run at the
    // compression point.
    let mut full: Vec<u16> = Vec::with_capacity(8);
    match compress_at {
        Some(ci) => {
            let fill = 8 - groups.len();
            for (i, g) in groups.iter().enumerate() {
                if i == ci {
                    full.extend(core::iter::repeat_n(0u16, fill));
                }
                full.push(*g);
            }
            if ci >= groups.len() {
                full.extend(core::iter::repeat_n(0u16, fill));
            }
        }
        None => full = groups,
    }
    if full.len() != 8 {
        return None;
    }
    Some(serialize_ipv6(&full))
}

/// Serialize 8 IPv6 groups: longest zero run of length ≥ 2 is compressed
/// to `::` (first run wins on ties); hex digits lowercase.
fn serialize_ipv6(full: &[u16]) -> String {
    let mut best_start: Option<usize> = None;
    let mut best_len = 0usize;
    let mut i = 0;
    while i < 8 {
        if full[i] == 0 {
            let mut len = 0;
            while i + len < 8 && full[i + len] == 0 {
                len += 1;
            }
            if len > best_len {
                best_len = len;
                best_start = Some(i);
            }
            i += len;
        } else {
            i += 1;
        }
    }
    if best_len >= 2 {
        let start = best_start.unwrap();
        let left: Vec<String> = full[..start].iter().map(|g| format!("{g:x}")).collect();
        let right: Vec<String> = full[start + best_len..].iter().map(|g| format!("{g:x}")).collect();
        format!("{}::{}", left.join(":"), right.join(":"))
    } else {
        let parts: Vec<String> = full.iter().map(|g| format!("{g:x}")).collect();
        parts.join(":")
    }
}

/// Serialize a WHATWG IPv4 number to dotted-quad.
pub fn ipv4_u32_to_string(v: u32) -> String {
    format!("{}.{}.{}.{}", (v >> 24) & 0xff, (v >> 16) & 0xff, (v >> 8) & 0xff, v & 0xff)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipv4_parse() {
        assert_eq!(parse_ipv4("0.0.0.0"), Some(0));
        assert_eq!(parse_ipv4("127.0.0.1"), Some(2130706433));
        assert_eq!(parse_ipv4("255.255.255.255"), Some(4294967295));
        assert_eq!(parse_ipv4("01.2.3.4"), Some(16909060)); // leading zeros OK
        assert_eq!(parse_ipv4("256.1.1.1"), None);
        assert_eq!(parse_ipv4("1.2.3"), None);
        assert_eq!(parse_ipv4("1.2.3.4.5"), None);
        assert_eq!(parse_ipv4("1.2.3."), None);
        assert_eq!(parse_ipv4("a.b.c.d"), None);
        assert_eq!(parse_ipv4(""), None);
        assert_eq!(parse_ipv4("1.2.3.4 "), None);
    }

    #[test]
    fn ipv6_parse() {
        assert!(parse_ipv6("::").is_some());
        assert!(parse_ipv6("::1").is_some());
        assert!(parse_ipv6("fe80::1").is_some());
        assert!(parse_ipv6("fe80::1%eth0").is_some());
        assert!(parse_ipv6("2001:db8::ff00:42:8329").is_some());
        assert!(parse_ipv6("1:2:3:4:5:6:7:8").is_some());
        assert!(parse_ipv6("0:0:0:0:0:0:0:1").is_some());
        assert_eq!(parse_ipv6("::1"), parse_ipv6("0:0:0:0:0:0:0:1"));
        assert!(parse_ipv6("1:2:3:4:5:6:7").is_none()); // too few, no ::
        assert!(parse_ipv6("1:2:3:4:5:6:7:8:9").is_none()); // too many
        assert!(parse_ipv6("gggg::1").is_none());
        assert!(parse_ipv6("::ffff:1.2.3.4").is_none()); // embedded IPv4 rejected
        assert!(parse_ipv6("1:2:3:4:5:6:7:8::").is_none()); // zero-fill rejected
        assert!(parse_ipv6("fe80::1::2").is_none()); // two "::"
        assert!(parse_ipv6("12345::1").is_none()); // 5-digit group
        assert!(parse_ipv6("1.2.3.4").is_none()); // not IPv6
    }

    #[test]
    fn parse_ip_family_order() {
        assert_eq!(parse_ip("10.0.0.1").map(|i| i.family), Some(IpFamily::V4));
        assert_eq!(parse_ip("::1").map(|i| i.family), Some(IpFamily::V6));
        assert_eq!(parse_ip("localhost"), None);
    }

    #[test]
    fn cidr_containment() {
        let a = parse_ip("10.1.2.3").unwrap();
        let base = parse_ip("10.0.0.0").unwrap();
        assert!(ip_in_cidr(&a, &base, 8));
        assert!(!ip_in_cidr(&a, &base, 16));
        let v6 = parse_ip("fe80::1").unwrap();
        let v6base = parse_ip("fe80::").unwrap();
        assert!(ip_in_cidr(&v6, &v6base, 10));
        // Cross-family never matches.
        assert!(!ip_in_cidr(&a, &v6base, 8));
        // /0 matches everything within the family.
        assert!(ip_in_cidr(&a, &parse_ip("0.0.0.0").unwrap(), 0));
    }

    #[test]
    fn format_round_trips() {
        for raw in ["10.0.0.1", "127.0.0.1", "255.255.255.255", "01.2.3.4"] {
            let ip = parse_ip(raw).unwrap();
            let text = format_ip(&ip);
            assert_eq!(parse_ip(&text), Some(ip), "v4 round trip: {raw} -> {text}");
        }
        for raw in ["::", "::1", "fe80::1", "2001:db8::ff00:42:8329", "1:2:3:4:5:6:7:8"] {
            let ip = parse_ip(raw).unwrap();
            let text = format_ip(&ip);
            assert_eq!(parse_ip(&text), Some(ip), "v6 round trip: {raw} -> {text}");
        }
        assert_eq!(format_ip(&parse_ip("10.0.0.0").unwrap()), "10.0.0.0");
        assert_eq!(format_ip(&parse_ip("::1").unwrap()), "0:0:0:0:0:0:0:1");
    }

    // ---- M-06: Node gates + oracle-faithful gated converter ----

    #[test]
    fn node_ipv4_matches_probes() {
        assert!(node_is_ipv4("1.2.3.4"));
        assert!(node_is_ipv4("0.1.2.3"));
        assert!(!node_is_ipv4("01.2.3.4"));
        assert!(!node_is_ipv4("00.1.2.3"));
        assert!(!node_is_ipv4("1.2.3.04"));
        assert!(!node_is_ipv4("256.1.1.1"));
        assert!(!node_is_ipv4("1.2.3"));
        assert!(!node_is_ipv4("1.2.3.4.5"));
        assert!(!node_is_ipv4("1.2.3.-4"));
        assert!(!node_is_ipv4("1.2.3.4 "));
        assert!(!node_is_ipv4(""));
    }

    #[test]
    fn node_ipv6_matches_probes() {
        for ok in [
            "::1", "::", "1::", "1:2:3:4:5:6:7:8", "::ffff:1.2.3.4", "1:2:3:4:5:6:1.2.3.4",
            "fe80::1%eth0", "fe80::1%eth0:80", "1::2", "1:2:3:4:5:6:7::", "fe80::1",
        ] {
            assert!(node_is_ipv6(ok), "expected valid: {ok}");
        }
        for bad in [
            "1::2::3", "::ffff:300.1.1.1", "1.2.3.4::", ":::", "1:2:3:4:5:6:7",
            "1:2:3:4:5:6:7:8:9", "::1%", "fe80::1%", "%eth0", "fe80::1%a%b", "12345::",
            "::12345", "::g1", "1.2.3.4:5::", "::ffff:1.2.3.4:5", "1:2:3:4:5:6:7:8::",
            "1.2.3.4", "abcd", "",
        ] {
            assert!(!node_is_ipv6(bad), "expected invalid: {bad}");
        }
    }

    #[test]
    fn parse_ip_node_gated_matches_oracle_ip_to_bigint() {
        // Canonical inputs agree with the ungated converter.
        assert_eq!(parse_ip_node_gated("10.1.2.3"), parse_ip("10.1.2.3"));
        assert_eq!(parse_ip_node_gated("fe80::1"), parse_ip("fe80::1"));
        // Leading-zero IPv4: the node gate rejects it (the oracle then treats
        // it as a hostname, not an IP) — the ungated converter would accept.
        assert!(parse_ipv4("01.2.3.4").is_some());
        assert_eq!(parse_ip_node_gated("01.2.3.4"), None);
        // Embedded IPv4 in IPv6: the gate passes but the converter rejects
        // (the oracle's group parser does the same) — end-to-end None.
        assert!(node_is_ipv6("::ffff:1.2.3.4"));
        assert_eq!(parse_ip_node_gated("::ffff:1.2.3.4"), None);
        // Zone suffixes strip identically.
        assert_eq!(
            parse_ip_node_gated("fe80::1%eth0"),
            Some(IpValue { family: IpFamily::V6, value: 0xfe80_0000_0000_0000_0000_0000_0000_0001u128 })
        );
        // Families + non-IPs.
        assert_eq!(parse_ip_node_gated("1.2.3.4").map(|i| i.family), Some(IpFamily::V4));
        assert_eq!(parse_ip_node_gated("::1").map(|i| i.family), Some(IpFamily::V6));
        assert_eq!(parse_ip_node_gated("not-an-ip"), None);
        assert_eq!(parse_ip_node_gated(""), None);
    }

    #[test]
    fn whatwg_ipv4_matches_probes() {
        let ok = |s: &str, expect: &str| match whatwg_ipv4_host(s) {
            WhatWgIpv4::Success(v) => assert_eq!(ipv4_u32_to_string(v), expect, "for {s}"),
            _ => panic!("{s} should parse"),
        };
        ok("1.2.3.4", "1.2.3.4");
        ok("127.300", "127.0.1.44");
        ok("1.2.3", "1.2.0.3");
        ok("2852032257", "169.254.143.1");
        ok("0x7f.1", "127.0.0.1");
        ok("0300.0.0.1", "192.0.0.1");
        ok("0x8.0.0.1", "8.0.0.1");
        ok("1.02.3.4", "1.2.3.4");
        ok("127.16777215", "127.255.255.255");
        ok("300", "0.0.1.44");
        ok("127", "0.0.0.127");
        ok("0x1.2", "1.0.0.2");
        ok("1.256", "1.0.1.0");
        ok("1.65536", "1.1.0.0");
        ok("0x10.1", "16.0.0.1");
        ok("0xff.1.1.1", "255.1.1.1");
        ok("1.2.3.0x", "1.2.3.0");
        ok("0x.0x.0x.0x", "0.0.0.0");
        ok("1.65535", "1.0.255.255");

        for s in [
            "1.2.3.4z", "0x1.2.3.4z", "1.2.z4", "z4", "4x", "ff", "1e2", "0xg1",
            "1.2.3.4_", "-a.b", "a-.b", "1.2.3.4-", "z4.b", "1a.b", "a1.b", "ab.1_2",
            "1_2", "-a", "a-.b.c", "z4.b.c", "a_b", "1a", ".a", "a.", "a..b",
            "z4.b.c.d", "1.2.a", "12.a", "ab.cd", "1.2.3.a", "-a.b.c", "a-.b-c",
            "08.z4", "256.z4", "999.1z", "1.2.3.0xg", "1.2.3.z4",
        ] {
            assert_eq!(whatwg_ipv4_host(s), WhatWgIpv4::DomainFallback, "for {s}");
        }

        for s in [
            "08", "08.0.0.1", "09.1.1.1", "1.2.08.4", "4x.1.2.3", "1e2.1.1.1",
            "ff.1.1.1", "z4.1.2.3", "1.z4.3", "0x1z.2.3.4", "00x1.1.1.1",
            "999.1.1.1", "1.2.3.300", "256.1.1.1", "0x100.1.1.1", "127.16777216",
            "1.2.65536", "4294967296", "1..2.3", "0x100000000", "0x7ffffffff",
            "300.1", "1_2.3.4", "1.2.3.4.5.6", "1.2.3.4.5", "1z.2", "1_2.3",
            "1_2_3.4", "z4.1", "zz.1", "z9.1.2.3", "256.1", "65536.1", "65535.1",
            "0x1.08", "1.08", "z4.08", "16777215.1", "16777216.1", "0x100.1",
        ] {
            assert_eq!(whatwg_ipv4_host(s), WhatWgIpv4::HardFail, "for {s}");
        }
    }

    #[test]
    fn whatwg_ipv6_matches_probes() {
        let ok = |s: &str, expect: &str| {
            let got = whatwg_ipv6_host(s).unwrap_or_else(|| panic!("{s} should parse"));
            assert_eq!(got, expect, "for {s}");
        };
        ok("0:0:0:0:0:0:0:0", "::");
        ok("1:0:0:0:0:0:0:0", "1::");
        ok("0:1:0:0:0:0:0:0", "0:1::");
        ok("1:0:0:2:3:4:5:6", "1::2:3:4:5:6");
        ok("1:2:3:4:5:6:0:0", "1:2:3:4:5:6::");
        ok("0:0:1:2:3:4:5:6", "::1:2:3:4:5:6");
        ok("1:0:0:2:0:0:3:4", "1::2:0:0:3:4");
        ok("0:0:0:1:0:0:0:2", "::1:0:0:0:2");
        ok("1:2:3:4:5:6:7:8", "1:2:3:4:5:6:7:8");
        ok("ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff", "ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff");
        ok("::0", "::");
        ok("0::", "::");
        ok("::1.2.3.4", "::102:304");
        ok("::FFFF:1.2.3.4", "::ffff:102:304");
        ok("1:2:3:4:5:6:1.2.3.4", "1:2:3:4:5:6:102:304");
        ok("::ffff:255.255.255.255", "::ffff:ffff:ffff");
        ok("ABCD::ef", "abcd::ef");
        ok("::7f00:0001", "::7f00:1");
        ok("fe80::1", "fe80::1");
        ok("1:2:3:4:5:6:7::", "1:2:3:4:5:6:7:0");

        for bad in [
            "1:0:0:1", "1:0:0:2:0:0:3", "0:0:1:0:0:0:2", "1.2.3.4", "::ffff:127.300",
            "::ffff:08.1.1.1", "::ffff:1.2.3.4.5", "1:2:3:4:5:6:7", "123456::",
            "1::2::3", "::ffff:300.1.1.1", "::ffff:01.2.3.4", "1:2:3:4:5:6:7:8::",
            "fe80::1%25eth0", "",
        ] {
            assert!(whatwg_ipv6_host(bad).is_none(), "for {bad}");
        }
    }
}
