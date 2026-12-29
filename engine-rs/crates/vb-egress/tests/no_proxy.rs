//! IPv4/IPv6/CIDR matching and no_proxy exception parsing (oracle:
//! `config.ts` `parseUpstreamNoProxy` / `matchesUpstreamNoProxy`).

use vb_egress::ip::{ip_in_cidr, parse_ip, parse_ipv4, parse_ipv6, IpFamily};
use vb_egress::no_proxy::{
    matches_upstream_no_proxy, parse_upstream_no_proxy, parse_upstream_no_proxy_entries,
    parse_upstream_no_proxy_with_loopback, route_for, NoProxyError, UpstreamNoProxySet, UpstreamRoute,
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

// ---- M-06 (REVIEW-2026-12-28): oracle-faithful regressions ----

#[test]
fn m06_empty_entries_are_skipped() {
    // Oracle: `if (!entry) continue` — whitespace-only/empty entries (both
    // forms) are skipped, never errors. The pre-M-06 parser failed the
    // array form with InvalidHost.
    let set = parse_upstream_no_proxy(" , , ").unwrap();
    assert_eq!(set, UpstreamNoProxySet::default());
    let entries: Vec<String> = ["", "   ", "a.example"].iter().map(|s| s.to_string()).collect();
    let set = parse_upstream_no_proxy_entries(&entries).unwrap();
    assert_eq!(set.domains, vec!["a.example".to_string()]);
    // A string spec that is ONLY separators collapses to the empty set.
    assert_eq!(parse_upstream_no_proxy(",").unwrap(), UpstreamNoProxySet::default());
}

#[test]
fn m06_cidr_bits_use_js_number_coercion() {
    // Number("0x10") === 16 → valid /16 (the pre-M-06 parser rejected hex).
    let set = parse_upstream_no_proxy("10.0.0.0/0x10").unwrap();
    assert_eq!(set.cidrs[0].bits, 16);
    // Number("") === 0 → "10.0.0.0/" is a valid /0 CIDR (oracle quirk; the
    // pre-M-06 parser rejected the empty bits segment).
    let set = parse_upstream_no_proxy("10.0.0.0/").unwrap();
    assert_eq!(set.cidrs[0].bits, 0);
    // Number("8.0") === 8 → valid (the pre-M-06 parser required plain digits).
    let set = parse_upstream_no_proxy("10.0.0.0/8.0").unwrap();
    assert_eq!(set.cidrs[0].bits, 8);
    // The bits segment ends at the NEXT '/': "a/b/c" → bits "b" (JS
    // split destructuring; the pre-M-06 parser rejected extra segments).
    let set = parse_upstream_no_proxy("10.0.0.0/8/8").unwrap();
    assert_eq!(set.cidrs[0].bits, 8);
    // Number("Infinity") is not an integer → invalid CIDR.
    assert!(matches!(
        parse_upstream_no_proxy("10.0.0.0/Infinity"),
        Err(NoProxyError::InvalidCidr { .. })
    ));
    // Negative bits stay invalid (oracle: `bits < 0` → invalid CIDR).
    assert!(matches!(
        parse_upstream_no_proxy("10.0.0.0/-1"),
        Err(NoProxyError::InvalidCidr { .. })
    ));
}

#[test]
fn m06_node_gated_ip_recognition() {
    // Leading-zero IPv4 is NOT an IP to the oracle (net.isIPv4 rejects
    // leading zeros) — "01.2.3.4/8" is an invalid CIDR (the pre-M-06
    // parser's permissive converter accepted it).
    assert!(matches!(
        parse_upstream_no_proxy("01.2.3.4/8"),
        Err(NoProxyError::InvalidCidr { .. })
    ));
    // A bare "01.2.3.4" entry falls through to the hostname branch
    // (all-numeric labels pass HOSTNAME_RE) — it is a DOMAIN, never an IP.
    let set = parse_upstream_no_proxy("01.2.3.4").unwrap();
    assert!(set.ips.is_empty());
    assert_eq!(set.domains, vec!["01.2.3.4".to_string()]);
    // Match-time gate: host "01.2.3.4" must NOT match 1.0.0.0/8 (the
    // pre-M-06 parser's ungated match-time parse_ip accepted it).
    let set = parse_upstream_no_proxy("1.0.0.0/8").unwrap();
    assert!(!matches_upstream_no_proxy("01.2.3.4", &set));
    // Canonical IPs still match.
    assert!(matches_upstream_no_proxy("1.2.3.4", &set));
    // Bracketed IPv6 entry strips brackets (oracle replace(/^\[/,"")...),
    // and the match-time host gate is node-gated too.
    let set = parse_upstream_no_proxy("[::1]").unwrap();
    assert_eq!(set.ips, vec!["::1".to_string()]);
    assert!(matches_upstream_no_proxy("[::1]:443", &set));
}

#[test]
fn m06_error_texts_quote_trimmed_entry_with_family() {
    // Oracle: `exceeds /${maxBits} for IPv${family}` → "IPv4"/"IPv6".
    let err = parse_upstream_no_proxy("10.0.0.0/64").unwrap_err();
    assert_eq!(
        err.to_string(),
        "egress.upstreamNoProxy: CIDR '10.0.0.0/64' exceeds /32 for IPv4"
    );
    let err = parse_upstream_no_proxy("fe80::/129").unwrap_err();
    assert_eq!(
        err.to_string(),
        "egress.upstreamNoProxy: CIDR 'fe80::/129' exceeds /128 for IPv6"
    );
    // The CidrPrefixTooWide variant carries the family explicitly.
    assert!(matches!(
        parse_upstream_no_proxy("fe80::/129"),
        Err(NoProxyError::CidrPrefixTooWide { max_bits: 128, family: IpFamily::V6, .. })
    ));
    // Error quotes use `entryRaw.trim()` (original case preserved,
    // surrounding whitespace stripped).
    let err = parse_upstream_no_proxy("  10.0.0.0/99  ").unwrap_err();
    assert!(err.to_string().contains("'10.0.0.0/99'"), "{err}");
}

#[test]
fn m06_loopback_join_then_split() {
    // The oracle EgressProxy constructor joins [LOOPBACK, ...entries] with
    // "," and re-splits the ONE string — entries containing separators are
    // split too.
    let set = parse_upstream_no_proxy_with_loopback(&["a.example,b.example".to_string()]).unwrap();
    assert!(set.domains.contains(&"a.example".to_string()));
    assert!(set.domains.contains(&"b.example".to_string()));
    // Loopback entries remain additive and unmatched targets stay proxied.
    assert!(matches_upstream_no_proxy("127.0.0.1", &set));
    assert!(!matches_upstream_no_proxy("example.com", &set));
}
