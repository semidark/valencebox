//! Throughput / connection-accounting regression tests for the plain-HTTP
//! forward path.
//!
//! These exist because of a severe regression: `forward_plain` used to
//! half-close the upstream write side (`shutdown(SHUT_WR)` → FIN) before
//! reading the response. A socket in FIN_WAIT_1/FIN_WAIT_2 is serviced by
//! Linux's TCP slow path, which stops receive-buffer autotuning and the
//! established-path ACK heuristics; the effective window collapses to about
//! one segment per (delayed-)RTT. On a real WAN path that measured 0.26 MB/s
//! where the same host's `curl` got 11.3 MB/s, while loopback (huge MTU, no
//! meaningful RTT) hid it completely. So the guards here are:
//!
//! 1. an explicit "the proxy must not send FIN before the response is done"
//!    assertion against a local origin (deterministic, no WAN needed);
//! 2. a sustained-transfer time bound through `inject_transparent`;
//! 3. the `activeConnections` counter returning to zero instead of
//!    underflowing (`proxyConns=18446744073709551610` in a worker log).

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use vb_egress_io::{EgressPolicy, EgressPolicyConfig, ProxyConfig, ProxyServer};

const AUTH: &str = "Basic eDpzZWtyZXQ="; // "x:sekret"
const READ_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the sentinel origin waits for a premature FIN after the request
/// head. Long enough that the proxy's FIN (sent immediately after the request
/// in the buggy version) is always observed, short enough to keep the test fast.
const FIN_PROBE: Duration = Duration::from_millis(400);
/// Sustained-transfer budget for [`STREAM_BYTES`] through the proxy. The
/// transfer itself finishes in tens of milliseconds on loopback; the bound only
/// has to be tight enough that a per-chunk timer/round-trip stall (the shape of
/// the bug this guards) cannot fit inside it.
const TRANSFER_BUDGET: Duration = Duration::from_secs(15);
const STREAM_BYTES: usize = 32 * 1024 * 1024;

fn allow_localhost() -> EgressPolicyConfig {
    EgressPolicyConfig {
        policy: EgressPolicy::Allowlist,
        allow_hosts: vec!["127.0.0.1".to_string()],
        deny_hosts: vec![],
        allow_ports: vec![],
        allow_all: false,
        auth_token: "sekret".to_string(),
    }
}

fn base_cfg() -> ProxyConfig {
    ProxyConfig {
        listen_port: 0,
        policy: allow_localhost(),
        dial_timeout: Duration::from_secs(5),
        copy_chunk: 64 * 1024,
        ..Default::default()
    }
}

fn read_head(s: &mut TcpStream) -> usize {
    let mut buf: Vec<u8> = Vec::new();
    let mut tmp = [0u8; 1024];
    loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            return pos + 4;
        }
        let n = s.read(&mut tmp).expect("read request head");
        assert!(n > 0, "peer closed before the request head completed: {buf:?}");
        buf.extend_from_slice(&tmp[..n]);
        assert!(buf.len() < 65_536, "request head too large");
    }
}

/// Origin that streams `total` bytes, and reports whether the client
/// half-closed its write side (sent FIN) after the request head and before
/// this origin finished writing the response.
///
/// `true` means "premature FIN seen" — the throughput bug. The proxy must
/// signal one-request-per-connection with `Connection: close` instead.
fn spawn_fin_sentinel(total: usize) -> (u16, Arc<AtomicBool>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let early_fin = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&early_fin);
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let flag = Arc::clone(&flag);
            thread::spawn(move || {
                let _ = read_head(&mut stream);
                // Did a FIN follow the request head?
                let _ = stream.set_read_timeout(Some(FIN_PROBE));
                let mut probe = [0u8; 1];
                let saw_fin = match stream.read(&mut probe) {
                    Ok(0) => true,
                    Ok(_) | Err(_) => false,
                };
                flag.store(saw_fin, Ordering::SeqCst);
                let _ = stream.set_read_timeout(None);
                let _ = stream.write_all(
                    format!("HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n")
                        .as_bytes(),
                );
                let chunk = vec![b'x'; 128 * 1024];
                let mut sent = 0usize;
                while sent < total {
                    let n = (total - sent).min(chunk.len());
                    if stream.write_all(&chunk[..n]).is_err() {
                        return;
                    }
                    sent += n;
                }
                let _ = stream.flush();
                let _ = stream.shutdown(std::net::Shutdown::Both);
            });
        }
    });
    (port, early_fin)
}

/// Origin that streams `total` bytes as fast as the kernel lets it.
fn spawn_streaming_origin(total: usize) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            thread::spawn(move || {
                let _ = read_head(&mut stream);
                let _ = stream.write_all(
                    format!("HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n")
                        .as_bytes(),
                );
                let chunk = vec![b'x'; 128 * 1024];
                let mut sent = 0usize;
                while sent < total {
                    let n = (total - sent).min(chunk.len());
                    if stream.write_all(&chunk[..n]).is_err() {
                        return;
                    }
                    sent += n;
                }
                let _ = stream.flush();
                let _ = stream.shutdown(std::net::Shutdown::Both);
            });
        }
    });
    port
}

/// Loopback pair standing in for the mux `tproxy:` seam: the accepted end is
/// injected into the proxy, the connected end is the guest-side client.
fn inject(server: &ProxyServer, target: &str) -> TcpStream {
    let relay = TcpListener::bind("127.0.0.1:0").unwrap();
    let client = TcpStream::connect(relay.local_addr().unwrap()).unwrap();
    client.set_read_timeout(Some(READ_TIMEOUT)).unwrap();
    client.set_write_timeout(Some(READ_TIMEOUT)).unwrap();
    let injected = relay.accept().unwrap().0;
    server.inject_transparent(injected, target).expect("inject");
    drop(relay);
    client
}

/// Read until `expect` bytes arrived or the peer closed; returns the count.
fn drain<R: Read>(mut stream: R, expect: usize) -> usize {
    let mut buf = vec![0u8; 256 * 1024];
    let mut got = 0usize;
    while got < expect {
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => got += n,
        }
    }
    got
}

fn wait_until_zero(server: &ProxyServer) -> usize {
    for _ in 0..500 {
        let n = server.active_connections();
        if n == 0 {
            return n;
        }
        thread::sleep(Duration::from_millis(10));
    }
    server.active_connections()
}

#[test]
fn forward_does_not_half_close_the_upstream() {
    // The deterministic guard for the throughput bug: a premature FIN on the
    // upstream connection is what collapsed the WAN download window.
    let (origin, early_fin) = spawn_fin_sentinel(1024);
    let server = ProxyServer::start(base_cfg()).unwrap();
    let mut client = inject(&server, &format!("tproxy:127.0.0.1:{origin}"));
    client
        .write_all(format!("GET /x HTTP/1.1\r\nHost: 127.0.0.1:{origin}\r\n\r\n").as_bytes())
        .unwrap();
    client.flush().unwrap();
    let got = drain(client, 2048);
    assert!(got >= 1024, "expected the full body, got {got} bytes");
    assert!(
        !early_fin.load(Ordering::SeqCst),
        "the proxy half-closed the upstream write side before the response \
         finished; that puts the socket in FIN_WAIT_1/2 and collapses the \
         receive window (see the NOTE in forward.rs)"
    );
    server.shutdown();
}

#[test]
fn explicit_forward_does_not_half_close_the_upstream() {
    let (origin, early_fin) = spawn_fin_sentinel(1024);
    let server = ProxyServer::start(base_cfg()).unwrap();
    let mut client = TcpStream::connect(server.local_addr()).unwrap();
    client.set_read_timeout(Some(READ_TIMEOUT)).unwrap();
    client
        .write_all(
            format!(
                "GET http://127.0.0.1:{origin}/x HTTP/1.1\r\nHost: 127.0.0.1:{origin}\r\nProxy-Authorization: {AUTH}\r\n\r\n"
            )
            .as_bytes(),
        )
        .unwrap();
    let got = drain(&mut client, 2048);
    assert!(got >= 1024, "expected the full body, got {got} bytes");
    assert!(!early_fin.load(Ordering::SeqCst), "explicit path half-closed the upstream");
    server.shutdown();
}

#[test]
fn sustained_transfer_through_inject_transparent_meets_the_time_bound() {
    let origin = spawn_streaming_origin(STREAM_BYTES);
    let server = ProxyServer::start(base_cfg()).unwrap();
    let mut client = inject(&server, &format!("tproxy:127.0.0.1:{origin}"));
    client
        .write_all(format!("GET /x HTTP/1.1\r\nHost: 127.0.0.1:{origin}\r\n\r\n").as_bytes())
        .unwrap();
    client.flush().unwrap();
    let start = Instant::now();
    let got = drain(client, STREAM_BYTES + 256);
    let elapsed = start.elapsed();
    assert!(got >= STREAM_BYTES, "the full body must arrive, got {got} bytes");
    assert!(
        elapsed < TRANSFER_BUDGET,
        "{STREAM_BYTES} bytes took {elapsed:?} (budget {TRANSFER_BUDGET:?}) — \
         a per-chunk stall on the forward path is a throughput regression"
    );
    assert_eq!(wait_until_zero(&server), 0, "session slot must be released");
    server.shutdown();
}

#[test]
fn active_connection_counter_never_underflows() {
    // `proxyConns` is this counter; a decrement-only guard used to report
    // 18446744073709551610 (= -6) after six sessions.
    let echo_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let echo = echo_listener.local_addr().unwrap().port();
    let echo_thread = thread::spawn(move || {
        for stream in echo_listener.incoming() {
            let Ok(mut stream) = stream else { break };
            thread::spawn(move || {
                let mut buf = [0u8; 4096];
                loop {
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if stream.write_all(&buf[..n]).is_err() {
                                break;
                            }
                        }
                    }
                }
            });
        }
    });
    let origin = spawn_streaming_origin(4096);
    let server = ProxyServer::start(base_cfg()).unwrap();
    let peak = Arc::new(AtomicUsize::new(0));

    // One of each session shape, each observed while it is live and after it
    // ends. Any underflow shows up as a huge `usize`.
    let watch = |live: &dyn Fn()| {
        live();
        let n = server.active_connections();
        assert!(n < 16, "activeConnections looks underflowed: {n}");
        peak.fetch_max(n, Ordering::SeqCst);
    };

    // Explicit CONNECT tunnel.
    {
        let mut client = TcpStream::connect(server.local_addr()).unwrap();
        client.set_read_timeout(Some(READ_TIMEOUT)).unwrap();
        client
            .write_all(
                format!("CONNECT 127.0.0.1:{echo} HTTP/1.1\r\nHost: x\r\nProxy-Authorization: {AUTH}\r\n\r\n")
                    .as_bytes(),
            )
            .unwrap();
        let mut head = Vec::new();
        let mut tmp = [0u8; 128];
        while !head.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = client.read(&mut tmp).unwrap();
            if n == 0 {
                break;
            }
            head.extend_from_slice(&tmp[..n]);
        }
        watch(&|| {
            assert!(server.active_connections() >= 1, "live tunnel must be counted");
        });
        drop(client);
    }
    // Explicit absolute-form forward.
    {
        let mut client = TcpStream::connect(server.local_addr()).unwrap();
        client.set_read_timeout(Some(READ_TIMEOUT)).unwrap();
        client
            .write_all(
                format!(
                    "GET http://127.0.0.1:{origin}/x HTTP/1.1\r\nHost: 127.0.0.1:{origin}\r\nProxy-Authorization: {AUTH}\r\n\r\n"
                )
                .as_bytes(),
            )
            .unwrap();
        let _ = drain(&mut client, 8192);
        drop(client);
    }
    // Transparent forward.
    {
        let mut client = inject(&server, &format!("tproxy:127.0.0.1:{origin}"));
        client
            .write_all(format!("GET /x HTTP/1.1\r\nHost: 127.0.0.1:{origin}\r\n\r\n").as_bytes())
            .unwrap();
        let _ = drain(&mut client, 8192);
        drop(client);
    }
    // Denied explicit request (never admitted past auth: must not leak a slot).
    {
        let mut client = TcpStream::connect(server.local_addr()).unwrap();
        client.set_read_timeout(Some(READ_TIMEOUT)).unwrap();
        client
            .write_all(b"CONNECT 127.0.0.1:9 HTTP/1.1\r\nHost: x\r\n\r\n")
            .unwrap();
        let mut tmp = [0u8; 256];
        let _ = client.read(&mut tmp);
        drop(client);
    }

    assert_eq!(wait_until_zero(&server), 0, "every session slot must be released");
    assert!(peak.load(Ordering::SeqCst) < 16, "peak count looks underflowed");
    server.shutdown();
    drop(echo_thread);
}

/// C-02 regression: byte-exact FIFO through a live CONNECT tunnel under
/// sustained pump saturation.
///
/// The old duplex parked full-queue writes in detached `spawn_local` tasks,
/// and a later write's `try_send` could overtake a parked chunk once the
/// pump freed a slot — reordering any burst larger than the 64-command
/// queue. Each direction here pushes 4 MiB in 2048-byte index-tagged chunks
/// (`copy_chunk` = 4 KiB ⇒ ~1000 commands per direction ≫ depth 64) into a
/// deliberately throttled peer, so both pumps saturate for most of the
/// transfer. The receiver must see the chunks in exact order (and the
/// `STREAM_QUEUE`-deep stall must never wedge the tunnel).
#[test]
fn tunnel_stream_is_byte_exact_under_saturation() {
    const CHUNK: usize = 2048;
    const N: usize = 2048; // 4 MiB per direction
    const TOTAL: usize = CHUNK * N;

    let make_chunk = |i: usize| -> Vec<u8> {
        let mut c = vec![0xA5u8; CHUNK];
        c[..8].copy_from_slice(&(i as u64).to_be_bytes());
        c[16] = (i & 0xFF) as u8;
        c
    };
    let chunks_in_order = |got: &[u8]| -> bool {
        if got.len() != TOTAL {
            return false;
        }
        for i in 0..N {
            let c = &got[i * CHUNK..(i + 1) * CHUNK];
            if c[..8] != (i as u64).to_be_bytes() || c[16] != (i & 0xFF) as u8 {
                return false;
            }
        }
        true
    };

    // Origin: read the client's 4 MiB slowly (2 KiB per 2 ms ⇒ the upstream
    // pump queue saturates), verify the order, then write its own 4 MiB back
    // for the client to verify under the same throttle.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin_port = listener.local_addr().unwrap().port();
    let origin_bad = Arc::new(AtomicBool::new(false));
    let bad = Arc::clone(&origin_bad);
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let bad = Arc::clone(&bad);
            thread::spawn(move || {
                let mut got = Vec::with_capacity(TOTAL);
                let mut tmp = [0u8; 2048];
                while got.len() < TOTAL {
                    match stream.read(&mut tmp) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => got.extend_from_slice(&tmp[..n]),
                    }
                    thread::sleep(Duration::from_millis(2));
                }
                if !chunks_in_order(&got) {
                    bad.store(true, Ordering::SeqCst);
                    return;
                }
                for i in 0..N {
                    if stream.write_all(&make_chunk(i)).is_err() {
                        return;
                    }
                }
                let _ = stream.flush();
                // Keep the write side open until the client closes.
                let mut sink = [0u8; 64];
                while let Ok(n) = stream.read(&mut sink) {
                    if n == 0 {
                        break;
                    }
                }
            });
        }
    });

    let mut cfg = base_cfg();
    cfg.copy_chunk = 4096;
    let server = ProxyServer::start(cfg).unwrap();

    let mut client = TcpStream::connect(server.local_addr()).unwrap();
    client.set_read_timeout(Some(READ_TIMEOUT)).unwrap();
    client
        .write_all(
            format!("CONNECT 127.0.0.1:{origin_port} HTTP/1.1\r\nHost: 127.0.0.1:{origin_port}\r\nProxy-Authorization: {AUTH}\r\n\r\n")
                .as_bytes(),
        )
        .unwrap();
    let mut head = Vec::new();
    let mut tmp = [0u8; 1024];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = client.read(&mut tmp).expect("200 head");
        assert!(n > 0, "proxy closed before the 200 head");
        head.extend_from_slice(&tmp[..n]);
    }
    assert!(head.starts_with(b"HTTP/1.1 200"), "tunnel rejected: {}", String::from_utf8_lossy(&head));

    // Burst the client→origin direction: the relay pushes ~1000 duplex
    // commands while the pump is blocked behind the throttled origin.
    for i in 0..N {
        client.write_all(&make_chunk(i)).unwrap();
    }
    client.flush().unwrap();

    // Throttled read of the origin→client direction: the client pump
    // saturates the same way while the origin streams.
    let mut got = Vec::with_capacity(TOTAL);
    let mut rbuf = [0u8; 4096];
    while got.len() < TOTAL {
        match client.read(&mut rbuf) {
            Ok(0) | Err(_) => break,
            Ok(n) => got.extend_from_slice(&rbuf[..n]),
        }
        thread::sleep(Duration::from_millis(2));
    }
    assert!(got.len() == TOTAL, "server→client stream ended early: {} of {TOTAL} bytes", got.len());
    assert!(chunks_in_order(&got), "server→client bytes arrived reordered or garbled");

    // Drain the rest of the client→origin direction (the origin finished
    // reading during the reverse phase; nothing else is pending), then let
    // the client close and confirm the origin saw the same stream.
    drop(client);
    assert!(
        !origin_bad.load(Ordering::SeqCst),
        "client→server bytes arrived reordered or garbled"
    );
    assert_eq!(wait_until_zero(&server), 0, "tunnel slot must be released");
    server.shutdown();
}

/// C-03 regression: the source-side stall must never lose its wakeup.
///
/// Each round bursts 512 KiB (128 duplex commands, `copy_chunk` = 4 KiB)
/// into a tunnel whose peer drains it at a steady 4 KiB/ms, then lets the
/// pump run completely dry before the next round. The relay parks on
/// `drained.notified()` while `pending >= STREAM_QUEUE`; if that wake is
/// lost (a `notify_waiters` racing the park), the relay stalls forever with
/// an idle pump and the next round's echo never comes back. `notify_one`
/// stores a permit, so the parked arm always wakes. Eight rounds × one
/// dry-out per round give the old race many chances to fire; a breach here
/// means the relay wedged.
#[test]
fn burst_drain_cycles_never_lose_the_stall_wakeup() {
    const ROUND_BYTES: usize = 512 * 1024;
    const CHUNK: usize = 4096;
    const CHUNKS_PER_ROUND: usize = ROUND_BYTES / CHUNK;
    const ROUNDS: usize = 8;
    const ROUND_TIMEOUT: Duration = Duration::from_secs(20);

    // Origin: for each round, echo exactly ROUND_BYTES back while reading
    // them at 4 KiB/ms (so the upstream pump queue saturates mid-round and
    // runs fully dry at the round boundary).
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin_port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            thread::spawn(move || {
                let mut tmp = [0u8; CHUNK];
                for _ in 0..ROUNDS {
                    let mut remaining = ROUND_BYTES;
                    while remaining > 0 {
                        match stream.read(&mut tmp) {
                            Ok(0) | Err(_) => return,
                            Ok(n) => {
                                if stream.write_all(&tmp[..n]).is_err() {
                                    return;
                                }
                                remaining -= n;
                            }
                        }
                        thread::sleep(Duration::from_millis(1));
                    }
                    let _ = stream.flush();
                }
                // The client closes after the last round.
                let mut sink = [0u8; 64];
                while let Ok(n) = stream.read(&mut sink) {
                    if n == 0 {
                        break;
                    }
                }
            });
        }
    });

    let mut cfg = base_cfg();
    cfg.copy_chunk = CHUNK;
    let server = ProxyServer::start(cfg).unwrap();

    let mut client = TcpStream::connect(server.local_addr()).unwrap();
    client.set_read_timeout(Some(ROUND_TIMEOUT)).unwrap();
    client.set_write_timeout(Some(ROUND_TIMEOUT)).unwrap();
    client
        .write_all(
            format!("CONNECT 127.0.0.1:{origin_port} HTTP/1.1\r\nHost: 127.0.0.1:{origin_port}\r\nProxy-Authorization: {AUTH}\r\n\r\n")
                .as_bytes(),
        )
        .unwrap();
    let mut head = Vec::new();
    let mut tmp = [0u8; 1024];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = client.read(&mut tmp).expect("200 head");
        assert!(n > 0, "proxy closed before the 200 head");
        head.extend_from_slice(&tmp[..n]);
    }
    assert!(head.starts_with(b"HTTP/1.1 200"), "tunnel rejected: {}", String::from_utf8_lossy(&head));

    let round_payload = |round: usize| -> Vec<u8> {
        let mut p = Vec::with_capacity(ROUND_BYTES);
        for c in 0..CHUNKS_PER_ROUND {
            let mut chunk = vec![0x5Au8; CHUNK];
            chunk[..8].copy_from_slice(&(round as u64).to_be_bytes());
            chunk[8..12].copy_from_slice(&(c as u32).to_be_bytes());
            p.extend_from_slice(&chunk);
        }
        p
    };

    for round in 0..ROUNDS {
        let sent = round_payload(round);
        client.write_all(&sent).unwrap();
        client.flush().unwrap();

        let mut got = Vec::with_capacity(ROUND_BYTES);
        let mut rbuf = vec![0u8; CHUNK];
        while got.len() < ROUND_BYTES {
            match client.read(&mut rbuf) {
                Ok(0) | Err(_) => break,
                Ok(n) => got.extend_from_slice(&rbuf[..n]),
            }
        }
        assert_eq!(got, sent, "round {round}: echoed bytes differ from sent");

        // Let the pipeline fully drain so the next round starts from an idle
        // pump — the dry-out boundary is where a lost wakeup strands the
        // relay (the per-read timeout above turns a wedge into this assert).
        std::thread::sleep(Duration::from_millis(5));
    }

    drop(client);
    assert_eq!(wait_until_zero(&server), 0, "tunnel slot must be released");
    server.shutdown();
}
