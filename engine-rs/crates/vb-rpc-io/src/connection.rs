//! One accepted connection: host-role mux channel + `RpcServer` session.
//!
//! Mirrors `worker-main.ts` `serveConnection` (:501-521): every accepted
//! socket gets a fresh `MuxChannel` in the **host** role (the worker owns
//! PING/PONG liveness) with one `RpcServer` attached (one `RpcSession` per
//! connection). Stream semantics follow `mux-rpc.ts`:
//!
//! * `rpc` streams carry exactly one NDJSON request line in, one response
//!   line out, then FIN (the oracle's `handled` latch — the [`LineDecoder`]
//!   is spent after its first outcome);
//! * `attach` / `fwd:<port>` targets are gated on the session state
//!   (mismatch → mismatch message; no handshake → handshake-required) and
//!   then delegated to the caller's stream handler as a [`StreamHandle`].
//!
//! Threading: `vb_mux::MuxChannel` is `!Send` (its open handler is a plain
//! `dyn FnMut`), so — exactly like `vb-mux-io` — the pump runs on a
//! dedicated OS thread hosting a current-thread tokio runtime (see
//! `server.rs`; on win32 the pipe transport forces every connection onto
//! the accept thread's own runtime, see `pipe.rs`). The reader/writer
//! socket tasks are spawned on that
//! runtime; all queues are bounded (RS-05) and every command reply rides a
//! deadline (RS-04).

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, watch};
use tokio::time::{interval_at, timeout, Instant, MissedTickBehavior};

use vb_mux::{Event, MuxChannel, Role};
use vb_rpc::json::Value;
use vb_rpc::line::{Feed, LineDecoder};
use vb_rpc::session::MethodHandler;
use vb_rpc::{RpcResponse, RpcServer, RpcSession, ServerConfig, RPC_TARGET};

use crate::methods::MethodRegistry;
use crate::stream::{BridgeCmd, StreamHandle};

/// Socket read chunk size for the reader task.
const READ_BUF: usize = 64 * 1024;
/// Bounded inbound byte-queue depth (reader task → pump).
const IN_QUEUE: usize = 32;
/// Bounded outbound frame-queue depth (pump → writer task).
const OUT_QUEUE: usize = 32;
/// Bounded bridge command queue depth (stream handles → pump).
const BRIDGE_CMD_QUEUE: usize = 64;
/// Bounded per-bridge inbound data queue depth (pump → stream handle).
const BRIDGE_DATA_QUEUE: usize = 32;
/// Max bytes pulled off a stream per pump pass.
const PULL_MAX: usize = 64 * 1024;
/// Grace given to the writer task to flush queued frames on connection end.
const WRITER_GRACE: Duration = Duration::from_secs(1);

/// The future returned by the caller's stream handler.
pub type StreamFuture = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;

/// The stream-handler callback: `attach` / `fwd:<port>` targets receive a
/// duplex [`StreamHandle`] to bridge. The returned future is spawned on the
/// connection's runtime; it must terminate when the handle reports
/// end-of-stream (dropping the handle is enough).
pub type StreamHandlerFn = Arc<dyn Fn(String, StreamHandle) -> StreamFuture + Send + Sync + 'static>;

/// Observability trail (TS `onRequest`): method + client `op` for every
/// parsed request. Must not panic (vb-rpc's design note) and must not
/// influence policy.
pub type OnRequestFn = Arc<dyn Fn(&str, Option<&str>) + Send + Sync + 'static>;

/// Pre-accept gate for delegated stream targets (`attach`, `fwd:<port>`).
/// Consulted synchronously inside the open handler, after the session
/// checks: `Some(message)` answers OPEN with OPEN_FAIL + message — the
/// faithful equivalent of the oracle `onStream` throwing (e.g.
/// "already attached (single-attach v1…)" or "guest tunnel not up" in
/// `worker-main.ts`); `None` accepts and the stream handler runs.
pub type StreamGateFn = Arc<dyn Fn(&str) -> Option<String> + Send + Sync + 'static>;

/// Per-server settings shared by every connection (built once in
/// `server.rs`).
pub(crate) struct ConnSettings {
    pub config: ServerConfig,
    pub methods: Arc<dyn MethodRegistry>,
    pub on_stream: Option<StreamHandlerFn>,
    pub on_request: Option<OnRequestFn>,
    /// Caller's pre-accept check for delegated targets (single-attach
    /// refusal, tunnel-not-up); consulted inside `decide`.
    pub stream_gate: Option<StreamGateFn>,
    /// Real-time cadence driving `MuxChannel::tick` (liveness PING/PONG).
    pub tick_interval: Duration,
    /// Deadline for every bridge command reply (RS-04).
    pub cmd_timeout: Duration,
}

/// Per-bridge pump state.
struct BridgeState {
    data_tx: Option<mpsc::Sender<Vec<u8>>>,
}

/// Why a connection ended (internal; every path flushes and closes, so the
/// reason only documents teardown — the peer observes the socket close).
enum End {
    PeerClosed,
    Io,
    ChannelDied,
    Shutdown,
}

/// Reader task → pump messages.
enum Inbound {
    Bytes(Vec<u8>),
    /// Terminal socket error (the OS text is not surfaced: this crate has
    /// no logger; the peer just observes the connection close).
    Err,
}

/// Incoming-OPEN gating state shared between the pump and the channel's
/// open handler (the handler runs synchronously inside `feed`). Mirrors
/// `RpcServer::gate_target`'s three checks; the session copy is refreshed
/// after every handled request.
struct Gate {
    session: RpcSession,
    mismatch_msg: String,
    has_stream_handler: bool,
    stream_gate: Option<StreamGateFn>,
}

fn decide(gate: &Gate, target: &str) -> Option<String> {
    if target == RPC_TARGET {
        return None;
    }
    if gate.session.mismatched {
        return Some(gate.mismatch_msg.clone());
    }
    if !gate.session.handshaked {
        return Some("handshake required: call vm.hello first".to_owned());
    }
    if !gate.has_stream_handler {
        return Some(format!("no handler for target '{target}'"));
    }
    // Caller's pre-accept refusal (oracle `onStream` throw → OPEN_FAIL).
    if let Some(stream_gate) = &gate.stream_gate {
        if let Some(message) = stream_gate(target) {
            return Some(message);
        }
    }
    None
}

/// Serve one accepted connection to completion. Runs on the connection's
/// dedicated thread inside a current-thread runtime (`MuxChannel` is
/// `!Send`). `S` is the duplex transport: a registered `tokio::net::UnixStream`
/// (POSIX) or a driver-bound `NamedPipeServer` (win32 — see `pipe.rs` for
/// why the pipe must never leave the runtime that created it). The tokio
/// wrapper must already be created on the runtime polling it; the unix call
/// sites convert via `UnixStream::from_std` inside the target thread, the
/// win32 call site passes the pipe object directly (its registration happens
/// at `ServerOptions::create` and stays put).
pub(crate) async fn run<S>(
    socket: S,
    settings: Arc<ConnSettings>,
    mut shutdown_rx: watch::Receiver<bool>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut rd, mut wr) = tokio::io::split(socket);
    if *shutdown_rx.borrow_and_update() {
        return;
    }
    let (in_tx, mut in_rx) = mpsc::channel::<Inbound>(IN_QUEUE);
    let (out_tx, mut out_rx) = mpsc::channel::<Vec<u8>>(OUT_QUEUE);

    let reader = tokio::spawn(async move {
        let mut buf = vec![0u8; READ_BUF];
        loop {
            match rd.read(&mut buf).await {
                Ok(0) => break, // EOF: dropping in_tx ends the connection
                Ok(n) => {
                    if in_tx.send(Inbound::Bytes(buf[..n].to_vec())).await.is_err() {
                        break;
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(err) => {
                    let _ = err;
                    let _ = in_tx.try_send(Inbound::Err);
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

    let mut channel = MuxChannel::new(Role::Host);
    let server = build_server(&settings);
    // Pre-compute the mismatch text from the server itself so the open
    // handler cannot drift from `gate_target`'s wording.
    let mismatch_msg = server.mismatch_message("<unknown>");
    let gate = Arc::new(Mutex::new(Gate {
        session: RpcSession::default(),
        mismatch_msg,
        has_stream_handler: settings.on_stream.is_some(),
        stream_gate: settings.stream_gate.clone(),
    }));
    {
        let shared = Arc::clone(&gate);
        channel.set_open_handler(move |target| match shared.lock() {
            Ok(g) => decide(&g, target),
            Err(poisoned) => decide(&poisoned.into_inner(), target),
        });
    }

    let (cmd_tx, mut cmd_rx) = mpsc::channel::<BridgeCmd>(BRIDGE_CMD_QUEUE);
    let mut pump = Pump {
        channel,
        server,
        gate,
        settings: Arc::clone(&settings),
        cmd_tx,
        out_tx: out_tx.clone(),
        rpc: HashMap::new(),
        bridges: HashMap::new(),
    };
    drop(out_tx); // the pump holds the only remaining sender clone

    let start = Instant::now();
    let mut ticker = interval_at(start + settings.tick_interval, settings.tick_interval);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);

    let end = loop {
        tokio::select! {
            biased;
            inbound = in_rx.recv() => {
                match inbound {
                    Some(Inbound::Bytes(bytes)) => {
                        pump.channel.feed(&bytes);
                        if let Some(end) = pump.pump().await { break end; }
                    }
                    Some(Inbound::Err) => break End::Io,
                    None => break End::PeerClosed,
                }
            }
            cmd = cmd_rx.recv() => {
                match cmd {
                    // The pump clone of cmd_tx keeps this alive while the
                    // pump runs; None is unreachable but maps to shutdown.
                    None => break End::Shutdown,
                    Some(cmd) => {
                        apply_cmd(&mut pump.channel, cmd);
                        if let Some(end) = pump.pump().await { break end; }
                    }
                }
            }
            _ = ticker.tick() => {
                // The channel clock starts at 0 and advances with elapsed
                // time; `last_pong_ms`/`last_ping_ms` staying 0 until the
                // first PING/PONG (or HELLO) is safe because the first tick
                // is scheduled at `tick_interval` (interval_at above), so
                // the first `now_ms - last_pong_ms` delta is bounded by one
                // interval (default 5 s, well under PONG_TIMEOUT_MS). Ticks
                // here never jump to epoch scale, so no seed tick is needed
                // (unlike vb-bin, whose injected clock is epoch ms).
                let now_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
                pump.channel.tick(now_ms);
                if let Some(end) = pump.pump().await { break end; }
            }
            // Ok: the flag was set; Err: the handle was dropped. Both mean
            // graceful shutdown.
            _ = shutdown_rx.changed() => break End::Shutdown,
        }
    };
    match end {
        End::PeerClosed | End::Io | End::ChannelDied | End::Shutdown => {}
    }

    // Flush what the pump queued, then close the socket (the peer sees EOF).
    drop(pump.out_tx);
    if timeout(WRITER_GRACE, &mut writer).await.is_err() {
        writer.abort();
    }
    reader.abort();
}

/// The pump: owns the channel + session for the connection's lifetime.
struct Pump {
    channel: MuxChannel,
    server: RpcServer,
    gate: Arc<Mutex<Gate>>,
    settings: Arc<ConnSettings>,
    cmd_tx: mpsc::Sender<BridgeCmd>,
    out_tx: mpsc::Sender<Vec<u8>>,
    /// `rpc` streams awaiting their single request line.
    rpc: HashMap<u32, LineDecoder>,
    /// Delegated streams: pump → handle data queues. `data_tx` is dropped
    /// (→ handle `read()` reports EOF) when the peer FINs with the buffer
    /// drained, the handle goes away, or the stream ends.
    bridges: HashMap<u32, BridgeState>,
}

impl Pump {
    /// Drain channel events and stream data until quiescent. Frames go to
    /// the writer queue, notifications update state; returns the end
    /// reason when the channel died or the writer vanished.
    async fn pump(&mut self) -> Option<End> {
        loop {
            let events = self.channel.drain_out();
            let had_events = !events.is_empty();
            for event in events {
                match event {
                    Event::Frame(frame) => {
                        let mut bytes = Vec::new();
                        frame.encode(&mut bytes);
                        if self.out_tx.send(bytes).await.is_err() {
                            return Some(End::Io);
                        }
                    }
                    Event::StreamIncoming { id, target } => self.accept_stream(id, target),
                    Event::StreamDone { id } => {
                        // Dropping the bridge data sender makes the handle's
                        // read() report end-of-stream.
                        self.rpc.remove(&id);
                        self.bridges.remove(&id);
                    }
                    Event::LivenessTimeout | Event::ProtocolError(_) => {
                        return Some(End::ChannelDied);
                    }
                    // Ready / Opened / Refused / PeerRestarted: the control
                    // plane never opens streams toward the client; a client
                    // re-HELLO (restart) simply destroys its streams, which
                    // arrives as StreamDone events.
                    _ => {}
                }
            }

            let mut pulled = false;
            // `rpc` streams: pull buffered bytes, answer the first line.
            let ids: Vec<u32> = self.rpc.keys().copied().collect();
            for id in ids {
                let chunk = self.channel.stream_read(id, PULL_MAX);
                if chunk.is_empty() {
                    continue;
                }
                pulled = true;
                let Some(decoder) = self.rpc.get_mut(&id) else { continue };
                match decoder.feed(&chunk) {
                    Feed::Line(line) => {
                        let response = self.server.handle_request(&line);
                        self.sync_gate();
                        self.respond(id, response);
                    }
                    Feed::TooLarge => {
                        // Oracle: `stream.destroy(new Error("rpc request
                        // too large"))` — a RESET is the wire equivalent.
                        self.channel.stream_reset(id);
                    }
                    Feed::Partial => {}
                }
            }
            // Delegated streams: push buffered bytes to their handles.
            let ids: Vec<u32> = self.bridges.keys().copied().collect();
            for id in ids {
                let Some(bridge) = self.bridges.get_mut(&id) else { continue };
                let chunk = self.channel.stream_read(id, PULL_MAX);
                if !chunk.is_empty() {
                    pulled = true;
                    if let Some(tx) = &bridge.data_tx {
                        // Bounded queue: a slow bridge parks the pump (backpressure).
                        if tx.send(chunk).await.is_err() {
                            bridge.data_tx = None;
                            self.channel.stream_reset(id);
                        }
                    }
                } else if bridge.data_tx.is_some()
                    && self.channel.registry().get(id).is_some_and(|s| s.fin_received())
                {
                    // Peer FIN with the buffer drained: report EOF to the
                    // handler (read() -> None) while the write side stays
                    // usable for a half-close reply.
                    bridge.data_tx = None;
                }
            }
            if !had_events && !pulled {
                return None;
            }
        }
    }

    /// Register an accepted incoming stream: `rpc` gets the request-line
    /// decoder; anything else becomes a bridge with a spawned handler.
    fn accept_stream(&mut self, id: u32, target: String) {
        if target == RPC_TARGET {
            self.rpc.insert(id, LineDecoder::new());
            return;
        }
        let (data_tx, data_rx) = mpsc::channel(BRIDGE_DATA_QUEUE);
        self.bridges.insert(id, BridgeState { data_tx: Some(data_tx) });
        // The open handler only accepts non-rpc targets when a stream
        // handler exists; the guard is belt-and-braces.
        if let Some(handler) = &self.settings.on_stream {
            let handle = StreamHandle::new(
                id,
                target.clone(),
                self.cmd_tx.clone(),
                data_rx,
                self.settings.cmd_timeout,
            );
            tokio::spawn(handler(target, handle));
        }
    }

    /// Write one response line and FIN (the oracle's write-then-end).
    fn respond(&mut self, id: u32, response: RpcResponse) {
        let mut line = response.encode();
        line.push('\n');
        // The response is one small line; the peer's initial credit always
        // covers it (256 KiB window).
        self.channel.stream_write(id, line.as_bytes());
        self.channel.stream_fin(id);
    }

    /// Mirror the session state into the open-handler gate.
    fn sync_gate(&mut self) {
        let session = self.server.session().clone();
        match self.gate.lock() {
            Ok(mut g) => g.session = session,
            Err(poisoned) => poisoned.into_inner().session = session,
        }
    }
}

/// Apply one bridge command to the channel.
fn apply_cmd(channel: &mut MuxChannel, cmd: BridgeCmd) {
    match cmd {
        BridgeCmd::Write { id, data, reply } => {
            let written = channel.stream_write(id, &data);
            let _ = reply.send(written);
        }
        BridgeCmd::Fin { id } => channel.stream_fin(id),
        BridgeCmd::Reset { id } => channel.stream_reset(id),
    }
}

/// Build the per-connection `RpcServer`: the caller's registry becomes the
/// method map (names → dispatcher closures) and the optional `on_request`
/// trail rides `with_on_request`.
fn build_server(settings: &ConnSettings) -> RpcServer {
    let methods: HashMap<String, MethodHandler> = settings
        .methods
        .names()
        .into_iter()
        .map(|name| {
            let registry = Arc::clone(&settings.methods);
            let key = name.clone();
            let handler: MethodHandler = Arc::new(move |params: Option<&Value>, session: &RpcSession| {
                registry.call(&key, params, session)
            });
            (name, handler)
        })
        .collect();
    let mut server = RpcServer::new(settings.config.clone(), methods);
    if let Some(hook) = &settings.on_request {
        let hook = Arc::clone(hook);
        server = server.with_on_request(move |method: &str, op: Option<&str>| hook(method, op));
    }
    server
}
