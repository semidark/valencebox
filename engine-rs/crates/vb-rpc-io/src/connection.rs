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
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot, watch, Notify};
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
/// Cap on simultaneous `rpc` streams awaiting their first request line
/// (M-10): each holds a [`LineDecoder`] buffer up to `MAX_REQUEST_LINE`
/// (1 MiB), so the cap bounds worst-case partial-line retention to
/// `MAX_RPC_STREAMS * 1 MiB`. The gate refuses additional `rpc` opens with
/// OPEN_FAIL (fail-closed); a real CLI opens one `rpc` stream at a time.
const MAX_RPC_STREAMS: usize = 32;
/// Grace given to the writer task to flush queued frames on connection end.
const WRITER_GRACE: Duration = Duration::from_secs(1);

/// The future returned by the caller's stream handler.
pub type StreamFuture = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;

/// The stream-handler callback: `attach` / `fwd:<port>` targets receive a
/// duplex [`StreamHandle`] to bridge. The returned future is spawned on the
/// connection's runtime; it must terminate when the handle reports
/// end-of-stream (dropping the handle is enough).
pub type StreamHandlerFn = Arc<dyn Fn(String, StreamHandle) -> StreamFuture + Send + Sync + 'static>;

/// Teardown trail for one accepted, bridged stream (H-22): invoked exactly
/// once per stream, with its id and target, when the transport side ends —
/// either via `StreamDone` (both FINs, RESET, or the bridge being dropped)
/// or because the whole connection closed. The caller uses it to roll back
/// per-target reservations made synchronously in its [`StreamGateFn`]
/// (e.g. vb-workerd's single-attach slot) even when the stream handler task
/// never actually ran.
pub type StreamDoneFn = Arc<dyn Fn(u32, &str) + Send + Sync + 'static>;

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

/// Accept-time claim trail, the mirror image of [`StreamDoneFn`]: called
/// exactly once per accepted bridged stream — synchronously inside
/// `accept_stream`, after OPEN_OK is decided and before the stream handler
/// is spawned. This is the reservation channel for tokens acquired inside
/// [`StreamGateFn`]: the gate runs before the stream id exists (the mux
/// open handler is consulted with only the target), so the caller stores
/// the claim in flight and binds it to the stream id here (R2-H05).
pub type StreamClaimFn = Arc<dyn Fn(u32, &str) + Send + Sync + 'static>;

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
    /// Teardown trail for accepted bridged streams (H-22): the caller's
    /// rollback hook for reservations made in `stream_gate`.
    pub stream_done: Option<StreamDoneFn>,
    /// Accept-time claim trail (R2-H05): called once per accepted bridged
    /// stream with its id + target, before the handler spawns. Mirrors
    /// `stream_done` so a reservation made in `stream_gate` (which has no
    /// stream id yet) can be bound to its stream id.
    pub accept_claim: Option<StreamClaimFn>,
    /// Real-time cadence driving `MuxChannel::tick` (liveness PING/PONG).
    pub tick_interval: Duration,
    /// Deadline for every bridge command reply (RS-04).
    pub cmd_timeout: Duration,
}

/// Per-bridge pump state.
struct BridgeState {
    target: String,
    data_tx: Option<mpsc::Sender<Vec<u8>>>,
    /// Outbound bytes admitted by the bridge (Write commands) but not yet
    /// emitted as DATA frames because the stream's mux send credit is
    /// exhausted (H-13). Flushed by [`Pump::flush_bridge`] as CREDIT grants
    /// arrive; FIFO order is preserved (bridges drive the handle
    /// sequentially, so the pending size is bounded by one write).
    pending_out: Vec<u8>,
    /// The parked Write awaiting full admission (H-13): completed with the
    /// admitted count once `pending_out` drains to empty. At most one write
    /// is in flight per bridge (bridges drive the handle sequentially).
    pending_reply: Option<(usize, oneshot::Sender<usize>)>,
    /// A `BridgeCmd::Fin` that arrived while outbound bytes were still
    /// pending: FIN must follow every DATA frame, so it is deferred until
    /// the flush completes (H-13).
    fin_deferred: bool,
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
/// after every handled request. The `rpc`-stream counter (M-10) is shared
/// because the handler decides inside `feed` while the pump registers the
/// decoder afterwards.
struct Gate {
    session: RpcSession,
    mismatch_msg: String,
    has_stream_handler: bool,
    stream_gate: Option<StreamGateFn>,
    /// Live `rpc` streams awaiting their first request line (bounded by
    /// [`MAX_RPC_STREAMS`]); incremented as streams register, decremented
    /// as they complete.
    rpc_open: Arc<AtomicUsize>,
}

fn decide(gate: &Gate, target: &str) -> Option<String> {
    if target == RPC_TARGET {
        // M-10: refuse additional partial `rpc` lines once the cap is
        // reached (each may buffer up to 1 MiB while awaiting its line).
        // The pump re-checks the registered count when the event lands, so
        // the refusal is belt-and-braces enforced.
        if gate.rpc_open.load(Ordering::SeqCst) >= MAX_RPC_STREAMS {
            return Some(format!(
                "too many concurrent rpc streams (cap {MAX_RPC_STREAMS})"
            ));
        }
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
        rpc_open: Arc::new(AtomicUsize::new(0)),
    }));
    {
        let shared = Arc::clone(&gate);
        channel.set_open_handler(move |target| match shared.lock() {
            Ok(g) => decide(&g, target),
            Err(poisoned) => decide(&poisoned.into_inner(), target),
        });
    }

    // R2-H06: the stalled-bridge wake channel shared with every
    // StreamHandle on this connection. A full bridge data queue parks the
    // stream's remaining bytes in the mux receive buffer; the handle
    // notifies here the moment it frees a slot, so the pump resumes the
    // drain without waiting for the next liveness tick.
    let wake = Arc::new(Notify::new());
    let (cmd_tx, mut cmd_rx) = mpsc::channel::<BridgeCmd>(BRIDGE_CMD_QUEUE);
    let mut pump = Pump {
        channel,
        server,
        gate,
        settings: Arc::clone(&settings),
        cmd_tx,
        out_tx: out_tx.clone(),
        wake: wake.clone(),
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
                        pump.apply_cmd(cmd);
                        if let Some(end) = pump.pump().await { break end; }
                    }
                }
            }
            // R2-H06: a stream handle drained a queue slot; run a pump pass
            // so parked bytes in the mux receive buffer flow into the freed
            // slot immediately (sub-tick latency, not 5 s).
            _ = wake.notified() => {
                if let Some(end) = pump.pump().await { break end; }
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

    // H-22: the caller's reservation trail (single-attach slot etc.) must
    // be released for every bridge this connection dies with. Streams that
    // ended cleanly already fired `stream_done` via StreamDone; only the
    // survivors are left here (including the handler-never-spawned case).
    if let Some(done) = &settings.stream_done {
        for (id, bridge) in &pump.bridges {
            done(*id, &bridge.target);
        }
    }

    // Final drain: flush frames the pump queued (a credit/flush pass under
    // shutdown, or a deferred FIN) before the writer closes.
    let tail = pump.channel.drain_out();
    for event in tail {
        if let Event::Frame(frame) = event {
            let mut bytes = Vec::new();
            frame.encode(&mut bytes);
            if pump.out_tx.send(bytes).await.is_err() {
                break;
            }
        }
    }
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
    /// Stalled-bridge wake (R2-H06), shared with every `StreamHandle`:
    /// notifying triggers a pump pass so a freed data-queue slot resumes
    /// the mux receive buffer drain immediately.
    wake: Arc<Notify>,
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
                        // H-22: the caller's teardown trail fires exactly
                        // once per bridged stream; dropping the data sender
                        // makes the handle's read() report end-of-stream.
                        if let Some(bridge) = self.bridges.remove(&id) {
                            if let Some(done) = &self.settings.stream_done {
                                done(id, &bridge.target);
                            }
                        } else if self.rpc.remove(&id).is_some() {
                            // M-10: the partial-line slot is released. The
                            // `.is_some()` guard keeps the counter exact
                            // when the open was refused before registration
                            // (OPEN_FAIL also emits StreamDone).
                            self.dec_rpc_open();
                        }
                    }
                    Event::LivenessTimeout | Event::ProtocolError(_) => {
                        return Some(End::ChannelDied);
                    }
                    Event::PeerRestarted => {
                        // R2-M07: the client re-HELLOed — the channel
                        // reset its registry wholesale (`reset_all`, with
                        // NO StreamDone events), so every stream this side
                        // had registered is dead on the peer. Drop the
                        // partial-line slots (their lines can never
                        // arrive), zero the open counter, and drain every
                        // bridge through the caller's teardown trail
                        // (H-22: exactly once per bridged stream).
                        // Dropping the bridge state makes handle reads
                        // report EOF and parked writes fail instead of
                        // hanging until the liveness ticker notices.
                        self.rpc.clear();
                        self.reset_rpc_open();
                        for (id, bridge) in self.bridges.drain() {
                            if let Some(done) = &self.settings.stream_done {
                                done(id, &bridge.target);
                            }
                        }
                    }
                    // Ready / Opened / Refused: the control plane never
                    // opens streams toward the client; a client re-HELLO
                    // destroys its streams in `PeerRestarted` above.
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
                let Some(tx) = &bridge.data_tx else { continue };
                if tx.capacity() == 0 {
                    // H-14 (AB-BA deadlock): the bridge's data queue is
                    // full — do NOT block the pump on `send`. Leaving the
                    // bytes in the mux receive buffer holds CREDIT for this
                    // single stream, which stalls the peer (and only the
                    // peer); the pump stays free to answer commands and
                    // finish the bridge's own writes, which is what lets
                    // the queue drain.
                    continue;
                }
                let chunk = self.channel.stream_read(id, PULL_MAX);
                if !chunk.is_empty() {
                    pulled = true;
                    // `try_send` cannot block (capacity was > 0; the pump
                    // is the only sender of this queue). An Err means the
                    // bridge gave up: reset the stream.
                    match tx.try_send(chunk) {
                        Ok(()) => {}
                        Err(_) => {
                            bridge.data_tx = None;
                            self.channel.stream_reset(id);
                        }
                    }
                } else if self
                    .channel
                    .registry()
                    .get(id)
                    .is_some_and(|s| s.fin_received())
                {
                    // Peer FIN with the buffer drained: report EOF to the
                    // handler (read() -> None) while the write side stays
                    // usable for a half-close reply.
                    bridge.data_tx = None;
                }
            }

            // H-13: credit may have arrived (a CREDIT frame was fed in
            // before this pass) or a Write/Fin command landed: admit queued
            // outbound bytes as DATA frames and complete parked writes.
            let mut flushed = false;
            let ids: Vec<u32> = self.bridges.keys().copied().collect();
            for id in ids {
                flushed |= self.flush_bridge(id);
            }

            if !had_events && !flushed && !pulled {
                return None;
            }
        }
    }

    /// Emit as much of a bridge's `pending_out` as mux send credit allows;
    /// completes the parked write once its bytes are fully admitted, and
    /// releases a deferred FIN when the queue empties (H-13). Returns
    /// `true` when any DATA frame was emitted (frames drain on the next
    /// pass).
    fn flush_bridge(&mut self, id: u32) -> bool {
        let Some(bridge) = self.bridges.get_mut(&id) else { return false };
        if bridge.pending_out.is_empty() {
            return false;
        }
        let n = self.channel.stream_write(id, &bridge.pending_out);
        if n > 0 {
            bridge.pending_out.drain(..n);
            if bridge.pending_out.is_empty() {
                if let Some((total, reply)) = bridge.pending_reply.take() {
                    // The receiver may be gone (the bridge timed out and
                    // gave up); the bytes were already emitted regardless.
                    let _ = reply.send(total);
                }
                if bridge.fin_deferred {
                    bridge.fin_deferred = false;
                    self.channel.stream_fin(id);
                }
            }
            true
        } else {
            // No credit left (or the stream died). A dead stream must not
            // strand the parked write: fail it immediately so the bridge
            // sees Closed instead of hanging for `cmd_timeout`.
            let stream_dead = self
                .channel
                .registry()
                .get(id)
                .is_none_or(|s| s.fin_sent() || s.is_reset());
            if stream_dead {
                if let Some((_, reply)) = bridge.pending_reply.take() {
                    let _ = reply.send(0);
                }
            }
            false
        }
    }

    /// Register an accepted incoming stream: `rpc` gets the request-line
    /// decoder; anything else becomes a bridge with a spawned handler.
    fn accept_stream(&mut self, id: u32, target: String) {
        if target == RPC_TARGET {
            // M-10 enforcement (the gate's OPEN_FAIL is UX; this reset
            // covers the counter race inside one ready batch): never grow
            // the partial-line set past the cap.
            if self.rpc.len() >= MAX_RPC_STREAMS {
                self.channel.stream_reset(id);
                return;
            }
            self.inc_rpc_open();
            self.rpc.insert(id, LineDecoder::new());
            return;
        }
        // R2-H05: bind the caller's in-flight gate claim (e.g. the
        // single-attach token) to this stream id — synchronously, before
        // the handler spawns or any StreamDone/teardown can interleave.
        if let Some(claim) = &self.settings.accept_claim {
            claim(id, &target);
        }
        let (data_tx, data_rx) = mpsc::channel(BRIDGE_DATA_QUEUE);
        let state = BridgeState {
            target: target.clone(),
            data_tx: Some(data_tx),
            pending_out: Vec::new(),
            pending_reply: None,
            fin_deferred: false,
        };
        self.bridges.insert(id, state);
        // The open handler only accepts non-rpc targets when a stream
        // handler exists; the guard is belt-and-braces.
        if let Some(handler) = &self.settings.on_stream {
            let handle = StreamHandle::new(
                id,
                target.clone(),
                self.cmd_tx.clone(),
                data_rx,
                self.wake.clone(),
                self.settings.cmd_timeout,
            );
            tokio::spawn(handler(target, handle));
        }
    }

    /// One bridge command from a stream handle.
    fn apply_cmd(&mut self, cmd: BridgeCmd) {
        match cmd {
            BridgeCmd::Write { id, data, reply } => {
                if data.is_empty() {
                    let _ = reply.send(0);
                    return;
                }
                // Queue the whole write and park its reply; the flush pass
                // admits it as mux send credit allows and completes the
                // reply once every byte is emitted as a DATA frame (H-13).
                let _accepted = match self.bridges.get_mut(&id) {
                    Some(bridge) if bridge.pending_reply.is_none() => {
                        let total = data.len();
                        bridge.pending_out.extend(data);
                        bridge.pending_reply = Some((total, reply));
                        true
                    }
                    Some(bridge)
                        if bridge
                            .pending_reply
                            .as_ref()
                            .is_some_and(|(_, parked)| parked.is_closed()) =>
                    {
                        // R2-M07: the parked write timed out
                        // (`cmd_timeout`) and its receiver is gone — those
                        // bytes can never be delivered. Clearing the stale
                        // entry un-bricks the stream: pre-fix every later
                        // write answered the parked-slot refusal `Ok(0)`
                        // (→ `Closed`) even though credit would admit it.
                        bridge.pending_reply = None;
                        bridge.pending_out.clear();
                        let total = data.len();
                        bridge.pending_out.extend(data);
                        bridge.pending_reply = Some((total, reply));
                        true
                    }
                    _ => {
                        // Stream gone, or a second write raced the parked
                        // one (bridges drive the handle sequentially, so
                        // this is a contract violation): answer Ok(0),
                        // which write() maps to Closed for the
                        // still-outstanding remainder.
                        let _ = reply.send(0);
                        false
                    }
                };
                self.flush_bridge(id);
            }
            BridgeCmd::Fin { id } => {
                // Ordering (H-13): FIN must follow every admitted DATA
                // frame; defer while outbound bytes are still pending.
                let deferred = self
                    .bridges
                    .get_mut(&id)
                    .is_some_and(|b| {
                        if b.pending_out.is_empty() {
                            false
                        } else {
                            b.fin_deferred = true;
                            true
                        }
                    });
                if !deferred {
                    self.channel.stream_fin(id);
                }
            }
            BridgeCmd::Reset { id } => self.channel.stream_reset(id),
        }
    }

    fn inc_rpc_open(&self) {
        if let Ok(g) = self.gate.lock() {
            g.rpc_open.fetch_add(1, Ordering::SeqCst);
        } else {
            self.gate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .rpc_open
                .fetch_add(1, Ordering::SeqCst);
        }
    }

    fn dec_rpc_open(&self) {
        if let Ok(g) = self.gate.lock() {
            g.rpc_open.fetch_sub(1, Ordering::SeqCst);
        } else {
            self.gate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .rpc_open
                .fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// R2-M07: a peer restart kills every partial-line stream at once (no
    /// StreamDone events to count down), so the counter is zeroed instead.
    fn reset_rpc_open(&self) {
        match self.gate.lock() {
            Ok(g) => g.rpc_open.store(0, Ordering::SeqCst),
            Err(poisoned) => poisoned.into_inner().rpc_open.store(0, Ordering::SeqCst),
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
