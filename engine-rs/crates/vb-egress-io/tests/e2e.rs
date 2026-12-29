//! Loopback end-to-end tests for the real tokio egress proxy: every test
//! drives the server through plain blocking `std::net` clients (the server
//! owns its own runtime thread), against fake upstreams implemented as
//! loopback listeners. No VM/QEMU/guest involvement.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use vb_egress::secrets::ResolvedSecret;
use vb_egress_io::{parse_upstream_proxy, EgressPolicy, EgressPolicyConfig, ProxyConfig, ProxyServer};

const AUTH: &str = "Basic eDpzZWtyZXQ="; // "x:sekret"
const READ_TIMEOUT: Duration = Duration::from_secs(5);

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
        upstream: None,
        no_proxy_entries: vec![],
        max_connections: 128,
        rate_limit_per_min: 0,
        dial_timeout: Duration::from_secs(5),
        copy_chunk: 64 * 1024,
        ..Default::default()
    }
}

fn write_all(s: &TcpStream, bytes: &[u8]) {
    let mut s = s;
    s.write_all(bytes).unwrap();
    s.flush().unwrap();
}

/// Read until the `\r\n\r\n` header terminator (bounded).
fn read_head(s: &mut TcpStream) -> String {
    let mut buf: Vec<u8> = Vec::new();
    let mut tmp = [0u8; 1024];
    loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            return String::from_utf8_lossy(&buf[..pos + 4]).to_string();
        }
        let n = s.read(&mut tmp).expect("read head");
        assert!(n > 0, "peer closed before head: {buf:?}");
        buf.extend_from_slice(&tmp[..n]);
        assert!(buf.len() < 65536, "head too large");
    }
}

fn read_exact_n(s: &mut TcpStream, n: usize) -> Vec<u8> {
    let mut out = vec![0u8; n];
    s.read_exact(&mut out).expect("read body");
    out
}

fn client_to(addr: std::net::SocketAddr) -> TcpStream {
    let s = TcpStream::connect(addr).expect("connect proxy");
    s.set_read_timeout(Some(READ_TIMEOUT)).unwrap();
    s.set_write_timeout(Some(READ_TIMEOUT)).unwrap();
    s
}

/// Mux-style injection seam: the accepted end is injected into the proxy as
/// a transparent (tproxy) session; the connected end is the guest-side
/// client.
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

/// Fake origin/echo server: echoes every byte back until the peer closes.
/// Returns its port.
fn spawn_echo() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    thread::spawn(move || {
        for stream in l.incoming() {
            let Ok(mut stream) = stream else { continue };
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
    port
}

/// Fake plain-HTTP origin: answers any request head with a fixed body.
fn spawn_origin(body: &'static str) -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    thread::spawn(move || {
        for stream in l.incoming() {
            let Ok(mut stream) = stream else { continue };
            thread::spawn(move || {
                let mut buf: Vec<u8> = Vec::new();
                let mut tmp = [0u8; 1024];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut tmp) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buf.extend_from_slice(&tmp[..n]),
                    }
                }
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.shutdown(std::net::Shutdown::Both);
            });
        }
    });
    port
}

/// Fake plain-HTTP origin with a caller-chosen complete response.
fn spawn_origin_with_response(resp: &'static str) -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    thread::spawn(move || {
        for stream in l.incoming() {
            let Ok(mut stream) = stream else { continue };
            thread::spawn(move || {
                let mut buf: Vec<u8> = Vec::new();
                let mut tmp = [0u8; 1024];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut tmp) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buf.extend_from_slice(&tmp[..n]),
                    }
                }
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.shutdown(std::net::Shutdown::Both);
            });
        }
    });
    port
}

/// One request as recorded by the origin: (head, decoded body).
type RecordedRequest = (String, Vec<u8>);

/// Recording plain-HTTP origin: reads the request head and its body to the
/// HTTP framing boundary (Content-Length or chunked, trailers dropped),
/// records `(head, decoded body)`, answers `200 OK\nOK`, and counts accepts.
/// Returning the counter lets a test prove NO request ever reached the
/// origin (fail-closed statuses must not dial).
struct RecordingOrigin {
    port: u16,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    accepts: Arc<AtomicUsize>,
}

fn spawn_recording_origin() -> RecordingOrigin {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let requests: Arc<Mutex<Vec<RecordedRequest>>> = Arc::new(Mutex::new(Vec::new()));
    let accepts = Arc::new(AtomicUsize::new(0));
    let (req_t, acc_t) = (Arc::clone(&requests), Arc::clone(&accepts));
    thread::spawn(move || {
        for stream in l.incoming() {
            let Ok(mut stream) = stream else { continue };
            let requests = Arc::clone(&req_t);
            let accepts = Arc::clone(&acc_t);
            thread::spawn(move || {
                accepts.fetch_add(1, Ordering::SeqCst);
                let mut buf: Vec<u8> = Vec::new();
                let mut tmp = [0u8; 65536];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut tmp) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buf.extend_from_slice(&tmp[..n]),
                    }
                }
                let head_len = buf.windows(4).position(|w| w == b"\r\n\r\n").expect("head end") + 4;
                let head = String::from_utf8_lossy(&buf[..head_len]).to_string();
                let lower = head.to_ascii_lowercase();
                let chunked = lower.contains("transfer-encoding:") && lower.contains("chunked");
                let clen = lower
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .and_then(|v| v.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                let mut body = buf[head_len..].to_vec();
                if chunked {
                    // Read until the terminating 0-chunk is present.
                    let complete = |body: &[u8]| -> bool {
                        let mut rest = body;
                        loop {
                            let Some(crlf) = rest.windows(2).position(|w| w == b"\r\n") else {
                                return false;
                            };
                            let Ok(size) = usize::from_str_radix(
                                std::str::from_utf8(&rest[..crlf]).unwrap_or("").trim(),
                                16,
                            ) else {
                                return false;
                            };
                            if size == 0 {
                                return rest.len() >= crlf + 4;
                            }
                            if rest.len() < crlf + 2 + size + 2 {
                                return false;
                            }
                            rest = &rest[crlf + 2 + size + 2..];
                        }
                    };
                    while !complete(&body) {
                        match stream.read(&mut tmp) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => body.extend_from_slice(&tmp[..n]),
                        }
                    }
                    // De-chunk (trailers dropped, like every upstream path).
                    let mut decoded: Vec<u8> = Vec::new();
                    let mut rest: &[u8] = &body;
                    loop {
                        let crlf = rest.windows(2).position(|w| w == b"\r\n").expect("chunk line");
                        let size = usize::from_str_radix(
                            std::str::from_utf8(&rest[..crlf]).unwrap_or("").trim(),
                            16,
                        )
                        .expect("hex size");
                        if size == 0 {
                            break;
                        }
                        decoded.extend_from_slice(&rest[crlf + 2..crlf + 2 + size]);
                        rest = &rest[crlf + 2 + size + 2..];
                    }
                    body = decoded;
                } else {
                    while body.len() < clen {
                        match stream.read(&mut tmp) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => body.extend_from_slice(&tmp[..n]),
                        }
                    }
                    body.truncate(clen);
                }
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK");
                let _ = stream.shutdown(std::net::Shutdown::Both);
                requests.lock().unwrap().push((head, body));
            });
        }
    });
    RecordingOrigin { port, requests, accepts }
}

/// Fake upstream corporate proxy: records each request head and, for
/// `CONNECT`, answers 200 and echoes the tunnel payload itself (the test
/// target is a non-loopback hostname, so the proxy chain — not the fake's
/// dialing — is what the test proves).
struct FakeUpstream {
    port: u16,
    heads: Arc<Mutex<Vec<String>>>,
    accepts: Arc<AtomicUsize>,
}

fn spawn_fake_upstream() -> FakeUpstream {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let heads: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let accepts = Arc::new(AtomicUsize::new(0));
    let (heads_t, accepts_t) = (Arc::clone(&heads), Arc::clone(&accepts));
    thread::spawn(move || {
        for stream in l.incoming() {
            let Ok(mut stream) = stream else { continue };
            let heads = Arc::clone(&heads_t);
            accepts_t.fetch_add(1, Ordering::SeqCst);
            thread::spawn(move || {
                let mut buf: Vec<u8> = Vec::new();
                let mut tmp = [0u8; 1024];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut tmp) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buf.extend_from_slice(&tmp[..n]),
                    }
                }
                let head = String::from_utf8_lossy(&buf).to_string();
                let first_line = head.lines().next().unwrap_or("").to_string();
                heads.lock().unwrap().push(head);
                if first_line.starts_with("CONNECT ") {
                    let _ = stream.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n");
                    let _ = stream.set_read_timeout(Some(READ_TIMEOUT));
                    let mut buf2 = [0u8; 4096];
                    loop {
                        match stream.read(&mut buf2) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                if stream.write_all(&buf2[..n]).is_err() {
                                    break;
                                }
                            }
                        }
                    }
                } else {
                    // Plain-HTTP through the chain (C-10): answer the
                    // absolute-form request so the forward completes.
                    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\nchained");
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                }
            });
        }
    });
    FakeUpstream { port, heads, accepts }
}

fn wait_until(mut pred: impl FnMut() -> bool) -> bool {
    for _ in 0..100 {
        if pred() {
            return true;
        }
        thread::sleep(Duration::from_millis(50));
    }
    false
}

/// Poll `server.active_connections()` until it reaches zero (bounded); returns
/// the final count so callers can assert on the leak value.
fn wait_until_zero_or_report(server: &ProxyServer) -> usize {
    for _ in 0..200 {
        let n = server.active_connections();
        if n == 0 {
            return 0;
        }
        thread::sleep(Duration::from_millis(25));
    }
    server.active_connections()
}

fn connect_line(target: &str, auth: bool) -> String {
    let mut req = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n");
    if auth {
        req.push_str(&format!("Proxy-Authorization: {AUTH}\r\n"));
    }
    req.push_str("\r\n");
    req
}

#[test]
fn connect_tunnel_echoes_bidirectionally() {
    let echo = spawn_echo();
    let server = ProxyServer::start(base_cfg()).unwrap();
    let mut client = client_to(server.local_addr());
    write_all(&client, connect_line(&format!("127.0.0.1:{echo}"), true).as_bytes());
    let head = read_head(&mut client);
    assert!(head.starts_with("HTTP/1.1 200"), "got: {head}");
    write_all(&client, b"ping");
    assert_eq!(read_exact_n(&mut client, 4), b"ping");
    write_all(&client, b"pong-again");
    assert_eq!(read_exact_n(&mut client, 10), b"pong-again");
    server.shutdown();
}

#[test]
fn connect_without_token_gets_407() {
    let echo = spawn_echo();
    let server = ProxyServer::start(base_cfg()).unwrap();
    let mut client = client_to(server.local_addr());
    write_all(&client, connect_line(&format!("127.0.0.1:{echo}"), false).as_bytes());
    let head = read_head(&mut client);
    assert!(head.starts_with("HTTP/1.1 407"), "got: {head}");
    assert!(head.contains("Proxy-Authenticate: Basic"), "got: {head}");
    server.shutdown();
}

#[test]
fn connect_denied_host_gets_403() {
    let server = ProxyServer::start(base_cfg()).unwrap();
    let mut client = client_to(server.local_addr());
    write_all(&client, connect_line("blocked.example:443", true).as_bytes());
    let mut got = String::new();
    let mut tmp = [0u8; 1024];
    loop {
        match client.read(&mut tmp) {
            Ok(0) | Err(_) => break,
            Ok(n) => got.push_str(&String::from_utf8_lossy(&tmp[..n])),
        }
        if got.contains("is not allowed") {
            break;
        }
    }
    assert!(got.starts_with("HTTP/1.1 403"), "got: {got}");
    assert!(got.contains("host 'blocked.example' is not allowed"), "got: {got}");
    server.shutdown();
}

#[test]
fn connect_denied_port_gets_403() {
    let echo = spawn_echo();
    let mut cfg = base_cfg();
    cfg.policy.allow_ports = vec![80, 443];
    let server = ProxyServer::start(cfg).unwrap();
    let mut client = client_to(server.local_addr());
    write_all(&client, connect_line(&format!("127.0.0.1:{echo}"), true).as_bytes());
    let mut got = String::new();
    let mut tmp = [0u8; 1024];
    loop {
        match client.read(&mut tmp) {
            Ok(0) | Err(_) => break,
            Ok(n) => got.push_str(&String::from_utf8_lossy(&tmp[..n])),
        }
        if got.contains("is not allowed") {
            break;
        }
    }
    assert!(got.starts_with("HTTP/1.1 403"), "got: {got}");
    assert!(got.contains(&format!("port {echo} is not allowed")), "got: {got}");
    server.shutdown();
}

#[test]
fn plain_http_get_is_forwarded() {
    let origin = spawn_origin("hello");
    let server = ProxyServer::start(base_cfg()).unwrap();
    let mut client = client_to(server.local_addr());
    let req = format!(
        "GET http://127.0.0.1:{origin}/x HTTP/1.1\r\nHost: 127.0.0.1:{origin}\r\nProxy-Authorization: {AUTH}\r\n\r\n"
    );
    write_all(&client, req.as_bytes());
    let mut got = String::new();
    let mut tmp = [0u8; 1024];
    loop {
        match client.read(&mut tmp) {
            Ok(0) | Err(_) => break,
            Ok(n) => got.push_str(&String::from_utf8_lossy(&tmp[..n])),
        }
        if got.contains("hello") {
            break;
        }
    }
    assert!(got.starts_with("HTTP/1.1 200 OK"), "got: {got}");
    assert!(got.ends_with("hello"), "got: {got}");
    server.shutdown();
}

#[test]
fn connect_chains_through_upstream_proxy() {
    // Non-loopback target: the always-loopback no_proxy set would (correctly,
    // per the oracle) bypass chaining for 127.0.0.1 targets.
    let up = spawn_fake_upstream();
    let mut cfg = base_cfg();
    cfg.policy.allow_hosts.push("chained.example".to_string());
    cfg.upstream = Some(parse_upstream_proxy(&format!("http://user:pass@127.0.0.1:{}", up.port)).unwrap());
    let server = ProxyServer::start(cfg).unwrap();
    let mut client = client_to(server.local_addr());
    write_all(&client, connect_line("chained.example:443", true).as_bytes());
    let head = read_head(&mut client);
    assert!(head.starts_with("HTTP/1.1 200"), "got: {head}");
    write_all(&client, b"chained");
    assert_eq!(read_exact_n(&mut client, 7), b"chained");
    let seen = wait_until(|| !up.heads.lock().unwrap().is_empty());
    assert!(seen, "upstream proxy never saw a CONNECT");
    let heads = up.heads.lock().unwrap().clone();
    assert!(heads[0].starts_with("CONNECT chained.example:443 HTTP/1.1"), "got: {heads:?}");
    // Upstream credentials from the parsed URL ride along as Basic auth.
    assert!(heads[0].contains("Proxy-Authorization: Basic dXNlcjpwYXNz"), "got: {heads:?}");
    server.shutdown();
}

#[test]
fn upstream_proxy_credentials_are_forwarded() {
    let up = spawn_fake_upstream();
    let mut cfg = base_cfg();
    cfg.policy.allow_hosts.push("chained.example".to_string());
    cfg.upstream = Some(parse_upstream_proxy(&format!("http://user:pass@127.0.0.1:{}", up.port)).unwrap());
    let server = ProxyServer::start(cfg).unwrap();
    let mut client = client_to(server.local_addr());
    write_all(&client, connect_line("chained.example:443", true).as_bytes());
    let head = read_head(&mut client);
    assert!(head.starts_with("HTTP/1.1 200"), "got: {head}");
    assert!(wait_until(|| up.heads.lock().unwrap().len() == 1), "upstream CONNECT missing");
    assert_eq!(up.accepts.load(Ordering::SeqCst), 1);
    server.shutdown();
}

#[test]
fn no_proxy_entry_bypasses_upstream_chain() {
    let echo = spawn_echo();
    let up = spawn_fake_upstream();
    let mut cfg = base_cfg();
    cfg.upstream = Some(parse_upstream_proxy(&format!("http://127.0.0.1:{}", up.port)).unwrap());
    cfg.no_proxy_entries = vec!["127.0.0.1".to_string()];
    let server = ProxyServer::start(cfg).unwrap();
    let mut client = client_to(server.local_addr());
    write_all(&client, connect_line(&format!("127.0.0.1:{echo}"), true).as_bytes());
    let head = read_head(&mut client);
    assert!(head.starts_with("HTTP/1.1 200"), "got: {head}");
    write_all(&client, b"direct");
    assert_eq!(read_exact_n(&mut client, 6), b"direct");
    // Give any (wrongly) chained dial a chance to land before asserting.
    thread::sleep(Duration::from_millis(200));
    assert_eq!(up.accepts.load(Ordering::SeqCst), 0, "no_proxy target must dial direct");
    server.shutdown();
}

#[test]
fn transparent_tproxy_stream_is_tunnelled() {
    let echo = spawn_echo();
    let server = ProxyServer::start(base_cfg()).unwrap();
    // Mux-style injection: a stream that never went through the listener.
    let relay = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut client = TcpStream::connect(relay.local_addr().unwrap()).unwrap();
    client.set_read_timeout(Some(READ_TIMEOUT)).unwrap();
    let injected = relay.accept().unwrap().0;
    server
        .inject_transparent(injected, &format!("tproxy:127.0.0.1:{echo}"))
        .unwrap();
    write_all(&client, b"raw-bytes");
    assert_eq!(read_exact_n(&mut client, 9), b"raw-bytes");
    server.shutdown();
}

#[test]
fn transparent_plain_http_is_forwarded() {
    let origin = spawn_origin("tp");
    let server = ProxyServer::start(base_cfg()).unwrap();
    let relay = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut client = TcpStream::connect(relay.local_addr().unwrap()).unwrap();
    client.set_read_timeout(Some(READ_TIMEOUT)).unwrap();
    let injected = relay.accept().unwrap().0;
    server
        .inject_transparent(injected, &format!("tproxy:127.0.0.1:{origin}"))
        .unwrap();
    write_all(&client, format!("GET /x HTTP/1.1\r\nHost: 127.0.0.1:{origin}\r\n\r\n").as_bytes());
    let mut got = String::new();
    let mut tmp = [0u8; 1024];
    loop {
        match client.read(&mut tmp) {
            Ok(0) | Err(_) => break,
            Ok(n) => got.push_str(&String::from_utf8_lossy(&tmp[..n])),
        }
        if got.contains("tp") {
            break;
        }
    }
    assert!(got.starts_with("HTTP/1.1 200 OK"), "got: {got}");
    server.shutdown();
}

#[test]
fn transparent_denied_host_is_dropped() {
    let server = ProxyServer::start(base_cfg()).unwrap();
    let relay = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut client = TcpStream::connect(relay.local_addr().unwrap()).unwrap();
    client.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
    let injected = relay.accept().unwrap().0;
    server.inject_transparent(injected, "tproxy:denied.example:443").unwrap();
    // Transparent denials tear the stream down (bare destroy; any peeked
    // plaintext nuance is the machine's call). Must reach EOF, not hang.
    let start = std::time::Instant::now();
    let mut buf = [0u8; 64];
    let mut eof = false;
    while start.elapsed() < Duration::from_secs(3) {
        match client.read(&mut buf) {
            Ok(0) => {
                eof = true;
                break;
            }
            Ok(_) => {}
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(_) => {
                eof = true;
                break;
            }
        }
    }
    assert!(eof, "denied transparent stream must be torn down");
    server.shutdown();
}

#[test]
fn graceful_shutdown_drains_and_refuses_new_connections() {
    let echo = spawn_echo();
    let server = ProxyServer::start(base_cfg()).unwrap();
    let addr = server.local_addr();
    let mut client = client_to(addr);
    write_all(&client, connect_line(&format!("127.0.0.1:{echo}"), true).as_bytes());
    let head = read_head(&mut client);
    assert!(head.starts_with("HTTP/1.1 200"), "got: {head}");
    write_all(&client, b"live");
    assert_eq!(read_exact_n(&mut client, 4), b"live");

    server.shutdown();

    // In-flight tunnel was force-stopped: the client sees EOF.
    let mut buf = [0u8; 8];
    let eof = match client.read(&mut buf) {
        Ok(0) | Err(_) => true,
        Ok(_) => false,
    };
    assert!(eof, "tunnel must be torn down by shutdown");
    // The listener is gone: new connections are refused.
    assert!(TcpStream::connect(addr).is_err(), "listener must be closed after shutdown");
}

#[test]
fn inject_rejects_bad_targets_and_stopping() {
    let server = ProxyServer::start(base_cfg()).unwrap();
    let relay = TcpListener::bind("127.0.0.1:0").unwrap();
    let client_side = TcpStream::connect(relay.local_addr().unwrap()).unwrap();
    let injected = relay.accept().unwrap().0;
    drop(client_side);
    assert!(matches!(
        server.inject_transparent(injected, "not-a-tproxy-target"),
        Err(vb_egress_io::InjectError::BadTarget(_))
    ));
    server.shutdown();
    let relay2 = TcpListener::bind("127.0.0.1:0").unwrap();
    let c2 = TcpStream::connect(relay2.local_addr().unwrap()).unwrap();
    let inj2 = relay2.accept().unwrap().0;
    drop(c2);
    assert_eq!(
        server.inject_transparent(inj2, "tproxy:127.0.0.1:80"),
        Err(vb_egress_io::InjectError::Stopping)
    );
}

#[test]
fn connection_limit_rejects_with_503() {
    let echo = spawn_echo();
    let mut cfg = base_cfg();
    cfg.max_connections = 1;
    let server = ProxyServer::start(cfg).unwrap();
    let mut first = client_to(server.local_addr());
    write_all(&first, connect_line(&format!("127.0.0.1:{echo}"), true).as_bytes());
    let head = read_head(&mut first);
    assert!(head.starts_with("HTTP/1.1 200"), "got: {head}");
    let mut second = client_to(server.local_addr());
    write_all(&second, connect_line(&format!("127.0.0.1:{echo}"), true).as_bytes());
    let head2 = read_head(&mut second);
    assert!(head2.starts_with("HTTP/1.1 503"), "got: {head2}");
    server.shutdown();
}

#[test]
fn dial_failure_returns_502() {
    // Nothing listens on this port: the dial fails, the machine answers 502.
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let dead_port = l.local_addr().unwrap().port();
    drop(l);
    let server = ProxyServer::start(base_cfg()).unwrap();
    let mut client = client_to(server.local_addr());
    write_all(&client, connect_line(&format!("127.0.0.1:{dead_port}"), true).as_bytes());
    let head = read_head(&mut client);
    assert!(head.starts_with("HTTP/1.1 502"), "got: {head}");
    server.shutdown();
}

/// C-01: every `tunnel_relay` exit path must report BOTH sides to the
/// machine (`maybe_join` requires client_gone && upstream_gone), or every
/// completed tunnel permanently leaks one admission slot and `max_connections`
/// eventually bricks all egress with 503. With `max_connections = 1`, three
/// sequential tunnels (interleaving client-closes-first and
/// upstream-closes-first) must all succeed with the counter returning to
/// zero between them.
#[test]
fn sequential_tunnels_release_the_admission_slot() {
    // Close-first origins, one connection per tunnel:
    // - client_close_origin: echoes `ok` after one byte, then stays open
    //   until the proxy tears the tunnel down (client-closes-first path);
    // - upstream_close_origin: closes its side immediately after accept
    //   (upstream-closes-first path).
    let spawn_close_origin = |upstream_closes_first: bool| {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        thread::spawn(move || {
            for stream in l.incoming() {
                let Ok(mut stream) = stream else { continue };
                thread::spawn(move || {
                    if upstream_closes_first {
                        // Upstream closes first (UpEvent::Closed path).
                        // No read: the client never sends a handshake byte.
                        let _ = stream.shutdown(std::net::Shutdown::Both);
                    } else {
                        let mut buf = [0u8; 256];
                        let _ = stream.read(&mut buf); // one byte
                        let _ = stream.write_all(b"ok");
                        let mut tmp = [0u8; 64];
                        while let Ok(n) = stream.read(&mut tmp) {
                            if n == 0 {
                                break;
                            }
                        }
                    }
                });
            }
        });
        port
    };
    let client_close_origin = spawn_close_origin(false);
    let upstream_close_origin = spawn_close_origin(true);
    let mut cfg = base_cfg();
    cfg.max_connections = 1;
    let server = ProxyServer::start(cfg).unwrap();

    let run_tunnel = |origin: u16, client_closes_first: bool| {
        let mut client = client_to(server.local_addr());
        write_all(&client, connect_line(&format!("127.0.0.1:{origin}"), true).as_bytes());
        let head = read_head(&mut client);
        assert!(head.starts_with("HTTP/1.1 200"), "tunnel #{origin} rejected: {head}");
        if !client_closes_first {
            // Upstream closes first: the client must see EOF with no body.
            // A short read timeout turns a genuinely missing close into an
            // error (never a false EOF), so only Ok(0) counts.
            client.set_read_timeout(Some(Duration::from_millis(2000))).unwrap();
            let mut buf = [0u8; 64];
            let mut eof = false;
            for _ in 0..30 {
                match client.read(&mut buf) {
                    Ok(0) => {
                        eof = true;
                        break;
                    }
                    Ok(_) => {}
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(50));
                    }
                    Err(_) => break, // connection reset also ends the tunnel
                }
            }
            assert!(eof, "upstream-close tunnel must end with client EOF");
            drop(client);
        } else {
            // Client closes first (the origin echoes `ok` after one byte).
            write_all(&client, b"x");
            assert_eq!(read_exact_n(&mut client, 2), b"ok");
            drop(client);
        }
        // The slot must be released before the next tunnel is attempted.
        assert_eq!(
            wait_until_zero_or_report(&server),
            0,
            "admission slot leaked after tunnel #{origin} completed"
        );
    };

    run_tunnel(client_close_origin, true);
    run_tunnel(upstream_close_origin, false);
    run_tunnel(client_close_origin, true);
    server.shutdown();
}

// ---- C-04 ---- -------------------------------------------------------------

/// C-04: a host containing `@ \ / ? # %` (or whitespace/control chars) must
/// fail closed with 400 BEFORE any dial or secret rewrite. The TS-era URL
/// parser stripped `@` userinfo and treated `\` as a path separator, so
/// `foo@evil.com` / `evil.com\@allowed.com` reached policy as a literal
/// string — and since DNS resolution ignores userinfo, such a target could
/// bypass a `denyHosts: ["evil.com"]` rule.
#[test]
fn forbidden_host_chars_fail_closed_before_dial() {
    let (_, accepts) = spawn_counting_echo();
    let secret = ResolvedSecret {
        env: "TOKEN".to_string(),
        value: "sekret-value".to_string(),
        placeholder: "PSBX-TOKEN".to_string(),
        hosts: vec!["evil.com".to_string()],
    };
    let mut cfg = base_cfg();
    cfg.secrets = vec![secret];
    let server = ProxyServer::start(cfg).unwrap();

    let assert_400 = |request: &str| {
        let mut client = client_to(server.local_addr());
        write_all(&client, request.as_bytes());
        let head = read_head(&mut client);
        assert!(head.starts_with("HTTP/1.1 400"), "expected 400 for {request:?}, got: {head}");
        drop(client);
    };

    // `@`-userinfo smuggling: policy host would be the literal string, the
    // resolution host would be evil.com.
    assert_400("GET http://foo@evil.com/ HTTP/1.1\r\nHost: foo@evil.com\r\n\r\n");
    // Backslash-as-path-separator smuggling (WHATWG treats `\` as `/`).
    assert_400("GET http://evil.com\\allowed.com/ HTTP/1.1\r\nHost: evil.com\\allowed.com\r\n\r\n");
    // Percent-encoding, fragment, query in the authority.
    assert_400("GET http://evil.com%2eallowed.com/ HTTP/1.1\r\nHost: x\r\n\r\n");
    // CONNECT targets get the same gate.
    assert_400("CONNECT foo@evil.com:443 HTTP/1.1\r\nHost: foo@evil.com\r\n\r\n");
    // Control char in the host.
    assert_400("GET http://evil.com\tallowed.com/ HTTP/1.1\r\nHost: x\r\n\r\n");

    // None of the above may reach the origin (no dial → nothing for the
    // secret rewriter to touch).
    thread::sleep(Duration::from_millis(100));
    assert_eq!(
        accepts.load(Ordering::SeqCst),
        0,
        "forbidden-host request reached the origin (dial should never happen)"
    );
    server.shutdown();
}

/// M-01: a `PlaceholderViolation` detected mid-stream on a MULTI-chunk
/// Content-Length body must answer `403 Forbidden`, not be masked by the
/// "client ended before body completed" 502 (the violation leaves
/// `remaining > 0` — the pre-fix code checked the leftover-bytes path
/// first).
#[test]
fn content_length_violation_in_multi_chunk_body_is_403_not_502() {
    let (origin, _) = spawn_counting_echo();
    let secret = ResolvedSecret {
        env: "TOKEN".to_string(),
        value: "sekret-value".to_string(),
        placeholder: "PSBX-TOKEN".to_string(),
        hosts: vec!["evil.example".to_string()], // NOT 127.0.0.1 → violation
    };
    let mut cfg = base_cfg();
    cfg.secrets = vec![secret];
    let server = ProxyServer::start(cfg).unwrap();

    let mut c = client_to(server.local_addr());
    // Declared length exceeds the bytes we send before the response arrives:
    // the violating read (containing the placeholder) never completes the
    // body, so `remaining > 0` holds when the rewriter trips.
    let declared = 9000usize;
    let mut first = format!(
        "POST http://127.0.0.1:{origin}/ HTTP/1.1\r\nHost: 127.0.0.1:{origin}\r\nProxy-Authorization: {AUTH}\r\nContent-Length: {declared}\r\n\r\n"
    )
    .into_bytes();
    first.extend_from_slice(&[b'A'; 4096]);
    write_all(&c, &first);
    thread::sleep(Duration::from_millis(50));
    write_all(&c, &[b'A'; 4096]);
    thread::sleep(Duration::from_millis(50));
    // Third segment: placeholder appears with ~780 declared bytes still
    // outstanding — the rewriter trips on this push with remaining > 0.
    let mut third = b"AAAA".repeat(25);
    third.extend_from_slice(b"PSBX-TOKEN");
    write_all(&c, &third);
    thread::sleep(Duration::from_millis(150));

    // Read the full response (the 403 closes the connection): head + body
    // in one buffer (`read_head` would discard over-read body bytes).
    let mut resp = String::new();
    let mut tmp = [0u8; 1024];
    loop {
        match c.read(&mut tmp) {
            Ok(0) | Err(_) => break,
            Ok(n) => resp.push_str(&String::from_utf8_lossy(&tmp[..n])),
        }
    }
    assert!(resp.starts_with("HTTP/1.1 403"), "violation must be 403, got: {resp}");
    assert!(
        resp.contains("secret placeholder(s) not authorized"),
        "403 body must name the violation, got: {resp}"
    );
    server.shutdown();
}

// ---- M-02 ---- ------------------------------------------------------------

/// R2-M02: the transparent plain-HTTP head read carries ONE whole-head
/// deadline. A client dripping one byte per read (every read inside the old
/// per-read 15 s window) must still be closed at the whole-head bound; the
/// session (and its admission slot) cannot be held open indefinitely by a
/// trickling peer.
#[test]
fn transparent_trickling_client_closed_by_whole_head_deadline() {
    let (origin, _) = spawn_counting_echo();
    let server = ProxyServer::start(base_cfg()).unwrap();
    let mut c = inject(&server, &format!("tproxy:127.0.0.1:{origin}"));
    // Read probes must not block for inject()'s 5 s default: 2 s keeps each
    // probe tight while still well under the drip interval.
    c.set_read_timeout(Some(Duration::from_secs(2))).unwrap();

    // Enough for the peek to dispatch plain HTTP ("GET " + "/" prefix),
    // never a complete head.
    write_all(&c, b"GET /x HTT");

    let start = std::time::Instant::now();
    let mut closed = false;
    while start.elapsed() < Duration::from_secs(30) && !closed {
        thread::sleep(Duration::from_secs(5));
        // Keep the head "alive" (never completing it). A write error just
        // means the server already closed on us.
        if c.write_all(b"P").is_err() {
            closed = true;
            break;
        }
        // A closed socket answers the next read immediately (a local read
        // timeout only means the server is STILL waiting for head bytes).
        let mut tmp = [0u8; 16];
        match c.read(&mut tmp) {
            Ok(0) => closed = true,
            Ok(_) => {}
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut => {}
            Err(_) => closed = true,
        }
    }
    let elapsed = start.elapsed();
    assert!(closed, "trickling head never released the session");
    assert!(
        elapsed >= Duration::from_secs(12),
        "closed too early ({elapsed:?}) — before the whole-head deadline"
    );
    assert!(
        elapsed < Duration::from_secs(30),
        "closed too late ({elapsed:?}) — whole-head deadline missed"
    );
    server.shutdown();
}

// ---- M-03 ---- ------------------------------------------------------------

/// R2-M03: unsupported request framing must be refused BEFORE any dial —
/// a non-chunked `Transfer-Encoding` is 501, and `Transfer-Encoding:
/// chunked` + `Content-Length` is a 400 conflict (RFC 7230 §3.3.3). The
/// origin must never see an accept.
#[test]
fn unsupported_transfer_encoding_and_cl_conflict_rejected_before_dial() {
    let origin = spawn_recording_origin();
    let server = ProxyServer::start(base_cfg()).unwrap();

    // Non-chunked Transfer-Encoding → 501 (explicit path).
    let mut c = client_to(server.local_addr());
    write_all(
        &c,
        format!(
            "POST http://127.0.0.1:{port}/x HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nTransfer-Encoding: gzip\r\nProxy-Authorization: {AUTH}\r\n\r\n",
            port = origin.port
        )
        .as_bytes(),
    );
    let head = read_head(&mut c);
    assert!(head.starts_with("HTTP/1.1 501"), "non-chunked TE must 501, got: {head}");
    drop(c);

    // Transfer-Encoding: chunked + Content-Length → 400 (explicit path).
    let mut c = client_to(server.local_addr());
    write_all(
        &c,
        format!(
            "POST http://127.0.0.1:{port}/x HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nTransfer-Encoding: chunked\r\nContent-Length: 4\r\nProxy-Authorization: {AUTH}\r\n\r\n",
            port = origin.port
        )
        .as_bytes(),
    );
    let head = read_head(&mut c);
    assert!(head.starts_with("HTTP/1.1 400"), "TE+CL must 400, got: {head}");
    drop(c);

    // Same conflict on the transparent (tproxy) path.
    let mut t = inject(&server, &format!("tproxy:127.0.0.1:{}", origin.port));
    t.write_all(b"POST /x HTTP/1.1\r\nHost: 127.0.0.1\r\nTransfer-Encoding: chunked\r\nContent-Length: 4\r\n\r\n")
        .unwrap();
    let head = read_head(&mut t);
    assert!(head.starts_with("HTTP/1.1 400"), "transparent TE+CL must 400, got: {head}");
    drop(t);

    thread::sleep(Duration::from_millis(150));
    assert_eq!(
        origin.accepts.load(Ordering::SeqCst),
        0,
        "rejected framing reached the origin"
    );
    server.shutdown();
}

/// R2-M03: a request WITHOUT `Host:` gets one synthesized from the target
/// authority — with the non-default port kept (the default-port omission
/// is unit-tested in `forward::m03_tests`).
#[test]
fn synthesized_host_carries_the_authority_port() {
    let origin = spawn_recording_origin();
    let server = ProxyServer::start(base_cfg()).unwrap();
    let mut c = client_to(server.local_addr());
    write_all(
        &c,
        format!(
            "GET http://127.0.0.1:{port}/ HTTP/1.1\r\nProxy-Authorization: {AUTH}\r\n\r\n",
            port = origin.port
        )
        .as_bytes(),
    );
    let _ = read_to_eof(&mut c);
    let reqs = origin.requests.lock().unwrap();
    assert_eq!(reqs.len(), 1, "origin saw exactly one request");
    let head = reqs[0].0.to_ascii_lowercase();
    assert!(
        head.contains(&format!("host: 127.0.0.1:{}", origin.port)),
        "synthesized Host must carry the non-default port, got: {head}"
    );
    server.shutdown();
}

// ---- H-01 ---- -------------------------------------------------------------

/// R2-H01: duplicate `Host:` headers are malformed (RFC 7230 §5.4) and must
/// be 400 before any routing; and the explicit H-04 host-mismatch gate must
/// run AFTER Proxy-Authorization so unauthenticated clients cannot probe
/// host policy (they get 407, not 403).
#[test]
fn duplicate_host_headers_rejected_and_host_policy_not_probed() {
    let (origin, accepts) = spawn_counting_echo();
    let server = ProxyServer::start(base_cfg()).unwrap();
    let auth = |h: String| format!("{h}\r\nProxy-Authorization: {AUTH}\r\n\r\n");

    // Duplicate Host: → 400 across every explicit shape.
    // Absolute-form target.
    let mut client = client_to(server.local_addr());
    write_all(
        &client,
        auth(format!(
            "GET http://127.0.0.1:{origin}/x HTTP/1.1\r\nHost: a.example\r\nHost: b.example"
        ))
        .as_bytes(),
    );
    let head = read_head(&mut client);
    assert!(head.starts_with("HTTP/1.1 400"), "absolute-form dup Host: got: {head}");
    drop(client);

    // Origin-form target.
    let mut client = client_to(server.local_addr());
    write_all(
        &client,
        auth("GET /x HTTP/1.1\r\nHost: a.example\r\nHost: b.example".to_string()).as_bytes(),
    );
    let head = read_head(&mut client);
    assert!(head.starts_with("HTTP/1.1 400"), "origin-form dup Host: got: {head}");
    drop(client);

    // CONNECT target.
    let mut client = client_to(server.local_addr());
    write_all(
        &client,
        format!("CONNECT 127.0.0.1:{origin} HTTP/1.1\r\nHost: a.example\r\nHost: b.example\r\nProxy-Authorization: {AUTH}\r\n\r\n").as_bytes(),
    );
    let head = read_head(&mut client);
    assert!(head.starts_with("HTTP/1.1 400"), "CONNECT dup Host: got: {head}");
    drop(client);

    // Transparent (tproxy) plain-HTTP path.
    let mut client = inject(&server, &format!("tproxy:127.0.0.1:{origin}"));
    client
        .write_all("GET /x HTTP/1.1\r\nHost: a.example\r\nHost: b.example\r\n\r\n".to_string().as_bytes())
        .unwrap();
    let head = read_head(&mut client);
    assert!(head.starts_with("HTTP/1.1 400"), "transparent dup Host: got: {head}");
    drop(client);

    // None of the duplicate-host requests may dial.
    thread::sleep(Duration::from_millis(100));
    assert_eq!(
        accepts.load(Ordering::SeqCst),
        0,
        "duplicate-Host request reached the origin"
    );

    // H-04 ordering: no credentials → 407 (never 403, so host policy cannot
    // be probed unauthenticated)…
    let mut client = client_to(server.local_addr());
    write_all(
        &client,
        format!("GET http://127.0.0.1:{origin}/x HTTP/1.1\r\nHost: blocked.example\r\n\r\n").as_bytes(),
    );
    let head = read_head(&mut client);
    assert!(
        head.starts_with("HTTP/1.1 407"),
        "unauthenticated host probe must get 407, got: {head}"
    );
    drop(client);

    // …and with valid credentials the mismatched Host: is refused 403.
    let mut client = client_to(server.local_addr());
    write_all(
        &client,
        format!("GET http://127.0.0.1:{origin}/x HTTP/1.1\r\nHost: blocked.example\r\nProxy-Authorization: {AUTH}\r\n\r\n").as_bytes(),
    );
    let head = read_head(&mut client);
    assert!(head.starts_with("HTTP/1.1 403"), "authenticated mismatched Host: got: {head}");
    drop(client);

    assert_eq!(
        accepts.load(Ordering::SeqCst),
        0,
        "host-mismatch request reached the origin"
    );
    server.shutdown();
}

// ---- H-03 ---- -------------------------------------------------------------

/// Read until EOF (the proxy writes `Connection: close` responses and ends).
fn read_to_eof(s: &mut TcpStream) -> String {
    let mut got = String::new();
    let mut tmp = [0u8; 1024];
    loop {
        match s.read(&mut tmp) {
            Ok(0) | Err(_) => return got,
            Ok(n) => got.push_str(&String::from_utf8_lossy(&tmp[..n])),
        }
    }
}

fn wait_until_timeout(mut pred: impl FnMut() -> bool, budget: Duration) -> bool {
    let start = std::time::Instant::now();
    while start.elapsed() < budget {
        if pred() {
            return true;
        }
        thread::sleep(Duration::from_millis(100));
    }
    pred()
}

/// Counting echo origin: accepts are observable, so a tick-driven dial
/// (which happens with no client bytes) can be waited on.
fn spawn_counting_echo() -> (u16, Arc<AtomicUsize>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let accepts = Arc::new(AtomicUsize::new(0));
    let t = Arc::clone(&accepts);
    thread::spawn(move || {
        for stream in l.incoming() {
            let Ok(mut stream) = stream else { continue };
            t.fetch_add(1, Ordering::SeqCst);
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
    (port, accepts)
}

/// H-03: admission happens when the socket CONNECTS (TS `trackConnection`),
/// before any request byte arrives. An admitted-but-silent client holds its
/// slot immediately — a second client is refused 503 until the first speaks.
#[test]
fn explicit_connection_admitted_before_any_head_bytes() {
    let echo = spawn_echo();
    let mut cfg = base_cfg();
    cfg.max_connections = 1;
    let server = ProxyServer::start(cfg).unwrap();
    let mut a = client_to(server.local_addr());
    // No bytes written: the connection must already hold the admission slot.
    assert!(
        wait_until(|| server.active_connections() == 1),
        "accepted socket must be admitted before any head bytes"
    );
    // A second client is refused while the admitted one is still silent.
    let mut b = client_to(server.local_addr());
    assert!(
        read_head(&mut b).starts_with("HTTP/1.1 503"),
        "silent admitted client must hold the only slot"
    );
    drop(b);
    // The admitted client still completes a tunnel once it speaks.
    write_all(&a, connect_line(&format!("127.0.0.1:{echo}"), true).as_bytes());
    assert!(read_head(&mut a).starts_with("HTTP/1.1 200"), "idle client must still be served");
    write_all(&a, b"ping");
    assert_eq!(read_exact_n(&mut a, 4), b"ping");
    drop(a);
    server.shutdown();
}

/// H-03 bound: the request-head read off an admitted client is bounded
/// (HEAD_READ_TIMEOUT, 15 s), so a client that connects and never speaks
/// releases its slot instead of occupying the connection budget forever.
#[test]
fn explicit_silent_client_releases_slot_after_head_timeout() {
    let server = ProxyServer::start(base_cfg()).unwrap();
    let a = client_to(server.local_addr());
    assert!(wait_until(|| server.active_connections() == 1), "admitted before head");
    let released = wait_until_timeout(
        || server.active_connections() == 0,
        Duration::from_secs(20),
    );
    assert!(released, "silent client must be joined by the head-read timeout");
    drop(a);
    server.shutdown();
}

/// H-04 (explicit): an absolute-form target must route by the URL host —
/// a mismatched `Host:` header naming an unapproved host fails closed with
/// the standard deny body, before any upstream bytes.
#[test]
fn explicit_spoofed_host_header_blocked_by_policy() {
    let origin = spawn_origin("ok");
    let server = ProxyServer::start(base_cfg()).unwrap();
    // H-01: the host-policy gate runs after Proxy-Authorization — without
    // credentials the probe answer is 407, never 403.
    let mut noauth = client_to(server.local_addr());
    write_all(
        &noauth,
        format!("GET http://127.0.0.1:{origin}/ HTTP/1.1\r\nHost: evil.example\r\n\r\n").as_bytes(),
    );
    let got = read_to_eof(&mut noauth);
    assert!(got.starts_with("HTTP/1.1 407"), "unauthenticated probe must be 407, got: {got}");
    // Authenticated: the mismatched Host is refused 403 before any dial.
    let mut c = client_to(server.local_addr());
    write_all(
        &c,
        format!(
            "GET http://127.0.0.1:{origin}/ HTTP/1.1\r\nHost: evil.example\r\nProxy-Authorization: {AUTH}\r\n\r\n"
        )
        .as_bytes(),
    );
    let got = read_to_eof(&mut c);
    assert!(got.starts_with("HTTP/1.1 403 Forbidden"), "got: {got}");
    assert!(
        got.contains("Egress denied: host 'evil.example' is not allowed"),
        "got: {got}"
    );
    server.shutdown();
}

/// H-04 (explicit, positive): a mismatched Host header naming an ALLOWED
/// host is tolerated — routing stays on the URL authority and the request
/// is forwarded (no header-driven redirection, TS `isIpAddress` deviation).
#[test]
fn explicit_mismatched_allowed_host_header_is_tolerated() {
    let origin = spawn_origin("ok");
    let mut cfg = base_cfg();
    cfg.policy.allow_hosts = vec!["127.0.0.1".to_string(), "mirror.example".to_string()];
    let server = ProxyServer::start(cfg).unwrap();
    let mut c = client_to(server.local_addr());
    write_all(
        &c,
        format!("GET http://127.0.0.1:{origin}/ HTTP/1.1\r\nHost: mirror.example\r\nProxy-Authorization: {AUTH}\r\n\r\n").as_bytes(),
    );
    let got = read_to_eof(&mut c);
    assert!(got.starts_with("HTTP/1.1 200 OK"), "got: {got}");
    assert!(got.contains("ok"), "got: {got}");
    server.shutdown();
}

/// H-04 (transparent): the tproxy target routes — a mismatched `Host:`
/// header naming an unapproved host fails closed with the deny body.
#[test]
fn transparent_spoofed_host_header_blocked_by_policy() {
    let origin = spawn_origin("x");
    let server = ProxyServer::start(base_cfg()).unwrap();
    let relay = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut client = TcpStream::connect(relay.local_addr().unwrap()).unwrap();
    client.set_read_timeout(Some(READ_TIMEOUT)).unwrap();
    let injected = relay.accept().unwrap().0;
    server
        .inject_transparent(injected, &format!("tproxy:127.0.0.1:{origin}"))
        .unwrap();
    // One full head: the peek dispatches plain HTTP, then H-04 blocks the
    // mismatched, unallowed Host header.
    write_all(&client, b"GET / HTTP/1.1\r\nHost: evil.example\r\n\r\n");
    let got = read_to_eof(&mut client);
    assert!(got.starts_with("HTTP/1.1 403 Forbidden"), "got: {got}");
    assert!(
        got.contains("Egress denied: host 'evil.example' is not allowed"),
        "got: {got}"
    );
    drop(client);
    server.shutdown();
}

/// H-04 (transparent, positive): a mismatched Host header naming an ALLOWED
/// host is tolerated and the request is forwarded to the tproxy target.
#[test]
fn transparent_mismatched_allowed_host_header_is_tolerated() {
    let origin = spawn_origin("ok");
    let mut cfg = base_cfg();
    cfg.policy.allow_hosts = vec!["127.0.0.1".to_string(), "mirror.example".to_string()];
    let server = ProxyServer::start(cfg).unwrap();
    let relay = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut client = TcpStream::connect(relay.local_addr().unwrap()).unwrap();
    client.set_read_timeout(Some(READ_TIMEOUT)).unwrap();
    let injected = relay.accept().unwrap().0;
    server
        .inject_transparent(injected, &format!("tproxy:127.0.0.1:{origin}"))
        .unwrap();
    write_all(&client, b"GET / HTTP/1.1\r\nHost: mirror.example\r\n\r\n");
    let got = read_to_eof(&mut client);
    assert!(got.starts_with("HTTP/1.1 200 OK"), "got: {got}");
    assert!(got.contains("ok"), "got: {got}");
    drop(client);
    server.shutdown();
}

/// H-01 end to end: a transparent stream that sends nothing lets the
/// 150 ms peek window lapse; the injected clock's tick (housekeeping beat
/// or the session's own peek-timeout tick) must emit the raw-tunnel dial,
/// the driver must perform it with session attribution, and the tunnel must
/// then relay bytes both ways.
#[test]
fn transparent_peek_timeout_drives_tick_dial() {
    let (echo, accepts) = spawn_counting_echo();
    let server = ProxyServer::start(base_cfg()).unwrap();
    let relay = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut client = TcpStream::connect(relay.local_addr().unwrap()).unwrap();
    client.set_read_timeout(Some(READ_TIMEOUT)).unwrap();
    let injected = relay.accept().unwrap().0;
    server
        .inject_transparent(injected, &format!("tproxy:127.0.0.1:{echo}"))
        .unwrap();
    // No client bytes: the dial must come from the tick path alone.
    assert!(
        wait_until(|| accepts.load(Ordering::SeqCst) == 1),
        "tick must dial the tunnel target after the peek window elapsed"
    );
    // The raw tunnel relays in both directions afterwards.
    write_all(&client, b"post-peek");
    assert_eq!(read_exact_n(&mut client, 9), b"post-peek");
    drop(client);
    server.shutdown();
}

// ---- P11 regression tests (C-08/C-09/C-10/M-01/M-03/M-04) -------------------

/// C-09: an absolute-form target's query string must survive the forward
/// (the old `split_abs_url` truncated at `?`, silently dropping `?q=1`).
#[test]
fn explicit_forward_preserves_query_string() {
    let origin = spawn_recording_origin();
    let server = ProxyServer::start(base_cfg()).unwrap();
    let mut client = client_to(server.local_addr());
    write_all(
        &client,
        format!(
            "GET http://127.0.0.1:{}/search?q=1&x=2 HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nProxy-Authorization: {AUTH}\r\n\r\n",
            origin.port, origin.port
        )
        .as_bytes(),
    );
    let got = read_to_eof(&mut client);
    assert!(got.starts_with("HTTP/1.1 200 OK"), "got: {got}");
    let seen = wait_until(|| !origin.requests.lock().unwrap().is_empty());
    assert!(seen, "origin never saw the request");
    let (head, _) = origin.requests.lock().unwrap().first().unwrap().clone();
    assert_eq!(
        head.lines().next().unwrap(),
        "GET /search?q=1&x=2 HTTP/1.1",
        "query must reach the origin, got: {head}"
    );
    server.shutdown();
}

/// C-08: a request body that arrives in the SAME segment as the head must
/// be re-spliced into the upstream body stream (the old driver dropped the
/// head-over-read bytes and hung on the first body read).
#[test]
fn explicit_forward_splices_body_bytes_that_arrived_with_the_head() {
    let origin = spawn_recording_origin();
    let server = ProxyServer::start(base_cfg()).unwrap();
    let mut client = client_to(server.local_addr());
    let body = b"payload-1234567890".to_vec();
    // ONE write: head + body together — the head read over-reads the body
    // into `rest`.
    write_all(
        &client,
        format!(
            "POST http://127.0.0.1:{}/up HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nProxy-Authorization: {AUTH}\r\nContent-Length: {}\r\n\r\n",
            origin.port,
            origin.port,
            body.len()
        )
        .as_bytes(),
    );
    client.write_all(&body).unwrap();
    client.flush().unwrap();
    let got = read_to_eof(&mut client);
    assert!(got.starts_with("HTTP/1.1 200 OK"), "got: {got}");
    let seen = wait_until(|| !origin.requests.lock().unwrap().is_empty());
    assert!(seen, "origin never saw the request");
    let (head, recorded) = origin.requests.lock().unwrap().first().unwrap().clone();
    assert!(head.starts_with("POST /up HTTP/1.1"), "got: {head}");
    assert_eq!(recorded, body, "origin must receive the complete body");
    server.shutdown();
}

/// C-08 (transparent twin): the peek/head-read body bytes are spliced on
/// the tproxy path too.
#[test]
fn transparent_forward_splices_body_bytes_that_arrived_with_the_head() {
    let origin = spawn_recording_origin();
    let server = ProxyServer::start(base_cfg()).unwrap();
    let relay = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut client = TcpStream::connect(relay.local_addr().unwrap()).unwrap();
    client.set_read_timeout(Some(READ_TIMEOUT)).unwrap();
    let injected = relay.accept().unwrap().0;
    server
        .inject_transparent(injected, &format!("tproxy:127.0.0.1:{}", origin.port))
        .unwrap();
    let body = b"tp-spliced-body".to_vec();
    write_all(
        &client,
        format!(
            "POST /up HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Length: {}\r\n\r\n",
            origin.port,
            body.len()
        )
        .as_bytes(),
    );
    client.write_all(&body).unwrap();
    client.flush().unwrap();
    let got = read_to_eof(&mut client);
    assert!(got.starts_with("HTTP/1.1 200 OK"), "got: {got}");
    let seen = wait_until(|| !origin.requests.lock().unwrap().is_empty());
    assert!(seen, "origin never saw the request");
    let (_head, recorded) = origin.requests.lock().unwrap().first().unwrap().clone();
    assert_eq!(recorded, body, "origin must receive the complete body");
    drop(client);
    server.shutdown();
}

/// C-08 (chunked twin): a guest chunked body is de-framed and re-framed
/// upstream; the origin must see the decoded payload.
#[test]
fn explicit_forward_dechunks_guest_chunked_body() {
    let origin = spawn_recording_origin();
    let server = ProxyServer::start(base_cfg()).unwrap();
    let mut client = client_to(server.local_addr());
    let body = b"chunked-payload-abcdef".to_vec();
    let wire_body = format!(
        "{:x}\r\n{}\r\n{:x}\r\n{}\r\n0\r\nX-Dropped: t\r\n\r\n",
        5,
        String::from_utf8_lossy(&body[..5]),
        body.len() - 5,
        String::from_utf8_lossy(&body[5..])
    );
    write_all(
        &client,
        format!(
            "POST http://127.0.0.1:{}/up HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nProxy-Authorization: {AUTH}\r\nTransfer-Encoding: chunked\r\n\r\n",
            origin.port, origin.port
        )
        .as_bytes(),
    );
    client.write_all(wire_body.as_bytes()).unwrap();
    client.flush().unwrap();
    let got = read_to_eof(&mut client);
    assert!(got.starts_with("HTTP/1.1 200 OK"), "got: {got}");
    let seen = wait_until(|| !origin.requests.lock().unwrap().is_empty());
    assert!(seen, "origin never saw the request");
    let (head, recorded) = origin.requests.lock().unwrap().first().unwrap().clone();
    assert_eq!(recorded, body, "origin must receive the de-chunked payload");
    // The reframed body is still chunked upstream, with the guest's trailer
    // dropped.
    assert!(
        head.to_ascii_lowercase().contains("transfer-encoding: chunked"),
        "must be re-framed chunked upstream, got: {head}"
    );
    assert!(!head.to_ascii_lowercase().contains("x-dropped"), "trailer leaked: {head}");
    server.shutdown();
}

/// M-01: with no `Host:` header, the proxy synthesizes one from the TARGET
/// authority (host:port), so the origin can route and the host never
/// defaults to the listener/dial address.
#[test]
fn explicit_forward_synthesizes_host_from_target_authority() {
    let origin = spawn_recording_origin();
    let server = ProxyServer::start(base_cfg()).unwrap();
    let mut client = client_to(server.local_addr());
    write_all(
        &client,
        format!(
            "GET http://127.0.0.1:{}/x HTTP/1.1\r\nProxy-Authorization: {AUTH}\r\n\r\n",
            origin.port
        )
        .as_bytes(),
    );
    let got = read_to_eof(&mut client);
    assert!(got.starts_with("HTTP/1.1 200 OK"), "got: {got}");
    let seen = wait_until(|| !origin.requests.lock().unwrap().is_empty());
    assert!(seen, "origin never saw the request");
    let (head, _) = origin.requests.lock().unwrap().first().unwrap().clone();
    assert!(
        head.to_ascii_lowercase()
            .contains(&format!("host: 127.0.0.1:{}", origin.port)),
        "synthesized Host must carry the target authority, got: {head}"
    );
    server.shutdown();
}

/// C-10 + M-01 (chained): the upstream proxy's `Proxy-Authorization` is
/// appended AFTER the rewrite gate (which strips proxy headers), and the
/// synthesized `Host:` names the TARGET, never the upstream proxy address.
#[test]
fn chained_forward_appends_upstream_auth_and_synthesizes_target_host() {
    let up = spawn_fake_upstream();
    let mut cfg = base_cfg();
    cfg.policy.allow_hosts.push("chained.example".to_string());
    cfg.upstream = Some(parse_upstream_proxy(&format!("http://user:pass@127.0.0.1:{}", up.port)).unwrap());
    let server = ProxyServer::start(cfg).unwrap();
    let mut client = client_to(server.local_addr());
    // No Host header: the proxy must synthesize `chained.example:80` (the
    // target authority), not the upstream proxy's address.
    write_all(
        &client,
        format!(
            "GET http://chained.example/path?q=1 HTTP/1.1\r\nProxy-Authorization: {AUTH}\r\n\r\n"
        )
        .as_bytes(),
    );
    let got = read_to_eof(&mut client);
    assert!(got.starts_with("HTTP/1.1 200 OK"), "got: {got}");
    assert!(got.contains("chained"), "got: {got}");
    let seen = wait_until(|| !up.heads.lock().unwrap().is_empty());
    assert!(seen, "upstream proxy never saw the request");
    let head = up.heads.lock().unwrap().first().unwrap().clone();
    assert!(
        head.starts_with("GET http://chained.example:80/path?q=1 HTTP/1.1"),
        "absolute-form + query to the chain, got: {head}"
    );
    assert!(
        head.to_ascii_lowercase()
            .contains("proxy-authorization: basic dxnlcjpwyxnz"),
        "upstream credentials must survive the rewrite gate, got: {head}"
    );
    assert!(
        !head.contains(AUTH),
        "the guest's own proxy-authorization must be stripped, got: {head}"
    );
    assert!(
        head.to_ascii_lowercase().contains("host: chained.example"),
        "synthesized Host must be the TARGET authority (M-03: default :80 omitted), got: {head}"
    );
    server.shutdown();
}

/// M-01 (plain path): the forwarded response is sanitized — HSTS/HPKP/
/// Expect-CT stripped on the plain path too — keep-alive framing headers
/// removed, and `Connection: close` injected (one response per relay).
#[test]
fn plain_forward_response_is_sanitized_with_connection_close() {
    let origin = spawn_origin_with_response(
        "HTTP/1.1 200 OK\r\nStrict-Transport-Security: max-age=1\r\nKeep-Alive: timeout=5\r\nProxy-Connection: keep-alive\r\nConnection: keep-alive\r\nContent-Length: 5\r\n\r\nhello",
    );
    let server = ProxyServer::start(base_cfg()).unwrap();
    let mut client = client_to(server.local_addr());
    write_all(
        &client,
        format!(
            "GET http://127.0.0.1:{origin}/ HTTP/1.1\r\nHost: 127.0.0.1:{origin}\r\nProxy-Authorization: {AUTH}\r\n\r\n"
        )
        .as_bytes(),
    );
    let got = read_to_eof(&mut client);
    let lower = got.to_ascii_lowercase();
    assert!(got.starts_with("HTTP/1.1 200 OK"), "got: {got}");
    assert!(lower.contains("connection: close"), "Connection: close must be injected, got: {got}");
    assert!(!lower.contains("strict-transport-security"), "HSTS must be stripped: {got}");
    assert!(!lower.contains("keep-alive"), "keep-alive framing must be stripped: {got}");
    assert!(!lower.contains("proxy-connection"), "proxy-connection must be stripped: {got}");
    assert!(got.ends_with("hello"), "body must be relayed intact, got: {got}");
    server.shutdown();
}

/// M-03: conflicting duplicate Content-Length headers fail closed with 400
/// before any upstream byte (the old driver forwarded them with
/// `has_body = false`).
#[test]
fn conflicting_content_length_is_fail_closed_400() {
    let origin = spawn_recording_origin();
    let server = ProxyServer::start(base_cfg()).unwrap();
    let mut client = client_to(server.local_addr());
    write_all(
        &client,
        format!(
            "POST http://127.0.0.1:{}/ HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nProxy-Authorization: {AUTH}\r\nContent-Length: 5\r\nContent-Length: 7\r\n\r\nhello!?",
            origin.port, origin.port
        )
        .as_bytes(),
    );
    let got = read_to_eof(&mut client);
    assert!(got.starts_with("HTTP/1.1 400 Bad Request"), "got: {got}");
    assert!(got.contains("conflicting content-length"), "got: {got}");
    thread::sleep(Duration::from_millis(200));
    assert_eq!(origin.accepts.load(Ordering::SeqCst), 0, "no upstream may be dialed");
    server.shutdown();
}

/// M-03: a port that overflows u16 in the target must be 400, not silently
/// coerced to the default port.
#[test]
fn port_overflow_in_target_is_400() {
    let origin = spawn_recording_origin();
    let server = ProxyServer::start(base_cfg()).unwrap();
    let mut client = client_to(server.local_addr());
    write_all(
        &client,
        format!(
            "GET http://127.0.0.1:99999/x HTTP/1.1\r\nHost: 127.0.0.1:99999\r\nProxy-Authorization: {AUTH}\r\n\r\n",
        )
        .as_bytes(),
    );
    let got = read_to_eof(&mut client);
    assert!(got.starts_with("HTTP/1.1 400 Bad Request"), "got: {got}");
    assert!(got.contains("invalid port"), "got: {got}");
    thread::sleep(Duration::from_millis(200));
    assert_eq!(origin.accepts.load(Ordering::SeqCst), 0, "no upstream may be dialed");
    server.shutdown();
}

/// M-03: a bare `\r` inside a request/header line must never reach an
/// upstream (the old parser kept it in the header value — an embedded-CRLF
/// smuggling vector). The session fails closed: the connection ends with no
/// response and no upstream accept.
#[test]
fn bare_cr_in_request_head_never_reaches_upstream() {
    let origin = spawn_recording_origin();
    let server = ProxyServer::start(base_cfg()).unwrap();
    let mut client = client_to(server.local_addr());
    write_all(
        &client,
        format!(
            "GET http://127.0.0.1:{}/ HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nX-Bad: a\rb\r\nProxy-Authorization: {AUTH}\r\n\r\n",
            origin.port, origin.port
        )
        .as_bytes(),
    );
    // Half-close: the proxy sees EOF, must not forward anything.
    let _ = client.shutdown(std::net::Shutdown::Write);
    let got = read_to_eof(&mut client);
    assert!(!got.contains("HTTP/1.1 200"), "must not be answered, got: {got:?}");
    thread::sleep(Duration::from_millis(200));
    assert_eq!(origin.accepts.load(Ordering::SeqCst), 0, "no upstream may be dialed");
    server.shutdown();
}

/// M-04 (client→upstream): a tunnel whose upstream read side stalls must
/// not be torn down on momentary backpressure. The old `TokioDuplex::write`
/// destroyed the stream when the 64-frame pump queue filled; the new
/// relay stalls the client reads and waits for the pump to drain, so the
/// full blast still reaches the origin.
#[test]
fn tunnel_survives_slow_upstream_reader() {
    let total = 12 * 1024 * 1024;
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let got = Arc::new(AtomicUsize::new(0));
    let t = Arc::clone(&got);
    let port = l.local_addr().unwrap().port();
    thread::spawn(move || {
        for stream in l.incoming() {
            let Ok(mut stream) = stream else { continue };
            let t = Arc::clone(&t);
            thread::spawn(move || {
                let mut buf = [0u8; 4096];
                loop {
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            t.fetch_add(n, Ordering::SeqCst);
                            // Throttle: ~1.3 MiB/s max — far slower than the
                            // client wants to blast.
                            thread::sleep(Duration::from_millis(3));
                        }
                    }
                }
            });
        }
    });
    let server = ProxyServer::start(base_cfg()).unwrap();
    let mut client = client_to(server.local_addr());
    // The blast can legitimately park the client for seconds behind the
    // stall; give the write side a long timeout.
    client.set_write_timeout(Some(Duration::from_secs(30))).unwrap();
    write_all(&client, connect_line(&format!("127.0.0.1:{port}"), true).as_bytes());
    let head = read_head(&mut client);
    assert!(head.starts_with("HTTP/1.1 200"), "got: {head}");
    let chunk = vec![0xabu8; 64 * 1024];
    let mut sent = 0usize;
    while sent < total {
        let n = (total - sent).min(chunk.len());
        client.write_all(&chunk[..n]).unwrap();
        sent += n;
    }
    // Keep the connection open (closing it would tear the tunnel down by
    // design); poll until the slow origin has consumed everything.
    let drained = wait_until_timeout(
        || got.load(Ordering::SeqCst) >= total,
        Duration::from_secs(60),
    );
    assert!(drained, "origin received {}/{} bytes; the tunnel must not be torn down on backpressure", got.load(Ordering::SeqCst), total);
    drop(client);
    server.shutdown();
}

/// M-04 (upstream→client): the mirror direction — the client is not reading
/// while the upstream blasts; the relay stalls upstream consumption instead
/// of destroying the tunnel, and the client still receives every byte once
/// it starts reading.
#[test]
fn tunnel_survives_slow_client_reader() {
    let total = 12 * 1024 * 1024;
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    thread::spawn(move || {
        for stream in l.incoming() {
            let Ok(mut stream) = stream else { continue };
            thread::spawn(move || {
                let chunk = vec![0x42u8; 64 * 1024];
                let mut sent = 0usize;
                while sent < total {
                    match stream.write_all(&chunk) {
                        Ok(()) => sent += chunk.len(),
                        Err(_) => return,
                    }
                }
                let _ = stream.shutdown(std::net::Shutdown::Write);
                // Drain until the peer closes.
                let mut buf = [0u8; 4096];
                while stream.read(&mut buf).is_ok() {}
            });
        }
    });
    let server = ProxyServer::start(base_cfg()).unwrap();
    let mut client = client_to(server.local_addr());
    write_all(&client, connect_line(&format!("127.0.0.1:{port}"), true).as_bytes());
    let head = read_head(&mut client);
    assert!(head.starts_with("HTTP/1.1 200"), "got: {head}");
    // Don't read for a while: the client-side pump queue saturates and the
    // old driver destroyed the tunnel.
    thread::sleep(Duration::from_millis(300));
    let mut got = 0usize;
    let mut buf = [0u8; 64 * 1024];
    loop {
        match client.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => got += n,
        }
        if got >= total {
            break;
        }
    }
    assert_eq!(got, total, "client must receive the full blast, not an early EOF");
    drop(client);
    server.shutdown();
}

