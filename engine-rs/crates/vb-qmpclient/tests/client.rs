//! Client-connection tests mirroring the TS oracle (`sandbox/src/core/qmp.ts`)
//! and its QMP failure cases in `sandbox/test/shutdown.test.ts`
//! `testQmpFailures`. No sockets, no QEMU: every transport is a mocked
//! `Transport` driven through queues of canned outcomes, and the clock is the
//! explicit `pump(now_ms)` argument — exactly the transport-independent
//! contract this crate models.
//!
//! W4-1: the session gate refuses every command except `qmp_capabilities`
//! until the capability negotiation settles (real QEMU enforces the same
//! rule on the wire), so every "ready" client completes the negotiation
//! first — ordinary commands therefore start at id "2".

use std::cell::RefCell;
use std::rc::Rc;

use vb_model::json::{parse, Value};
use vb_qmp::session::{SessionError, Settled};
use vb_qmpclient::{
    balloon_actual_bytes, ClientConfig, ClientPhase, QmpClient, Transport, TransportError,
};

const GREETING: &str = "{\"QMP\":{\"version\":{\"qmp\":{\"minor\":11}}}}\n";

/// Shared mock state: the test holds an `Rc` clone so it can queue canned
/// transport outcomes and inspect what the client did, while the client owns
/// the `Transport` object.
#[derive(Default)]
struct MockState {
    /// Consumed one per `connect()` call; empty = succeed.
    connects: Vec<Result<(), TransportError>>,
    /// Consumed one per `read()` call; empty = `Ok(None)`.
    reads: Vec<Result<Option<String>, TransportError>>,
    /// Every request line written, in order.
    written: Vec<String>,
    connect_calls: usize,
    close_calls: usize,
    /// `read()` calls made after the transport was closed (isolation probe:
    /// the client must never read from a dead transport).
    reads_after_close: usize,
    closed: bool,
    /// When set, every `write` fails with this message.
    fail_writes: Option<String>,
}

struct MockTransport {
    state: Rc<RefCell<MockState>>,
}

impl MockTransport {
    fn new(state: Rc<RefCell<MockState>>) -> Self {
        Self { state }
    }
}

impl Transport for MockTransport {
    fn connect(&mut self) -> Result<(), TransportError> {
        let mut s = self.state.borrow_mut();
        s.connect_calls += 1;
        // A connect is a fresh transport: clear the closed flag so the
        // reads-after-close isolation probe only counts reads of a dead
        // transport with no new connection in between.
        s.closed = false;
        if s.connects.is_empty() {
            Ok(())
        } else {
            s.connects.remove(0)
        }
    }

    fn read(&mut self) -> Result<Option<String>, TransportError> {
        let mut s = self.state.borrow_mut();
        if s.closed {
            s.reads_after_close += 1;
        }
        if s.reads.is_empty() {
            Ok(None)
        } else {
            s.reads.remove(0)
        }
    }

    fn write(&mut self, line: &str) -> Result<(), TransportError> {
        let mut s = self.state.borrow_mut();
        if let Some(msg) = &s.fail_writes {
            return Err(TransportError::new(msg.clone()));
        }
        s.written.push(line.to_string());
        Ok(())
    }

    fn close(&mut self) {
        let mut s = self.state.borrow_mut();
        s.close_calls += 1;
        s.closed = true;
    }
}

fn client(state: Rc<RefCell<MockState>>) -> QmpClient {
    QmpClient::new(Box::new(MockTransport::new(state)), ClientConfig::default())
}

fn state_with(reads: Vec<Result<Option<String>, TransportError>>) -> Rc<RefCell<MockState>> {
    let state = Rc::new(RefCell::new(MockState::default()));
    state.borrow_mut().reads = reads;
    state
}

/// Complete the W4-1 capability negotiation on the client's current
/// transport: submit `qmp_capabilities`, feed its success reply (the id is
/// read back from the wire so it always correlates), pump the settle.
fn negotiate(c: &mut QmpClient, state: &Rc<RefCell<MockState>>, now: u64) {
    c.submit("qmp_capabilities", None, 5_000)
        .expect("qmp_capabilities is legal pre-negotiation");
    let line = state
        .borrow()
        .written
        .last()
        .cloned()
        .expect("capabilities line on the wire");
    let id = parse(line.trim())
        .expect("capabilities line parses")
        .get("id")
        .and_then(Value::as_str)
        .expect("capabilities id")
        .to_string();
    state
        .borrow_mut()
        .reads
        .push(Ok(Some(format!("{{\"return\":{{}},\"id\":\"{id}\"}}\n"))));
    let ev = c.pump(now);
    assert_eq!(ev.settled.len(), 1, "negotiation must settle");
}

/// A client that completed `connect` + greeting + capability negotiation at
/// clock 0 (W4-1: ordinary commands are gate-refused until then).
fn ready_client() -> (QmpClient, Rc<RefCell<MockState>>) {
    let state = state_with(vec![Ok(Some(GREETING.to_string()))]);
    let mut c = client(state.clone());
    c.connect(0);
    let ev = c.pump(0);
    assert!(ev.greeting, "connect must complete on the greeting");
    assert_eq!(c.phase(), ClientPhase::Ready);
    negotiate(&mut c, &state, 0);
    (c, state)
}

fn rejected_messages(ev: &vb_qmpclient::ClientEvent) -> Vec<String> {
    ev.rejected
        .iter()
        .map(|s| match s {
            Settled::Err { error, .. } => error.message(),
            other => panic!("expected Err rejection, got {other:?}"),
        })
        .collect()
}

// ------------------------------------------------------- connect retry loop

#[test]
fn retry_then_connect_succeeds_on_backoff_grid() {
    let state = Rc::new(RefCell::new(MockState::default()));
    state.borrow_mut().connects = vec![
        Err(TransportError::new("refused")),
        Err(TransportError::new("refused")),
        Ok(()),
    ];
    state.borrow_mut().reads.push(Ok(Some(GREETING.to_string())));
    let mut c = client(state.clone());
    c.connect(0);

    // First attempt fires immediately; failure backs off to 200.
    let ev = c.pump(0);
    assert!(!ev.greeting && ev.connect_failed.is_none());
    assert_eq!(c.phase(), ClientPhase::Connecting);
    // Inside the backoff window: no further attempts.
    assert!(!c.pump(100).greeting);
    assert_eq!(state.borrow().connect_calls, 1);
    // Grid point 200: second attempt, fails, backs off to 400.
    assert!(!c.pump(200).greeting);
    assert_eq!(state.borrow().connect_calls, 2);
    // Grid point 400: third attempt succeeds; the same pump drains the
    // greeting (TS resolves connect on the greeting line).
    let ev = c.pump(400);
    assert!(ev.greeting);
    assert_eq!(c.phase(), ClientPhase::Ready);
    assert_eq!(state.borrow().connect_calls, 3);
    // No live transport existed on the failed attempts, so nothing was
    // closed (TS `sock?.destroy()` no-ops while `sock` is null).
    assert_eq!(state.borrow().close_calls, 0);
}

#[test]
fn retry_then_deadline_fails_with_last_transport_error() {
    let state = Rc::new(RefCell::new(MockState::default()));
    state.borrow_mut().connects = vec![
        Err(TransportError::new("refused")),
        Err(TransportError::new("refused")),
        Err(TransportError::new("refused")),
    ];
    let mut c = QmpClient::new(
        Box::new(MockTransport::new(state.clone())),
        ClientConfig {
            connect_timeout_ms: 500,
            ..ClientConfig::default()
        },
    );
    c.connect(0); // deadline 500, attempts at 0/200/400
    assert!(!c.pump(0).greeting);
    assert!(!c.pump(200).greeting);
    assert!(!c.pump(400).greeting);
    assert_eq!(state.borrow().connect_calls, 3);
    // TS `throw lastErr ?? ...` (qmp.ts:52): the last attempt error wins.
    let ev = c.pump(500);
    assert_eq!(
        ev.connect_failed,
        Some(SessionError::Transport("refused".to_string()))
    );
    assert_eq!(c.phase(), ClientPhase::Disconnected);
}

#[test]
fn deadline_without_any_attempt_fails_with_timeout_message() {
    let state = Rc::new(RefCell::new(MockState::default()));
    let mut c = QmpClient::new(
        Box::new(MockTransport::new(state)),
        ClientConfig {
            connect_timeout_ms: 0,
            ..ClientConfig::default()
        },
    );
    c.connect(0);
    // The TS loop body never runs when the deadline already elapsed: the
    // fallback error is the timeout message.
    let ev = c.pump(0);
    assert_eq!(
        ev.connect_failed,
        Some(SessionError::Transport(
            "QMP connect timeout after 0ms".to_string()
        ))
    );
}

// ----------------------------------------------------------- greeting wait

#[test]
fn greeting_timeout_rejects_the_connect() {
    let state = state_with(vec![]); // transport up, greeting never arrives
    let mut c = client(state.clone());
    c.connect(0);
    let ev = c.pump(0);
    assert!(!ev.greeting);
    assert_eq!(c.phase(), ClientPhase::TransportUp);
    // Greeting deadline = remaining connect budget (15 s default).
    assert!(!c.pump(14_999).greeting);
    let ev = c.pump(15_000);
    assert_eq!(ev.greeting_rejected, Some(SessionError::GreetingTimeout));
    assert_eq!(c.phase(), ClientPhase::Disconnected);
    assert!(!c.connected());
    assert_eq!(state.borrow().close_calls, 1);
    assert_eq!(state.borrow().reads_after_close, 0);
}

// -------------------------------------------------- replacement / generation

#[test]
fn replaced_transport_rejects_old_work_and_reconnects() {
    let (mut c, state) = ready_client();
    assert_eq!(c.generation(), 1);
    c.submit("query-status", None, 5_000).unwrap();
    // Negotiation line + the command.
    assert_eq!(state.borrow().written.len(), 2);

    // Reconnect replaces the transport: the in-flight command is rejected
    // with "QMP connection replaced" (TS tryConnect cleanup, qmp.ts:56).
    state.borrow_mut().reads.push(Ok(Some(GREETING.to_string())));
    c.connect(10);
    let ev = c.pump(10);
    assert_eq!(c.generation(), 2);
    assert_eq!(rejected_messages(&ev), vec!["QMP connection replaced".to_string()]);
    assert_eq!(state.borrow().close_calls, 1);
    assert!(ev.greeting);
    assert_eq!(c.phase(), ClientPhase::Ready);

    // W4-1: a fresh transport requires a fresh negotiation — ordinary
    // commands are gate-refused until qmp_capabilities settles on it.
    assert_eq!(
        c.submit("query-status", None, 5_000).unwrap_err(),
        SessionError::NotNegotiated
    );
    negotiate(&mut c, &state, 10);
    // The old command is gone; the new connection accepts work.
    c.submit("query-status", None, 5_000).unwrap();
    assert_eq!(state.borrow().written.len(), 4);
    // The client never read from the closed transport.
    assert_eq!(state.borrow().reads_after_close, 0);
}

// ------------------------------------------------ single in-flight + FIFO

#[test]
fn single_in_flight_fifo_queue_and_promotion() {
    let (mut c, state) = ready_client();
    c.submit("query-status", None, 5_000).unwrap(); // id 2, in flight
    c.submit("system_powerdown", None, 5_000).unwrap(); // id 3, queued
    c.submit("query-balloon", None, 5_000).unwrap(); // id 4, queued
    // Only the first command hit the wire (plus the negotiation line).
    assert_eq!(state.borrow().written.len(), 2);

    // Reply for id 2 + an event in the same chunk.
    state.borrow_mut().reads.push(Ok(Some(
        "{\"return\":{},\"id\":\"2\"}\n{\"event\":\"SHUTDOWN\"}\n".to_string(),
    )));
    let ev = c.pump(10);
    assert_eq!(ev.settled.len(), 1);
    assert_eq!(ev.events.len(), 1);
    // The queued command was promoted on settlement.
    assert_eq!(state.borrow().written.len(), 3);

    state.borrow_mut().reads.push(Ok(Some("{\"return\":{},\"id\":\"3\"}\n".to_string())));
    let ev = c.pump(20);
    assert_eq!(ev.settled.len(), 1);
    assert_eq!(state.borrow().written.len(), 4);

    assert_eq!(
        state.borrow().written,
        vec![
            "{\"execute\":\"qmp_capabilities\",\"id\":\"1\"}\n",
            "{\"execute\":\"query-status\",\"id\":\"2\"}\n",
            "{\"execute\":\"system_powerdown\",\"id\":\"3\"}\n",
            "{\"execute\":\"query-balloon\",\"id\":\"4\"}\n",
        ]
    );

    // Stale/mismatched ids never settle anything (TS strict !== correlation).
    state.borrow_mut().reads.push(Ok(Some("{\"return\":{},\"id\":\"99\"}\n".to_string())));
    let ev = c.pump(30);
    assert!(ev.settled.is_empty());
}

// ------------------------------------------------------- timeout invalidation

#[test]
fn command_timeout_invalidates_the_connection() {
    let (mut c, state) = ready_client();
    c.submit("query-status", None, 1_000).unwrap(); // id 2, in flight
    c.submit("query-status", None, 1_000).unwrap(); // id 3, queued

    let ev = c.pump(1_000);
    // TS: the timer firing calls cleanup, which rejects in-flight first,
    // then the whole queue (qmp.ts:83-89).
    assert_eq!(
        rejected_messages(&ev),
        vec![
            "QMP query-status timed out after 1000ms",
            "QMP query-status timed out after 1000ms",
        ]
    );
    assert_eq!(c.phase(), ClientPhase::Disconnected);
    assert_eq!(state.borrow().close_calls, 1);

    // The connection is invalid: no more commands, and a late pump cannot
    // resurrect it (a late reply is never read).
    assert_eq!(
        c.submit("query-status", None, 1_000).unwrap_err(),
        SessionError::NotConnected
    );
    state.borrow_mut().reads.push(Ok(Some("{\"return\":{},\"id\":\"2\"}\n".to_string())));
    let ev = c.pump(2_000);
    assert!(ev.rejected.is_empty() && ev.settled.is_empty());
    assert_eq!(state.borrow().reads_after_close, 0);
}

// ------------------------------------------------------------- balloon API

#[test]
fn balloon_helpers_convert_mb_to_bytes() {
    let (mut c, state) = ready_client();
    c.set_balloon(128, 5_000).unwrap();
    assert_eq!(
        state.borrow().written[1],
        "{\"execute\":\"balloon\",\"arguments\":{\"value\":134217728},\"id\":\"2\"}\n"
    );
    c.query_balloon(5_000).unwrap();
    // id 3 queues behind the in-flight balloon command (single-in-flight);
    // it is promoted only after the reply settles.
    state.borrow_mut().reads.push(Ok(Some("{\"return\":{},\"id\":\"2\"}\n".to_string())));
    let ev = c.pump(10);
    assert_eq!(ev.settled.len(), 1);
    assert_eq!(
        state.borrow().written[2],
        "{\"execute\":\"query-balloon\",\"id\":\"3\"}\n"
    );

    // The reply's `actual` field is bytes.
    state.borrow_mut().reads.push(Ok(Some(
        "{\"return\":{\"actual\":268435456},\"id\":\"3\"}\n".to_string(),
    )));
    let ev = c.pump(20);
    let actual = match &ev.settled[..] {
        [Settled::Ok { ret: Some(v), .. }] => balloon_actual_bytes(v),
        other => panic!("expected one Ok settle, got {other:?}"),
    };
    assert_eq!(actual, Some(268435456));
    assert_eq!(balloon_actual_bytes(&parse("{}").unwrap()), None);
    assert_eq!(balloon_actual_bytes(&Value::Null), None);
}

// -------------------------------------------------------------- disconnect

#[test]
fn disconnect_rejects_everything_and_blocks_submit() {
    let (mut c, state) = ready_client();
    c.submit("query-status", None, 5_000).unwrap(); // id 1, in flight
    c.submit("query-status", None, 5_000).unwrap(); // id 2, queued

    let ev = c.disconnect();
    assert_eq!(c.generation(), 2);
    assert_eq!(
        rejected_messages(&ev),
        vec!["QMP disconnected".to_string(), "QMP disconnected".to_string()]
    );
    assert!(ev.greeting_rejected.is_none());
    assert_eq!(state.borrow().close_calls, 1);

    // Commands are refused while disconnected, and pumping is inert.
    assert_eq!(
        c.submit("query-status", None, 5_000).unwrap_err(),
        SessionError::NotConnected
    );
    let ev = c.pump(1_000);
    assert!(ev.rejected.is_empty() && ev.greeting_rejected.is_none());
    assert_eq!(state.borrow().reads_after_close, 0);

    // Reconnect works and accepts new work. `cmd_seq` never resets (TS
    // `String(++this.cmdSeq)`), and the fresh transport re-negotiates
    // (W4-1), so the new commands carry ids "4" and "5".
    state.borrow_mut().reads.push(Ok(Some(GREETING.to_string())));
    c.connect(1_000);
    let ev = c.pump(1_000);
    assert!(ev.greeting);
    assert_eq!(c.generation(), 3);
    negotiate(&mut c, &state, 1_000);
    c.submit("query-status", None, 5_000).unwrap();
    assert_eq!(
        state.borrow().written,
        vec![
            "{\"execute\":\"qmp_capabilities\",\"id\":\"1\"}\n",
            "{\"execute\":\"query-status\",\"id\":\"2\"}\n",
            "{\"execute\":\"qmp_capabilities\",\"id\":\"4\"}\n",
            "{\"execute\":\"query-status\",\"id\":\"5\"}\n",
        ]
    );
}

// --------------------------------------------------------- misc edge cases

#[test]
fn submit_before_connect_is_refused() {
    let mut c = client(state_with(vec![]));
    assert_eq!(
        c.submit("query-status", None, 1_000).unwrap_err(),
        SessionError::NotConnected
    );
    assert!(!c.connected());
    assert_eq!(c.phase(), ClientPhase::Disconnected);
}

#[test]
fn write_failure_tears_down_on_next_pump() {
    let (mut c, state) = ready_client();
    state.borrow_mut().fail_writes = Some("EPIPE".to_string());
    // The in-flight command's write fails: the error surfaces like the TS
    // socket `error` event, on a later tick.
    assert!(c.submit("query-status", None, 5_000).is_ok());
    let ev = c.pump(10);
    assert_eq!(
        rejected_messages(&ev),
        vec!["EPIPE".to_string()],
        "in-flight command rejected with the write error"
    );
    assert_eq!(c.phase(), ClientPhase::Disconnected);
    assert_eq!(state.borrow().close_calls, 1);
}

#[test]
fn submit_during_greeting_pending_is_allowed() {
    // The W4-1 gate is transport-only, not greeting-gated: the negotiation
    // command submitted before the greeting arrives is written immediately
    // (mirrors real usage — qmp_capabilities rides the fresh socket).
    // Ordinary commands stay gate-refused until the negotiation settles.
    let state = state_with(vec![]); // no greeting yet
    let mut c = client(state.clone());
    c.connect(0);
    let ev = c.pump(0);
    assert!(!ev.greeting);
    assert_eq!(c.phase(), ClientPhase::TransportUp);
    assert!(c.connected());
    assert_eq!(
        c.submit("query-status", None, 5_000).unwrap_err(),
        SessionError::NotNegotiated
    );
    c.submit("qmp_capabilities", None, 5_000).unwrap();
    assert_eq!(state.borrow().written.len(), 1);
}

// ------------------------------------------------- protocol violation teardown (R2-H07)

/// R2-H07 regression: an oversized line (protocol violation) tears the
/// connection down IN THE SAME PUMP — the session's rejections (an
/// in-flight command here) are forwarded, the transport is closed, the
/// phase becomes `Disconnected`, and draining stops immediately (a second
/// queued read is never consumed).
#[test]
fn oversize_line_violation_disconnects_and_forwards_rejections() {
    use vb_qmp::session::MAX_LINE_LEN;

    let (mut c, state) = ready_client();
    // An in-flight command the violation must reject.
    c.submit("query-balloon", None, 5_000).expect("submit after negotiation");
    let ev = c.pump(0);
    assert!(ev.rejected.is_empty(), "promotion must not reject");

    // The peer then bursts an unterminated run longer than the session
    // cap (a trailing newline would frame it as a complete line and skip
    // the cap — M-11 bounds the remainder), followed by a further read the
    // client must never consume.
    let oversized = "x".repeat(MAX_LINE_LEN + 1024);
    state.borrow_mut().reads.push(Ok(Some(oversized)));
    state.borrow_mut().reads.push(Ok(Some("{\"return\":{},\"id\":\"2\"}\n".to_string())));

    let ev = c.pump(0);
    assert_eq!(
        c.phase(),
        ClientPhase::Disconnected,
        "violation must disconnect in the same pump"
    );
    assert_eq!(ev.rejected.len(), 1, "in-flight command must be rejected");
    assert!(matches!(ev.rejected[0], Settled::Err { ref error, .. } if error.message().contains("line")));
    assert_eq!(state.borrow().close_calls, 1, "transport closed once");
    assert_eq!(
        state.borrow().reads.len(),
        1,
        "draining must stop immediately after the violation"
    );
    assert_eq!(state.borrow().reads_after_close, 0, "no reads of a dead transport");
}

/// R2-H07: the same violation path when the greeting is still pending —
/// the connect promise is rejected with the violation error, not left to
/// hang until the greeting timeout.
#[test]
fn oversize_line_violation_rejects_pending_greeting() {
    use vb_qmp::session::MAX_LINE_LEN;

    let state = state_with(vec![]);
    let mut c = client(state.clone());
    c.connect(0);
    let ev = c.pump(0);
    assert_eq!(c.phase(), ClientPhase::TransportUp, "attempt must connect");
    assert!(!ev.greeting, "greeting still pending");

    // First data on the socket is already a protocol violation
    // (unterminated line past MAX_LINE_LEN): no greeting, no negotiation —
    // the pending greeting is rejected.
    let oversized = "x".repeat(MAX_LINE_LEN + 1024);
    state.borrow_mut().reads.push(Ok(Some(oversized)));
    let ev = c.pump(0);
    assert_eq!(c.phase(), ClientPhase::Disconnected);
    let violation = ev.greeting_rejected.expect("pending greeting must be rejected");
    assert!(
        violation.message().contains("line"),
        "rejection must name the violation: {}",
        violation.message()
    );
    assert_eq!(state.borrow().close_calls, 1);
    assert_eq!(state.borrow().reads_after_close, 0);
}