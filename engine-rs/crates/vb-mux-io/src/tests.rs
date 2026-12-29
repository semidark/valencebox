//! Byte-level interop tests: real `vb_mux::MuxChannel` guest-role peers over
//! in-process Unix and TCP listeners, driven through the public
//! [`Transport`] API.

#[cfg(unix)]
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
#[cfg(unix)]
use tokio::net::UnixListener;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{sleep, timeout};

#[cfg(unix)]
use vb_mux::Frame;
use vb_mux::{Event as MuxEvent, MuxChannel, Role};

use crate::address::{Address, Socket};
#[cfg(unix)]
use crate::error::Error;
use crate::transport::{Retry, SessionEnd, Transport, TransportEvent, TransportOptions};

const WAIT: Duration = Duration::from_secs(5);

/// Fast, test-friendly options: injected time advances 1 s every 5 ms of
/// wall clock (a deliberate `tick_step_ms` fast-forward; the production
/// default tracks real time — see `default_tick_step_tracks_real_elapsed`),
/// reconnect budget covers a listener that appears late.
fn fast_opts() -> TransportOptions {
    TransportOptions {
        retry: Retry::new(10, Duration::from_millis(20)),
        tick_interval: Duration::from_millis(5),
        tick_step_ms: Some(1_000),
        cmd_timeout: Duration::from_secs(5),
    }
}

fn accept_all() -> impl FnMut(&str) -> Option<String> + Send + 'static {
    |_| None
}

#[cfg(unix)]
static SOCK_SEQ: AtomicU32 = AtomicU32::new(0);

#[cfg(unix)]
fn temp_sock_path() -> PathBuf {
    let n = SOCK_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("vbmxio-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join(format!("s{n}.sock"));
    let _ = std::fs::remove_file(&path);
    path
}

// -- fake guest peer -------------------------------------------------------

enum GuestCmd {
    #[cfg(unix)]
    Open {
        target: String,
        reply: oneshot::Sender<Option<u32>>,
    },
    #[cfg(unix)]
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
    #[cfg(unix)]
    Fin {
        id: u32,
    },
}

/// Handle to a fake guest: a real `MuxChannel` in guest role pumping bytes
/// over the accepted socket with reader/writer tasks.
struct FakeGuest {
    events: mpsc::Receiver<MuxEvent>,
    cmd_tx: mpsc::Sender<GuestCmd>,
}

impl FakeGuest {
    async fn event(&mut self) -> MuxEvent {
        timeout(WAIT, self.events.recv())
            .await
            .expect("guest event timeout")
            .expect("guest events closed")
    }

    async fn read(&mut self, id: u32, max: usize) -> Vec<u8> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(GuestCmd::Read { id, max, reply: tx })
            .await
            .expect("guest cmd queue");
        rx.await.expect("guest read reply")
    }

    #[cfg(unix)]
    async fn write(&mut self, id: u32, data: &[u8]) -> usize {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(GuestCmd::Write {
                id,
                data: data.to_vec(),
                reply: tx,
            })
            .await
            .expect("guest cmd queue");
        rx.await.expect("guest write reply")
    }

    #[cfg(unix)]
    async fn open(&mut self, target: &str) -> u32 {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(GuestCmd::Open {
                target: target.to_owned(),
                reply: tx,
            })
            .await
            .expect("guest cmd queue");
        rx.await.expect("guest open reply").expect("guest ready")
    }

    #[cfg(unix)]
    async fn fin(&mut self, id: u32) {
        self.cmd_tx
            .send(GuestCmd::Fin { id })
            .await
            .expect("guest cmd queue");
    }
}

async fn guest_flush(
    ch: &mut MuxChannel,
    out_tx: &mpsc::Sender<Vec<u8>>,
    ev_tx: &mpsc::Sender<MuxEvent>,
) -> bool {
    for event in ch.drain_out() {
        match event {
            MuxEvent::Frame(frame) => {
                let mut bytes = Vec::new();
                frame.encode(&mut bytes);
                if out_tx.send(bytes).await.is_err() {
                    return false;
                }
            }
            other => {
                if ev_tx.send(other).await.is_err() {
                    return false;
                }
            }
        }
    }
    true
}

/// One fake-guest connection: a real `MuxChannel` in guest role pumped over
/// the socket with reader/writer tasks. Like the production pump it runs on
/// a dedicated thread (`MuxChannel` is `!Send`, so it cannot be
/// `tokio::spawn`ed on the test runtime).
fn spawn_guest(socket: Socket) -> FakeGuest {
    let (ev_tx, events) = mpsc::channel(64);
    let (cmd_tx, cmd_rx) = mpsc::channel(64);
    std::thread::spawn(move || {
        if let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            runtime.block_on(guest_pump(socket, ev_tx, cmd_rx));
        }
    });
    FakeGuest { events, cmd_tx }
}

async fn guest_pump(
    socket: Socket,
    ev_tx: mpsc::Sender<MuxEvent>,
    mut cmd_rx: mpsc::Receiver<GuestCmd>,
) {
    let (mut rd, mut wr) = tokio::io::split(socket);
    let (in_tx, mut in_rx) = mpsc::channel::<Vec<u8>>(16);
    let (out_tx, mut out_rx) = mpsc::channel::<Vec<u8>>(16);
    tokio::spawn(async move {
        let mut buf = vec![0u8; 8192];
        loop {
            match rd.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if in_tx.send(buf[..n].to_vec()).await.is_err() {
                        break;
                    }
                }
            }
        }
    });
    tokio::spawn(async move {
        while let Some(bytes) = out_rx.recv().await {
            if wr.write_all(&bytes).await.is_err() {
                break;
            }
        }
        let _ = wr.shutdown().await;
    });
    let mut ch = MuxChannel::new(Role::Guest);
    ch.set_open_handler(|_| None);
    // Flush the HELLO the guest channel emits at construction.
    if !guest_flush(&mut ch, &out_tx, &ev_tx).await {
        return;
    }
    loop {
        tokio::select! {
            inbound = in_rx.recv() => {
                let Some(bytes) = inbound else { break };
                ch.feed(&bytes);
                if !guest_flush(&mut ch, &out_tx, &ev_tx).await {
                    break;
                }
            }
            cmd = cmd_rx.recv() => {
                let Some(cmd) = cmd else { break };
                match cmd {
                    #[cfg(unix)]
                    GuestCmd::Open { target, reply } => {
                        let _ = reply.send(ch.open_stream(&target));
                    }
                    #[cfg(unix)]
                    GuestCmd::Write { id, data, reply } => {
                        let _ = reply.send(ch.stream_write(id, &data));
                    }
                    GuestCmd::Read { id, max, reply } => {
                        let _ = reply.send(ch.stream_read(id, max));
                    }
                    #[cfg(unix)]
                    GuestCmd::Fin { id } => ch.stream_fin(id),
                }
                if !guest_flush(&mut ch, &out_tx, &ev_tx).await {
                    break;
                }
            }
        }
    }
}

/// Unix listener that spawns a fake guest per accepted connection; each
/// connection's handle is delivered on the returned receiver (reconnect
/// tests consume one handle per connection).
#[cfg(unix)]
async fn fake_guest_unix(path: &Path) -> mpsc::Receiver<FakeGuest> {
    let listener = UnixListener::bind(path).expect("bind unix listener");
    let (tx, rx) = mpsc::channel(8);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            if tx.send(spawn_guest(Socket::Unix(stream))).await.is_err() {
                break;
            }
        }
    });
    rx
}

async fn fake_guest_tcp() -> (std::net::SocketAddr, mpsc::Receiver<FakeGuest>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind tcp");
    let addr = listener.local_addr().expect("local addr");
    let (tx, rx) = mpsc::channel(8);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            if tx.send(spawn_guest(Socket::Tcp(stream))).await.is_err() {
                break;
            }
        }
    });
    (addr, rx)
}

/// Unix listener whose guest sends HELLO then discards everything (never
/// answers PING): drives the host liveness timeout.
#[cfg(unix)]
async fn silent_guest_unix(path: &Path) {
    let listener = UnixListener::bind(path).expect("bind unix listener");
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let (mut rd, mut wr) = tokio::io::split(stream);
                // Encode the HELLO without holding the !Send channel
                // across an await: the temporary is dropped at the
                // statement end.
                let mut hello = Vec::new();
                for event in MuxChannel::new(Role::Guest).drain_out() {
                    if let MuxEvent::Frame(frame) = event {
                        frame.encode(&mut hello);
                    }
                }
                if wr.write_all(&hello).await.is_err() {
                    return;
                }
                let mut buf = [0u8; 4096];
                loop {
                    match rd.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                }
            });
        }
    });
}

async fn next_event(t: &mut Transport) -> TransportEvent {
    timeout(WAIT, t.events.recv())
        .await
        .expect("transport event timeout")
        .expect("transport events closed")
}

async fn wait_event(t: &mut Transport, want: impl Fn(&TransportEvent) -> bool) -> TransportEvent {
    loop {
        let event = next_event(t).await;
        if want(&event) {
            return event;
        }
    }
}

/// Drain `want` bytes from a host stream, polling until complete.
#[cfg(unix)]
async fn read_exact(t: &mut Transport, id: u32, want: usize) -> Vec<u8> {
    let mut got = Vec::new();
    while got.len() < want {
        let chunk = t.stream_read(id, 64 * 1024).await.expect("stream_read");
        if chunk.is_empty() {
            sleep(Duration::from_millis(5)).await;
        } else {
            got.extend_from_slice(&chunk);
        }
    }
    got
}

async fn guest_read_exact(g: &mut FakeGuest, id: u32, want: usize) -> Vec<u8> {
    let mut got = Vec::new();
    while got.len() < want {
        let chunk = g.read(id, 64 * 1024).await;
        if chunk.is_empty() {
            sleep(Duration::from_millis(5)).await;
        } else {
            got.extend_from_slice(&chunk);
        }
    }
    got
}

// -- tests -----------------------------------------------------------------

#[test]
fn default_tick_step_tracks_real_elapsed() {
    // M-08: the default injected clock must track real time — one real
    // 5000 ms tick advances the channel clock by 5000 ms. The pre-fix
    // default advanced 1000 ms per 5000 ms tick (5x slow: PING every 50 s,
    // PONG timeout 150 s, OPEN timeout 15 min of wall clock).
    let opts = TransportOptions::default();
    assert_eq!(opts.tick_step_ms, None);
    assert_eq!(opts.step_for(Duration::from_millis(5_000)), 5_000);
    assert_eq!(opts.step_for(Duration::from_millis(5_003)), 5_003);
    assert_eq!(opts.step_for(Duration::ZERO), 0);
    // A fixed override fast-forwards regardless of real elapsed time
    // (what `fast_opts` relies on).
    let fast = TransportOptions {
        tick_step_ms: Some(1_000),
        ..TransportOptions::default()
    };
    assert_eq!(fast.step_for(Duration::from_millis(5)), 1_000);
}

#[cfg(unix)]
#[tokio::test]
async fn unix_roundtrip_fifo_fin_and_shutdown() {
    let path = temp_sock_path();
    let mut guests = fake_guest_unix(&path).await;
    let mut t = Transport::connect(Address::unix(&path), fast_opts(), accept_all())
        .await
        .expect("connect");
    let mut g = guests.recv().await.expect("guest accepted");
    wait_event(&mut t, |e| *e == TransportEvent::Ready).await;

    // Host opens a stream; the guest peer sees the incoming OPEN.
    let id = t.open_stream("fwd:22").await.expect("open_stream");
    assert!(matches!(g.event().await, MuxEvent::StreamIncoming { id: gi, ref target }
        if gi == id && target == "fwd:22"));
    assert!(matches!(
        next_event(&mut t).await,
        TransportEvent::Opened { id: oi, ref target } if oi == id && target == "fwd:22"
    ));

    // FIFO host→guest: five distinct chunks arrive byte-identical in order.
    let mut expected = Vec::new();
    for i in 0..5u8 {
        let chunk: Vec<u8> = vec![b'A' + i; 1_000 + usize::from(i)];
        expected.extend_from_slice(&chunk);
        assert_eq!(t.stream_write(id, &chunk).await.expect("write"), chunk.len());
    }
    assert_eq!(guest_read_exact(&mut g, id, expected.len()).await, expected);

    // FIFO guest→host.
    let mut expected = Vec::new();
    for i in 0..3u8 {
        let chunk: Vec<u8> = vec![b'x' + i; 50 + usize::from(i)];
        expected.extend_from_slice(&chunk);
        assert_eq!(g.write(id, &chunk).await, chunk.len());
    }
    assert_eq!(read_exact(&mut t, id, expected.len()).await, expected);

    // FIN exchange releases the stream on both sides without RESET.
    t.stream_fin(id).await.expect("fin");
    g.fin(id).await;
    wait_event(&mut t, |e| *e == TransportEvent::StreamDone { id }).await;

    // Clean shutdown: host flushes, half-closes, and the guest pump sees EOF
    // (drain any queued guest events, e.g. its own StreamDone from the FIN).
    t.shutdown().await.expect("shutdown");
    wait_event(&mut t, |e| {
        matches!(e, TransportEvent::SessionEnd(SessionEnd::Shutdown))
    })
    .await;
    loop {
        match timeout(WAIT, g.events.recv()).await {
            Ok(None) => break,
            Ok(Some(_)) => continue,
            Err(_) => panic!("guest pump never saw EOF"),
        }
    }
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn tcp_roundtrip_matches_unix_shape() {
    let (addr, mut guests) = fake_guest_tcp().await;
    let mut t = Transport::connect(Address::tcp(addr), fast_opts(), accept_all())
        .await
        .expect("tcp connect");
    let mut g = guests.recv().await.expect("guest accepted");
    wait_event(&mut t, |e| *e == TransportEvent::Ready).await;

    let id = t.open_stream("fwd:22").await.expect("open_stream");
    assert!(matches!(g.event().await, MuxEvent::StreamIncoming { id: gi, .. } if gi == id));
    let payload: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
    assert_eq!(t.stream_write(id, &payload).await.expect("write"), payload.len());
    assert_eq!(guest_read_exact(&mut g, id, payload.len()).await, payload);
    t.shutdown().await.expect("shutdown");
    wait_event(&mut t, |e| {
        matches!(e, TransportEvent::SessionEnd(SessionEnd::Shutdown))
    })
    .await;
}

#[cfg(unix)]
#[tokio::test]
async fn incoming_open_accept_and_refuse() {
    let path = temp_sock_path();
    let mut guests = fake_guest_unix(&path).await;
    let mut t = Transport::connect(Address::unix(&path), fast_opts(), |target| {
        if target == "share" {
            None
        } else {
            Some("nope".to_owned())
        }
    })
    .await
    .expect("connect");
    let mut g = guests.recv().await.expect("guest accepted");
    wait_event(&mut t, |e| *e == TransportEvent::Ready).await;

    let id = g.open("share").await;
    assert!(matches!(next_event(&mut t).await, TransportEvent::StreamIncoming { id: ti, ref target }
        if ti == id && target == "share"));
    assert!(matches!(g.event().await, MuxEvent::Opened { id: gi, .. } if gi == id));

    let bad = g.open("bogus").await;
    assert!(matches!(g.event().await, MuxEvent::Refused { id: ri, ref reason }
        if ri == bad && reason == "nope"));
    t.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_file(&path);
}

#[cfg(unix)]
#[tokio::test]
async fn reconnects_after_peer_drop() {
    let path = temp_sock_path();
    let mut guests = fake_guest_unix(&path).await;
    let mut t = Transport::connect(Address::unix(&path), fast_opts(), accept_all())
        .await
        .expect("connect");
    let g1 = guests.recv().await.expect("guest accepted");
    wait_event(&mut t, |e| *e == TransportEvent::Ready).await;

    // Peer drops the connection: session end, then reconnect at least once.
    drop(g1);
    wait_event(&mut t, |e| {
        matches!(e, TransportEvent::SessionEnd(SessionEnd::PeerClosed))
    })
    .await;
    let mut g2 = guests.recv().await.expect("second connection accepted");
    // The channel survived the socket drop; the fresh HELLO means restart.
    wait_event(&mut t, |e| *e == TransportEvent::PeerRestarted).await;
    wait_event(&mut t, |e| *e == TransportEvent::Ready).await;

    // The reconnected tunnel is fully usable again.
    let id = t.open_stream("fwd:22").await.expect("open after reconnect");
    assert!(matches!(g2.event().await, MuxEvent::StreamIncoming { id: gi, .. } if gi == id));
    let payload = vec![0x5Au8; 2048];
    assert_eq!(t.stream_write(id, &payload).await.expect("write"), payload.len());
    assert_eq!(guest_read_exact(&mut g2, id, payload.len()).await, payload);
    t.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_file(&path);
}

#[cfg(unix)]
#[tokio::test]
async fn liveness_ticks_drive_ping_and_timeout() {
    let path = temp_sock_path();
    silent_guest_unix(&path).await;
    // Injected time: 1 s per 5 ms of wall clock → the 30 s PONG timeout
    // fires in well under a second of real time.
    let mut t = Transport::connect(Address::unix(&path), fast_opts(), accept_all())
        .await
        .expect("connect");
    wait_event(&mut t, |e| *e == TransportEvent::Ready).await;
    // The silent peer never answers PONG: liveness timeout kills the channel,
    // the socket drops, and a fresh channel becomes Ready on reconnect.
    wait_event(&mut t, |e| *e == TransportEvent::LivenessTimeout).await;
    wait_event(&mut t, |e| {
        matches!(e, TransportEvent::SessionEnd(SessionEnd::ChannelDied(_)))
    })
    .await;
    wait_event(&mut t, |e| *e == TransportEvent::Ready).await;
    t.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_file(&path);
}

#[cfg(unix)]
#[tokio::test]
async fn connect_budget_and_not_ready_commands() {
    let path = temp_sock_path();
    // No listener, no retries: typed Connect error naming the address.
    let err = Transport::connect(
        Address::unix(&path),
        TransportOptions {
            retry: Retry::none(),
            ..TransportOptions::default()
        },
        accept_all(),
    )
    .await
    .expect_err("connect must fail");
    assert!(matches!(&err, Error::Connect { address, .. } if address.contains("unix:")));
    assert!(std::error::Error::source(&err).is_some());

    // Listener appears after 60 ms; the retry budget bridges the gap.
    let late = path.clone();
    tokio::spawn(async move {
        sleep(Duration::from_millis(60)).await;
        let listener = UnixListener::bind(late).expect("late bind");
        let _accepted = listener.accept().await;
        // Peer never sends HELLO: the host stays not-ready.
        sleep(Duration::from_secs(30)).await;
    });
    let t = Transport::connect(Address::unix(&path), fast_opts(), accept_all())
        .await
        .expect("retry should connect");
    assert!(matches!(t.open_stream("x").await, Err(Error::NotReady)));
    t.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_file(&path);
}

#[cfg(unix)]
#[tokio::test]
async fn frame_codec_is_the_only_framer() {
    // The adapter never invents framing: a raw HELLO written by a plain
    // socket peer (no MuxChannel) drives the host channel to Ready, proving
    // all framing/state lives in vb-mux.
    let path = temp_sock_path();
    let listener = UnixListener::bind(&path).expect("bind");
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        let (_rd, mut wr) = tokio::io::split(stream);
        let hello = Frame::new(1, 0, b"1".to_vec()).to_bytes();
        let _ = wr.write_all(&hello).await;
        sleep(Duration::from_secs(30)).await;
    });
    let mut t = Transport::connect(Address::unix(&path), fast_opts(), accept_all())
        .await
        .expect("connect");
    wait_event(&mut t, |e| *e == TransportEvent::Ready).await;
    t.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_file(&path);
}
