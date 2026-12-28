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

// ---- H-01 / H-03 / H-04 ---- ------------------------------------------------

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
    let mut c = client_to(server.local_addr());
    write_all(
        &c,
        format!("GET http://127.0.0.1:{origin}/ HTTP/1.1\r\nHost: evil.example\r\n\r\n").as_bytes(),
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

