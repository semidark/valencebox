//! Supervised tokio transport for the QEMU serial chardev (host role).
//!
//! Wiring (all decisions stay in `vb-serial`):
//!
//! ```text
//!   chardev socket (QEMU is the server) ── dial (Retry budget) ──▶ session pump
//!                                                                        │
//!   session pump ── SerialChannel::feed ─▶ vb-serial (redaction, lines)  │
//!        │                                                                 │
//!        │  SerialEvent (Data/Line/LineOverflow/Attached/Detached/Eof)     │
//!        ▼                                                                 │
//!   bounded mpsc ──▶ subscriber (Console::next_event)                     │
//!                                                                        │
//!   caller ── send_input ─▶ bounded mpsc ─▶ SerialChannel::send_input     │
//!                                              (ByteSink path) ─────────┘
//!                                                                     ──▶ socket
//! ```
//!
//! The supervisor owns session lifetime: multi-attempt establishment
//! ([`Retry`]), reconnect-on-drop (the chardev may drop on VM stop; QEMU's
//! server chardev accepts a fresh connection once the previous one is gone),
//! and graceful bounded reap on [`Console::shutdown`].
//!
//! FIFO guarantees: inbound socket chunks are fed in arrival order; host
//! input chunks are written in submission order through the single session
//! pump. Backpressure is bounded per RS-05: every queue is a tokio bounded
//! mpsc; a slow subscriber applies backpressure back through the read pump
//! (console output is never silently dropped), and a full input queue is a
//! typed [`Error::InputFull`] rather than a silent drop.

use std::io;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use vb_serial::{ByteSink, SerialChannel, SerialChannelConfig, SerialEvent};

use crate::address::{Address, Socket};
use crate::error::Error;

/// Read chunk size for the session read pump.
const READ_CHUNK: usize = 16 * 1024;
/// Bounded control queue (caller -> supervisor; shutdown only).
const CTL_CAP: usize = 16;
/// Default bounded subscriber event queue (RS-05).
pub const DEFAULT_EVENT_QUEUE_CAPACITY: usize = 256;
/// Default bounded host-input queue (RS-05).
pub const DEFAULT_INPUT_QUEUE_CAPACITY: usize = 64;
/// Bounded wait for a gracefully stopped session to finish before aborting.
const STOP_REAP_TIMEOUT: Duration = Duration::from_secs(1);

/// Connection/retry policy. The default attempts to connect (or reconnect)
/// at least twice, i.e. "reconnect at least once" after a dropped session.
#[derive(Debug, Clone)]
pub struct Retry {
    /// Total connection attempts per establishment round (>= 1).
    max_attempts: usize,
    /// Fixed delay between attempts (and before each reconnect round).
    retry_delay: Duration,
}

impl Default for Retry {
    fn default() -> Self {
        Retry {
            max_attempts: 2,
            retry_delay: Duration::from_millis(200),
        }
    }
}

impl Retry {
    /// Build a retry policy. `max_attempts` is clamped to >= 1.
    #[must_use]
    pub fn new(max_attempts: usize, retry_delay: Duration) -> Retry {
        Retry {
            max_attempts: max_attempts.max(1),
            retry_delay,
        }
    }

    /// Total establishment attempts per round.
    #[must_use]
    pub const fn max_attempts(&self) -> usize {
        self.max_attempts
    }

    /// Delay between attempts / before a reconnect round.
    #[must_use]
    pub const fn retry_delay(&self) -> Duration {
        self.retry_delay
    }
}

/// Why an established session ended.
#[derive(Debug)]
pub enum SessionEnd {
    /// The peer (QEMU chardev) closed the socket cleanly (read EOF).
    Eof,
    /// A mid-session socket I/O failure.
    Io(io::Error),
    /// The transport was stopped, or its subscriber/caller went away.
    Stopped,
}

/// One typed event stream per [`Console`], in emission order.
#[derive(Debug)]
pub enum ConsoleEvent {
    /// A `vb-serial` model event: redacted guest output (`Data`), framed
    /// lines (`Line`/`LineOverflow`), attach admission (`Attached`/
    /// `Detached`) and the terminal `Eof` after a stream flush.
    Serial(SerialEvent),
    /// The chardev connection was (re-)established. Sent before any model
    /// event of that session, so ordering within a session is deterministic.
    Reconnected,
    /// The session dropped (chardev closed or I/O failure). Emitted after
    /// the model's `finish()` flush (carry + partial line + `Eof`); a
    /// reconnect follows within the [`Retry`] budget.
    Lost {
        /// Why the session ended.
        reason: SessionEnd,
    },
    /// Initial establishment failed after `Retry::max_attempts` (only the
    /// very first round is terminal for [`Console::connect`]).
    ConnectFailed(Error),
    /// Terminal: a reconnect round exhausted its attempts. No more events.
    Closed,
}

/// Adapter options: the `vb-serial` channel config plus transport bounds.
/// Validated fail-closed by [`Console::connect`] (RS-06).
#[derive(Clone, Debug)]
pub struct ConsoleOptions {
    /// The `vb-serial` channel model config (line bounds, redaction policy,
    /// attach admission bounds). One channel lives across reconnects, so line
    /// sequence numbers stay monotonic for the console's lifetime.
    pub channel: SerialChannelConfig,
    /// Establishment/reconnect policy.
    pub retry: Retry,
    /// Bounded subscriber event queue capacity (>= 1).
    pub event_queue_capacity: usize,
    /// Bounded host-input queue capacity (>= 1).
    pub input_queue_capacity: usize,
}

impl Default for ConsoleOptions {
    fn default() -> Self {
        Self {
            channel: SerialChannelConfig::default(),
            retry: Retry::default(),
            event_queue_capacity: DEFAULT_EVENT_QUEUE_CAPACITY,
            input_queue_capacity: DEFAULT_INPUT_QUEUE_CAPACITY,
        }
    }
}

/// Control messages from the transport handle to the supervisor.
enum Control {
    /// Graceful shutdown: stop the session and exit without further events.
    Stop,
}

/// The caller-facing transport handle. One event stream; input is submitted
/// through the bounded queue and flows via `vb-serial`'s `ByteSink` path.
#[derive(Debug)]
pub struct Console {
    event_rx: mpsc::Receiver<ConsoleEvent>,
    input_tx: mpsc::Sender<Vec<u8>>,
    ctl_tx: mpsc::Sender<Control>,
    handle: JoinHandle<()>,
}

impl Console {
    /// Dial the chardev (retrying per `options.retry`) and return a handle
    /// whose event stream begins with [`ConsoleEvent::Reconnected`].
    ///
    /// # Errors
    ///
    /// [`Error::Config`] when the channel config or queue capacities are
    /// invalid (fail-closed, RS-06); [`Error::Connect`] when all initial
    /// establishment attempts fail; [`Error::Stopped`] if the supervisor
    /// exits without establishing.
    pub async fn connect(address: Address, options: ConsoleOptions) -> Result<Console, Error> {
        if options.event_queue_capacity == 0 {
            return Err(Error::Config(
                "event_queue_capacity must be >= 1".to_string(),
            ));
        }
        if options.input_queue_capacity == 0 {
            return Err(Error::Config(
                "input_queue_capacity must be >= 1".to_string(),
            ));
        }
        // Fail-closed on the model's own bounds (RS-06): the channel never
        // misbehaves later on a zero line width / empty secret.
        let channel = SerialChannel::new(options.channel.clone()).map_err(Error::Config)?;

        let (event_tx, mut event_rx) = mpsc::channel(options.event_queue_capacity);
        let (input_tx, input_rx) = mpsc::channel(options.input_queue_capacity);
        let (ctl_tx, ctl_rx) = mpsc::channel(CTL_CAP);
        let handle = tokio::spawn(supervise(
            address,
            channel,
            options.retry,
            event_tx,
            input_rx,
            ctl_rx,
        ));

        // Block until the first round resolves (RS-04: the caller gets a
        // typed outcome, never an unbounded wait on a dead address).
        let first = match event_rx.recv().await {
            Some(ConsoleEvent::Reconnected) => Ok(()),
            Some(ConsoleEvent::ConnectFailed(err)) => Err(err),
            Some(_) => Err(Error::Stopped),
            None => Err(Error::Stopped),
        };
        first?;
        Ok(Console {
            event_rx,
            input_tx,
            ctl_tx,
            handle,
        })
    }

    /// Await the next event (lifecycle or model event), in emission order.
    /// `None` once the transport is terminal (stopped or closed) and every
    /// queued event has been drained.
    pub async fn next_event(&mut self) -> Option<ConsoleEvent> {
        self.event_rx.recv().await
    }

    /// Submit host console input (keypresses, pasted text) for delivery to
    /// the guest through the channel's `ByteSink` path. Bounded
    /// (RS-05): a full queue is a typed [`Error::InputFull`] — retry later —
    /// never a silent drop. Empty input is a no-op.
    ///
    /// # Errors
    ///
    /// [`Error::InputFull`] when the bounded input queue is full;
    /// [`Error::NotConnected`] when the transport is stopped or dropped.
    pub fn send_input(&self, bytes: &[u8]) -> Result<(), Error> {
        if bytes.is_empty() {
            return Ok(());
        }
        match self.input_tx.try_send(bytes.to_vec()) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Full(_)) => Err(Error::InputFull),
            Err(mpsc::error::TrySendError::Closed(_)) => Err(Error::NotConnected),
        }
    }

    /// Stop the transport gracefully (session stop + bounded reap). No more
    /// events are delivered after this returns.
    pub async fn shutdown(self) {
        let _ = self.ctl_tx.send(Control::Stop).await;
        // Bounded reap: let the session wind down, then abort as a backstop
        // so the supervisor task never outlives the handle. The abort goes
        // through a clone-able handle because `timeout` consumes the join.
        let abort = self.handle.abort_handle();
        let _ = tokio::time::timeout(STOP_REAP_TIMEOUT, self.handle).await;
        abort.abort();
    }
}

/// Supervisor: establishment, session lifetime, reconnect-at-least-once.
async fn supervise(
    address: Address,
    mut channel: SerialChannel,
    retry: Retry,
    event_tx: mpsc::Sender<ConsoleEvent>,
    mut input_rx: mpsc::Receiver<Vec<u8>>,
    mut ctl_rx: mpsc::Receiver<Control>,
) {
    let mut first_round = true;
    loop {
        // Establishment round: dial within the retry budget.
        let socket = match establish(&address, &retry).await {
            Ok(socket) => socket,
            Err(err) => {
                if first_round {
                    // Report the typed error so `connect()` can return it.
                    let _ = event_tx.send(ConsoleEvent::ConnectFailed(err)).await;
                } else {
                    // A reconnect round exhausted its budget: terminal.
                    let _ = event_tx.send(ConsoleEvent::Closed).await;
                }
                return;
            }
        };
        first_round = false;
        let _ = event_tx.send(ConsoleEvent::Reconnected).await;

        let end = run_session(socket, &mut channel, &event_tx, &mut input_rx, &mut ctl_rx).await;
        match end {
            SessionEnd::Stopped => {
                // Graceful shutdown or caller/subscriber gone: exit quietly.
                return;
            }
            reason => {
                // Flush the model (redaction carry + partial line) and emit
                // the terminal `Eof`, then announce the loss; a reconnect
                // follows within the retry budget.
                for event in channel.finish() {
                    if event_tx.send(ConsoleEvent::Serial(event)).await.is_err() {
                        return; // subscriber gone
                    }
                }
                if event_tx.send(ConsoleEvent::Lost { reason }).await.is_err() {
                    return;
                }
            }
        }

        // Bounded wait before the next reconnect round, interruptible by
        // shutdown (or by the handle being dropped: ctl_rx closes).
        tokio::select! {
            () = tokio::time::sleep(retry.retry_delay()) => {}
            ctl = ctl_rx.recv() => match ctl {
                Some(Control::Stop) | None => return,
            },
        }
    }
}

/// One established session: pump guest bytes into the channel, forward host
/// input through its `ByteSink` path, and serve shutdown control. Returns
/// the end reason; the model flush (`finish()`) is the supervisor's job.
async fn run_session(
    socket: Socket,
    channel: &mut SerialChannel,
    event_tx: &mpsc::Sender<ConsoleEvent>,
    input_rx: &mut mpsc::Receiver<Vec<u8>>,
    ctl_rx: &mut mpsc::Receiver<Control>,
) -> SessionEnd {
    let (mut rd, mut wr) = tokio::io::split(socket);
    let mut buf = vec![0u8; READ_CHUNK];
    loop {
        tokio::select! {
            read = rd.read(&mut buf) => match read {
                Ok(0) => return SessionEnd::Eof,
                Ok(n) => {
                    // Guest -> host: feed in arrival order (FIFO).
                    for event in channel.feed(&buf[..n]) {
                        if event_tx.send(ConsoleEvent::Serial(event)).await.is_err() {
                            return SessionEnd::Stopped; // subscriber gone
                        }
                    }
                }
                Err(err) => return SessionEnd::Io(err),
            },
            input = input_rx.recv() => match input {
                Some(chunk) => {
                    // Host -> guest: through the channel's ByteSink path,
                    // then to the socket (FIFO per submission order).
                    if let Err(err) = write_input(channel, &mut wr, &chunk).await {
                        return SessionEnd::Io(err);
                    }
                }
                None => return SessionEnd::Stopped, // caller dropped the handle
            },
            ctl = ctl_rx.recv() => match ctl {
                Some(Control::Stop) => return SessionEnd::Stopped,
                None => return SessionEnd::Stopped,
            },
        }
    }
}

/// Forward one host-input chunk through `vb-serial`'s `ByteSink` seam into
/// the socket. The buffered sink keeps the model's synchronous write path
/// while the session owns the async socket write.
async fn write_input(
    channel: &mut SerialChannel,
    wr: &mut tokio::io::WriteHalf<Socket>,
    chunk: &[u8],
) -> io::Result<()> {
    let mut sink = BufferedSink::default();
    channel.send_input(&mut sink, chunk).map_err(io::Error::other)?;
    wr.write_all(&sink.0).await?;
    wr.flush().await
}

/// [`ByteSink`] adapter that buffers into the session's socket write.
/// `send_input` adds no policy (admission lives at attach time in the
/// model), so this sink cannot fail.
#[derive(Default)]
struct BufferedSink(Vec<u8>);

impl ByteSink for BufferedSink {
    fn write_bytes(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.0.extend_from_slice(bytes);
        Ok(())
    }
}

/// Establish one connection within the retry budget; failure yields the
/// typed [`Error::Connect`].
async fn establish(address: &Address, retry: &Retry) -> Result<Socket, Error> {
    let attempts = retry.max_attempts();
    let mut last_err: Option<io::Error> = None;
    for attempt in 0..attempts {
        match address.connect().await {
            Ok(socket) => return Ok(socket),
            Err(source) => {
                last_err = Some(source);
                if attempt + 1 < attempts {
                    tokio::time::sleep(retry.retry_delay()).await;
                }
            }
        }
    }
    Err(Error::Connect {
        address: address.describe(),
        attempts,
        source: last_err.unwrap_or_else(|| io::Error::other("no connect attempted")),
    })
}