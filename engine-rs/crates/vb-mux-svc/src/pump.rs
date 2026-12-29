//! The pump task: owns the `MuxChannel` + transport socket and moves bytes
//! between them and the per-stream queues.
//!
//! One loop iteration is: flush every live stream's bounded queues (inbound
//! drain from the channel buffer, outbound write under send credit), then
//! wait for transport bytes / transport write capacity / a liveness tick / a
//! handler queue event. The transport write is a `select!` branch, never an
//! inline `write_all` (H-15): a full guest-side buffer backs the frames up in
//! `pending_out` but can never stall `rd.read` or the liveness ticker, so
//! full-duplex traffic cannot deadlock the tunnel. The data-path queues are
//! bounded (RS-05): a stalled
//! consumer holds mux credit instead of growing memory, and a dead or
//! panicking handler only ever kills its own stream (isolation). The
//! control-plane command path (`Cmd`, fed by `MuxBridge::open`) is the one
//! intentional exception: it stays unbounded because opens are low-rate
//! control traffic; the client side is being bounded there as a follow-up
//! (review W3 F3). Do not read "bounded queues" as covering this path.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, Notify};
use vb_egress_io::ProxyServer;
use vb_mux::{Event, MuxChannel, PING_INTERVAL_MS};

use crate::bridge::{classify, Core, Route};
use crate::error::Error;
use crate::muxstream::{Inbound, MuxStream, OutQueue};

/// Command from [`crate::MuxBridge::open`] to the serving pump.
pub(crate) enum Cmd {
    /// Open a host→guest stream; the reply carries the confirmed stream.
    Open {
        target: String,
        reply: oneshot::Sender<Result<MuxStream, Error>>,
    },
}

/// A host-initiated open awaiting OPEN_OK/OPEN_FAIL from the guest. The
/// stream plumbing is built at open time (so inbound data queues
/// immediately); the caller receives the handle only on confirmation.
struct PendingOpen {
    reply: Option<oneshot::Sender<Result<MuxStream, Error>>>,
    stream: Option<MuxStream>,
}

/// Chunk size for draining the channel receive buffer (mux DATA practice).
const CHUNK: usize = 64 * 1024;
/// Queue depth for inbound deliveries per stream (bounded, RS-05).
const QUEUE_SLOTS: usize = 4;
/// Cap on outbound bytes waiting for send credit before the handler queue
/// stops being drained (backpressure to the handler).
const MAX_PENDING: usize = 4 * CHUNK;
/// How long the transparent-injection seam waits for its own loopback
/// connection (H-16). The connect is same-process loopback, so anything
/// slower than this is a wedged stack, not a slow peer.
const SEAM_ACCEPT_TIMEOUT: Duration = Duration::from_secs(5);

/// Pump-side state of one routed stream.
struct StreamState {
    /// Pump -> handler; taken once a terminal marker (Eof/Reset) was queued.
    inbound: Option<mpsc::Sender<Inbound>>,
    /// Handler -> pump (bounded shared queue; FIN/closed flags live here).
    out: Arc<OutQueue>,
    /// Outbound bytes waiting for mux send credit.
    pending: Vec<u8>,
    fin_sent: bool,
    /// A RESET was observed or issued for this stream (latched: the registry
    /// forgets the stream the moment it releases, clean or not — C-06).
    reset: bool,
    terminal_sent: bool,
}

pub(crate) async fn run<S>(
    channel: &mut MuxChannel,
    io: S,
    core: &Arc<Core>,
    wake: &Arc<Notify>,
    cmd_rx: &mut mpsc::UnboundedReceiver<Cmd>,
) -> Result<(), Error>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (mut rd, mut wr) = tokio::io::split(io);
    let mut streams: HashMap<u32, StreamState> = HashMap::new();
    let mut pending_opens: HashMap<u32, PendingOpen> = HashMap::new();
    let mut buf = vec![0u8; CHUNK];
    // H-15: frames emitted by the channel but not yet accepted by the
    // transport. The write is a `select!` branch (never an inline
    // `write_all`), so a full guest-side buffer backs bytes up here while
    // `rd.read` and the liveness ticker keep running: full-duplex traffic
    // cannot deadlock the tunnel.
    let mut pending_out: Vec<u8> = Vec::new();
    let started = tokio::time::Instant::now();
    // A channel handed over already ready (HELLO observed pre-serve) still
    // owes the worker its ready notification.
    if channel.ready() {
        fire_ready(core);
    }
    // The adapter drives liveness ticks at the ping interval (vb-mux has no
    // internal clock): PINGs go out, and a dead peer trips the PONG timeout.
    let mut ticker = tokio::time::interval(Duration::from_millis(PING_INTERVAL_MS));
    loop {
        // Register the wake BEFORE doing work so no handler notification is
        // lost between flush and wait.
        let notified = wake.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        flush_streams(channel, &mut streams);

        let mut out = Vec::new();
        let mut quit: Option<Error> = None;
        for event in channel.drain_out() {
            match event {
                Event::Frame(frame) => frame.encode(&mut out),
                Event::StreamIncoming { id, target } => {
                    route_incoming(core, wake, id, &target, &mut streams);
                }
                Event::StreamDone { id } => {
                    // The handler sees EOF (inbound dropped) / BrokenPipe
                    // (outbound closed).
                    release_stream(&mut streams, id);
                    fail_pending(&mut pending_opens, id, Error::Closed);
                }
                Event::Opened { id, .. } => {
                    if let Some(pending) = pending_opens.remove(&id) {
                        let PendingOpen { reply, stream } = pending;
                        if let (Some(reply), Some(stream)) = (reply, stream) {
                            let _ = reply.send(Ok(stream));
                        }
                    }
                }
                Event::Refused { id, reason } => {
                    fail_pending(&mut pending_opens, id, Error::Refused(reason));
                }
                Event::Ready => fire_ready(core),
                Event::LivenessTimeout => quit = Some(Error::LivenessTimeout),
                Event::ProtocolError(msg) => quit = Some(Error::Protocol(msg)),
                // PeerRestarted needs no action here: a restart empties the
                // registry, and flush_streams then tears every orphaned
                // stream down.
                _ => {}
            }
        }
        pending_out.extend_from_slice(&out);
        if let Some(err) = quit {
            teardown(&mut streams);
            return Err(err);
        }

        tokio::select! {
            r = rd.read(&mut buf) => match r {
                Ok(0) => {
                    // Transport closed: the tunnel died with the guest.
                    teardown(&mut streams);
                    return Ok(());
                }
                Ok(n) => channel.feed(&buf[..n]),
                Err(e) => {
                    teardown(&mut streams);
                    return Err(Error::Io(e));
                }
            },
            // H-15: transport write as a select branch, never an inline
            // `write_all`. While the socket is full this branch stays
            // pending and the pump keeps reading the guest and driving
            // liveness, so a peer blocked in write can always be served
            // and drained: full-duplex traffic cannot deadlock the tunnel.
            r = wr.write(&pending_out), if !pending_out.is_empty() => match r {
                Ok(0) => {
                    teardown(&mut streams);
                    return Err(Error::Io(std::io::Error::from(
                        std::io::ErrorKind::WriteZero,
                    )));
                }
                Ok(n) => {
                    pending_out.drain(..n);
                    if pending_out.is_empty() {
                        wr.flush().await?;
                    }
                }
                Err(e) => {
                    teardown(&mut streams);
                    return Err(Error::Io(e));
                }
            },
            _ = ticker.tick() => {
                let now = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                channel.tick(now);
            },
            _ = notified => {}
            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(Cmd::Open { target, reply }) => {
                        open_host_stream(channel, core, wake, target, reply, &mut streams, &mut pending_opens);
                    }
                    // The bridge handle dropped its sender: serve is gone.
                    None => {}
                }
            }
        }
    }
}

/// Spawn the handler for one accepted guest stream. The open handler already
/// accepted the same classification, so a `Err` here is unreachable; if it
/// ever happens the stream is simply dropped (RESET via handler absence).
fn route_incoming(
    core: &Arc<Core>,
    wake: &Arc<Notify>,
    id: u32,
    target: &str,
    streams: &mut HashMap<u32, StreamState>,
) {
    let Ok(route) = classify(core, target) else {
        return;
    };
    let (itx, irx) = mpsc::channel(QUEUE_SLOTS);
    let out = OutQueue::new(Arc::clone(wake));
    streams.insert(
        id,
        StreamState {
            inbound: Some(itx),
            out: Arc::clone(&out),
            pending: Vec::new(),
            fin_sent: false,
            reset: false,
            terminal_sent: false,
        },
    );
    let stream = MuxStream::new(id, irx, Arc::clone(&out), Arc::clone(wake));
    match route {
        Route::Shutdown => {
            // The guest powers off; no data flows (oracle: accept + drop).
            // Request a graceful FIN, then release the stream.
            if let Some(notify) = &core.on_shutdown {
                notify();
            }
            out.request_fin();
            drop(stream);
        }
        Route::Proxy => {
            let Some(proxy) = core.proxy.clone() else { return };
            let addr = proxy.local_addr();
            tokio::spawn(async move {
                pump_to_tcp(stream, addr).await;
            });
        }
        Route::Transparent => {
            let Some(proxy) = core.proxy.clone() else { return };
            let target = target.to_owned();
            tokio::spawn(async move {
                inject_transparent(stream, &proxy, &target).await;
            });
        }
        Route::Share => {
            let Some(addr) = core.share_addr else { return };
            tokio::spawn(async move {
                pump_to_tcp(stream, addr).await;
            });
        }
        Route::Fwd(handler) => {
            tokio::spawn(handler(stream));
        }
    }
}

/// Fire the HELLO-observed notification (idempotent "ready" signal for the
/// worker's boot wait).
fn fire_ready(core: &Arc<Core>) {
    if let Some(notify) = &core.on_ready {
        notify();
    }
}

/// Fail a pending host-open (refusal, stream death, channel end). Dropping
/// an unreplied sender also reads as `Closed` on the receiver side.
fn fail_pending(pending: &mut HashMap<u32, PendingOpen>, id: u32, err: Error) {
    if let Some(p) = pending.remove(&id) {
        if let Some(reply) = p.reply {
            let _ = reply.send(Err(err));
        }
    }
}

/// Handle a host-initiated OPEN: build the stream plumbing immediately (so
/// early inbound data queues), ask the channel, and park the handle until
/// the guest confirms.
fn open_host_stream(
    channel: &mut MuxChannel,
    _core: &Arc<Core>,
    wake: &Arc<Notify>,
    target: String,
    reply: oneshot::Sender<Result<MuxStream, Error>>,
    streams: &mut HashMap<u32, StreamState>,
    pending: &mut HashMap<u32, PendingOpen>,
) {
    if !channel.ready() {
        let _ = reply.send(Err(Error::NotReady));
        return;
    }
    let Some(id) = channel.open_stream(&target) else {
        let _ = reply.send(Err(Error::Closed));
        return;
    };
    let (itx, irx) = mpsc::channel(QUEUE_SLOTS);
    let out = OutQueue::new(Arc::clone(wake));
    streams.insert(
        id,
        StreamState {
            inbound: Some(itx),
            out: Arc::clone(&out),
            pending: Vec::new(),
            fin_sent: false,
            reset: false,
            terminal_sent: false,
        },
    );
    let stream = MuxStream::new(id, irx, Arc::clone(&out), Arc::clone(wake));
    pending.insert(
        id,
        PendingOpen {
            reply: Some(reply),
            stream: Some(stream),
        },
    );
}

/// Explicit-proxy / share bridge: connect the service's loopback listener
/// and relay both directions until either side ends. `copy_bidirectional`
/// half-closes each side (FIN on the mux stream) when the peer hits EOF.
async fn pump_to_tcp(mut stream: MuxStream, addr: SocketAddr) {
    if let Ok(mut tcp) = TcpStream::connect(addr).await {
        let _ = tokio::io::copy_bidirectional(&mut stream, &mut tcp).await;
    }
}

/// `tproxy:<host>:<port>` injection.
///
/// Gap seam: `ProxyServer::inject_transparent` takes a `std::net::TcpStream`
/// (vb-egress-io has no abstract-duplex injection entry), so the mux stream
/// is bridged through an ephemeral loopback socket pair: the server end is
/// injected, the client end pumps the mux bytes. The whole seam is async
/// (H-16): nothing here blocks the single-threaded mux runtime, and the
/// accepted peer is verified to be our own client end before the VM's
/// transparent egress stream (potentially carrying MITM-injected secrets)
/// reaches the proxy — a foreign local process racing the ephemeral port is
/// dropped, never adopted.
///
/// P15 handoff: when vb-egress-io grows an abstract-duplex injection entry
/// (`tokio::io::duplex`-shaped), this loopback pair disappears entirely; the
/// worker wiring in `vb-workerd/src/assembly.rs` needs no change (the seam
/// is private to this crate).
async fn inject_transparent(mut stream: MuxStream, proxy: &ProxyServer, target: &str) {
    let Ok(listener) = TcpListener::bind("127.0.0.1:0").await else {
        return;
    };
    let Ok(addr) = listener.local_addr() else { return };
    let Ok(mut client) = TcpStream::connect(addr).await else {
        return;
    };
    let Ok(expected) = client.local_addr() else { return };
    let Some(server) = verified_accept(&listener, expected, SEAM_ACCEPT_TIMEOUT).await else {
        return;
    };
    // Close the seam's listener immediately: it has served its one connection,
    // and keeping it alive for the stream's lifetime leaves an anonymous
    // loopback listener that still completes the TCP handshake but has no
    // acceptor — anything that dials it (a curious operator, a port scanner)
    // hangs forever with zero bytes and looks exactly like a wedged proxy.
    drop(listener);
    // The proxy adopts a std socket (it switches it to non-blocking on its
    // own thread); the client end stays async for the mux pump.
    let Ok(std_server) = server.into_std() else {
        return;
    };
    if proxy.inject_transparent(std_server, target).is_err() {
        // Stopping or bad target: drop -> RESET toward the guest.
        return;
    }
    let _ = tokio::io::copy_bidirectional(&mut stream, &mut client).await;
}

/// Accept exactly the connection from `expected` on `listener` (H-16).
/// Any other local process that raced the ephemeral port is dropped (its
/// dialer sees EOF) and the wait continues until `timeout` expires; `None`
/// means the seam never saw its own client end.
async fn verified_accept(
    listener: &TcpListener,
    expected: SocketAddr,
    timeout: Duration,
) -> Option<TcpStream> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return None;
        }
        match tokio::time::timeout(remaining, listener.accept()).await {
            Ok(Ok((sock, peer))) => {
                if peer == expected {
                    return Some(sock);
                }
                // Foreign connection on the seam port: reject it and keep
                // waiting for our own client end.
            }
            Ok(Err(_)) | Err(_) => return None,
        }
    }
}

/// Move bytes for every live stream. Called once per loop iteration; all
/// queue operations are `try_*` so one stream can never stall the others.
fn flush_streams(channel: &mut MuxChannel, streams: &mut HashMap<u32, StreamState>) {
    let ids: Vec<u32> = streams.keys().copied().collect();
    for id in ids {
        // Gone from the registry (StreamDone raced, peer restart, reset):
        // tear the handler down; dropping the queues yields EOF/BrokenPipe.
        if channel.registry().get(id).is_none() {
            // R2-M04 (C-06): the read branch already evicted the stream —
            // a peer RESET, a credit-cap teardown or a clean FIN-FIN
            // release — so the in-registry terminal decision below can no
            // longer answer "was this a reset?". Deliver the marker from
            // the latched state using the same heuristic as that branch: a
            // stream the pump had gracefully finished both ways is EOF,
            // anything else (peer RESET, teardown) is a Reset. Without
            // this, every eviction read as a clean EOF — peer resets were
            // invisible to the handler.
            if let Some(st) = streams.get_mut(&id) {
                if !st.terminal_sent {
                    let marker = if st.reset || !st.fin_sent {
                        Inbound::Reset
                    } else {
                        Inbound::Eof
                    };
                    if let Some(tx) = st.inbound.as_ref() {
                        if tx.try_send(marker).is_ok() {
                            st.terminal_sent = true;
                        }
                    }
                }
            }
            release_stream(streams, id);
            continue;
        }
        let Some(st) = streams.get_mut(&id) else { continue };

        // ---- inbound: channel receive buffer -> handler queue ----
        if let Some(tx) = st.inbound.as_ref() {
            while !tx.is_closed() && tx.capacity() > 0 {
                let buffered = channel.registry().get(id).map_or(0, |s| s.buffered());
                if buffered == 0 {
                    break;
                }
                // Draining emits CREDIT frames (into drain_out below); a
                // full queue holds the drain, which holds guest credit.
                let chunk = channel.stream_read(id, buffered.min(CHUNK));
                if chunk.is_empty() || tx.try_send(Inbound::Data(chunk)).is_err() {
                    break;
                }
            }
            if !st.terminal_sent {
                // Latch reset state while the stream is still in the
                // registry: a clean release (C-06) removes it the moment
                // the drain above delivers the final bytes, and a peer
                // RESET removes it between flushes — afterwards the
                // registry can no longer answer "was this a reset?".
                if let Some(s) = channel.registry().get(id) {
                    st.reset |= s.is_reset();
                }
                let (fin, reset, drained) = channel.registry().get(id).map_or(
                    // Gone from the registry. A clean release requires both
                    // FINs and a fully drained buffer, and the pump only
                    // ever sends a graceful FIN, so a vanished stream the
                    // pump had half-closed is a clean close (Eof); one that
                    // vanished without the pump's FIN was reset (peer
                    // RESET, credit-cap teardown).
                    (st.fin_sent, st.reset || !st.fin_sent, true),
                    |s| (s.fin_received(), s.is_reset(), s.buffered() == 0),
                );
                let terminal = match (reset, fin && drained) {
                    (true, _) => Some(Inbound::Reset),
                    (false, true) => Some(Inbound::Eof),
                    (false, false) => None,
                };
                if let Some(marker) = terminal {
                    if tx.try_send(marker).is_ok() {
                        st.terminal_sent = true;
                        st.inbound = None;
                    }
                }
            }
        }

        // ---- outbound: handler queue -> pending -> DATA (credit-bounded) ----
        while st.pending.len() < MAX_PENDING {
            match st.out.try_pop() {
                Some(chunk) => st.pending.extend_from_slice(&chunk),
                None => break,
            }
        }
        if !st.pending.is_empty() {
            let written = channel.stream_write(id, &st.pending);
            st.pending.drain(..written);
        }
        if !st.fin_sent {
            // FIN only after BOTH the credit window (`pending`) and the
            // handler queue are fully drained: `pending` empties transiently
            // while `out` still holds bytes, and a premature FIN would make
            // `stream_write` refuse the remainder (stranded data).
            if st.out.is_fin() && st.pending.is_empty() && st.out.is_empty() {
                channel.stream_fin(id);
                st.fin_sent = true;
            } else if st.out.is_closed() && !st.out.is_fin() {
                // Handler died mid-stream: abort toward the guest. The
                // resulting StreamDone event removes the state below.
                channel.stream_reset(id);
                st.fin_sent = true;
                st.reset = true;
            }
        }
    }
}

/// Remove one stream's pump state: the handler's reads hit EOF (inbound
/// sender dropped) and its writes hit BrokenPipe (outbound marked closed).
fn release_stream(streams: &mut HashMap<u32, StreamState>, id: u32) {
    if let Some(st) = streams.remove(&id) {
        st.out.mark_closed();
    }
}

/// Channel death: every handler loses its stream (EOF/BrokenPipe), nothing
/// else survives (isolation).
fn teardown(streams: &mut HashMap<u32, StreamState>) {
    for st in streams.values() {
        st.out.mark_closed();
    }
    streams.clear();
}

#[cfg(test)]
mod tests {
    use super::*;
    use vb_mux::{Frame, FrameType, Role};

    /// R2-M04 (C-06 regression): a peer RESET arrives in the read branch —
    /// the channel marks the stream reset, evicts it from the registry and
    /// queues `StreamDone`. The NEXT `flush_streams` therefore finds the
    /// registry gone before its in-registry terminal-marker logic can run,
    /// and the old code released the state dropping the inbound queue: the
    /// handler's reader saw a clean EOF at a peer RESET. The release must
    /// deliver `Inbound::Reset` first.
    #[tokio::test]
    async fn peer_reset_between_flushes_delivers_reset_not_clean_eof() {
        let mut channel = MuxChannel::new(Role::Guest);
        let id = channel.open_stream("egress").expect("guest channel is ready");
        let (tx, mut rx) = mpsc::channel::<Inbound>(QUEUE_SLOTS);
        let mut streams = HashMap::new();
        streams.insert(
            id,
            StreamState {
                inbound: Some(tx),
                out: OutQueue::new(Arc::new(Notify::new())),
                pending: Vec::new(),
                // The pump had not gracefully finished this stream.
                fin_sent: false,
                reset: false,
                terminal_sent: false,
            },
        );

        // The peer's RESET frame, as processed by the read branch
        // (`channel.feed`): the stream is evicted from the registry here.
        let mut frame_bytes = Vec::new();
        Frame::control(FrameType::Reset.value(), id).encode(&mut frame_bytes);
        channel.feed(&frame_bytes);
        assert!(
            channel.registry().get(id).is_none(),
            "peer reset must evict the stream from the registry"
        );

        flush_streams(&mut channel, &mut streams);

        assert!(
            !streams.contains_key(&id),
            "flush must release the evicted stream"
        );
        match rx.try_recv() {
            Ok(Inbound::Reset) => {}
            Ok(other) => {
                panic!("expected Inbound::Reset before release, got {other:?}")
            }
            Err(e) => panic!(
                "state dropped without an Inbound::Reset ({e}) — peer resets read as clean EOF"
            ),
        }
    }

    #[tokio::test]
    async fn verified_accept_adopts_the_own_client_connection() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut client = TcpStream::connect(addr).await.unwrap();
        let expected = client.local_addr().unwrap();
        let mut server = verified_accept(&listener, expected, Duration::from_secs(2))
            .await
            .expect("own connection adopted");
        // The adopted pair is the real duplex: bytes flow both ways.
        client.write_all(b"ping").await.unwrap();
        let mut buf = [0u8; 4];
        server.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"ping");
        server.write_all(b"pong").await.unwrap();
        client.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"pong");
    }

    #[tokio::test]
    async fn verified_accept_rejects_a_foreign_peer_and_times_out() {
        // H-16 hijack shape: some other local process dials the ephemeral
        // seam port before (or instead of) the pump's own client end. It
        // must be rejected — the seam only ever adopts `expected`.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hijack = TcpStream::connect(addr).await.unwrap();
        let expected: SocketAddr = "127.0.0.1:1".parse().unwrap(); // never dials in
        let started = tokio::time::Instant::now();
        let got = verified_accept(&listener, expected, Duration::from_millis(150)).await;
        assert!(got.is_none(), "foreign connection must not be adopted");
        assert!(started.elapsed() >= Duration::from_millis(140));
        // The rejected hijacker sees EOF, not the VM's egress stream.
        let mut buf = [0u8; 1];
        let mut hijack = hijack;
        assert_eq!(hijack.read(&mut buf).await.unwrap(), 0);
    }
}
