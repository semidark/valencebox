//! QMP session state machine — transport-independent.
//!
//! Behavioral oracle: `sandbox/src/core/qmp.ts` (`QmpClient`), specifically
//! `execute` (:107-128), `onData`/`processMessage` (:130-192) and `cleanup`
//! (:73-90), plus the QMP failure cases in `sandbox/test/shutdown.test.ts`
//! `testQmpFailures` (:46-75: pending/queued rejection on transport close,
//! client disconnect and command timeout; greeting timeout; reply-id
//! correlation).
//!
//! The TS client owns a `net.Socket`. This session deliberately does not: it
//! is a pure state machine driven by the caller, which owns the transport
//! (TCP/Unix socket/QMP chardev) and the clock. The caller:
//!
//! 1. calls [`QmpSession::transport_established`] when the transport comes
//!    up (mirrors `tryConnect`, including the "QMP connection replaced"
//!    cleanup of any previous state);
//! 2. writes [`PendingCommand::request`] to the transport when [`submit`]
//!    returns [`SubmitResult::Send`], and whenever a [`FeedOutcome::to_write`]
//!    list promotes a queued command after a settlement;
//! 3. calls [`feed`] for every transport read chunk (NDJSON framing);
//! 4. advances the clock with [`set_time`] and calls
//!    [`expire_timeouts`] from its timer loop (the TS equivalent of the
//!    `setTimeout` timers in `execute`/`tryConnect`);
//! 5. reacts to transport close/error with [`transport_failed`] and to local
//!    teardown with [`disconnect`].
//!
//! Every teardown path (greeting timeout, command timeout, transport close,
//! local disconnect, connection replacement) rejects a pending greeting, the
//! in-flight command and every queued command with one error — exactly as TS
//! `cleanup` does.
//!
//! Documented deviations/limits:
//!   - No `generation` counter: the TS `connectRetry` retry-loop coordination
//!     is caller-side transport logic and is not modelled here.
//!   - [`feed`] takes `&str`; UTF-8 disposition of raw bytes is the
//!     transport adapter's job (TS relies on Node `setEncoding("utf8")`).
//!   - Deadlines are checked when the caller calls `expire_timeouts`
//!     (caller-driven clock), not by a runtime timer wheel.
//!   - `str::trim` is used for line trimming; it differs from JS `String.trim`
//!     only for exotic whitespace such as U+FEFF, which QEMU never sends.
//!   - **Capability negotiation (W4-1, deliberate deviation):** the TS client
//!     gates `execute` on the socket only, so a command submitted before
//!     `qmp_capabilities` was written to QEMU and silently rejected there.
//!     This session instead refuses every command except
//!     [`NEGOTIATION_COMMAND`] until the `qmp_capabilities` reply settles
//!     successfully ([`SessionError::NotNegotiated`], [`QmpSession::negotiated`],
//!     [`FeedOutcome::negotiated`]) — fail-closed at the submit boundary
//!     instead of a rejection lost on the wire. Real QEMU enforces exactly
//!     this rule pre-negotiation.
//!   - **Line-length cap (M-11, deliberate deviation):** an unterminated
//!     NDJSON line longer than [`MAX_LINE_LEN`] is a protocol violation: the
//!     session drops its buffer, rejects everything outstanding with
//!     [`SessionError::LineOverflow`] and disconnects (fail-closed) instead
//!     of buffering without bound. The caller observes
//!     [`FeedOutcome::violation`] and must tear the transport down.

use alloc::collections::VecDeque;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use vb_model::json::{parse, Value};

use crate::wire;

/// The command that completes QMP capability negotiation. Real QEMU rejects
/// every other command until it settles successfully (W4-1); the session
/// enforces the same rule locally.
pub const NEGOTIATION_COMMAND: &str = "qmp_capabilities";

/// Maximum bytes the session buffers for a single unterminated NDJSON line
/// (M-11). QMP messages are small (greeting, events, replies — a few KiB at
/// most); a peer streaming more than this without a `\n` is a protocol
/// violation, and the session fails closed instead of growing without bound.
pub const MAX_LINE_LEN: usize = 1024 * 1024;

/// Why a command, greeting or connection was rejected. Message text mirrors
/// the TS `Error` messages verbatim (see [`SessionError::message`]) except for
/// the two fail-closed gates added here ([`SessionError::NotNegotiated`],
/// [`SessionError::LineOverflow`]), which have no TS counterpart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionError {
    /// [`submit`] called while the session is not connected (TS:
    /// "QMP not connected", `qmp.ts:108`).
    NotConnected,
    /// A command other than [`NEGOTIATION_COMMAND`] was submitted before the
    /// capability negotiation completed (W4-1): real QEMU rejects every
    /// command pre-negotiation, so the session refuses it locally instead of
    /// sending a command whose rejection would be silently dropped.
    NotNegotiated,
    /// The transport went away or was replaced; carries the reason text the
    /// caller observed (TS: "QMP connection closed" from the socket `close`
    /// handler, "QMP connection replaced" from `tryConnect`, "QMP
    /// disconnected" from `disconnect`, or the socket `error` message).
    Transport(String),
    /// The greeting deadline elapsed before any QMP greeting arrived
    /// (TS: "QMP greeting timeout", `qmp.ts:63`).
    GreetingTimeout,
    /// A command deadline elapsed (TS: `QMP <cmd> timed out after
    /// <timeoutMs>ms`, `qmp.ts:118`).
    CommandTimeout {
        /// Command name as submitted.
        cmd: String,
        /// The per-command timeout in ms as submitted.
        timeout_ms: u64,
    },
    /// QMP replied with an error object (TS: `qmp.ts:181-182`).
    Qmp {
        /// The `error.class` field ("undefined" if the oracle would see one).
        class: String,
        /// The `error.desc` field ("undefined" if the oracle would see one).
        desc: String,
    },
    /// A single NDJSON line exceeded [`MAX_LINE_LEN`] without a terminator
    /// (M-11): the session dropped its buffer and rejected everything
    /// outstanding. The connection is a protocol violation; the caller must
    /// tear the transport down.
    LineOverflow {
        /// Buffered bytes when the cap was crossed.
        len: usize,
        /// The cap ([`MAX_LINE_LEN`]).
        cap: usize,
    },
}

impl SessionError {
    /// The message text, identical to the TS oracle's `Error.message` for the
    /// TS-modeled variants.
    pub fn message(&self) -> String {
        match self {
            SessionError::NotConnected => "QMP not connected".to_string(),
            SessionError::NotNegotiated => {
                "QMP capabilities not negotiated (send qmp_capabilities first)".to_string()
            }
            SessionError::Transport(m) => m.clone(),
            SessionError::GreetingTimeout => "QMP greeting timeout".to_string(),
            SessionError::CommandTimeout { cmd, timeout_ms } => {
                alloc::format!("QMP {cmd} timed out after {timeout_ms}ms")
            }
            SessionError::Qmp { class, desc } => wire::error_message(class, desc),
            SessionError::LineOverflow { len, cap } => {
                alloc::format!("QMP line exceeded {cap} bytes (buffered {len})")
            }
        }
    }
}

/// A command accepted by [`QmpSession::submit`]. The caller owns writing
/// [`request`](Self::request) to the transport and may surface
/// [`deadline_ms`](Self::deadline_ms) to its timer loop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingCommand {
    /// Correlation id assigned at submit time: a monotonically increasing
    /// decimal string ("1", "2", …), mirroring TS `String(++this.cmdSeq)`
    /// (`qmp.ts:110`). The sequence never resets, including across
    /// transport replacement.
    pub id: String,
    /// Command name as submitted; kept for timeout diagnostics.
    pub cmd: String,
    /// Per-command timeout in ms as submitted.
    pub timeout_ms: u64,
    /// Absolute deadline (session clock ms): submit time + `timeout_ms`.
    /// TS arms the command timer at submit, so queued commands age while
    /// they wait.
    pub deadline_ms: u64,
    /// The exact request line (with trailing `\n`) to write to the transport.
    pub request: String,
}

/// Outcome of [`QmpSession::submit`]: the session keeps at most one command
/// in flight; later submissions queue (TS `execute` writes only when nothing
/// is pending, `qmp.ts:121-126`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SubmitResult {
    /// The first in-flight command: the caller must write
    /// `command.request` to the transport now.
    Send {
        /// The queued command handle.
        command: PendingCommand,
    },
    /// Queued behind the in-flight command: the caller must NOT write yet.
    /// The exact request line is delivered via [`FeedOutcome::to_write`]
    /// when the in-flight command settles (success or error).
    Queued {
        /// The queued command handle.
        command: PendingCommand,
    },
}

/// A command settled by a reply (only settlement path; teardown rejects via
/// [`Cleanup::rejected`]).
// `PartialEq` only (no `Eq`): the settled `return` value can carry `f64`s.
#[derive(Clone, Debug, PartialEq)]
pub enum Settled {
    /// Resolved with the reply's optional `return` field. `None` means the
    /// field was absent (TS resolves `msg["return"]`, i.e. `undefined`).
    Ok {
        /// Correlation id of the command.
        id: String,
        /// The `return` value when present.
        ret: Option<Value>,
    },
    /// Rejected with the QMP error (TS `qmp.ts:181-182`).
    Err {
        /// Correlation id of the command.
        id: String,
        /// The formatted QMP error.
        error: SessionError,
    },
}

/// What one [`QmpSession::feed`] chunk produced, in processing order.
#[derive(Clone, Debug, Default)]
pub struct FeedOutcome {
    /// A QMP greeting line was consumed (the caller may now resolve its
    /// connect promise). False when no greeting arrived, when the greeting
    /// was already consumed, or when the session is not connected.
    pub greeting: bool,
    /// Event payloads emitted this chunk, in line order. Mirrors TS
    /// `emit("event", msg.event)`, so the payload is the raw JSON value.
    pub events: Vec<Value>,
    /// Commands settled this chunk, in line order (a chunk may carry several
    /// complete lines).
    pub settled: Vec<Settled>,
    /// Request lines the caller must now write to the transport: queued
    /// commands promoted after a settlement (TS `qmp.ts:187-191`).
    pub to_write: Vec<String>,
    /// The [`NEGOTIATION_COMMAND`] settled successfully this chunk: the
    /// session is now negotiated and accepts ordinary commands (W4-1).
    pub negotiated: bool,
    /// A protocol violation was detected this chunk (M-11): the session has
    /// already torn itself down — [`rejected`] and [`greeting_rejected`]
    /// carry what it rejected — and the caller must close the transport.
    ///
    /// [`rejected`]: FeedOutcome::rejected
    /// [`greeting_rejected`]: FeedOutcome::greeting_rejected
    pub violation: Option<SessionError>,
    /// Commands rejected by the teardown that accompanied this chunk, in the
    /// order of [`Cleanup::rejected`] (in-flight first, then FIFO). Only
    /// non-empty when a violation tore the session down mid-`feed`; ordinary
    /// settlements never reject through this field.
    ///
    /// [`Cleanup::rejected`]: Cleanup::rejected
    pub rejected: Vec<Settled>,
    /// True when a still-pending greeting was rejected by the violation
    /// teardown (mirrors [`Cleanup::greeting_rejected`]).
    ///
    /// [`Cleanup::greeting_rejected`]: Cleanup::greeting_rejected
    pub greeting_rejected: bool,
}

/// Result of a teardown: one error rejects everything outstanding, mirroring
/// TS `cleanup` (`qmp.ts:73-90`).
#[derive(Clone, Debug, PartialEq)]
pub struct Cleanup {
    /// The single error every outstanding item was rejected with.
    pub error: SessionError,
    /// True when a greeting was still pending and its connect promise must
    /// be rejected with `error` (TS `greetingReject?.(err)`).
    pub greeting_rejected: bool,
    /// Rejected commands: the in-flight command first, then the queue in
    /// FIFO order (TS `const commands = this.pending ? [this.pending,
    /// ...this.queue] : this.queue`).
    pub rejected: Vec<Settled>,
}

/// The QMP session state machine. See the module docs for the caller-driven
/// loop and the documented deviations from the TS client.
#[derive(Clone, Debug)]
pub struct QmpSession {
    /// TS `connected`: true from transport establishment until teardown.
    connected: bool,
    /// A greeting deadline is active (transport up, no greeting yet).
    awaiting_greeting: bool,
    /// Absolute greeting deadline (session clock ms).
    greeting_deadline_ms: u64,
    /// Partial NDJSON remainder (TS `this.buf`).
    buf: String,
    /// TS `cmdSeq`.
    cmd_seq: u64,
    /// The single in-flight command (TS `pending`).
    pending: Option<PendingCommand>,
    /// FIFO of queued commands (TS `queue`).
    queue: VecDeque<PendingCommand>,
    /// Caller-driven monotonic clock in ms.
    now_ms: u64,
    /// True once the [`NEGOTIATION_COMMAND`] reply settled successfully
    /// (W4-1). Reset by every teardown and transport replacement; a new
    /// transport always requires a new negotiation.
    negotiated: bool,
    /// Sticky protocol violation observed by [`feed`] (M-11). The session has
    /// already torn itself down; the caller must close the transport when it
    /// sees this via [`QmpSession::protocol_violation`].
    violation: Option<SessionError>,
}

impl Default for QmpSession {
    fn default() -> Self {
        Self::new()
    }
}

impl QmpSession {
    /// A fresh, disconnected session with the clock at 0.
    pub fn new() -> Self {
        QmpSession {
            connected: false,
            awaiting_greeting: false,
            greeting_deadline_ms: 0,
            buf: String::new(),
            cmd_seq: 0,
            pending: None,
            queue: VecDeque::new(),
            now_ms: 0,
            negotiated: false,
            violation: None,
        }
    }

    /// Set the monotonic clock (ms). The caller owns the clock; values must
    /// not go backwards.
    pub fn set_time(&mut self, now_ms: u64) {
        self.now_ms = now_ms;
    }

    /// Current clock value (ms).
    pub fn now_ms(&self) -> u64 {
        self.now_ms
    }

    /// TS `connected`: transport up and not torn down. Note this is true
    /// before the greeting arrives (TS gates `execute` on the socket, not on
    /// the greeting), so commands may be submitted while the greeting is
    /// still pending.
    pub fn connected(&self) -> bool {
        self.connected
    }

    /// True once the [`NEGOTIATION_COMMAND`] reply settled successfully on the
    /// current transport (W4-1). Every teardown and transport replacement
    /// resets it: a new transport always requires a new negotiation.
    pub fn negotiated(&self) -> bool {
        self.negotiated
    }

    /// The sticky protocol violation that made the session tear itself down
    /// (M-11), if any. The session is disconnected; the caller must close the
    /// transport. Cleared by the next [`transport_established`].
    ///
    /// [`transport_established`]: QmpSession::transport_established
    pub fn protocol_violation(&self) -> Option<&SessionError> {
        self.violation.as_ref()
    }

    /// Mirror `tryConnect` (`qmp.ts:55-71`): clean up any previous state
    /// (rejecting its outstanding work with "QMP connection replaced"), mark
    /// connected, and arm the greeting deadline. The caller writes nothing
    /// here; the QMP greeting is read via [`feed`].
    ///
    /// The returned [`Cleanup`] carries the replacement's rejections (empty
    /// when there was no previous state).
    pub fn transport_established(&mut self, greeting_timeout_ms: u64) -> Cleanup {
        let replaced = self.cleanup(SessionError::Transport("QMP connection replaced".to_string()));
        self.connected = true;
        self.awaiting_greeting = true;
        self.greeting_deadline_ms = self.now_ms.saturating_add(greeting_timeout_ms);
        // A fresh transport restarts negotiation (W4-1) and clears any sticky
        // violation from the previous one (M-11).
        self.negotiated = false;
        self.violation = None;
        replaced
    }

    /// Mirror the socket `close`/`error` handlers (`qmp.ts:68-69`): the
    /// caller passes the transport's reason, e.g.
    /// `SessionError::Transport("QMP connection closed".into())` or the
    /// transport error's message.
    pub fn transport_failed(&mut self, reason: SessionError) -> Cleanup {
        self.cleanup(reason)
    }

    /// Mirror `disconnect` (`qmp.ts:102-105`), minus the TS `generation`
    /// bump (retry-loop coordination is caller-side).
    pub fn disconnect(&mut self) -> Cleanup {
        self.cleanup(SessionError::Transport("QMP disconnected".to_string()))
    }

    /// Submit a command (TS `execute`, `qmp.ts:107-128`).
    ///
    /// The id is the next value of a monotonic decimal string sequence; the
    /// request line is serialized exactly as TS `JSON.stringify({ execute,
    /// arguments?, id }) + "\n"` emits it. When nothing is in flight the
    /// command becomes in flight ([`SubmitResult::Send`] — the caller writes
    /// it); otherwise it queues FIFO ([`SubmitResult::Queued`] — the caller
    /// must not write it; promotion is announced via
    /// [`FeedOutcome::to_write`]).
    ///
    /// The deadline is armed at submit time for both paths, so queued
    /// commands age while they wait (TS arms the timer inside `execute`).
    ///
    /// Fails with [`SessionError::NotConnected`] when the session is not
    /// connected (TS `qmp.ts:108`), and with [`SessionError::NotNegotiated`]
    /// when `cmd` is not [`NEGOTIATION_COMMAND`] and the capability
    /// negotiation has not completed yet (W4-1, fail-closed deviation from
    /// the TS oracle — see the module docs).
    pub fn submit(
        &mut self,
        cmd: &str,
        args: Option<&Value>,
        timeout_ms: u64,
    ) -> Result<SubmitResult, SessionError> {
        if !self.connected {
            return Err(SessionError::NotConnected);
        }
        if !self.negotiated && cmd != NEGOTIATION_COMMAND {
            return Err(SessionError::NotNegotiated);
        }
        self.cmd_seq += 1;
        let id = self.cmd_seq.to_string();
        let request = wire::serialize_request(cmd, args, &id);
        let deadline_ms = self.now_ms.saturating_add(timeout_ms);
        let command = PendingCommand {
            id,
            cmd: cmd.to_string(),
            timeout_ms,
            deadline_ms,
            request,
        };
        if self.pending.is_some() {
            self.queue.push_back(command.clone());
            Ok(SubmitResult::Queued { command })
        } else {
            self.pending = Some(command.clone());
            Ok(SubmitResult::Send { command })
        }
    }

    /// Submit the [`NEGOTIATION_COMMAND`] (W4-1). Convenience for
    /// `submit(NEGOTIATION_COMMAND, None, timeout_ms)`: the session becomes
    /// [`negotiated`](Self::negotiated) — and accepts ordinary commands —
    /// when the returned command settles successfully. An error reply leaves
    /// the session unnegotiated.
    ///
    /// [`negotiated`]: Self::negotiated
    pub fn negotiate(&mut self, timeout_ms: u64) -> Result<SubmitResult, SessionError> {
        self.submit(NEGOTIATION_COMMAND, None, timeout_ms)
    }

    /// Feed one transport read chunk (TS `onData`, `qmp.ts:130-151`).
    ///
    /// Lines are framed on `\n`; the trailing partial line stays buffered
    /// until its terminator arrives. Each complete line is trimmed, blank
    /// lines are skipped, and malformed JSON is skipped (TS `catch`). Message
    /// precedence per line: QMP greeting first, then events, then reply
    /// correlation (`qmp.ts:160-191`).
    ///
    /// No-op while not connected: TS guards socket-identity on every data
    /// event (`qmp.ts:67-69`), so data from a destroyed/replaced transport
    /// never reaches the session.
    ///
    /// Fail-closed line cap (M-11): when the *unterminated remainder* left
    /// after framing exceeds [`MAX_LINE_LEN`], the session records a sticky
    /// [`protocol_violation`](Self::protocol_violation), tears itself down
    /// (rejecting the pending greeting and every outstanding command with
    /// [`SessionError::LineOverflow`]) and reports it via
    /// [`FeedOutcome::violation`]; the caller must close the transport. A
    /// complete line of any size still frames and parses normally — the cap
    /// bounds only the remainder, and it is checked after framing so junk
    /// trailing a valid final line is caught in the same feed.
    pub fn feed(&mut self, chunk: &str) -> FeedOutcome {
        let mut outcome = FeedOutcome::default();
        if !self.connected {
            return outcome;
        }
        self.buf.push_str(chunk);
        if let Some(last_nl) = self.buf.rfind('\n') {
            let remainder = self.buf.split_off(last_nl + 1);
            let complete = core::mem::replace(&mut self.buf, remainder);
            for line in complete.split('\n') {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(msg) = parse(trimmed) else {
                    // Skip malformed JSON (qmp.ts:147-149).
                    continue;
                };
                self.process_message(msg, &mut outcome);
            }
        }
        // M-11: cap the unterminated remainder (no `\n` can follow it in
        // this chunk by construction — framing drained the last one).
        if self.buf.len() > MAX_LINE_LEN {
            let len = self.buf.len();
            let error = SessionError::LineOverflow { len, cap: MAX_LINE_LEN };
            self.violation = Some(error.clone());
            let cleanup = self.cleanup(error.clone());
            outcome.violation = Some(error);
            outcome.rejected = cleanup.rejected;
            outcome.greeting_rejected = cleanup.greeting_rejected;
        }
        outcome
    }

    /// Check every armed deadline against the current clock (TS
    /// `setTimeout` timers: greeting in `tryConnect`, per-command in
    /// `execute`). Returns `None` when nothing has elapsed.
    ///
    /// When the earliest elapsed deadline is reached, the full teardown runs
    /// and its [`Cleanup`] rejects the pending greeting (if any), the
    /// in-flight command and every queued command — mirroring TS, where any
    /// timer firing calls `cleanup`, which clears all timers and rejects
    /// everything outstanding. The earliest deadline wins; ties break
    /// toward the greeting, then submission order.
    pub fn expire_timeouts(&mut self) -> Option<Cleanup> {
        if !self.connected {
            return None;
        }
        let mut earliest: Option<(u64, SessionError)> = None;
        if self.awaiting_greeting && self.now_ms >= self.greeting_deadline_ms {
            earliest = Some((self.greeting_deadline_ms, SessionError::GreetingTimeout));
        }
        // Pending first (submitted earlier), then the queue in FIFO order;
        // strictly-earlier deadlines replace the current best, so ties keep
        // the earlier-scanned candidate.
        if let Some(p) = self.pending.as_ref() {
            if self.now_ms >= p.deadline_ms {
                let err = SessionError::CommandTimeout {
                    cmd: p.cmd.clone(),
                    timeout_ms: p.timeout_ms,
                };
                if earliest.as_ref().is_none_or(|(d, _)| p.deadline_ms < *d) {
                    earliest = Some((p.deadline_ms, err));
                }
            }
        }
        for p in self.queue.iter() {
            if self.now_ms >= p.deadline_ms {
                let err = SessionError::CommandTimeout {
                    cmd: p.cmd.clone(),
                    timeout_ms: p.timeout_ms,
                };
                if earliest.as_ref().is_none_or(|(d, _)| p.deadline_ms < *d) {
                    earliest = Some((p.deadline_ms, err));
                }
            }
        }
        earliest.map(|(_, err)| self.cleanup(err))
    }

    /// One parsed message line (TS `processMessage`, `qmp.ts:153-192`).
    fn process_message(&mut self, msg: Value, outcome: &mut FeedOutcome) {
        // 1. QMP greeting — resolves connect; takes precedence over events
        //    and replies (qmp.ts:160-170). A duplicate greeting after the
        //    first is consumed silently (no resolve left).
        if truthy(msg.get("QMP")) {
            if self.awaiting_greeting {
                self.awaiting_greeting = false;
                outcome.greeting = true;
            }
            return;
        }

        // 2. Events — emitted, never correlated (qmp.ts:172-175). A falsy
        //    `event` field falls through to reply handling, like TS.
        if let Some(event) = msg.get("event") {
            if truthy(Some(event)) {
                outcome.events.push(event.clone());
                return;
            }
        }

        // 3. Reply correlation — exact string id against the single
        //    in-flight command; stale/mismatched/absent ids are ignored
        //    (qmp.ts:177-179). A numeric JSON id never matches the string
        //    id, mirroring TS strict `!==`.
        let (id, cmd) = match self.pending.as_ref() {
            Some(p) if msg.get("id").and_then(Value::as_str) == Some(p.id.as_str()) => {
                (p.id.clone(), p.cmd.clone())
            }
            _ => return,
        };

        // Settle: an error reply rejects with the formatted class/desc;
        // anything else resolves the optional `return` (qmp.ts:181-185).
        let settled = match msg.get("error") {
            Some(error) if truthy(Some(error)) => Settled::Err {
                id,
                error: SessionError::Qmp {
                    class: field_string(error, "class"),
                    desc: field_string(error, "desc"),
                },
            },
            _ => Settled::Ok {
                id,
                ret: msg.get("return").cloned(),
            },
        };
        self.pending = None;
        // W4-1: the session becomes negotiated only when the
        // qmp_capabilities reply settles successfully; an error reply (or a
        // teardown) leaves it unnegotiated and commands stay refused.
        if cmd == NEGOTIATION_COMMAND && matches!(settled, Settled::Ok { .. }) {
            self.negotiated = true;
            outcome.negotiated = true;
        }
        outcome.settled.push(settled);

        // The next queued command is sent after settlement, success or
        // error (qmp.ts:187-191).
        if let Some(next) = self.queue.pop_front() {
            outcome.to_write.push(next.request.clone());
            self.pending = Some(next);
        }
    }

    /// Mirror TS `cleanup` (`qmp.ts:73-90`): mark disconnected, drop the
    /// buffer, reject a pending greeting, and reject the in-flight command
    /// followed by every queued command (FIFO), all with the same error.
    fn cleanup(&mut self, error: SessionError) -> Cleanup {
        self.connected = false;
        // Negotiation is per-transport (W4-1): a torn-down session is no
        // longer negotiated; the next transport must renegotiate.
        self.negotiated = false;
        let greeting_rejected = self.awaiting_greeting;
        self.awaiting_greeting = false;
        self.greeting_deadline_ms = 0;
        self.buf.clear();
        let mut rejected = Vec::new();
        if let Some(p) = self.pending.take() {
            rejected.push(Settled::Err {
                id: p.id,
                error: error.clone(),
            });
        }
        while let Some(p) = self.queue.pop_front() {
            rejected.push(Settled::Err {
                id: p.id,
                error: error.clone(),
            });
        }
        Cleanup {
            error,
            greeting_rejected,
            rejected,
        }
    }
}

/// JavaScript truthiness of an optional JSON value: a missing key is
/// `undefined` (falsy); `null`, `false`, `0` and `""` are falsy; everything
/// else — including `[]`/`{}` and `NaN` — is truthy. The TS oracle gates
/// every branch on `if (msg.X)` (`qmp.ts:161,172,181`).
fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => *n != 0.0,
        Some(Value::Str(s)) => !s.is_empty(),
        Some(Value::Arr(_)) | Some(Value::Obj(_)) => true,
    }
}

/// `error.<key>` as the TS template literal would stringify it
/// (`qmp.ts:182`): strings verbatim, anything else (including absent fields)
/// as `"undefined"`. QMP always sends `{class: string, desc: string}`; this
/// only covers the degenerate shapes.
fn field_string(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(Value::as_str)
        .map(|s| s.to_string())
        .unwrap_or_else(|| "undefined".to_string())
}
