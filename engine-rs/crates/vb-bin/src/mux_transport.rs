//! The mux-framed `worker.sock` connector: the client side of the control
//! channel — a guest-role [`MuxChannel`] over AF_UNIX implementing the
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
//! socket → `NotRunning` ("no worker on … (not running)"), a deadline with
//! no answer → `NoResponse`, an OPEN_FAIL refusal carries the worker's own
//! message (e.g. the single-attach busy text) through `Other`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Sender};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream as TokioUnixStream;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use vb_client::transport::{ByteStream, ConnectRequest, Connector, ControlConn, TransportError};
use vb_mux::{Event, FrameDecoder, MuxChannel, Role};

/// The oracle's `openStream` default deadline (client.ts uses 30 s for
/// `attach`/`fwd`; RPC opens ride the same budget).
const OPEN_TIMEOUT: Duration = Duration::from_secs(30);
/// The oracle's default RPC call budget (`mux-rpc.ts` `oneCall` timeout).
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
        reply: Sender<Result<Vec<u8>, String>>,
    },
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

/// Reads parked on a stream: `(max bytes, reply)` waiters per stream id.
type PendingReads = HashMap<u32, Vec<(usize, Sender<Result<Vec<u8>, String>>)>>;

/// The pump-thread session: sole owner of the channel and the socket.
///
/// Receive path: the mux channel releases a stream the instant both FINs
/// cross — buffered bytes included. So the pump decodes frames one at a
/// time and drains every stream into its own `recv` buffers between frames;
/// nothing can be lost to a late `Read`.
struct Session {
    ch: MuxChannel,
    sock: TokioUnixStream,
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
    fn new(sock: TokioUnixStream) -> Session {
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
    /// peer FINned or the stream is gone (the oracle's `end` → "rpc stream
    /// closed without response").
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
                let (max, reply) = pending.remove(0);
                // `have` above guarantees the buffer exists and is non-empty.
                let buf = self.recv.get_mut(&id).expect("recv buffer present");
                let n = max.min(buf.len());
                let data: Vec<u8> = buf.drain(..n).collect();
                let _ = reply.send(Ok(data));
            }
            if self.eof.contains(&id) {
                if let Some(pending) = self.reads.get_mut(&id) {
                    for (_, reply) in pending.drain(..) {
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
            Cmd::Read { id, max, reply } => {
                // A read on a stream that never opened (or already left the
                // registry before the first drain) is EOF, not a hang.
                if !self.ch.registry().contains(id)
                    && !self.recv.contains_key(&id)
                    && !self.eof.contains(&id)
                {
                    self.eof.insert(id);
                }
                self.reads.entry(id).or_default().push((max, reply));
                self.resolve_reads();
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
            for (_, reply) in pending {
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
/// `<runtime dir>/worker.sock`.
pub struct MuxConnector;

impl Connector for MuxConnector {
    fn connect(&self, req: &ConnectRequest) -> Result<Box<dyn ControlConn>, TransportError> {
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
        }))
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

/// One opened stream: writes/FIN/reads ride the pump; `Ok(0)` from `read`
/// is the oracle's end-of-stream.
struct MuxStream {
    cmd: UnboundedSender<Cmd>,
    id: u32,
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

    fn read(&mut self, buf: &mut [u8]) -> Result<usize, TransportError> {
        let (reply_tx, reply_rx) = channel();
        self.cmd
            .send(Cmd::Read {
                id: self.id,
                max: buf.len(),
                reply: reply_tx,
            })
            .map_err(|_| closed_err())?;
        match reply_rx.recv_timeout(CALL_TIMEOUT) {
            Ok(Ok(data)) => {
                let n = data.len().min(buf.len());
                buf[..n].copy_from_slice(&data[..n]);
                Ok(n)
            }
            Ok(Err(msg)) => Err(TransportError::Other(msg)),
            Err(_) => Err(TransportError::NoResponse {
                address: "worker.sock".to_string(),
            }),
        }
    }

    fn close(&mut self) {
        let _ = self.cmd.send(Cmd::Reset { id: self.id });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Condvar, Mutex};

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

    #[test]
    fn connect_missing_socket_maps_to_not_running() {
        // ENOENT → NotRunning (oracle `client.ts` mapping), not a hang.
        let out = connect_std(Path::new("/nonexistent/worker.sock"), 2_000);
        assert!(matches!(
            out,
            Err(TransportError::NotRunning { .. })
        ));
    }
}
