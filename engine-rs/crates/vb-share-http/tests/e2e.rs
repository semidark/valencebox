//! Loopback end-to-end tests: real sockets, real HTTP/1.1 bytes, the whole
//! pipeline (tokio listener → codec → policy → ShareFs → wire response).
//!
//! Every test drives the server over `127.0.0.1` with raw request bytes —
//! the same shape davfs2 sends (`use_expect100 0`, `use_locks 0`, Basic
//! auth with the share token). The guest mount itself is a separate,
//! VM-level concern (documented gap in the crate docs).

use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use vb_share::auth::basic_authorization_value;
use vb_share::config::{ShareConfig, ShareToken};
use vb_share_fs::DiskStore;
use vb_share_http::{ShareHttp, ShareHttpServer, load_share_config, MAX_BODY_BYTES};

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

/// A unique temp dir removed on drop (test hygiene; mirrors store_parity).
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "vb-share-http-e2e-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

// ---- H3: body cap + streamed file I/O (review findings-w5 F2) ----

#[tokio::test]
async fn oversized_put_is_413_and_nothing_is_written() {
    let (addr, _server) = spawn_server().await;
    // Declared body one byte over the cap: the codec refuses at head parse,
    // before a single body byte is buffered; the server answers 413 + close.
    let request = format!(
        "PUT /too-big.bin HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        auth_header(),
        MAX_BODY_BYTES + 1
    );
    let resp = one_shot(addr, request.as_bytes()).await;
    assert_eq!(resp.status, 413, "over-cap declared body");
    // Refused before any bytes were accepted: nothing was created.
    let resp = one_shot(addr, &authed("GET", "/too-big.bin", &[])).await;
    assert_eq!(resp.status, 404);
}

#[tokio::test]
async fn large_get_streams_out_of_the_disk_store() {
    // A file bigger than the request-body cap is served in full: GET bodies
    // stream in bounded chunks (never capped, never materialized whole —
    // the open_read path H3 wires).
    let tmp = TempDir::new("h3-stream");
    let size = MAX_BODY_BYTES + 4096;
    let pattern: Vec<u8> = (0..size as u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(tmp.path().join("big.bin"), &pattern).expect("seed 64 MiB+ file");
    let server = ShareHttp::new(config())
        .with_store(DiskStore::new(tmp.path().to_path_buf()))
        .bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = server.local_addr();
    let resp = one_shot(addr, &authed("GET", "/big.bin", &[])).await;
    assert_eq!(resp.status, 200);
    assert_eq!(
        resp.header("Content-Length"),
        Some(size.to_string().as_str()),
        "Content-Length is the store-reported size"
    );
    assert_eq!(resp.body, pattern, "the full file arrives intact");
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
async fn mkcol_body_checks_run_after_auth_and_parent_checks() {
    // W5-F7: the oracle's order is auth → parent → body. An unauthenticated
    // MKCOL+body must be 401 (never a 415 auth-state leak), and a missing
    // parent keeps its 409 even with a body — only a would-be 201 becomes
    // the 415.
    let (addr, _server) = spawn_server().await;
    // Auth first: no credentials → 401, whatever the body says.
    let resp = one_shot(addr, &raw("MKCOL", "/dir", None, b"<xml/>")).await;
    assert_eq!(resp.status, 401, "unauthenticated MKCOL+body");
    // Parent before body: /nowhere is not a collection → 409, not 415.
    let resp = one_shot(addr, &authed("MKCOL", "/nowhere/dir", b"<xml/>")).await;
    assert_eq!(resp.status, 409, "parent-missing MKCOL+body");
    // A non-blank body on a would-succeed MKCOL is the 415…
    let resp = one_shot(addr, &authed("MKCOL", "/dir", b"<xml/>")).await;
    assert_eq!(resp.status, 415);
    assert_eq!(one_shot(addr, &authed("GET", "/dir", &[])).await.status, 404, "415 created nothing");
    // …while a whitespace-only body is "no body" (trim semantics): 201.
    let resp = one_shot(addr, &authed("MKCOL", "/dir", b"  \n\t ")).await;
    assert_eq!(resp.status, 201, "whitespace-only body proceeds");
}

#[tokio::test]
async fn path_traversal_is_rejected_or_clamped_inside_the_root() {
    // Port of the oracle's traversal block (`share.test.ts` testTraversal,
    // L10/F12): raw `..` segments are refused outright (400), percent-encoded
    // traversal decodes and CLAMPS to the root — never escapes it — and NUL
    // segments are 400. The security property is wire-visible: an encoded
    // traversal PUT lands under the in-root name (readable back there), and
    // a traversal GET answers from the root's content (200/404), never host
    // files.
    let (addr, _server) = spawn_server().await;

    // Raw (unencoded) traversal must be rejected outright.
    for target in ["/../vb-escape-target.txt", "/subdir/../../vb-escape-target.txt"] {
        let resp = one_shot(addr, &authed("PUT", target, b"escaped")).await;
        assert_eq!(resp.status, 400, "raw traversal PUT {target}");
    }
    let resp = one_shot(addr, &authed("GET", "/../etc/passwd", &[])).await;
    assert_eq!(resp.status, 400, "raw traversal GET");
    assert!(!resp.body.windows(5).any(|w| w == b"root:"), "no host file content leaked");

    // NUL segment (post-decode) is refused.
    let resp = one_shot(addr, &authed("PUT", "/%00", b"x")).await;
    assert_eq!(resp.status, 400, "NUL segment");
    // Overlong UTF-8 encoding of '/' is refused too (matrix: %c0%af → 400).
    let resp = one_shot(addr, &authed("PUT", "/%c0%afetc/passwd", b"x")).await;
    assert_eq!(resp.status, 400, "overlong UTF-8 slash");

    // Seed a resource so clamped GETs resolve inside the root.
    let resp = one_shot(addr, &authed("PUT", "/seeded.txt", b"hello hello")).await;
    assert_eq!(resp.status, 201, "seed");

    // Percent-encoded traversal: decoded and CLAMPED to the root — GET
    // answers the in-root resource (200) or a plain miss (404).
    let resp = one_shot(addr, &authed("GET", "/%2e%2e/seeded.txt", &[])).await;
    assert_eq!(resp.status, 200, "%2e%2e clamps to /seeded.txt");
    assert_eq!(resp.body, b"hello hello");
    let resp = one_shot(addr, &authed("GET", "/..%2f..%2fetc/passwd", &[])).await;
    assert_eq!(resp.status, 404, "clamped outside-root read misses inside the root");
    assert!(!resp.body.windows(5).any(|w| w == b"root:"));

    // Encoded-traversal PUTs: whatever the clamp produces, the file lands
    // under an in-root name and is readable there — nothing can be written
    // outside the root (the oracle asserts only the no-escape property).
    for (target, clamped) in [
        ("/..%2Fvb-escape-target.txt", "/vb-escape-target.txt"),
        ("/%2e%2e/vb-escape-target.txt", "/vb-escape-target.txt"),
        ("/..%2f..%2fetc/passwd", "/etc/passwd"),
    ] {
        let put = one_shot(addr, &authed("PUT", target, b"escaped")).await;
        // The oracle asserts only the no-escape property; in-root outcomes
        // are 201 (create), 204 (overwrite of the alias created above) or
        // 409 (in-root parent missing — e.g. /etc/passwd's /etc).
        assert!([201u16, 204, 409].contains(&put.status), "clamped PUT {target} (got {})", put.status);
        let get = one_shot(addr, &authed("GET", clamped, &[])).await;
        if put.status == 409 {
            assert_eq!(get.status, 404, "missing in-root parent: {clamped} unreadable");
        } else {
            assert_eq!(get.status, 200, "in-root name {clamped} readable");
            assert_eq!(get.body, b"escaped");
        }
    }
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

// ---- MOVE: the unison guest→host publish flow ----

/// A MOVE request with the `Destination` header (and optional `Overwrite`)
/// — the exact shape davfs2/unison produce: absolute-form Destination.
fn move_request(target: &str, destination: &str, overwrite: Option<&str>) -> Vec<u8> {
    let mut out = format!(
        "MOVE {target} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: {}\r\nDestination: {destination}\r\n",
        auth_header()
    )
    .into_bytes();
    if let Some(overwrite) = overwrite {
        out.extend_from_slice(format!("Overwrite: {overwrite}\r\n").as_bytes());
    }
    out.extend_from_slice(b"Connection: close\r\n\r\n");
    out
}

#[tokio::test]
async fn move_publishes_unison_temp_on_the_disk_store() {
    // The defect this closes: unison publishes every guest→host change as
    // PUT `<name>.unison.tmp` + rename → MOVE; a 501 on MOVE made davfs2
    // return EIO. Drive the full flow over real sockets against the real
    // filesystem store, and assert the bytes land on the host.
    let tmp = TempDir::new("move");
    let server = ShareHttp::new(config())
        .with_store(DiskStore::new(tmp.path().to_path_buf()))
        .bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = server.local_addr();

    // MKCOL the directory, then publish a temp file and rename it.
    assert_eq!(one_shot(addr, &authed("MKCOL", "/dir", &[])).await.status, 201);
    assert_eq!(
        one_shot(addr, &authed("PUT", "/dir/file.unison.tmp", b"v1")).await.status,
        201
    );
    let destination = format!("http://127.0.0.1:{}/dir/file", addr.port());
    let resp = one_shot(addr, &move_request("/dir/file.unison.tmp", &destination, None)).await;
    assert_eq!(resp.status, 201, "new destination → 201");
    assert_eq!(resp.header("Location"), Some("/dir/file"), "Location names the destination");
    let resp = one_shot(addr, &authed("GET", "/dir/file", &[])).await;
    assert_eq!((resp.status, resp.body.as_slice()), (200, &b"v1"[..]));
    assert_eq!(one_shot(addr, &authed("GET", "/dir/file.unison.tmp", &[])).await.status, 404);
    // The rename really happened on the host workspace.
    assert_eq!(std::fs::read(tmp.path().join("dir/file")).expect("host file"), b"v1");
    assert!(!tmp.path().join("dir/file.unison.tmp").exists(), "temp is gone from the host");

    // Second publish over the existing file → 204 (replace).
    assert_eq!(
        one_shot(addr, &authed("PUT", "/dir/file.unison.tmp", b"v2")).await.status,
        201
    );
    let resp = one_shot(addr, &move_request("/dir/file.unison.tmp", &destination, None)).await;
    assert_eq!(resp.status, 204, "existing destination replaced → 204");
    assert_eq!(std::fs::read(tmp.path().join("dir/file")).expect("host file"), b"v2");

    // Overwrite: F against the existing file → 412, nothing moves.
    assert_eq!(
        one_shot(addr, &authed("PUT", "/dir/file.unison.tmp", b"v3")).await.status,
        201
    );
    let resp = one_shot(addr, &move_request("/dir/file.unison.tmp", &destination, Some("F"))).await;
    assert_eq!(resp.status, 412, "Overwrite: F + existing destination");
    assert_eq!(std::fs::read(tmp.path().join("dir/file")).expect("untouched"), b"v2");
    assert!(tmp.path().join("dir/file.unison.tmp").exists(), "refused move leaves the temp");

    // Error shapes over the wire: missing source 404, missing Destination 400.
    let resp = one_shot(addr, &move_request("/missing.txt", "/anywhere.txt", None)).await;
    assert_eq!(resp.status, 404);
    let no_destination = format!(
        "MOVE /dir/file HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: {}\r\nConnection: close\r\n\r\n",
        auth_header()
    );
    let resp = one_shot(addr, no_destination.as_bytes()).await;
    assert_eq!(resp.status, 400);
}

// ---- PROPFIND / OPTIONS ----

/// The davfs2 PROPFIND body shape (frozen guest: `D:` prefix + `ns0` alias).
fn davfs2_propfind_body() -> Vec<u8> {
    br#"<?xml version="1.0" encoding="utf-8"?>
<D:propfind xmlns:D="DAV:" xmlns:ns0="DAV:"><D:prop><D:resourcetype/><D:getcontentlength/><D:getlastmodified/></D:prop></D:propfind>"#
        .to_vec()
}

#[tokio::test]
async fn propfind_is_207_multistatus() {
    let (addr, _server) = spawn_server().await;
    assert_eq!(one_shot(addr, &authed("MKCOL", "/projects", &[])).await.status, 201);
    assert_eq!(one_shot(addr, &authed("PUT", "/projects/plan.txt", b"the plan")).await.status, 201);
    // XML-hostile name: percent-encoding (encodeURIComponent semantics)
    // neutralizes `&`/space before the XML writer ever sees them, so hrefs
    // never need entity escaping — the codec escapes defensively anyway.
    assert_eq!(one_shot(addr, &authed("PUT", "/projects/a%26b%20x.txt", b"x")).await.status, 201);

    let propfind = format!(
        "PROPFIND /projects HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: {}\r\nDepth: 1\r\nConnection: close\r\n\r\n",
        auth_header()
    );
    let resp = one_shot(addr, propfind.as_bytes()).await;
    assert_eq!(resp.status, 207);
    assert_eq!(resp.header("Content-Type"), Some("application/xml; charset=utf-8"));
    // No body → allprop: the exact vb-webdav serialization — target first,
    // children in URL order. Files carry getcontentlength (the store knows
    // the size); MemStore PUTs have no clock, so getlastmodified stays
    // unavailable and allprop omits it (the oracle's getAll shape).
    assert_eq!(
        String::from_utf8(resp.body).expect("utf8 xml"),
        r#"<?xml version="1.0" encoding="UTF-8"?><multistatus xmlns="DAV:"><response><href>/projects/</href><propstat><status>HTTP/1.1 200 OK</status><prop><resourcetype><collection/></resourcetype></prop></propstat></response><response><href>/projects/a%26b%20x.txt</href><propstat><status>HTTP/1.1 200 OK</status><prop><getcontentlength>1</getcontentlength><resourcetype/></prop></propstat></response><response><href>/projects/plan.txt</href><propstat><status>HTTP/1.1 200 OK</status><prop><getcontentlength>8</getcontentlength><resourcetype/></prop></propstat></response></multistatus>"#
    );
}

#[tokio::test]
async fn propfind_allprop_body_matches_empty_body() {
    let (addr, _server) = spawn_server().await;
    assert_eq!(one_shot(addr, &authed("MKCOL", "/d", &[])).await.status, 201);
    // Both without a Depth header (→ infinity, empty dir): identical bodies.
    let no_body = one_shot(addr, &authed("PROPFIND", "/d", &[])).await;
    let allprop = one_shot(
        addr,
        &authed("PROPFIND", "/d", b"<D:propfind xmlns:D=\"DAV:\"><D:allprop/></D:propfind>"),
    )
    .await;
    assert_eq!(no_body.status, 207);
    assert_eq!(allprop.status, 207);
    assert_eq!(no_body.body, allprop.body);
}

#[tokio::test]
async fn propfind_davfs2_selection_splits_200_and_404_propstats() {
    let (addr, _server) = spawn_server().await;
    assert_eq!(one_shot(addr, &authed("PUT", "/f.txt", b"hello")).await.status, 201);
    let resp = one_shot(addr, &authed("PROPFIND", "/f.txt", &davfs2_propfind_body())).await;
    assert_eq!(resp.status, 207);
    let body = String::from_utf8(resp.body).expect("utf8 xml");
    // resourcetype and getcontentlength are computable from the entry (the
    // PUT body's size) → one 200 propstat, request order.
    assert!(body.contains(
        "<propstat><status>HTTP/1.1 200 OK</status><prop><resourcetype/><getcontentlength>5</getcontentlength></prop></propstat>"
    ), "{body}");
    // MemStore PUTs carry no clock, so mtime has no data (documented gap) →
    // grouped 404 propstat with the oracle's joined description.
    assert!(body.contains(
        "<propstat><status>HTTP/1.1 404 Not Found</status><responsedescription>The getlastmodified property was not found.</responsedescription><prop><getlastmodified/></prop></propstat>"
    ), "{body}");
}

#[tokio::test]
async fn propfind_propname_lists_names_only() {
    let (addr, _server) = spawn_server().await;
    assert_eq!(one_shot(addr, &authed("MKCOL", "/d", &[])).await.status, 201);
    let body = br#"<?xml version="1.0" encoding="utf-8"?><D:propfind xmlns:D="DAV:"><D:propname/></D:propfind>"#;
    let resp = one_shot(addr, &authed("PROPFIND", "/d", body)).await;
    assert_eq!(resp.status, 207);
    let xml = String::from_utf8(resp.body).expect("utf8 xml");
    // Names only: empty <resourcetype/>, never a <collection/> value.
    assert!(xml.contains("<prop><resourcetype/></prop>"), "{xml}");
    assert!(!xml.contains("<collection/>"), "{xml}");
}

#[tokio::test]
async fn propfind_malformed_body_is_400() {
    let (addr, _server) = spawn_server().await;
    assert_eq!(one_shot(addr, &authed("MKCOL", "/d", &[])).await.status, 201);
    // Well-formed XML, wrong root: the codec's oracle-exact refusal.
    let resp = one_shot(addr, &authed("PROPFIND", "/d", b"<D:findprop xmlns:D=\"DAV:\"/>")).await;
    assert_eq!(resp.status, 400);
    // A missing target keeps its 404 even with a broken body (the oracle
    // looks the resource up before parsing the body).
    let resp = one_shot(addr, &authed("PROPFIND", "/gone", b"<D:findprop xmlns:D=\"DAV:\"/>")).await;
    assert_eq!(resp.status, 404);
}

#[tokio::test]
async fn options_is_200_without_auth() {
    let (addr, _server) = spawn_server().await;
    // davfs2 probes OPTIONS before it has credentials (policy: exempt).
    let resp = one_shot(addr, &raw("OPTIONS", "/", None, &[])).await;
    assert_eq!(resp.status, 200);
}

// ---- OPTIONS: the davfs2 mount gate (oracle parity) ----
//
// The header set below is the deployed oracle's exact OPTIONS answer, cited
// from `nephele/dist/Methods/OPTIONS.js` (status 200 + `response.set` of
// Cache-Control / Date / Allow / DAV / Content-Length) with the
// `sandbox/src/core/http-share.ts` adapter config: `locks: "disallow"` makes
// `@nephele/adapter-file-system/dist/Adapter.js` `getComplianceClasses`
// return `[]`, so `DAV` is `1, 3` (NOT `1, 3, 2`) and `Allow` carries no
// LOCK/UNLOCK (OPTIONS.js adds them only with class 2). Verified live by
// probing that exact config; the missing headers were the blocker found in
// `engine-rs/review/EVIDENCE-2026-12-24-h2.md` §2 — davfs2 1.7.0 aborts the
// mount ("the server does not support WebDAV") unless the DAV header
// advertises class 1.

/// The oracle's OPTIONS `Allow` list (locks-disallow variant).
const ORACLE_OPTIONS_ALLOW: &str =
    "OPTIONS, GET, HEAD, POST, PUT, DELETE, COPY, MOVE, MKCOL, PROPFIND, PROPPATCH";

/// Assert the wire response carries the oracle's OPTIONS 200 header set.
fn assert_oracle_options_headers(resp: &ParsedResponse, context: &str) {
    assert_eq!(resp.status, 200, "OPTIONS {context}");
    assert_eq!(resp.header("DAV"), Some("1, 3"), "{context}");
    assert_eq!(resp.header("Allow"), Some(ORACLE_OPTIONS_ALLOW), "{context}");
    assert_eq!(resp.header("Cache-Control"), Some("max-age=604800"), "{context}");
    assert_eq!(resp.header("Content-Length"), Some("0"), "{context}");
    assert!(resp.body.is_empty(), "{context}: OPTIONS body is empty");
    // Date: the oracle's `new Date().toUTCString()` IMF-fixdate shape.
    let date = resp.header("Date").expect("the oracle sends Date");
    assert_eq!(date.len(), "Sun, 06 Nov 1994 08:49:37 GMT".len(), "{date}");
    assert!(date.ends_with(" GMT"), "{date}");
}

#[tokio::test]
async fn options_advertises_dav_class_1_for_davfs2() {
    let (addr, _server) = spawn_server().await;
    // Unauthenticated: davfs2 probes before it has credentials (exempt).
    let resp = one_shot(addr, &raw("OPTIONS", "/", None, &[])).await;
    assert_oracle_options_headers(&resp, "/");
    // davfs2's actual check (neon `dav_get_class`): parse the DAV header
    // into a class bitmask and require class 1 — without it, mount.davfs
    // refuses to mount at all.
    let classes: Vec<u8> = resp
        .header("DAV")
        .expect("DAV")
        .split(',')
        .filter_map(|token| token.trim().parse::<u8>().ok())
        .collect();
    assert!(classes.contains(&1), "davfs2 requires DAV class 1, got {:?}", resp.header("DAV"));
    // davfs2 also reads Allow for write capability (neon `dav_allows`).
    let methods: Vec<&str> = resp.header("Allow").expect("Allow").split(',').map(str::trim).collect();
    for required in ["OPTIONS", "GET", "PUT", "DELETE", "MKCOL", "COPY", "MOVE", "PROPFIND", "PROPPATCH"] {
        assert!(methods.contains(&required), "Allow must advertise {required}");
    }
    // LOCK/UNLOCK are NOT advertised (the oracle's adapter has locks
    // disallowed — advertising class 2 without lock support would be a lie).
    assert!(!methods.contains(&"LOCK") && !methods.contains(&"UNLOCK"), "locks disallowed");
}

#[tokio::test]
async fn options_on_any_path_advertises_the_same_headers() {
    // The oracle's OPTIONS never touches the resource: root, collection,
    // file and missing targets all answer the identical 200 set (probed
    // against the deployed config).
    let (addr, _server) = spawn_server().await;
    assert_eq!(one_shot(addr, &authed("MKCOL", "/dir", &[])).await.status, 201);
    assert_eq!(one_shot(addr, &authed("PUT", "/dir/f.txt", b"x")).await.status, 201);
    for target in ["/", "/dir", "/dir/", "/dir/f.txt", "/missing"] {
        let resp = one_shot(addr, &raw("OPTIONS", target, None, &[])).await;
        assert_oracle_options_headers(&resp, target);
    }
}

#[tokio::test]
async fn options_star_advertises_nothing_and_stays_auth_exempt() {
    // The oracle's express never routes `OPTIONS *` (every nephele route is
    // `/{*splat}`, requiring a leading `/`), so it answers a plain 404
    // ("Cannot OPTIONS *") with NO DAV/Allow headers — probed. The native
    // server keeps its documented fail-closed 400 for non-origin-form
    // targets (`vb-share::path::PathError::NotAbsolutePath`); the parity
    // property is that `*` gets no compliance advertisement, and the OPTIONS
    // auth exemption still applies (400, never 401).
    let (addr, _server) = spawn_server().await;
    let resp = one_shot(addr, &raw("OPTIONS", "*", None, &[])).await;
    assert_eq!(resp.status, 400, "fail-closed non-origin-form (oracle: express 404)");
    assert_eq!(resp.header("DAV"), None, "`*` must not advertise DAV");
    assert_eq!(resp.header("Allow"), None, "`*` must not advertise Allow");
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

// ---- H-32 / M-27: streamed-GET hardening regressions ----
//
// The fakes below model what a live host workspace does around a GET: the
// share root is mutated concurrently (unison publishes MOVE/PUT/DELETE while
// a GET streams), and disk reads can be slow. A deterministic in-crate store
// reproduces both without racing a real file.

use std::sync::mpsc;

use vb_sharefs::model::{EntryKind, EntryStat};
use vb_sharefs::path::StorePath;
use vb_sharefs::store::{ShareStore, StoreError};

/// A single-file store whose `open_read` reader delivers a caller-chosen
/// byte count regardless of the size `stat` advertises — the deterministic
/// model of the host truncating (delivered < advertised) or appending
/// (delivered > advertised) while a streamed GET is in flight.
struct DriftStore {
    name: &'static str,
    advertised: u64,
    delivered: usize,
}

impl DriftStore {
    fn new(name: &'static str, advertised: u64, delivered: usize) -> Self {
        Self { name, advertised, delivered }
    }

    fn is_own(&self, path: &StorePath) -> bool {
        path.segments() == [self.name]
    }
}

impl ShareStore for DriftStore {
    fn stat(&self, path: &StorePath) -> Option<EntryStat> {
        self.is_own(path).then_some(EntryStat {
            kind: EntryKind::File,
            size: Some(self.advertised),
            mtime: None,
        })
    }

    fn read(&self, path: &StorePath) -> Result<Vec<u8>, StoreError> {
        if self.is_own(path) {
            Ok(vec![0x5a; self.delivered])
        } else {
            Err(StoreError::NotFound)
        }
    }

    fn open_read(&self, path: &StorePath) -> Result<Box<dyn std::io::Read + Send>, StoreError> {
        if self.is_own(path) {
            Ok(Box::new(std::io::Cursor::new(vec![0x5a; self.delivered])))
        } else {
            Err(StoreError::NotFound)
        }
    }

    fn write_file(&mut self, path: &StorePath, _contents: &[u8]) -> Result<(), StoreError> {
        Err(if self.is_own(path) { StoreError::WrongKind } else { StoreError::ParentMissing })
    }

    fn mkcol(&mut self, path: &StorePath) -> Result<(), StoreError> {
        Err(if self.is_own(path) { StoreError::Exists } else { StoreError::ParentMissing })
    }

    fn delete(&mut self, path: &StorePath) -> Result<(), StoreError> {
        Err(if self.is_own(path) { StoreError::WrongKind } else { StoreError::NotFound })
    }

    fn move_path(&mut self, from: &StorePath, _to: &StorePath) -> Result<(), StoreError> {
        Err(if self.is_own(from) { StoreError::WrongKind } else { StoreError::NotFound })
    }

    fn list(&self, path: &StorePath) -> Result<Vec<StorePath>, StoreError> {
        Err(if path.segments().is_empty() { StoreError::WrongKind } else { StoreError::NotFound })
    }
}

/// A keep-alive GET request line block (no `Connection` header → HTTP/1.1
/// keep-alive).
fn get_keepalive(target: &str) -> String {
    format!(
        "GET {target} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: {}\r\n\r\n",
        auth_header()
    )
}

#[tokio::test]
async fn truncated_stream_closes_connection_explicit() {
    // H-32, explicit framing check: read the head, then read_to_end the
    // body. Post-fix the server closes after the short body (EOF arrives
    // promptly with exactly the delivered bytes). Pre-fix the connection
    // stays open waiting for the next request: `read_to_end` never
    // completes and the timeout fires (red).
    let server = ShareHttp::new(config())
        .with_store(DriftStore::new("shrunk.bin", 64 * 1024, 1024))
        .bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = server.local_addr();
    let mut stream = TcpStream::connect(addr).await.expect("connect");
    stream
        .write_all(get_keepalive("/shrunk.bin").as_bytes())
        .await
        .expect("write GET");
    // Head up to the blank line.
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut byte))
            .await
            .expect("head arrives")
            .expect("read");
        assert_ne!(n, 0, "connection closed mid-head");
        head.extend_from_slice(&byte[..n]);
    }
    let text = String::from_utf8(head).expect("ascii head");
    assert!(text.starts_with("HTTP/1.1 200 OK\r\n"), "{text}");
    assert!(text.contains("Content-Length: 65536\r\n"), "{text}");
    // Body: the store delivers 1 KiB then EOFs. The fix must close the
    // connection (read_to_end completes with the short body), never keep
    // it alive on a truncated response.
    let mut body = Vec::new();
    let got = tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut body))
        .await
        .expect("the server closes the connection after a short body (H-32)")
        .expect("read body");
    assert_eq!(got, body.len());
    assert_eq!(body, vec![0x5a; 1024], "exactly the delivered bytes arrive");
    server.shutdown().await;
}

#[tokio::test]
async fn grown_stream_is_bounded_to_content_length_and_keeps_alive() {
    // H-32 (long EOF): the host appended to the file after the size was
    // stat'ed. The body must be cut at the advertised `Content-Length` so
    // the keep-alive framing stays intact and the next pipelined response
    // parses cleanly. Pre-fix the extra bytes leaked into the stream: the
    // second response read saw them and failed (red).
    let server = ShareHttp::new(config())
        .with_store(DriftStore::new("grew.bin", 1024, 8 * 1024))
        .bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = server.local_addr();
    let mut stream = TcpStream::connect(addr).await.expect("connect");
    let resp = tokio::time::timeout(Duration::from_secs(5), read_response_keepalive(&mut stream, "/grew.bin"))
        .await
        .expect("first response")
        .expect("framing intact");
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body, vec![0x5a; 1024], "body is cut at Content-Length");
    // The connection is still usable: a second request on the same socket
    // answers cleanly (OPTIONS is auth-exempt).
    stream
        .write_all(b"OPTIONS / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
        .await
        .expect("write OPTIONS");
    let second = tokio::time::timeout(Duration::from_secs(5), read_response_keepalive_raw(&mut stream))
        .await
        .expect("second response")
        .expect("keep-alive framing intact after a bounded stream");
    assert_eq!(second.status, 200);
    assert_eq!(second.header("DAV"), Some("1, 3"));
    server.shutdown().await;
}

/// `read_response` variant surfacing framing failures as errors (so a test
/// can assert on them instead of panicking inside the helper).
async fn read_response_keepalive(stream: &mut TcpStream, target: &str) -> io::Result<ParsedResponse> {
    stream.write_all(get_keepalive(target).as_bytes()).await?;
    read_response_keepalive_raw(stream).await
}

async fn read_response_keepalive_raw(stream: &mut TcpStream) -> io::Result<ParsedResponse> {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        let n = stream.read(&mut byte).await?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "closed mid-head"));
        }
        head.extend_from_slice(&byte[..n]);
    }
    let text = String::from_utf8(head).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    // Strict framing: the head must start exactly at the status line —
    // leftover body bytes from the previous response (the H-32 corruption)
    // are an error, not a silently-shifted parse.
    if !text.starts_with("HTTP/1.1 ") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("head does not start at the status line: {text}"),
        ));
    }
    let mut lines = text.lines();
    let status = lines
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "malformed status line"))?;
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
        stream.read_exact(&mut body).await?;
    }
    Ok(ParsedResponse { status, headers, body })
}

/// A single-file store whose reader delivers one chunk, then blocks until
/// the test releases it — the deterministic model of a slow/blocked disk
/// read during a streamed GET (M-27).
struct SlowStore {
    rx: Arc<Mutex<mpsc::Receiver<()>>>,
}

impl SlowStore {
    fn new(rx: mpsc::Receiver<()>) -> Self {
        Self { rx: Arc::new(Mutex::new(rx)) }
    }

    fn is_own(&self, path: &StorePath) -> bool {
        path.segments() == ["slow.bin"]
    }
}

impl ShareStore for SlowStore {
    fn stat(&self, path: &StorePath) -> Option<EntryStat> {
        self.is_own(path).then_some(EntryStat {
            kind: EntryKind::File,
            size: Some(128 * 1024),
            mtime: None,
        })
    }

    fn read(&self, path: &StorePath) -> Result<Vec<u8>, StoreError> {
        if self.is_own(path) {
            Ok(vec![0x11; 128 * 1024])
        } else {
            Err(StoreError::NotFound)
        }
    }

    fn open_read(&self, path: &StorePath) -> Result<Box<dyn std::io::Read + Send>, StoreError> {
        if !self.is_own(path) {
            return Err(StoreError::NotFound);
        }
        Ok(Box::new(SlowReader {
            inner: std::io::Cursor::new(vec![0x11; 128 * 1024]),
            gate: Arc::clone(&self.rx),
            blocked_once: false,
        }))
    }

    fn write_file(&mut self, path: &StorePath, _contents: &[u8]) -> Result<(), StoreError> {
        Err(if self.is_own(path) { StoreError::WrongKind } else { StoreError::ParentMissing })
    }

    fn mkcol(&mut self, path: &StorePath) -> Result<(), StoreError> {
        Err(if self.is_own(path) { StoreError::Exists } else { StoreError::ParentMissing })
    }

    fn delete(&mut self, path: &StorePath) -> Result<(), StoreError> {
        Err(if self.is_own(path) { StoreError::WrongKind } else { StoreError::NotFound })
    }

    fn move_path(&mut self, from: &StorePath, _to: &StorePath) -> Result<(), StoreError> {
        Err(if self.is_own(from) { StoreError::WrongKind } else { StoreError::NotFound })
    }

    fn list(&self, path: &StorePath) -> Result<Vec<StorePath>, StoreError> {
        Err(if path.segments().is_empty() { StoreError::WrongKind } else { StoreError::NotFound })
    }
}

/// Delivers its buffered bytes until the second read, which blocks on the
/// gate (released only when the test drops the sender) — a blocked disk.
struct SlowReader {
    inner: std::io::Cursor<Vec<u8>>,
    gate: Arc<Mutex<mpsc::Receiver<()>>>,
    blocked_once: bool,
}

impl std::io::Read for SlowReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if !self.blocked_once {
            self.blocked_once = true;
            return std::io::Read::read(&mut self.inner, buf);
        }
        // Block like a stalled disk until the test releases the gate.
        let gate = self.gate.lock().expect("gate lock");
        let _ = gate.recv();
        Ok(0)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blocked_streamed_get_does_not_hang_shutdown() {
    // M-27: a GET whose store read blocks (stalled disk) must not pin the
    // runtime or make shutdown wait on it indefinitely. Pre-fix the pump
    // blocked a worker thread inside `read` and never consulted the
    // shutdown flag, so the drain hung (red: the timeout below fires).
    // Post-fix the blocking reads run on the blocking pool and the pump
    // honors shutdown between chunks: shutdown completes promptly and the
    // accept loop keeps serving.
    let (tx, rx) = mpsc::channel::<()>();
    let server =
        ShareHttp::new(config()).with_store(SlowStore::new(rx)).bind("127.0.0.1:0").await.expect("bind");
    let addr = server.local_addr();

    // Start the blocked GET: the head and the first chunk arrive, then the
    // store read stalls.
    let mut slow_conn = TcpStream::connect(addr).await.expect("connect");
    slow_conn.write_all(get_keepalive("/slow.bin").as_bytes()).await.expect("write GET");
    let mut seen = vec![0u8; 4096];
    tokio::time::timeout(Duration::from_secs(5), slow_conn.read_exact(&mut seen))
        .await
        .expect("head + first chunk arrive")
        .expect("read");

    // The accept loop still serves other traffic while the GET is stuck.
    let resp = tokio::time::timeout(Duration::from_secs(5), one_shot(addr, &raw("OPTIONS", "/", None, &[])))
        .await
        .expect("accept loop is not pinned by the blocked GET");
    assert_eq!(resp.status, 200);

    // Shutdown must complete within a bounded time despite the stuck GET.
    tokio::time::timeout(Duration::from_secs(5), server.shutdown())
        .await
        .expect("shutdown completes while a GET is blocked (M-27)");
    drop(tx); // release any still-blocked store read before the runtime tears down
}