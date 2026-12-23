//! The async run loop: connect-retry + pump orchestration over
//! [`QmpTransport`](crate::transport::QmpTransport), emitting typed
//! [`IoEvent`]s to a bounded consumer channel.
//!
//! Behavioral oracle: `sandbox/src/core/qmp.ts` (`QmpClient`):
//!   - **Phase 1** (this file) mirrors `connectRetry` (:35-53) as a native
//!     async loop: deadline-bounded attempts (`min(remaining,
//!     attempt_timeout)`), `lastErr` carried across attempts, backoff
//!     `min(backoff_cap, remaining)` (:48), and the `QMP connect timeout
//!     after <n>ms` fallback when the deadline elapsed without a single
//!     attempt (:52). Commands submitted mid-retry are rejected with the TS
//!     `execute` gate error — "QMP not connected" (:108) — because the
//!     socket is down while retrying.
//!   - **Phase 2** hands the already-connected transport to the tested
//!     [`QmpClient`] machine (design A: framing, id correlation and command
//!     lifecycle stay in vb-qmp/vb-qmpclient) and pumps it on a tick,
//!     forwarding its [`ClientEvent`](vb_qmpclient::client::ClientEvent)
//!     output as [`IoEvent`]s in TS order (greeting → events → settled →
//!     rejected → connect_failed/greeting_rejected).
//!   - [`QmpIo::set_balloon`] / [`QmpIo::query_balloon`] mirror the balloon
//!     helpers (:92-100), including the MB→bytes conversion.
//!
//! Why phase 1 is not `QmpClient`'s own retry loop: the client machine is
//! caller-driven (synchronous `pump`) and its attempt path calls the
//! synchronous [`Transport::connect`](vb_qmpclient::transport::Transport::connect)
//! facade, which fails closed inside a runtime. The async facade
//! ([`connect_async`](crate::transport::QmpTransport::connect_async),
//! deadline-bounded via `tokio::time::timeout`, RS-04) belongs to this layer;
//! on success the transport is already up, and `QmpClient::connect`'s first
//! attempt succeeds immediately with the remaining connect budget as its
//! greeting deadline (greeting-budget parity with TS `tryConnect`, :43).
//!
//! Documented limitations:
//!   - `submit` replies are **ack-only** ("the session accepted the command"):
//!     [`QmpSession`](vb_qmp::session::QmpSession) exposes no pending-id
//!     accessor, so results arrive as [`IoEvent::Settled`] /
//!     [`IoEvent::Rejected`] carrying the session's correlation id — there
//!     is no id → reply-channel correlation in this layer.
//!   - The run loop stops at the first [`IoEvent::Disconnected`]; there is no
//!     auto-reconnect after the first success (mirrors TS: `connectRetry`
//!     runs per `connect()` call, `qmp.ts:27-53`). Consumers spawn a fresh
//!     [`QmpIo`].
//!   - Event-queue overflow (RS-05) tears the connection down: a consumer
//!     slower than `event_queue_cap` loses the connection rather than growing
//!     the queue without bound.
//!   - Tick polling (`pump_tick_ms`) bounds read latency; there is no
//!     readiness-driven wake (the data path is non-blocking std syscalls —
//!     see the transport module docs for why tokio readiness cannot be used
//!     here).

use std::io;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::{mpsc, oneshot};
use vb_model::json::Value;
use vb_qmp::session::{SessionError, Settled};
use vb_qmpclient::client::{ClientConfig, ClientEvent, ClientPhase, QmpClient};

use crate::endpoint::QmpEndpoint;
use crate::transport::QmpTransport;

/// Run-loop tunables. Defaults mirror the TS oracle's constants (connect
/// budget 15 s, command timeout 5 s, backoff cap 200 ms — `qmp.ts:27/:37/:107/:48`);
/// the attempt timeout, pump tick and queue caps are this adapter's additions
/// (RS-04: every attempt deadline-bounded; RS-05: bounded queues).
#[derive(Clone, Debug)]
pub struct IoConfig {
    /// Total connect budget for phase 1 (TS `timeoutMs`, `qmp.ts:27/:37`).
    /// Also bounds the greeting wait indirectly: phase 2's `QmpClient`
    /// receives the budget remaining at hand-off.
    pub connect_timeout_ms: u64,
    /// Default per-command timeout (TS `execute` default, `qmp.ts:107`).
    pub command_timeout_ms: u64,
    /// Retry backoff cap (TS `Math.min(200, ...)`, `qmp.ts:48`).
    pub backoff_cap_ms: u64,
    /// Per-attempt connect deadline (RS-04): bounds every single attempt
    /// independently of the total budget.
    pub attempt_timeout_ms: u64,
    /// Phase 2 pump interval: how often the client machine is driven.
    pub pump_tick_ms: u64,
    /// Bounded command queue capacity (RS-05).
    pub cmd_queue_cap: usize,
    /// Bounded event queue capacity (RS-05).
    pub event_queue_cap: usize,
}

impl Default for IoConfig {
    fn default() -> Self {
        Self {
            connect_timeout_ms: 15_000,
            command_timeout_ms: 5_000,
            backoff_cap_ms: 200,
            attempt_timeout_ms: 2_000,
            pump_tick_ms: 5,
            cmd_queue_cap: 64,
            event_queue_cap: 256,
        }
    }
}

impl IoConfig {
    fn validate(&self) -> io::Result<()> {
        if self.pump_tick_ms == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "IoConfig::pump_tick_ms must be >= 1",
            ));
        }
        if self.cmd_queue_cap == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "IoConfig::cmd_queue_cap must be >= 1",
            ));
        }
        if self.event_queue_cap == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "IoConfig::event_queue_cap must be >= 1",
            ));
        }
        Ok(())
    }
}

/// What the run loop tells the consumer, in TS terms: the connect promise
/// resolving (`TransportUp`, then `Greeting`), QMP events (`QmpEvent`), the
/// connect retry loop's outcome (`ConnectFailed`, `GreetingRejected`),
/// command settlements/rejections (`Settled`, `Rejected`) and the end of the
/// run loop (`Disconnected`).
#[derive(Clone, Debug)]
pub enum IoEvent {
    /// Phase 1 connected the transport (TS `sock` established, `qmp.ts:60`;
    /// the greeting has not necessarily arrived yet).
    TransportUp,
    /// The QMP greeting arrived: the connect promise resolved (TS
    /// `greetingResolve()`, `qmp.ts:165`).
    Greeting,
    /// A QMP event's name: the value of the message's `event` field (TS
    /// `emit("event", msg.event)`, `qmp.ts:173`), e.g. `Value::Str("STOP")`.
    QmpEvent(Value),
    /// A command settled by a reply (TS `pending.resolve(...)`): carries the
    /// session's correlation id and the reply's `return` value.
    Settled(Settled),
    /// A command rejected by a teardown (TS `cleanup`, `qmp.ts:83-89`):
    /// in-flight first, then the FIFO queue.
    Rejected(Settled),
    /// The phase 1 connect retry loop gave up (TS `connectRetry`'s throw,
    /// `qmp.ts:52`).
    ConnectFailed(SessionError),
    /// A pending greeting was rejected by a teardown (TS
    /// `greetingReject?.(err)`, `qmp.ts:78`): greeting timeout, transport
    /// failure or disconnect while the greeting was outstanding.
    GreetingRejected(SessionError),
    /// The run loop stopped: the connection was torn down (or shutdown was
    /// requested) and the event channel closes with this event. Consumers
    /// treat this as the end of the stream.
    Disconnected,
}

/// Why a [`QmpIo`] call could not be delivered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IoError {
    /// The run loop has stopped (or is stopping): the command channel is
    /// closed, so nothing can be delivered.
    Shutdown,
    /// The command was rejected by the session's not-connected gate (TS
    /// `execute` throws "QMP not connected", `qmp.ts:108`): the run loop is
    /// still in its phase 1 connect retry, or the connection was lost.
    /// [`vb_qmp::session::QmpSession::submit`] rejects with *only* this
    /// error, so every session rejection maps here.
    NotConnected,
}

impl std::fmt::Display for IoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            IoError::Shutdown => write!(f, "QMP run loop stopped"),
            IoError::NotConnected => write!(f, "QMP not connected"),
        }
    }
}

impl std::error::Error for IoError {}

/// A command for the run loop (private wire type).
enum IoCommand {
    /// [`QmpIo::submit`] (and the balloon helpers): the session accepts or
    /// rejects; the oneshot carries the ack only (see the module docs).
    Submit {
        /// Command name as submitted.
        cmd: String,
        /// Optional command arguments.
        args: Option<Value>,
        /// Per-command timeout in ms as submitted.
        timeout_ms: u64,
        /// Ack channel: `Ok(())` = session accepted, `Err(NotConnected)` =
        /// the session's not-connected gate.
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    /// [`QmpIo::shutdown`]: tear down and stop.
    Shutdown,
}

/// A handle to a running QMP run loop. Cloning is cheap (channel sender);
/// every clone talks to the same loop. Dropping all clones does *not* stop
/// the loop — call [`shutdown`](Self::shutdown) (or drop [`IoEvents`], whose
/// closed channel makes the loop tear down on its next emit).
#[derive(Clone)]
pub struct QmpIo {
    cmd_tx: mpsc::Sender<IoCommand>,
}

impl QmpIo {
    /// Spawn the run loop for `endpoint`.
    ///
    /// The loop runs on tokio's blocking pool inside its own current-thread
    /// runtime (built inside the blocking task), so it is independent of the
    /// caller's runtime and outlives it. **Requires a tokio runtime context**
    /// (`Handle::try_current`): `tokio::task::spawn_blocking` resolves
    /// `Handle::current`, which panics outside a runtime — this method fails
    /// closed with `InvalidInput` instead. The returned [`JoinHandle`] is
    /// detached: a panicking loop surfaces as channel closure (the consumer
    /// sees the event channel close), never as a propagated panic.
    pub fn spawn(endpoint: QmpEndpoint, cfg: IoConfig) -> io::Result<(QmpIo, IoEvents)> {
        cfg.validate()?;
        if tokio::runtime::Handle::try_current().is_err() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "QmpIo::spawn requires a tokio runtime context (spawn_blocking needs Handle::current)",
            ));
        }
        let (cmd_tx, cmd_rx) = mpsc::channel(cfg.cmd_queue_cap);
        let (ev_tx, ev_rx) = mpsc::channel(cfg.event_queue_cap);
        let _handle = tokio::task::spawn_blocking(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            rt.block_on(run_loop(endpoint, cfg, cmd_rx, ev_tx));
            Ok::<(), io::Error>(())
        });
        Ok((QmpIo { cmd_tx }, IoEvents { ev_rx }))
    }

    /// Submit a command (TS `execute`, `qmp.ts:107-128`): the session
    /// enforces the not-connected gate, the monotonic id sequence and the
    /// FIFO queue, and arms the per-command deadline at submit time.
    ///
    /// The returned future resolves with the **ack**: `Ok(())` = the session
    /// accepted the command, `Err(IoError::NotConnected)` = the gate (the
    /// loop is still connecting, or the connection was lost). The command's
    /// *result* arrives later as [`IoEvent::Settled`] / [`IoEvent::Rejected`]
    /// — there is no id → reply correlation in this layer (the session
    /// exposes no pending-id accessor).
    pub async fn submit(
        &self,
        cmd: &str,
        args: Option<&Value>,
        timeout_ms: u64,
    ) -> Result<(), IoError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(IoCommand::Submit {
                cmd: cmd.to_string(),
                args: args.cloned(),
                timeout_ms,
                reply: reply_tx,
            })
            .await
            .map_err(|_| IoError::Shutdown)?;
        match reply_rx.await.map_err(|_| IoError::Shutdown)? {
            Ok(()) => Ok(()),
            Err(_) => Err(IoError::NotConnected),
        }
    }

    /// Set the balloon target in MB (TS `setBalloon`, `qmp.ts:93-95`): the
    /// MB→bytes conversion mirrors [`QmpClient::set_balloon`] (the `value`
    /// argument QEMU expects is bytes). Ack-only, like [`submit`](Self::submit).
    pub async fn set_balloon(&self, mb: u64, timeout_ms: u64) -> Result<(), IoError> {
        let value = mb as f64 * 1024.0 * 1024.0;
        let args = Value::Obj(vec![("value".to_string(), Value::Number(value))]);
        self.submit("balloon", Some(&args), timeout_ms).await
    }

    /// Query the current balloon size (TS `queryBalloon`, `qmp.ts:98-100`):
    /// no arguments; the reply's `actual` field (bytes) arrives via
    /// [`IoEvent::Settled`]. Ack-only, like [`submit`](Self::submit).
    pub async fn query_balloon(&self, timeout_ms: u64) -> Result<(), IoError> {
        self.submit("query-balloon", None, timeout_ms).await
    }

    /// Request shutdown: the run loop tears the connection down and stops,
    /// emitting [`IoEvent::Disconnected`] first (when the event channel has
    /// room). A closed command channel means the loop already stopped —
    /// swallowed. Queued-but-unsettled commands are discarded (their results
    /// would have arrived after `Disconnected`, which ends the consumer's
    /// stream anyway).
    pub async fn shutdown(&self) {
        let _ = self.cmd_tx.send(IoCommand::Shutdown).await;
    }
}

/// The event stream of a [`QmpIo`] run loop: one consumer, ordered.
///
/// Implements [`Iterator`](std::iter::Iterator) (`Item = IoEvent`) so
/// `events.next()` and `for ev in &mut events` read naturally: each step
/// blocks until the next event, and iteration ends when the run loop stops
/// (`None`). The blocking contract and its runtime-context panic are
/// documented on [`next`](Iterator::next) below.
pub struct IoEvents {
    ev_rx: mpsc::Receiver<IoEvent>,
}

impl IoEvents {
    /// Async companion to [`next`](Iterator::next): same semantics, usable
    /// inside a runtime.
    pub async fn next_async(&mut self) -> Option<IoEvent> {
        self.ev_rx.recv().await
    }
}

impl Iterator for IoEvents {
    type Item = IoEvent;

    /// Blocking next event (the synchronous contract). Returns `None` when
    /// the run loop stopped and the channel closed.
    ///
    /// **Panics inside a tokio runtime context** (tokio's blocking contract —
    /// `blocking_recv` cannot block a thread that drives async tasks).
    /// Consume from a dedicated thread, or use
    /// [`next_async`](IoEvents::next_async).
    fn next(&mut self) -> Option<IoEvent> {
        self.ev_rx.blocking_recv()
    }
}

/// Push one event (RS-05: bounded queue — `Full`/`Closed` is a failure the
/// caller must treat as teardown, not a retry).
fn emit(ev_tx: &mpsc::Sender<IoEvent>, ev: IoEvent) -> bool {
    ev_tx.try_send(ev).is_ok()
}

/// Forward one pump's client events in TS order. Returns `false` on the
/// first channel-full/closed condition (RS-05: the caller tears down and
/// stops rather than growing the queue or spinning).
fn forward_pump(ev_tx: &mpsc::Sender<IoEvent>, ev: ClientEvent) -> bool {
    if ev.greeting && !emit(ev_tx, IoEvent::Greeting) {
        return false;
    }
    for v in ev.events {
        if !emit(ev_tx, IoEvent::QmpEvent(v)) {
            return false;
        }
    }
    for s in ev.settled {
        if !emit(ev_tx, IoEvent::Settled(s)) {
            return false;
        }
    }
    for s in ev.rejected {
        if !emit(ev_tx, IoEvent::Rejected(s)) {
            return false;
        }
    }
    if let Some(e) = ev.connect_failed {
        if !emit(ev_tx, IoEvent::ConnectFailed(e)) {
            return false;
        }
    }
    if let Some(e) = ev.greeting_rejected {
        if !emit(ev_tx, IoEvent::GreetingRejected(e)) {
            return false;
        }
    }
    true
}

/// The run loop: phase 1 (async connect retry) then phase 2 (pump the
/// `QmpClient` machine). Returns when the connection dies, shutdown is
/// requested, the event channel closes, or all handles are dropped.
async fn run_loop(
    endpoint: QmpEndpoint,
    cfg: IoConfig,
    mut cmd_rx: mpsc::Receiver<IoCommand>,
    ev_tx: mpsc::Sender<IoEvent>,
) {
    // Phase 1 command gate, identical in the connect and backoff selects:
    // Submit is rejected with the TS execute gate (qmp.ts:108 — the socket is
    // down while retrying), Shutdown ends the loop, channel close ends it
    // silently (the consumer is gone).
    macro_rules! phase1_gate {
        ($cmd:expr) => {
            match $cmd {
                None => return,
                Some(IoCommand::Shutdown) => {
                    let _ = ev_tx.try_send(IoEvent::Disconnected);
                    return;
                }
                Some(IoCommand::Submit { reply, .. }) => {
                    let _ = reply.send(Err(SessionError::NotConnected));
                }
            }
        };
    }

    let mut transport = QmpTransport::new(endpoint);
    let deadline_ms = now_ms().saturating_add(cfg.connect_timeout_ms);
    let mut last_err: Option<SessionError> = None;

    // Phase 1: TS connectRetry (:35-53) — attempts on the backoff grid until
    // one succeeds or the deadline elapses.
    loop {
        let remaining = deadline_ms.saturating_sub(now_ms());
        if remaining == 0 {
            // TS qmp.ts:52: lastErr, or the fallback when the deadline
            // elapsed without a single attempt.
            let err = last_err.unwrap_or_else(|| {
                SessionError::Transport(format!(
                    "QMP connect timeout after {}ms",
                    cfg.connect_timeout_ms
                ))
            });
            let _ = ev_tx.try_send(IoEvent::ConnectFailed(err));
            // Every exit path ends the consumer stream uniformly (the event
            // channel closes with the loop either way).
            let _ = ev_tx.try_send(IoEvent::Disconnected);
            return;
        }
        let attempt_budget = Duration::from_millis(remaining.min(cfg.attempt_timeout_ms));
        tokio::select! {
            outcome = transport.connect_async(attempt_budget) => {
                match outcome {
                    Ok(()) => break,
                    Err(e) => {
                        last_err = Some(SessionError::Transport(e.message().to_string()));
                    }
                }
            }
            cmd = cmd_rx.recv() => {
                phase1_gate!(cmd);
            }
        }
        // Backoff: TS `await sleep(Math.min(this.backoffCapMs, deadline - now))`
        // (`qmp.ts:48`), clipped to the remaining budget.
        let remaining = deadline_ms.saturating_sub(now_ms());
        if remaining == 0 {
            continue; // the loop head emits the give-up
        }
        let sleep = Duration::from_millis(cfg.backoff_cap_ms.min(remaining));
        tokio::select! {
            _ = tokio::time::sleep(sleep) => {}
            cmd = cmd_rx.recv() => {
                phase1_gate!(cmd);
            }
        }
    }
    let _ = ev_tx.try_send(IoEvent::TransportUp);

    // Phase 2: hand the already-connected transport to the tested client
    // machine. The connect budget is what remains of phase 1's deadline, so
    // the greeting deadline keeps the TS parity (TS passes `remaining` to
    // `tryConnect`, `qmp.ts:43`).
    let phase1_remaining_ms = deadline_ms.saturating_sub(now_ms()).max(1);
    let mut client = QmpClient::new(
        Box::new(transport),
        ClientConfig {
            connect_timeout_ms: phase1_remaining_ms,
            command_timeout_ms: cfg.command_timeout_ms,
            backoff_cap_ms: cfg.backoff_cap_ms,
        },
    );
    client.connect(now_ms());
    let mut tick = tokio::time::interval(Duration::from_millis(cfg.pump_tick_ms));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // `interval`'s first tick completes immediately: the first pump runs
    // without waiting a full tick.

    loop {
        tokio::select! {
            _ = tick.tick() => {}
            cmd = cmd_rx.recv() => {
                match cmd {
                    None => return,
                    Some(IoCommand::Shutdown) => {
                        let _ = ev_tx.try_send(IoEvent::Disconnected);
                        return;
                    }
                    Some(IoCommand::Submit { cmd, args, timeout_ms, reply }) => {
                        let ack = client.submit(&cmd, args.as_ref(), timeout_ms);
                        let _ = reply.send(ack);
                        continue;
                    }
                }
            }
        }
        let ev = client.pump(now_ms());
        if !forward_pump(&ev_tx, ev) {
            // RS-05: event queue full or consumer gone — tear down rather
            // than grow the queue or spin.
            client.disconnect();
            return;
        }
        if client.phase() == ClientPhase::Disconnected {
            let _ = ev_tx.try_send(IoEvent::Disconnected);
            return;
        }
    }
}

/// Wall-clock milliseconds since the Unix epoch (the caller-supplied clock
/// the client machine expects; RS-04 deadlines are wall-clock bounded).
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}