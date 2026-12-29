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
//!     helpers (:92-100), including the MB→bytes conversion. The Option B
//!     balloon controller (design `docs/designs/host-memory-overcommit-ballooning.md`
//!     §Option B) additionally reads values back: [`QmpIo::query_balloon`]
//!     resolves with the reply's `actual` in MB, and [`QmpIo::guest_stats`]
//!     resolves `qom-get` `guest-stats` samples (primary path
//!     `/machine/peripheral/vb-balloon`, fallback `vb-balloon`) as a
//!     `(last_update_ms, available_mb)` pair — recency is the worker's
//!     decision via [`GuestStats::is_fresh`].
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
//!   - [`QmpIo::submit`] replies are **ack-only** ("the session accepted the
//!     command"): [`QmpSession`](vb_qmp::session::QmpSession) exposes no
//!     pending-id accessor, so results arrive as [`IoEvent::Settled`] /
//!     [`IoEvent::Rejected`] carrying the session's correlation id — there is
//!     no id → reply-channel correlation for plain submits in this layer.
//!     The value-returning helpers are the exception: [`QmpIo::query_balloon`]
//!     and [`QmpIo::guest_stats`] resolve through a reply channel correlated
//!     by the session's monotonically increasing command ids (predicted
//!     exactly by a loop-side counter — every submission enters the run loop
//!     through the command channel, so the prediction cannot drift). The same
//!     correlation gives [`QmpIo::set_balloon`] and [`QmpIo::negotiate`]
//!     **settled** results (M-14): a QEMU error reply surfaces as
//!     `Err(IoError::Qmp)` instead of being swallowed behind an ack, as the
//!     TS oracle's ack-only `setBalloon` did.
//!   - The session enforces capability negotiation (W4-1): every command
//!     except `qmp_capabilities` is refused with [`IoError::NotNegotiated`]
//!     until [`QmpIo::negotiate`] resolves. Callers must negotiate after the
//!     [`IoEvent::Greeting`] (real QEMU enforces the same rule).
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
use vb_qmp::session::{NEGOTIATION_COMMAND, SessionError, Settled};
use vb_qmpclient::balloon_actual_bytes;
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
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IoError {
    /// The run loop has stopped (or is stopping): the command channel is
    /// closed, so nothing can be delivered.
    Shutdown,
    /// The command was rejected by the session's not-connected gate (TS
    /// `execute` throws "QMP not connected", `qmp.ts:108`): the run loop is
    /// still in its phase 1 connect retry, or the connection was lost.
    NotConnected,
    /// The command was rejected by the session's capability-negotiation gate
    /// (W4-1): `qmp_capabilities` has not settled successfully on this
    /// connection yet, so real QEMU would reject every command. Negotiate
    /// first with [`QmpIo::negotiate`].
    NotNegotiated,
    /// The command settled with a QMP error reply (design §Option B: qom-get
    /// failed on both balloon-device paths, or query-balloon errored). Carries
    /// the formatted class/desc text (matches
    /// [`SessionError::message`](vb_qmp::session::SessionError::message)).
    Qmp(String),
    /// The settled reply's `return` was missing or not the expected shape
    /// (e.g. `query-balloon` without `actual`, or `guest-stats` without
    /// `last-update`/`stats.stat-available-memory`).
    Malformed(&'static str),
}

impl std::fmt::Display for IoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            IoError::Shutdown => write!(f, "QMP run loop stopped"),
            IoError::NotConnected => write!(f, "QMP not connected"),
            IoError::NotNegotiated => {
                write!(f, "QMP capabilities not negotiated (send qmp_capabilities first)")
            }
            IoError::Qmp(msg) => write!(f, "QMP error: {msg}"),
            IoError::Malformed(what) => write!(f, "unexpected QMP reply: {what}"),
        }
    }
}

impl std::error::Error for IoError {}

/// A `qom-get guest-stats` sample from the balloon device (design §Option B
/// "Signals"): the wall-clock time of the device's most recent guest stats
/// poll and the free-memory figure the guest reported.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GuestStats {
    /// `last-update` (host wall-clock **seconds** of the most recent guest
    /// poll — `guest-stats-polling-interval` on the device line drives it)
    /// converted to ms at decode.
    pub last_update_ms: u64,
    /// `stats.stat-available-memory` (bytes) converted to whole MB (floor).
    pub available_mb: u64,
}

impl GuestStats {
    /// The freshness rule (design §Option B "QMP surface"): a sample is
    /// usable iff its stats poll happened within `3 × poll_ms` of `now_ms`
    /// (both wall-clock). The second half of the rule —
    /// `stats.stat-available-memory` must be present — holds by construction:
    /// [`QmpIo::guest_stats`] only resolves samples whose payload carried
    /// both fields.
    ///
    /// `last_update_ms == 0` (the device never completed a poll) or a
    /// zero/absent polling interval are always stale.
    pub fn is_fresh(&self, now_ms: u64, poll_ms: u64) -> bool {
        self.last_update_ms != 0 && poll_ms != 0 &&
            now_ms.saturating_sub(self.last_update_ms) <= 3_u64.saturating_mul(poll_ms)
    }
}

/// A command for the run loop (private wire type).
enum IoCommand {
    /// [`QmpIo::submit`]: the session accepts or rejects; the oneshot carries
    /// the ack only (see the module docs).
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
    /// [`QmpIo::set_balloon`] / [`QmpIo::negotiate`]: like `Submit`, but the
    /// oneshot resolves when the command's reply settles (M-14): `Ok(())`
    /// on a success reply, `Err(IoError::Qmp)` on an error reply,
    /// `Err(IoError::Shutdown)` when a teardown rejected it.
    SubmitSettled {
        /// Command name as submitted.
        cmd: String,
        /// Optional command arguments.
        args: Option<Value>,
        /// Per-command timeout in ms as submitted.
        timeout_ms: u64,
        /// Result channel, resolved on settlement (see above).
        reply: oneshot::Sender<Result<(), IoError>>,
    },
    /// [`QmpIo::query_balloon`]: like `Submit`, but the oneshot resolves
    /// with the reply's `actual` (MB) instead of an ack.
    QueryBalloon {
        /// Per-command timeout in ms as submitted.
        timeout_ms: u64,
        /// Result channel: `Ok(mb)` = settled with `actual` decoded to MB.
        reply: oneshot::Sender<Result<u64, IoError>>,
    },
    /// [`QmpIo::guest_stats`]: `qom-get` the balloon device's `guest-stats`
    /// property. The run loop retries once on the fallback device path when
    /// the primary path errors or the payload is missing fields, then
    /// resolves the oneshot.
    GuestStats {
        /// Per-command timeout in ms as submitted.
        timeout_ms: u64,
        /// Result channel: `Ok(sample)` = settled with both fields decoded.
        reply: oneshot::Sender<Result<GuestStats, IoError>>,
    },
    /// [`QmpIo::shutdown`]: tear down and stop.
    Shutdown,
}

/// The balloon-device paths searched by [`QmpIo::guest_stats`], in order
/// (design §Option B "QMP surface": primary `/machine/peripheral/vb-balloon`,
/// fallback `vb-balloon`). QEMU registers `-device …id=vb-balloon` under the
/// peripheral container; the bare id covers older/alternate layouts.
const GUEST_STATS_PATHS: [&str; 2] = ["/machine/peripheral/vb-balloon", "vb-balloon"];
/// The `qom-get` property that returns the stats dict.
const GUEST_STATS_PROPERTY: &str = "guest-stats";

/// One outstanding value-returning command (query-balloon / qom-get) whose
/// reply has not settled yet. Correlated by the session's command id, which
/// the run loop predicts exactly (see [`predict_next_id`]).
struct PendingReply {
    /// The session correlation id this command was submitted with.
    id: String,
    kind: PendingKind,
}

/// What to do with the next settlement matching a [`PendingReply`]'s id.
/// The `attempt` on [`PendingKind::GuestStats`] is the index into
/// [`GUEST_STATS_PATHS`] of the qom-get try it awaits (0 = primary path,
/// 1 = fallback path).
enum PendingKind {
    /// A settled-ack command (`balloon` / `qmp_capabilities`): resolve with
    /// `Ok(())` on a success reply, the mapped error otherwise (M-14).
    Ack(oneshot::Sender<Result<(), IoError>>),
    /// `query-balloon`: decode `actual` to MB.
    Balloon(oneshot::Sender<Result<u64, IoError>>),
    /// `qom-get guest-stats` at attempt `attempt` of `GUEST_STATS_PATHS`.
    GuestStats {
        attempt: usize,
        timeout_ms: u64,
        reply: oneshot::Sender<Result<GuestStats, IoError>>,
    },
}

/// Predict the id the session will assign to the next accepted command.
/// The session hands out monotonically increasing decimal ids per client
/// instance (never reset, including across transport replacement — see
/// `vb_qmp::session::PendingCommand::id`), and every submission enters the
/// run loop through one place, so a loop-side counter matches exactly as
/// long as the counter only advances when the submission succeeded.
fn predict_next_id(submit_seq: &mut u64) -> Option<String> {
    *submit_seq = submit_seq.checked_add(1)?;
    Some((*submit_seq).to_string())
}

/// A handle to a running QMP run loop. Cloning is cheap (channel sender);
/// every clone talks to the same loop. [`shutdown`](Self::shutdown) is the
/// clean stop (it emits [`IoEvent::Disconnected`] first, when the event
/// channel has room); dropping every clone ends the loop silently once the
/// command channel closes.
#[derive(Clone)]
pub struct QmpIo {
    cmd_tx: mpsc::Sender<IoCommand>,
}

impl QmpIo {
    /// Spawn the run loop for `endpoint`.
    ///
    /// The loop runs on a dedicated, named OS thread (`vb-qmp-io`) inside its
    /// own current-thread runtime — the house pattern of the sibling IO
    /// layers (`vb-mux-io`, `vb-egress-io`). Keeping the loop OFF the caller's
    /// runtime is deliberate: dropping that runtime never waits for the loop,
    /// so teardown cannot deadlock on drop order (the loop's last command
    /// sender may live in the very structure whose runtime drop is blocked —
    /// see `docs/designs/host-memory-overcommit-ballooning.md` Follow-ups).
    /// The thread is detached: it ends on [`shutdown`](Self::shutdown) or when
    /// every [`QmpIo`] clone drops (the command channel closes); a panicking
    /// loop surfaces as channel closure (the consumer sees the event channel
    /// close), never as a propagated panic. No caller runtime context is
    /// required.
    pub fn spawn(endpoint: QmpEndpoint, cfg: IoConfig) -> io::Result<(QmpIo, IoEvents)> {
        cfg.validate()?;
        let (cmd_tx, cmd_rx) = mpsc::channel(cfg.cmd_queue_cap);
        let (ev_tx, ev_rx) = mpsc::channel(cfg.event_queue_cap);
        std::thread::Builder::new()
            .name("vb-qmp-io".to_owned())
            .spawn(move || {
                // A runtime-build failure drops cmd_rx/ev_tx on the closure's
                // unwind: consumers observe channel closure, same as a
                // panicking loop.
                let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return;
                };
                rt.block_on(run_loop(endpoint, cfg, cmd_rx, ev_tx));
            })?;
        Ok((QmpIo { cmd_tx }, IoEvents { ev_rx }))
    }

    /// Submit a command (TS `execute`, `qmp.ts:107-128`): the session
    /// enforces the not-connected gate, the monotonic id sequence and the
    /// FIFO queue, and arms the per-command deadline at submit time.
    ///
    /// The returned future resolves with the **ack**: `Ok(())` = the session
    /// accepted the command, `Err(IoError::NotConnected)` = the not-connected
    /// gate (the loop is still connecting, or the connection was lost),
    /// `Err(IoError::NotNegotiated)` = the capability-negotiation gate (W4-1:
    /// call [`negotiate`](Self::negotiate) first). The command's *result*
    /// arrives later as [`IoEvent::Settled`] / [`IoEvent::Rejected`] — there
    /// is no id → reply correlation for plain submits in this layer.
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
            Err(e) => Err(submit_error(&e)),
        }
    }

    /// Submit a command whose **result** the caller awaits (internal wire:
    /// [`IoCommand::SubmitSettled`]): the oneshot resolves when the command's
    /// reply settles — `Ok(())` on a success reply, `Err(IoError::Qmp)` on a
    /// QEMU error reply (M-14: the error is surfaced, not swallowed),
    /// `Err(IoError::Shutdown)` when a teardown (transport loss, command
    /// timeout, loop stop) rejected it. Submission-gate errors
    /// ([`IoError::NotConnected`] / [`IoError::NotNegotiated`]) resolve
    /// immediately.
    async fn submit_settled(
        &self,
        cmd: &str,
        args: Option<&Value>,
        timeout_ms: u64,
    ) -> Result<(), IoError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(IoCommand::SubmitSettled {
                cmd: cmd.to_string(),
                args: args.cloned(),
                timeout_ms,
                reply: reply_tx,
            })
            .await
            .map_err(|_| IoError::Shutdown)?;
        reply_rx.await.map_err(|_| IoError::Shutdown)?
    }

    /// Complete the QMP capability negotiation (W4-1): submit
    /// `qmp_capabilities` and resolve when its reply settles. Until this
    /// resolves `Ok(())` the session refuses every other command with
    /// [`IoError::NotNegotiated`] — real QEMU rejects every command
    /// pre-negotiation, and a rejection lost on the wire would otherwise
    /// surface as a bare command timeout. A fresh connection (including a
    /// reconnect) requires a fresh negotiation.
    pub async fn negotiate(&self, timeout_ms: u64) -> Result<(), IoError> {
        self.submit_settled(NEGOTIATION_COMMAND, None, timeout_ms)
            .await
    }

    /// Set the balloon target in MB (TS `setBalloon`, `qmp.ts:93-95`): the
    /// MB→bytes conversion mirrors [`QmpClient::set_balloon`] (the `value`
    /// argument QEMU expects is bytes).
    ///
    /// **Settled, not ack-only** (M-14): the returned future resolves when
    /// QEMU's reply settles — `Ok(())` on success, `Err(IoError::Qmp)` when
    /// QEMU rejected the command (e.g. an invalid target size), and
    /// `Err(IoError::Shutdown)` when a teardown rejected it before an answer.
    /// The TS oracle's `setBalloon` was ack-only and silently swallowed the
    /// error reply; callers (the Option B balloon controller) must be able to
    /// observe a failed move and not apply it.
    pub async fn set_balloon(&self, mb: u64, timeout_ms: u64) -> Result<(), IoError> {
        let value = mb as f64 * 1024.0 * 1024.0;
        let args = Value::Obj(vec![("value".to_string(), Value::Number(value))]);
        self.submit_settled("balloon", Some(&args), timeout_ms).await
    }

    /// Query the current balloon size (TS `queryBalloon`, `qmp.ts:98-100`):
    /// resolves with the reply's `actual` field — the guest RAM the balloon
    /// currently leaves the guest, per §Option B "actual = query-balloon" —
    /// converted from bytes to whole MB (floor).
    ///
    /// Unlike [`submit`](Self::submit), this is **not** ack-only: the oneshot
    /// resolves when the reply settles (`Ok(mb)`), or fails with
    /// [`IoError::Qmp`] on an error reply, [`IoError::Malformed`] when the
    /// `actual` field is missing/non-numeric, and [`IoError::Shutdown`] /
    /// [`IoError::NotConnected`] as with [`submit`](Self::submit). The
    /// [`IoEvent::Settled`] is still forwarded on the event stream — the
    /// result channel is additive, so existing consumers are unaffected.
    pub async fn query_balloon(&self, timeout_ms: u64) -> Result<u64, IoError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(IoCommand::QueryBalloon { timeout_ms, reply: reply_tx })
            .await
            .map_err(|_| IoError::Shutdown)?;
        reply_rx.await.map_err(|_| IoError::Shutdown)?
    }

    /// Read the balloon device's `guest-stats` dict (design §Option B "QMP
    /// surface"): `qom-get` of property `guest-stats` on
    /// `/machine/peripheral/vb-balloon`, falling back to `vb-balloon` when
    /// the first path errors or the reply lacks the expected fields.
    ///
    /// Resolves with the `(last_update_ms, available_mb)` pair — the stats
    /// poll's wall-clock timestamp (`last-update`, host seconds → ms) and
    /// `stats.stat-available-memory` (bytes → whole MB, floor). Recency is
    /// the caller's decision via [`GuestStats::is_fresh`] (fresh iff
    /// `last-update` within `3 ×` the controller's poll interval); presence
    /// of both fields is enforced here — a reply without
    /// `last-update`/`stats.stat-available-memory` resolves
    /// [`IoError::Malformed`].
    pub async fn guest_stats(&self, timeout_ms: u64) -> Result<GuestStats, IoError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(IoCommand::GuestStats { timeout_ms, reply: reply_tx })
            .await
            .map_err(|_| IoError::Shutdown)?;
        reply_rx.await.map_err(|_| IoError::Shutdown)?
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
                Some(IoCommand::SubmitSettled { reply, .. }) => {
                    let _ = reply.send(Err(IoError::NotConnected));
                }
                Some(IoCommand::QueryBalloon { reply, .. }) => {
                    let _ = reply.send(Err(IoError::NotConnected));
                }
                Some(IoCommand::GuestStats { reply, .. }) => {
                    let _ = reply.send(Err(IoError::NotConnected));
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

    // Value-returning command bookkeeping (design §Option B): the balloon
    // helpers correlate replies by the session's monotonic command ids.
    let mut pending: Vec<PendingReply> = Vec::new();
    let mut submit_seq: u64 = 0;

    loop {
        tokio::select! {
            _ = tick.tick() => {}
            cmd = cmd_rx.recv() => {
                match cmd {
                    None => return,
                    Some(IoCommand::Shutdown) => {
                        // Outstanding value-command senders are dropped here;
                        // their callers resolve as `IoError::Shutdown`.
                        let _ = ev_tx.try_send(IoEvent::Disconnected);
                        return;
                    }
                    Some(IoCommand::Submit { cmd, args, timeout_ms, reply }) => {
                        let ack = client.submit(&cmd, args.as_ref(), timeout_ms);
                        // The session consumes a correlation id for EVERY
                        // accepted command (ack-only or value-returning), so
                        // the id-prediction counter advances here too.
                        if ack.is_ok() {
                            submit_seq = submit_seq.saturating_add(1);
                        }
                        let _ = reply.send(ack);
                        continue;
                    }
                    Some(IoCommand::SubmitSettled { cmd, args, timeout_ms, reply }) => {
                        match client.submit(&cmd, args.as_ref(), timeout_ms) {
                            Ok(()) => match predict_next_id(&mut submit_seq) {
                                Some(id) => pending.push(PendingReply {
                                    id,
                                    kind: PendingKind::Ack(reply),
                                }),
                                None => {
                                    let _ = reply.send(Err(IoError::Shutdown));
                                }
                            },
                            Err(e) => {
                                let _ = reply.send(Err(submit_error(&e)));
                            }
                        }
                        continue;
                    }
                    Some(IoCommand::QueryBalloon { timeout_ms, reply }) => {
                        match client.submit("query-balloon", None, timeout_ms) {
                            Ok(()) => match predict_next_id(&mut submit_seq) {
                                Some(id) => pending.push(PendingReply {
                                    id,
                                    kind: PendingKind::Balloon(reply),
                                }),
                                None => {
                                    let _ = reply.send(Err(IoError::Shutdown));
                                }
                            },
                            Err(e) => {
                                let _ = reply.send(Err(submit_error(&e)));
                            }
                        }
                        continue;
                    }
                    Some(IoCommand::GuestStats { timeout_ms, reply }) => {
                        submit_guest_stats(
                            &mut client,
                            &mut submit_seq,
                            &mut pending,
                            0,
                            timeout_ms,
                            reply,
                        );
                        continue;
                    }
                }
            }
        }
        let ev = client.pump(now_ms());
        // Resolve outstanding value commands against this pump's
        // settlements/rejections BEFORE forwarding: the event stream is
        // unchanged either way (the result channels are additive).
        drain_replies(&ev, &mut pending, &mut client, &mut submit_seq);
        if !forward_pump(&ev_tx, ev) {
            // RS-05: event queue full or consumer gone — tear down rather
            // than grow the queue or spin.
            client.disconnect();
            return;
        }
        // M-11: the session detected a protocol violation (an oversized
        // unterminated line) and tore itself down during the pump; the client
        // machine cannot observe that self-teardown, so end the loop here.
        // `disconnect` closes the transport; outstanding value commands
        // resolve as `IoError::Shutdown` when `pending` drops.
        if client.session().protocol_violation().is_some() {
            client.disconnect();
            let _ = ev_tx.try_send(IoEvent::Disconnected);
            return;
        }
        if client.phase() == ClientPhase::Disconnected {
            let _ = ev_tx.try_send(IoEvent::Disconnected);
            return;
        }
    }
}

/// Submit `qom-get guest-stats` against `GUEST_STATS_PATHS[attempt]`, queuing
/// a [`PendingReply`] correlated by the predicted id. A session gate failure
/// resolves the caller's oneshot immediately (the command never entered the
/// session, so the id counter stays untouched).
fn submit_guest_stats(
    client: &mut QmpClient,
    submit_seq: &mut u64,
    pending: &mut Vec<PendingReply>,
    attempt: usize,
    timeout_ms: u64,
    reply: oneshot::Sender<Result<GuestStats, IoError>>,
) {
    let args = Value::Obj(vec![
        ("path".to_string(), Value::Str(GUEST_STATS_PATHS[attempt].to_string())),
        ("property".to_string(), Value::Str(GUEST_STATS_PROPERTY.to_string())),
    ]);
    match client.submit("qom-get", Some(&args), timeout_ms) {
        Ok(()) => match predict_next_id(submit_seq) {
            Some(id) => pending.push(PendingReply {
                id,
                kind: PendingKind::GuestStats { attempt, timeout_ms, reply },
            }),
            None => {
                let _ = reply.send(Err(IoError::Shutdown));
            }
        },
        Err(e) => {
            let _ = reply.send(Err(submit_error(&e)));
        }
    }
}

/// Correlate one pump's settlements and rejections against the outstanding
/// value-returning commands, resolving their oneshots (in settlement order).
fn drain_replies(ev: &ClientEvent, pending: &mut Vec<PendingReply>, client: &mut QmpClient, submit_seq: &mut u64) {
    for settled in ev.settled.iter().chain(ev.rejected.iter()) {
        settle_pending(pending, settled, client, submit_seq);
    }
}

/// One settlement: find the pending reply whose id the session assigned to
/// the command, then resolve or apply the guest-stats fallback.
fn settle_pending(
    pending: &mut Vec<PendingReply>,
    settled: &Settled,
    client: &mut QmpClient,
    submit_seq: &mut u64,
) {
    let id = match settled {
        Settled::Ok { id, .. } | Settled::Err { id, .. } => id,
    };
    let Some(pos) = pending.iter().position(|p| &p.id == id) else {
        // A plain submit's settlement (or a stale id) — forwarded to the
        // event stream like before, no result channel involved.
        return;
    };
    let entry = pending.remove(pos);
    match entry.kind {
        PendingKind::Ack(reply) => match settled {
            Settled::Ok { .. } => {
                let _ = reply.send(Ok(()));
            }
            Settled::Err { error, .. } => {
                let _ = reply.send(Err(settle_error(error)));
            }
        },
        PendingKind::Balloon(reply) => match settled {
            Settled::Ok { ret, .. } => match ret.as_ref().and_then(balloon_actual_mb) {
                Some(mb) => {
                    let _ = reply.send(Ok(mb));
                }
                None => {
                    let _ = reply.send(Err(IoError::Malformed(
                        "query-balloon: reply missing field \"actual\"",
                    )));
                }
            },
            Settled::Err { error, .. } => {
                let _ = reply.send(Err(settle_error(error)));
            }
        },
        PendingKind::GuestStats { attempt, timeout_ms, reply } => {
            // Primary-path failure or a malformed payload retries once on the
            // fallback path; the second attempt is final.
            let retryable = match settled {
                Settled::Ok { ret, .. } => ret.as_ref().and_then(guest_stats_from_reply).is_none(),
                Settled::Err { error, .. } => matches!(error, SessionError::Qmp { .. }),
            };
            if retryable && attempt + 1 < GUEST_STATS_PATHS.len() {
                submit_guest_stats(client, submit_seq, pending, attempt + 1, timeout_ms, reply);
                return;
            }
            match settled {
                Settled::Ok { ret, .. } => match ret.as_ref().and_then(guest_stats_from_reply) {
                    Some(stats) => {
                        let _ = reply.send(Ok(stats));
                    }
                    None => {
                        let _ = reply.send(Err(IoError::Malformed(
                            "guest-stats: reply missing last-update/stats.stat-available-memory",
                        )));
                    }
                },
                Settled::Err { error, .. } => {
                    let _ = reply.send(Err(settle_error(error)));
                }
            }
        }
    }
}

/// Map a submission-rejection error from the session (its not-connected and
/// not-negotiated gates reject at submit time) to the public error, matching
/// the ack path of [`QmpIo::submit`].
fn submit_error(e: &SessionError) -> IoError {
    match e {
        SessionError::NotConnected => IoError::NotConnected,
        SessionError::NotNegotiated => IoError::NotNegotiated,
        _ => IoError::Shutdown,
    }
}

/// Map a settled/rejected error to the public error: QMP error replies are
/// surfaced verbatim ([`IoError::Qmp`]); teardown errors (transport failures,
/// command timeouts, disconnects) mean the run loop is dying, so the caller
/// sees [`IoError::Shutdown`] (the precise kind remains visible on the
/// forwarded event stream).
fn settle_error(e: &SessionError) -> IoError {
    match e {
        SessionError::Qmp { .. } => IoError::Qmp(e.message()),
        SessionError::NotConnected => IoError::NotConnected,
        _ => IoError::Shutdown,
    }
}

/// Whole MB from bytes (floor). The TS oracle ships bytes
/// (`queryBalloon` → `{ actual: number }` bytes, `qmp.ts:98-99`); the Option
/// B design reads balloon sizes in MB, and its ≥ 16 MB confirm tolerance
/// absorbs the floor's page-rounding error.
fn bytes_to_mb(bytes: u64) -> u64 {
    bytes / (1024 * 1024)
}

/// The `query-balloon` reply's `actual` field in whole MB, reusing the port's
/// shared byte decoder.
fn balloon_actual_mb(ret: &Value) -> Option<u64> {
    balloon_actual_bytes(ret).map(bytes_to_mb)
}

/// Decode a settled `qom-get guest-stats` `return` dict in the **real QEMU
/// schema** (`docs/interop/virtio-balloon-stats.rst` at the pinned QEMU):
/// top-level `last-update` (host wall-clock **seconds** of the last guest
/// poll, 0 = never) plus the stat keys nested under `stats`, of which
/// `stat-available-memory` (bytes) is the one the controller reads.
/// `None` when either field is missing or not a finite non-negative number
/// (a `-1` unsupported-stat sentinel fails the decode).
fn guest_stats_from_reply(ret: &Value) -> Option<GuestStats> {
    let last_update_s = ret
        .get("last-update")
        .and_then(Value::as_f64)
        .filter(|f| f.is_finite() && *f >= 0.0)
        .map(|f| f as u64)?;
    let available = ret
        .get("stats")
        .and_then(|stats| stats.get("stat-available-memory"))
        .and_then(Value::as_f64)
        .filter(|f| f.is_finite() && *f >= 0.0)
        .map(|f| f as u64)?;
    Some(GuestStats {
        // QEMU stamps seconds (host clock, `g_get_real_time()`); the
        // freshness math is wall-clock ms.
        last_update_ms: last_update_s.saturating_mul(1000),
        available_mb: bytes_to_mb(available),
    })
}

/// Wall-clock milliseconds since the Unix epoch (the caller-supplied clock
/// the client machine expects; RS-04 deadlines are wall-clock bounded).
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::{
        balloon_actual_mb, bytes_to_mb, guest_stats_from_reply, GuestStats, Value,
    };

    #[test]
    fn bytes_to_mb_floors_on_mebibyte_boundaries() {
        assert_eq!(bytes_to_mb(0), 0);
        assert_eq!(bytes_to_mb(1048575), 0);
        assert_eq!(bytes_to_mb(1048576), 1);
        // The e2e fixture's 268435456-byte reply (256 * 2^20).
        assert_eq!(bytes_to_mb(268435456), 256);
        // QEMU page-rounds the balloon: actual can land a few pages off a
        // MiB boundary; the floor keeps the MB figure stable.
        assert_eq!(bytes_to_mb(268439552), 256);
        assert_eq!(bytes_to_mb(268435456 + 2_147_483_648), 2304);
    }

    #[test]
    fn balloon_actual_mb_decodes_only_finite_actual() {
        let ok: Value = json_obj(&[("actual", Value::Number(268435456.0))]);
        assert_eq!(balloon_actual_mb(&ok), Some(256));
        // Negative / non-numeric / missing actual is not a usable sample.
        let neg: Value = json_obj(&[("actual", Value::Number(-1.0))]);
        assert_eq!(balloon_actual_mb(&neg), None);
        assert_eq!(balloon_actual_mb(&Value::Obj(Vec::new())), None);
        assert_eq!(balloon_actual_mb(&Value::Null), None);
        let nan: Value = json_obj(&[("actual", Value::Number(f64::NAN))]);
        assert_eq!(balloon_actual_mb(&nan), None);
    }

    #[test]
    fn guest_stats_from_reply_decodes_the_real_qemu_schema() {
        // Real QEMU `qom-get guest-stats` shape (virtio-balloon-stats.rst at
        // the pinned QEMU): top-level `last-update` in host wall-clock
        // SECONDS, stat keys nested under `stats` with values in bytes. The
        // extra stat keys the controller never reads prove tolerant parsing.
        let full: Value = json_obj(&[
            ("last-update", Value::Number(1_475_399_199.0)),
            (
                "stats",
                json_obj(&[
                    ("stat-swap-in", Value::Number(0.0)),
                    ("stat-free-memory", Value::Number(2_147_483_648.0)),
                    ("stat-total-memory", Value::Number(4_294_967_296.0)),
                    ("stat-available-memory", Value::Number(3_221_225_472.0)),
                    ("stat-disk-caches", Value::Number(536_870_912.0)),
                ]),
            ),
        ]);
        let s = guest_stats_from_reply(&full).expect("both fields present");
        assert_eq!(
            s,
            // seconds → ms at decode (freshness math is ms); bytes → MB.
            GuestStats {
                last_update_ms: 1_475_399_199_000,
                available_mb: 3072
            }
        );

        // Missing either field (the "stats.stat-available-memory present"
        // condition of the freshness rule) fails the decode instead of
        // fabricating a sample.
        let no_update: Value = json_obj(&[(
            "stats",
            json_obj(&[("stat-available-memory", Value::Number(4096.0))]),
        )]);
        assert_eq!(guest_stats_from_reply(&no_update), None);
        let no_stats: Value = json_obj(&[("last-update", Value::Number(1.0))]);
        assert_eq!(guest_stats_from_reply(&no_stats), None);
        // The nested dict exists but lacks the one key the controller reads.
        let no_available: Value = json_obj(&[
            ("last-update", Value::Number(1.0)),
            (
                "stats",
                json_obj(&[
                    ("stat-free-memory", Value::Number(1.0)),
                    ("stat-total-memory", Value::Number(2.0)),
                ]),
            ),
        ]);
        assert_eq!(guest_stats_from_reply(&no_available), None);
        assert_eq!(guest_stats_from_reply(&Value::Obj(Vec::new())), None);
        assert_eq!(guest_stats_from_reply(&Value::Null), None);

        // Non-numeric fields and the `-1` unsupported-stat sentinel are not
        // usable samples either.
        let not_numbers: Value = json_obj(&[
            ("last-update", Value::Str("soon".to_string())),
            ("stats", Value::Str("plenty".to_string())),
        ]);
        assert_eq!(guest_stats_from_reply(&not_numbers), None);
        let sentinel: Value = json_obj(&[
            ("last-update", Value::Number(1_475_399_199.0)),
            (
                "stats",
                json_obj(&[("stat-available-memory", Value::Number(-1.0))]),
            ),
        ]);
        assert_eq!(guest_stats_from_reply(&sentinel), None);
    }

    #[test]
    fn is_fresh_rule_bounds_last_update_to_three_poll_intervals() {
        let now = 10_000_000;
        let poll_ms = 15_000;
        let fresh = |last_update_ms| {
            GuestStats { last_update_ms, available_mb: 1024 }
                .is_fresh(now, poll_ms)
        };
        // Exactly 3 × poll_ms is still fresh; older than that is stale.
        assert!(fresh(now));
        assert!(fresh(now - 45_000));
        assert!(!fresh(now - 45_001));
        assert!(!fresh(now - 60_000));
        // Never polled (QEMU's initial 0) is stale until the first poll.
        assert!(!fresh(0));
        // A zero/absent polling interval can never be fresh.
        assert!(!GuestStats { last_update_ms: now, available_mb: 0 }.is_fresh(now, 0));
        // Clock skew (sample timestamped in the future) counts as fresh —
        // host and QEMU share a wall clock, so this is a clock-step edge.
        assert!(fresh(now + 100));
    }

    /// Tiny helper: a JSON object from an ordered key/value pair list.
    fn json_obj(pairs: &[(&str, Value)]) -> Value {
        Value::Obj(
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        )
    }
}