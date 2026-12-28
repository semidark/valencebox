//! Integration tests: an in-process fake guest peer speaking real mux
//! frames over a Unix socket (pattern from vb-mux-io's tests), driving the
//! bridge end-to-end into real vb-egress-io / vb-share-http servers and
//! fake upstreams.

#![cfg(unix)]

use std::collections::VecDeque;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UnixListener, UnixStream};
use vb_egress_io::{EgressPolicy, EgressPolicyConfig, ProxyConfig, ProxyServer};
use vb_mux::{Frame, FrameDecoder, FrameType, MuxChannel, Role};
use vb_mux_svc::{MuxBridge, MuxStream};
use vb_share_http::fwcfg::load_share_config;
use vb_share_http::ShareHttp;

const TEST_TIMEOUT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(10);
const SHARE_TOKEN: &str = "0123456789abcdef0123456789abcdef";

static SOCK_SEQ: AtomicU32 = AtomicU32::new(0);

fn temp_sock_path() -> PathBuf {
    let n = SOCK_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("vbmxsvc-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join(format!("s{n}.sock"));
    let _ = std::fs::remove_file(&path);
    path
}

// -- fake guest peer -------------------------------------------------------

/// Speaks the real mux wire protocol (vb-mux frames) as the guest role:
/// HELLO on start, even stream ids, raw frame I/O.
struct Guest {
    io: UnixStream,
    decoder: FrameDecoder,
    queue: VecDeque<Frame>,
    next_id: u32,
    /// Cross-stream tolerance: wire order across streams is arbitrary, so
    /// helpers park data/FINs that belong to other streams here.
    side: std::collections::HashMap<u32, Vec<u8>>,
    fins: std::collections::HashSet<u32>,
    /// Bytes of DATA consumed per stream since the last CREDIT grant: the
    /// real daemon returns credit as its consumer drains, and a peer with a
    /// full send window stalls without it (needed for > window transfers).
    credit: std::collections::HashMap<u32, usize>,
}

impl Guest {
    async fn connect(path: &Path) -> Guest {
        let io = UnixStream::connect(path).await.expect("guest connect");
        let mut g = Guest {
            io,
            decoder: FrameDecoder::new(),
            queue: VecDeque::new(),
            next_id: 2,
            side: std::collections::HashMap::new(),
            fins: std::collections::HashSet::new(),
            credit: std::collections::HashMap::new(),
        };
        g.send(Frame::new(FrameType::Hello.value(), 0, b"1".to_vec()))
            .await;
        g
    }

    async fn send(&mut self, frame: Frame) {
        self.io.write_all(&frame.to_bytes()).await.expect("guest write");
    }

    /// Next meaningful frame (CREDIT/PONG are consumed silently).
    async fn frame(&mut self) -> Frame {
        let mut tmp = [0u8; 65536];
        loop {
            if let Some(frame) = self.queue.pop_front() {
                return frame;
            }
            let n = self.io.read(&mut tmp).await.expect("guest read");
            assert!(n > 0, "host closed the tunnel");
            let frames = self.decoder.push(&tmp[..n]).expect("guest decode");
            self.queue.extend(frames.into_iter().filter(|f| {
                f.frame_type != FrameType::Credit.value() && f.frame_type != FrameType::Pong.value()
            }));
        }
    }

    async fn open(&mut self, target: &str) -> u32 {
        let id = self.next_id;
        self.next_id += 2;
        self.send(Frame::new(
            FrameType::Open.value(),
            id,
            target.as_bytes().to_vec(),
        ))
        .await;
        id
    }

    async fn expect_open_ok(&mut self, id: u32) {
        loop {
            let f = self.frame().await;
            if f.frame_type == FrameType::OpenFail.value() && f.stream_id == id {
                panic!(
                    "open refused: {}",
                    String::from_utf8_lossy(&f.payload)
                );
            }
            if f.frame_type == FrameType::OpenOk.value() && f.stream_id == id {
                return;
            }
        }
    }

    async fn expect_open_fail(&mut self, id: u32) -> String {
        loop {
            let f = self.frame().await;
            if f.frame_type == FrameType::OpenOk.value() && f.stream_id == id {
                panic!("open unexpectedly accepted");
            }
            if f.frame_type == FrameType::OpenFail.value() && f.stream_id == id {
                return String::from_utf8_lossy(&f.payload).into_owned();
            }
        }
    }

    /// Park a frame that belongs to another stream (wire order across
    /// streams is arbitrary).
    fn park(&mut self, f: &Frame) {
        match f.frame_type {
            t if t == FrameType::Data.value() => {
                self.side.entry(f.stream_id).or_default().extend_from_slice(&f.payload);
            }
            t if t == FrameType::Fin.value() => {
                self.fins.insert(f.stream_id);
            }
            _ => {}
        }
    }

    async fn expect_fin(&mut self, id: u32) {
        if self.fins.remove(&id) {
            return;
        }
        loop {
            let f = self.frame().await;
            assert_ne!(
                (f.frame_type, f.stream_id),
                (FrameType::Reset.value(), id),
                "stream {id} was reset"
            );
            if f.frame_type == FrameType::Fin.value() && f.stream_id == id {
                return;
            }
            self.park(&f);
        }
    }

    async fn data(&mut self, id: u32, bytes: &[u8]) {
        self.send(Frame::new(
            FrameType::Data.value(),
            id,
            bytes.to_vec(),
        ))
        .await;
    }

    async fn read_data(&mut self, id: u32, want: usize) -> Vec<u8> {
        let mut out = self.side.remove(&id).unwrap_or_default();
        if !out.is_empty() {
            let n = out.len();
            self.credit_note(id, n).await;
        }
        while out.len() < want {
            let f = self.frame().await;
            assert_ne!(
                (f.frame_type, f.stream_id),
                (FrameType::Reset.value(), id),
                "stream {id} was reset"
            );
            if f.frame_type == FrameType::Data.value() && f.stream_id == id {
                self.credit_note(id, f.payload.len()).await;
                out.extend_from_slice(&f.payload);
            } else {
                self.park(&f);
            }
        }
        out.truncate(want);
        out
    }

    /// Record `n` drained bytes on `id` and return credit once a batch is
    /// full (the real daemon's consumer-drain grant; without it the host's
    /// 256 KiB send window stalls any larger transfer).
    async fn credit_note(&mut self, id: u32, n: usize) {
        let entry = self.credit.entry(id).or_default();
        *entry += n;
        if *entry < 64 * 1024 {
            return;
        }
        let grant = u32::try_from(*entry).unwrap_or(u32::MAX);
        *entry = 0;
        self.send(Frame::new(
            FrameType::Credit.value(),
            id,
            grant.to_be_bytes().to_vec(),
        ))
        .await;
    }

    /// Accumulate DATA on `id` until the HTTP head terminator.
    async fn read_head(&mut self, id: u32) -> String {
        let mut out: Vec<u8> = Vec::new();
        loop {
            if let Some(pos) = out.windows(4).position(|w| w == b"\r\n\r\n") {
                return String::from_utf8_lossy(&out[..pos + 4]).into_owned();
            }
            let f = self.frame().await;
            assert_eq!(
                (f.frame_type, f.stream_id),
                (FrameType::Data.value(), id),
                "expected DATA on stream {id}"
            );
            out.extend_from_slice(&f.payload);
            assert!(out.len() < 65536, "head too large");
        }
    }
}

// -- harness ----------------------------------------------------------------

fn proxy_cfg() -> ProxyConfig {
    ProxyConfig {
        listen_port: 0,
        policy: EgressPolicyConfig {
            policy: EgressPolicy::Allowlist,
            allow_hosts: vec!["127.0.0.1".to_string()],
            deny_hosts: vec![],
            allow_ports: vec![],
            allow_all: false,
            auth_token: String::new(),
        },
        ..Default::default()
    }
}

/// Loopback echo upstream (fake origin).
async fn spawn_echo() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                loop {
                    match sock.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if sock.write_all(&buf[..n]).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            });
        }
    });
    port
}

async fn wait_until(pred: impl Fn() -> bool) {
    for _ in 0..500 {
        if pred() {
            return;
        }
        tokio::time::sleep(POLL).await;
    }
    panic!("condition never became true");
}

fn b64(input: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);
        let n = (u32::from(b0) << 16) | (u32::from(b1) << 8) | u32::from(b2);
        out.push(T[usize::try_from(n >> 18 & 63).unwrap()] as char);
        out.push(T[usize::try_from(n >> 12 & 63).unwrap()] as char);
        out.push(if chunk.len() > 1 { T[usize::try_from(n >> 6 & 63).unwrap()] as char } else { '=' });
        out.push(if chunk.len() > 2 { T[usize::try_from(n & 63).unwrap()] as char } else { '=' });
    }
    out
}

/// Echo exactly `n` bytes then half-close (a minimal fwd service).
fn echo_handler(n: usize) -> impl Fn(MuxStream) -> Pin<Box<dyn Future<Output = ()> + Send>> {
    move |mut stream: MuxStream| {
        Box::pin(async move {
            let mut buf = vec![0u8; n];
            if stream.read_exact(&mut buf).await.is_ok()
                && stream.write_all(&buf).await.is_ok()
            {
                let _ = stream.shutdown().await;
            }
        })
    }
}

// -- tests ------------------------------------------------------------------

#[tokio::test]
async fn proxy_connect_end_to_end_through_injection() {
    let echo = spawn_echo().await;
    let proxy = Arc::new(ProxyServer::start(proxy_cfg()).unwrap());
    let bridge = MuxBridge::builder().proxy(Arc::clone(&proxy)).build();
    let path = temp_sock_path();
    let listener = UnixListener::bind(&path).expect("bind");
    let serve = async {
        let (io, _) = listener.accept().await.expect("accept");
        bridge.serve(MuxChannel::new(Role::Host), io).await.expect("serve");
    };
    let drive = async {
        let mut g = Guest::connect(&path).await;
        let id = g.open("proxy").await;
        g.expect_open_ok(id).await;
        let connect = format!(
            "CONNECT 127.0.0.1:{echo} HTTP/1.1\r\nHost: 127.0.0.1:{echo}\r\n\r\n"
        );
        g.data(id, connect.as_bytes()).await;
        let head = g.read_head(id).await;
        assert!(head.starts_with("HTTP/1.1 200"), "got: {head}");
        g.data(id, b"ping").await;
        assert_eq!(g.read_data(id, 4).await, b"ping");
        g.data(id, b"pong-again").await;
        assert_eq!(g.read_data(id, 10).await, b"pong-again");
    };
    tokio::time::timeout(TEST_TIMEOUT, async { tokio::join!(serve, drive); })
        .await
        .expect("test timeout");
    proxy.shutdown();
}

#[tokio::test]
async fn tproxy_stream_end_to_end_and_malformed_refused() {
    let echo = spawn_echo().await;
    let proxy = Arc::new(ProxyServer::start(proxy_cfg()).unwrap());
    let bridge = MuxBridge::builder().proxy(Arc::clone(&proxy)).build();
    let path = temp_sock_path();
    let listener = UnixListener::bind(&path).expect("bind");
    let serve = async {
        let (io, _) = listener.accept().await.expect("accept");
        bridge.serve(MuxChannel::new(Role::Host), io).await.expect("serve");
    };
    let drive = async {
        let mut g = Guest::connect(&path).await;
        let id = g.open(&format!("tproxy:127.0.0.1:{echo}")).await;
        g.expect_open_ok(id).await;
        g.data(id, b"hello").await;
        assert_eq!(g.read_data(id, 5).await, b"hello");
        // Fail-closed target parsing (guest format is tproxy:<host>:<port>).
        let bad = g.open("tproxy:127.0.0.1:notaport").await;
        let reason = g.expect_open_fail(bad).await;
        assert!(reason.contains("malformed"), "got: {reason}");
        let bad2 = g.open("tproxy::80").await;
        g.expect_open_fail(bad2).await;
    };
    tokio::time::timeout(TEST_TIMEOUT, async { tokio::join!(serve, drive); })
        .await
        .expect("test timeout");
    proxy.shutdown();
}

#[tokio::test]
async fn share_get_round_trip() {
    let config = load_share_config(&format!(
        r#"{{"port":0,"token":"{SHARE_TOKEN}"}}"#
    ))
    .expect("share config");
    let share = ShareHttp::new(config).bind("127.0.0.1:0").await.unwrap();
    let bridge = MuxBridge::builder().share_addr(share.local_addr()).build();
    let path = temp_sock_path();
    let listener = UnixListener::bind(&path).expect("bind");
    let serve = async {
        let (io, _) = listener.accept().await.expect("accept");
        bridge.serve(MuxChannel::new(Role::Host), io).await.expect("serve");
    };
    let drive = async {
        let mut g = Guest::connect(&path).await;
        let id = g.open("share").await;
        g.expect_open_ok(id).await;
        let auth = b64(format!("valence:{SHARE_TOKEN}").as_bytes());
        let req = format!(
            "GET /missing.txt HTTP/1.1\r\nHost: share\r\nAuthorization: Basic {auth}\r\nConnection: close\r\n\r\n"
        );
        g.data(id, req.as_bytes()).await;
        let head = g.read_head(id).await;
        // Auth passed and the share fs answered (no seeded files -> 404).
        assert!(head.starts_with("HTTP/1.1 404"), "got: {head}");
        // Without credentials the policy refuses with 401 on a second stream.
        let id2 = g.open("share").await;
        g.expect_open_ok(id2).await;
        g.data(id2, b"GET / HTTP/1.1\r\nHost: share\r\nConnection: close\r\n\r\n")
            .await;
        let head2 = g.read_head(id2).await;
        assert!(head2.starts_with("HTTP/1.1 401"), "got: {head2}");
    };
    tokio::time::timeout(TEST_TIMEOUT, async { tokio::join!(serve, drive); })
        .await
        .expect("test timeout");
    share.shutdown().await;
}

#[tokio::test]
async fn shutdown_stream_fires_notification_and_fins() {
    let fired = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&fired);
    let bridge = MuxBridge::builder()
        .on_shutdown(move || flag.store(true, Ordering::SeqCst))
        .build();
    let path = temp_sock_path();
    let listener = UnixListener::bind(&path).expect("bind");
    let serve = async {
        let (io, _) = listener.accept().await.expect("accept");
        bridge.serve(MuxChannel::new(Role::Host), io).await.expect("serve");
    };
    let drive = async {
        let mut g = Guest::connect(&path).await;
        let id = g.open("shutdown").await;
        g.expect_open_ok(id).await;
        // Oracle: accept + graceful drop (FIN back), no data flows.
        g.expect_fin(id).await;
        wait_until(|| fired.load(Ordering::SeqCst)).await;
    };
    tokio::time::timeout(TEST_TIMEOUT, async { tokio::join!(serve, drive); })
        .await
        .expect("test timeout");
    assert!(fired.load(Ordering::SeqCst));
}

#[tokio::test]
async fn fwd_handler_receives_bytes() {
    let bridge = MuxBridge::builder().fwd(22, echo_handler(4)).build();
    let path = temp_sock_path();
    let listener = UnixListener::bind(&path).expect("bind");
    let serve = async {
        let (io, _) = listener.accept().await.expect("accept");
        bridge.serve(MuxChannel::new(Role::Host), io).await.expect("serve");
    };
    let drive = async {
        let mut g = Guest::connect(&path).await;
        let id = g.open("fwd:22").await;
        g.expect_open_ok(id).await;
        g.data(id, b"abcd").await;
        assert_eq!(g.read_data(id, 4).await, b"abcd");
        g.expect_fin(id).await;
        // Unregistered port and bad port are refused cleanly.
        let other = g.open("fwd:9999").await;
        let reason = g.expect_open_fail(other).await;
        assert!(reason.contains("unknown target"), "got: {reason}");
        let bad = g.open("fwd:ssh").await;
        let reason = g.expect_open_fail(bad).await;
        assert!(reason.contains("bad port"), "got: {reason}");
    };
    tokio::time::timeout(TEST_TIMEOUT, async { tokio::join!(serve, drive); })
        .await
        .expect("test timeout");
}

#[tokio::test]
async fn unknown_targets_refused() {
    let bridge = MuxBridge::builder().build(); // no services wired
    let path = temp_sock_path();
    let listener = UnixListener::bind(&path).expect("bind");
    let serve = async {
        let (io, _) = listener.accept().await.expect("accept");
        bridge.serve(MuxChannel::new(Role::Host), io).await.expect("serve");
    };
    let drive = async {
        let mut g = Guest::connect(&path).await;
        let id = g.open("bogus").await;
        let reason = g.expect_open_fail(id).await;
        assert_eq!(reason, "unknown target 'bogus'");
        // Targets whose service is not wired are refused too (fail-closed).
        let id = g.open("proxy").await;
        let reason = g.expect_open_fail(id).await;
        assert!(reason.contains("no egress proxy"), "got: {reason}");
        let id = g.open("share").await;
        let reason = g.expect_open_fail(id).await;
        assert!(reason.contains("no share"), "got: {reason}");
        let id = g.open("tproxy:example.com:443").await;
        let reason = g.expect_open_fail(id).await;
        assert!(reason.contains("no egress proxy"), "got: {reason}");
    };
    tokio::time::timeout(TEST_TIMEOUT, async { tokio::join!(serve, drive); })
        .await
        .expect("test timeout");
}

#[tokio::test]
async fn concurrent_streams_interleave_safely() {
    let big: Vec<u8> = (0..100 * 1024).map(|i| (i % 251) as u8).collect();
    let bridge = MuxBridge::builder()
        .fwd(80, echo_handler(big.len()))
        .fwd(81, echo_handler(4))
        .build();
    let path = temp_sock_path();
    let listener = UnixListener::bind(&path).expect("bind");
    let serve = async {
        let (io, _) = listener.accept().await.expect("accept");
        bridge.serve(MuxChannel::new(Role::Host), io).await.expect("serve");
    };
    let drive = async {
        let mut g = Guest::connect(&path).await;
        let bulk = g.open("fwd:80").await;
        let small = g.open("fwd:81").await;
        g.expect_open_ok(bulk).await;
        g.expect_open_ok(small).await;
        // Interleave writes across the two streams before reading back.
        g.data(bulk, &big[..60 * 1024]).await;
        g.data(small, b"ping").await;
        g.data(bulk, &big[60 * 1024..]).await;
        assert_eq!(g.read_data(small, 4).await, b"ping");
        assert_eq!(g.read_data(bulk, big.len()).await, big);
        g.expect_fin(small).await;
        g.expect_fin(bulk).await;
    };
    tokio::time::timeout(TEST_TIMEOUT, async { tokio::join!(serve, drive); })
        .await
        .expect("test timeout");
}

// -- host-initiated opens (shutdown / fwd) + ready notification ------------

/// Read frames until an OPEN for `target` arrives; return its stream id.
async fn guest_await_open(g: &mut Guest, target: &str) -> u32 {
    loop {
        let f = g.frame().await;
        if f.frame_type == FrameType::Open.value()
            && f.payload == target.as_bytes()
        {
            return f.stream_id;
        }
    }
}

#[tokio::test]
async fn ready_fires_on_hello_and_host_open_shutdown_fins() {
    let ready = Arc::new(AtomicBool::new(false));
    let shutdown = Arc::new(AtomicBool::new(false));
    let bridge = MuxBridge::builder()
        .on_ready({
            let ready = Arc::clone(&ready);
            move || ready.store(true, Ordering::SeqCst)
        })
        .on_shutdown({
            let shutdown = Arc::clone(&shutdown);
            move || shutdown.store(true, Ordering::SeqCst)
        })
        .build();
    let path = temp_sock_path();
    let listener = UnixListener::bind(&path).expect("bind");
    let serve = async {
        let (io, _) = listener.accept().await.expect("accept");
        bridge.serve(MuxChannel::new(Role::Host), io).await.expect("serve");
    };
    let drive = async {
        let mut g = Guest::connect(&path).await;
        // HELLO observed → the worker's ready notification fires.
        wait_until(|| ready.load(Ordering::SeqCst)).await;
        // Host-initiated open: the guest sees OPEN "shutdown", confirms,
        // and the oracle's s.end() shape (shutdown → FIN) reaches it.
        let opened = tokio::spawn({
            let bridge = bridge.clone();
            async move { bridge.open("shutdown").await }
        });
        let id = guest_await_open(&mut g, "shutdown").await;
        assert!(!shutdown.load(Ordering::SeqCst), "host-open is not the guest stream");
        g.send(Frame::new(FrameType::OpenOk.value(), id, vec![]))
            .await;
        let mut stream = opened.await.expect("join").expect("open");
        tokio::io::AsyncWriteExt::shutdown(&mut stream)
            .await
            .expect("fin");
        drop(stream);
        g.expect_fin(id).await;
    };
    tokio::time::timeout(TEST_TIMEOUT, async { tokio::join!(serve, drive); })
        .await
        .expect("test timeout");
}

#[tokio::test]
async fn host_open_before_hello_is_not_ready() {
    let bridge = MuxBridge::builder().build();
    let path = temp_sock_path();
    let listener = UnixListener::bind(&path).expect("bind");
    let serve = async {
        let (io, _) = listener.accept().await.expect("accept");
        bridge.serve(MuxChannel::new(Role::Host), io).await.expect("serve");
    };
    let drive = async {
        // A connected transport without a HELLO: the pump is live but the
        // channel is not ready, so opens are refused fail-closed.
        let _raw = UnixStream::connect(&path).await.expect("connect");
        // Wait for the pump to register its command queue (serve starts
        // concurrently with this task).
        let err = loop {
            let e = tokio::time::timeout(Duration::from_secs(2), bridge.open("fwd:22"))
                .await
                .expect("open resolves")
                .expect_err("must refuse before HELLO");
            if matches!(e, vb_mux_svc::Error::NotConnected) {
                tokio::time::sleep(POLL).await;
                continue;
            }
            break e;
        };
        assert!(matches!(err, vb_mux_svc::Error::NotReady), "got {err}");
    };
    tokio::time::timeout(TEST_TIMEOUT, async { tokio::join!(serve, drive); })
        .await
        .expect("test timeout");
}

#[tokio::test]
async fn host_open_refused_maps_guest_reason() {
    let bridge = MuxBridge::builder().build();
    let path = temp_sock_path();
    let listener = UnixListener::bind(&path).expect("bind");
    let serve = async {
        let (io, _) = listener.accept().await.expect("accept");
        bridge.serve(MuxChannel::new(Role::Host), io).await.expect("serve");
    };
    let drive = async {
        let mut g = Guest::connect(&path).await;
        let opened = tokio::spawn({
            let bridge = bridge.clone();
            async move { bridge.open("fwd:9999").await }
        });
        let id = guest_await_open(&mut g, "fwd:9999").await;
        g.send(Frame::new(
            FrameType::OpenFail.value(),
            id,
            b"no such forward".to_vec(),
        ))
        .await;
        let err = opened.await.expect("join").expect_err("refused");
        assert!(
            matches!(&err, vb_mux_svc::Error::Refused(r) if r == "no such forward"),
            "got {err}"
        );
    };
    tokio::time::timeout(TEST_TIMEOUT, async { tokio::join!(serve, drive); })
        .await
        .expect("test timeout");
}

#[tokio::test]
async fn host_open_without_live_pump_is_not_connected() {
    let bridge = MuxBridge::builder().build();
    let err = bridge.open("shutdown").await.expect_err("no pump");
    assert!(matches!(err, vb_mux_svc::Error::NotConnected), "got {err}");
}

// -- pre-merge remediation regressions (P13: C-06 consumer / H-15) ----------

/// C-06 consumer half: the host handler half-closes (FIN) first, then the
/// guest answers with DATA+FIN in one batch. The pump's own drain releases
/// the stream (both FINs, buffer finally empty), so the registry is already
/// gone when the terminal marker is decided — the old fallback read that as
/// a RESET. The handler must see the full short response and a clean EOF.
#[tokio::test]
async fn clean_fin_after_data_yields_eof_not_reset() {
    let outcome: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let out = Arc::clone(&outcome);
    let bridge = MuxBridge::builder()
        .fwd(22, move |mut stream: MuxStream| {
            let out = Arc::clone(&out);
            Box::pin(async move {
                // Graceful half-close toward the guest first (the pump
                // sends FIN), then read the short response to EOF.
                let _ = stream.shutdown().await;
                let mut buf = Vec::new();
                let status = match stream.read_to_end(&mut buf).await {
                    Ok(n) => format!("eof:{n}:{}", String::from_utf8_lossy(&buf)),
                    Err(e) => format!("err:{}", e.kind()),
                };
                *out.lock().unwrap() = Some(status);
            })
        })
        .build();
    let path = temp_sock_path();
    let listener = UnixListener::bind(&path).expect("bind");
    let serve = async {
        let (io, _) = listener.accept().await.expect("accept");
        bridge.serve(MuxChannel::new(Role::Host), io).await.expect("serve");
    };
    let drive = async {
        let mut g = Guest::connect(&path).await;
        let id = g.open("fwd:22").await;
        g.expect_open_ok(id).await;
        g.expect_fin(id).await; // the handler's half-close reaches the guest
        // DATA + FIN in a single write: the C-06 batch shape. The release
        // is deferred until the pump drains the final bytes.
        let mut batch = Vec::new();
        batch.extend_from_slice(
            &Frame::new(FrameType::Data.value(), id, b"short-resp".to_vec()).to_bytes(),
        );
        batch.extend_from_slice(&Frame::control(FrameType::Fin.value(), id).to_bytes());
        g.io.write_all(&batch).await.expect("batch write");
        wait_until(|| outcome.lock().unwrap().is_some()).await;
    };
    tokio::time::timeout(TEST_TIMEOUT, async { tokio::join!(serve, drive); })
        .await
        .expect("test timeout");
    let got = outcome.lock().unwrap().clone().unwrap();
    assert_eq!(got, "eof:10:short-resp", "clean close must read as EOF, not reset");
}

/// H-15: the guest floods the host on one stream while the host floods the
/// guest on another, and the single-task guest only reads after it finished
/// writing. The old inline `write_all` blocked `rd.read` while the transport
/// was full: the guest writer was never drained and the tunnel hung forever.
/// The write side is now a `select!` branch, so full-duplex load completes.
#[tokio::test]
async fn full_duplex_load_does_not_deadlock() {
    const N: usize = 2 * 1024 * 1024; // > socket buffers + per-stream windows
    let payload: Vec<u8> = (0..N).map(|i| (i % 253) as u8).collect();
    let guest_payload = payload.clone();
    let bridge = MuxBridge::builder()
        // Inbound bulk: drain and discard (keeps guest credit flowing).
        .fwd(80, |mut stream: MuxStream| {
            Box::pin(async move {
                let mut sink = Vec::new();
                let _ = stream.read_to_end(&mut sink).await;
            })
        })
        // Outbound bulk: write everything before reading anything back.
        .fwd(81, move |mut stream: MuxStream| {
            let payload = payload.clone();
            Box::pin(async move {
                if stream.write_all(&payload).await.is_ok() {
                    let _ = stream.shutdown().await;
                }
            })
        })
        .build();
    let path = temp_sock_path();
    let listener = UnixListener::bind(&path).expect("bind");
    let serve = async {
        let (io, _) = listener.accept().await.expect("accept");
        bridge.serve(MuxChannel::new(Role::Host), io).await.expect("serve");
    };
    let drive = async {
        let mut g = Guest::connect(&path).await;
        let bulk_in = g.open("fwd:80").await;
        let bulk_out = g.open("fwd:81").await;
        g.expect_open_ok(bulk_in).await;
        g.expect_open_ok(bulk_out).await;
        // Write the full inbound bulk BEFORE reading anything: the host's
        // outbound bulk backs up against the guest's full receive buffer.
        for chunk in guest_payload.chunks(64 * 1024) {
            g.data(bulk_in, chunk).await;
        }
        g.send(Frame::control(FrameType::Fin.value(), bulk_in)).await;
        assert_eq!(g.read_data(bulk_out, N).await, guest_payload);
        g.expect_fin(bulk_out).await;
    };
    tokio::time::timeout(TEST_TIMEOUT, async { tokio::join!(serve, drive); })
        .await
        .expect("full-duplex load deadlocked the mux tunnel");
}
