//! Integration tests for the vb-proxy service state machine: deterministic
//! fakes for every injected actor, driving the required behaviors —
//! admission bounds, session lifecycle, auth failures, policy denials,
//! upstream chain order incl. no_proxy exemption, transparent peek dispatch
//! and teardown/join — plus the decision ordering the oracle fixes.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use vb_egress::decision::{DenyReason, ProxyRequest};
use vb_egress::policy::EgressPolicyConfig;
use vb_egress::secrets::ResolvedSecret;
use vb_egress::upstream::UpstreamProxy;
use vb_model::domain::EgressPolicy;

use vb_proxy::dial::{Connect, DialStatus, DialTarget};
use vb_proxy::mitm::{LeafHandle, LeafStatus, MitmLeafProvider};
use vb_proxy::ratelimit::RateLimiter;
use vb_proxy::service::{Acceptance, EgressProxyService, MitmRoute, ServiceConfig, SubmitOutcome};
use vb_proxy::session::{Action, CloseCause, SessionPhase, Transport};
use vb_proxy::stream::DuplexStream;

// ---- Fakes -------------------------------------------------------------

#[derive(Default)]
struct FakeState {
    writes: Vec<Vec<u8>>,
    ended: bool,
    destroyed: bool,
}

#[derive(Clone)]
struct FakeDuplex(Rc<RefCell<FakeState>>);

impl FakeDuplex {
    fn new() -> Self {
        FakeDuplex(Rc::new(RefCell::new(FakeState::default())))
    }
    fn writes(&self) -> Vec<Vec<u8>> {
        self.0.borrow().writes.clone()
    }
    fn contains(&self, needle: &str) -> bool {
        self.0
            .borrow()
            .writes
            .iter()
            .any(|w| String::from_utf8_lossy(w).contains(needle))
    }
    fn destroyed(&self) -> bool {
        self.0.borrow().destroyed
    }
    fn ended(&self) -> bool {
        self.0.borrow().ended
    }
}

impl DuplexStream for FakeDuplex {
    fn write(&mut self, bytes: &[u8]) {
        self.0.borrow_mut().writes.push(bytes.to_vec());
    }
    fn end(&mut self) {
        self.0.borrow_mut().ended = true;
    }
    fn destroy(&mut self) {
        self.0.borrow_mut().destroyed = true;
    }
}

// Shared connect actor state so tests can both script results and read the
// dials the machine actually issued (chain-order assertions).
#[derive(Default)]
struct ConnectState {
    results: VecDeque<DialStatus>,
    dials: Vec<DialTarget>,
}

#[derive(Clone)]
struct RecordedConnect(Rc<RefCell<ConnectState>>);

impl RecordedConnect {
    fn new() -> Self {
        RecordedConnect(Rc::new(RefCell::new(ConnectState::default())))
    }
    fn state(&self) -> Rc<RefCell<ConnectState>> {
        self.0.clone()
    }
}

impl Connect for RecordedConnect {
    fn dial(&mut self, target: &DialTarget) -> DialStatus {
        let mut st = self.0.borrow_mut();
        st.dials.push(target.clone());
        st.results.pop_front().unwrap_or(DialStatus::Pending)
    }
}

// Scripted leaf: the shared state carries a queue of canned LeafStatus values
// but the trait object needs `&mut self`; we route through the LeafScript.
struct LeafScript {
    calls: Vec<(String, u16)>,
    results: VecDeque<LeafStatus>,
}

impl LeafScript {
    fn new() -> Self {
        LeafScript { calls: Vec::new(), results: VecDeque::new() }
    }
}

impl MitmLeafProvider for LeafScript {
    fn leaf(&mut self, host: &str, port: u16) -> LeafStatus {
        self.calls.push((host.to_string(), port));
        self.results.pop_front().unwrap_or(LeafStatus::Pending)
    }
}

// Shared limiter: allow N calls, then deny until the window rolls.
#[derive(Clone)]
struct ScriptedLimiter(Rc<RefCell<u32>>);

impl ScriptedLimiter {
    fn new() -> Self {
        ScriptedLimiter(Rc::new(RefCell::new(u32::MAX)))
    }
    fn set(&self, remaining: u32) {
        *self.0.borrow_mut() = remaining;
    }
}

impl RateLimiter for ScriptedLimiter {
    fn allow(&mut self, _client_key: &str, _now_ms: u64) -> bool {
        let mut n = self.0.borrow_mut();
        if *n == 0 {
            return false;
        }
        *n -= 1;
        true
    }
}

// Boxed leaf provider that forwards to shared script state.
#[derive(Clone)]
struct WrappedLeaf(Rc<RefCell<LeafScript>>);

impl MitmLeafProvider for WrappedLeaf {
    fn leaf(&mut self, host: &str, port: u16) -> LeafStatus {
        self.0.borrow_mut().leaf(host, port)
    }
}

// ---- Harness -----------------------------------------------------------

struct Harness {
    svc: EgressProxyService,
    connect: Rc<RefCell<ConnectState>>,
    leaf: Rc<RefCell<LeafScript>>,
    limiter: ScriptedLimiter,
}

fn basic_policy() -> EgressPolicyConfig {
    EgressPolicyConfig::new(EgressPolicy::None)
}

fn harness(
    policy: EgressPolicyConfig,
    secrets: Vec<ResolvedSecret>,
    enable_mitm: bool,
    max_connections: usize,
    upstream: Option<UpstreamProxy>,
    no_proxy: Vec<String>,
) -> Harness {
    let connect = RecordedConnect::new();
    let connect_state = connect.state();
    let leaf_rc = Rc::new(RefCell::new(LeafScript::new()));
    let limiter = ScriptedLimiter::new();
    let cfg = ServiceConfig {
        policy,
        secrets,
        enable_mitm,
        max_connections,
        upstream,
        no_proxy_entries: no_proxy,
        connect: Box::new(connect),
        leaf: Box::new(WrappedLeaf(leaf_rc.clone())),
        limiter: Box::new(limiter.clone()),
    };
    let svc = EgressProxyService::new(cfg).expect("config valid");
    Harness { svc, connect: connect_state, leaf: leaf_rc, limiter }
}

fn connect_req(host: &str, port: u16) -> ProxyRequest {
    ProxyRequest::Connect { host: host.to_string(), port }
}

fn basic_auth(token: &str) -> String {
    let body = vb_egress::base64::encode(format!("valencebox:{token}").as_bytes());
    format!("Basic {body}")
}

// ---- Admission bounds --------------------------------------------------

#[test]
fn explicit_over_connection_limit_gets_503_then_recovers() {
    let mut h = harness(basic_policy(), vec![], false, 1, None, vec![]);
    h.connect.borrow_mut().results.push_back(DialStatus::Pending);

    let c1 = FakeDuplex::new();
    let id1 = match h.svc.accept(Transport::Explicit, "10.0.0.1".to_string(), Box::new(c1.clone())) {
        Acceptance::Admitted(id) => id,
        other => panic!("expected admitted, got {:?}", other),
    };

    let c2 = FakeDuplex::new();
    let acc = h.svc.accept(Transport::Explicit, "10.0.0.2".to_string(), Box::new(c2.clone()));
    assert_eq!(acc, Acceptance::RejectedConnectionLimit);
    assert!(c2.contains("HTTP/1.1 503 Service Unavailable"));
    assert!(c2.ended(), "over-limit explicit client should be ended");
    assert_eq!(h.svc.stats().active_connections, 1);

    // Let the admitted session join; the slot is freed.
    h.svc.client_closed(id1, CloseCause::End);
    assert_eq!(h.svc.stats().active_connections, 0);
    let c3 = FakeDuplex::new();
    assert!(matches!(h.svc.accept(Transport::Explicit, "10.0.0.3".to_string(), Box::new(c3)), Acceptance::Admitted(_)));
}

#[test]
fn transparent_over_connection_limit_is_destroyed_silently() {
    let mut h = harness(basic_policy(), vec![], false, 1, None, vec![]);
    let c1 = FakeDuplex::new();
    h.svc.accept(Transport::Transparent, "10.0.0.1".to_string(), Box::new(c1));

    let c2 = FakeDuplex::new();
    let acc = h.svc.accept(Transport::Transparent, "10.0.0.2".to_string(), Box::new(c2.clone()));
    assert_eq!(acc, Acceptance::RejectedConnectionLimit);
    assert!(c2.destroyed(), "transparent reject must destroy, no 503");
    assert!(c2.writes().is_empty());
}

#[test]
fn zero_max_connections_allows_nothing() {
    let mut h = harness(basic_policy(), vec![], false, 0, None, vec![]);
    let c = FakeDuplex::new();
    let acc = h.svc.accept(Transport::Explicit, "k".to_string(), Box::new(c.clone()));
    assert_eq!(acc, Acceptance::RejectedConnectionLimit);
    assert!(c.contains("503"));
}

// ---- Session lifecycle -------------------------------------------------

#[test]
fn connect_lifecycle_pending_dial_to_tunnel_to_join() {
    let mut h = harness(basic_policy(), vec![], false, 4, None, vec![]);
    h.connect.borrow_mut().results.push_back(DialStatus::Pending);

    let client = FakeDuplex::new();
    let id = match h.svc.accept(Transport::Explicit, "10.0.0.1".to_string(), Box::new(client.clone())) {
        Acceptance::Admitted(id) => id,
        _ => panic!(),
    };
    assert_eq!(h.svc.session_view(id).unwrap().phase, SessionPhase::New);

    let out = h.svc.submit_request(id, &connect_req("example.com", 443), None);
    assert!(matches!(out, SubmitOutcome::Allowed { action: Action::None }));
    assert_eq!(h.svc.session_view(id).unwrap().phase, SessionPhase::Authorized);

    // Dial pending: client bytes buffer as CONNECT head.
    h.svc.push_client_bytes(id, b"early-tls-bytes");
    assert_eq!(h.svc.session_view(id).unwrap().pending_head_len, 15);

    // Dial completes: head flushed upstream first, then 200 to the client.
    let upstream = FakeDuplex::new();
    h.svc.dial_outcome(id, Ok(Box::new(upstream.clone())));
    let view = h.svc.session_view(id).unwrap();
    assert_eq!(view.phase, SessionPhase::Tunneling);
    assert_eq!(upstream.writes(), vec![b"early-tls-bytes".to_vec()]);
    assert!(client.contains("HTTP/1.1 200 Connection Established"));

    // Relay both ways.
    h.svc.push_client_bytes(id, b"GET / HTTP/1.1");
    assert!(upstream.writes().iter().any(|w| w == b"GET / HTTP/1.1"));
    h.svc.push_upstream_bytes(id, b"HTTP/1.1 200 OK\r\n");
    assert!(client.contains("200 OK"));

    // Teardown: client close destroys upstream; upstream close joins.
    h.svc.client_closed(id, CloseCause::End);
    let view = h.svc.session_view(id).unwrap();
    assert_eq!(view.phase, SessionPhase::Closing);
    h.svc.upstream_closed(id, CloseCause::Destroy);
    assert!(h.svc.session_view(id).is_none(), "closed sessions are dropped from the inventory");
    assert_eq!(h.svc.stats().active_connections, 0);
    assert!(h.svc.is_drained());
}

#[test]
fn synchronous_connect_skips_pending() {
    let mut h = harness(basic_policy(), vec![], false, 4, None, vec![]);
    h.connect.borrow_mut().results.push_back(DialStatus::Connected(Box::new(FakeDuplex::new())));
    let client = FakeDuplex::new();
    let id = match h.svc.accept(Transport::Explicit, "p".to_string(), Box::new(client.clone())) {
        Acceptance::Admitted(id) => id,
        _ => panic!(),
    };
    let out = h.svc.submit_request(id, &connect_req("example.com", 443), None);
    assert!(matches!(out, SubmitOutcome::Allowed { action: Action::None }));
    assert_eq!(h.svc.session_view(id).unwrap().phase, SessionPhase::Tunneling);
    assert!(client.contains("200 Connection Established"));
}

#[test]
fn dial_failure_502_explicit_destroy_transparent() {
    let mut h = harness(basic_policy(), vec![], false, 4, None, vec![]);
    h.connect.borrow_mut().results.push_back(DialStatus::Failed("ECONNREFUSED".to_string()));
    let client = FakeDuplex::new();
    let id = match h.svc.accept(Transport::Explicit, "p".to_string(), Box::new(client.clone())) {
        Acceptance::Admitted(id) => id,
        _ => panic!(),
    };
    let out = h.svc.submit_request(id, &connect_req("example.com", 443), None);
    assert!(matches!(out, SubmitOutcome::Allowed { action: Action::None }));
    // Dial failure is terminal: the slot is released and the session dropped
    // without waiting for any driver close report (C-05).
    assert!(h.svc.session_view(id).is_none());
    assert_eq!(h.svc.stats().active_connections, 0);
    assert!(client.contains("HTTP/1.1 502 Bad Gateway"));
    assert!(client.ended());

    // Transparent dial failure: bare destroy, no HTTP.
    let mut h2 = harness(basic_policy(), vec![], false, 4, None, vec![]);
    h2.connect.borrow_mut().results.push_back(DialStatus::Failed("timeout".to_string()));
    let c = FakeDuplex::new();
    let id2 = match h2.svc.accept(Transport::Transparent, "10.0.0.1".to_string(), Box::new(c.clone())) {
        Acceptance::Admitted(id2) => id2,
        _ => panic!(),
    };
    h2.svc.submit_transparent(id2, "example.com".to_string(), 443);
    h2.svc.push_client_bytes(id2, b"\x00raw");
    assert!(h2.svc.session_view(id2).is_none(), "transparent dial failure drops the session");
    assert_eq!(h2.svc.stats().active_connections, 0);
    assert!(c.destroyed());
    assert!(c.writes().is_empty());
}

#[test]
fn late_dial_outcome_after_stop_is_destroyed() {
    let mut h = harness(basic_policy(), vec![], false, 4, None, vec![]);
    h.connect.borrow_mut().results.push_back(DialStatus::Pending);
    let client = FakeDuplex::new();
    let id = match h.svc.accept(Transport::Explicit, "p".to_string(), Box::new(client.clone())) {
        Acceptance::Admitted(id) => id,
        _ => panic!(),
    };
    h.svc.submit_request(id, &connect_req("example.com", 443), None);
    h.svc.force_stop();
    h.svc.client_closed(id, CloseCause::Destroy);

    let late = FakeDuplex::new();
    let action = h.svc.dial_outcome(id, Ok(Box::new(late.clone())));
    assert!(matches!(action, Action::None));
    assert!(late.destroyed(), "late dial stream must be destroyed");
    assert!(!client.contains("200"));
    assert!(h.svc.session_view(id).is_none(), "the joined session is gone");
    assert_eq!(h.svc.stats().active_connections, 0);
}

// ---- Auth failures -----------------------------------------------------

#[test]
fn missing_wrong_auth_writes_407_and_denies() {
    let mut policy = basic_policy();
    policy.auth_token = "sekret".to_string();
    let mut h = harness(policy, vec![], false, 4, None, vec![]);
    h.connect.borrow_mut().results.push_back(DialStatus::Connected(Box::new(FakeDuplex::new())));

    // No header.
    let c = FakeDuplex::new();
    let id = match h.svc.accept(Transport::Explicit, "p".to_string(), Box::new(c.clone())) {
        Acceptance::Admitted(id) => id,
        _ => panic!(),
    };
    let out = h.svc.submit_request(id, &connect_req("example.com", 443), None);
    assert!(matches!(out, SubmitOutcome::Denied { reason: DenyReason::AuthRequired }));
    assert!(c.contains("HTTP/1.1 407 Proxy Authentication Required"));
    assert!(c.contains("Proxy-Authenticate: Basic realm=\"valencebox\""));
    // Denials are terminal: slot released and session dropped at once — the
    // driver's later close report is an idempotent no-op (C-05).
    assert!(h.svc.session_view(id).is_none());
    assert_eq!(h.svc.stats().active_connections, 0);
    assert_eq!(h.connect.borrow().dials.len(), 0, "no dial on denied auth");
    h.svc.client_closed(id, CloseCause::End);
    assert_eq!(h.svc.stats().active_connections, 0);

    // Wrong token, well-formed header.
    let c2 = FakeDuplex::new();
    let id2 = match h.svc.accept(Transport::Explicit, "p".to_string(), Box::new(c2.clone())) {
        Acceptance::Admitted(id2) => id2,
        _ => panic!(),
    };
    let bad = h.svc.submit_request(id2, &connect_req("example.com", 443), Some(&basic_auth("wrong")));
    assert!(matches!(bad, SubmitOutcome::Denied { reason: DenyReason::AuthRequired }));

    // Correct token passes and dials.
    let c3 = FakeDuplex::new();
    let id3 = match h.svc.accept(Transport::Explicit, "p".to_string(), Box::new(c3.clone())) {
        Acceptance::Admitted(id3) => id3,
        _ => panic!(),
    };
    let ok = h.svc.submit_request(id3, &connect_req("example.com", 443), Some(&basic_auth("sekret")));
    assert!(matches!(ok, SubmitOutcome::Allowed { action: Action::None }));
    assert_eq!(h.svc.session_view(id3).unwrap().phase, SessionPhase::Tunneling);
}

#[test]
fn empty_token_skips_auth() {
    let mut h = harness(basic_policy(), vec![], false, 4, None, vec![]); // auth_token empty
    h.connect.borrow_mut().results.push_back(DialStatus::Connected(Box::new(FakeDuplex::new())));
    let c = FakeDuplex::new();
    let id = match h.svc.accept(Transport::Explicit, "p".to_string(), Box::new(c)) {
        Acceptance::Admitted(id) => id,
        _ => panic!(),
    };
    let out = h.svc.submit_request(id, &connect_req("example.com", 443), None);
    assert!(matches!(out, SubmitOutcome::Allowed { action: Action::None }));
}

#[test]
fn rate_limit_checked_after_auth_before_policy() {
    let mut policy = basic_policy();
    policy.auth_token = "sekret".to_string();
    let mut h = harness(policy, vec![], false, 4, None, vec![]);
    h.limiter.set(0); // deny (after a correct auth passes)

    let c = FakeDuplex::new();
    let id = match h.svc.accept(Transport::Explicit, "10.0.0.9".to_string(), Box::new(c.clone())) {
        Acceptance::Admitted(id) => id,
        _ => panic!(),
    };
    let out = h.svc.submit_request(id, &connect_req("example.com", 443), Some(&basic_auth("sekret")));
    assert!(matches!(out, SubmitOutcome::RateLimited));
    assert!(c.contains("HTTP/1.1 429 Too Many Requests"));
    assert!(h.svc.session_view(id).is_none(), "rate-limit denials drop the session immediately");
    assert_eq!(h.svc.stats().active_connections, 0);
    assert_eq!(h.connect.borrow().dials.len(), 0);
}

// ---- Policy denials ----------------------------------------------------

#[test]
fn host_blocked_writes_403_and_matches_ts_body() {
    let policy = EgressPolicyConfig {
        policy: EgressPolicy::Allowlist,
        allow_hosts: vec!["*.allowed.example".to_string()],
        deny_hosts: vec!["bad.example".to_string()],
        allow_ports: vec![80, 443],
        allow_all: false,
        auth_token: String::new(),
    };
    let mut h = harness(policy, vec![], false, 4, None, vec![]);
    let c = FakeDuplex::new();
    let id = match h.svc.accept(Transport::Explicit, "p".to_string(), Box::new(c.clone())) {
        Acceptance::Admitted(id) => id,
        _ => panic!(),
    };
    let out = h.svc.submit_request(id, &connect_req("bad.example", 443), None);
    assert!(matches!(&out, SubmitOutcome::Denied { reason: DenyReason::HostBlocked(h) } if h == "bad.example"));
    assert!(c.contains("HTTP/1.1 403 Forbidden"));
    assert!(c.contains("Egress denied: host 'bad.example' is not allowed"));
    assert_eq!(h.connect.borrow().dials.len(), 0);

    // Allowed host passes and tunes.
    h.connect.borrow_mut().results.push_back(DialStatus::Connected(Box::new(FakeDuplex::new())));
    let c2 = FakeDuplex::new();
    let id2 = match h.svc.accept(Transport::Explicit, "p".to_string(), Box::new(c2)) {
        Acceptance::Admitted(id2) => id2,
        _ => panic!(),
    };
    let ok = h.svc.submit_request(id2, &connect_req("svc.allowed.example", 443), None);
    assert!(matches!(ok, SubmitOutcome::Allowed { action: Action::None }));
}

#[test]
fn port_blocked_403_and_enforced_even_with_allow_all() {
    let mut h = harness(
        EgressPolicyConfig {
            policy: EgressPolicy::Allowlist,
            allow_hosts: vec![],
            deny_hosts: vec![],
            allow_ports: vec![80, 443],
            allow_all: true, // bypasses host filtering only
            auth_token: String::new(),
        },
        vec![],
        false,
        4,
        None,
        vec![],
    );
    let c = FakeDuplex::new();
    let id = match h.svc.accept(Transport::Explicit, "p".to_string(), Box::new(c.clone())) {
        Acceptance::Admitted(id) => id,
        _ => panic!(),
    };
    let out = h.svc.submit_request(id, &connect_req("anything.example", 9999), None);
    assert!(matches!(out, SubmitOutcome::Denied { reason: DenyReason::PortBlocked(9999) }));
    assert!(c.contains("Egress denied: port 9999 is not allowed"));
    assert_eq!(h.connect.borrow().dials.len(), 0, "port policy enforced under allow_all");
}

#[test]
fn decision_order_auth_before_host_before_port() {
    // Auth failure wins over a blocked host.
    let mut policy = EgressPolicyConfig {
        policy: EgressPolicy::Allowlist,
        allow_hosts: vec!["*.ok.example".to_string()],
        deny_hosts: vec!["bad.example".to_string()],
        allow_ports: vec![80, 443],
        allow_all: false,
        auth_token: "t".to_string(),
    };
    let mut h = harness(policy.clone(), vec![], false, 4, None, vec![]);
    let c = FakeDuplex::new();
    let id = match h.svc.accept(Transport::Explicit, "p".to_string(), Box::new(c.clone())) {
        Acceptance::Admitted(id) => id,
        _ => panic!(),
    };
    let out = h.svc.submit_request(id, &connect_req("bad.example", 9999), None);
    assert!(matches!(out, SubmitOutcome::Denied { reason: DenyReason::AuthRequired }), "auth precedes host/port");

    // Host denial precedes port denial (host checked first).
    policy.auth_token.clear();
    let mut h2 = harness_guest(policy, 4);
    let c = FakeDuplex::new();
    let id = match h2.svc.accept(Transport::Explicit, "p".to_string(), Box::new(c.clone())) {
        Acceptance::Admitted(id) => id,
        _ => panic!(),
    };
    let out = h2.svc.submit_request(id, &connect_req("bad.example", 9999), None);
    assert!(
        matches!(&out, SubmitOutcome::Denied { reason: DenyReason::HostBlocked(h) } if h == "bad.example"),
        "host is checked before port"
    );
}

/// Build a pristine harness (no pre-scripted dials) for ordering tests.
fn harness_guest(policy: EgressPolicyConfig, max: usize) -> Harness {
    harness(policy, vec![], false, max, None, vec![])
}

// ---- Transparent pipeline ---------------------------------------------

#[test]
fn transparent_rate_host_port_denials() {
    let mut h = harness(basic_policy(), vec![], false, 4, None, vec![]);

    // Rate limited → destroy + Denied.
    h.limiter.set(0);
    let c = FakeDuplex::new();
    let id = match h.svc.accept(Transport::Transparent, "10.0.0.7".to_string(), Box::new(c.clone())) {
        Acceptance::Admitted(id) => id,
        _ => panic!(),
    };
    let out = h.svc.submit_transparent(id, "example.com".to_string(), 443);
    assert!(matches!(out, SubmitOutcome::RateLimited));
    assert!(c.destroyed());
    assert!(h.svc.session_view(id).is_none(), "rate-limited transparent session is dropped");
    assert_eq!(h.svc.stats().active_connections, 0);

    // Host blocked → destroy (no HTTP in transparent mode) + deny recorded.
    let mut h2 = harness(
        EgressPolicyConfig {
            policy: EgressPolicy::Denylist,
            allow_hosts: vec![],
            deny_hosts: vec!["evil.example".to_string()],
            allow_ports: vec![80, 443],
            allow_all: false,
            auth_token: String::new(),
        },
        vec![],
        false,
        4,
        None,
        vec![],
    );
    let c = FakeDuplex::new();
    let id = match h2.svc.accept(Transport::Transparent, "10.0.0.8".to_string(), Box::new(c.clone())) {
        Acceptance::Admitted(id) => id,
        _ => panic!(),
    };
    let out = h2.svc.submit_transparent(id, "evil.example".to_string(), 443);
    assert!(matches!(&out, SubmitOutcome::Denied { reason: DenyReason::HostBlocked(h) } if h == "evil.example"));
    assert!(c.destroyed());
    assert!(h2.svc.session_view(id).is_none());
    assert_eq!(h2.svc.stats().active_connections, 0);

    // Port blocked.
    let mut h3 = harness(
        EgressPolicyConfig {
            policy: EgressPolicy::None,
            allow_hosts: vec![],
            deny_hosts: vec![],
            allow_ports: vec![80, 443],
            allow_all: false,
            auth_token: String::new(),
        },
        vec![],
        false,
        4,
        None,
        vec![],
    );
    let c = FakeDuplex::new();
    let id = match h3.svc.accept(Transport::Transparent, "10.0.0.9".to_string(), Box::new(c.clone())) {
        Acceptance::Admitted(id) => id,
        _ => panic!(),
    };
    let out = h3.svc.submit_transparent(id, "example.com".to_string(), 8080);
    assert!(matches!(out, SubmitOutcome::Denied { reason: DenyReason::PortBlocked(8080) }));
    assert!(c.destroyed());
    assert!(h3.svc.session_view(id).is_none());
    assert_eq!(h3.svc.stats().active_connections, 0);
}

#[test]
fn transparent_peek_dispatch_plain_http_forwards() {
    let mut h = harness(basic_policy(), vec![], false, 4, None, vec![]);
    let c = FakeDuplex::new();
    let id = match h.svc.accept(Transport::Transparent, "10.0.0.1".to_string(), Box::new(c)) {
        Acceptance::Admitted(id) => id,
        _ => panic!(),
    };
    let out = h.svc.submit_transparent(id, "example.com".to_string(), 80);
    assert!(matches!(out, SubmitOutcome::Allowed { action: Action::None }));
    assert_eq!(h.svc.session_view(id).unwrap().phase, SessionPhase::Peeking);

    let action = h.svc.push_client_bytes(id, b"GET /path HTTP/1.1\r\n");
    match action {
        Action::Forward { spec, target } => {
            assert_eq!(spec.host, "example.com");
            assert_eq!(spec.port, 80);
            assert_eq!(target, DialTarget::Direct { host: "example.com".to_string(), port: 80 });
            assert!(matches!(target, DialTarget::Direct { .. }));
        }
        other => panic!("expected Forward, got {other:?}"),
    }
    assert_eq!(h.svc.session_view(id).unwrap().phase, SessionPhase::Forwarding);
    assert_eq!(h.connect.borrow().dials.len(), 0, "no raw dial for plain HTTP");
}

#[test]
fn transparent_peek_deadline_returns_dial_action_without_dialing() {
    let mut h = harness(basic_policy(), vec![], false, 4, None, vec![]);
    h.svc.tick(1000);
    let c = FakeDuplex::new();
    let id = match h.svc.accept(Transport::Transparent, "10.0.0.1".to_string(), Box::new(c.clone())) {
        Acceptance::Admitted(id) => id,
        _ => panic!(),
    };
    h.svc.submit_transparent(id, "example.com".to_string(), 22);
    assert_eq!(h.svc.session_view(id).unwrap().phase, SessionPhase::Peeking);

    // Before the deadline nothing happens (server-speaks-first protocols).
    h.svc.tick(1149);
    assert_eq!(h.svc.session_view(id).unwrap().phase, SessionPhase::Peeking);

    // At/after the 150 ms deadline the machine surfaces a per-session dial
    // action and advances the session to `Authorized` — it never dials
    // itself, and the session's own transport cannot be handed to another.
    let actions = h.svc.tick(1150);
    assert_eq!(actions.len(), 1, "one due session → one dial action");
    match &actions[0] {
        Action::Dial { id: dial_id, target } => {
            assert_eq!(*dial_id, id);
            assert_eq!(*target, DialTarget::Direct { host: "example.com".to_string(), port: 22 });
        }
        other => panic!("expected Action::Dial, got {other:?}"),
    }
    assert!(h.connect.borrow().dials.is_empty(), "tick must not dial through the connect actor");
    let view = h.svc.session_view(id).unwrap();
    assert_eq!(view.phase, SessionPhase::Authorized);
    assert_eq!(view.dial_target, Some(DialTarget::Direct { host: "example.com".to_string(), port: 22 }));

    // The driver performs the dial and reports the outcome per id.
    let upstream = FakeDuplex::new();
    h.svc.dial_outcome(id, Ok(Box::new(upstream.clone())));
    assert_eq!(h.svc.session_view(id).unwrap().phase, SessionPhase::Tunneling);
    assert!(!c.contains("200"), "transparent tunnels have no CONNECT handshake");

    // A second, later tick must not re-emit or re-dial (deadline consumed).
    assert!(h.svc.tick(5000).is_empty());
    assert_eq!(h.connect.borrow().dials.len(), 0);
}

/// H-03: `advance_clock` refreshes the machine clock without ticking — a
/// driver that submits a transparent session after a long wait (head read)
/// must open the peek window against the CURRENT time, so the deadline
/// cannot fire early on a stale clock.
#[test]
fn advance_clock_refreshes_peek_window_origin() {
    let mut h = harness(basic_policy(), vec![], false, 4, None, vec![]);
    h.svc.tick(1000); // last housekeeping beat
    let c = FakeDuplex::new();
    let id = match h.svc.accept(Transport::Transparent, "10.0.0.1".to_string(), Box::new(c.clone())) {
        Acceptance::Admitted(id) => id,
        _ => panic!(),
    };
    // A full second passed while the driver waited; the stale machine clock
    // would have opened the window at 1000 + window and fired it already.
    h.svc.advance_clock(10000);
    h.svc.submit_transparent(id, "example.com".to_string(), 22);
    assert_eq!(h.svc.session_view(id).unwrap().phase, SessionPhase::Peeking);

    // The window starts at the refreshed time: nothing due one ms before it…
    assert!(h.svc.tick(10000 + 150 - 1).is_empty());
    assert_eq!(h.svc.session_view(id).unwrap().phase, SessionPhase::Peeking);
    // …and the dial surfaces exactly at it.
    let actions = h.svc.tick(10000 + 150);
    assert_eq!(actions.len(), 1, "peek window must fire at the refreshed deadline");
    assert!(h.connect.borrow().dials.is_empty(), "tick must not dial through the connect actor");
}

#[test]
fn transparent_tls_secret_host_goes_mitm_via_leaf() {
    let secret = ResolvedSecret {
        env: "API_TOKEN".to_string(),
        value: "real-token".to_string(),
        placeholder: "psbx-sec-000000000000000000000000".to_string(),
        hosts: vec!["vault.internal".to_string()],
    };
    let mut h = harness(basic_policy(), vec![secret.clone()], true, 4, None, vec![]);
    let c = FakeDuplex::new();
    let id = match h.svc.accept(Transport::Transparent, "10.0.0.1".to_string(), Box::new(c.clone())) {
        Acceptance::Admitted(id) => id,
        _ => panic!(),
    };
    h.svc.submit_transparent(id, "vault.internal".to_string(), 443);

    // ClientHello → leaf pending.
    let action = h.svc.push_client_bytes(id, &[0x16, 0x03, 0x01, 0x00, 0x0a]);
    assert!(matches!(action, Action::None), "leaf pending → no handoff yet");
    assert_eq!(h.svc.session_view(id).unwrap().phase, SessionPhase::MitmPreparing);
    assert_eq!(h.leaf.borrow().calls, vec![("vault.internal".to_string(), 443)]);

    // Leaf ready → TLS handoff with the peeked head replayed; transparent ⩝ 200.
    let action = h.svc.leaf_outcome(id, Ok(LeafHandle { host: "vault.internal".to_string(), port: 443 }));
    match action {
        Action::MitmConnect { host, port, leaf, head } => {
            assert_eq!(host, "vault.internal");
            assert_eq!(port, 443);
            assert_eq!(leaf.host, "vault.internal");
            assert_eq!(head, vec![0x16, 0x03, 0x01, 0x00, 0x0a]);
        }
        other => panic!("expected MitmConnect, got {other:?}"),
    }
    assert_eq!(h.svc.session_view(id).unwrap().phase, SessionPhase::TlsEstablished);
    assert!(!c.contains("200"), "transparent MITM has no CONNECT handshake (writeConnectResponse=false)");
}

#[test]
fn explicit_connect_secret_host_writes_200_after_leaf_and_502_without() {
    let secret = ResolvedSecret {
        env: "K".to_string(),
        value: "v".to_string(),
        placeholder: "psbx-sec-111111111111111111111111".to_string(),
        hosts: vec!["vault.internal".to_string()],
    };
    // Leaf fails → 502 + Failed (explicit).
    let mut h = harness(basic_policy(), vec![secret.clone()], true, 4, None, vec![]);
    h.leaf.borrow_mut().results.push_back(LeafStatus::Failed("cert generation failed".to_string()));
    let c = FakeDuplex::new();
    let id = match h.svc.accept(Transport::Explicit, "p".to_string(), Box::new(c.clone())) {
        Acceptance::Admitted(id) => id,
        _ => panic!(),
    };
    let out = h.svc.submit_request(id, &connect_req("vault.internal", 443), None);
    assert!(matches!(out, SubmitOutcome::Allowed { action: Action::None }));
    assert!(h.svc.session_view(id).is_none(), "leaf failure is terminal (502)");
    assert_eq!(h.svc.stats().active_connections, 0);
    assert!(c.contains("HTTP/1.1 502 Bad Gateway"));

    // Leaf ready → 200 written, then MitmConnect handoff.
    let mut h2 = harness(basic_policy(), vec![secret], true, 4, None, vec![]);
    let c = FakeDuplex::new();
    let id = match h2.svc.accept(Transport::Explicit, "p".to_string(), Box::new(c.clone())) {
        Acceptance::Admitted(id) => id,
        _ => panic!(),
    };
    let out = h2.svc.submit_request(id, &connect_req("vault.internal", 443), None);
    assert!(matches!(out, SubmitOutcome::Allowed { action: Action::None }));
    let action = h2.svc.leaf_outcome(id, Ok(LeafHandle { host: "vault.internal".to_string(), port: 443 }));
    assert!(matches!(action, Action::MitmConnect { .. }));
    assert!(c.contains("HTTP/1.1 200 Connection Established"));
    assert_eq!(h2.svc.session_view(id).unwrap().phase, SessionPhase::TlsEstablished);
}

#[test]
fn non_secret_host_never_leaves_mitm_path() {
    let mut h = harness(basic_policy(), vec![], false, 4, None, vec![]); // mitm off
    h.connect.borrow_mut().results.push_back(DialStatus::Connected(Box::new(FakeDuplex::new())));
    let c = FakeDuplex::new();
    let id = match h.svc.accept(Transport::Explicit, "p".to_string(), Box::new(c)) {
        Acceptance::Admitted(id) => id,
        _ => panic!(),
    };
    let out = h.svc.submit_request(id, &connect_req("plain.example", 443), None);
    assert!(matches!(out, SubmitOutcome::Allowed { action: Action::None }));
    assert_eq!(h.svc.session_view(id).unwrap().phase, SessionPhase::Tunneling);
}

#[test]
fn mitm_decrypted_request_route_and_rewrite_gate() {
    let secret = ResolvedSecret {
        env: "API_TOKEN".to_string(),
        value: "REAL".to_string(),
        placeholder: "psbx-sec-abcdefabcdefabcdefabcdef".to_string(),
        hosts: vec!["vault.internal".to_string()],
    };
    let mut h = harness(basic_policy(), vec![secret.clone()], true, 4, None, vec![]);
    let c = FakeDuplex::new();
    let id = match h.svc.accept(Transport::Explicit, "p".to_string(), Box::new(c)) {
        Acceptance::Admitted(id) => id,
        _ => panic!(),
    };
    h.svc.submit_request(id, &connect_req("vault.internal", 443), None);
    h.svc.leaf_outcome(id, Ok(LeafHandle { host: "vault.internal".to_string(), port: 443 }));

    let spec = vb_proxy::session::ForwardSpec { host: "vault.internal".to_string(), port: 443, label: "GET /".to_string() };
    match h.svc.submit_mitm_request(id, &spec) {
        MitmRoute::Allowed { target } => {
            assert_eq!(target, DialTarget::Direct { host: "vault.internal".to_string(), port: 443 });
        }
        MitmRoute::Ignored => panic!("session is TlsEstablished; must route"),
        MitmRoute::Denied(reason) => panic!("policy is None; must route, got {reason:?}"),
    }

    // Authorized host: placeholder rewritten to the real value.
    let headers = vec![("Authorization".to_string(), secret.placeholder.clone().to_string())];
    let rewritten = h.svc.rewrite_headers(&headers, "vault.internal").expect("authorized host");
    assert_eq!(rewritten, vec![("Authorization".to_string(), "REAL".to_string())]);

    // Unauthorized host: violation (the TLS driver writes the 403).
    let other_host_headers = vec![("X-Api".to_string(), secret.placeholder.clone())];
    let err = h.svc.rewrite_headers(&other_host_headers, "other.internal").expect_err("placeholder on unauthorized host");
    assert_eq!(err.env_names, vec!["API_TOKEN".to_string()]);

    // Stale handle: no route.
    let other = h.svc.accept(Transport::Explicit, "p".to_string(), Box::new(FakeDuplex::new()));
    let other_id = match other {
        Acceptance::Admitted(id) => id,
        _ => panic!(),
    };
    assert_eq!(h.svc.submit_mitm_request(other_id, &spec), MitmRoute::Ignored);
}

// ---- Upstream chaining order + no_proxy exemption ----------------------

fn upstream_proxy() -> UpstreamProxy {
    UpstreamProxy { host: "proxy.corp.example".to_string(), port: 8080, auth_header: Some("Basic dXNlcjpwYXNz".to_string()) }
}

#[test]
fn upstream_chain_order_and_no_proxy_exemption() {
    let mut h = harness(
        basic_policy(),
        vec![],
        false,
        16,
        Some(upstream_proxy()),
        vec!["bypass.internal".to_string()],
    );
    h.connect.borrow_mut().results.extend([
        DialStatus::Pending,
        DialStatus::Pending,
        DialStatus::Pending,
        DialStatus::Pending,
    ]);

    let id1 = accept_explicit(&mut h.svc, "c1");
    h.svc.submit_request(id1, &connect_req("api.public.example", 443), None);
    let id2 = accept_explicit(&mut h.svc, "c2");
    h.svc.submit_request(id2, &connect_req("localhost", 8443), None); // always-loopback bypass
    let id3 = accept_explicit(&mut h.svc, "c3");
    h.svc.submit_request(id3, &connect_req("svc.bypass.internal", 443), None); // user no_proxy
    let id4 = accept_explicit(&mut h.svc, "c4");
    h.svc.submit_request(id4, &connect_req("other.internal", 80), None); // chained

    let dials = h.connect.borrow().dials.clone();
    assert_eq!(
        dials,
        vec![
            DialTarget::ViaUpstream {
                target_host: "api.public.example".to_string(),
                target_port: 443,
                upstream: upstream_proxy(),
            },
            DialTarget::Direct { host: "localhost".to_string(), port: 8443 },
            DialTarget::Direct { host: "svc.bypass.internal".to_string(), port: 443 },
            DialTarget::ViaUpstream {
                target_host: "other.internal".to_string(),
                target_port: 80,
                upstream: upstream_proxy(),
            },
        ]
    );
    let _ = (id1, id2, id3, id4);
}

#[test]
fn no_upstream_means_direct_for_every_host() {
    let mut h = harness(basic_policy(), vec![], false, 4, None, vec![]);
    h.connect.borrow_mut().results.push_back(DialStatus::Pending);
    let id = accept_explicit(&mut h.svc, "c1");
    h.svc.submit_request(id, &connect_req("example.com", 443), None);
    let dials = h.connect.borrow().dials.clone();
    assert_eq!(dials, vec![DialTarget::Direct { host: "example.com".to_string(), port: 443 }]);
}

#[test]
fn forward_http_uses_same_route_decision() {
    let mut h = harness(basic_policy(), vec![], false, 4, Some(upstream_proxy()), vec![]);
    let id = accept_explicit(&mut h.svc, "c1");
    let out = h.svc.submit_request(id, &ProxyRequest::ForwardHttp { host: "news.example".to_string(), port: 80 }, None);
    match out {
        SubmitOutcome::Allowed { action: Action::Forward { spec, target } } => {
            assert_eq!(spec.host, "news.example");
            assert_eq!(
                target,
                DialTarget::ViaUpstream { target_host: "news.example".to_string(), target_port: 80, upstream: upstream_proxy() }
            );
        }
        other => panic!("expected Forward, got {other:?}"),
    }
    assert_eq!(h.svc.session_view(id).unwrap().phase, SessionPhase::Forwarding);
}

#[test]
fn malformed_no_proxy_fails_closed_at_construction() {
    let connect = RecordedConnect::new();
    let cfg = ServiceConfig {
        policy: basic_policy(),
        secrets: vec![],
        enable_mitm: false,
        max_connections: 4,
        upstream: None,
        no_proxy_entries: vec!["http://not-a-domain/".to_string()], // entry with '/'
        connect: Box::new(connect),
        leaf: Box::new(LeafScript::new()),
        limiter: Box::new(ScriptedLimiter::new()),
    };
    assert!(EgressProxyService::new(cfg).is_err());
}

// ---- Teardown / join ---------------------------------------------------

#[test]
fn upstream_close_destroys_client_and_joins() {
    let mut h = harness(basic_policy(), vec![], false, 4, None, vec![]);
    h.connect.borrow_mut().results.push_back(DialStatus::Connected(Box::new(FakeDuplex::new())));
    let client = FakeDuplex::new();
    let id = match h.svc.accept(Transport::Explicit, "p".to_string(), Box::new(client.clone())) {
        Acceptance::Admitted(id) => id,
        _ => panic!(),
    };
    h.svc.submit_request(id, &connect_req("example.com", 443), None);

    h.svc.upstream_closed(id, CloseCause::Error);
    assert!(client.destroyed(), "upstream error destroys the client");
    assert_eq!(h.svc.session_view(id).unwrap().phase, SessionPhase::Closing);
    h.svc.client_closed(id, CloseCause::Destroy);
    assert!(h.svc.session_view(id).is_none(), "joined sessions are dropped from the inventory");
    assert!(h.svc.is_drained());
}

#[test]
fn denied_session_releases_admission_immediately() {
    let mut policy = basic_policy();
    policy.auth_token = "t".to_string();
    let mut h = harness(policy, vec![], false, 1, None, vec![]);
    let c = FakeDuplex::new();
    let id = match h.svc.accept(Transport::Explicit, "p".to_string(), Box::new(c)) {
        Acceptance::Admitted(id) => id,
        _ => panic!(),
    };
    h.svc.submit_request(id, &connect_req("example.com", 443), None);
    // The denial itself frees the slot — no driver close report involved (C-05).
    assert_eq!(h.svc.stats().active_connections, 0);
    assert!(h.svc.session_view(id).is_none());
    // A fresh admission works again (max was 1).
    let c2 = FakeDuplex::new();
    assert!(matches!(h.svc.accept(Transport::Explicit, "p2".to_string(), Box::new(c2)), Acceptance::Admitted(_)));
}

// ---- Stop / force stop ------------------------------------------------

#[test]
fn stop_rejects_new_accepts_and_drains() {
    let mut h = harness(basic_policy(), vec![], false, 4, None, vec![]);
    h.connect.borrow_mut().results.push_back(DialStatus::Pending);
    let client = FakeDuplex::new();
    let id = match h.svc.accept(Transport::Explicit, "p".to_string(), Box::new(client)) {
        Acceptance::Admitted(id) => id,
        _ => panic!(),
    };
    h.svc.submit_request(id, &connect_req("example.com", 443), None);

    h.svc.stop();
    assert!(h.svc.is_stopping());
    assert_eq!(
        h.svc.accept(Transport::Explicit, "p2".to_string(), Box::new(FakeDuplex::new())),
        Acceptance::RejectedStopping
    );

    // The force-stopped session drains once the driver reports the closes.
    h.svc.client_closed(id, CloseCause::Destroy);
    h.svc.upstream_closed(id, CloseCause::Destroy);
    assert!(h.svc.is_drained());
    assert_eq!(h.svc.stats().active_connections, 0);
}

#[test]
fn force_stop_destroys_streams_even_mid_tunnel() {
    let mut h = harness(basic_policy(), vec![], false, 4, None, vec![]);
    h.connect.borrow_mut().results.push_back(DialStatus::Connected(Box::new(FakeDuplex::new())));
    let client = FakeDuplex::new();
    let id = match h.svc.accept(Transport::Explicit, "p".to_string(), Box::new(client.clone())) {
        Acceptance::Admitted(id) => id,
        _ => panic!(),
    };
    h.svc.submit_request(id, &connect_req("example.com", 443), None);
    h.svc.force_stop();
    assert!(client.destroyed());
}

// ---- Stats / accounting ------------------------------------------------

#[test]
fn stats_count_connections_and_bytes_per_host() {
    let mut h = harness(basic_policy(), vec![], false, 4, None, vec![]);
    h.connect.borrow_mut().results.push_back(DialStatus::Pending);
    let client = FakeDuplex::new();
    let id = match h.svc.accept(Transport::Explicit, "p".to_string(), Box::new(client)) {
        Acceptance::Admitted(id) => id,
        _ => panic!(),
    };
    h.svc.submit_request(id, &connect_req("example.com", 443), None);

    let upstream = FakeDuplex::new();
    h.svc.push_client_bytes(id, b"head-bytes");
    h.svc.dial_outcome(id, Ok(Box::new(upstream.clone()))); // head flushed + counted in
    h.svc.push_client_bytes(id, b"abc");
    h.svc.push_upstream_bytes(id, b"123456");

    let stats = h.svc.stats();
    assert_eq!(stats.active_connections, 1);
    let (in_b, out_b) = stats.hosts.get("example.com").expect("host accounted");
    assert_eq!(*in_b, "head-bytes".len() as u64 + 3);
    assert_eq!(*out_b, 6);
}

#[test]
fn submit_on_stale_or_unknown_session_is_ignored() {
    let mut h = harness(basic_policy(), vec![], false, 4, None, vec![]);
    let out = h.svc.submit_request(999, &connect_req("example.com", 443), None);
    assert!(matches!(out, SubmitOutcome::Ignored));
    // Double submit on the same session (New only once).
    let id = accept_explicit(&mut h.svc, "p");
    assert!(matches!(h.svc.submit_request(id, &connect_req("a.example", 443), None), SubmitOutcome::Allowed { .. }));
    let again = h.svc.submit_request(id, &connect_req("b.example", 443), None);
    assert!(matches!(again, SubmitOutcome::Ignored));
}

// ---- Terminal-state regressions (C-05, H-09) ----------------------------

#[test]
fn failed_and_denied_release_admission_without_close_reports() {
    let mut policy = basic_policy();
    policy.allow_ports = vec![80, 443];
    let mut h = harness(policy, vec![], false, 1, None, vec![]);

    // (1) A denial frees the only slot immediately — before any driver close
    // report (the C-05 leak: the driver's dial-failure path only reports
    // `dial_outcome(Err)` and returns).
    let id1 = accept_explicit(&mut h.svc, "a");
    assert!(matches!(
        h.svc.submit_request(id1, &connect_req("blocked.example", 9999), None),
        SubmitOutcome::Denied { reason: DenyReason::PortBlocked(9999) }
    ));
    assert_eq!(h.svc.stats().active_connections, 0, "denial releases the slot at once");
    assert!(h.svc.session_view(id1).is_none());

    // (2) A fresh admission succeeds at max == 1 …
    let id2 = accept_explicit(&mut h.svc, "b");
    assert_eq!(h.svc.stats().active_connections, 1);
    // … and a dial failure also releases the slot immediately.
    h.connect.borrow_mut().results.push_back(DialStatus::Failed("ECONNREFUSED".to_string()));
    assert!(matches!(h.svc.submit_request(id2, &connect_req("down.example", 443), None), SubmitOutcome::Allowed { .. }));
    assert_eq!(h.svc.stats().active_connections, 0, "dial failure releases the slot at once");
    assert!(h.svc.session_view(id2).is_none());

    // (3) The next admission succeeds again — nothing leaked.
    let id3 = accept_explicit(&mut h.svc, "c");
    assert_eq!(h.svc.stats().active_connections, 1);
    let _ = id3;
}

#[test]
fn sessions_map_empty_after_terminal_transitions() {
    let policy = EgressPolicyConfig {
        policy: EgressPolicy::Denylist,
        allow_hosts: vec![],
        deny_hosts: vec!["evil.example".to_string()],
        allow_ports: vec![80, 443],
        allow_all: false,
        auth_token: String::new(),
    };
    let mut h = harness(policy, vec![], false, 8, None, vec![]);

    // Denied (host policy) → dropped immediately.
    let d1 = accept_explicit(&mut h.svc, "d1");
    h.svc.submit_request(d1, &connect_req("evil.example", 80), None);
    // Failed (dial) → dropped immediately.
    h.connect.borrow_mut().results.push_back(DialStatus::Failed("reset".to_string()));
    let f1 = accept_explicit(&mut h.svc, "f1");
    h.svc.submit_request(f1, &connect_req("ok.example", 80), None);
    // Closed (tunnel join) → dropped on the both-sides close (H-09).
    h.connect.borrow_mut().results.push_back(DialStatus::Pending);
    let t1 = accept_explicit(&mut h.svc, "t1");
    h.svc.submit_request(t1, &connect_req("ok.example", 80), None);
    let up = FakeDuplex::new();
    h.svc.dial_outcome(t1, Ok(Box::new(up)));
    h.svc.client_closed(t1, CloseCause::End);
    h.svc.upstream_closed(t1, CloseCause::End);

    let inventory = h.svc.stats().sessions;
    let phases: Vec<(u64, SessionPhase)> = inventory.iter().map(|v| (v.id, v.phase)).collect();
    assert!(inventory.is_empty(), "no terminal residue in the session inventory; leftovers: {phases:?}");
    assert!(h.svc.session_view(d1).is_none());
    assert!(h.svc.session_view(f1).is_none());
    assert!(h.svc.session_view(t1).is_none());
    assert!(h.svc.is_drained());
    assert_eq!(h.svc.stats().active_connections, 0);
}

#[test]
fn admission_boundary_admits_exactly_max_and_rejects_max_plus_one() {
    let mut h = harness(basic_policy(), vec![], false, 2, None, vec![]);
    let id1 = accept_explicit(&mut h.svc, "a");
    let id2 = accept_explicit(&mut h.svc, "b");
    assert_eq!(h.svc.stats().active_connections, 2);

    // The (max+1)-th connection is rejected with 503: the oracle rejects
    // when the post-increment count is `> maxConnections` (egress-proxy.ts
    // line 759); the pre-increment form is `>=`.
    let c3 = FakeDuplex::new();
    let acc = h.svc.accept(Transport::Explicit, "c".to_string(), Box::new(c3.clone()));
    assert_eq!(acc, Acceptance::RejectedConnectionLimit);
    assert!(c3.contains("HTTP/1.1 503 Service Unavailable"));

    // After one session joins, admission at the boundary succeeds again.
    h.svc.client_closed(id1, CloseCause::End);
    h.svc.upstream_closed(id1, CloseCause::End);
    assert_eq!(h.svc.stats().active_connections, 1);
    assert!(matches!(h.svc.accept(Transport::Explicit, "d".to_string(), Box::new(FakeDuplex::new())), Acceptance::Admitted(_)));
    assert_eq!(h.svc.stats().active_connections, 2);
    let _ = id2;
}

// ---- H-01: clock-only tick with per-session dial attribution ------------

#[test]
fn tick_returns_per_session_dial_actions_and_never_dials_itself() {
    let mut h = harness(basic_policy(), vec![], false, 4, None, vec![]);
    h.svc.tick(1000); // set the machine clock

    // Two concurrent transparent sessions, both peeking with the same
    // deadline; a third EOFs during its peek window.
    let c1 = FakeDuplex::new();
    let id1 = match h.svc.accept(Transport::Transparent, "10.0.0.1".to_string(), Box::new(c1.clone())) {
        Acceptance::Admitted(id) => id,
        _ => panic!(),
    };
    let id2 = match h.svc.accept(Transport::Transparent, "10.0.0.2".to_string(), Box::new(FakeDuplex::new())) {
        Acceptance::Admitted(id) => id,
        _ => panic!(),
    };
    h.svc.submit_transparent(id1, "db.internal".to_string(), 5432);
    h.svc.submit_transparent(id2, "ssh.internal".to_string(), 22);
    let c3 = FakeDuplex::new();
    let id3 = match h.svc.accept(Transport::Transparent, "10.0.0.3".to_string(), Box::new(c3.clone())) {
        Acceptance::Admitted(id) => id,
        _ => panic!(),
    };
    h.svc.submit_transparent(id3, "smtp.internal".to_string(), 25);
    h.svc.client_closed(id3, CloseCause::End); // peek EOF → abort, no dial

    // One tick fires both due sessions into independent per-session dials;
    // the EOF'd session produces no action and the connect actor is never
    // invoked by the machine.
    let actions = h.svc.tick(1150);
    assert_eq!(actions.len(), 2, "two due sessions → two independent dial actions");
    let mut dialed: Vec<(u64, DialTarget)> = actions
        .iter()
        .map(|a| match a {
            Action::Dial { id, target } => (*id, target.clone()),
            other => panic!("expected Action::Dial, got {other:?}"),
        })
        .collect();
    dialed.sort_by_key(|(id, _)| *id);
    assert_eq!(dialed[0].0, id1);
    assert_eq!(dialed[0].1, DialTarget::Direct { host: "db.internal".to_string(), port: 5432 });
    assert_eq!(dialed[1].0, id2);
    assert_eq!(dialed[1].1, DialTarget::Direct { host: "ssh.internal".to_string(), port: 22 });
    assert!(h.connect.borrow().dials.is_empty(), "tick must never dial through the connect actor");
    assert!(h.svc.session_view(id3).is_none(), "peek EOF aborted the session");

    // A later tick must not re-emit (each deadline is consumed once).
    assert!(h.svc.tick(5000).is_empty());

    // The driver completes each dial per session: each outcome attaches to
    // its own id and relays only that session's bytes.
    let up1 = FakeDuplex::new();
    let up2 = FakeDuplex::new();
    h.svc.dial_outcome(id1, Ok(Box::new(up1.clone())));
    h.svc.dial_outcome(id2, Ok(Box::new(up2.clone())));
    assert_eq!(h.svc.session_view(id1).unwrap().phase, SessionPhase::Tunneling);
    assert_eq!(h.svc.session_view(id2).unwrap().phase, SessionPhase::Tunneling);
    h.svc.push_client_bytes(id1, b"from-session-1");
    h.svc.push_client_bytes(id2, b"from-session-2");
    assert!(up1.writes().iter().any(|w| w == b"from-session-1"));
    assert!(up1.writes().iter().all(|w| w != b"from-session-2"), "session 1 must never see session 2 bytes");
    assert!(up2.writes().iter().any(|w| w == b"from-session-2"));
    assert!(up2.writes().iter().all(|w| w != b"from-session-1"));

    // Late close of the EOF'd session id remains a no-op.
    h.svc.client_closed(id3, CloseCause::End);
    assert_eq!(h.svc.stats().active_connections, 2);
}

// ---- C-01: MITM decrypted-request policy gate (machine half) ------------

#[test]
fn mitm_decrypted_request_enforced_host_and_port_policy() {
    let secret = ResolvedSecret {
        env: "K".to_string(),
        value: "v".to_string(),
        placeholder: "psbx-sec-222222222222222222222222".to_string(),
        hosts: vec!["vault.internal".to_string()],
    };
    let policy = EgressPolicyConfig {
        policy: EgressPolicy::Allowlist,
        // The intercepted CONNECT target itself must pass policy; the
        // decrypted request's host/port is what the machine clamps again.
        allow_hosts: vec!["*.allowed.example".to_string(), "vault.internal".to_string()],
        deny_hosts: vec!["evil.example".to_string()],
        allow_ports: vec![80, 443],
        allow_all: false,
        auth_token: String::new(),
    };
    let mut h = harness(policy, vec![secret], true, 4, None, vec![]);

    // Establish the MITM session (CONNECT to an allowed secret host).
    let id = accept_explicit(&mut h.svc, "p");
    assert!(matches!(h.svc.submit_request(id, &connect_req("vault.internal", 443), None), SubmitOutcome::Allowed { .. }));
    h.svc.leaf_outcome(id, Ok(LeafHandle { host: "vault.internal".to_string(), port: 443 }));
    assert_eq!(h.svc.session_view(id).unwrap().phase, SessionPhase::TlsEstablished);

    // Blocked host (Host-header spoof attempt): denied, never routed.
    let spoofed = vb_proxy::session::ForwardSpec { host: "evil.example".to_string(), port: 443, label: "GET /".to_string() };
    assert_eq!(
        h.svc.submit_mitm_request(id, &spoofed),
        MitmRoute::Denied(DenyReason::HostBlocked("evil.example".to_string()))
    );

    // Blocked port: denied even for an allowed host.
    let bad_port = vb_proxy::session::ForwardSpec { host: "vault.internal".to_string(), port: 9999, label: "GET /".to_string() };
    assert_eq!(h.svc.submit_mitm_request(id, &bad_port), MitmRoute::Denied(DenyReason::PortBlocked(9999)));

    // Allowed host + port still routes through the same decision core.
    let ok = vb_proxy::session::ForwardSpec { host: "svc.allowed.example".to_string(), port: 443, label: "GET /".to_string() };
    assert_eq!(
        h.svc.submit_mitm_request(id, &ok),
        MitmRoute::Allowed { target: DialTarget::Direct { host: "svc.allowed.example".to_string(), port: 443 } }
    );

    // Per-request denial does not release the admission slot: the TLS stream
    // is still connected and stays counted until the driver closes it
    // (releasing here would recycle `max_connections` MITM streams via
    // repeated blocked requests).
    assert_eq!(h.svc.session_view(id).unwrap().phase, SessionPhase::TlsEstablished);
    assert_eq!(h.svc.stats().active_connections, 1);

    // Joining (driver closes the TLS session) still releases the slot.
    h.svc.client_closed(id, CloseCause::End);
    h.svc.upstream_closed(id, CloseCause::End);
    assert_eq!(h.svc.stats().active_connections, 0);
    assert!(h.svc.is_drained());
}

fn accept_explicit(svc: &mut EgressProxyService, peer: &str) -> u64 {
    match svc.accept(Transport::Explicit, peer.to_string(), Box::new(FakeDuplex::new())) {
        Acceptance::Admitted(id) => id,
        other => panic!("expected admitted, got {other:?}"),
    }
}
