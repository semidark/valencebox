//! `no_proxy` exception parsing/matching and upstream-proxy URL parsing —
//! pure ports of `config.ts` `parseUpstreamNoProxy`,
//! `matchesUpstreamNoProxy`, `noProxyHost`, `UPSTREAM_NO_PROXY_LOOPBACK` and
//! `parseUpstreamProxy`.
//!
//! Fail-closed: malformed entries/URLs return an error instead of being
//! silently dropped (`validateNetworkConfig` parses both eagerly at config
//! load; a bad value must abort startup, never weaken chaining).

use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::ip::{ip_in_cidr, parse_ip, IpFamily, IpValue};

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

/// Parsed no_proxy exception set (`config.ts` `UpstreamNoProxySet`).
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
/// entry quoted; the raw text is preserved here).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NoProxyError {
    /// Not an IP/CIDR-shaped entry (invalid prefix, non-integer or negative
    /// bits, or more than one `/`).
    InvalidCidr { entry: String },
    /// Prefix length exceeds the family width (/32 v4, /128 v6).
    CidrPrefixTooWide { entry: String, max_bits: u8 },
    /// Not a valid hostname per the TS `HOSTNAME_RE` charset.
    InvalidHost { entry: String },
}

impl core::fmt::Display for NoProxyError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            NoProxyError::InvalidCidr { entry } => {
                write!(f, "egress.upstreamNoProxy: invalid CIDR '{entry}'")
            }
            NoProxyError::CidrPrefixTooWide { entry, max_bits } => write!(
                f,
                "egress.upstreamNoProxy: CIDR '{entry}' exceeds /{max_bits} for the address family"
            ),
            NoProxyError::InvalidHost { entry } => {
                write!(f, "egress.upstreamNoProxy: invalid host entry '{entry}'")
            }
        }
    }
}

/// Split a raw no_proxy spec (string form: comma/whitespace separated) into
/// entries. Mirrors `spec.split(/[,\s]+/)` after trim.
pub fn split_no_proxy_spec(spec: &str) -> Vec<String> {
    spec.split([',', ' ', '\t', '\n', '\r'])
        .map(str::trim)
        .filter(|e| !e.is_empty())
        .map(str::to_string)
        .collect()
}

/// Parse one no_proxy entry (fail-closed).
fn parse_entry(entry_raw: &str) -> Result<EntryKind, NoProxyError> {
    // TS: trim().toLowerCase(), strip one leading '[' and one trailing ']'.
    let entry = entry_raw
        .trim()
        .to_ascii_lowercase()
        .strip_prefix('[')
        .map(String::from)
        .unwrap_or_else(|| entry_raw.trim().to_ascii_lowercase());
    let entry = entry
        .strip_suffix(']')
        .map(String::from)
        .unwrap_or(entry);

    if entry == "*" {
        return Ok(EntryKind::Wildcard);
    }
    if entry.contains('/') {
        let mut parts = entry.split('/');
        let prefix_raw = parts.next().unwrap_or("");
        let bits_raw = match parts.next() {
            Some(b) => b,
            None => return Err(NoProxyError::InvalidCidr { entry: entry_raw.to_string() }),
        };
        // Strict on purpose (TS `Number(bitsRaw)` also accepted "8.0"; here
        // only plain digits pass — fail-closed on anything else).
        if parts.next().is_some()
            || bits_raw.is_empty()
            || !bits_raw.bytes().all(|b| b.is_ascii_digit())
        {
            return Err(NoProxyError::InvalidCidr { entry: entry_raw.to_string() });
        }
        let bits: u32 = bits_raw.parse().map_err(|_| NoProxyError::InvalidCidr { entry: entry_raw.to_string() })?;
        let ip = parse_ip(prefix_raw)
            .ok_or_else(|| NoProxyError::InvalidCidr { entry: entry_raw.to_string() })?;
        let max_bits = u32::from(ip.family.bits());
        if bits > max_bits {
            return Err(NoProxyError::CidrPrefixTooWide {
                entry: entry_raw.to_string(),
                max_bits: ip.family.bits(),
            });
        }
        return Ok(EntryKind::Cidr(CidrRule {
            family: ip.family,
            prefix: ip,
            bits: bits as u8,
        }));
    }
    if parse_ip(&entry).is_some() {
        return Ok(EntryKind::Ip(entry));
    }
    // Domain: leading dot stripped, then the TS HOSTNAME_RE charset check.
    let domain = entry.strip_prefix('.').unwrap_or(&entry);
    if !is_hostname(domain) {
        return Err(NoProxyError::InvalidHost { entry: entry_raw.to_string() });
    }
    Ok(EntryKind::Domain(domain.to_string()))
}

enum EntryKind {
    Wildcard,
    Domain(String),
    Ip(String),
    Cidr(CidrRule),
}

/// `config.ts` HOSTNAME_RE: `^[a-z0-9]([a-z0-9-]*[a-z0-9])?(\.…)*$`
/// (input is already lowercased by the caller).
fn is_hostname(s: &str) -> bool {
    !s.is_empty() && s.split('.').all(is_label)
}

fn is_label(label: &str) -> bool {
    let b = label.as_bytes();
    if b.is_empty() {
        return false;
    }
    if !(b[0].is_ascii_alphanumeric()) {
        return false;
    }
    if b.len() > 1 && !(b[b.len() - 1].is_ascii_alphanumeric()) {
        return false;
    }
    if b.len() > 2 {
        return b[1..b.len() - 1].iter().all(|c| c.is_ascii_alphanumeric() || *c == b'-');
    }
    true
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
            EntryKind::Wildcard => out.wildcard = true,
            EntryKind::Domain(d) => out.domains.push(d),
            EntryKind::Ip(ip) => out.ips.push(ip),
            EntryKind::Cidr(c) => out.cidrs.push(c),
        }
    }
    Ok(out)
}

/// The `EgressProxy` constructor behavior: the loopback set is always
/// appended and can never be removed (`[LOOPBACK, ...user].join(",")`).
pub fn parse_upstream_no_proxy_with_loopback(entries: &[String]) -> Result<UpstreamNoProxySet, NoProxyError> {
    let mut all = split_no_proxy_spec(LOOPBACK_NO_PROXY);
    all.extend(entries.iter().cloned());
    entries_to_set(&all)
}

/// Strip brackets/port and lowercase a host for no_proxy matching
/// (`config.ts` `noProxyHost`).
fn no_proxy_host(host: &str) -> String {
    let h = host.to_ascii_lowercase();
    if let Some(rest) = h.strip_prefix('[') {
        // Bracketed IPv6 ([::1]:8080) — everything inside the brackets.
        return match rest.find(']') {
            Some(end) => alloc::string::ToString::to_string(&rest[..end]),
            None => rest.to_string(),
        };
    }
    // Strip a trailing :port when present (bare IPv6 has multiple colons).
    if h.matches(':').count() == 1 {
        return h.split(':').next().unwrap_or(&h).to_string();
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
    if set.ips.contains(&h) {
        return true;
    }
    for d in &set.domains {
        if h == *d || h.ends_with(&alloc::format!(".{d}")) {
            return true;
        }
    }
    if let Some(ip) = parse_ip(&h) {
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
