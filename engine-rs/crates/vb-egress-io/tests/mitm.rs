//! MITM TLS interception end-to-end tests: real rustls on both ends, driven
//! through `ProxyServer` with `enable_mitm` — guest side terminates on the
//! proxy's generated leaf (trusting `server.mitm_ca_cert_path()`), upstream
//! side is a tokio TLS echo server trusting the test CA via
//! `egress.caCertFile`. No VM/QEMU/guest involvement.
//!
//! Coverage: full round trip (header + streamed-body placeholder rewriting,
//! chunked re-framing, HSTS stripping), blind tunneling of non-secret hosts,
//! CA persistence across restarts with the pinned ECDSA P-256 algorithm, and
//! `openssl verify` of an issued leaf (skipped when `openssl` is not
//! installed).

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rcgen::{
    date_time_ymd, BasicConstraints, Certificate, CertificateParams, DnType,
    ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair, KeyUsagePurpose, SanType,
};
use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_rustls::{TlsAcceptor, TlsConnector};
use vb_egress::secrets::ResolvedSecret;
use vb_egress_io::{EgressPolicy, EgressPolicyConfig, ProxyConfig, ProxyServer};

const AUTH: &str = "Basic eDpzZWtyZXQ="; // "x:sekret"
const READ_TIMEOUT: Duration = Duration::from_secs(10);
const PH: &str = "psbx-sec-aaaaaaaaaaaaaaaaaaaaaaaa"; // 33 chars, placeholder shape
const VAL: &str = "sk-live-secret-1234";

// ---- scratch dirs ----------------------------------------------------------

fn scratch(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!("vb-egress-io-mitm-{tag}-{}-{nanos}", std::process::id()))
}

// ---- rcgen test PKI (the upstream origin's CA + leaf, NOT the MITM CA) -----

/// Self-signed test CA for the UPSTREAM origin (the proxy trusts its PEM via
/// `egress.caCertFile`). Returns (key, cert, pem-bytes).
fn test_ca() -> (KeyPair, Certificate, Vec<u8>) {
    let key = KeyPair::generate().expect("test CA key");
    let mut params = CertificateParams::new(Vec::new()).expect("empty SAN params");
    params.distinguished_name.push(DnType::CommonName, "ValenceBox Test CA");
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    params.not_before = date_time_ymd(2026, 1, 1);
    params.not_after = date_time_ymd(2036, 1, 1);
    let cert = params.self_signed(&key).expect("test CA self-sign");
    let pem = cert.pem().into_bytes();
    (key, cert, pem)
}

/// Origin leaf signed by the test CA with an IP SAN for 127.0.0.1 (the proxy
/// dials + verifies the origin as an IP literal).
fn origin_leaf(ca_key: &KeyPair) -> (KeyPair, Certificate) {
    let key = KeyPair::generate().expect("origin leaf key");
    let mut params = CertificateParams::new(Vec::new()).expect("empty SAN params");
    params.distinguished_name.push(DnType::CommonName, "127.0.0.1");
    params.is_ca = IsCa::ExplicitNoCa;
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature, KeyUsagePurpose::KeyEncipherment];
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    params.subject_alt_names = vec![SanType::IpAddress("127.0.0.1".parse().expect("ip"))];
    params.not_before = date_time_ymd(2026, 1, 1);
    params.not_after = date_time_ymd(2036, 1, 1);
    let mut ca_params = CertificateParams::new(Vec::new()).expect("empty SAN params");
    ca_params.distinguished_name.push(DnType::CommonName, "ValenceBox Test CA");
    let issuer = Issuer::new(ca_params, ca_key);
    let cert = params.signed_by(&key, &issuer).expect("origin leaf sign");
    (key, cert)
}

fn server_tls_config(key: &KeyPair, cert: &Certificate) -> Arc<rustls::ServerConfig> {
    let certs = vec![rustls::pki_types::CertificateDer::from(cert.der().as_ref().to_vec())];
    let key = rustls::pki_types::PrivateKeyDer::Pkcs8(
        rustls::pki_types::PrivatePkcs8KeyDer::from(key.serialize_der()),
    );
    Arc::new(
        rustls::ServerConfig::builder_with_provider(Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()
            .expect("protocol versions")
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .expect("server TLS config"),
    )
}

/// Guest-side TLS config: trusts the proxy's MITM CA (its issued leaf then
/// verifies cleanly for the intercepted hostname).
fn guest_tls_config(ca_pem: &[u8]) -> Arc<rustls::ClientConfig> {
    let mut roots = rustls::RootCertStore::empty();
    let mut cursor = std::io::Cursor::new(ca_pem);
    for cert in rustls_pemfile::certs(&mut cursor) {
        roots.add(cert.expect("valid CA PEM")).expect("root add");
    }
    Arc::new(
        rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()
            .expect("protocol versions")
            .with_root_certificates(roots)
            .with_no_client_auth(),
    )
}

// ---- upstream TLS echo server (tokio) -------------------------------------

/// One request as recorded by the origin: (head, raw body).
type RecordedRequest = (String, Vec<u8>);

struct UpstreamHandle {
    port: u16,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    /// Set when the peer half-closed (TLS close_notify / FIN) after sending the
    /// request and before this origin answered. That is the throughput bug the
    /// NOTE in `forward.rs` documents, so `first_request` refuses it.
    early_close: Arc<AtomicBool>,
}

impl UpstreamHandle {
    /// Wait (poll) until the first request head reached the origin.
    fn first_request(&self) -> RecordedRequest {
        for _ in 0..200 {
            if let Some(r) = self.requests.lock().unwrap().first().cloned() {
                assert!(
                    !self.early_close.load(Ordering::SeqCst),
                    "the proxy half-closed the upstream after sending the request; \
                     that FIN puts the socket in FIN_WAIT_1/2 and collapses the \
                     receive window (see the NOTE in forward.rs)"
                );
                return r;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("origin never received a request");
    }
}

/// TLS origin: accepts one request (head + body up to its HTTP framing
/// boundary), records it, and answers with an HSTS-bearing response (which the
/// proxy must strip).
fn spawn_tls_origin(ca_key: &KeyPair) -> UpstreamHandle {
    spawn_tls_origin_with_response(
        ca_key,
        "HTTP/1.1 200 OK\r\nStrict-Transport-Security: max-age=63072000\r\nContent-Type: text/plain\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello",
    )
}

/// TLS origin with a caller-chosen complete response (a literal, sent in ONE
/// TLS segment — e.g. an interim `100` plus the final head, or a malformed
/// head carrying a bare `\r`).
fn spawn_tls_origin_with_response(ca_key: &KeyPair, resp: &'static str) -> UpstreamHandle {
    let requests: Arc<Mutex<Vec<RecordedRequest>>> = Arc::new(Mutex::new(Vec::new()));
    let early_close = Arc::new(AtomicBool::new(false));
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let (key, cert) = origin_leaf(ca_key);
    let acceptor = TlsAcceptor::from(server_tls_config(&key, &cert));
    let task_requests = Arc::clone(&requests);
    let task_early_close = Arc::clone(&early_close);
    let (port_tx, port_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        rt.block_on(async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind origin");
            let _ = port_tx.send(listener.local_addr().expect("local addr").port());
            loop {
                let Ok((sock, _)) = listener.accept().await else { continue };
                let acceptor = acceptor.clone();
                let requests = Arc::clone(&task_requests);
                let early_close = Arc::clone(&task_early_close);
                tokio::spawn(async move {
                    let Ok(Ok(mut tls)) = tokio::time::timeout(Duration::from_secs(5), acceptor.accept(sock)).await else {
                        return;
                    };
                    // Request head.
                    let mut buf: Vec<u8> = Vec::new();
                    let mut tmp = [0u8; 4096];
                    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        match tls.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&tmp[..n]),
                        }
                    }
                    let (idx, _) = buf.windows(4).enumerate().find(|(_, w)| *w == b"\r\n\r\n").expect("head end");
                    let head_end = idx + 4;
                    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
                    let mut body = buf[head_end..].to_vec();
                    // Read the body to its HTTP framing boundary, exactly like a
                    // conformant origin: the terminating 0-chunk (the proxy always
                    // re-frames a rewritten body as chunked) or the declared
                    // Content-Length — never "until EOF". Waiting for EOF would
                    // require the proxy to half-close the upstream after sending
                    // the request, and that FIN is precisely what collapses the
                    // download window (see the NOTE in `forward.rs`).
                    let lower = head.to_ascii_lowercase();
                    let chunked = lower.contains("transfer-encoding:")
                        && lower.contains("chunked");
                    let content_length = lower
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:"))
                        .and_then(|v| v.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    let complete = |body: &[u8]| -> bool {
                        if !chunked {
                            return body.len() >= content_length;
                        }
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
                                // last chunk + empty trailer section
                                return rest.len() >= crlf + 4;
                            }
                            if rest.len() < crlf + 2 + size + 2 {
                                return false;
                            }
                            rest = &rest[crlf + 2 + size + 2..];
                        }
                    };
                    let mut chunk_tmp = [0u8; 4096];
                    while !complete(&body) {
                        match tls.read(&mut chunk_tmp).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => body.extend_from_slice(&chunk_tmp[..n]),
                        }
                    }
                    // The request is complete by framing now, so the proxy has no
                    // reason to close its write side. A FIN/close_notify here is
                    // the FIN_WAIT_1/2 throughput bug, not a protocol necessity.
                    let mut probe = [0u8; 1];
                    let closed_first = matches!(
                        tokio::time::timeout(Duration::from_millis(150), tls.read(&mut probe)).await,
                        Ok(Ok(0))
                    );
                    early_close.store(closed_first, Ordering::SeqCst);
                    let _ = tls.write_all(resp.as_bytes()).await;
                    let _ = tls.shutdown().await;
                    requests.lock().unwrap().push((head, body));
                });
            }
        });
    });
    let port = port_rx.recv().expect("origin port");
    UpstreamHandle {
        port,
        requests,
        early_close,
    }
}

// ---- blocking helpers (blind-tunnel test) ---------------------------------

fn write_all(s: &TcpStream, bytes: &[u8]) {
    let mut s = s;
    s.write_all(bytes).unwrap();
    s.flush().unwrap();
}

fn read_head_blocking(s: &mut TcpStream) -> String {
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

fn connect_line(target: &str) -> String {
    format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\nProxy-Authorization: {AUTH}\r\n\r\n")
}

/// Raw echo origin (NO TLS): proving a non-secret host is a blind tunnel.
fn spawn_echo() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in l.incoming() {
            let Ok(mut stream) = stream else { continue };
            std::thread::spawn(move || {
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

// ---- guest-side async helpers ---------------------------------------------

/// Buffered guest-side reader: bytes read past a head terminator are kept,
/// not dropped (a TLS segment can carry head + body in one read — dropping
/// the excess would lose response body bytes).
struct GuestStream<R> {
    inner: R,
    excess: Vec<u8>,
}

impl<R: tokio::io::AsyncRead + AsyncWrite + Unpin> GuestStream<R> {
    fn new(inner: R) -> Self {
        Self { inner, excess: Vec::new() }
    }

    /// Read until `\r\n\r\n`; returns the head (excess stays buffered).
    async fn read_head(&mut self) -> String {
        let mut tmp = [0u8; 4096];
        loop {
            if let Some(pos) = self.excess.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&self.excess[..pos + 4]).to_string();
                self.excess.drain(..pos + 4);
                return head;
            }
            let n = self.inner.read(&mut tmp).await.expect("read head");
            assert!(n > 0, "peer closed before head: {:?}", self.excess);
            self.excess.extend_from_slice(&tmp[..n]);
            assert!(self.excess.len() < 65536, "head too large");
        }
    }

    /// Read exactly `out.len()` bytes (excess first, then the stream).
    async fn read_exact(&mut self, out: &mut [u8]) {
        let mut filled = 0;
        if !self.excess.is_empty() {
            let take = self.excess.len().min(out.len());
            out[..take].copy_from_slice(&self.excess[..take]);
            self.excess.drain(..take);
            filled = take;
        }
        while filled < out.len() {
            let n = self.inner.read(&mut out[filled..]).await.expect("read body");
            assert!(n > 0, "peer closed before body completed");
            filled += n;
        }
    }

    async fn write_all(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        self.inner.write_all(bytes).await
    }

    async fn shutdown(&mut self) -> std::io::Result<()> {
        self.inner.shutdown().await
    }
}

/// Decode HTTP/1.1 chunked framing (the proxy re-frames rewritten bodies).
fn decode_chunked(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut rest = data;
    loop {
        let crlf = rest.iter().position(|b| *b == b'\r').expect("chunk size line");
        let size = usize::from_str_radix(
            std::str::from_utf8(&rest[..crlf]).expect("ascii size").trim(),
            16,
        )
        .expect("hex size");
        if size == 0 {
            return out;
        }
        out.extend_from_slice(&rest[crlf + 2..crlf + 2 + size]);
        rest = &rest[crlf + 2 + size + 2..];
    }
}

// ---- shared pieces ---------------------------------------------------------

fn secret(env: &str, host: &str) -> ResolvedSecret {
    ResolvedSecret {
        env: env.to_string(),
        value: VAL.to_string(),
        placeholder: PH.to_string(),
        hosts: vec![host.to_string()],
    }
}

fn mitm_cfg(ca_dir: &Path, ca_pem: &Path, allow_hosts: Vec<String>) -> ProxyConfig {
    let mut cfg = ProxyConfig {
        listen_port: 0,
        enable_mitm: true,
        secrets: vec![secret("OPENAI_KEY", "127.0.0.1")],
        mitm_ca_dir: Some(ca_dir.to_path_buf()),
        upstream_ca_file: Some(ca_pem.to_path_buf()),
        ..Default::default()
    };
    cfg.policy = EgressPolicyConfig {
        policy: EgressPolicy::Allowlist,
        allow_hosts,
        deny_hosts: vec![],
        allow_ports: vec![],
        allow_all: false,
        auth_token: "sekret".to_string(),
    };
    cfg
}

/// One HTTP/1.1 chunk frame as the guest would send it (`size` computed
/// from the payload; optional `;ext` chunk extension).
fn wire_chunk(data: &str, ext: Option<&str>) -> String {
    let mut frame = format!("{:x}", data.len());
    if let Some(ext) = ext {
        frame.push(';');
        frame.push_str(ext);
    }
    frame.push_str("\r\n");
    frame.push_str(data);
    frame.push_str("\r\n");
    frame
}

/// CONNECT to the secret host and TLS-terminate at the proxy's leaf;
/// returns the guest TLS stream with response-head buffering.
async fn connect_and_tls(
    server: &ProxyServer,
    up: &UpstreamHandle,
) -> GuestStream<tokio_rustls::client::TlsStream<tokio::net::TcpStream>> {
    let guest_cfg = guest_tls_config(&std::fs::read(server.mitm_ca_cert_path().expect("MITM CA")).unwrap());
    let mut sock = tokio::net::TcpStream::connect(server.local_addr()).await.expect("connect proxy");
    let target = format!("127.0.0.1:{}", up.port);
    sock.write_all(connect_line(&target).as_bytes()).await.unwrap();
    let mut raw = GuestStream::new(sock);
    let head = tokio::time::timeout(Duration::from_secs(10), raw.read_head())
        .await
        .expect("200 timeout");
    assert!(head.starts_with("HTTP/1.1 200"), "got: {head}");
    assert!(raw.excess.is_empty(), "unexpected bytes after CONNECT 200");
    let name = rustls::pki_types::ServerName::try_from("127.0.0.1".to_string()).expect("server name");
    let tls = tokio::time::timeout(Duration::from_secs(10), TlsConnector::from(guest_cfg).connect(name, raw.inner))
        .await
        .expect("guest handshake timeout")
        .expect("guest TLS handshake");
    GuestStream::new(tls)
}

/// Full guest MITM round trip against `server` → TLS origin at `up.port`:
/// CONNECT to the secret host, TLS over the tunnel (trusting the proxy's MITM
/// CA), POST with a placeholder in a header AND in the streamed body, and
/// assert the guest response is HSTS-free while the origin saw the rewritten
/// values. Returns once the origin recorded the request.
async fn run_roundtrip(server: &ProxyServer, up: &UpstreamHandle) {
    let guest_cfg = guest_tls_config(&std::fs::read(server.mitm_ca_cert_path().expect("MITM CA")).unwrap());

    // 1. Explicit CONNECT to the secret host.
    let mut sock = tokio::net::TcpStream::connect(server.local_addr()).await.expect("connect proxy");
    let target = format!("127.0.0.1:{}", up.port);
    sock.write_all(connect_line(&target).as_bytes()).await.unwrap();
    let mut raw = GuestStream::new(sock);
    let head = tokio::time::timeout(Duration::from_secs(10), raw.read_head())
        .await
        .expect("200 timeout");
    assert!(head.starts_with("HTTP/1.1 200"), "got: {head}");
    // Nothing follows the CONNECT 200 before the ClientHello — the head read
    // must not have swallowed any TLS bytes.
    assert!(raw.excess.is_empty(), "unexpected bytes after CONNECT 200");

    // 2. TLS terminates at the proxy's leaf for 127.0.0.1.
    let name = rustls::pki_types::ServerName::try_from("127.0.0.1".to_string()).expect("server name");
    let tls = tokio::time::timeout(
        Duration::from_secs(10),
        TlsConnector::from(guest_cfg).connect(name, raw.inner),
    )
    .await
    .expect("guest handshake timeout")
    .expect("guest TLS handshake");
    let mut tls = GuestStream::new(tls);

    // 3. One request: placeholder in a header AND in a Content-Length-framed
    //    body (the proxy re-frames the rewritten body as chunked upstream).
    let body = format!("grant_type=client_credentials&key={PH}&scope=read").into_bytes();
    let req_head = format!(
        "POST /v1/chat HTTP/1.1\r\nhost: 127.0.0.1:{}\r\nx-api-key: {PH}\r\ncontent-length: {}\r\n\r\n",
        up.port,
        body.len()
    );
    tls.write_all(req_head.as_bytes()).await.unwrap();
    tls.write_all(&body).await.unwrap();

    // 4. Response: sanitized head (no HSTS that would pin the guest against
    //    the MITM leaf) + raw body.
    let rhead = tokio::time::timeout(Duration::from_secs(10), tls.read_head())
        .await
        .expect("response head timeout");
    assert!(rhead.starts_with("HTTP/1.1 200 OK"), "got: {rhead}");
    assert!(
        !rhead.to_ascii_lowercase().contains("strict-transport-security"),
        "HSTS must be stripped: {rhead}"
    );
    let mut rbody = vec![0u8; 5];
    tls.read_exact(&mut rbody).await;
    assert_eq!(&rbody, b"hello");

    // 5. The origin saw the rewritten request (header + body), chunked
    //    framing, and no client-sent proxy headers.
    let (up_head, up_body) = up.first_request();
    assert!(up_head.contains(&format!("x-api-key: {VAL}")), "got: {up_head}");
    assert!(!up_head.contains(PH), "placeholder leaked: {up_head}");
    assert!(
        !up_head.to_ascii_lowercase().contains("proxy-authorization"),
        "proxy header leaked: {up_head}"
    );
    assert!(
        up_head.to_ascii_lowercase().contains("transfer-encoding: chunked"),
        "must be re-framed chunked: {up_head}"
    );
    assert!(
        !up_head.to_ascii_lowercase().contains("content-length"),
        "guest Content-Length must be stripped: {up_head}"
    );
    let decoded = decode_chunked(&up_body);
    assert_eq!(
        String::from_utf8(decoded).unwrap(),
        format!("grant_type=client_credentials&key={VAL}&scope=read")
    );
    // Guest-side close: the proxy ends the session cleanly.
    tls.shutdown().await.ok();
}

// ---- tests -----------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn mitm_roundtrip_rewrites_headers_and_streamed_body() {
    let dir = scratch("roundtrip");
    std::fs::create_dir_all(&dir).expect("scratch dir");
    let (ca_key, _, ca_pem) = test_ca();
    let ca_file = dir.join("upstream-ca.pem");
    std::fs::write(&ca_file, &ca_pem).unwrap();

    let up = spawn_tls_origin(&ca_key);
    let ca_dir = dir.join("mitm-ca");
    let server = ProxyServer::start(mitm_cfg(&ca_dir, &ca_file, vec!["127.0.0.1".to_string()])).unwrap();
    run_roundtrip(&server, &up).await;
    server.shutdown();
}

/// M-01: a mid-stream placeholder violation on a multi-chunk
/// Content-Length body over MITM must answer 403, not the leftover-body 502
/// (the violating push leaves `remaining > 0`, which the pre-fix code
/// checked first).
#[tokio::test(flavor = "multi_thread")]
async fn mitm_content_length_violation_in_multi_chunk_body_is_403_not_502() {
    let dir = scratch("m01-violation");
    std::fs::create_dir_all(&dir).expect("scratch dir");
    let (ca_key, _, ca_pem) = test_ca();
    let ca_file = dir.join("upstream-ca.pem");
    std::fs::write(&ca_file, &ca_pem).unwrap();

    let up = spawn_tls_origin(&ca_key);
    let ca_dir = dir.join("mitm-ca");
    let mut cfg = mitm_cfg(&ca_dir, &ca_file, vec!["127.0.0.1".to_string()]);
    // The route secret (127.0.0.1) makes the CONNECT interceptable; the
    // VIOLATOR secret is scoped elsewhere, so ITS placeholder in a body to
    // 127.0.0.1 is a violation (33-char placeholder shape, distinct value).
    cfg.secrets = vec![
        secret("OPENAI_KEY", "127.0.0.1"),
        ResolvedSecret {
            env: "VIOLATOR".to_string(),
            value: "vk-other-secret".to_string(),
            placeholder: "psbx-sec-bbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string(),
            hosts: vec!["api.internal".to_string()],
        },
    ];
    let server = ProxyServer::start(cfg).unwrap();
    let mut tls = connect_and_tls(&server, &up).await;

    let declared = 9000usize;
    let mut head = format!(
        "POST /v1/chat HTTP/1.1\r\nhost: 127.0.0.1:{}\r\ncontent-length: {declared}\r\n\r\n",
        up.port
    )
    .into_bytes();
    head.extend_from_slice(&[b'A'; 4096]);
    tls.write_all(&head).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    tls.write_all(&[b'A'; 4096]).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    // The placeholder lands with the declared body still outstanding.
    let mut third = b"AAAA".repeat(25);
    third.extend_from_slice(b"psbx-sec-bbbbbbbbbbbbbbbbbbbbbbbbbbbbb"); // VIOLATOR placeholder
    tls.write_all(&third).await.unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;

    let rhead = tokio::time::timeout(Duration::from_secs(10), tls.read_head())
        .await
        .expect("403 timeout");
    assert!(rhead.starts_with("HTTP/1.1 403"), "violation must be 403, got: {rhead}");
    server.shutdown();
}

// ---- M-03 ----------------------------------------------------------------

/// R2-M03: MITM applies the same framing rules as the plain forward path —
/// a non-chunked `Transfer-Encoding` is unsupported 501, and declaring
/// both `Transfer-Encoding: chunked` and `Content-Length` is a 400
/// conflict (RFC 7230 §3.3.3), both before any origin byte.
#[tokio::test(flavor = "multi_thread")]
async fn mitm_rejects_unsupported_te_and_cl_conflict() {
    let dir = scratch("m03-framing");
    std::fs::create_dir_all(&dir).expect("scratch dir");
    let (ca_key, _, ca_pem) = test_ca();
    let ca_file = dir.join("upstream-ca.pem");
    std::fs::write(&ca_file, &ca_pem).unwrap();
    let server =
        ProxyServer::start(mitm_cfg(&dir.join("mitm-ca"), &ca_file, vec!["127.0.0.1".to_string()]))
            .unwrap();
    let up = spawn_tls_origin(&ca_key);

    // Non-chunked Transfer-Encoding → 501.
    let mut tls = connect_and_tls(&server, &up).await;
    tls.write_all(b"POST /x HTTP/1.1\r\nHost: 127.0.0.1\r\nTransfer-Encoding: gzip\r\n\r\n")
        .await
        .unwrap();
    let rhead = tokio::time::timeout(Duration::from_secs(10), tls.read_head())
        .await
        .expect("501 timeout");
    assert!(rhead.starts_with("HTTP/1.1 501"), "non-chunked TE must 501, got: {rhead}");
    drop(tls);

    // Transfer-Encoding: chunked + Content-Length → 400.
    let mut tls = connect_and_tls(&server, &up).await;
    tls.write_all(
        b"POST /x HTTP/1.1\r\nHost: 127.0.0.1\r\nTransfer-Encoding: chunked\r\nContent-Length: 4\r\n\r\n",
    )
    .await
    .unwrap();
    let rhead = tokio::time::timeout(Duration::from_secs(10), tls.read_head())
        .await
        .expect("400 timeout");
    assert!(rhead.starts_with("HTTP/1.1 400"), "TE+CL must 400, got: {rhead}");
    drop(tls);

    assert!(
        up.requests.lock().unwrap().is_empty(),
        "rejected framing reached the origin"
    );
    server.shutdown();
}

#[test]
fn non_secret_host_stays_a_blind_tunnel() {
    let dir = scratch("blind");
    std::fs::create_dir_all(&dir).expect("scratch dir");
    let (_, _, ca_pem) = test_ca();
    let ca_file = dir.join("upstream-ca.pem");
    std::fs::write(&ca_file, &ca_pem).unwrap();

    let echo = spawn_echo();
    let ca_dir = dir.join("mitm-ca");
    let server = ProxyServer::start(mitm_cfg(&ca_dir, &ca_file, vec!["127.0.0.1".to_string(), "localhost".to_string()])).unwrap();

    // CONNECT localhost — NOT a secret host — must be a plain blind tunnel:
    // the echo origin receives the raw bytes, no TLS termination happened.
    let mut client = TcpStream::connect(server.local_addr()).unwrap();
    client.set_read_timeout(Some(READ_TIMEOUT)).unwrap();
    write_all(&client, connect_line(&format!("localhost:{echo}")).as_bytes());
    let head = read_head_blocking(&mut client);
    assert!(head.starts_with("HTTP/1.1 200"), "got: {head}");
    write_all(&client, b"raw-bytes");
    let mut buf = [0u8; 9];
    client.read_exact(&mut buf).expect("echo reply");
    assert_eq!(&buf, b"raw-bytes");
    // No MITM leaf may exist for the non-secret host.
    let leaf_dir = ca_dir.join("certs");
    assert!(!leaf_dir.exists() || leaf_dir.read_dir().unwrap().count() == 0, "no leaf for localhost");
    server.shutdown();
}

#[tokio::test(flavor = "multi_thread")]
async fn ca_persists_identically_and_leaf_verifies() {
    let dir = scratch("persist");
    std::fs::create_dir_all(&dir).expect("scratch dir");
    let (ca_key, _, ca_pem) = test_ca();
    let ca_file = dir.join("upstream-ca.pem");
    std::fs::write(&ca_file, &ca_pem).unwrap();
    let ca_dir = dir.join("mitm-ca");

    // First start: CA generated, round trip issues a leaf.
    let up = spawn_tls_origin(&ca_key);
    let server1 = ProxyServer::start(mitm_cfg(&ca_dir, &ca_file, vec!["127.0.0.1".to_string()])).unwrap();
    run_roundtrip(&server1, &up).await;
    server1.shutdown();
    let cert1 = std::fs::read(ca_dir.join("mitm-ca-cert.pem")).unwrap();
    let key1 = std::fs::read(ca_dir.join("mitm-ca-key.pem")).unwrap();

    // Second start on the same dir: the CA must be REUSED (a regenerated CA
    // would invalidate every previously issued leaf).
    let up2 = spawn_tls_origin(&ca_key);
    let server2 = ProxyServer::start(mitm_cfg(&ca_dir, &ca_file, vec!["127.0.0.1".to_string()])).unwrap();
    run_roundtrip(&server2, &up2).await;
    server2.shutdown();
    let cert2 = std::fs::read(ca_dir.join("mitm-ca-cert.pem")).unwrap();
    let key2 = std::fs::read(ca_dir.join("mitm-ca-key.pem")).unwrap();
    assert_eq!(cert1, cert2, "CA cert must be byte-identical across restarts");
    assert_eq!(key1, key2, "CA key must be byte-identical across restarts");

    // The seam pins ECDSA P-256 for CA and leaves (deterministic across
    // rcgen upgrades; the frozen-guest spike trusts the P-256 variant —
    // docs/spike-mitm-ca-trust/RESULTS.md §5). Assert the persisted material
    // really is the pinned algorithm, in pure Rust (no openssl dependency).
    let hash = vb_hash::sha256_hex(b"127.0.0.1");
    let leaf_key_path = ca_dir.join("certs").join(format!("{hash}.key"));
    for (path, what) in [
        (ca_dir.join("mitm-ca-key.pem"), "CA key"),
        (leaf_key_path, "leaf key"),
    ] {
        let pem = std::fs::read_to_string(&path).expect("read persisted key");
        let key = rcgen::KeyPair::from_pem(&pem).expect("parse persisted key");
        assert_eq!(
            key.algorithm(),
            &rcgen::PKCS_ECDSA_P256_SHA256,
            "{what} must use the pinned ECDSA P-256 algorithm"
        );
    }

    // openssl verify of the issued leaf against the persisted CA (skip when
    // openssl is not installed).
    let leaf = ca_dir.join("certs").join(format!("{hash}.pem"));
    assert!(leaf.is_file(), "leaf cache entry missing: {}", leaf.display());
    if std::process::Command::new("openssl").arg("version").output().is_err() {
        eprintln!("openssl not available; skipping external leaf verification");
        return;
    }
    let out = std::process::Command::new("openssl")
        .arg("verify")
        .arg("-CAfile")
        .arg(ca_dir.join("mitm-ca-cert.pem"))
        .arg(&leaf)
        .output()
        .expect("openssl verify");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success() && text.contains("OK"), "openssl verify: {text}");
}

#[tokio::test(flavor = "multi_thread")]
async fn mitm_chunked_body_rewrites_placeholder_split_across_chunks() {
    let dir = scratch("chunked");
    std::fs::create_dir_all(&dir).expect("scratch dir");
    let (ca_key, _, ca_pem) = test_ca();
    let ca_file = dir.join("upstream-ca.pem");
    std::fs::write(&ca_file, &ca_pem).unwrap();
    let up = spawn_tls_origin(&ca_key);
    let ca_dir = dir.join("mitm-ca");
    let server = ProxyServer::start(mitm_cfg(&ca_dir, &ca_file, vec!["127.0.0.1".to_string()])).unwrap();

    // Chunked request whose placeholder is split across chunk boundaries
    // (each chunk ends/starts mid-placeholder), with a chunk extension and
    // a trailer section that the proxy must drop.
    let mut tls = connect_and_tls(&server, &up).await;
    let c1 = "grant_type=client_credentials&key=psbx-sec-a"; // first 10 PH chars
    assert!(PH.starts_with("psbx-sec-a"), "frame split must stay inside PH");
    let wire_body = format!(
        "{}{}{}0\r\nX-Dropped-Trailer: gone\r\n\r\n",
        wire_chunk(c1, None),
        wire_chunk(&PH[10..21], Some("ext=\"a\"")), // next 11 PH chars, extension on the frame
        wire_chunk(&format!("{}&scope=read", &PH[21..]), None),
    );
    tls.write_all(
        format!(
            "POST /v1/chat HTTP/1.1\r\nhost: 127.0.0.1:{}\r\nx-api-key: {PH}\r\ntransfer-encoding: chunked\r\n\r\n",
            up.port
        )
        .as_bytes(),
    )
    .await
    .unwrap();
    tls.write_all(wire_body.as_bytes()).await.unwrap();

    let rhead = tokio::time::timeout(Duration::from_secs(10), tls.read_head())
        .await
        .expect("response head timeout");
    assert!(rhead.starts_with("HTTP/1.1 200 OK"), "got: {rhead}");
    assert!(
        !rhead.to_ascii_lowercase().contains("strict-transport-security"),
        "HSTS must be stripped: {rhead}"
    );
    let mut rbody = vec![0u8; 5];
    tls.read_exact(&mut rbody).await;
    assert_eq!(&rbody, b"hello");
    tls.shutdown().await.ok();

    // The origin saw one de-chunked, rewritten payload in fresh chunk
    // framing: no guest chunk boundary, no extension, no trailer.
    let (up_head, up_body) = up.first_request();
    assert!(
        up_head.to_ascii_lowercase().contains("transfer-encoding: chunked"),
        "must stay chunked upstream: {up_head}"
    );
    assert!(
        !up_head.to_ascii_lowercase().contains("content-length"),
        "no content-length upstream: {up_head}"
    );
    assert!(up_head.contains(&format!("x-api-key: {VAL}")), "got: {up_head}");
    assert!(!up_head.contains(PH), "placeholder leaked: {up_head}");
    assert!(
        !up_head.to_ascii_lowercase().contains("x-dropped-trailer"),
        "guest trailer must be dropped: {up_head}"
    );
    assert!(!up_head.contains("ext=\"a\""), "chunk extension leaked: {up_head}");
    let decoded = decode_chunked(&up_body);
    assert_eq!(
        String::from_utf8(decoded).unwrap(),
        format!("grant_type=client_credentials&key={VAL}&scope=read")
    );
    server.shutdown();
}

#[tokio::test(flavor = "multi_thread")]
async fn mitm_refuses_malformed_chunked_request_body() {
    let dir = scratch("chunkbad");
    std::fs::create_dir_all(&dir).expect("scratch dir");
    let (ca_key, _, ca_pem) = test_ca();
    let ca_file = dir.join("upstream-ca.pem");
    std::fs::write(&ca_file, &ca_pem).unwrap();
    let up = spawn_tls_origin(&ca_key);
    let ca_dir = dir.join("mitm-ca");
    let server = ProxyServer::start(mitm_cfg(&ca_dir, &ca_file, vec!["127.0.0.1".to_string()])).unwrap();

    for bad_body in [
        // Non-hex chunk size.
        "zz\r\nhello\r\n0\r\n\r\n".to_string(),
        // Missing CRLF terminator after the chunk data.
        "5\r\nhelloWORLD\r\n0\r\n\r\n".to_string(),
        // Empty chunk size line.
        "\r\nhello\r\n0\r\n\r\n".to_string(),
    ] {
        let mut tls = connect_and_tls(&server, &up).await;
        tls.write_all(
            format!(
                "POST /v1/chat HTTP/1.1\r\nhost: 127.0.0.1:{}\r\ntransfer-encoding: chunked\r\n\r\n",
                up.port
            )
            .as_bytes(),
        )
        .await
        .unwrap();
        tls.write_all(bad_body.as_bytes()).await.unwrap();
        let rhead = tokio::time::timeout(Duration::from_secs(10), tls.read_head())
            .await
            .expect("refusal timeout");
        assert!(
            rhead.starts_with("HTTP/1.1 501"),
            "malformed chunked body must fail closed with 501, got: {rhead}"
        );
        tls.shutdown().await.ok();
    }
    server.shutdown();
}

// ---- C-01: spoofed Host header + Denied-route contract (driver half) -------

/// C-01 regression over the real network: the guest spoofs its `Host:`
/// header on a decrypted MITM request. The proxy must route to the
/// INTERCEPTED CONNECT target (never the spoofed host) and re-emit the
/// intercepted host upstream — the sniffed request must not redirect the
/// dial, the SNI verify, or the secret-rewrite key to an unapproved target.
#[tokio::test(flavor = "multi_thread")]
async fn mitm_spoofed_host_header_routes_to_intercepted_target() {
    let dir = scratch("spoof");
    std::fs::create_dir_all(&dir).expect("scratch dir");
    let (ca_key, _, ca_pem) = test_ca();
    let ca_file = dir.join("upstream-ca.pem");
    std::fs::write(&ca_file, &ca_pem).unwrap();
    let up = spawn_tls_origin(&ca_key);
    let ca_dir = dir.join("mitm-ca");
    let server = ProxyServer::start(mitm_cfg(&ca_dir, &ca_file, vec!["127.0.0.1".to_string()])).unwrap();

    let mut tls = connect_and_tls(&server, &up).await;
    tls.write_all(b"GET /v1/chat HTTP/1.1\r\nhost: evil.example\r\n\r\n")
        .await
        .unwrap();
    let rhead = tokio::time::timeout(Duration::from_secs(10), tls.read_head())
        .await
        .expect("response head timeout");
    assert!(rhead.starts_with("HTTP/1.1 200 OK"), "got: {rhead}");
    let mut rbody = vec![0u8; 5];
    tls.read_exact(&mut rbody).await;
    assert_eq!(&rbody, b"hello");
    tls.shutdown().await.ok();

    let (up_head, _up_body) = up.first_request();
    assert!(
        up_head
            .to_ascii_lowercase()
            .contains(&format!("host: 127.0.0.1:{}", up.port)),
        "upstream must see the INTERCEPTED host, got: {up_head}"
    );
    assert!(
        !up_head.to_ascii_lowercase().contains("evil.example"),
        "spoofed Host must be stripped and never reach upstream: {up_head}"
    );
    assert!(
        up_head.contains("GET /v1/chat HTTP/1.1"),
        "request must be routed/forwarded verbatim otherwise: {up_head}"
    );
    server.shutdown();
}

/// C-01 Denied-route contract pinned from the DRIVER crate: admission lets
/// the intercepted target through, but the decrypted request's route
/// re-applies host/port policy — a blocked target surfaces as
/// `MitmRoute::Denied` carrying exactly the message the driver's 403 body
/// (`mitm_abort(…, 403, "Forbidden", "Egress denied: {message}\n")`) embeds.
#[test]
fn mitm_denied_contract_deny_message_feeds_driver_403() {
    use vb_egress::decision::ProxyRequest;
    use vb_proxy::{
        Acceptance, Action, CloseCause, Connect, DialStatus, DialTarget, DuplexStream,
        EgressProxyService, ForwardSpec, LeafHandle, LeafStatus, MitmLeafProvider, MitmRoute,
        RateLimiter, ServiceConfig, SubmitOutcome, Transport,
    };

    /// Machine-side client stream stub: the machine only writes 200/403
    /// bodies and tears the peer down in this flow.
    #[derive(Clone, Default)]
    struct FakeStream;
    impl DuplexStream for FakeStream {
        fn write(&mut self, _bytes: &[u8]) {}
        fn end(&mut self) {}
        fn destroy(&mut self) {}
    }

    #[derive(Default)]
    struct NoDial;
    impl Connect for NoDial {
        fn dial(&mut self, _target: &DialTarget) -> DialStatus {
            panic!("this flow never dials through the connect actor")
        }
    }

    #[derive(Default)]
    struct PendingLeaf;
    impl MitmLeafProvider for PendingLeaf {
        fn leaf(&mut self, _host: &str, _port: u16) -> LeafStatus {
            LeafStatus::Pending
        }
    }

    #[derive(Default)]
    struct AlwaysAllow;
    impl RateLimiter for AlwaysAllow {
        fn allow(&mut self, _client_key: &str, _now_ms: u64) -> bool {
            true
        }
    }

    let service = ServiceConfig {
        policy: EgressPolicyConfig {
            policy: EgressPolicy::Allowlist,
            allow_hosts: vec!["127.0.0.1".to_string()],
            deny_hosts: vec![],
            allow_ports: vec![443],
            allow_all: false,
            auth_token: String::new(),
        },
        secrets: vec![secret("K", "127.0.0.1")],
        enable_mitm: true,
        max_connections: 4,
        upstream: None,
        no_proxy_entries: vec![],
        connect: Box::new(NoDial),
        leaf: Box::new(PendingLeaf),
        limiter: Box::new(AlwaysAllow),
    };
    let mut svc = EgressProxyService::new(service).expect("service");
    let stream = FakeStream;
    let id = match svc.accept(Transport::Explicit, "peer".into(), Box::new(stream.clone())) {
        Acceptance::Admitted(id) => id,
        _ => panic!("connection must be admitted"),
    };
    // CONNECT to the intercepted secret host → MITM preparing → TLS up.
    let out = svc.submit_request(
        id,
        &ProxyRequest::Connect { host: "127.0.0.1".into(), port: 443 },
        None,
    );
    assert!(matches!(out, SubmitOutcome::Allowed { action: Action::None }), "got: {out:?}");
    svc.leaf_outcome(id, Ok(LeafHandle { host: "127.0.0.1".into(), port: 443 }));

    // Blocked route host (the spoof case): Denied with the driver's message.
    let spoofed = ForwardSpec { host: "evil.example".into(), port: 443, label: "GET /".into() };
    match svc.submit_mitm_request(id, &spoofed) {
        MitmRoute::Denied(reason) => {
            assert_eq!(reason.message(), "host 'evil.example' is not allowed");
            assert_eq!(
                format!("Egress denied: {}\n", reason.message()),
                "Egress denied: host 'evil.example' is not allowed\n"
            );
        }
        other => panic!("spoofed route must be Denied, got: {other:?}"),
    }

    // Blocked route port: denied even for the intercepted (allowed) host.
    match svc.submit_mitm_request(
        id,
        &ForwardSpec { host: "127.0.0.1".into(), port: 9999, label: "GET /".into() },
    ) {
        MitmRoute::Denied(reason) => {
            assert_eq!(reason.message(), "port 9999 is not allowed");
        }
        other => panic!("blocked port must be Denied, got: {other:?}"),
    }

    // The intercepted host + port still routes through the same decision.
    let ok = ForwardSpec { host: "127.0.0.1".into(), port: 443, label: "GET /".into() };
    assert_eq!(
        svc.submit_mitm_request(id, &ok),
        MitmRoute::Allowed {
            target: DialTarget::Direct { host: "127.0.0.1".into(), port: 443 }
        }
    );

    // Denials do not release the slot while the TLS stream is connected;
    // joining does (the driver closes the stream on its 403 abort).
    assert_eq!(svc.stats().active_connections, 1);
    svc.client_closed(id, CloseCause::End);
    svc.upstream_closed(id, CloseCause::End);
    assert!(svc.is_drained());
}

// ---- M-02/M-03 response-head regressions (real TLS network) ----------------

/// M-02: an `Expect: 100-continue` origin emits the interim `100` and the
/// final `200` head in ONE segment. The proxy must parse the interim (never
/// relay it raw as an over-read "body prefix"), sanitize it, and forward it
/// bare; the final head must be sanitized too (HSTS stripped) with
/// `Connection: close` injected and keep-alive framing removed.
#[tokio::test(flavor = "multi_thread")]
async fn mitm_1xx_interim_is_forwarded_parsed_and_sanitized() {
    let dir = scratch("interim");
    std::fs::create_dir_all(&dir).expect("scratch dir");
    let (ca_key, _, ca_pem) = test_ca();
    let ca_file = dir.join("upstream-ca.pem");
    std::fs::write(&ca_file, &ca_pem).unwrap();
    // Interim + final head with HSTS/Keep-Alive framing, one literal.
    let up = spawn_tls_origin_with_response(
        &ca_key,
        "HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nStrict-Transport-Security: max-age=63072000\r\nKeep-Alive: timeout=5\r\nConnection: keep-alive\r\nContent-Length: 5\r\n\r\nhello",
    );
    let ca_dir = dir.join("mitm-ca");
    let server = ProxyServer::start(mitm_cfg(&ca_dir, &ca_file, vec!["127.0.0.1".to_string()])).unwrap();

    let mut tls = connect_and_tls(&server, &up).await;
    tls.write_all(b"GET /v1/chat HTTP/1.1\r\nhost: 127.0.0.1\r\n\r\n")
        .await
        .unwrap();

    // First head on the wire: the interim, rendered bare and exactly.
    let interim = tokio::time::timeout(Duration::from_secs(10), tls.read_head())
        .await
        .expect("interim head timeout");
    assert_eq!(
        interim, "HTTP/1.1 100 Continue\r\n\r\n",
        "interim must be forwarded bare and parsed (not embedded in a raw blob), got: {interim:?}"
    );

    // Second head: the final 200, sanitized + connection: close injected.
    let final_head = tokio::time::timeout(Duration::from_secs(10), tls.read_head())
        .await
        .expect("final head timeout");
    assert!(final_head.starts_with("HTTP/1.1 200 OK"), "got: {final_head}");
    let lower = final_head.to_ascii_lowercase();
    assert!(lower.contains("connection: close"), "Connection: close must be injected: {final_head}");
    assert!(!lower.contains("strict-transport-security"), "HSTS must be stripped: {final_head}");
    assert!(!lower.contains("keep-alive"), "keep-alive framing must be stripped: {final_head}");

    let mut rbody = vec![0u8; 5];
    tls.read_exact(&mut rbody).await;
    assert_eq!(&rbody, b"hello");
    tls.shutdown().await.ok();

    // The origin saw the plain request; the exchange completed cleanly.
    let (up_head, _) = up.first_request();
    assert!(up_head.starts_with("GET /v1/chat HTTP/1.1"), "got: {up_head}");
    server.shutdown();
}

/// M-03 (response side): an upstream head carrying a bare `\r` inside a
/// header value must fail the parse and surface as a 502 — the old driver
/// would have relayed the malformed line into the sanitized head (an
/// embedded-CRLF smuggling vector). Guest sees the error; no 200 ever
/// reaches it (the request did reach the origin, proving the failure is
/// response-side parsing, not a dial problem).
#[tokio::test(flavor = "multi_thread")]
async fn mitm_upstream_bare_cr_response_is_502() {
    let dir = scratch("respcr");
    std::fs::create_dir_all(&dir).expect("scratch dir");
    let (ca_key, _, ca_pem) = test_ca();
    let ca_file = dir.join("upstream-ca.pem");
    std::fs::write(&ca_file, &ca_pem).unwrap();
    let up = spawn_tls_origin_with_response(
        &ca_key,
        "HTTP/1.1 200 OK\r\nX-Bad: a\rb\r\nContent-Length: 5\r\n\r\nhello",
    );
    let ca_dir = dir.join("mitm-ca");
    let server = ProxyServer::start(mitm_cfg(&ca_dir, &ca_file, vec!["127.0.0.1".to_string()])).unwrap();

    let mut tls = connect_and_tls(&server, &up).await;
    tls.write_all(b"GET /v1/chat HTTP/1.1\r\nhost: 127.0.0.1\r\n\r\n")
        .await
        .unwrap();

    let rhead = tokio::time::timeout(Duration::from_secs(10), tls.read_head())
        .await
        .expect("502 timeout");
    assert!(rhead.starts_with("HTTP/1.1 502 Bad Gateway"), "got: {rhead}");
    assert!(rhead.to_ascii_lowercase().contains("connection: close"), "got: {rhead}");
    // The error page is Content-Length framed (`write_https_error`); consume
    // the declared body.
    let clen: usize = rhead
        .to_ascii_lowercase()
        .lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .and_then(|v| v.trim().parse().ok())
        .expect("502 body length");
    let mut rbody = vec![0u8; clen];
    tls.read_exact(&mut rbody).await;
    let text = String::from_utf8_lossy(&rbody);
    assert!(text.contains("no valid response head"), "got: {text:?}");

    // The request DID reach the origin (poll directly; `first_request`
    // refuses the early-close flag, and the proxy legitimately tears the
    // upstream down after the malformed head).
    let seen = (0..200).any(|_| {
        if !up.requests.lock().unwrap().is_empty() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
        false
    });
    assert!(seen, "origin never saw the request");
    server.shutdown();
}

/// M-02 (driver): a session parked mid-MITM-exchange (CONNECT 200 sent, but
/// no ClientHello ever arrives — the machine waits on the TLS head read)
/// must not hold `shutdown()` for the full grace period. The `stopped`
/// notify races the parked read; the socket stays open on the guest side
/// (the proxy must not need the client to close before it can drain).
#[tokio::test(flavor = "multi_thread")]
async fn shutdown_interrupts_inflight_mitm_without_waiting_full_grace() {
    let dir = scratch("shutdown");
    std::fs::create_dir_all(&dir).expect("scratch dir");
    let (ca_key, _, ca_pem) = test_ca();
    let ca_file = dir.join("upstream-ca.pem");
    std::fs::write(&ca_file, &ca_pem).unwrap();
    let up = spawn_tls_origin(&ca_key);
    let ca_dir = dir.join("mitm-ca");
    let server = ProxyServer::start(mitm_cfg(&ca_dir, &ca_file, vec!["127.0.0.1".to_string()])).unwrap();

    // CONNECT to the intercepted secret host, read the 200, and then go
    // silent: the session is now parked inflight (leaf generation + TLS head
    // read) with the guest socket still open.
    let mut sock = tokio::net::TcpStream::connect(server.local_addr()).await.unwrap();
    sock.write_all(connect_line(&format!("127.0.0.1:{}", up.port)).as_bytes())
        .await
        .unwrap();
    let mut raw = GuestStream::new(sock);
    let head = tokio::time::timeout(Duration::from_secs(10), raw.read_head())
        .await
        .expect("200 timeout");
    assert!(head.starts_with("HTTP/1.1 200"), "got: {head}");
    // Give the session a moment to park in the exchange.
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Shutdown with the guest socket held OPEN: the parked session must be
    // interrupted by the stopped notify, not tempoized out by the 15 s head
    // timeout or the 5 s grace.
    let start = std::time::Instant::now();
    server.shutdown();
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_secs(4),
        "shutdown with an inflight parked MITM session took {elapsed:?}; \
         the stopped notify must race the TLS head read"
    );
    // The guest half is still open (nothing asserted beyond liveness of the
    // handle — the proxy closed its side, which the session drain does).
    drop(raw);
}
