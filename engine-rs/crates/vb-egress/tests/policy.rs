//! Policy precedence, denied targets, port restrictions, auth gating and the
//! full `decide_request` check order (oracle: `egress-proxy.ts`
//! `hostAllowed`/`authenticate`/handler check order).

use vb_egress::decision::{authenticate, decide_request, DenyReason, Decision, ProxyRequest};
use vb_egress::host::{host_matches_pattern, is_ip_address, normalize_host};
use vb_egress::policy::{host_allowed, port_allowed, EgressPolicyConfig};
use vb_egress::EgressPolicy;

fn hosts(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

fn cfg_with(policy: EgressPolicy, allow: &[&str], deny: &[&str]) -> EgressPolicyConfig {
    let mut cfg = EgressPolicyConfig::new(policy);
    cfg.allow_hosts = hosts(allow);
    cfg.deny_hosts = hosts(deny);
    cfg
}

// ---- host normalization / patterns ----

#[test]
fn normalize_host_mirrors_ts() {
    assert_eq!(normalize_host("API.OpenAI.COM."), "api.openai.com");
    assert_eq!(normalize_host("example.com:443"), "example.com");
    assert_eq!(normalize_host("[2001:db8::1]:8443"), "[2001:db8::1]");
    assert_eq!(normalize_host("2001:db8::1"), "2001:db8::1"); // bare IPv6 untouched
    assert!(is_ip_address("10.0.0.1"));
    assert!(is_ip_address("[::1]"));
    assert!(!is_ip_address("api.github.com"));
}

#[test]
fn pattern_wildcards() {
    assert!(host_matches_pattern("x.y.z", "*"));
    assert!(host_matches_pattern("a.b.example.com", "*.example.com"));
    assert!(host_matches_pattern("example.com", "*.example.com")); // apex included
    assert!(!host_matches_pattern("evil-example.com", "*.example.com"));
    assert!(!host_matches_pattern("example.com.attacker.net", "*.example.com"));
    assert!(host_matches_pattern("pypi.org", "pypi.org"));
    assert!(!host_matches_pattern("notpypi.org", "pypi.org"));
}

// ---- host_allowed: policy precedence ----

#[test]
fn none_policy_allows_everything() {
    assert!(host_allowed("anything.example", EgressPolicy::None, &[], &hosts(&["blocked.example"])));
}

#[test]
fn deny_list_beats_allow_list() {
    // Even with allow "*", an explicit deny wins (TS: deny checked first).
    let allow = hosts(&["*"]);
    let deny = hosts(&["secret.evil.com"]);
    assert!(host_allowed("api.github.com", EgressPolicy::Allowlist, &allow, &deny));
    assert!(!host_allowed("secret.evil.com", EgressPolicy::Allowlist, &allow, &deny));
    assert!(!host_allowed("sub.secret.evil.com", EgressPolicy::Allowlist, &allow, &hosts(&["*.evil.com"])));
}

#[test]
fn denylist_mode() {
    let deny = hosts(&["malware.example", "*.tracker.net"]);
    assert!(host_allowed("good.example", EgressPolicy::Denylist, &[], &deny));
    assert!(!host_allowed("malware.example", EgressPolicy::Denylist, &[], &deny));
    assert!(!host_allowed("a.tracker.net", EgressPolicy::Denylist, &[], &deny));
    // In denylist mode the allow list is irrelevant.
    assert!(host_allowed("whatever", EgressPolicy::Denylist, &hosts(&["only-this"]), &deny));
}

#[test]
fn allowlist_mode_denies_unlisted() {
    let allow = hosts(&["pypi.org", "*.pythonhosted.org"]);
    assert!(host_allowed("pypi.org", EgressPolicy::Allowlist, &allow, &[]));
    assert!(host_allowed("files.pythonhosted.org", EgressPolicy::Allowlist, &allow, &[]));
    assert!(!host_allowed("evil.example", EgressPolicy::Allowlist, &allow, &[]));
    // Empty allowlist in allowlist mode denies everything.
    assert!(!host_allowed("anything", EgressPolicy::Allowlist, &[], &[]));
    // Host is normalized before matching (lowercase, port stripped). H-05
    // (REVIEW-2026-12-28): the TS one-dot quirk ("PyPI.ORG.:443" →
    // "pypi.org.", dot kept, no match) is FIXED here — every trailing dot
    // is stripped, so the host now matches the allowlist.
    assert!(host_allowed("PyPI.ORG:443", EgressPolicy::Allowlist, &allow, &[]));
    assert!(host_allowed("PyPI.ORG.", EgressPolicy::Allowlist, &allow, &[]));
    assert!(host_allowed("PyPI.ORG.:443", EgressPolicy::Allowlist, &allow, &[]));
    assert!(host_allowed("pypi.org..", EgressPolicy::Allowlist, &allow, &[]));
}

#[test]
fn denylist_bypass_via_trailing_dots_fixed_h05() {
    // H-05 (REVIEW-2026-12-28): `evil.com..` normalized to `evil.com.` and
    // missed `denyHosts: ["evil.com"]` while still resolving as the valid
    // FQDN `evil.com.`. The denied host must be denied in every dot/port
    // spelling.
    let deny = hosts(&["evil.com"]);
    assert!(!host_allowed("evil.com..", EgressPolicy::Denylist, &[], &deny));
    assert!(!host_allowed("evil.com...", EgressPolicy::Denylist, &[], &deny));
    assert!(!host_allowed("evil.com..:443", EgressPolicy::Denylist, &[], &deny));
    assert!(!host_allowed("EVIL.COM..:443", EgressPolicy::Denylist, &[], &deny));
    // Sanity: the denylist still denies the plain host.
    assert!(!host_allowed("evil.com", EgressPolicy::Denylist, &[], &deny));
    assert!(host_allowed("evil.com.evil.com", EgressPolicy::Denylist, &[], &deny));
}

// ---- port policy ----

#[test]
fn port_policy() {
    assert!(port_allowed(&[], 22)); // empty = unrestricted
    assert!(port_allowed(&[80, 443], 443));
    assert!(!port_allowed(&[80, 443], 22));
    assert!(!port_allowed(&[80, 443], 8080));
}

// ---- decide_request: full check order ----

fn connect(host: &str, port: u16) -> ProxyRequest {
    ProxyRequest::Connect { host: host.to_string(), port }
}

#[test]
fn decide_request_precedence_auth_then_host_then_port() {
    let mut cfg = cfg_with(EgressPolicy::Allowlist, &["good.example"], &[]);
    cfg.auth_token = "tok123".to_string();
    cfg.allow_ports = vec![443];

    // 1. auth failure beats everything.
    assert_eq!(
        decide_request(&cfg, &connect("evil.example", 22), None),
        Decision::Deny(DenyReason::AuthRequired)
    );
    // 2. host denial beats port denial.
    let hdr = format!("Basic {}", vb_egress::base64::encode(b"valencebox:tok123"));
    assert_eq!(
        decide_request(&cfg, &connect("evil.example", 22), Some(&hdr)),
        Decision::Deny(DenyReason::HostBlocked("evil.example".into()))
    );
    // 3. port denial for an allowed host.
    assert_eq!(
        decide_request(&cfg, &connect("good.example", 22), Some(&hdr)),
        Decision::Deny(DenyReason::PortBlocked(22))
    );
    // 4. allowed host + allowed port.
    assert_eq!(decide_request(&cfg, &connect("good.example", 443), Some(&hdr)), Decision::Allow);
}

#[test]
fn allow_all_bypasses_host_but_not_port() {
    let mut cfg = cfg_with(EgressPolicy::Allowlist, &[], &[]);
    cfg.allow_all = true;
    cfg.allow_ports = vec![443];
    // Host filtering bypassed (even in allowlist mode with an empty list).
    assert_eq!(decide_request(&cfg, &connect("anything.example", 443), None), Decision::Allow);
    // Port policy still enforced (TS: allowAll never bypasses allowPorts).
    assert_eq!(
        decide_request(&cfg, &connect("anything.example", 80), None),
        Decision::Deny(DenyReason::PortBlocked(80))
    );
}

#[test]
fn deny_reason_messages_match_ts_bodies() {
    assert_eq!(DenyReason::HostBlocked("evil.example".into()).message(), "host 'evil.example' is not allowed");
    assert_eq!(DenyReason::PortBlocked(22).message(), "port 22 is not allowed");
    assert_eq!(DenyReason::AuthRequired.status_code(), 407);
    assert_eq!(DenyReason::HostBlocked("x".into()).status_code(), 403);
}

#[test]
fn all_request_kinds_share_one_decision() {
    let cfg = cfg_with(EgressPolicy::Denylist, &[], &["bad.example"]);
    for req in [
        ProxyRequest::Connect { host: "bad.example".into(), port: 443 },
        ProxyRequest::ForwardHttp { host: "bad.example".into(), port: 80 },
        ProxyRequest::Transparent { host: "bad.example".into(), port: 80 },
    ] {
        assert_eq!(decide_request(&cfg, &req, None), Decision::Deny(DenyReason::HostBlocked("bad.example".into())));
    }
    let ok = ProxyRequest::Transparent { host: "fine.example".into(), port: 80 };
    assert_eq!(decide_request(&cfg, &ok, None), Decision::Allow);
}

// ---- auth gating ----

#[test]
fn auth_empty_token_allows() {
    assert!(authenticate(None, ""));
    assert!(authenticate(Some("garbage"), ""));
}

#[test]
fn auth_gating() {
    let token = "psbx-sec-000000000000000000000000";
    let good = format!("Basic {}", vb_egress::base64::encode(format!("valencebox:{token}").as_bytes()));
    let wrong = format!("Basic {}", vb_egress::base64::encode(b"valencebox:nope"));
    let no_colon = format!("Basic {}", vb_egress::base64::encode(token.as_bytes()));

    assert!(authenticate(Some(&good), token));
    assert!(!authenticate(None, token)); // missing header
    assert!(!authenticate(Some(&wrong), token)); // wrong token
    assert!(!authenticate(Some(&no_colon), token)); // no colon separator
    assert!(!authenticate(Some("Bearer abc"), token)); // wrong scheme
    assert!(!authenticate(Some("Basic"), token)); // missing payload
    assert!(!authenticate(Some(&format!("{good} extra")), token)); // 3 parts
    assert!(!authenticate(Some("Basic @@@not-base64@@@"), token)); // malformed b64
    assert!(authenticate(Some("basic dXNlcjp0b2s="), "tok")); // scheme case-insensitive
    // Token containing colons: only the FIRST colon splits user/token.
    assert!(authenticate(
        Some(&format!("Basic {}", vb_egress::base64::encode(b"valencebox:a:b"))),
        "a:b"
    ));
}
