//! The mux-framed `worker.sock` connector: the client side of the control
//! channel — a guest-role [`MuxChannel`] over the platform control endpoint
//! (POSIX: the AF_UNIX socket `<runtime dir>/worker.sock`; win32: the named
//! pipe `\\.\pipe\valencebox-<scope16>-worker`, `sock.ts:21-25`, scope
//! derivation mirrored in [`crate::transport`]) implementing the
//! `vb-client` transport traits with the real wire protocol
//! (`sandbox/docs/mux-protocol.md`), the same channel the TypeScript
//! `client.ts` drives with `new MuxChannel("guest")`.
//!
//! Threading: [`MuxChannel`] is `!Send`, so each connection owns a dedicated
//! OS thread hosting a current-thread tokio runtime (the mirror of
//! `vb-rpc-io`'s accept-loop pattern). The synchronous `vb-client` traits
//! hand commands to the pump over an unbounded queue and block on one-shot
//! reply channels; the pump is the only code that touches the channel.
//!
//! Failure mapping keeps the oracle's messages: ENOENT/ECONNREFUSED on the
//! socket → `NotRunning` ("no worker on … (not running)"), an open or RPC
//! read deadline with no answer → `NoResponse`, an OPEN_FAIL refusal
//! carries the worker's own message (e.g. the single-attach busy text)
//! through `Other`. Long-lived `attach`/`fwd:` reads never surface
//! `NoResponse` on idle (see below).
//!
//! Read deadlines are per-target and enforced host-side only (the mux wire
//! protocol has no per-stream call timer — the guest daemon only tracks
//! channel-level PING/PONG liveness, and this connection is the guest role,
//! so it has none): `rpc` streams ride the oracle's `oneCall` budget
//! ([`CALL_TIMEOUT`]), while `attach` and `fwd:` streams are long-lived
//! bridges whose reads park until data, peer FIN (EOF) or connection death
//! — an idle console stays open indefinitely, exactly like the oracle. A
//! read whose budget expired sends `Cmd::CancelRead` so the pump drops the
//! parked waiter; an abandoned read must never swallow the next output
//! chunk of a retried read.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;
use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
#[cfg(unix)]
use tokio::net::UnixStream as TokioUnixStream;
#[cfg(windows)]
use tokio::net::windows::named_pipe::ClientOptions as TokioPipeClientOptions;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use vb_client::transport::{ByteStream, ConnectRequest, Connector, ControlConn, TransportError};
use vb_mux::{Event, FrameDecoder, MuxChannel, Role};
use vb_rpc::codec::RPC_TARGET;

/// The platform socket carrying the mux frames: the worker's AF_UNIX socket
/// on POSIX, its named pipe on win32. Both are tokio handles bound to the
/// runtime that created them (the pump thread's own), and the pump below
/// only needs `AsyncRead + AsyncWrite`. Other platforms define no stream
/// type: the connector is fail-closed there exactly as before (the crate
/// does not build).
#[cfg(unix)]
type ConnStream = TokioUnixStream;
/// win32 twin: the client end of `\\.\pipe\valencebox-<scope16>-worker`.
#[cfg(windows)]
type ConnStream = tokio::net::windows::named_pipe::NamedPipeClient;

/// The oracle's `openStream` default deadline (client.ts uses 30 s for
/// `attach`/`fwd`; RPC opens ride the same budget).
const OPEN_TIMEOUT: Duration = Duration::from_secs(30);
/// The oracle's default RPC call budget (`mux-rpc.ts` `oneCall` timeout).
/// The **read** budget for `rpc` streams only ([`read_deadline_for`]);
/// long-lived `attach`/`fwd:` streams carry no read deadline.
const CALL_TIMEOUT: Duration = Duration::from_secs(30);
/// Pump tick: drives the channel's `tick` (pending-open expiry).
const TICK: Duration = Duration::from_millis(500);
/// Socket read chunk size.
const READ_BUF: usize = 64 * 1024;

/// Caller → pump commands.
enum Cmd {
    Open {
        target: String,
        reply: Sender<Result<u32, String>>,
    },
    Write {
        id: u32,
        bytes: Vec<u8>,
        reply: Sender<Result<(), String>>,
    },
    Fin {
        id: u32,
    },
    Read {
        id: u32,
        max: usize,
        /// Monotonic per-stream read id; `CancelRead` targets exactly one
        /// parked read.
        tag: u64,
        reply: Sender<Result<Vec<u8>, String>>,
    },
    /// Drop the parked read with this tag: its deadline expired client-side
    /// and the caller gave up without an answer. The next read on the
    /// stream must not have its chunk consumed by the abandoned waiter.
    CancelRead { id: u32, tag: u64 },
    Reset {
        id: u32,
    },
    Close,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn closed_err() -> TransportError {
    TransportError::Other("worker connection closed".to_string())
}

/// Reads parked on a stream: `(tag, max bytes, reply)` waiters per stream
/// id (tag = the `Cmd::Read` id, so `Cmd::CancelRead` drops exactly one
/// waiter without touching buffered bytes).
type PendingReads = HashMap<u32, Vec<(u64, usize, Sender<Result<Vec<u8>, String>>)>>;

/// The pump-thread session: sole owner of the channel and the socket.
///
/// Receive path: the mux channel releases a stream the instant both FINs
/// cross — buffered bytes included. So the pump decodes frames one at a
/// time and drains every stream into its own `recv` buffers between frames;
/// nothing can be lost to a late `Read`.
struct Session {
    ch: MuxChannel,
    sock: ConnStream,
    /// OPENs awaiting OPEN_OK / OPEN_FAIL.
    opens: HashMap<u32, Sender<Result<u32, String>>>,
    /// Reads parked on a stream (max bytes, reply).
    reads: PendingReads,
    /// Bytes pulled off each stream (see struct docs).
    recv: HashMap<u32, VecDeque<u8>>,
    /// Streams the peer ended (FIN / reset / released / refused): a read on
    /// a drained one answers EOF (the oracle's `end` → "rpc stream closed
    /// without response").
    eof: HashSet<u32>,
    /// Per-stream write queues (credit-limited; FIN deferred until empty).
    writes: HashMap<u32, VecDeque<u8>>,
    fin_pending: std::collections::HashSet<u32>,
    dead: bool,
}

impl Session {
    fn new(sock: ConnStream) -> Session {
        Session {
            ch: MuxChannel::new(Role::Guest),
            sock,
            opens: HashMap::new(),
            reads: HashMap::new(),
            recv: HashMap::new(),
            eof: HashSet::new(),
            writes: HashMap::new(),
            fin_pending: std::collections::HashSet::new(),
            dead: false,
        }
    }

    /// Feed one socket chunk frame-by-frame, draining stream bytes after
    /// every frame (the release-on-final-FIN race).
    fn on_bytes(&mut self, bytes: &[u8], decoder: &mut FrameDecoder) {
        let frames = match decoder.push(bytes) {
            Ok(frames) => frames,
            Err(_) => {
                self.dead = true;
                return;
            }
        };
        for frame in frames {
            self.ch.feed(&frame.to_bytes());
            for id in self.ch.registry().ids() {
                let data = self.ch.stream_read(id, usize::MAX);
                if !data.is_empty() {
                    self.recv.entry(id).or_default().extend(data);
                }
            }
        }
    }

    /// Drain channel events: write frames out, resolve open notifications,
    /// reset unexpected incoming streams, mark finished streams.
    async fn flush_events(&mut self) -> Result<(), ()> {
        loop {
            let events = self.ch.drain_out();
            if events.is_empty() {
                return Ok(());
            }
            for ev in events {
                match ev {
                    Event::Frame(frame) => {
                        self.sock.write_all(&frame.to_bytes()).await.map_err(|_| ())?;
                    }
                    Event::Opened { id, .. } => {
                        if let Some(tx) = self.opens.remove(&id) {
                            let _ = tx.send(Ok(id));
                        }
                    }
                    Event::Refused { id, reason } => {
                        self.eof.insert(id);
                        if let Some(tx) = self.opens.remove(&id) {
                            let _ = tx.send(Err(reason));
                        }
                    }
                    // The worker never opens streams toward a client; refuse.
                    Event::StreamIncoming { id, .. } => self.ch.stream_reset(id),
                    Event::StreamDone { id } => {
                        self.eof.insert(id);
                        self.writes.remove(&id);
                        self.fin_pending.remove(&id);
                    }
                    Event::LivenessTimeout
                    | Event::ProtocolError(_)
                    | Event::PeerRestarted
                    | Event::Ready => {}
                }
            }
        }
    }

    /// Push queued stream bytes through the credit window; a deferred FIN
    /// fires once its stream's queue drains (oracle write-then-FIN order).
    fn flush_writes(&mut self) {
        let ids: Vec<u32> = self.writes.keys().copied().collect();
        for id in ids {
            let Some(queue) = self.writes.remove(&id) else {
                continue;
            };
            if queue.is_empty() {
                if self.fin_pending.remove(&id) {
                    self.ch.stream_fin(id);
                }
                continue;
            };
            let bytes: Vec<u8> = queue.iter().copied().collect();
            let written = self.ch.stream_write(id, &bytes);
            if written == bytes.len() {
                if self.fin_pending.remove(&id) {
                    self.ch.stream_fin(id);
                }
            } else {
                self.writes.insert(id, bytes[written..].iter().copied().collect());
            }
        }
    }

    /// Answer parked reads: buffered bytes first, EOF (`Ok(empty)`) once the
    /// peer ended the stream's write side — FIN with the buffer drained
    /// (oracle: `handleFin` → `push(null)`, reads end immediately) or the
    /// stream is gone (release / reset / refusal).
    fn resolve_reads(&mut self) {
        let ids: Vec<u32> = self.reads.keys().copied().collect();
        for id in ids {
            loop {
                let have = self.recv.get(&id).is_some_and(|b| !b.is_empty());
                if !have {
                    break;
                }
                let Some(pending) = self.reads.get_mut(&id) else {
                    break;
                };
                if pending.is_empty() {
                    break;
                }
                let (_, max, reply) = pending.remove(0);
                // `have` above guarantees the buffer exists and is non-empty.
                let buf = self.recv.get_mut(&id).expect("recv buffer present");
                let n = max.min(buf.len());
                let data: Vec<u8> = buf.drain(..n).collect();
                let _ = reply.send(Ok(data));
            }
            // Peer ended this stream's write side: any buffered bytes were
            // drained above, so remaining parkers get EOF. Covers released /
            // refused / reset streams (`eof`) and the half-close-without-
            // release case (FIN received, stream still in the registry — the
            // oracle ends reads there too).
            let peer_ended = self.eof.contains(&id)
                || self
                    .ch
                    .registry()
                    .get(id)
                    .is_some_and(|s| s.fin_received() || s.is_reset());
            if peer_ended {
                if let Some(pending) = self.reads.get_mut(&id) {
                    for (_, _, reply) in pending.drain(..) {
                        let _ = reply.send(Ok(Vec::new()));
                    }
                }
            }
            if self.reads.get(&id).is_none_or(|p| p.is_empty()) {
                self.reads.remove(&id);
            }
        }
    }

    fn handle_cmd(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Open { target, reply } => match self.ch.open_stream(&target) {
                Some(id) => {
                    self.opens.insert(id, reply);
                }
                None => {
                    let _ = reply.send(Err("worker connection closed".to_string()));
                }
            },
            Cmd::Write { id, bytes, reply } => {
                let live = self
                    .ch
                    .registry()
                    .get(id)
                    .is_some_and(|s| !s.fin_received() && !s.is_reset());
                if live {
                    self.writes.entry(id).or_default().extend(bytes);
                    self.flush_writes();
                    let _ = reply.send(Ok(()));
                } else {
                    let _ = reply.send(Err("stream closed".to_string()));
                }
            }
            Cmd::Fin { id } => {
                if self.writes.get(&id).is_none_or(|q| q.is_empty()) {
                    self.ch.stream_fin(id);
                } else {
                    self.fin_pending.insert(id);
                }
            }
            Cmd::Read { id, max, tag, reply } => {
                // A read on a stream that never opened (or already left the
                // registry before the first drain) is EOF, not a hang.
                if !self.ch.registry().contains(id)
                    && !self.recv.contains_key(&id)
                    && !self.eof.contains(&id)
                {
                    self.eof.insert(id);
                }
                self.reads.entry(id).or_default().push((tag, max, reply));
                self.resolve_reads();
            }
            Cmd::CancelRead { id, tag } => {
                // The caller gave up on this read (its budget expired):
                // drop the waiter without consuming buffered bytes, so the
                // next read on the stream still receives the data.
                if let Some(pending) = self.reads.get_mut(&id) {
                    pending.retain(|(t, _, _)| *t != tag);
                    if pending.is_empty() {
                        self.reads.remove(&id);
                    }
                }
            }
            Cmd::Reset { id } => {
                self.writes.remove(&id);
                self.fin_pending.remove(&id);
                self.ch.stream_reset(id);
            }
            Cmd::Close => self.dead = true,
        }
    }

    /// Fail everything still waiting when the session ends.
    fn fail_all(&mut self, msg: &str) {
        for (_, reply) in self.opens.drain() {
            let _ = reply.send(Err(msg.to_string()));
        }
        for (_, pending) in self.reads.drain() {
            for (_, _, reply) in pending {
                let _ = reply.send(Err(msg.to_string()));
            }
        }
    }
}

async fn pump(mut session: Session, mut cmds: UnboundedReceiver<Cmd>) {
    // The guest announces itself first (HELLO on creation).
    if session.flush_events().await.is_err() {
        session.fail_all("worker connection closed");
        return;
    }
    // Seed the channel clock before any command can call `open_stream`:
    // a pending open records the last tick's `now_ms`, and an open made at
    // the zeroed clock would "expire" on the first epoch-ms tick.
    session.ch.tick(now_ms());
    let mut buf = vec![0u8; READ_BUF];
    let mut decoder = FrameDecoder::new();
    let mut ticker = tokio::time::interval(TICK);
    loop {
        tokio::select! {
            biased;
            cmd = cmds.recv() => match cmd {
                Some(c) => session.handle_cmd(c),
                None => { session.dead = true; }
            },
            r = session.sock.read(&mut buf) => match r {
                Ok(0) | Err(_) => { session.dead = true; }
                Ok(n) => session.on_bytes(&buf[..n], &mut decoder),
            },
            _ = ticker.tick() => session.ch.tick(now_ms()),
        }
        if session.flush_events().await.is_err() {
            session.dead = true;
        }
        session.flush_writes();
        if session.flush_events().await.is_err() {
            session.dead = true;
        }
        session.resolve_reads();
        if session.dead {
            break;
        }
    }
    session.fail_all("worker connection closed");
}

/// The production connector: mux-framed RPC + `attach`/`fwd:` streams over
/// the platform control endpoint — POSIX `<runtime dir>/worker.sock`, win32
/// `\\.\pipe\valencebox-<scope16>-worker`.
pub struct MuxConnector;

impl Connector for MuxConnector {
    fn connect(&self, req: &ConnectRequest) -> Result<Box<dyn ControlConn>, TransportError> {
        #[cfg(unix)]
        return connect_unix(req);
        #[cfg(windows)]
        return connect_win32(req);
    }
}

/// POSIX connect: bounded blocking connect to `<runtime dir>/worker.sock`,
/// then the pump thread re-registers the socket on its own runtime.
#[cfg(unix)]
fn connect_unix(req: &ConnectRequest) -> Result<Box<dyn ControlConn>, TransportError> {
    let address = PathBuf::from(&req.runtime_dir).join("worker.sock");
    // F4: `connect_timeout_ms` bounds the connect (the oracle's
    // per-attempt budget); expiry → NoResponse.
    let std_sock = connect_std(&address, req.connect_timeout_ms)?;
    std_sock
        .set_nonblocking(true)
        .map_err(|e| TransportError::Other(format!("{}: {e}", address.display())))?;
    let (tx, rx) = unbounded_channel::<Cmd>();
    thread::Builder::new()
        .name("vb-mux-conn".to_string())
        .spawn(move || {
            if let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                // `from_std` registers with the *current* runtime, so
                // the conversion must happen inside `block_on`.
                runtime.block_on(async move {
                    if let Ok(sock) = TokioUnixStream::from_std(std_sock) {
                        pump(Session::new(sock), rx).await;
                    }
                });
            }
            // If the pump never ran, dropping `rx` here makes every
            // caller-side send fail with `closed_err()` instead of
            // waiting out its deadline.
        })
        .map_err(|e| TransportError::Other(format!("pump thread: {e}")))?;
    Ok(Box::new(MuxConn {
        cmd: tx,
        address: address.display().to_string(),
        call_timeout: CALL_TIMEOUT,
    }))
}

/// win32 `ERROR_PIPE_BUSY` (231): every pipe instance is momentarily
/// connected — the normal outcome when two CLI calls race (`vb ls` polling
/// while `vb stop` connects). The oracle's socket path has no equivalent
/// failure, so the port retries the open (H-27) instead of surfacing a
/// transient `TransportError::Other`.
#[cfg(any(windows, test))]
const ERROR_PIPE_BUSY: i32 = 231;

/// Pause between busy-pipe retries (short sleeps within the connect budget).
#[cfg(any(windows, test))]
const PIPE_BUSY_RETRY: Duration = Duration::from_millis(25);

/// Run `open` until it succeeds, fails with anything other than
/// ERROR_PIPE_BUSY, or `timeout` elapses — the last error is then returned
/// (H-27). `wait` is injected so tests can pin the retry cadence without
/// real sleeping.
#[cfg(any(windows, test))]
fn open_with_pipe_busy_retry<T>(
    timeout: Duration,
    mut open: impl FnMut() -> Result<T, std::io::Error>,
    mut wait: impl FnMut(Duration),
) -> Result<T, std::io::Error> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match open() {
            Ok(v) => return Ok(v),
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) && std::time::Instant::now() < deadline => {
                wait(PIPE_BUSY_RETRY);
            }
            Err(e) => return Err(e),
        }
    }
}

/// win32 connect: open the worker's control pipe
/// `\\.\pipe\valencebox-<scope16>-worker` (`sock.ts:21-25`; the scope is the
/// same `forward_scope_hex16` derivation the worker's lock uses, mirrored in
/// [`crate::transport::forward_pipe_address`]).
///
/// F4 twin of [`connect_std`]: the caller bounds the open by
/// `connect_timeout_ms`; expiry → `NoResponse`. tokio binds a pipe handle to
/// the IOCP completion port of the runtime that creates it (see the
/// `vb-rpc-io` pipe-thread docs), so — unlike the unix path, whose blocking
/// connect runs on a throwaway helper thread — the open happens on the pump
/// thread's own runtime and the caller waits on an outcome channel. A hung
/// `CreateFileW` pins the helper pump thread until the OS answers, exactly
/// like the abandoned unix connect thread. `ERROR_FILE_NOT_FOUND` (the pipe
/// name is gone → no worker) maps to `NotRunning` through the same
/// [`map_connect_error`] table (win32 error code 2 is the ENOENT twin).
/// `ERROR_PIPE_BUSY` (231, every instance momentarily connected by a
/// concurrent CLI call) is retried with short sleeps inside the same
/// `connect_timeout_ms` budget (H-27) before it surfaces.
#[cfg(windows)]
fn connect_win32(req: &ConnectRequest) -> Result<Box<dyn ControlConn>, TransportError> {
    let address = crate::transport::forward_pipe_address(Path::new(&req.runtime_dir), "worker");
    let timeout_ms = req.connect_timeout_ms;
    let (tx, rx) = unbounded_channel::<Cmd>();
    let (up_tx, up_rx) = channel::<Result<(), std::io::Error>>();
    let open_address = address.clone();
    thread::Builder::new()
        .name("vb-mux-conn".to_string())
        .spawn(move || {
            if let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                // `open` registers the handle with the *current* runtime's
                // IO driver, so it must run inside `block_on`: the pipe and
                // the pump share one runtime for their whole lifetime.
                runtime.block_on(async move {
                    // H-27: busy-pipe retry. The pump thread is dedicated to
                    // this connection and nothing else runs on its runtime
                    // yet, so a plain sleep between attempts is safe; the
                    // caller independently times out on `up_rx` at the same
                    // budget.
                    match open_with_pipe_busy_retry(
                        Duration::from_millis(timeout_ms),
                        || TokioPipeClientOptions::new().open(&open_address),
                        |d| thread::sleep(d),
                    ) {
                        Ok(sock) => {
                            let _ = up_tx.send(Ok(()));
                            pump(Session::new(sock), rx).await;
                        }
                        Err(e) => {
                            let _ = up_tx.send(Err(e));
                        }
                    }
                });
            }
            // If the pump never ran, dropping `rx`/`up_tx` here makes the
            // open outcome read as closed and every caller-side send fail
            // with `closed_err()` instead of waiting out its deadline.
        })
        .map_err(|e| TransportError::Other(format!("pump thread: {e}")))?;
    match up_rx.recv_timeout(Duration::from_millis(req.connect_timeout_ms)) {
        Ok(Ok(())) => Ok(Box::new(MuxConn {
            cmd: tx,
            address,
            call_timeout: CALL_TIMEOUT,
        })),
        Ok(Err(err)) => Err(map_connect_error(err, Path::new(&address))),
        Err(RecvTimeoutError::Timeout) => Err(TransportError::NoResponse { address }),
        Err(RecvTimeoutError::Disconnected) => Err(TransportError::Other(format!(
            "{address}: pump thread exited before the pipe opened"
        ))),
    }
}

/// ENOENT (2) / ECONNREFUSED (111 linux, 61 macOS) → `NotRunning`, exactly
/// like the oracle's `client.ts:200-210` mapping.
fn map_connect_error(err: std::io::Error, address: &Path) -> TransportError {
    if matches!(err.raw_os_error(), Some(2) | Some(111) | Some(61)) {
        TransportError::NotRunning {
            address: address.display().to_string(),
        }
    } else {
        TransportError::Other(format!("{}: {err}", address.display()))
    }
}

/// Connect to the worker socket with a real deadline (F4). The OS `connect`
/// on an AF_UNIX socket can block indefinitely (full accept backlog, or a
/// peer that never accepts); the oracle bounds every attempt by
/// `connect_timeout_ms`. The blocking connect runs on a detached helper
/// thread and the caller bounds the wait with `recv_timeout` — on expiry
/// the attempt is abandoned and [`TransportError::NoResponse`] returned.
/// The helper thread stays pinned until the OS answers (it cannot be
/// cancelled); that mirrors the oracle abandoning the attempt.
#[cfg(unix)]
fn connect_std_with(
    address: &Path,
    connect_timeout_ms: u64,
    connect: impl FnOnce(&Path) -> std::io::Result<std::os::unix::net::UnixStream> + Send + 'static,
) -> Result<std::os::unix::net::UnixStream, TransportError> {
    let owned = PathBuf::from(address);
    let (tx, rx) = channel::<std::io::Result<std::os::unix::net::UnixStream>>();
    thread::Builder::new()
        .name("vb-connect".to_string())
        .spawn(move || {
            let _ = tx.send(connect(&owned));
        })
        .map_err(|e| TransportError::Other(format!("connect thread: {e}")))?;
    match rx.recv_timeout(Duration::from_millis(connect_timeout_ms)) {
        Ok(Ok(stream)) => Ok(stream),
        Ok(Err(err)) => Err(map_connect_error(err, address)),
        Err(_) => Err(TransportError::NoResponse {
            address: address.display().to_string(),
        }),
    }
}

/// ENOENT / ECONNREFUSED → `NotRunning`; the connect is bounded by
/// `connect_timeout_ms`, expiry → `NoResponse` (F4).
#[cfg(unix)]
fn connect_std(
    address: &Path,
    connect_timeout_ms: u64,
) -> Result<std::os::unix::net::UnixStream, TransportError> {
    connect_std_with(address, connect_timeout_ms, |a| {
        std::os::unix::net::UnixStream::connect(a)
    })
}

/// A live control connection: the pump's command queue + the socket address
/// for error messages.
struct MuxConn {
    cmd: UnboundedSender<Cmd>,
    address: String,
    /// Per-`rpc`-stream read budget (`CALL_TIMEOUT` in production; tests
    /// inject a short value). Long-lived targets carry no read deadline.
    call_timeout: Duration,
}

impl ControlConn for MuxConn {
    fn open_stream(&self, target: &str) -> Result<Box<dyn ByteStream>, TransportError> {
        let (reply_tx, reply_rx) = channel();
        self.cmd
            .send(Cmd::Open {
                target: target.to_string(),
                reply: reply_tx,
            })
            .map_err(|_| closed_err())?;
        match reply_rx.recv_timeout(OPEN_TIMEOUT) {
            Ok(Ok(id)) => Ok(Box::new(MuxStream {
                cmd: self.cmd.clone(),
                id,
                // A call budget only bounds `rpc` exchanges; `attach`/`fwd:`
                // streams are long-lived bridges (`read_deadline_for`).
                read_deadline: read_deadline_for(target, self.call_timeout),
                next_read_tag: 1,
            })),
            Ok(Err(reason)) => Err(TransportError::Other(reason)),
            Err(_) => Err(TransportError::NoResponse {
                address: self.address.clone(),
            }),
        }
    }

    fn close(&self) {
        let _ = self.cmd.send(Cmd::Close);
    }
}

/// The read budget for an opened stream's `read` calls. Only the `rpc`
/// target is deadline-bound (the oracle `mux-rpc.ts` `oneCall` timeout);
/// every other target — `attach`, `fwd:<port>`, and any future bridge — is
/// a long-lived stream whose reads park until data, peer FIN (EOF) or
/// connection death. The open/handshake budget ([`OPEN_TIMEOUT`]) applies
/// to every target regardless.
fn read_deadline_for(target: &str, call_timeout: Duration) -> Option<Duration> {
    if target == RPC_TARGET {
        Some(call_timeout)
    } else {
        None
    }
}

/// One opened stream: writes/FIN/reads ride the pump; `Ok(0)` from `read`
/// is the oracle's end-of-stream.
struct MuxStream {
    cmd: UnboundedSender<Cmd>,
    id: u32,
    /// Read budget for this stream: `Some` only on `rpc` streams (the call
    /// deadline); `None` (`attach`/`fwd:`) blocks until data, EOF or
    /// connection death. `attach` callers may lower it post-open via
    /// [`ByteStream::set_read_deadline`] to poll other inputs between reads.
    read_deadline: Option<Duration>,
    /// Next `Cmd::Read` tag (per-stream monotonic; a cancel targets exactly
    /// one read).
    next_read_tag: u64,
}

impl ByteStream for MuxStream {
    fn write_all(&mut self, data: &[u8]) -> Result<(), TransportError> {
        let (reply_tx, reply_rx) = channel();
        self.cmd
            .send(Cmd::Write {
                id: self.id,
                bytes: data.to_vec(),
                reply: reply_tx,
            })
            .map_err(|_| closed_err())?;
        match reply_rx.recv_timeout(CALL_TIMEOUT) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(msg)) => Err(TransportError::Other(msg)),
            Err(_) => Err(TransportError::NoResponse {
                address: "worker.sock".to_string(),
            }),
        }
    }

    fn half_close(&mut self) -> Result<(), TransportError> {
        self.cmd
            .send(Cmd::Fin { id: self.id })
            .map_err(|_| closed_err())
    }

    fn set_read_deadline(&mut self, deadline: Option<Duration>) {
        self.read_deadline = deadline;
    }

    fn read(&mut self, buf: &mut [u8]) -> Result<usize, TransportError> {
        let tag = self.next_read_tag;
        self.next_read_tag += 1;
        let (reply_tx, reply_rx) = channel();
        self.cmd
            .send(Cmd::Read {
                id: self.id,
                max: buf.len(),
                tag,
                reply: reply_tx,
            })
            .map_err(|_| closed_err())?;
        // Long-lived streams (`attach`, `fwd:`): park until data, peer FIN
        // (EOF) or connection death — the oracle keeps an idle console open
        // indefinitely. `rpc` streams keep the call budget.
        let reply = match self.read_deadline {
            Some(budget) => match reply_rx.recv_timeout(budget) {
                Ok(reply) => reply,
                Err(RecvTimeoutError::Timeout) => {
                    // Give up on the parked read: cancel it in the pump so a
                    // retried read cannot have its chunk consumed by the
                    // abandoned waiter. `CancelRead` rides the FIFO command
                    // channel, so it is processed before any retry's read.
                    let _ = self.cmd.send(Cmd::CancelRead { id: self.id, tag });
                    return Err(TransportError::NoResponse {
                        address: "worker.sock".to_string(),
                    });
                }
                Err(RecvTimeoutError::Disconnected) => return Err(closed_err()),
            },
            None => reply_rx.recv().map_err(|_| closed_err())?,
        };
        match reply {
            Ok(data) => {
                let n = data.len().min(buf.len());
                buf[..n].copy_from_slice(&data[..n]);
                Ok(n)
            }
            Err(msg) => Err(TransportError::Other(msg)),
        }
    }

    fn close(&mut self) {
        let _ = self.cmd.send(Cmd::Reset { id: self.id });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // The connect helpers and the socket-pair fake worker are POSIX-only;
    // the win32 pipe path is exercised on Windows runners, not here.
    #[cfg(unix)]
    use std::sync::{Arc, Condvar, Mutex};
    #[cfg(unix)]
    use vb_mux::{Frame, FrameType};

    #[cfg(unix)]
    #[test]
    fn connect_expiry_maps_to_no_response_without_waiting() {
        // W3-F4: a hung connect (the fake closure parks on a gate) must
        // expire after `connect_timeout_ms` and map to NoResponse — never
        // block the caller indefinitely. The gate is released after the
        // assertion so the helper thread exits and the test binary does not
        // leak a stuck thread.
        const ADDR: &str = "/nonexistent/worker.sock";
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let gate2 = Arc::clone(&gate);
        let out = connect_std_with(Path::new(ADDR), 30, move |_| {
            let (lock, cv) = &*gate2;
            let mut open = lock.lock().unwrap();
            while !*open {
                open = cv.wait(open).unwrap();
            }
            Err(std::io::Error::other("unreachable: gate released"))
        });
        assert!(
            matches!(
                out,
                Err(TransportError::NoResponse { .. })
            ),
            "a hung connect must expire (mapped to NoResponse), not block: {out:?}"
        );
        let (lock, cv) = &*gate;
        *lock.lock().unwrap() = true;
        cv.notify_all();
    }

    #[cfg(unix)]
    #[test]
    fn connect_success_returns_the_socket() {
        // Real listen socket: the bounded connect succeeds within the budget.
        static SEQ: std::sync::atomic::AtomicUsize =
            std::sync::atomic::AtomicUsize::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "vb-connect-ok-{}-{}",
            std::process::id(),
            seq
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let sock_path = dir.join("worker.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock_path).unwrap();
        let out = connect_std(&sock_path, 2_000);
        assert!(out.is_ok(), "connect to a live socket: {out:?}");
        drop(listener);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn connect_missing_socket_maps_to_not_running() {
        // ENOENT → NotRunning (oracle `client.ts` mapping), not a hang.
        let out = connect_std(Path::new("/nonexistent/worker.sock"), 2_000);
        assert!(matches!(
            out,
            Err(TransportError::NotRunning { .. })
        ));
    }

    // ---- long-lived stream read deadlines (attach/fwd vs rpc) ----

    /// A canned in-process worker: the peer end of a real socket pair
    /// speaking the mux wire protocol from the test (host-role responses:
    /// OPEN_OK, DATA, FIN, socket shutdown).
    #[cfg(unix)]
    struct FakeWorker {
        peer: std::os::unix::net::UnixStream,
        decoder: FrameDecoder,
    }

    #[cfg(unix)]
    impl FakeWorker {
        fn send(&mut self, frame: &Frame) {
            use std::io::Write as _;
            self.peer
                .write_all(&frame.to_bytes())
                .expect("write frame to the client socket");
        }

        /// Block until an OPEN frame arrives (skipping the client's startup
        /// HELLO and any other control traffic); returns (id, target).
        fn await_open(&mut self) -> (u32, String) {
            use std::io::Read as _;
            let mut buf = [0u8; 4096];
            loop {
                let n = self.peer.read(&mut buf).expect("read client frames");
                assert!(n > 0, "client socket closed before OPEN");
                let frames = self.decoder.push(&buf[..n]).expect("decode client frames");
                for f in frames {
                    if f.frame_type == FrameType::Open.value() {
                        return (f.stream_id, String::from_utf8(f.payload).unwrap_or_default());
                    }
                }
            }
        }

        /// Shut the socket down so the pump sees EOF and fails parked reads.
        fn disconnect(&mut self) {
            let _ = self.peer.shutdown(std::net::Shutdown::Both);
        }
    }

    /// A live [`MuxConn`] + [`FakeWorker`] over a real socket pair — pump
    /// thread and nonblocking client socket exactly as `MuxConnector` runs
    /// them. `call_timeout` is the injected `rpc` read budget (stands in for
    /// the production 30 s `CALL_TIMEOUT`).
    #[cfg(unix)]
    fn spawn_conn(call_timeout: Duration) -> (MuxConn, FakeWorker) {
        let (client, peer) = std::os::unix::net::UnixStream::pair().expect("socket pair");
        client.set_nonblocking(true).expect("nonblocking client");
        let (tx, rx) = unbounded_channel::<Cmd>();
        thread::Builder::new()
            .name("vb-mux-conn-test".to_string())
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("tokio runtime");
                runtime.block_on(async move {
                    if let Ok(sock) = TokioUnixStream::from_std(client) {
                        pump(Session::new(sock), rx).await;
                    }
                });
            })
            .expect("pump thread");
        (
            MuxConn {
                cmd: tx,
                address: "test-worker.sock".to_string(),
                call_timeout,
            },
            FakeWorker {
                peer,
                decoder: FrameDecoder::new(),
            },
        )
    }

    /// Drive the open handshake exactly like `MuxConn::open_stream` and
    /// return the concrete stream — the tests that park reads on helper
    /// threads need the concrete type (the `dyn ByteStream` object is
    /// `!Send`).
    #[cfg(unix)]
    fn open_concrete(conn: &MuxConn, target: &str, worker: &mut FakeWorker) -> MuxStream {
        let (reply_tx, reply_rx) = channel();
        conn.cmd
            .send(Cmd::Open {
                target: target.to_string(),
                reply: reply_tx,
            })
            .expect("pump alive");
        let (id, seen) = worker.await_open();
        assert_eq!(seen, target, "the worker must see the requested target");
        worker.send(&Frame::control(FrameType::OpenOk.value(), id));
        let id = reply_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("open acknowledged")
            .expect("open refused");
        MuxStream {
            cmd: conn.cmd.clone(),
            id,
            read_deadline: read_deadline_for(target, conn.call_timeout),
            next_read_tag: 1,
        }
    }

    #[test]
    fn read_deadline_mapping_only_rpc_is_bounded() {
        let budget = Duration::from_secs(30);
        assert_eq!(read_deadline_for("rpc", budget), Some(budget));
        // Long-lived bridge targets carry no read deadline.
        assert_eq!(read_deadline_for("attach", budget), None);
        assert_eq!(read_deadline_for("fwd:22", budget), None);
        assert_eq!(read_deadline_for("fwd:443", budget), None);
    }

    #[cfg(unix)]
    #[test]
    fn attach_read_survives_idle_beyond_call_timeout() {
        // W3 parity: an idle console must stay open indefinitely. The
        // injected 80 ms budget stands in for the production 30 s
        // CALL_TIMEOUT; the read idles well past it (twice) and every chunk
        // still arrives intact — never NoResponse, never a session end.
        let (conn, mut worker) = spawn_conn(Duration::from_millis(80));
        let mut stream = open_concrete(&conn, "attach", &mut worker);
        let sid = stream.id;
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<()>();
        let (txr, rxr) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = ready_tx.send(());
            let mut b1 = [0u8; 64];
            let r1 = stream.read(&mut b1).map(|n| b1[..n].to_vec());
            let mut b2 = [0u8; 64];
            let r2 = stream.read(&mut b2).map(|n| b2[..n].to_vec());
            let _ = txr.send((r1, r2));
        });
        ready_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("first read parked");
        // Idle past the injected call budget: the parked read must not
        // time out (the old deadline ended the session here).
        std::thread::sleep(Duration::from_millis(250));
        worker.send(&Frame::new(FrameType::Data.value(), sid, b"one".to_vec()));
        // Arbitrary idle *between* chunks is equally fine.
        std::thread::sleep(Duration::from_millis(250));
        worker.send(&Frame::new(FrameType::Data.value(), sid, b"two".to_vec()));
        let (r1, r2) = rxr
            .recv_timeout(Duration::from_secs(5))
            .expect("both chunks delivered");
        assert_eq!(r1, Ok(b"one".to_vec()), "first chunk intact");
        assert_eq!(r2, Ok(b"two".to_vec()), "second chunk intact");
    }

    #[cfg(unix)]
    #[test]
    fn rpc_read_deadline_is_unchanged() {
        // The call budget still bounds `rpc` reads: an unanswered read
        // surfaces NoResponse after the injected 80 ms (production 30 s).
        let (conn, mut worker) = spawn_conn(Duration::from_millis(80));
        let mut stream = open_concrete(&conn, "rpc", &mut worker);
        let mut buf = [0u8; 64];
        let start = std::time::Instant::now();
        let out = stream.read(&mut buf);
        let elapsed = start.elapsed();
        assert!(
            matches!(out, Err(TransportError::NoResponse { .. })),
            "an unanswered rpc read must expire: {out:?}"
        );
        assert!(
            elapsed >= Duration::from_millis(60) && elapsed < Duration::from_secs(3),
            "the rpc read budget must bound the wait (took {elapsed:?})"
        );
    }

    #[cfg(unix)]
    #[test]
    fn dropped_parked_read_does_not_swallow_the_next_chunk() {
        // W3: an abandoned read (deadline expired, no answer) must not stay
        // parked and eat the chunk a retried read asks for. The client
        // sends `CancelRead` on expiry; it rides the FIFO command channel
        // ahead of the retry, so the pump drops the stale waiter before the
        // fresh read parks.
        let (conn, mut worker) = spawn_conn(Duration::from_millis(80));
        let mut stream = open_concrete(&conn, "rpc", &mut worker);
        let mut buf = [0u8; 64];
        assert!(matches!(
            stream.read(&mut buf),
            Err(TransportError::NoResponse { .. })
        ));
        // The first read above expired on the injected 80 ms budget and
        // sent `CancelRead`. The retry must not inherit that tight budget:
        // the pump gives the chunk to whichever read is parked when the
        // frame drains, so the only thing under test is the CancelRead v.s.
        // retry ordering, not the budget itself. With the 80 ms budget
        // preserved for the retry, the payload (sent at park + 50 ms) left
        // ~30 ms of scheduling slack against the pump — a loaded macOS
        // runner lost that race and the retry expired to NoResponse before
        // the chunk was dispatched (hosted CI flake). A generous retry
        // budget makes the CancelRead ordering the decisive factor.
        stream.set_read_deadline(Some(Duration::from_secs(5)));
        // Retry (as the RPC layer would after a deadline): the cancelled
        // parked read must not consume the next chunk.
        let sid = stream.id;
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<()>();
        let (txr, rxr) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = ready_tx.send(());
            let mut b = [0u8; 64];
            let _ = txr.send(stream.read(&mut b).map(|n| b[..n].to_vec()));
        });
        ready_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("retry read started");
        // Settle: the pump has processed CancelRead and parked the retry
        // before the chunk arrives.
        std::thread::sleep(Duration::from_millis(50));
        worker.send(&Frame::new(FrameType::Data.value(), sid, b"payload".to_vec()));
        assert_eq!(
            rxr.recv_timeout(Duration::from_secs(5)),
            Ok(Ok(b"payload".to_vec())),
            "the retried read must get the chunk intact, not the abandoned read"
        );
    }

    #[cfg(unix)]
    #[test]
    fn peer_fin_ends_an_idle_attach_read_with_eof() {
        // The no-deadline exemption must not hang: a peer FIN resolves the
        // parked read with EOF (oracle `handleFin` → `push(null)`), so a
        // closed console ends the session promptly.
        let (conn, mut worker) = spawn_conn(Duration::from_millis(80));
        let mut stream = open_concrete(&conn, "attach", &mut worker);
        let sid = stream.id;
        let (txr, rxr) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut b = [0u8; 64];
            let _ = txr.send(stream.read(&mut b));
        });
        worker.send(&Frame::control(FrameType::Fin.value(), sid));
        assert_eq!(
            rxr.recv_timeout(Duration::from_secs(5)),
            Ok(Ok(0)),
            "peer FIN must resolve the parked read as EOF"
        );
    }

    #[cfg(unix)]
    #[test]
    fn connection_death_fails_a_parked_read() {
        // The no-deadline exemption must not hang: when the worker socket
        // dies, parked reads fail promptly with the connection-closed error
        // instead of waiting forever.
        let (conn, mut worker) = spawn_conn(Duration::from_millis(80));
        let mut stream = open_concrete(&conn, "attach", &mut worker);
        let (txr, rxr) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut b = [0u8; 64];
            let _ = txr.send(stream.read(&mut b));
        });
        // Client-side teardown plus the socket shutdown: either path must
        // fail the parked read with the connection-closed error.
        drop(conn);
        worker.disconnect();
        match rxr.recv_timeout(Duration::from_secs(5)) {
            Ok(Err(TransportError::Other(msg))) => {
                assert!(msg.contains("worker connection closed"), "unexpected error: {msg}");
            }
            other => panic!("parked read must fail on connection death, got {other:?}"),
        }
    }

    // H-27: the win32 busy-pipe retry core is generic over the open call, so
    // its contract is pinned here (runs on every platform) even though the
    // pipe itself only exists on Windows.
    #[test]
    fn pipe_busy_retry_until_success() {
        let mut waits = Vec::new();
        let mut calls = 0;
        let got = open_with_pipe_busy_retry(
            Duration::from_millis(500),
            || {
                calls += 1;
                if calls < 3 {
                    Err(std::io::Error::from_raw_os_error(ERROR_PIPE_BUSY))
                } else {
                    Ok("open")
                }
            },
            |d| waits.push(d),
        );
        assert_eq!(got.unwrap(), "open");
        assert_eq!(waits, vec![PIPE_BUSY_RETRY; 2]);
    }

    #[test]
    fn pipe_busy_retry_gives_up_at_deadline() {
        let mut calls = 0;
        let mut waits = 0;
        let got = open_with_pipe_busy_retry(
            Duration::from_millis(30),
            || {
                calls += 1;
                Err::<(), _>(std::io::Error::from_raw_os_error(ERROR_PIPE_BUSY))
            },
            |_| waits += 1,
        );
        assert_eq!(got.unwrap_err().raw_os_error(), Some(ERROR_PIPE_BUSY));
        assert!(calls >= 2, "must have retried, calls={calls}");
        assert!(waits >= 1, "must have waited between attempts");
    }

    #[test]
    fn non_busy_pipe_error_fails_without_retry() {
        // ERROR_FILE_NOT_FOUND (2, the ENOENT twin → NotRunning) must pass
        // straight through, never retried.
        let mut calls = 0;
        let got = open_with_pipe_busy_retry(
            Duration::from_millis(500),
            || {
                calls += 1;
                Err::<(), _>(std::io::Error::from_raw_os_error(2))
            },
            |_| panic!("must not wait on a non-busy error"),
        );
        assert_eq!(got.unwrap_err().raw_os_error(), Some(2));
        assert_eq!(calls, 1);
    }
}
