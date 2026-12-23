//! IP address helpers, ported from the oracle's `config.ts`.
//!
//! Three distinct parsers exist because the oracle uses three different
//! authorities:
//!
//! 1. [`node_is_ipv4`] / [`node_is_ipv6`] mirror Node's `net.isIPv4` /
//!    `net.isIPv6` — the gate `parseUpstreamNoProxy` applies to decide
//!    whether a no_proxy entry is an IP literal.
//!
//! 2. [`whatwg_ipv4_host`] / [`whatwg_ipv6_host`] mirror Node 24's `URL`
//!    host parsing (the authority `parseUpstreamProxy` uses). Node 24
//!    punycodes non-ASCII hosts; this crate rejects them as invalid
//!    (documented divergence, zero deps). Embedded IPv4 inside a
//!    bracketed IPv6 host is validated with [`node_is_ipv4`] (probe:
//!    `[::ffff:127.300]` is INVALID, which the WHATWG IPv4 parser would
//!    accept).
//!
//! 3. [`ipv4_to_bigint`] / [`ipv6_to_bigint`] / [`ip_to_bigint`] mirror the
//!    oracle's own converters (used by CIDR matching). `ipv6ToBigInt`
//!    pads `::` with zeros between head and tail, splits on ALL `::`
//!    occurrences, and does NOT support embedded IPv4 (so
//!    `::ffff:1.2.3.4` passes the gate but converts to `None` — mirrored
//!    faithfully).

/// A parsed IP address: family (4 or 6) and its numeric value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IpNumber {
    pub family: u8,
    pub value: u128,
}

// ---- Node `net.isIPv4` / `net.isIPv6` (the no_proxy gate) ----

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

// ---- Oracle converters (ipv4ToBigInt / ipv6ToBigInt / ipToBigInt) ----

/// Oracle `ipv4ToBigInt`: exactly 4 parts, each `^\d{1,3}$` and ≤ 255.
/// (Leading zeros are tolerated HERE but unreachable via [`ip_to_bigint`],
/// which gates on [`node_is_ipv4`] first.)
pub fn ipv4_to_bigint(s: &str) -> Option<u128> {
    let parts: Vec<&str> = s.split('.').collect();
    if parts.len() != 4 {
        return None;
    }
    let mut v: u128 = 0;
    for p in parts {
        if p.is_empty() || p.len() > 3 || !p.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        let n: u32 = p.parse().ok()?;
        if n > 255 {
            return None;
        }
        v = (v << 8) | (n as u128);
    }
    Some(v)
}

/// Oracle `ipv6ToBigInt`: zone stripped at the first `%`; the bare form
/// must contain `:`; split on ALL `::` occurrences (more than two halves
/// → `None`); with `::`, head/tail groups are hex 1-4 chars and
/// `fill = 8 - head - tail` zeros are inserted BETWEEN them (`fill < 1`
/// → `None`); without, exactly 8 hex groups. Embedded IPv4 is NOT
/// supported (its group fails the hex regex → `None`).
pub fn ipv6_to_bigint(s: &str) -> Option<u128> {
    let bare = s.split('%').next().unwrap_or("");
    if !bare.contains(':') {
        return None;
    }
    let halves: Vec<&str> = split_all_double_colon(bare);
    if halves.len() > 2 {
        return None;
    }
    let parse_group = |g: &str| -> Option<u16> {
        if g.is_empty() || g.len() > 4 || !g.chars().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        u16::from_str_radix(g, 16).ok()
    };
    let groups: Vec<u16> = if halves.len() == 2 {
        let head: Vec<&str> = if halves[0].is_empty() { vec![] } else { halves[0].split(':').collect() };
        let tail: Vec<&str> = if halves[1].is_empty() { vec![] } else { halves[1].split(':').collect() };
        let mut head_vals: Vec<u16> = vec![];
        for g in &head {
            head_vals.push(parse_group(g)?);
        }
        let mut tail_vals: Vec<u16> = vec![];
        for g in &tail {
            tail_vals.push(parse_group(g)?);
        }
        let fill = 8i32 - head.len() as i32 - tail.len() as i32;
        if fill < 1 {
            return None;
        }
        // Oracle: [...head, ...fill("0"), ...tail] — padding between head and tail.
        let mut out: Vec<u16> = head_vals;
        out.extend(std::iter::repeat_n(0u16, fill as usize));
        out.extend(tail_vals);
        out
    } else {
        let groups: Vec<&str> = bare.split(':').collect();
        if groups.len() != 8 {
            return None;
        }
        let mut out = vec![];
        for g in groups {
            out.push(parse_group(g)?);
        }
        out
    };
    let mut v: u128 = 0;
    for g in groups {
        v = (v << 16) | (g as u128);
    }
    Some(v)
}

/// Split on ALL occurrences of `::` (JS `String.prototype.split`
/// semantics, non-overlapping, left to right).
fn split_all_double_colon(s: &str) -> Vec<&str> {
    let mut out = vec![];
    let mut rest = s;
    loop {
        match find_double_colon(rest) {
            Some(idx) => {
                out.push(&rest[..idx]);
                rest = &rest[idx + 2..];
            }
            None => {
                out.push(rest);
                break;
            }
        }
    }
    out
}

/// Oracle `ipToBigInt`: [`node_is_ipv4`] then [`ipv4_to_bigint`], else
/// [`node_is_ipv6`] then [`ipv6_to_bigint`]; `None` otherwise (including
/// embedded IPv4 in an IPv6 address, which the oracle's group parser
/// rejects).
pub fn ip_to_bigint(s: &str) -> Option<IpNumber> {
    if node_is_ipv4(s) {
        let v = ipv4_to_bigint(s)?;
        return Some(IpNumber { family: 4, value: v });
    }
    if node_is_ipv6(s) {
        let v = ipv6_to_bigint(s)?;
        return Some(IpNumber { family: 6, value: v });
    }
    None
}

/// Right-shift a u128 by `shift`, returning 0 when `shift >= 128`
/// (JS bigint semantics; Rust `>>` panics at/above the width).
pub fn bigint_shr(value: u128, shift: u32) -> u128 {
    if shift >= 128 {
        0
    } else {
        value >> shift
    }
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
                    full.extend(std::iter::repeat_n(0u16, fill));
                }
                full.push(*g);
            }
            if ci >= groups.len() {
                full.extend(std::iter::repeat_n(0u16, fill));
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

    #[test]
    fn oracle_ip_converter_semantics() {
        assert_eq!(ipv4_to_bigint("1.2.3.4"), Some(0x01020304));
        assert_eq!(ipv4_to_bigint("1.2.3"), None);
        assert_eq!(ipv4_to_bigint("256.1.1.1"), None);
        assert_eq!(ipv4_to_bigint("1.2.3.04"), Some(0x01020304)); // leading zero tolerated here
        assert_eq!(ipv6_to_bigint("::1"), Some(1));
        assert_eq!(ipv6_to_bigint("::"), Some(0));
        assert_eq!(ipv6_to_bigint("fe80::1"), Some(0xfe80_0000_0000_0000_0000_0000_0000_0001u128));
        assert_eq!(ipv6_to_bigint("1:2:3:4:5:6:7:8"), Some(0x0001_0002_0003_0004_0005_0006_0007_0008u128));
        // Embedded IPv4 passes the gate but converts to None (oracle quirk).
        assert!(node_is_ipv6("::ffff:1.2.3.4"));
        assert_eq!(ipv6_to_bigint("::ffff:1.2.3.4"), None);
        // Zone stripped at first '%'.
        assert_eq!(ipv6_to_bigint("fe80::1%eth0"), Some(0xfe80_0000_0000_0000_0000_0000_0000_0001u128));
        // More than two "::" halves → None.
        assert_eq!(ipv6_to_bigint("1::2::3"), None);
        // "::" split on ALL occurrences; "1::2" pads between.
        assert_eq!(ipv6_to_bigint("1::2"), Some(0x0001_0000_0000_0000_0000_0000_0000_0002u128));
        // No colon → None.
        assert_eq!(ipv6_to_bigint("1.2.3.4"), None);

        assert_eq!(ip_to_bigint("::1"), Some(IpNumber { family: 6, value: 1 }));
        assert_eq!(ip_to_bigint("1.2.3.4"), Some(IpNumber { family: 4, value: 0x01020304 }));
        assert_eq!(ip_to_bigint("not-an-ip"), None);
        // The documented quirk end-to-end: gate passes, conversion fails.
        assert_eq!(ip_to_bigint("::ffff:1.2.3.4"), None);
    }

    #[test]
    fn bigint_shr_matches_js() {
        assert_eq!(bigint_shr(0xff, 0), 0xff);
        assert_eq!(bigint_shr(0xff, 8), 0);
        assert_eq!(bigint_shr(1, 128), 0); // JS: 1n >> 128n === 0n
        assert_eq!(bigint_shr(0, 200), 0);
    }
}
