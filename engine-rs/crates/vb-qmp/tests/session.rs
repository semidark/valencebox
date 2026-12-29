//! Session-model tests mirroring the TS oracle (`sandbox/src/core/qmp.ts`)
//! and its QMP failure cases in `sandbox/test/shutdown.test.ts`
//! `testQmpFailures` (:46-75). No sockets, no QEMU: the session is driven
//! directly (chunk feeds, fake clock, teardown calls), which is exactly the
//! transport-independent contract this crate models.
//!
//! Beyond the TS-modeled behavior this suite also pins the two fail-closed
//! deviations: the W4-1 capability-negotiation gate and the M-11 line-length
//! cap (see the session module docs).

use vb_model::json::{parse, Value};
use vb_qmp::session::{
    MAX_LINE_LEN, NEGOTIATION_COMMAND, PendingCommand, QmpSession, SessionError, Settled,
    SubmitResult,
};

const GREETING: &str = "{\"QMP\":{\"version\":{\"qmp\":{\"minor\":11}}}}\n";

/// The successful `qmp_capabilities` reply for the negotiation command
/// submitted as id `id`.
fn nego_reply(id: &str) -> String {
    format!("{{\"return\":{{}},\"id\":\"{id}\"}}\n")
}

/// A session with the transport up, the greeting consumed AND the capability
/// negotiation completed (clock at 0). The negotiation consumes command id
/// "1", so ordinary commands start at "2".
fn established() -> QmpSession {
    let mut s = greeted();
    match s.negotiate(5_000).unwrap() {
        SubmitResult::Send { command } => assert_eq!(command.id, "1"),
        SubmitResult::Queued { command } => panic!("expected send, got queued: {command:?}"),
    }
    let out = s.feed(&nego_reply("1"));
    assert!(out.negotiated);
    assert!(s.negotiated());
    s
}

/// A session with the transport up and the greeting consumed, but NOT yet
/// negotiated (W4-1: ordinary commands are refused until `established`).
fn greeted() -> QmpSession {
    let mut s = QmpSession::new();
    s.set_time(0);
    s.transport_established(100);
    let out = s.feed(GREETING);
    assert!(out.greeting);
    assert!(out.events.is_empty() && out.settled.is_empty() && out.to_write.is_empty());
    s
}

/// Submit as the first in-flight command; panics if it queues.
fn first(s: &mut QmpSession, cmd: &str, timeout_ms: u64) -> PendingCommand {
    match s.submit(cmd, None, timeout_ms).unwrap() {
        SubmitResult::Send { command } => command,
        SubmitResult::Queued { command } => panic!("expected send, got queued: {command:?}"),
    }
}

/// Submit expecting the FIFO queue; panics if it became in flight.
fn queued(s: &mut QmpSession, cmd: &str, timeout_ms: u64) -> PendingCommand {
    match s.submit(cmd, None, timeout_ms).unwrap() {
        SubmitResult::Queued { command } => command,
        SubmitResult::Send { command } => panic!("expected queued, got send: {command:?}"),
    }
}

fn err_of(settled: &Settled) -> &SessionError {
    match settled {
        Settled::Err { error, .. } => error,
        other => panic!("expected Err, got {other:?}"),
    }
}

fn ok_of(settled: &Settled) -> (&str, Option<&Value>) {
    match settled {
        Settled::Ok { id, ret } => (id, ret.as_ref()),
        other => panic!("expected Ok, got {other:?}"),
    }
}

// ---------------------------------------------------------------- framing

#[test]
fn fragmented_chunks_buffer_until_newline() {
    let mut s = established();
    let cmd = first(&mut s, "query-status", 5_000);
    assert_eq!(cmd.id, "2");
    assert_eq!(cmd.request, "{\"execute\":\"query-status\",\"id\":\"2\"}\n");
    // The reply arrives in three chunks: nothing settles until '\n' lands.
    let out = s.feed("{\"return\":{\"running\":");
    assert!(out.settled.is_empty());
    let out = s.feed("true},\"id\":\"2\"");
    assert!(out.settled.is_empty());
    let out = s.feed("}\n");
    assert_eq!(
        out.settled,
        vec![Settled::Ok {
            id: "2".into(),
            ret: Some(parse("{\"running\":true}").unwrap()),
        }]
    );
    // A fragmented greeting likewise completes only on the newline.
    let mut s2 = QmpSession::new();
    s2.set_time(0);
    s2.transport_established(100);
    let out = s2.feed("{\"QMP\":");
    assert!(!out.greeting);
    let out = s2.feed("{\"version\":{}}}");
    assert!(!out.greeting);
    let out = s2.feed("\n");
    assert!(out.greeting);
}

#[test]
fn coalesced_lines_process_in_order() {
    let mut s = established();
    first(&mut s, "query-status", 5_000);
    let b = queued(&mut s, "query-balloon", 5_000);
    // One chunk carries an event, the settlement of "2", and b's promotion.
    let out = s.feed("{\"event\":\"SHUTDOWN\"}\n{\"return\":{},\"id\":\"2\"}\n");
    assert_eq!(out.events, vec![Value::Str("SHUTDOWN".into())]);
    assert_eq!(out.settled.len(), 1);
    assert_eq!(out.to_write, vec![b.request]);
    // Settle b in a later chunk.
    let out = s.feed("{\"return\":{\"actual\":123},\"id\":\"3\"}\n");
    let (id, ret) = ok_of(&out.settled[0]);
    assert_eq!(id, "3");
    assert_eq!(ret, Some(&parse("{\"actual\":123}").unwrap()));
    assert!(out.to_write.is_empty());
}

#[test]
fn malformed_and_blank_lines_are_skipped() {
    let mut s = established();
    first(&mut s, "query-status", 5_000);
    // Blank/whitespace lines, malformed JSON, and valid JSON that is not a
    // reply/greeting/event: all ignored without corrupting the buffer.
    let out = s.feed("\n   \n\t\n{oops\n{}\n[1,2]\nnull\n42\n");
    assert!(out.settled.is_empty() && out.events.is_empty() && !out.greeting);
    // Correlation still works afterwards.
    let out = s.feed("{\"return\":\"ok\",\"id\":\"2\"}\n");
    let (id, ret) = ok_of(&out.settled[0]);
    assert_eq!(id, "2");
    assert_eq!(ret, Some(&Value::Str("ok".into())));
    // A line that is a complete JSON value but lacks every field is inert.
    let out = s.feed("{}\n");
    assert!(out.settled.is_empty());
}

#[test]
fn crlf_line_endings_frame_on_lf() {
    let mut s = established();
    first(&mut s, "query-status", 5_000);
    // TS splits on "\n" only; a trailing "\r" is removed by the line trim.
    let out = s.feed("{\"return\":\"x\",\"id\":\"2\"}\r\n");
    let (id, ret) = ok_of(&out.settled[0]);
    assert_eq!(id, "2");
    assert_eq!(ret, Some(&Value::Str("x".into())));
}

// ------------------------------------------------- greeting/event precedence

#[test]
fn greeting_precedes_events_and_is_consumed_once() {
    let mut s = QmpSession::new();
    s.set_time(0);
    s.transport_established(100);
    assert!(s.connected());
    // Connected before the greeting (TS gates execute on the socket): the
    // negotiation command is accepted pre-greeting — the W4-1 gate only
    // requires the transport, and real QEMU answers qmp_capabilities
    // immediately after the greeting.
    let cmd = match s.negotiate(5_000).unwrap() {
        SubmitResult::Send { command } => command,
        SubmitResult::Queued { command } => panic!("expected send, got queued: {command:?}"),
    };
    // A message carrying both QMP and event fields is a greeting only
    // (TS checks msg.QMP first and returns).
    let out = s.feed("{\"QMP\":{},\"event\":\"GUEST_START\"}\n");
    assert!(out.greeting);
    assert!(out.events.is_empty());
    // The pre-greeting submission settles normally afterwards, and the
    // session becomes negotiated.
    let out = s.feed("{\"return\":{},\"id\":\"1\"}\n");
    assert_eq!(out.settled.len(), 1);
    assert!(out.negotiated);
    assert_eq!(out.settled[0], Settled::Ok { id: "1".into(), ret: Some(Value::Obj(vec![])) });
    let _ = cmd;
    // A plain event is emitted.
    let out = s.feed("{\"event\":\"GUEST_START\"}\n");
    assert_eq!(out.events, vec![Value::Str("GUEST_START".into())]);
    assert!(!out.greeting);
    // A duplicate greeting after the first is consumed silently.
    let out = s.feed(GREETING);
    assert!(!out.greeting);
    // A falsy QMP field is not a greeting.
    let out = s.feed("{\"QMP\":null}\n");
    assert!(!out.greeting);
}

#[test]
fn event_wins_over_reply_correlation() {
    let mut s = established();
    first(&mut s, "query-status", 5_000);
    // TS checks msg.event before reply correlation: even an id-matching
    // event-shaped line is emitted, never settled.
    let out = s.feed("{\"event\":\"x\",\"return\":1,\"id\":\"2\"}\n");
    assert_eq!(out.events, vec![Value::Str("x".into())]);
    assert!(out.settled.is_empty());
    // The real reply still settles.
    let out = s.feed("{\"return\":{},\"id\":\"2\"}\n");
    assert_eq!(out.settled.len(), 1);
}

#[test]
fn empty_event_field_falls_through_to_reply() {
    let mut s = established();
    first(&mut s, "query-status", 5_000);
    // `if (msg.event)` — a falsy event field falls through to reply handling.
    let out = s.feed("{\"event\":\"\",\"return\":1,\"id\":\"2\"}\n");
    assert!(out.events.is_empty());
    let (id, ret) = ok_of(&out.settled[0]);
    assert_eq!(id, "2");
    assert_eq!(ret, Some(&Value::Number(1.0)));
}

// ------------------------------------------------------------- id correlation

#[test]
fn reply_ids_correlate_exactly() {
    let mut s = established();
    first(&mut s, "query-status", 5_000);
    // Wrong id: ignored (mirrors shutdown.test.ts:67-69).
    let out = s.feed("{\"return\":\"wrong\",\"id\":\"unrelated\"}\n");
    assert!(out.settled.is_empty());
    // A numeric JSON id never matches the string id (TS strict !==).
    let out = s.feed("{\"return\":\"also wrong\",\"id\":2}\n");
    assert!(out.settled.is_empty());
    // Missing id: ignored.
    let out = s.feed("{\"return\":\"also wrong\"}\n");
    assert!(out.settled.is_empty());
    // Exact string id settles.
    let out = s.feed("{\"return\":\"correct\",\"id\":\"2\"}\n");
    let (id, ret) = ok_of(&out.settled[0]);
    assert_eq!(id, "2");
    assert_eq!(ret, Some(&Value::Str("correct".into())));
    // A stale duplicate of the settled id is ignored (nothing pending).
    let out = s.feed("{\"return\":\"stale\",\"id\":\"2\"}\n");
    assert!(out.settled.is_empty());
    // The id sequence continues from the shared counter.
    let next = first(&mut s, "query-balloon", 5_000);
    assert_eq!(next.id, "3");
}

// ------------------------------------------- single in flight + FIFO queue

#[test]
fn single_inflight_with_fifo_queue_and_promotion() {
    let mut s = established();
    // Three submissions: first in flight, the rest queue in order.
    let a = first(&mut s, "query-status", 5_000);
    let args = parse(r#"{"value":1048576}"#).unwrap();
    let b = match s.submit("query-balloon", Some(&args), 5_000).unwrap() {
        SubmitResult::Queued { command } => command,
        SubmitResult::Send { .. } => panic!("b must queue"),
    };
    let c = queued(&mut s, "query-block", 5_000);
    assert_eq!(a.id, "2");
    assert_eq!(a.request, "{\"execute\":\"query-status\",\"id\":\"2\"}\n");
    assert_eq!(a.deadline_ms, 5_000);
    assert_eq!(a.cmd, "query-status");
    assert_eq!(a.timeout_ms, 5_000);
    assert_eq!(b.request, "{\"execute\":\"query-balloon\",\"arguments\":{\"value\":1048576},\"id\":\"3\"}\n");
    assert_eq!(c.request, "{\"execute\":\"query-block\",\"id\":\"4\"}\n");
    // Each settlement promotes exactly the next queued command.
    let out = s.feed("{\"return\":{},\"id\":\"2\"}\n");
    assert_eq!(out.to_write, vec![b.request.clone()]);
    let out = s.feed("{\"return\":{},\"id\":\"3\"}\n");
    assert_eq!(out.to_write, vec![c.request.clone()]);
    let out = s.feed("{\"return\":{},\"id\":\"4\"}\n");
    assert!(out.to_write.is_empty());
    // After the queue drains, a new submission is in flight again.
    let d = first(&mut s, "query-status", 5_000);
    assert_eq!(d.id, "5");
}

#[test]
fn absent_return_resolves_none() {
    let mut s = established();
    first(&mut s, "query-status", 5_000);
    // TS resolves msg["return"], which is undefined when the field is absent.
    let out = s.feed("{\"id\":\"2\"}\n");
    let (id, ret) = ok_of(&out.settled[0]);
    assert_eq!(id, "2");
    assert_eq!(ret, None);
    // An explicit JSON null resolves Some(Null).
    first(&mut s, "query-balloon", 5_000);
    let out = s.feed("{\"return\":null,\"id\":\"3\"}\n");
    let (id, ret) = ok_of(&out.settled[0]);
    assert_eq!(id, "3");
    assert_eq!(ret, Some(&Value::Null));
}

// ------------------------------------------------------------- error replies

#[test]
fn error_reply_rejects_and_still_promotes_queue() {
    let mut s = established();
    first(&mut s, "query-status", 5_000);
    let b = queued(&mut s, "query-balloon", 5_000);
    let out = s.feed(
        "{\"error\":{\"class\":\"CommandNotFound\",\"desc\":\"No such command\"},\"id\":\"2\"}\n",
    );
    assert_eq!(
        out.settled,
        vec![Settled::Err {
            id: "2".into(),
            error: SessionError::Qmp {
                class: "CommandNotFound".into(),
                desc: "No such command".into(),
            },
        }]
    );
    assert_eq!(
        err_of(&out.settled[0]).message(),
        "QMP error: CommandNotFound — No such command"
    );
    // The queue is promoted after an error settlement too (TS settles
    // first, then promotes regardless of outcome).
    assert_eq!(out.to_write, vec![b.request]);
}

#[test]
fn degenerate_error_shapes_match_ts_template_stringification() {
    let mut s = established();
    // A falsy error field falls through to resolve (`if (msg.error)`).
    first(&mut s, "query-status", 5_000);
    let out = s.feed("{\"error\":false,\"return\":\"fine\",\"id\":\"2\"}\n");
    let (id, ret) = ok_of(&out.settled[0]);
    assert_eq!(id, "2");
    assert_eq!(ret, Some(&Value::Str("fine".into())));
    // A truthy error object without class/desc stringifies them as
    // "undefined", exactly like the TS template literal.
    let c = first(&mut s, "query-block", 5_000);
    let out = s.feed("{\"error\":{},\"id\":\"3\"}\n");
    assert_eq!(
        err_of(&out.settled[0]).message(),
        "QMP error: undefined — undefined"
    );
    // A truthy non-object error behaves the same.
    let d = first(&mut s, "query-status", 5_000);
    let out = s.feed("{\"error\":\"boom\",\"id\":\"4\"}\n");
    assert_eq!(err_of(&out.settled[0]).message(), "QMP error: undefined — undefined");
    let _ = (c, d);
}

// -------------------------------------------------- capability negotiation

#[test]
fn commands_are_refused_until_negotiation_completes() {
    // W4-1 regression: the session enforces real QEMU's rule that every
    // command except qmp_capabilities is rejected pre-negotiation.
    let mut s = greeted();
    assert!(!s.negotiated());
    assert_eq!(
        s.submit("query-status", None, 100).unwrap_err(),
        SessionError::NotNegotiated
    );
    assert_eq!(
        SessionError::NotNegotiated.message(),
        "QMP capabilities not negotiated (send qmp_capabilities first)"
    );
    // The negotiation command itself is accepted.
    let cmd = match s.negotiate(5_000).unwrap() {
        SubmitResult::Send { command } => command,
        SubmitResult::Queued { command } => panic!("expected send, got queued: {command:?}"),
    };
    assert_eq!(cmd.cmd, NEGOTIATION_COMMAND);
    assert_eq!(cmd.id, "1");
    assert_eq!(cmd.request, "{\"execute\":\"qmp_capabilities\",\"id\":\"1\"}\n");
    // Still unnegotiated while the negotiation reply is outstanding.
    assert_eq!(s.submit("query-status", None, 100).unwrap_err(), SessionError::NotNegotiated);
    // An error reply leaves the session unnegotiated (fail-closed).
    let out = s.feed(
        "{\"error\":{\"class\":\"GenericError\",\"desc\":\"nope\"},\"id\":\"1\"}\n",
    );
    assert!(!out.negotiated);
    assert!(!s.negotiated());
    assert_eq!(s.submit("query-status", None, 100).unwrap_err(), SessionError::NotNegotiated);
    // A successful reply negotiates the session and reports it via the feed.
    match s.negotiate(5_000).unwrap() {
        SubmitResult::Send { command } => assert_eq!(command.id, "2"),
        SubmitResult::Queued { command } => panic!("expected send, got queued: {command:?}"),
    }
    let out = s.feed(&nego_reply("2"));
    assert!(out.negotiated);
    assert!(s.negotiated());
    // Ordinary commands now flow.
    let q = first(&mut s, "query-status", 5_000);
    assert_eq!(q.id, "3");
    // A duplicate negotiation after success is allowed (idempotent no-op).
    let dup = s.negotiate(5_000).unwrap();
    assert!(matches!(dup, SubmitResult::Queued { .. }));
}

#[test]
fn negotiation_survives_as_pre_greeting_command_and_resets_on_replacement() {
    // The negotiation may be submitted before the greeting arrives (the
    // gate only requires the transport), and a transport replacement always
    // requires a fresh negotiation (W4-1).
    let mut s = established();
    assert!(s.negotiated());
    let replaced = s.transport_established(100);
    assert_eq!(replaced.error.message(), "QMP connection replaced");
    assert!(!s.negotiated());
    assert_eq!(s.submit("query-status", None, 100).unwrap_err(), SessionError::NotNegotiated);
    let out = s.feed(GREETING);
    assert!(out.greeting);
    assert!(!s.negotiated());
    match s.negotiate(5_000).unwrap() {
        SubmitResult::Send { command } => assert_eq!(command.id, "2"),
        SubmitResult::Queued { command } => panic!("expected send, got queued: {command:?}"),
    }
    let out = s.feed(&nego_reply("2"));
    assert!(out.negotiated);
}

// ------------------------------------------------------------- line cap

#[test]
fn oversized_unterminated_line_fails_closed() {
    // M-11 regression: an unterminated line beyond MAX_LINE_LEN is a
    // protocol violation — the session drops its buffer, rejects everything
    // outstanding and disconnects instead of buffering without bound.
    let mut s = established();
    first(&mut s, "query-status", 5_000); // id 2 in flight
    let junk = "x".repeat(MAX_LINE_LEN + 1);
    let out = s.feed(&junk);
    let overflow = SessionError::LineOverflow { len: MAX_LINE_LEN + 1, cap: MAX_LINE_LEN };
    assert_eq!(out.violation, Some(overflow.clone()));
    assert_eq!(
        out.rejected,
        vec![Settled::Err { id: "2".into(), error: overflow.clone() }]
    );
    assert!(!out.greeting_rejected);
    assert_eq!(
        overflow.message(),
        format!("QMP line exceeded {MAX_LINE_LEN} bytes (buffered {})", MAX_LINE_LEN + 1)
    );
    assert!(!s.connected());
    assert_eq!(s.protocol_violation(), Some(&overflow));
    // The buffer was dropped and the session is dead: later feeds are no-ops.
    let out = s.feed("{\"return\":{},\"id\":\"2\"}\n");
    assert!(out.settled.is_empty());
    assert_eq!(s.submit("query-status", None, 100).unwrap_err(), SessionError::NotConnected);
}

#[test]
fn oversized_line_detected_across_chunks_and_greeting_rejected() {
    // The cap applies to the accumulated buffer, not a single chunk, and a
    // still-pending greeting is rejected by the violation teardown.
    let mut s = QmpSession::new();
    s.set_time(0);
    s.transport_established(10_000);
    let chunk = "y".repeat(MAX_LINE_LEN / 2);
    let out = s.feed(&chunk);
    assert!(out.violation.is_none());
    let out = s.feed(&chunk); // exactly MAX_LINE_LEN — at the cap, not over
    assert!(out.violation.is_none());
    let out = s.feed("z"); // one over the cap, still no newline
    assert!(matches!(
        out.violation,
        Some(SessionError::LineOverflow { len, cap })
            if len == MAX_LINE_LEN + 1 && cap == MAX_LINE_LEN
    ));
    assert!(out.greeting_rejected);
    assert!(out.rejected.is_empty());
    assert!(!s.connected());
}

#[test]
fn complete_lines_are_not_capped() {
    // The cap bounds only the *unterminated* remainder: a complete line
    // longer than the cap still frames and parses normally.
    let mut s = established();
    first(&mut s, "query-status", 5_000);
    let pad = " ".repeat(MAX_LINE_LEN);
    let out = s.feed(&format!("{pad}{{\"return\":{{}},\"id\":\"2\"}}\n"));
    assert!(out.violation.is_none());
    assert_eq!(out.settled.len(), 1);
    assert!(s.connected());
}

#[test]
fn oversized_remainder_after_a_valid_line_is_caught() {
    // A chunk whose last complete line is followed by unterminated junk:
    // framing drains the line (settling normally) and the cap catches the
    // remainder in the SAME feed — no follow-up chunk is required.
    let mut s = established();
    first(&mut s, "query-status", 5_000);
    let junk = "z".repeat(MAX_LINE_LEN + 1);
    let out = s.feed(&format!("{{\"return\":{{}},\"id\":\"2\"}}\n{junk}"));
    assert_eq!(out.settled.len(), 1);
    assert!(matches!(
        out.violation,
        Some(SessionError::LineOverflow { len, cap })
            if len == MAX_LINE_LEN + 1 && cap == MAX_LINE_LEN
    ));
    assert!(!s.connected());
    assert!(s.protocol_violation().is_some());
}

#[test]
fn violation_and_negotiation_reset_on_transport_replacement() {
    let mut s = established();
    let junk = "x".repeat(MAX_LINE_LEN + 1);
    let out = s.feed(&junk);
    assert!(out.violation.is_some());
    assert!(s.protocol_violation().is_some());
    // A fresh transport clears the sticky violation and restarts negotiation.
    s.transport_established(100);
    assert!(s.protocol_violation().is_none());
    assert!(!s.negotiated());
    assert_eq!(s.submit("query-status", None, 100).unwrap_err(), SessionError::NotNegotiated);
}

// ------------------------------------------------------------------ timeouts

#[test]
fn command_timeout_rejects_pending_and_queued() {
    let mut s = established();
    let a = first(&mut s, "query-status", 100);
    let b = queued(&mut s, "query-balloon", 500);
    // Before the deadline nothing expires.
    s.set_time(99);
    assert!(s.expire_timeouts().is_none());
    // At the deadline the earliest command timeout fires and tears the
    // session down: every outstanding command is rejected (shutdown.test.ts
    // "timeout" mode: pending + queued both rejected, connected false).
    s.set_time(100);
    let cleanup = s.expire_timeouts().unwrap();
    // TS cleanup rejects every outstanding command with the *same* error —
    // the one whose timer fired (here: the in-flight command's).
    let fired = SessionError::CommandTimeout {
        cmd: "query-status".into(),
        timeout_ms: 100,
    };
    assert_eq!(cleanup.error, fired);
    assert_eq!(
        cleanup.rejected,
        vec![
            Settled::Err { id: "2".into(), error: fired.clone() },
            Settled::Err { id: "3".into(), error: fired.clone() },
        ]
    );
    assert_eq!(err_of(&cleanup.rejected[0]).message(), "QMP query-status timed out after 100ms");
    assert_eq!(err_of(&cleanup.rejected[1]).message(), "QMP query-status timed out after 100ms");
    assert!(!cleanup.greeting_rejected);
    assert!(!s.connected());
    // After teardown, submissions are refused.
    assert_eq!(
        s.submit("query-status", None, 100).unwrap_err(),
        SessionError::NotConnected
    );
    let _ = (a, b);
}

#[test]
fn queued_command_deadline_starts_at_submit() {
    let mut s = established();
    // a has a long deadline; b (queued) has a short one. TS arms every
    // command's timer at submit, so a queued command can expire while the
    // in-flight command is still waiting.
    first(&mut s, "query-status", 10_000);
    let b = queued(&mut s, "query-balloon", 50);
    s.set_time(60);
    let cleanup = s.expire_timeouts().unwrap();
    // Any expiry tears the session down (cleanup rejects everything).
    assert_eq!(cleanup.rejected.len(), 2);
    assert_eq!(
        cleanup.error,
        SessionError::CommandTimeout {
            cmd: "query-balloon".into(),
            timeout_ms: 50
        }
    );
    assert!(!s.connected());
    let _ = b;
}

#[test]
fn greeting_timeout_rejects_connection() {
    let mut s = QmpSession::new();
    s.set_time(0);
    s.transport_established(100);
    assert!(s.connected());
    // shutdown.test.ts: missing greeting -> "greeting timeout", connected false.
    s.set_time(100);
    let cleanup = s.expire_timeouts().unwrap();
    assert!(cleanup.greeting_rejected);
    assert_eq!(cleanup.error, SessionError::GreetingTimeout);
    assert_eq!(cleanup.error.message(), "QMP greeting timeout");
    assert!(cleanup.rejected.is_empty());
    assert!(!s.connected());
    // A late greeting after the timeout changes nothing.
    let out = s.feed(GREETING);
    assert!(!out.greeting);
    // The greeting timer is disarmed; extending time changes nothing.
    s.set_time(10_000);
    assert!(s.expire_timeouts().is_none());
}

#[test]
fn earliest_deadline_wins_and_cleanup_rejects_greeting_too() {
    let mut s = QmpSession::new();
    s.set_time(0);
    s.transport_established(1_000);
    // The greeting never arrives; the command deadline (50) elapses before
    // the greeting deadline (1000). TS cleanup rejects the pending greeting
    // with the same error as the commands. The pre-greeting command must be
    // the negotiation command (W4-1 gate): ordinary commands are refused
    // pre-negotiation, and pre-greeting is a fortiori pre-negotiation.
    s.negotiate(50).unwrap();
    s.set_time(60);
    let cleanup = s.expire_timeouts().unwrap();
    assert_eq!(
        cleanup.error,
        SessionError::CommandTimeout {
            cmd: NEGOTIATION_COMMAND.into(),
            timeout_ms: 50
        }
    );
    assert!(cleanup.greeting_rejected);
    assert_eq!(cleanup.rejected.len(), 1);
    // After the teardown the greeting deadline is disarmed.
    s.set_time(2_000);
    assert!(s.expire_timeouts().is_none());
}

#[test]
fn settled_commands_never_expire() {
    let mut s = established();
    first(&mut s, "query-status", 50);
    s.feed("{\"return\":{},\"id\":\"2\"}\n");
    // The settled command's timer is cleared (TS clearTimeout); a later
    // clock past its old deadline changes nothing.
    s.set_time(10_000);
    assert!(s.expire_timeouts().is_none());
}

// ---------------------------------------------------------------- teardown

#[test]
fn disconnect_rejects_everything() {
    let mut s = established();
    first(&mut s, "query-status", 5_000);
    let b = queued(&mut s, "query-balloon", 5_000);
    // shutdown.test.ts "disconnect" mode: pending + queued rejected,
    // connected false.
    let cleanup = s.disconnect();
    let expected = SessionError::Transport("QMP disconnected".into());
    assert_eq!(cleanup.error, expected);
    assert!(!cleanup.greeting_rejected);
    assert_eq!(
        cleanup.rejected,
        vec![
            Settled::Err { id: "2".into(), error: expected.clone() },
            Settled::Err { id: "3".into(), error: expected.clone() },
        ]
    );
    assert!(!s.connected());
    assert_eq!(s.submit("query-status", None, 100).unwrap_err(), SessionError::NotConnected);
    // Feeding the dead transport is a no-op (TS guards socket identity).
    let out = s.feed(GREETING);
    assert!(out.events.is_empty() && out.settled.is_empty() && !out.greeting);
    let _ = b;
}

#[test]
fn disconnect_while_awaiting_greeting_rejects_connect() {
    let mut s = QmpSession::new();
    s.set_time(0);
    s.transport_established(100);
    let cleanup = s.disconnect();
    assert!(cleanup.greeting_rejected);
    assert_eq!(cleanup.error.message(), "QMP disconnected");
    assert!(!s.connected());
}

#[test]
fn transport_failed_rejects_with_reason() {
    let mut s = established();
    first(&mut s, "query-status", 5_000);
    let b = queued(&mut s, "query-balloon", 5_000);
    // shutdown.test.ts "close" mode: the peer goes away -> rejection.
    let cleanup = s.transport_failed(SessionError::Transport("QMP connection closed".into()));
    assert_eq!(cleanup.rejected.len(), 2);
    assert!(cleanup.rejected.iter().all(|r| err_of(r).message() == "QMP connection closed"));
    assert!(!s.connected());
    let _ = b;
}

#[test]
fn replacing_transport_rejects_old_work_and_keeps_id_sequence() {
    let mut s = established();
    first(&mut s, "query-status", 5_000);
    let b = queued(&mut s, "query-balloon", 5_000);
    // The caller reconnects: old in-flight + queued work is rejected with
    // "QMP connection replaced" (TS tryConnect -> cleanup).
    let replaced = s.transport_established(100);
    assert_eq!(replaced.error.message(), "QMP connection replaced");
    assert_eq!(replaced.rejected.len(), 2);
    // The buffer was cleared; the new greeting frames cleanly.
    let out = s.feed(GREETING);
    assert!(out.greeting);
    // The id sequence continues across replacements (TS never resets cmdSeq).
    // The replacement also reset negotiation (W4-1), so the next legal
    // command is the fresh negotiation.
    let c = first(&mut s, NEGOTIATION_COMMAND, 5_000);
    assert_eq!(c.id, "4");
    let _ = b;
}

// ------------------------------------------------------------- error surface

#[test]
fn session_error_messages_match_ts() {
    assert_eq!(SessionError::NotConnected.message(), "QMP not connected");
    assert_eq!(SessionError::Transport("boom".into()).message(), "boom");
    assert_eq!(SessionError::GreetingTimeout.message(), "QMP greeting timeout");
    assert_eq!(
        SessionError::CommandTimeout { cmd: "query-status".into(), timeout_ms: 5_000 }.message(),
        "QMP query-status timed out after 5000ms"
    );
    assert_eq!(
        SessionError::Qmp { class: "GenericError".into(), desc: "Device 'foo' not found".into() }
            .message(),
        "QMP error: GenericError — Device 'foo' not found"
    );
    // The two fail-closed gates (no TS counterpart).
    assert_eq!(
        SessionError::NotNegotiated.message(),
        "QMP capabilities not negotiated (send qmp_capabilities first)"
    );
    assert_eq!(
        SessionError::LineOverflow { len: 42, cap: 10 }.message(),
        "QMP line exceeded 10 bytes (buffered 42)"
    );
}

#[test]
fn feed_is_noop_while_disconnected() {
    let mut s = QmpSession::new();
    s.set_time(0);
    // Never established: chunks are ignored entirely (no buffering side
    // effects leak into a later connection).
    let out = s.feed(GREETING);
    assert!(!out.greeting);
    s.transport_established(100);
    let out = s.feed(GREETING);
    assert!(out.greeting);
}

#[test]
fn submit_before_transport_is_refused() {
    let mut s = QmpSession::new();
    assert!(!s.connected());
    assert_eq!(
        s.submit("query-status", None, 100).unwrap_err(),
        SessionError::NotConnected
    );
    // Even a greeting cannot smuggle the session into a connected state.
    let out = s.feed(GREETING);
    assert!(!out.greeting);
}
