//! IP address parsing and CIDR containment, mirroring the numeric core of
//! `config.ts` (`ipv4ToBigInt`, `ipv6ToBigInt`, `ipToBigInt`, and the CIDR
//! comparison inside `matchesUpstreamNoProxy`).
//!
//! Ported semantics:
//!   - IPv4: exactly four dot-separated 1–3 digit octets, each 0–255
//!     (leading zeros accepted, matching `config.ts`'s `/^\d{1,3}$/` octet
//!     check — its `net.isIPv4` gate is not reproduced here).
//!   - IPv6: standard `::` expansion, optional `%zone` suffix stripped,
//!     1–4 hex digit groups. Embedded IPv4 (`::ffff:1.2.3.4`) is rejected,
//!     matching `config.ts` (its group parser rejects dotted groups), and
//!     `::` may not expand to zero groups (`fill < 1` rejection).

use alloc::format;
use alloc::string::String;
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
}
