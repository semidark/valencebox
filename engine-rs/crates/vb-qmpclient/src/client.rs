//! The QMP client connection machine: connect retry orchestration, greeting
//! handshake and per-command submit lifecycle over an injected [`Transport`]
//! and the [`vb_qmp::session`] state machine.
//!
//! Behavioral oracle: `sandbox/src/core/qmp.ts` (`QmpClient`):
//!   - [`QmpClient::connect`] + [`QmpClient::pump`] mirror `connectRetry`
//!     (:35-53): a deadline-bounded retry loop, each attempt's backoff capped
//!     at [`ClientConfig::backoff_cap_ms`] (200 ms) and clipped to the
//!     deadline, `lastErr` carried until success or deadline, and the
//!     `QMP connect timeout after <n>ms` fallback when the deadline elapsed
//!     without a single attempt. Generation guards (TS `++this.generation` in
//!     `connectRetry`/`disconnect`, :36/:103) are kept as a counter the
//!     replacement path bumps; the loop itself is caller-driven (one pump per
//!     tick) instead of an async loop.
//!   - [`QmpClient::pump`] attempt handling mirrors `tryConnect` (:55-71):
//!     the previous connection's outstanding work is rejected with "QMP
//!     connection replaced" before the new transport is used, and the greeting
//!     deadline is the connect budget remaining at attempt time (TS passes
//!     `remaining` as the greeting timer).
//!   - [`QmpClient::submit`] mirrors `execute` (:107-128) by delegating to
//!     [`vb_qmp::session::QmpSession::submit`]: single in-flight command,
//!     FIFO queue, and a per-command timeout that invalidates the whole
//!     connection (the session's `expire_timeouts` teardown).
//!   - [`QmpClient::set_balloon`] / [`QmpClient::query_balloon`] mirror the
//!     balloon helpers (:92-100), including the MB→bytes conversion.
//!   - [`QmpClient::disconnect`] mirrors `disconnect` (:102-105): bump the
//!     generation and reject everything outstanding with "QMP disconnected".
//!
//! Caller-driven contract: the caller owns the clock (pump argument) and
//! drives the machine. One [`QmpClient::pump`] call performs, in order:
//! deferred write-failure teardown, retry-loop progress (attempts on the
//! backoff grid), transport read drain (greeting/events/replies feeding the
//! session and writing promoted request lines), and deadline checks
//! (greeting + per-command timeouts). No timers run on their own.
//!
//! Documented deviations/limits:
//!   - The TS retry loop is async and can interleave with `disconnect()`;
//!     here the loop state is discarded synchronously by `disconnect()`
//!     (generation bump + phase reset), which is the same observable outcome
//!     as the TS generation guard throwing "QMP disconnected".
//!   - TS `tryConnect` runs its "replaced" cleanup even when `createSocket`
//!     throws synchronously; here a failed [`Transport::connect`] has already
//!     run the session-level replacement cleanup (outstanding work rejected)
//!     but leaves the session disconnected, matching the observable
//!     rejections.
//!   - One injected [`Transport`] object per client: "replacement" means
//!     close-then-reconnect on the same object (the real adapter's fresh
//!     socket maps 1:1 to a fresh `Transport`). Data from a closed transport
//!     can never reach the session: the client only reads while the transport
//!     is up and takes + closes it on every teardown.

use alloc::boxed::Box;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use vb_model::json::Value;
use vb_qmp::session::{Cleanup, QmpSession, SessionError, Settled, SubmitResult};

use crate::transport::{Transport, TransportError};

/// Client tunables, mirroring the TS oracle's defaults.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientConfig {
    /// Total connect budget: the `connectRetry` deadline (TS `timeoutMs`,
    /// `qmp.ts:27/:37`). Also bounds the greeting wait — TS arms the greeting
    /// timer with the remaining connect budget at attempt time (`qmp.ts:43`
    /// passing `remaining` to `tryConnect`). Default `15_000`.
    pub connect_timeout_ms: u64,
    /// Default per-command timeout (TS `execute` default, `qmp.ts:107`).
    /// Default `5_000`.
    pub command_timeout_ms: u64,
    /// Retry backoff cap (TS `Math.min(200, ...)` sleep, `qmp.ts:48`).
    /// Default `200`.
    pub backoff_cap_ms: u64,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            connect_timeout_ms: 15_000,
            command_timeout_ms: 5_000,
            backoff_cap_ms: 200,
        }
    }
}

/// Connection lifecycle phase of the client (the TS `this.sock`-based state,
/// spelled out).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClientPhase {
    /// No live transport attempt (initial state, after teardown, or after
    /// `disconnect`).
    Disconnected,
    /// [`QmpClient::connect`] started; attempts run on the backoff grid until
    /// one succeeds or the connect deadline elapses.
    Connecting,
    /// Transport up; the QMP greeting has not arrived yet (TS: `sock` set,
    /// `greetingResolve` armed). Commands may already be submitted — TS gates
    /// `execute` on the socket, not on the greeting.
    TransportUp,
    /// Greeting consumed; the connection is fully established.
    Ready,
}

/// What one caller action (`pump`, `disconnect`) produced, in TS terms: the
/// resolved connect promise (`greeting`), a rejected connect promise
/// (`connect_failed`/`greeting_rejected`), settled commands (`settled`),
/// events (`events`) and everything a teardown rejected (`rejected`).
#[derive(Clone, Debug, Default)]
pub struct ClientEvent {
    /// The QMP greeting arrived: the connect succeeded (TS
    /// `greetingResolve()`, `qmp.ts:165`).
    pub greeting: bool,
    /// The connect retry loop gave up (deadline elapsed). Carries the last
    /// transport error, or `QMP connect timeout after <n>ms` when the deadline
    /// elapsed without a single attempt (TS `qmp.ts:52`).
    pub connect_failed: Option<SessionError>,
    /// A pending greeting was rejected by a teardown (greeting timeout,
    /// transport failure, disconnect, replacement): the connect promise
    /// rejects with this error (TS `greetingReject?.(err)`, `qmp.ts:78`).
    pub greeting_rejected: Option<SessionError>,
    /// QMP events delivered this action, in line order.
    pub events: Vec<Value>,
    /// Commands settled by replies this action, in line order.
    pub settled: Vec<Settled>,
    /// Commands (and a pending greeting) rejected by a teardown this action:
    /// in-flight first, then the FIFO queue (TS `cleanup`, `qmp.ts:83-89`).
    pub rejected: Vec<Settled>,
}

/// The QMP client connection machine. See the module docs for the oracle
/// mapping and the caller-driven contract.
pub struct QmpClient {
    cfg: ClientConfig,
    /// Protocol state machine (vb-qmp); this client owns the transport and
    /// the clock that drive it.
    session: QmpSession,
    /// The injected transport. Always present: it is a lifecycle object the
    /// client closes on every teardown and reconnects on every attempt (the
    /// real adapter manages its own socket underneath).
    transport: Box<dyn Transport>,
    phase: ClientPhase,
    /// TS `generation` (:21): bumped by `connect` and `disconnect`. The
    /// synchronous machine discards superseded retry state directly, so the
    /// counter exists for callers/tests to observe replacement.
    generation: u64,
    /// Connect deadline (session clock ms): TS `deadline` (`qmp.ts:37`).
    connect_deadline_ms: u64,
    /// Grid point of the next connect attempt (backoff schedule): attempts
    /// fire while `next_attempt_ms <= now < connect_deadline_ms`.
    next_attempt_ms: u64,
    /// TS `lastErr` (`qmp.ts:38/:52`): most recent attempt failure.
    last_connect_err: Option<SessionError>,
    /// A write failure awaiting teardown on the next pump (TS: socket write
    /// errors arrive asynchronously as `error` events).
    broken_write: Option<TransportError>,
}

impl QmpClient {
    /// A fresh client over the injected transport. Starts disconnected; call
    /// [`connect`](Self::connect) to begin the retry loop.
    pub fn new(transport: Box<dyn Transport>, cfg: ClientConfig) -> Self {
        QmpClient {
            cfg,
            session: QmpSession::new(),
            transport,
            phase: ClientPhase::Disconnected,
            generation: 0,
            connect_deadline_ms: 0,
            next_attempt_ms: 0,
            last_connect_err: None,
            broken_write: None,
        }
    }

    /// Start (or restart) the connect retry loop (TS `connect`/`connectRetry`
    /// entry, `qmp.ts:27-53`): bump the generation, arm the deadline and
    /// schedule the first attempt immediately. The attempt itself runs on the
    /// next [`pump`](Self::pump) (the caller-driven stand-in for the async
    /// loop's first iteration).
    pub fn connect(&mut self, now_ms: u64) {
        self.generation += 1;
        self.phase = ClientPhase::Connecting;
        self.connect_deadline_ms = now_ms.saturating_add(self.cfg.connect_timeout_ms);
        self.next_attempt_ms = now_ms;
        self.last_connect_err = None;
        self.broken_write = None;
    }

    /// Drive the machine one tick (the caller's clock). Performs, in order:
    /// deferred write-failure teardown, retry-loop progress (connect attempts
    /// on the backoff grid), transport read drain (feeding the session,
    /// delivering events/settled commands and writing promoted request
    /// lines), and deadline checks (greeting + per-command timeouts). See the
    /// module docs.
    pub fn pump(&mut self, now_ms: u64) -> ClientEvent {
        let mut ev = ClientEvent::default();
        self.session.set_time(now_ms);

        // A failed write surfaces like the TS socket `error` event: tear the
        // connection down with the error message.
        if let Some(err) = self.broken_write.take() {
            let cleanup = self
                .session
                .transport_failed(SessionError::Transport(err.message().to_string()));
            self.teardown(cleanup, &mut ev);
        }

        if self.phase == ClientPhase::Connecting {
            self.run_retry_loop(&mut ev);
        }

        if self.phase == ClientPhase::TransportUp || self.phase == ClientPhase::Ready {
            self.drain_reads(&mut ev);
        }

        // Greeting and per-command deadlines (TS `setTimeout` timers). Any
        // firing tears the whole connection down (TS `cleanup`).
        if let Some(cleanup) = self.session.expire_timeouts() {
            self.teardown(cleanup, &mut ev);
        }
        ev
    }

    /// Local teardown (TS `disconnect`, `qmp.ts:102-105`): bump the
    /// generation, close the transport and reject the pending greeting (if
    /// any), the in-flight command and the whole queue with "QMP
    /// disconnected". Any in-flight retry loop is discarded with it.
    pub fn disconnect(&mut self) -> ClientEvent {
        self.generation += 1;
        self.broken_write = None;
        let mut ev = ClientEvent::default();
        let cleanup = self.session.disconnect();
        self.teardown(cleanup, &mut ev);
        ev
    }

    /// Submit a command (TS `execute`, `qmp.ts:107-128`): the session enforces
    /// the not-connected gate, the monotonic id sequence, the exact request
    /// line, single-in-flight + FIFO queueing and the per-command deadline
    /// (armed at submit, so queued commands age while they wait). The first
    /// in-flight command's request line is written to the transport now;
    /// queued commands are written when the session promotes them during a
    /// pump.
    ///
    /// Fails with [`SessionError::NotConnected`] when the session is not
    /// connected (TS `qmp.ts:108`). A transport write failure is recorded and
    /// surfaces as a teardown on the next pump.
    pub fn submit(
        &mut self,
        cmd: &str,
        args: Option<&Value>,
        timeout_ms: u64,
    ) -> Result<(), SessionError> {
        let result = self.session.submit(cmd, args, timeout_ms)?;
        if let SubmitResult::Send { command } = result {
            self.write_line(&command.request);
        }
        Ok(())
    }

    /// Set the balloon target in MB (TS `setBalloon`, `qmp.ts:93-95`): QEMU
    /// expects bytes, so `mb * 1024 * 1024` is sent as the `value` argument.
    pub fn set_balloon(
        &mut self,
        mb: u64,
        timeout_ms: u64,
    ) -> Result<(), SessionError> {
        let value = mb as f64 * 1024.0 * 1024.0;
        let args = Value::Obj(vec![(String::from("value"), Value::Number(value))]);
        self.submit("balloon", Some(&args), timeout_ms)
    }

    /// Query the current balloon size (TS `queryBalloon`, `qmp.ts:98-100`):
    /// no arguments; the reply's `actual` field is the guest RAM in bytes
    /// (see [`balloon_actual_bytes`]).
    pub fn query_balloon(&mut self, timeout_ms: u64) -> Result<(), SessionError> {
        self.submit("query-balloon", None, timeout_ms)
    }

    /// TS `get connected()` (:23-25): transport up and not torn down — true
    /// while the greeting is still pending (TS gates on the socket, not the
    /// greeting).
    pub fn connected(&self) -> bool {
        self.session.connected()
    }

    /// Current lifecycle phase.
    pub fn phase(&self) -> ClientPhase {
        self.phase
    }

    /// TS `generation` (:21): bumped on every `connect` and `disconnect`.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// The underlying protocol state machine (read access; the client owns
    /// the clock that drives it).
    pub fn session(&self) -> &QmpSession {
        &self.session
    }

    /// The connect deadline currently armed (session clock ms); `0` when no
    /// retry loop is running.
    pub fn connect_deadline_ms(&self) -> u64 {
        if self.phase == ClientPhase::Connecting {
            self.connect_deadline_ms
        } else {
            0
        }
    }

    /// Mirror the TS retry loop body (`connectRetry`, `qmp.ts:40-52`):
    /// attempt while the backoff grid point has elapsed and the deadline has
    /// not; on failure record `lastErr` and schedule the next attempt at
    /// `min(grid + backoff_cap, deadline)` (TS sleeps `min(200, deadline -
    /// now)`); on deadline, fail with `lastErr` or the timeout fallback.
    fn run_retry_loop(&mut self, ev: &mut ClientEvent) {
        while self.phase == ClientPhase::Connecting
            && self.next_attempt_ms <= self.now()
            && self.now() < self.connect_deadline_ms
        {
            self.attempt_connect(ev);
        }
        if self.phase == ClientPhase::Connecting && self.now() >= self.connect_deadline_ms {
            self.phase = ClientPhase::Disconnected;
            let err = self.last_connect_err.take().unwrap_or_else(|| {
                SessionError::Transport(alloc::format!(
                    "QMP connect timeout after {}ms",
                    self.cfg.connect_timeout_ms
                ))
            });
            ev.connect_failed = Some(err);
        }
    }

    /// Mirror `tryConnect` (:55-71): reject the previous connection's
    /// outstanding work with "QMP connection replaced", close the old
    /// transport, then connect. On success the session goes up with the
    /// remaining connect budget as its greeting deadline (TS passes
    /// `remaining` to the greeting timer); on failure `lastErr` is recorded
    /// and the backoff grid advances.
    fn attempt_connect(&mut self, ev: &mut ClientEvent) {
        // TS `cleanup(new Error("QMP connection replaced"))` runs before the
        // new socket is created, so a replacement rejects all old work even
        // if the new attempt then fails. Its `sock?.destroy()` is a no-op
        // when no connection was live, so the close is gated the same way.
        let had_live_connection = self.session.connected();
        let replaced = self
            .session
            .transport_failed(SessionError::Transport("QMP connection replaced".to_string()));
        self.forward_cleanup(replaced, ev);

        if had_live_connection {
            self.transport.close();
        }
        let outcome = self.transport.connect();
        let attempt_ms = self.next_attempt_ms;
        match outcome {
            Ok(()) => {
                let remaining = self
                    .connect_deadline_ms
                    .saturating_sub(attempt_ms)
                    .max(1);
                let cleanup = self.session.transport_established(remaining);
                self.forward_cleanup(cleanup, ev);
                self.phase = ClientPhase::TransportUp;
            }
            Err(e) => {
                self.last_connect_err = Some(SessionError::Transport(e.message().to_string()));
                // Advance the backoff grid by at least 1 ms so a zero cap
                // cannot spin forever (the pump's clock is fixed).
                self.next_attempt_ms = (attempt_ms
                    + self.cfg.backoff_cap_ms.max(1))
                    .min(self.connect_deadline_ms);
            }
        }
    }

    /// Drain the transport (TS `sock.on("data")` → `onData`, :67/:130-151):
    /// read until `Ok(None)` or `Err`; each chunk feeds the session (greeting,
    /// events, settled commands); promoted queued commands are written back.
    /// A read error is the socket `close`/`error` handler (:68-69): full
    /// teardown with the error message.
    fn drain_reads(&mut self, ev: &mut ClientEvent) {
        loop {
            let chunk = match self.transport.read() {
                Ok(None) => return,
                Ok(Some(chunk)) => chunk,
                Err(e) => {
                    let cleanup = self
                        .session
                        .transport_failed(SessionError::Transport(e.message().to_string()));
                    self.teardown(cleanup, ev);
                    return;
                }
            };
            let out = self.session.feed(&chunk);
            if out.greeting && self.phase == ClientPhase::TransportUp {
                self.phase = ClientPhase::Ready;
                ev.greeting = true;
            }
            ev.events.extend(out.events);
            ev.settled.extend(out.settled);
            if let Some(violation) = out.violation {
                // R2-H07: the session already tore itself down mid-feed
                // (protocol violation, e.g. LineOverflow): forward what it
                // rejected — including a pending greeting — close the
                // transport, mark Disconnected and stop draining. The old
                // code dropped every rejection and kept looping into a dead
                // session (its `feed` keeps returning empty outcomes, so the
                // disconnect would never surface to the awaiting callers).
                ev.rejected.extend(out.rejected);
                if out.greeting_rejected {
                    ev.greeting_rejected = Some(violation);
                }
                self.transport.close();
                self.phase = ClientPhase::Disconnected;
                return;
            }
            for line in out.to_write {
                if let Err(e) = self.transport.write(&line) {
                    self.broken_write = Some(e);
                    return;
                }
            }
        }
    }

    /// Write one request line (TS `sock.write`, :125/:190); a failure is
    /// deferred to the next pump as a transport failure.
    fn write_line(&mut self, line: &str) {
        if let Err(e) = self.transport.write(line) {
            self.broken_write = Some(e);
        }
    }

    /// Full teardown (TS `cleanup`, :73-90): close the transport, mark
    /// disconnected, and forward the session's rejections (in-flight first,
    /// then the FIFO queue, plus a pending greeting).
    fn teardown(&mut self, cleanup: Cleanup, ev: &mut ClientEvent) {
        self.transport.close();
        self.phase = ClientPhase::Disconnected;
        self.forward_cleanup(cleanup, ev);
    }

    fn forward_cleanup(&mut self, cleanup: Cleanup, ev: &mut ClientEvent) {
        if cleanup.greeting_rejected {
            ev.greeting_rejected = Some(cleanup.error.clone());
        }
        ev.rejected.extend(cleanup.rejected);
    }

    /// The session clock (kept in sync by `pump`; `connect` arms deadlines
    /// against the caller-supplied time).
    fn now(&self) -> u64 {
        self.session.now_ms()
    }
}

/// Extract the QMP balloon reply's `actual` field (bytes), mirroring the TS
/// `queryBalloon` result shape (`{ actual: number }`, `qmp.ts:98-99`).
/// `None` when the field is missing or not a finite non-negative number.
pub fn balloon_actual_bytes(value: &Value) -> Option<u64> {
    match value.get("actual").and_then(Value::as_f64) {
        Some(f) if f.is_finite() && f >= 0.0 => Some(f as u64),
        _ => None,
    }
}