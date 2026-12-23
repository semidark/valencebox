//! Loopback end-to-end tests: real sockets, real HTTP/1.1 bytes, the whole
//! pipeline (tokio listener → codec → policy → ShareFs → wire response).
//!
//! Every test drives the server over `127.0.0.1` with raw request bytes —
//! the same shape davfs2 sends (`use_expect100 0`, `use_locks 0`, Basic
//! auth with the share token). The guest mount itself is a separate,
//! VM-level concern (documented gap in the crate docs).

use std::net::SocketAddr;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use vb_share::auth::basic_authorization_value;
use vb_share::config::{ShareConfig, ShareToken};
use vb_share_http::{ShareHttp, ShareHttpServer, load_share_config};

/// The fixture token the pure crates use (32 lowercase hex chars).
const TOKEN: &str = "0123456789abcdef0123456789abcdef";

/// `Basic base64("valence:" + TOKEN)` — the credential davfs2 sends.
fn auth_header() -> String {
    basic_authorization_value("valence", TOKEN)
}

fn config() -> ShareConfig {
    ShareConfig::new(0, ShareToken::parse(TOKEN).expect("fixture token"))
}

/// Bind a server on an OS-assigned loopback port.
async fn spawn_server() -> (SocketAddr, ShareHttpServer) {
    let server = ShareHttp::new(config()).bind("127.0.0.1:0").await.expect("bind");
    let addr = server.local_addr();
    (addr, server)
}

/// Build a raw HTTP/1.1 request. Always carries `Connection: close` so the
/// one-shot helper below can read to EOF (keep-alive has its own test).
fn raw(method: &str, target: &str, authorization: Option<&str>, body: &[u8]) -> Vec<u8> {
    let mut out = format!("{method} {target} HTTP/1.1\r\nHost: 127.0.0.1\r\n").into_bytes();
    if let Some(authorization) = authorization {
        out.extend_from_slice(format!("Authorization: {authorization}\r\n").as_bytes());
    }
    out.extend_from_slice(b"Connection: close\r\n");
    if body.is_empty() {
        out.extend_from_slice(b"\r\n");
    } else {
        out.extend_from_slice(format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes());
        out.extend_from_slice(body);
    }
    out
}

/// An authenticated request with the fixture credential.
fn authed(method: &str, target: &str, body: &[u8]) -> Vec<u8> {
    raw(method, target, Some(&auth_header()), body)
}

/// A parsed HTTP response (status line + headers + body bytes).
struct ParsedResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl ParsedResponse {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// Split a wire response into status + headers + body.
fn parse_response(bytes: &[u8]) -> ParsedResponse {
    let head_end = bytes
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("response head terminator");
    let head = String::from_utf8(bytes[..head_end].to_vec()).expect("ascii head");
    let mut lines = head.lines();
    let status_line = lines.next().expect("status line");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse::<u16>()
        .expect("numeric status");
    let headers = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_string(), value.trim().to_string()))
        .collect();
    ParsedResponse { status, headers, body: bytes[head_end + 4..].to_vec() }
}

/// One-shot request/response: fresh connection, request, read until the
/// server closes (every `raw` request says `Connection: close`).
async fn one_shot(addr: SocketAddr, request: &[u8]) -> ParsedResponse {
    let mut stream = TcpStream::connect(addr).await.expect("connect");
    stream.write_all(request).await.expect("write request");
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes).await.expect("read response");
    parse_response(&bytes)
}

/// Read one response off a live (keep-alive) connection: head up to the
/// blank line, then `Content-Length` bytes of body (none when absent).
async fn read_response(stream: &mut TcpStream) -> ParsedResponse {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        let n = stream.read(&mut byte).await.expect("read head");
        assert_ne!(n, 0, "connection closed mid-head");
        head.extend_from_slice(&byte[..n]);
    }
    let text = String::from_utf8(head).expect("head is ascii");
    let mut lines = text.lines();
    let status = lines
        .next()
        .expect("status line")
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse::<u16>()
        .expect("numeric status");
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_string(), value.trim().to_string()))
        .collect();
    let content_length = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.parse::<usize>().ok());
    let mut body = Vec::new();
    if let Some(len) = content_length {
        body.resize(len, 0);
        stream.read_exact(&mut body).await.expect("body");
    }
    ParsedResponse { status, headers, body }
}

// ---- authentication ----

#[tokio::test]
async fn unauthenticated_get_is_401_with_challenge() {
    let (addr, _server) = spawn_server().await;
    let resp = one_shot(addr, &raw("GET", "/", None, &[])).await;
    assert_eq!(resp.status, 401);
    let challenge = resp.header("WWW-Authenticate").expect("401 carries the challenge");
    assert!(challenge.contains(r#"Basic realm="ValenceBox Workspace""#), "{challenge}");
}

#[tokio::test]
async fn wrong_password_and_wrong_user_are_401() {
    let (addr, _server) = spawn_server().await;
    let wrong_password = basic_authorization_value("valence", "ffffffffffffffffffffffffffffffff");
    let wrong_user = basic_authorization_value("mallory", TOKEN);
    for authorization in [&wrong_password, &wrong_user] {
        let resp = one_shot(addr, &raw("GET", "/", Some(authorization), &[])).await;
        assert_eq!(resp.status, 401, "authorization {authorization}");
    }
    // …and the real credential gets through (207, not 401).
    let propfind = format!(
        "PROPFIND / HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: {}\r\nDepth: 0\r\nConnection: close\r\n\r\n",
        auth_header()
    );
    let resp = one_shot(addr, propfind.as_bytes()).await;
    assert_eq!(resp.status, 207);
}

// ---- CRUD round trips ----

#[tokio::test]
async fn put_create_then_get_round_trip() {
    let (addr, _server) = spawn_server().await;
    // PUT create → 201.
    let resp = one_shot(addr, &authed("PUT", "/hello.txt", b"hello world")).await;
    assert_eq!(resp.status, 201);
    // GET → 200 + the bytes.
    let resp = one_shot(addr, &authed("GET", "/hello.txt", &[])).await;
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body, b"hello world");
    // HEAD → 200, no body.
    let resp = one_shot(addr, &authed("HEAD", "/hello.txt", &[])).await;
    assert_eq!(resp.status, 200);
    assert!(resp.body.is_empty());
    // PUT overwrite → 204.
    let resp = one_shot(addr, &authed("PUT", "/hello.txt", b"v2")).await;
    assert_eq!(resp.status, 204);
    let resp = one_shot(addr, &authed("GET", "/hello.txt", &[])).await;
    assert_eq!(resp.body, b"v2");
}

#[tokio::test]
async fn get_missing_is_404() {
    let (addr, _server) = spawn_server().await;
    let resp = one_shot(addr, &authed("GET", "/nope.txt", &[])).await;
    assert_eq!(resp.status, 404);
}

#[tokio::test]
async fn mkcol_collection_semantics() {
    let (addr, _server) = spawn_server().await;
    // MKCOL → 201.
    let resp = one_shot(addr, &authed("MKCOL", "/dir", &[])).await;
    assert_eq!(resp.status, 201);
    // GET of a collection → 204 (no body, no Content-Length).
    let resp = one_shot(addr, &authed("GET", "/dir", &[])).await;
    assert_eq!(resp.status, 204);
    assert!(resp.body.is_empty());
    assert!(resp.header("Content-Length").is_none(), "204 must not carry Content-Length");
    // MKCOL over an existing resource → 405 (ResourceExistsError, per the
    // catchErrors table).
    let resp = one_shot(addr, &authed("MKCOL", "/dir", &[])).await;
    assert_eq!(resp.status, 405);
}

#[tokio::test]
async fn mkcol_with_body_is_415() {
    let (addr, _server) = spawn_server().await;
    let resp = one_shot(addr, &authed("MKCOL", "/dir", b"<xml/>")).await;
    assert_eq!(resp.status, 415);
}

#[tokio::test]
async fn delete_round_trip() {
    let (addr, _server) = spawn_server().await;
    assert_eq!(one_shot(addr, &authed("PUT", "/gone.txt", b"x")).await.status, 201);
    // DELETE → 204.
    let resp = one_shot(addr, &authed("DELETE", "/gone.txt", &[])).await;
    assert_eq!(resp.status, 204);
    // Gone → 404.
    let resp = one_shot(addr, &authed("DELETE", "/gone.txt", &[])).await;
    assert_eq!(resp.status, 404);
}

// ---- PROPFIND / OPTIONS ----

#[tokio::test]
async fn propfind_is_207_multistatus() {
    let (addr, _server) = spawn_server().await;
    assert_eq!(one_shot(addr, &authed("MKCOL", "/projects", &[])).await.status, 201);
    assert_eq!(one_shot(addr, &authed("PUT", "/projects/plan.txt", b"the plan")).await.status, 201);

    let propfind = format!(
        "PROPFIND /projects HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: {}\r\nDepth: 1\r\nConnection: close\r\n\r\n",
        auth_header()
    );
    let resp = one_shot(addr, propfind.as_bytes()).await;
    assert_eq!(resp.status, 207);
    assert!(resp.header("Content-Type").is_some());
    let body = String::from_utf8(resp.body).expect("utf8 xml");
    assert!(body.contains("<multistatus"), "{body}");
    assert!(body.contains("<href>/projects/</href>"), "{body}");
    assert!(body.contains("<href>/projects/plan.txt</href>"), "{body}");
    assert!(body.contains("<collection/>"), "{body}");
}

#[tokio::test]
async fn options_is_200_without_auth() {
    let (addr, _server) = spawn_server().await;
    // davfs2 probes OPTIONS before it has credentials (policy: exempt).
    let resp = one_shot(addr, &raw("OPTIONS", "/", None, &[])).await;
    assert_eq!(resp.status, 200);
}

// ---- codec / connection behavior ----

#[tokio::test]
async fn malformed_request_is_400_and_closes() {
    let (addr, _server) = spawn_server().await;
    // A broken head: the codec refuses, the server answers 400 and closes
    // (read_to_end completing proves the close).
    let resp = one_shot(addr, b"GARBAGE NOT HTTP\r\n\r\n").await;
    assert_eq!(resp.status, 400);
}

#[tokio::test]
async fn idle_timeout_closes_silent_connections() {
    let server = ShareHttp::new(config())
        .with_idle_timeout(Duration::from_millis(50))
        .bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = server.local_addr();
    let mut stream = TcpStream::connect(addr).await.expect("connect");
    // Send nothing: the idle deadline must close the connection.
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes).await.expect("read");
    assert!(bytes.is_empty(), "server must close silent connections, got {bytes:?}");
}

#[tokio::test]
async fn keepalive_serves_multiple_requests_on_one_connection() {
    let (addr, _server) = spawn_server().await;
    let mut stream = TcpStream::connect(addr).await.expect("connect");
    // HTTP/1.1 without `Connection: close` → keep-alive.
    let put = format!(
        "PUT /keep.txt HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: {}\r\nContent-Length: 7\r\n\r\ncontent",
        auth_header()
    );
    stream.write_all(put.as_bytes()).await.expect("write PUT");
    let resp = read_response(&mut stream).await;
    assert_eq!(resp.status, 201);

    let get = format!(
        "GET /keep.txt HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: {}\r\n\r\n",
        auth_header()
    );
    stream.write_all(get.as_bytes()).await.expect("write GET");
    let resp = read_response(&mut stream).await;
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body, b"content");
}

#[tokio::test]
async fn concurrent_requests_are_served() {
    let (addr, _server) = spawn_server().await;
    let mut handles = Vec::new();
    for index in 0..8usize {
        let request = authed("PUT", &format!("/file{index}.txt"), format!("body {index}").as_bytes());
        handles.push(tokio::spawn(async move { one_shot(addr, &request).await }));
    }
    for (index, handle) in handles.into_iter().enumerate() {
        let resp = handle.await.expect("task");
        assert_eq!(resp.status, 201, "file{index}");
    }
}

// ---- lifecycle / config ----

#[tokio::test]
async fn graceful_shutdown_stops_listening() {
    let (addr, server) = spawn_server().await;
    // The server serves at least one request…
    assert_eq!(one_shot(addr, &raw("GET", "/", None, &[])).await.status, 401);
    // …then shuts down gracefully: the listener is closed afterwards.
    server.shutdown().await;
    let err = TcpStream::connect(addr).await.expect_err("listener is closed");
    assert!(matches!(err.kind(), std::io::ErrorKind::ConnectionRefused), "got {err:?}");
}

#[tokio::test]
async fn config_loads_from_fw_cfg_payload() {
    // The exact fw_cfg payload shape the host writes (`spec.ts`
    // `shareConfigPayload`), loaded through the crate's single call site.
    let cfg = load_share_config(&format!(r#"{{"port":0,"token":"{TOKEN}"}}"#)).expect("payload");
    let server = ShareHttp::new(cfg).bind("127.0.0.1:0").await.expect("bind");
    let resp = one_shot(server.local_addr(), &raw("GET", "/", None, &[])).await;
    assert_eq!(resp.status, 401);
}