//! `no_proxy` exception parsing/matching — M-06 consolidation: this is the
//! SINGLE oracle-faithful `parseUpstreamNoProxy` / `matchesUpstreamNoProxy`
//! (oracle: `config.ts`). `vb-config` delegates here (REVIEW-2026-12-28
//! M-06), so config-load and worker-boot accept exactly the same entries.
//!
//! Fail-closed: malformed entries return an error instead of being silently
//! dropped (`validateNetworkConfig` parses both eagerly at config load; a
//! bad value must abort startup, never weaken chaining).
//!
//! Oracle fidelity points (each was a divergence before M-06):
//!   - Empty entries (after trim/lowercase/bracket-strip) are SKIPPED
//!     (oracle: `if (!entry) continue`).
//!   - CIDR bits use the oracle's `Number(bitsRaw)` coercion (hex `0x10`
//!     → 16, `""` → 0, `"8.0"` → 8; the bits segment runs to the NEXT
//!     `/`; non-integer/negative/NaN bits are invalid CIDRs).
//!   - IP recognition uses the oracle's `net.isIPv4`/`net.isIPv6` gates
//!     ([`crate::ip::parse_ip_node_gated`]) at parse time (CIDR prefixes,
//!     IP-literal entries) AND at match time — `01.2.3.4` is a HOSTNAME to
//!     the oracle, never an IP.
//!   - Error messages quote `entryRaw.trim()` (the original case, trimmed).
//!   - The loopback set is joined into ONE spec string and re-split
//!     (oracle EgressProxy constructor: `[LOOPBACK, ...np].join(",")`).

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::ip::{ip_in_cidr, parse_ip_node_gated, IpFamily, IpValue};
use crate::js::{hostname_re, js_is_integer, js_lowercase, js_number, js_trim, split_comma_ws};

pub use crate::upstream::{UpstreamProxy, UpstreamProxyError};

/// Loopback entries that are always direct and cannot be removed
/// (`config.ts` `UPSTREAM_NO_PROXY_LOOPBACK`; appended by the
/// `EgressProxy` constructor in `egress-proxy.ts`).
pub const LOOPBACK_NO_PROXY: &str = "localhost,127.0.0.0/8,::1";

/// A parsed CIDR exception: family + base address + prefix bits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CidrRule {
    pub family: IpFamily,
    pub prefix: IpValue,
    pub bits: u8,
}

/// Parsed no_proxy exception set (`config.ts` `UpstreamNoProxySet`; the
/// oracle stores `"*"` among `domains`, this port keeps a dedicated
/// `wildcard` flag — the re-serialization in
/// [`crate::config::EgressConfigInput::upstream_no_proxy_entries`] emits
/// `"*"` first, so the round trip is behavior-identical).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UpstreamNoProxySet {
    /// `*` entry: everything bypasses the upstream proxy.
    pub wildcard: bool,
    /// Lowercase domains (leading dot stripped); match host and `*.host`.
    pub domains: Vec<String>,
    /// IP literals (normalized, no brackets).
    pub ips: Vec<String>,
    /// CIDR ranges (v4 and v6).
    pub cidrs: Vec<CidrRule>,
}

/// Fail-closed parse errors for no_proxy entries (TS throws with the raw
/// entry quoted; the raw text is preserved here, trimmed per the oracle's
/// `entryRaw.trim()`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NoProxyError {
    /// Not an IP/CIDR-shaped entry (invalid prefix, non-integer or negative
    /// bits, or a bits segment that is not a JS number).
    InvalidCidr { entry: String },
    /// Prefix length exceeds the family width (/32 v4, /128 v6).
    CidrPrefixTooWide { entry: String, max_bits: u8, family: IpFamily },
    /// Not a valid hostname per the TS `HOSTNAME_RE` charset.
    InvalidHost { entry: String },
}

impl core::fmt::Display for NoProxyError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            NoProxyError::InvalidCidr { entry } => {
                write!(f, "egress.upstreamNoProxy: invalid CIDR '{entry}'")
            }
            // Oracle: `exceeds /${maxBits} for IPv${family}` — IpFamily's
            // Display already renders "IPv4"/"IPv6".
            NoProxyError::CidrPrefixTooWide { entry, max_bits, family } => write!(
                f,
                "egress.upstreamNoProxy: CIDR '{entry}' exceeds /{max_bits} for {family}"
            ),
            NoProxyError::InvalidHost { entry } => {
                write!(f, "egress.upstreamNoProxy: invalid host entry '{entry}'")
            }
        }
    }
}

/// Split a raw no_proxy spec (string form: comma/whitespace separated) into
/// entries. Mirrors `spec.split(/[,\s]+/)` (empty runs collapse; empty
/// segments never appear — the parser additionally skips empty entries for
/// the array form, matching the oracle's `if (!entry) continue`).
pub fn split_no_proxy_spec(spec: &str) -> Vec<String> {
    split_comma_ws(spec)
}

/// Parse one no_proxy entry (fail-closed). `Ok(None)` for entries the
/// oracle skips (`if (!entry) continue`: empty after trim/bracket-strip).
fn parse_entry(entry_raw: &str) -> Result<Option<EntryKind>, NoProxyError> {
    // TS: trim().toLowerCase(), one leading '[' and one trailing ']'
    // stripped (oracle: replace(/^\[/, "") / replace(/\]$/, "")).
    let mut entry = js_lowercase(js_trim(entry_raw));
    if let Some(rest) = entry.strip_prefix('[') {
        entry = rest.to_string();
    }
    if let Some(rest) = entry.strip_suffix(']') {
        entry = rest.to_string();
    }
    if entry.is_empty() {
        return Ok(None);
    }
    if entry == "*" {
        return Ok(Some(EntryKind::Wildcard));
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
        let ip = parse_ip_node_gated(prefix_raw);
        if ip.is_none() || !js_is_integer(bits) || bits < 0.0 {
            return Err(NoProxyError::InvalidCidr { entry: js_trim(entry_raw).to_string() });
        }
        let ip = ip.unwrap_or(IpValue { family: IpFamily::V4, value: 0 }); // guarded above
        let max_bits = ip.family.bits();
        if bits > f64::from(u32::from(max_bits)) {
            return Err(NoProxyError::CidrPrefixTooWide {
                entry: js_trim(entry_raw).to_string(),
                max_bits,
                family: ip.family,
            });
        }
        return Ok(Some(EntryKind::Cidr(CidrRule {
            family: ip.family,
            prefix: ip,
            bits: bits as u8,
        })));
    }
    if parse_ip_node_gated(&entry).is_some() {
        return Ok(Some(EntryKind::Ip(entry)));
    }
    // Domain: leading dot stripped, then the TS HOSTNAME_RE charset check.
    let domain = entry.strip_prefix('.').unwrap_or(&entry);
    if !hostname_re(domain) {
        return Err(NoProxyError::InvalidHost { entry: js_trim(entry_raw).to_string() });
    }
    Ok(Some(EntryKind::Domain(domain.to_string())))
}

enum EntryKind {
    Wildcard,
    Domain(String),
    Ip(String),
    Cidr(CidrRule),
}

/// Parse a no_proxy spec string (comma/whitespace separated), fail-closed.
pub fn parse_upstream_no_proxy(spec: &str) -> Result<UpstreamNoProxySet, NoProxyError> {
    entries_to_set(&split_no_proxy_spec(spec))
}

/// Parse a no_proxy spec given as explicit entries (the TS `string[]` form),
/// fail-closed.
pub fn parse_upstream_no_proxy_entries(entries: &[String]) -> Result<UpstreamNoProxySet, NoProxyError> {
    entries_to_set(entries)
}

fn entries_to_set(entries: &[String]) -> Result<UpstreamNoProxySet, NoProxyError> {
    let mut out = UpstreamNoProxySet::default();
    for entry_raw in entries {
        match parse_entry(entry_raw)? {
            Some(EntryKind::Wildcard) => out.wildcard = true,
            Some(EntryKind::Domain(d)) => out.domains.push(d),
            Some(EntryKind::Ip(ip)) => out.ips.push(ip),
            Some(EntryKind::Cidr(c)) => out.cidrs.push(c),
            None => {} // oracle: `if (!entry) continue`
        }
    }
    Ok(out)
}

/// The `EgressProxy` constructor behavior: the loopback set is always
/// appended and can never be removed. The oracle joins
/// `[UPSTREAM_NO_PROXY_LOOPBACK, ...entries]` with `","` into ONE spec
/// string and re-splits it (`parseUpstreamNoProxy(string)`), so entries
/// containing separators are split too — mirrored here.
pub fn parse_upstream_no_proxy_with_loopback(entries: &[String]) -> Result<UpstreamNoProxySet, NoProxyError> {
    let joined = format!("{LOOPBACK_NO_PROXY},{}", entries.join(","));
    entries_to_set(&split_no_proxy_spec(&joined))
}

/// Strip brackets/port and lowercase a host for no_proxy matching
/// (`config.ts` `noProxyHost`).
fn no_proxy_host(host: &str) -> String {
    let h = js_lowercase(host);
    if let Some(rest) = h.strip_prefix('[') {
        // Bracketed IPv6 ([::1]:8080) — everything inside the brackets.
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
/// proxy (`config.ts` `matchesUpstreamNoProxy`).
pub fn matches_upstream_no_proxy(host: &str, set: &UpstreamNoProxySet) -> bool {
    if set.wildcard {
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
    // M-06: the match-time host gate is the oracle's `ipToBigInt`
    // (node-gated) — a leading-zero "IP" like 01.2.3.4 is a hostname to the
    // oracle and must not match CIDR rules.
    if let Some(ip) = parse_ip_node_gated(&h) {
        for c in &set.cidrs {
            if ip_in_cidr(&ip, &c.prefix, c.bits) {
                return true;
            }
        }
    }
    false
}

/// Decide how a target should be dialed when upstream chaining is configured
/// (`egress-proxy.ts` `connectUpstream` / `isDirectUpstream`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpstreamRoute {
    /// No upstream proxy configured (or target matches no_proxy): dial direct.
    Direct,
    /// Chain through the upstream proxy (CONNECT or absolute-form HTTP).
    ViaProxy,
}

/// Routing decision for one target host.
pub fn route_for(host: &str, upstream: Option<&UpstreamProxy>, no_proxy: &UpstreamNoProxySet) -> UpstreamRoute {
    match upstream {
        // TS: `if (this.upstream && !this.isDirectUpstream(host))` → proxy,
        // else direct. No upstream ⇒ always direct.
        None => UpstreamRoute::Direct,
        Some(_) if matches_upstream_no_proxy(host, no_proxy) => UpstreamRoute::Direct,
        Some(_) => UpstreamRoute::ViaProxy,
    }
}