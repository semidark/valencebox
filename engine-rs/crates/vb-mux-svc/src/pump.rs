//! The pump task: owns the `MuxChannel` + transport socket and moves bytes
//! between them and the per-stream queues.
//!
//! One loop iteration is: flush every live stream's bounded queues (inbound
//! drain from the channel buffer, outbound write under send credit), write
//! all emitted frames, then wait for transport bytes / a liveness tick / a
//! handler queue event. All queues are bounded (RS-05): a stalled consumer
//! holds mux credit instead of growing memory, and a dead or panicking
//! handler only ever kills its own stream (isolation).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, Notify};
use vb_egress_io::ProxyServer;
use vb_mux::{Event, MuxChannel, PING_INTERVAL_MS};

use crate::bridge::{classify, Core, Route};
use crate::error::Error;
use crate::muxstream::{Inbound, MuxStream, OutQueue};

/// Chunk size for draining the channel receive buffer (mux DATA practice).
const CHUNK: usize = 64 * 1024;
/// Queue depth for inbound deliveries per stream (bounded, RS-05).
const QUEUE_SLOTS: usize = 4;
/// Cap on outbound bytes waiting for send credit before the handler queue
/// stops being drained (backpressure to the handler).
const MAX_PENDING: usize = 4 * CHUNK;

/// Pump-side state of one routed stream.
struct StreamState {
    /// Pump -> handler; taken once a terminal marker (Eof/Reset) was queued.
    inbound: Option<mpsc::Sender<Inbound>>,
    /// Handler -> pump (bounded shared queue; FIN/closed flags live here).
    out: Arc<OutQueue>,
    /// Outbound bytes waiting for mux send credit.
    pending: Vec<u8>,
    fin_sent: bool,
    terminal_sent: bool,
}

pub(crate) async fn run<S>(
    channel: &mut MuxChannel,
    io: S,
    core: &Arc<Core>,
    wake: &Arc<Notify>,
) -> Result<(), Error>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (mut rd, mut wr) = tokio::io::split(io);
    let mut streams: HashMap<u32, StreamState> = HashMap::new();
    let mut buf = vec![0u8; CHUNK];
    let started = tokio::time::Instant::now();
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
                }
                Event::LivenessTimeout => quit = Some(Error::LivenessTimeout),
                Event::ProtocolError(msg) => quit = Some(Error::Protocol(msg)),
                // Opened/Refused (host-side opens), Ready and PeerRestarted
                // need no action here: a restart empties the registry, and
                // flush_streams then tears every orphaned stream down.
                _ => {}
            }
        }
        if !out.is_empty() {
            if let Err(e) = wr.write_all(&out).await {
                teardown(&mut streams);
                return Err(Error::Io(e));
            }
            wr.flush().await?;
        }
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
            _ = ticker.tick() => {
                let now = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                channel.tick(now);
            }
            _ = notified => {}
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
/// injected, the client end pumps the mux bytes. The blocking loopback
/// pair setup is microsecond-cheap (same process, no dial out); it is kept
/// inline rather than on `spawn_blocking`.
async fn inject_transparent(mut stream: MuxStream, proxy: &ProxyServer, target: &str) {
    let Ok(listener) = std::net::TcpListener::bind("127.0.0.1:0") else {
        return;
    };
    let Ok(addr) = listener.local_addr() else { return };
    let Ok(client) = std::net::TcpStream::connect(addr) else {
        return;
    };
    let Ok((server, _)) = listener.accept() else { return };
    if proxy.inject_transparent(server, target).is_err() {
        // Stopping or bad target: drop -> RESET toward the guest.
        return;
    }
    if client.set_nonblocking(true).is_err() {
        return;
    }
    let Ok(mut tcp) = TcpStream::from_std(client) else {
        return;
    };
    let _ = tokio::io::copy_bidirectional(&mut stream, &mut tcp).await;
}

/// Move bytes for every live stream. Called once per loop iteration; all
/// queue operations are `try_*` so one stream can never stall the others.
fn flush_streams(channel: &mut MuxChannel, streams: &mut HashMap<u32, StreamState>) {
    let ids: Vec<u32> = streams.keys().copied().collect();
    for id in ids {
        // Gone from the registry (StreamDone raced, peer restart, reset):
        // tear the handler down; dropping the queues yields EOF/BrokenPipe.
        if channel.registry().get(id).is_none() {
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
                let (fin, reset, drained) = channel.registry().get(id).map_or(
                    (true, true, true),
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
            if st.out.is_fin() && st.pending.is_empty() {
                channel.stream_fin(id);
                st.fin_sent = true;
            } else if st.out.is_closed() && !st.out.is_fin() {
                // Handler died mid-stream: abort toward the guest. The
                // resulting StreamDone event removes the state below.
                channel.stream_reset(id);
                st.fin_sent = true;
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
