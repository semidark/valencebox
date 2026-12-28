//! Socket transport adapter: pumps bytes between a QEMU chardev socket and
//! the pure [`vb_mux::MuxChannel`] state machine (host role).
//!
//! Topology per connection ("session"):
//!
//! ```text
//! socket --reader task--> in_rx --pump (owns MuxChannel)--> out_tx -->writer task--> socket
//!                              ^                    |
//!                        cmd_rx <---- Transport ----+--> events
//! ```
//!
//! The pump owns the [`MuxChannel`] across reconnects (a guest daemon
//! restart is just a repeated HELLO → [`vb_mux::Event::PeerRestarted`]); a
//! channel killed by liveness timeout or protocol error is replaced with a
//! fresh one before the next connect. All queues are bounded mpsc channels
//! (RS-05): a slow socket backpressures the pump, a slow event consumer
//! backpressures the pump, and command replies are oneshots awaited under a
//! deadline (RS-04).
//!
//! Threading: `vb_mux::MuxChannel` is `!Send` (its open handler is a plain
//! `dyn FnMut`), so the pump cannot be `tokio::spawn`ed on a work-stealing
//! runtime. Each [`Transport`] therefore runs its supervisor on a dedicated
//! OS thread hosting a current-thread tokio runtime; the reader/writer
//! socket tasks are spawned on that runtime. All host code stays
//! `#![forbid(unsafe_code)]`.

use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{interval_at, sleep, timeout, Instant, MissedTickBehavior};

use vb_mux::{Event, MuxChannel, Role, PING_INTERVAL_MS};

use crate::address::{Address, Socket};
use crate::error::Error;

/// Socket read chunk size for the reader task.
const READ_BUF: usize = 64 * 1024;
/// Bounded inbound byte-queue depth (reader task → pump).
const IN_QUEUE: usize = 32;
/// Bounded outbound frame-queue depth (pump → writer task).
const OUT_QUEUE: usize = 32;
/// Bounded command queue depth (API → pump).
const CMD_QUEUE: usize = 64;
/// Bounded event queue depth (pump → API consumer).
const EVENT_QUEUE: usize = 64;
/// Grace given to the writer task to flush queued frames on session end.
const WRITER_GRACE: Duration = Duration::from_secs(1);

/// Reconnect budget applied per disconnect (and to the initial connect).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Retry {
    /// Total connect attempts (initial connect, and again per disconnect).
    /// Clamped to at least 1.
    pub attempts: u32,
    /// Delay between attempts.
    pub delay: Duration,
}

impl Retry {
    /// Never reconnect: one connect attempt per disconnect.
    pub const fn none() -> Retry {
        Retry {
            attempts: 1,
            delay: Duration::ZERO,
        }
    }

    /// The design default: reconnect at least once after a disconnect.
    pub fn at_least_once() -> Retry {
        Retry {
            attempts: 2,
            delay: Duration::from_millis(50),
        }
    }

    /// Explicit budget.
    pub const fn new(attempts: u32, delay: Duration) -> Retry {
        Retry {
            attempts: if attempts == 0 { 1 } else { attempts },
            delay,
        }
    }
}

impl Default for Retry {
    fn default() -> Retry {
        Retry::at_least_once()
    }
}

/// Tunables for [`Transport::connect`].
#[derive(Debug, Clone)]
pub struct TransportOptions {
    /// Reconnect budget (default: [`Retry::at_least_once`]).
    pub retry: Retry,
    /// Real-time cadence of liveness ticks (default: half the ping interval).
    pub tick_interval: Duration,
    /// Injected-time advance per tick (M-08). `None` (default): the injected
    /// clock tracks real time — each tick advances by the milliseconds
    /// actually elapsed since the previous tick, so the channel's timers keep
    /// their documented wall-clock durations (PING every 10 s, PONG timeout
    /// 30 s, OPEN timeout 180 s) at the real `tick_interval` cadence.
    /// `Some(step)`: a fixed injected-ms per tick — a deliberate skew for
    /// test fast-forward (e.g. 1 s of injected time per 5 ms tick). The
    /// pre-fix default advanced 1000 ms per 5000 ms tick, running liveness
    /// 5x slow (PING every 50 s, PONG timeout 150 s, OPEN timeout 15 min).
    pub tick_step_ms: Option<u64>,
    /// Deadline for every command reply (RS-04, default: 30 s).
    pub cmd_timeout: Duration,
}

impl TransportOptions {
    /// Injected-clock advance for a tick that fired `elapsed` after the
    /// previous tick (see [`TransportOptions::tick_step_ms`]).
    #[must_use]
    pub(crate) fn step_for(&self, elapsed: Duration) -> u64 {
        self.tick_step_ms.unwrap_or_else(|| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
    }
}

impl Default for TransportOptions {
    fn default() -> TransportOptions {
        TransportOptions {
            retry: Retry::at_least_once(),
            // Half the ping interval: the channel pings at most once per
            // elapsed interval, so this cadence keeps PING/PONG timing
            // within one tick of the oracle's 10 s timer.
            tick_interval: Duration::from_millis(PING_INTERVAL_MS / 2),
            // Injected clock tracks real time (M-08).
            tick_step_ms: None,
            cmd_timeout: Duration::from_secs(30),
        }
    }
}

/// How a connection (session) ended. Reconnectable variants restart the
/// session when the [`Retry`] budget allows; the budget being spent surfaces
/// as `SessionEnd::ConnectFailed`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionEnd {
    /// The peer closed the socket (clean EOF).
    PeerClosed,
    /// A socket error terminated the session (message is the OS error).
    Io(String),
    /// The connect budget was spent; the transport is finished.
    ConnectFailed(String),
    /// The channel died (liveness timeout or protocol error): the socket is
    /// dropped and a fresh channel takes over on the next connect.
    ChannelDied(&'static str),
    /// Clean shutdown was requested via [`Transport::shutdown`] (or the
    /// handle was dropped / the event consumer went away).
    Shutdown,
}

impl std::fmt::Display for SessionEnd {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SessionEnd::PeerClosed => write!(f, "peer closed the socket"),
            SessionEnd::Io(msg) => write!(f, "socket error: {msg}"),
            SessionEnd::ConnectFailed(msg) => write!(f, "connect budget spent: {msg}"),
            SessionEnd::ChannelDied(reason) => write!(f, "channel died: {reason}"),
            SessionEnd::Shutdown => write!(f, "clean shutdown"),
        }
    }
}

/// What the adapter reports to its consumer: the channel's protocol events
/// plus session lifecycle transitions, in wire order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportEvent {
    /// The channel may open streams (peer HELLO seen).
    Ready,
    /// Peer accepted our OPEN.
    Opened {
        /// Stream id.
        id: u32,
        /// Opened target.
        target: String,
    },
    /// Peer refused our OPEN.
    Refused {
        /// Stream id.
        id: u32,
        /// Refusal reason.
        reason: String,
    },
    /// Peer opened a stream toward us; our accept handler decided.
    StreamIncoming {
        /// Stream id.
        id: u32,
        /// Target string.
        target: String,
    },
    /// Stream released (both FINs, or reset).
    StreamDone {
        /// Stream id.
        id: u32,
    },
    /// Peer restarted (repeated HELLO): all streams destroyed.
    PeerRestarted,
    /// Liveness timeout: the channel died and will be replaced on reconnect.
    LivenessTimeout,
    /// Protocol error: the channel died and will be replaced on reconnect.
    ProtocolError(&'static str),
    /// The connection ended (or the transport finished).
    SessionEnd(SessionEnd),
}

impl From<Event> for TransportEvent {
    fn from(event: Event) -> TransportEvent {
        match event {
            Event::Frame(_) => unreachable!("frames are written, never forwarded"),
            Event::Ready => TransportEvent::Ready,
            Event::Opened { id, target } => TransportEvent::Opened { id, target },
            Event::Refused { id, reason } => TransportEvent::Refused { id, reason },
            Event::StreamIncoming { id, target } => TransportEvent::StreamIncoming { id, target },
            Event::StreamDone { id } => TransportEvent::StreamDone { id },
            Event::LivenessTimeout => TransportEvent::LivenessTimeout,
            Event::ProtocolError(msg) => TransportEvent::ProtocolError(msg),
            Event::PeerRestarted => TransportEvent::PeerRestarted,
        }
    }
}

/// Pump → API commands. Data-plane commands carry a oneshot reply.
enum Cmd {
    Open {
        target: String,
        reply: oneshot::Sender<Result<u32, Error>>,
    },
    Write {
        id: u32,
        data: Vec<u8>,
        reply: oneshot::Sender<usize>,
    },
    Read {
        id: u32,
        max: usize,
        reply: oneshot::Sender<Vec<u8>>,
    },
    Fin {
        id: u32,
    },
    Reset {
        id: u32,
    },
    Shutdown,
}

/// Reader task → pump messages.
enum Inbound {
    /// Socket bytes in arrival order.
    Bytes(Vec<u8>),
    /// Terminal socket error (message is the OS error).
    Err(String),
}

/// Why a flush could not complete.
enum FlushErr {
    /// The writer task is gone (socket dead or stopped).
    Writer,
    /// The event consumer dropped the receiver.
    ConsumerGone,
}

/// Shared accept handler: decides incoming OPEN targets. Wrapped so the
/// pump can re-attach it to a replacement channel after a channel death.
type Accept = Arc<Mutex<dyn FnMut(&str) -> Option<String> + Send>>;

fn apply_accept(channel: &mut MuxChannel, accept: &Accept) {
    let shared = Arc::clone(accept);
    channel.set_open_handler(move |target| match shared.lock() {
        // The handler is synchronous; the lock is never held across an await.
        Ok(mut handler) => handler(target),
        Err(_) => Some("accept handler poisoned".to_owned()),
    });
}

/// The host-side transport handle. Commands go to the pump over a bounded
/// queue; protocol and session events arrive on [`Transport::events`] in
/// wire order. Dropping the handle requests shutdown (the pump observes the
/// dropped command queue and tears down cleanly).
pub struct Transport {
    cmd_tx: mpsc::Sender<Cmd>,
    cmd_timeout: Duration,
    /// Channel + session events, in order. Dropping it eventually stops the
    /// transport (consumer-gone is treated as shutdown).
    pub events: mpsc::Receiver<TransportEvent>,
}

impl std::fmt::Debug for Transport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Transport")
            .field("cmd_timeout", &self.cmd_timeout)
            .finish_non_exhaustive()
    }
}

impl Transport {
    /// Connect to the chardev [`Address`] and start the transport.
    ///
    /// The initial connect honors `opts.retry`; on exhaustion the typed
    /// [`Error::Connect`] is returned and nothing is spawned. `accept`
    /// decides incoming OPEN targets (`Some(reason)` refuses; without a
    /// policy the channel itself refuses everything).
    ///
    /// # Errors
    ///
    /// [`Error::Connect`] when the initial connect budget is spent (or the
    /// transport thread cannot start); [`Error::Closed`] if the transport
    /// died while establishing.
    pub async fn connect(
        addr: Address,
        opts: TransportOptions,
        accept: impl FnMut(&str) -> Option<String> + Send + 'static,
    ) -> Result<Transport, Error> {
        let accept: Accept = Arc::new(Mutex::new(accept));
        let (cmd_tx, cmd_rx) = mpsc::channel(CMD_QUEUE);
        let (event_tx, events) = mpsc::channel(EVENT_QUEUE);
        let (first_tx, first_rx) = oneshot::channel();
        let cmd_timeout = opts.cmd_timeout;
        let describe = addr.describe();
        let thread_describe = describe.clone();
        std::thread::Builder::new()
            .name("vb-mux-io".to_owned())
            .spawn(move || {
                // vb-mux's MuxChannel is !Send: the pump runs on this
                // dedicated thread's current-thread runtime instead of the
                // caller's (possibly multi-thread) runtime.
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(err) => {
                        let _ = first_tx.send(Err(Error::Connect {
                            address: thread_describe,
                            source: err,
                        }));
                        return;
                    }
                };
                // The !Send channel is created here, on its own thread.
                let mut channel = MuxChannel::new(Role::Host);
                apply_accept(&mut channel, &accept);
                runtime.block_on(supervise(
                    channel, accept, addr, opts, cmd_rx, event_tx, first_tx,
                ));
            })
            .map_err(|err| Error::Connect {
                address: describe,
                source: err,
            })?;
        first_rx.await.map_err(|_| Error::Closed)??;
        Ok(Transport {
            cmd_tx,
            cmd_timeout,
            events,
        })
    }

    /// Open a stream toward the peer. Returns the allocated stream id;
    /// acceptance arrives as [`TransportEvent::Opened`] /
    /// [`TransportEvent::Refused`].
    pub async fn open_stream(&self, target: &str) -> Result<u32, Error> {
        let (tx, rx) = oneshot::channel();
        self.send(Cmd::Open {
            target: target.to_owned(),
            reply: tx,
        })
        .await?;
        self.await_reply(rx).await?
    }

    /// Write data on a stream. Returns the byte count accepted into DATA
    /// frames (credit-bounded); the remainder stays with the caller.
    pub async fn stream_write(&self, id: u32, data: &[u8]) -> Result<usize, Error> {
        let (tx, rx) = oneshot::channel();
        self.send(Cmd::Write {
            id,
            data: data.to_vec(),
            reply: tx,
        })
        .await?;
        self.await_reply(rx).await
    }

    /// Drain up to `max` bytes from a stream's receive buffer (releases
    /// credit inside the channel). Empty when nothing is buffered.
    pub async fn stream_read(&self, id: u32, max: usize) -> Result<Vec<u8>, Error> {
        let (tx, rx) = oneshot::channel();
        self.send(Cmd::Read { id, max, reply: tx })
            .await?;
        self.await_reply(rx).await
    }

    /// Half-close our write side of a stream (FIN).
    pub async fn stream_fin(&self, id: u32) -> Result<(), Error> {
        self.send(Cmd::Fin { id }).await
    }

    /// Abort a stream (RESET, subject to the channel's no-echo rules).
    pub async fn stream_reset(&self, id: u32) -> Result<(), Error> {
        self.send(Cmd::Reset { id }).await
    }

    /// Request clean shutdown: the current session flushes queued frames,
    /// half-closes the socket and the transport finishes with
    /// [`SessionEnd::Shutdown`].
    pub async fn shutdown(&self) -> Result<(), Error> {
        // A Closed error here just means the transport already finished.
        self.send(Cmd::Shutdown).await.or(Ok(()))
    }

    async fn send(&self, cmd: Cmd) -> Result<(), Error> {
        self.cmd_tx.send(cmd).await.map_err(|_| Error::Closed)
    }

    async fn await_reply<T>(&self, rx: oneshot::Receiver<T>) -> Result<T, Error> {
        timeout(self.cmd_timeout, rx)
            .await
            .map_err(|_| Error::Timeout)?
            .map_err(|_| Error::Closed)
    }
}

/// Connect honoring the retry budget; the last socket error is reported.
async fn connect_with_retry(addr: &Address, retry: &Retry) -> Result<Socket, Error> {
    let attempts = retry.attempts.max(1);
    let mut last: Option<io::Error> = None;
    for attempt in 0..attempts {
        if attempt > 0 {
            sleep(retry.delay).await;
        }
        match addr.connect().await {
            Ok(socket) => return Ok(socket),
            Err(err) => last = Some(err),
        }
    }
    Err(Error::Connect {
        address: addr.describe(),
        source: last.unwrap_or_else(|| io::Error::other("mux connect failed")),
    })
}

/// Drain and fail any commands queued while the transport finished.
async fn drain_cmds(cmd_rx: &mut mpsc::Receiver<Cmd>) {
    while let Ok(cmd) = cmd_rx.try_recv() {
        match cmd {
            Cmd::Open { reply, .. } => {
                let _ = reply.send(Err(Error::Closed));
            }
            Cmd::Write { reply, .. } => {
                let _ = reply.send(0);
            }
            Cmd::Read { reply, .. } => {
                let _ = reply.send(Vec::new());
            }
            Cmd::Fin { .. } | Cmd::Reset { .. } | Cmd::Shutdown => {}
        }
    }
}

/// The supervisor: owns the channel across sessions, runs one session per
/// connection, reconnects while the budget allows, then finishes. Runs on
/// the transport thread (the channel is `!Send`).
async fn supervise(
    mut channel: MuxChannel,
    accept: Accept,
    addr: Address,
    opts: TransportOptions,
    mut cmd_rx: mpsc::Receiver<Cmd>,
    event_tx: mpsc::Sender<TransportEvent>,
    first_tx: oneshot::Sender<Result<(), Error>>,
) {
    let mut socket = match connect_with_retry(&addr, &opts.retry).await {
        Ok(socket) => socket,
        Err(err) => {
            let _ = first_tx.send(Err(err));
            return;
        }
    };
    let _ = first_tx.send(Ok(()));
    loop {
        let end =
            run_session(&mut channel, &accept, &opts, socket, &mut cmd_rx, &event_tx).await;
        let _ = event_tx
            .send(TransportEvent::SessionEnd(end.clone()))
            .await;
        if end == SessionEnd::Shutdown {
            drain_cmds(&mut cmd_rx).await;
            return;
        }
        match connect_with_retry(&addr, &opts.retry).await {
            Ok(next) => socket = next,
            Err(err) => {
                let _ = event_tx
                    .send(TransportEvent::SessionEnd(SessionEnd::ConnectFailed(
                        err.to_string(),
                    )))
                    .await;
                drain_cmds(&mut cmd_rx).await;
                return;
            }
        }
    }
}

/// One connection: reader/writer tasks around the pump loop that owns the
/// channel for the session's duration.
async fn run_session(
    channel: &mut MuxChannel,
    accept: &Accept,
    opts: &TransportOptions,
    socket: Socket,
    cmd_rx: &mut mpsc::Receiver<Cmd>,
    event_tx: &mpsc::Sender<TransportEvent>,
) -> SessionEnd {
    let (mut rd, mut wr) = tokio::io::split(socket);
    let (in_tx, mut in_rx) = mpsc::channel::<Inbound>(IN_QUEUE);
    let (out_tx, mut out_rx) = mpsc::channel::<Vec<u8>>(OUT_QUEUE);

    let reader = tokio::spawn(async move {
        let mut buf = vec![0u8; READ_BUF];
        loop {
            match rd.read(&mut buf).await {
                Ok(0) => break, // EOF: dropping in_tx ends the session
                Ok(n) => {
                    if in_tx.send(Inbound::Bytes(buf[..n].to_vec())).await.is_err() {
                        break;
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => {
                    let _ = in_tx.try_send(Inbound::Err(err.to_string()));
                    break;
                }
            }
        }
    });
    let mut writer = tokio::spawn(async move {
        while let Some(bytes) = out_rx.recv().await {
            if wr.write_all(&bytes).await.is_err() {
                break;
            }
        }
        let _ = wr.shutdown().await;
    });

    let mut ticker = interval_at(Instant::now() + opts.tick_interval, opts.tick_interval);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut now_ms = channel.now_ms();
    // M-08: with the default (`tick_step_ms: None`) the injected clock
    // advances by the real time elapsed between ticks, so injected timeouts
    // equal wall-clock timeouts; a `Some(step)` override fast-forwards it.
    let mut last_tick = Instant::now();

    let end = loop {
        tokio::select! {
            inbound = in_rx.recv() => {
                match inbound {
                    Some(Inbound::Bytes(bytes)) => {
                        channel.feed(&bytes);
                        if let Some(end) = pump_flush(channel, &out_tx, event_tx).await {
                            break end;
                        }
                    }
                    Some(Inbound::Err(msg)) => break SessionEnd::Io(msg),
                    None => break SessionEnd::PeerClosed,
                }
            }
            cmd = cmd_rx.recv() => {
                match cmd {
                    None | Some(Cmd::Shutdown) => break SessionEnd::Shutdown,
                    Some(other) => {
                        handle_cmd(channel, other);
                        if let Some(end) = pump_flush(channel, &out_tx, event_tx).await {
                            break end;
                        }
                    }
                }
            }
            _ = ticker.tick() => {
                let elapsed = last_tick.elapsed();
                last_tick = Instant::now();
                now_ms = now_ms.saturating_add(opts.step_for(elapsed));
                channel.tick(now_ms);
                if let Some(end) = pump_flush(channel, &out_tx, event_tx).await {
                    break end;
                }
            }
        }
    };

    // Let the writer flush what the pump queued, then close the socket.
    drop(out_tx);
    if timeout(WRITER_GRACE, &mut writer).await.is_err() {
        writer.abort();
    }
    reader.abort();

    if channel.closed() {
        // Liveness timeout or protocol error: the dead channel is replaced
        // before the next connect (the guest HELLO starts the fresh one).
        *channel = MuxChannel::new(Role::Host);
        apply_accept(channel, accept);
    }
    end
}

/// Drain channel events: frames are encoded to the writer queue, protocol
/// notifications go to the consumer queue. Both queues are bounded: a full
/// queue parks the pump (backpressure, RS-05). `Ok(Some(reason))` means the
/// channel died (liveness timeout or protocol error) while draining.
async fn flush(
    channel: &mut MuxChannel,
    out_tx: &mpsc::Sender<Vec<u8>>,
    event_tx: &mpsc::Sender<TransportEvent>,
) -> Result<Option<&'static str>, FlushErr> {
    let mut died: Option<&'static str> = None;
    for event in channel.drain_out() {
        match event {
            Event::Frame(frame) => {
                let mut bytes = Vec::new();
                frame.encode(&mut bytes);
                if out_tx.send(bytes).await.is_err() {
                    return Err(FlushErr::Writer);
                }
            }
            other => {
                let death = match &other {
                    Event::LivenessTimeout => Some("liveness timeout"),
                    Event::ProtocolError(msg) => Some(*msg),
                    _ => None,
                };
                if death.is_some() {
                    died = death;
                }
                if event_tx.send(TransportEvent::from(other)).await.is_err() {
                    return Err(FlushErr::ConsumerGone);
                }
            }
        }
    }
    Ok(died)
}

/// Flush after a pump action; maps the failure to the session end reason.
async fn pump_flush(
    channel: &mut MuxChannel,
    out_tx: &mpsc::Sender<Vec<u8>>,
    event_tx: &mpsc::Sender<TransportEvent>,
) -> Option<SessionEnd> {
    match flush(channel, out_tx, event_tx).await {
        Ok(Some(reason)) => Some(SessionEnd::ChannelDied(reason)),
        Ok(None) => None,
        Err(FlushErr::Writer) => Some(SessionEnd::Io("writer stopped".to_owned())),
        Err(FlushErr::ConsumerGone) => Some(SessionEnd::Shutdown),
    }
}

/// Apply one command to the channel. Replies are best-effort oneshots: a
/// dropped receiver means the caller stopped waiting.
fn handle_cmd(channel: &mut MuxChannel, cmd: Cmd) {
    match cmd {
        Cmd::Open { target, reply } => {
            let result = match channel.open_stream(&target) {
                Some(id) => Ok(id),
                None => Err(Error::NotReady),
            };
            let _ = reply.send(result);
        }
        Cmd::Write { id, data, reply } => {
            let written = channel.stream_write(id, &data);
            let _ = reply.send(written);
        }
        Cmd::Read { id, max, reply } => {
            let drained = channel.stream_read(id, max);
            let _ = reply.send(drained);
        }
        Cmd::Fin { id } => channel.stream_fin(id),
        Cmd::Reset { id } => channel.stream_reset(id),
        Cmd::Shutdown => {} // handled by the session loop
    }
}
