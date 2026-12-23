//! IPv4/IPv6/CIDR matching and no_proxy exception parsing (oracle:
//! `config.ts` `parseUpstreamNoProxy` / `matchesUpstreamNoProxy`).

use vb_egress::ip::{ip_in_cidr, parse_ip, parse_ipv4, parse_ipv6, IpFamily};
use vb_egress::no_proxy::{
    matches_upstream_no_proxy, parse_upstream_no_proxy, parse_upstream_no_proxy_entries,
    parse_upstream_no_proxy_with_loopback, route_for, NoProxyError, UpstreamRoute,
};
use vb_egress::upstream::parse_upstream_proxy;

// ---- raw IP parsing ----

#[test]
fn ipv4_matching() {
    let ip = parse_ip("10.1.2.3").unwrap();
    assert_eq!(ip.family, IpFamily::V4);
    let base = parse_ip("10.0.0.0").unwrap();
    assert!(ip_in_cidr(&ip, &base, 8));
    // /9 boundary: 10.0.0.0/9 spans 10.0–10.127, so 10.1.2.3 is INSIDE;
    // 10.128.0.0/9 excludes it.
    assert!(ip_in_cidr(&ip, &base, 9));
    assert!(!ip_in_cidr(&ip, &parse_ip("10.128.0.0").unwrap(), 9));
    assert!(ip_in_cidr(&ip, &parse_ip("10.1.2.3").unwrap(), 32));
    // Different second octet ⇒ outside a /16 of 10.2.0.0; inside 10.0.0.0/8.
    assert!(!ip_in_cidr(&ip, &parse_ip("10.2.0.0").unwrap(), 16));
    assert!(!ip_in_cidr(&parse_ip("192.168.9.9").unwrap(), &base, 8));
}

#[test]
fn ipv6_matching() {
    let ip = parse_ip("fe80::abcd:1").unwrap();
    assert_eq!(ip.family, IpFamily::V6);
    assert!(ip_in_cidr(&ip, &parse_ip("fe80::").unwrap(), 10));
    // fe80::/10 and fe90::/10 overlap (both start 0b11111110 10…); a real
    // exclusion needs a different high-order pattern, e.g. fec0::/10.
    assert!(ip_in_cidr(&ip, &parse_ip("fe90::").unwrap(), 10));
    assert!(!ip_in_cidr(&ip, &parse_ip("fec0::").unwrap(), 10));
    // Loopback /128.
    let one = parse_ip("::1").unwrap();
    assert!(ip_in_cidr(&one, &parse_ip("::1").unwrap(), 128));
    assert!(!ip_in_cidr(&one, &parse_ip("::2").unwrap(), 128));
    // ::/0 matches any v6.
    assert!(ip_in_cidr(&ip, &parse_ip("::").unwrap(), 0));
    // Cross-family never matches.
    let v4 = parse_ip("10.0.0.1").unwrap();
    assert!(!ip_in_cidr(&v4, &parse_ip("::").unwrap(), 0));
}

#[test]
fn malformed_ips_rejected() {
    assert_eq!(parse_ipv4("1.2.3.999"), None);
    assert_eq!(parse_ipv4("1.2.3"), None);
    assert_eq!(parse_ipv6(":::1"), None);
    assert_eq!(parse_ip("not-an-ip"), None);
}

// ---- no_proxy parsing ----

#[test]
fn parse_spec_string_form() {
    let set = parse_upstream_no_proxy("localhost, .corp.example, 10.1.2.3, 192.168.0.0/16, fe80::/10").unwrap();
    assert!(!set.wildcard);
    assert!(set.domains.contains(&"localhost".to_string()));
    assert!(set.domains.contains(&"corp.example".to_string())); // leading dot stripped
    assert!(set.ips.contains(&"10.1.2.3".to_string()));
    assert_eq!(set.cidrs.len(), 2);
    assert_eq!(set.cidrs[0].family, IpFamily::V4);
    assert_eq!(set.cidrs[0].bits, 16);
    assert_eq!(set.cidrs[1].family, IpFamily::V6);
    assert_eq!(set.cidrs[1].bits, 10);
}

#[test]
fn parse_entries_form_and_whitespace() {
    let entries: Vec<String> = ["  sub.corp.example  ", "127.0.0.1"].iter().map(|s| s.to_string()).collect();
    let set = parse_upstream_no_proxy_entries(&entries).unwrap();
    assert!(set.domains.contains(&"sub.corp.example".to_string()));
    assert!(set.ips.contains(&"127.0.0.1".to_string()));
    // Whitespace-separated single string.
    let set2 = parse_upstream_no_proxy("a.example b.example").unwrap();
    assert_eq!(set2.domains.len(), 2);
}

#[test]
fn parse_wildcard() {
    let set = parse_upstream_no_proxy("*").unwrap();
    assert!(set.wildcard);
    assert!(matches_upstream_no_proxy("anything.example", &set));
}

#[test]
fn parse_fail_closed() {
    // Invalid CIDR prefix.
    assert!(matches!(
        parse_upstream_no_proxy("10.0.0.0/xx"),
        Err(NoProxyError::InvalidCidr { .. })
    ));
    // Prefix too wide for family.
    assert!(matches!(
        parse_upstream_no_proxy("10.0.0.0/33"),
        Err(NoProxyError::CidrPrefixTooWide { max_bits: 32, .. })
    ));
    assert!(matches!(
        parse_upstream_no_proxy("::1/129"),
        Err(NoProxyError::CidrPrefixTooWide { max_bits: 128, .. })
    ));
    // Negative / non-integer bits.
    assert!(matches!(
        parse_upstream_no_proxy("10.0.0.0/-1"),
        Err(NoProxyError::InvalidCidr { .. })
    ));
    assert!(matches!(
        parse_upstream_no_proxy("10.0.0.0/8.5"),
        Err(NoProxyError::InvalidCidr { .. })
    ));
    // Invalid host charset (underscore, trailing dot handled by label check).
    assert!(matches!(
        parse_upstream_no_proxy("bad_host.example"),
        Err(NoProxyError::InvalidHost { .. })
    ));
    assert!(matches!(
        parse_upstream_no_proxy("-bad.example"),
        Err(NoProxyError::InvalidHost { .. })
    ));
    // Error messages quote the raw entry (TS behavior).
    let err = parse_upstream_no_proxy("10.0.0.0/99").unwrap_err();
    assert!(err.to_string().contains("10.0.0.0/99"), "{err}");
}

// ---- no_proxy matching ----

#[test]
fn match_domains_suffix_and_apex() {
    let set = parse_upstream_no_proxy(".corp.example").unwrap();
    assert!(matches_upstream_no_proxy("corp.example", &set)); // apex
    assert!(matches_upstream_no_proxy("intranet.corp.example", &set));
    assert!(!matches_upstream_no_proxy("notcorp.example", &set));
    assert!(!matches_upstream_no_proxy("corp.example.evil.net", &set));
}

#[test]
fn match_ips_and_cidrs() {
    let set = parse_upstream_no_proxy("10.1.2.3, 172.16.0.0/12, ::1, fd00::/8").unwrap();
    assert!(matches_upstream_no_proxy("10.1.2.3", &set));
    assert!(!matches_upstream_no_proxy("10.1.2.4", &set));
    assert!(matches_upstream_no_proxy("172.31.255.254", &set));
    assert!(!matches_upstream_no_proxy("172.32.0.1", &set));
    assert!(matches_upstream_no_proxy("::1", &set));
    assert!(!matches_upstream_no_proxy("::2", &set));
    assert!(matches_upstream_no_proxy("fd12:3456::1", &set));
    assert!(!matches_upstream_no_proxy("fe80::1", &set));
}

#[test]
fn match_host_with_port_and_brackets() {
    let set = parse_upstream_no_proxy("127.0.0.0/8, corp.example, ::1").unwrap();
    assert!(matches_upstream_no_proxy("127.0.0.1:8080", &set)); // host:port
    assert!(matches_upstream_no_proxy("[::1]:443", &set)); // bracketed IPv6 + port
    assert!(matches_upstream_no_proxy("intranet.corp.example:80", &set));
    assert!(!matches_upstream_no_proxy("external.example:443", &set));
}

#[test]
fn loopback_always_direct() {
    // The EgressProxy constructor appends LOOPBACK_NO_PROXY; an empty user
    // list still bypasses the upstream proxy for loopback targets.
    let set = parse_upstream_no_proxy_with_loopback(&[]).unwrap();
    assert!(matches_upstream_no_proxy("localhost", &set));
    assert!(matches_upstream_no_proxy("127.5.5.5", &set));
    assert!(matches_upstream_no_proxy("::1", &set));
    assert!(!matches_upstream_no_proxy("example.com", &set));
    // Loopback cannot be "removed": user entries are additive.
    let set2 = parse_upstream_no_proxy_with_loopback(&["corp.example".to_string()]).unwrap();
    assert!(matches_upstream_no_proxy("localhost", &set2));
    assert!(matches_upstream_no_proxy("a.corp.example", &set2));
}

// ---- upstream routing ----

#[test]
fn route_for_decides_direct_vs_proxy() {
    let upstream = parse_upstream_proxy("http://proxy.corp:3128").unwrap();
    let no_proxy = parse_upstream_no_proxy_with_loopback(&["corp.example".to_string()]).unwrap();
    assert_eq!(route_for("intranet.corp.example", Some(&upstream), &no_proxy), UpstreamRoute::Direct);
    assert_eq!(route_for("127.0.0.1", Some(&upstream), &no_proxy), UpstreamRoute::Direct);
    assert_eq!(route_for("api.openai.com", Some(&upstream), &no_proxy), UpstreamRoute::ViaProxy);
    // No upstream configured ⇒ always direct, no_proxy irrelevant.
    assert_eq!(route_for("anything", None, &no_proxy), UpstreamRoute::Direct);
}
