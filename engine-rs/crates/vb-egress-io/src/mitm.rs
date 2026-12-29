//! The MITM TLS driver — real TLS interception for secret hosts, the
//! transport side of the `vb-proxy` machine's `LeafStatus` / `leaf_outcome`
//! / `MitmConnect` contract (oracle: `egress-proxy.ts` `handleMitmConnect` /
//! `handleMitmRequest`, `ensureLeafCertificate`, and the MITM plan in
//! `sandbox/docs/mitm-plan.md`).
//!
//! Flow (per session, after the machine parked it in `MitmPreparing`):
//! 1. [`RealMitmLeafProvider::leaf`] answers `Pending` and generates the
//!    leaf on a `std::thread` (`crate::certs::generate_leaf`, CA-cached);
//!    the session driver delivers the outcome via `leaf_outcome` and hands
//!    this module the socket halves + replay head.
//! 2. [`run_mitm`] takes the write half back from the write pump (the
//!    machine's `200 Connection Established` was queued before), re-forms
//!    the `TcpStream`, and terminates the guest TLS with the generated
//!    leaf, replaying the already-consumed head ([`Unshift`]).
//! 3. The decrypted request is parsed, header placeholders are rewritten
//!    through the machine-blessed gate (`rewrite_headers`, 403 on
//!    violation), body placeholders are rewritten streaming
//!    ([`StreamingBodyRewriter`]) — re-framed as chunked upstream because
//!    rewriting changes the length the guest's `Content-Length` declared —
//!    and the request is re-encrypted to the routed upstream (verification
//!    ON: OS-native trust bundle + `egress.caCertFile`). Chunked guest bodies
//!    are de-framed incrementally ([`ChunkedBodyParser`], bounded windows,
//!    trailers dropped) and ride the same re-framing; unparseable framing
//!    fails closed (501/502, see step 10).
//! 4. The response head is sanitized (`sanitize_response_headers` strips
//!    HSTS/HPKP/Expect-CT that could pin the guest against the MITM leaf)
//!    and the body is relayed raw until upstream EOF.
//!
//! Deliberate gaps (see the crate report / sandbox/HARDENING.md):
//! - one decrypted request per upstream TLS connection (`Connection: close`),
//! - upstream trust is fail-closed: a store that ends up empty (no OS roots
//!   discovered, no readable `egress.caCertFile`) means every upstream
//!   validation fails; the OS-native loader is best-effort, and
//!   machine-scoped Windows roots stay out of reach (`caCertFile` anchors
//!   those),
//! - MITM response bodies are relayed byte-for-byte (no secret rewriting of
//!   responses, matching the oracle).

use std::pin::Pin;
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};
use std::task::{Context, Poll};
use std::time::Duration;

use std::path::Path;
use std::path::PathBuf;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::io::ReadBuf;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{mpsc, oneshot};
use tokio_rustls::{TlsAcceptor, TlsConnector};
use vb_egress::host::normalize_host;
use vb_egress::secrets::{sanitize_response_headers, PlaceholderViolation, StreamingBodyRewriter};
use vb_proxy::{CloseCause, ForwardSpec, LeafStatus, MitmLeafProvider, MitmRoute, SessionId};

use crate::certs::generate_leaf;
use crate::certs::leaf_reusable;
use crate::certs::LeafMaterial;
use crate::certs::MitmCa;
use crate::dial::dial_target;
use crate::session::{content_len, find_header_end, parse_head, request_path, HEADER_LIMIT, Shared};
use crate::stream::StreamCmd;

/// TLS handshake / socket-takeover bound (TS relies on socket timeouts).
const TLS_TIMEOUT: Duration = Duration::from_secs(5);
/// Bound on reading a decrypted request head / upstream response head
/// (fail-closed; slow peers never hold a session past this).
const HEAD_READ_TIMEOUT: Duration = Duration::from_secs(15);
/// M-02: bound on ONE guest request-body read (the body may legitimately
/// trickle for minutes, so per-read, not whole-body — a STALLED guest
/// still releases the session, and a stopping server aborts the wait).
const BODY_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Leaf generation outcome (delivered through the one-shot slot).
pub(crate) type LeafResult = Result<LeafMaterial, String>;

/// One-shot leaf-outcome handoff, same session-attribution pattern as
/// `dial::PendingDial`: set under the service-lock hold before the
/// `leaf()`-calling transition, consumed by the provider inside it.
pub(crate) struct PendingLeaf {
    pub(crate) outcome_tx: oneshot::Sender<LeafResult>,
}

pub(crate) type LeafSlot = Arc<StdMutex<Option<PendingLeaf>>>;

/// One in-flight leaf generation for a host (H-04 in-memory coalescing):
/// the first miss spawns the generating thread; concurrent misses park on
/// this cell and clone the winner's result instead of spawning one thread
/// per connection. The cell is dropped once every waiter is done.
struct InFlightLeaf {
    result: StdMutex<Option<LeafResult>>,
    done: std::sync::Condvar,
}

impl InFlightLeaf {
    fn new() -> InFlightLeaf {
        InFlightLeaf {
            result: StdMutex::new(None),
            done: std::sync::Condvar::new(),
        }
    }

    /// The winner publishes its outcome once (later waiters simply clone).
    fn publish(&self, result: &LeafResult) {
        let mut slot = self.result.lock().expect("inflight result");
        if slot.is_none() {
            *slot = Some(result.clone());
        }
        self.done.notify_all();
    }

    /// Follower wait: blocks until the winner publishes, or a generous
    /// timeout if the winner thread died mid-generation (then the caller
    /// falls back to its own generation — the per-host on-disk lock
    /// deduplicates).
    fn await_result(&self) -> LeafResult {
        let mut slot = self.result.lock().expect("inflight result");
        let (guard, _to) = self
            .done
            .wait_timeout_while(slot, std::time::Duration::from_secs(15), |slot| slot.is_none())
            .unwrap_or_else(|e| e.into_inner());
        slot = guard;
        match &*slot {
            Some(r) => r.clone(),
            None => Err("leaf generation did not complete in time".to_string()),
        }
    }
}

/// H-04 cache entry: material plus FIFO insertion order for the cap.
struct CachedLeaf {
    material: Arc<LeafMaterial>,
    seq: u64,
}

/// H-04: in-memory leaf cache cap (a busy host fan-out of distinct SNI
/// hosts must not grow the map without bound; 512 entries is far beyond
/// any realistic distinct-host working set per worker).
const LEAF_CACHE_CAP: usize = 512;

/// The injected leaf actor: answers `Pending` and generates the host leaf on
/// a `std::thread` (key generation is blocking crypto; keeping
/// it off the proxy thread keeps accept/relay latency flat). The CA and the
/// per-host leaf cache hold the actual material; only the DER forms travel
/// back over the oneshot. An in-memory cache keyed by normalized host
/// (M-02) means repeated connections to the same host reuse the material
/// without spawning one OS thread per connection — only a genuine first
/// generation for a host (or a restart) hits the thread + disk. H-04: every
/// in-memory hit is re-validated against the issued window AND the current
/// CA (expired or rotated-CA entries regenerate), the cache is capped
/// (FIFO), and concurrent misses for one host are coalesced in memory.
pub(crate) struct RealMitmLeafProvider {
    slot: LeafSlot,
    cache_dir: PathBuf,
    ca: MitmCa,
    /// In-memory leaf material cache (normalized host → entry). The
    /// on-disk `certs/` cache remains the deduplicating authority across
    /// restarts; this map avoids re-reading/regenerating per connection.
    cache: Arc<StdMutex<HashMap<String, CachedLeaf>>>,
    /// FIFO sequence counter for the cache cap eviction.
    seq: Arc<std::sync::atomic::AtomicU64>,
    /// H-04: hosts currently being generated (coalescing, see
    /// [`InFlightLeaf`]).
    inflight: Arc<StdMutex<HashMap<String, Arc<InFlightLeaf>>>>,
}

impl RealMitmLeafProvider {
    pub(crate) fn new(slot: LeafSlot, cache_dir: PathBuf, ca: MitmCa) -> Self {
        RealMitmLeafProvider {
            slot,
            cache_dir,
            ca,
            cache: Arc::new(StdMutex::new(HashMap::new())),
            seq: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            inflight: Arc::new(StdMutex::new(HashMap::new())),
        }
    }
}

impl MitmLeafProvider for RealMitmLeafProvider {
    fn leaf(&mut self, host: &str, _port: u16) -> LeafStatus {
        let Some(pending) = self.slot.lock().expect("leaf slot").take() else {
            return LeafStatus::Failed("leaf requested without session context".to_string());
        };
        let host = host.to_string();
        let normalized = normalize_host(&host);
        // M-02: in-memory cache hit — deliver synchronously through the
        // one-shot (the machine still sees `Pending` and the session driver
        // receives the material on its leaf channel; no thread, no disk).
        // H-04: the hit is only valid while the material is still inside
        // the issued window AND signed by the current CA; a stale entry is
        // dropped and regenerated.
        {
            let mut cache = self.cache.lock().expect("leaf cache");
            if let Some(entry) = cache.get(&normalized) {
                if leaf_reusable(&entry.material.cert_der, &self.ca) {
                    let _ = pending.outcome_tx.send(Ok((*entry.material).clone()));
                    return LeafStatus::Pending;
                }
                cache.remove(&normalized);
            }
        }
        // H-04: coalesce concurrent misses — the first caller for a host
        // becomes the generating thread; followers park on its result cell.
        let cell = {
            let mut inflight = self.inflight.lock().expect("inflight");
            match inflight.get(&normalized) {
                Some(c) => (false, Arc::clone(c)),
                None => {
                    let c = Arc::new(InFlightLeaf::new());
                    inflight.insert(normalized.clone(), Arc::clone(&c));
                    (true, c)
                }
            }
        };
        let (start_generation, cell) = cell;
        let cache_dir = self.cache_dir.clone();
        let ca = self.ca.clone();
        let cache = Arc::clone(&self.cache);
        let seq = Arc::clone(&self.seq);
        let inflight = Arc::clone(&self.inflight);
        if start_generation {
            std::thread::spawn(move || {
                let result = generate_leaf(&host, &ca, &cache_dir)
                    .map_err(|e| format!("leaf generation failed: {e}"));
                // Publish first (followers wake with the outcome), then
                // fill the caches (a follower's own next lookup hits), and
                // finally deregister — a miss arriving between insert and
                // deregister still finds the entry.
                cell.publish(&result);
                if let Ok(material) = &result {
                    let entry = CachedLeaf {
                        material: Arc::new(material.clone()),
                        seq: seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
                    };
                    let mut cache = cache.lock().expect("leaf cache");
                    cache.insert(normalized.clone(), entry);
                    // H-04 cap: evict oldest entries (FIFO by insertion
                    // seq) until the map is back under the cap.
                    while cache.len() > LEAF_CACHE_CAP {
                        if let Some(oldest) = cache
                            .iter()
                            .min_by_key(|(_, e)| e.seq)
                            .map(|(k, _)| k.clone())
                        {
                            cache.remove(&oldest);
                        } else {
                            break;
                        }
                    }
                }
                inflight.lock().expect("inflight").remove(&normalized);
                let _ = pending.outcome_tx.send(result);
            });
        } else {
            std::thread::spawn(move || {
                let result = cell.await_result();
                let _ = pending.outcome_tx.send(result);
            });
        }
        LeafStatus::Pending
    }
}

/// MITM is disabled: the machine never calls the leaf provider for a
/// non-secret host, so this is only a defense-in-depth placeholder.
pub(crate) struct MitmUnavailable;

impl MitmLeafProvider for MitmUnavailable {
    fn leaf(&mut self, _host: &str, _port: u16) -> LeafStatus {
        LeafStatus::Failed("MITM TLS interception is disabled (egress.enableMitm is false)".to_string())
    }
}

/// Everything the session driver hands the MITM driver (kept in one struct
/// so `run_mitm` stays under clippy's argument budget).
pub(crate) struct MitmHandoff {
    pub(crate) rr: OwnedReadHalf,
    pub(crate) tx: mpsc::UnboundedSender<StreamCmd>,
    /// Normalized intercepted host (machine's `SessionKind::Mitm` target).
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) material: LeafMaterial,
    /// Client bytes already consumed by the machine (explicit CONNECT head
    /// rest, or the peeked tproxy TLS ClientHello) to replay into the TLS
    /// handshake.
    pub(crate) head: Vec<u8>,
}

/// Replay buffered prefix bytes before the inner stream reads them —
/// the `socket.unshift(head)` port for both the guest TLS accept (peeked
/// ClientHello / CONNECT rest) and the upstream TLS connect (prefill
/// shipped after the upstream proxy's CONNECT response).
pub(crate) struct Unshift<S> {
    head: Vec<u8>,
    pos: usize,
    inner: S,
}

impl<S> Unshift<S> {
    pub(crate) fn new(head: Vec<u8>, inner: S) -> Self {
        Unshift { head, pos: 0, inner }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Unshift<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if self.pos < self.head.len() {
            let n = std::cmp::min(self.head.len() - self.pos, buf.remaining());
            buf.put_slice(&self.head[self.pos..self.pos + n]);
            self.pos += n;
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Unshift<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Upstream-re-encryption trust: best-effort OS-native root bundle (C-14:
/// `SSL_CERT_FILE`/`SSL_CERT_DIR` override, the platform store otherwise) +
/// mandatory-read `egress.caCertFile` (a read failure is a hard error —
/// fail-closed, like the TS `readFileSync`). Verification stays ON; empty
/// roots simply mean every upstream validation fails.
pub(crate) fn build_client_config(upstream_ca_file: Option<&Path>) -> Result<Arc<rustls::ClientConfig>, String> {
    let roots = build_upstream_root_store(upstream_ca_file)?;
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|e| format!("client TLS protocol versions: {e}"))?
    .with_root_certificates(roots)
    .with_no_client_auth();
    Ok(Arc::new(config))
}

/// Assemble the upstream trust store (C-14): OS-native roots first
/// (best effort — see [`load_native_roots`]), then the explicit
/// `egress.caCertFile` additive on top (a read failure is a hard error).
/// Split out from [`build_client_config`] so the trust assembly is directly
/// testable without building a full TLS config.
pub(crate) fn build_upstream_root_store(upstream_ca_file: Option<&Path>) -> Result<rustls::RootCertStore, String> {
    let mut roots = rustls::RootCertStore::empty();
    load_native_roots(&mut roots);
    if let Some(path) = upstream_ca_file {
        let pem =
            std::fs::read(path).map_err(|e| format!("egress.caCertFile read failed ({}): {e}", path.display()))?;
        load_roots(&mut roots, &pem);
    }
    Ok(roots)
}

/// Server-side TLS config for the generated leaf.
pub(crate) fn build_server_config(leaf: &LeafMaterial) -> Result<Arc<rustls::ServerConfig>, String> {
    let certs = vec![rustls::pki_types::CertificateDer::from(leaf.cert_der.clone())];
    let key = rustls::pki_types::PrivateKeyDer::Pkcs8(
        rustls::pki_types::PrivatePkcs8KeyDer::from(leaf.key_der.clone()),
    );
    rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|e| format!("server TLS protocol versions: {e}"))?
    .with_no_client_auth()
    .with_single_cert(certs, key)
    .map(Arc::new)
    .map_err(|e| format!("server TLS config: {e}"))
}

/// Best-effort load of the OS-native trust roots into `roots` (C-14).
///
/// [`rustls_native_certs::load_native_certs`] resolves the trust source in
/// OpenSSL order: `SSL_CERT_DIR` (plus `SSL_CERT_FILE` when also set) wins
/// when either env var is set; otherwise the platform store is read —
/// Unix: openssl-probe-discovered bundles (`/etc/ssl/certs`, the RHEL/Fedora
/// `/etc/pki/tls/certs`, the `openssl.cnf` OPENSSLDIR); macOS: Keychain
/// trust settings across the User/Admin/System domains (corporate roots
/// included); Windows: the current-user ROOT store via schannel.
///
/// Best-effort is the existing contract (the pre-C-14 fixed-path loop
/// silently skipped unreadable bundles): per-file and per-store errors
/// accumulate in the result and are dropped here, partial results still
/// load, and a store that ends up empty keeps upstream verification
/// fail-closed (every upstream TLS validation fails — the driver's 502
/// class). The explicit `egress.caCertFile` stays additive on top.
fn load_native_roots(roots: &mut rustls::RootCertStore) {
    let result = rustls_native_certs::load_native_certs();
    for cert in result.certs {
        // A certificate rustls refuses after loading must not abort the
        // rest of the bundle.
        let _ = roots.add(cert);
    }
}

fn load_roots(roots: &mut rustls::RootCertStore, pem: &[u8]) {
    let mut cursor = std::io::Cursor::new(pem);
    for cert in rustls_pemfile::certs(&mut cursor).flatten() {
        let _ = roots.add(cert);
    }
}

/// Strip IPv6 brackets for `ServerName` (DNS/IP form).
fn server_name(host: &str) -> Result<rustls::pki_types::ServerName<'static>, String> {
    let bare = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    rustls::pki_types::ServerName::try_from(bare.to_string())
        .map_err(|_| format!("invalid upstream server name: {host}"))
}

/// H-02: an upstream may legally send a long chain of interim 1xx heads
/// (`Expect: 100-continue` handshakes); more than this many, or more than
/// `HEADER_LIMIT` cumulative bytes of interims+final head, is treated as an
/// endless-interim DoS and fails closed (502).
const MAX_INTERIM_HEADS: usize = 8;

/// Read a bounded HTTP/1.x head (raw bytes including `\r\n\r\n`) from
/// `r`. `Err` on EOF-overflow or exceeding [`HEADER_LIMIT`].
pub(crate) async fn read_head_bytes<R: AsyncRead + Unpin>(r: &mut R) -> Result<Vec<u8>, String> {
    let mut buf: Vec<u8> = Vec::new();
    let mut tmp = [0u8; 8192];
    loop {
        if find_header_end(&buf).is_some() {
            return Ok(buf);
        }
        if buf.len() >= HEADER_LIMIT {
            return Err("head exceeds the 64 KiB limit".to_string());
        }
        let n = r
            .read(&mut tmp)
            .await
            .map_err(|e| format!("head read failed: {e}"))?;
        if n == 0 {
            return Err("connection closed before the head completed".to_string());
        }
        buf.extend_from_slice(&tmp[..n]);
    }
}

/// Minimal response-head parse: the full first line (status line preserved
/// verbatim for re-serialization) + lowercased header pairs.
pub(crate) struct ResponseHead {
    pub(crate) status_line: String,
    pub(crate) headers: Vec<(String, String)>,
}

fn parse_response_head(bytes: &[u8]) -> Option<ResponseHead> {
    let end = find_header_end(bytes)?;
    let head = &bytes[..end.saturating_sub(4)];
    let lines = head
        .split(|b| *b == b'\n')
        .map(|line| {
            // M-03: fail closed on a bare `\r` — it may only end a line
            // (RFC 7230 CRLF), never appear mid-line.
            if let Some(pos) = line.iter().position(|b| *b == b'\r') {
                if pos != line.len() - 1 {
                    return None;
                }
            }
            Some(if line.last() == Some(&b'\r') { &line[..line.len() - 1] } else { line })
        })
        .collect::<Option<Vec<_>>>()?;
    let status_line = String::from_utf8_lossy(lines.first()?).trim_end().to_string();
    let mut headers = Vec::new();
    for line in lines.iter().skip(1) {
        if line.is_empty() {
            continue;
        }
        let colon = line.iter().position(|b| *b == b':')?;
        let name = String::from_utf8_lossy(&line[..colon]).trim().to_ascii_lowercase();
        let value = String::from_utf8_lossy(&line[colon + 1..]).trim().to_string();
        headers.push((name, value));
    }
    Some(ResponseHead { status_line, headers })
}

/// True for interim 1xx response status lines (RFC 7231 §6.2); a 101
/// `Switching Protocols` is final here (it ends the HTTP exchange).
fn is_interim_status(status_line: &str) -> bool {
    let code = status_line.split(' ').nth(1).and_then(|c| c.parse::<u16>().ok());
    matches!(code, Some(c) if (100..=199).contains(&c) && c != 101)
}

/// Render one response head (status line + headers + blank line), with an
/// optional extra header appended last (`Connection: close` callers).
pub(crate) fn render_response(
    head: &ResponseHead,
    headers: &[(String, String)],
    extra: Option<(&str, &str)>,
) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::with_capacity(head.status_line.len() + 64);
    out.extend_from_slice(head.status_line.as_bytes());
    out.extend_from_slice(b"\r\n");
    for (name, value) in headers {
        out.extend_from_slice(format!("{name}: {value}\r\n").as_bytes());
    }
    if let Some((name, value)) = extra {
        out.extend_from_slice(format!("{name}: {value}\r\n").as_bytes());
    }
    out.extend_from_slice(b"\r\n");
    out
}

/// Read the final response head from `r`, forwarding past every interim 1xx
/// response (M-02: `Expect: 100-continue` servers emit a real `200` head in
/// the same segment; it must be parsed and sanitized like any final head,
/// never relayed raw as an over-read "body prefix"). Returns the final head,
/// the parsed interim heads (in order), the body bytes that over-read with
/// the final head, and the raw bytes consumed (interims + final head +
/// body prefix — for the machine's byte accounting). `Err` on malformed
/// framing or EOF before a complete final head.
///
/// H-02: interim heads are bounded. An upstream that dribbles `100
/// Continue` (or any 1xx) forever must not grow the raw/rendered buffer
/// without bound — the count is capped at [`MAX_INTERIM_HEADS`] and the
/// cumulative bytes consumed at `HEADER_LIMIT`, failing closed (the callers
/// render the error as 502).
pub(crate) async fn read_final_response_head<R: AsyncRead + Unpin>(
    r: &mut R,
) -> Result<(ResponseHead, Vec<ResponseHead>, Vec<u8>, Vec<u8>), String> {
    let mut buf = read_head_bytes(r).await?;
    let mut raw: Vec<u8> = buf.clone();
    let mut interims = Vec::new();
    loop {
        let Some(rh) = parse_response_head(&buf) else {
            return Err("malformed upstream response".to_string());
        };
        if is_interim_status(&rh.status_line) {
            interims.push(rh);
            if interims.len() > MAX_INTERIM_HEADS {
                return Err(format!("too many interim responses (>{MAX_INTERIM_HEADS})"));
            }
            let end = find_header_end(&buf).ok_or("malformed upstream response")?;
            buf.drain(..end);
            // Top the buffer back up until the next full head is present.
            let mut tmp = [0u8; 8192];
            while find_header_end(&buf).is_none() {
                if buf.len() >= HEADER_LIMIT {
                    return Err("response head exceeds the 64 KiB limit".to_string());
                }
                let n = r
                    .read(&mut tmp)
                    .await
                    .map_err(|e| format!("response head read failed: {e}"))?;
                if n == 0 {
                    return Err("connection closed before the response head completed".to_string());
                }
                raw.extend_from_slice(&tmp[..n]);
                buf.extend_from_slice(&tmp[..n]);
                // H-02: cumulative cap across interims — each read grows
                // `raw`, and every byte is later re-rendered to the guest.
                if raw.len() > HEADER_LIMIT {
                    return Err("response heads exceed the 64 KiB limit".to_string());
                }
            }
            continue;
        }
        let end = find_header_end(&buf).ok_or("malformed upstream response")?;
        let body_prefix = buf[end..].to_vec();
        return Ok((rh, interims, body_prefix, raw));
    }
}

/// Close both machine sides (join the session slot).
async fn end_session(shared: &Rc<Shared>, id: SessionId) {
    let mut svc = shared.service.lock().await;
    svc.client_closed(id, CloseCause::End);
    svc.upstream_closed(id, CloseCause::End);
}

/// Fail-closed error response over the (established) guest TLS connection:
/// plain HTTP error + close_notify + session join.
async fn mitm_abort<W: AsyncWrite + Unpin>(
    tls: &mut W,
    shared: &Rc<Shared>,
    id: SessionId,
    status: u16,
    reason: &str,
    body: &str,
) {
    write_https_error(tls, status, reason, body).await;
    let _ = tls.shutdown().await;
    end_session(shared, id).await;
}

/// `Connection: close`-framed error page with an explicit Content-Length so
/// the guest's HTTP parser can delimit the body without keep-alive.
pub(crate) async fn write_https_error<W: AsyncWrite + Unpin>(w: &mut W, status: u16, reason: &str, body: &str) {
    let msg = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = w.write_all(msg.as_bytes()).await;
}

/// Ask the write pump to flush everything queued (the machine's `200
/// Connection Established`) and hand the owned write half back for the TLS
/// takeover.
async fn take_write_half(tx: &mpsc::UnboundedSender<StreamCmd>) -> Option<OwnedWriteHalf> {
    let (half_tx, half_rx) = oneshot::channel();
    if tx.send(StreamCmd::FlushTake(half_tx)).is_err() {
        return None;
    }
    match tokio::time::timeout(TLS_TIMEOUT, half_rx).await {
        Ok(Ok(w)) => Some(w),
        _ => None,
    }
}

/// One HTTP/1.1 chunk frame (`<hex>\r\n<bytes>\r\n`).
pub(crate) fn chunk_frame(bytes: &[u8]) -> Vec<u8> {
    let mut frame: Vec<u8> = format!("{:x}\r\n", bytes.len()).into_bytes();
    frame.extend_from_slice(bytes);
    frame.extend_from_slice(b"\r\n");
    frame
}

/// Chunk-size/trailer line bound (a real size line is a handful of bytes;
/// this only bounds hostile framing before the fail-closed refusal).
const MAX_CHUNK_LINE: usize = 8192;

/// Fail-closed outcome of the guest chunked-body parse; the driver maps
/// these to the same refusal class as the pre-support driver (501 for
/// unparseable framing, 502 when the client ended mid-body).
pub(crate) enum ChunkedError {
    Malformed(String),
    Eof,
}

/// Incremental HTTP/1.1 chunked-body de-framer: parse the guest's chunk
/// framing and expose the payload as bounded windows (never buffers the
/// whole body — `carry` only holds framing-line bytes and one read's
/// over-read). Chunk extensions are tolerated; trailer sections are
/// consumed and dropped (the TS oracle pipes the decoded body upstream,
/// which drops trailers with it). CRLF terminators are required.
pub(crate) struct ChunkedBodyParser {
    /// Bytes consumed from the stream but not yet classified.
    carry: Vec<u8>,
    /// Declared bytes of the current chunk still to be emitted.
    remaining: u64,
    /// The chunk's data was fully emitted; the `\r\n` after it is next.
    terminator_pending: bool,
    /// The final `0` chunk arrived; skip trailer lines until the empty one.
    trailers: bool,
    done: bool,
}

impl ChunkedBodyParser {
    pub(crate) fn new(prefix: Vec<u8>) -> Self {
        ChunkedBodyParser {
            carry: prefix,
            remaining: 0,
            terminator_pending: false,
            trailers: false,
            done: false,
        }
    }

    /// Read more bytes into `carry` (bounded: one 4 KiB read per call, and
    /// a framing line may never exceed [`MAX_CHUNK_LINE`]).
    async fn read_more<R: AsyncRead + Unpin>(&mut self, r: &mut R) -> Result<(), ChunkedError> {
        if self.carry.len() >= MAX_CHUNK_LINE {
            return Err(ChunkedError::Malformed("chunk framing line exceeds the limit".to_string()));
        }
        let mut tmp = [0u8; 4096];
        let n = r.read(&mut tmp).await.map_err(|_| ChunkedError::Eof)?;
        if n == 0 {
            return Err(ChunkedError::Eof);
        }
        self.carry.extend_from_slice(&tmp[..n]);
        Ok(())
    }

    /// Index of the next `\r\n` in `carry`.
    fn line_end(&self) -> Option<usize> {
        self.carry.windows(2).position(|w| w == b"\r\n")
    }

    /// Consume one size or trailer line ending at `pos`.
    fn consume_line(&mut self, pos: usize) -> Result<(), ChunkedError> {
        if self.trailers {
            // RFC 7230 §4.1.2: trailer field-lines must carry a ':' after
            // a nonempty name (a following empty line ends the section and
            // is handled by the caller). The header itself is dropped,
            // like the oracle's `req.pipe`.
            let colon = self.carry[..pos].iter().position(|b| *b == b':');
            if !matches!(colon, Some(idx) if idx > 0) {
                return Err(ChunkedError::Malformed("malformed trailer line".to_string()));
            }
            self.carry.drain(..pos + 2);
            return Ok(());
        }
        if pos == 0 {
            return Err(ChunkedError::Malformed("empty chunk size line".to_string()));
        }
        let line = &self.carry[..pos];
        let mut hex = 0usize;
        while hex < line.len() && line[hex].is_ascii_hexdigit() {
            hex += 1;
        }
        if hex == 0 {
            return Err(ChunkedError::Malformed("chunk size is not hexadecimal".to_string()));
        }
        // RFC 7230 §4.1.1: optional `;ext=...` after the size.
        if hex < line.len() && line[hex] != b';' {
            return Err(ChunkedError::Malformed("invalid chunk size line".to_string()));
        }
        let size = std::str::from_utf8(&line[..hex])
            .ok()
            .and_then(|s| u64::from_str_radix(s, 16).ok())
            .ok_or_else(|| ChunkedError::Malformed("chunk size out of range".to_string()))?;
        self.carry.drain(..pos + 2);
        if size == 0 {
            self.trailers = true;
        } else {
            self.remaining = size;
        }
        Ok(())
    }

    /// Next payload window (≤ `max` bytes), or `None` once the whole body
    /// (including any trailer section) has been consumed. Every read from
    /// `r` is capped at the window gap, so `carry` never grows beyond the
    /// framing-line bound.
    pub(crate) async fn next_payload<R: AsyncRead + Unpin>(
        &mut self,
        r: &mut R,
        max: usize,
    ) -> Result<Option<Vec<u8>>, ChunkedError> {
        let mut tmp = [0u8; 4096];
        loop {
            if self.done {
                return Ok(None);
            }
            if self.remaining > 0 {
                let want = std::cmp::min(self.remaining, max as u64) as usize;
                let from_carry = std::cmp::min(self.carry.len(), want);
                let mut out = Vec::with_capacity(want);
                out.extend_from_slice(&self.carry[..from_carry]);
                self.carry.drain(..from_carry);
                let mut filled = from_carry;
                while filled < want {
                    let take = std::cmp::min(want - filled, tmp.len());
                    let n = r
                        .read(&mut tmp[..take])
                        .await
                        .map_err(|_| ChunkedError::Eof)?;
                    if n == 0 {
                        return Err(ChunkedError::Eof);
                    }
                    out.extend_from_slice(&tmp[..n]);
                    filled += n;
                }
                self.remaining -= want as u64;
                if self.remaining == 0 {
                    self.terminator_pending = true;
                }
                return Ok(Some(out));
            }
            // Framing: next line may be a chunk size, the chunk-data
            // terminator, or a trailer line (until the empty line).
            let Some(pos) = self.line_end() else {
                self.read_more(r).await?;
                continue;
            };
            if self.terminator_pending {
                if pos != 0 {
                    return Err(ChunkedError::Malformed("chunk data not followed by CRLF".to_string()));
                }
                self.carry.drain(..2);
                self.terminator_pending = false;
                continue;
            }
            if self.trailers && pos == 0 {
                self.done = true;
                continue;
            }
            self.consume_line(pos)?;
        }
    }
}

/// Outcome of racing a bounded fallible wait against proxy shutdown.
pub(crate) enum Wait<T> {
    Value(T),
    Timeout,
    Stopped,
}

/// Race `fut` against [`TLS_TIMEOUT`]/the given bound and proxy shutdown.
///
/// M-02: the MITM driver holds the guest TLS connection directly (the
/// machine's stream teardown cannot kick these waits), so an in-flight MITM
/// session stuck in a full 15 s head read would otherwise stall
/// `ProxyServer::shutdown()` past its whole grace. Every long wait here
/// exits promptly once `stopping` is set. The `stopping` pre-check covers a
/// stop already in progress; the server re-notifies on the housekeeping
/// beat while stopping, closing the register-after-notify race.
pub(crate) async fn wait_or_stopped<T>(
    shared: &Rc<Shared>,
    timeout: Duration,
    fut: impl std::future::Future<Output = T>,
) -> Wait<T> {
    if shared.stopping.load(Ordering::SeqCst) {
        return Wait::Stopped;
    }
    tokio::select! {
        v = fut => Wait::Value(v),
        _ = shared.stopped.notified() => Wait::Stopped,
        _ = tokio::time::sleep(timeout) => Wait::Timeout,
    }
}

/// The full MITM exchange for one session (`handleMitmConnect` +
/// `handleMitmRequest`): TLS-terminate the guest, rewrite + re-encrypt one
/// request upstream, sanitize + relay the response, join the session.
pub(crate) async fn run_mitm(shared: &Rc<Shared>, id: SessionId, handoff: MitmHandoff) {
    let MitmHandoff { rr, tx, host, port, material, head } = handoff;

    // 1. Socket takeover: the pump already flushed the machine's 200.
    let take = match take_write_half(&tx).await {
        Some(w) => w,
        None => return end_session(shared, id).await,
    };
    let socket = match rr.reunite(take) {
        Ok(s) => s,
        Err(_) => return end_session(shared, id).await,
    };

    // 2. Guest TLS termination (replaying the already-read bytes).
    let acceptor = TlsAcceptor::from(match build_server_config(&material) {
        Ok(cfg) => cfg,
        Err(_) => return end_session(shared, id).await,
    });
    let mut tls = match wait_or_stopped(shared, TLS_TIMEOUT, acceptor.accept(Unshift::new(head, socket)))
        .await
    {
        Wait::Value(Ok(t)) => t,
        _ => return end_session(shared, id).await, // guest never completed TLS / shutdown
    };

    // 3. Decrypted request head (bounded; a silent guest can only hold the
    //    session for HEAD_READ_TIMEOUT).
    let head_bytes = match wait_or_stopped(shared, HEAD_READ_TIMEOUT, read_head_bytes(&mut tls)).await {
        Wait::Value(Ok(b)) => b,
        _ => {
            // Nothing to answer over (half-)completed handshakes reliably;
            // just close.
            return end_session(shared, id).await;
        }
    };
    let Some((req, _)) = parse_head(&head_bytes) else {
        return mitm_abort(&mut tls, shared, id, 400, "Bad Request", "malformed request head\n").await;
    };

    // 4. Framing: Content-Length-framed and chunked guest bodies are both
    //    relayed (the oracle pipes both — Node's parser de-chunks the
    //    guest framing before `req.pipe`). M-03: any `Transfer-Encoding`
    //    other than a chunked-only coding is unsupported (501, RFC 7230
    //    §3.3.1), and declaring both framings at once is unparseable
    //    (Node's parser reports the same conflict): fail closed 400.
    let chunked = req
        .headers
        .iter()
        .any(|(n, v)| n == "transfer-encoding" && v.trim().eq_ignore_ascii_case("chunked"));
    if !chunked && req.headers.iter().any(|(n, _)| n == "transfer-encoding") {
        return mitm_abort(
            &mut tls,
            shared,
            id,
            501,
            "Not Implemented",
            "unsupported transfer-encoding\n",
        )
        .await;
    }
    if chunked && req.headers.iter().any(|(n, _)| n == "content-length") {
        return mitm_abort(
            &mut tls,
            shared,
            id,
            400,
            "Bad Request",
            "request declares both content-length and transfer-encoding: chunked\n",
        )
        .await;
    }
    let body_len = match content_len(&req) {
        Ok(Some(n)) => n,
        Ok(None) => 0,
        // M-03: an invalid or conflicting duplicate Content-Length is
        // fail-closed 400 (the old driver forwarded it verbatim with
        // `has_body = false`).
        Err(msg) => {
            return mitm_abort(&mut tls, shared, id, 400, "Bad Request", &format!("{msg}\n")).await;
        }
    };
    let has_body = chunked || body_len > 0;

    // 5. Route + rewrite host: ALWAYS the intercepted CONNECT/tproxy target
    //    (`MitmHandoff.host`), never the decrypted `Host:` header — matching
    //    the TS oracle, which routes `handleMitmRequest` to `targetHost`
    //    (`egress-proxy.ts:1328,1347`). A spoofed `Host:` header must not
    //    redirect the dial, the SNI verify, or the secret-rewrite key to an
    //    unapproved target (C-01); the machine re-checks the submitted
    //    target against host/port policy as defense in depth.
    let route_host = normalize_host(&host);

    // 6. Machine-blessed header rewrite (secret placeholders; 403 on a
    //    violation before any upstream bytes).
    let rewritten = {
        let svc = shared.service.lock().await;
        svc.rewrite_headers(&req.headers, &route_host)
    };
    let mut out_headers = match rewritten {
        Ok(headers) => headers,
        Err(violation) => {
            return mitm_abort(&mut tls, shared, id, 403, "Forbidden", &format!("Forbidden: {violation}\n"))
                .await;
        }
    };
    // Drop hop-by-hop headers AND any guest-supplied `Host:` — the outgoing
    // Host header is re-emitted from the intercepted target (step 9), like
    // Node's `https.request`, which derives the Host from `hostname:port`
    // and ignores a conflicting header value.
    out_headers.retain(|(n, _)| n != "connection" && n != "transfer-encoding" && n != "host");

    // 7. Route the decrypted request through the machine (host/port policy
    //    applies; the route accounts for upstream chaining + no_proxy).
    let route = {
        let mut svc = shared.service.lock().await;
        svc.submit_mitm_request(id, &ForwardSpec { host: route_host.clone(), port, label: "mitm".to_string() })
    };
    let target = match route {
        MitmRoute::Allowed { target } => target,
        // C-01 defense in depth: the machine denied the request target.
        // Per-request denial — write the 403 over TLS and close the session;
        // the admission slot stays held while this TLS stream is connected.
        MitmRoute::Denied(reason) => {
            return mitm_abort(
                &mut tls,
                shared,
                id,
                403,
                "Forbidden",
                &format!("Egress denied: {}\n", reason.message()),
            )
            .await;
        }
        MitmRoute::Ignored => return end_session(shared, id).await,
    };

    // 8. Upstream dial + TLS re-encryption (verification ON).
    let upstream = match wait_or_stopped(shared, shared.cfg.dial_timeout, dial_target(&target, shared.cfg.dial_timeout)).await {
        Wait::Value(Ok(v)) => v,
        Wait::Value(Err(msg)) => {
            return mitm_abort(&mut tls, shared, id, 502, "Bad Gateway", &format!("Bad Gateway: {msg}\n")).await;
        }
        Wait::Timeout | Wait::Stopped => return end_session(shared, id).await,
    };
    let name = match server_name(&route_host) {
        Ok(name) => name,
        Err(msg) => {
            return mitm_abort(&mut tls, shared, id, 502, "Bad Gateway", &format!("Bad Gateway: {msg}\n")).await;
        }
    };
    let connector = TlsConnector::from(
        shared
            .client_tls
            .clone()
            .expect("MITM sessions require the upstream client TLS config"),
    );
    let mut up_tls = match wait_or_stopped(
        shared,
        TLS_TIMEOUT,
        connector.connect(name, Unshift::new(upstream.1, upstream.0)),
    )
    .await
    {
        Wait::Value(Ok(tls)) => tls,
        _ => {
            return mitm_abort(&mut tls, shared, id, 502, "Bad Gateway", "Bad Gateway: upstream TLS failed\n")
                .await;
        }
    };

    // 9. Forward the request head (one request per TLS connection; the body
    //    is re-framed as chunked below when rewriting may change its length,
    //    so the guest Content-Length is stripped in that case).
    let path = request_path(&req.target);
    if has_body {
        out_headers.retain(|(n, _)| n != "content-length");
    }
    let mut wire: Vec<u8> = format!("{} {} HTTP/1.1\r\n", req.method, path).into_bytes();
    for (name, value) in &out_headers {
        wire.extend_from_slice(format!("{name}: {value}\r\n").as_bytes());
    }
    // Host is always re-emitted from the intercepted target (the guest's
    // spoofed header was stripped in step 6) — the SNI/dial/host-key
    // consistency C-01 requires. M-03: the default port (`:443`) is
    // omitted, matching the oracle.
    wire.extend_from_slice(format!("host: {}\r\n", crate::forward::authority_host(&route_host, port)).as_bytes());
    if has_body {
        wire.extend_from_slice(b"transfer-encoding: chunked\r\n");
    }
    wire.extend_from_slice(b"connection: close\r\n\r\n");
    if up_tls.write_all(&wire).await.is_err() {
        return mitm_abort(&mut tls, shared, id, 502, "Bad Gateway", "Bad Gateway: upstream write failed\n").await;
    }

    // 10. Stream the guest body through the placeholder rewriter. The
    //     guest's declared Content-Length describes the placeholder form,
    //     so the rewritten body cannot reuse it: chunked framing upstream.
    let mut rewriter = StreamingBodyRewriter::new(&shared.cfg.secrets, &route_host);
    let mut pending: Vec<u8> = Vec::new();
    let mut buf = vec![0u8; shared.cfg.copy_chunk];
    let mut violation: Option<PlaceholderViolation> = None;
    if chunked {
        // De-chunk the guest framing incrementally (bounded windows) and
        // rewrite the payload — the oracle pipes the decoded body, so the
        // guest chunk boundaries are not preserved upstream.
        let mut parser = ChunkedBodyParser::new(req.rest.clone());
        loop {
            // M-02: every body read races the per-read bound AND proxy
            // shutdown (a stalled guest or a stopping server releases this
            // session instead of holding the shutdown grace).
            let window = match wait_or_stopped(
                shared,
                BODY_READ_TIMEOUT,
                parser.next_payload(&mut tls, buf.len()),
            )
            .await
            {
                Wait::Value(Ok(Some(w))) => w,
                Wait::Value(Ok(None)) => break,
                Wait::Value(Err(ChunkedError::Malformed(msg))) => {
                    return mitm_abort(
                        &mut tls,
                        shared,
                        id,
                        501,
                        "Not Implemented",
                        &format!("malformed chunked request body: {msg}\n"),
                    )
                    .await;
                }
                Wait::Value(Err(ChunkedError::Eof)) => {
                    // Client ended before the terminating 0-chunk: abort
                    // upstream (mirrors the Content-Length close case).
                    return mitm_abort(
                        &mut tls,
                        shared,
                        id,
                        502,
                        "Bad Gateway",
                        "Bad Gateway: client closed before the request body completed\n",
                    )
                    .await;
                }
                Wait::Timeout | Wait::Stopped => {
                    // M-02: the guest stalled mid-body or the server is
                    // stopping — never spin on a dead reader.
                    return mitm_abort(
                        &mut tls,
                        shared,
                        id,
                        502,
                        "Bad Gateway",
                        "Bad Gateway: request body read timed out\n",
                    )
                    .await;
                }
            };
            {
                let mut svc = shared.service.lock().await;
                svc.push_client_bytes(id, &window);
            }
            match rewriter.push(&window, &mut pending) {
                Ok(()) => {}
                Err(v) => {
                    violation = Some(v);
                    break;
                }
            }
            if !pending.is_empty() {
                if up_tls.write_all(&chunk_frame(&pending)).await.is_err() {
                    return mitm_abort(
                        &mut tls,
                        shared,
                        id,
                        502,
                        "Bad Gateway",
                        "Bad Gateway: upstream closed during the request body\n",
                    )
                    .await;
                }
                pending.clear();
            }
        }
    } else {
        let mut remaining = body_len;
        let mut prefix_used = 0usize;
        while remaining > 0 {
            let want = std::cmp::min(remaining, buf.len() as u64) as usize;
            let n = if prefix_used < req.rest.len() {
                // Bytes that arrived with the head (same connection, already
                // decrypted).
                let take = std::cmp::min(req.rest.len() - prefix_used, want);
                buf[..take].copy_from_slice(&req.rest[prefix_used..prefix_used + take]);
                prefix_used += take;
                take
            } else {
                // M-02: one bounded read racing shutdown (see the chunked
                // path above).
                match wait_or_stopped(shared, BODY_READ_TIMEOUT, tls.read(&mut buf[..want])).await
                {
                    Wait::Value(Ok(0)) | Wait::Value(Err(_)) => break,
                    Wait::Value(Ok(n)) => n,
                    Wait::Timeout | Wait::Stopped => {
                        return mitm_abort(
                            &mut tls,
                            shared,
                            id,
                            502,
                            "Bad Gateway",
                            "Bad Gateway: request body read timed out\n",
                        )
                        .await;
                    }
                }
            };
            remaining -= n as u64;
            {
                let mut svc = shared.service.lock().await;
                svc.push_client_bytes(id, &buf[..n]);
            }
            match rewriter.push(&buf[..n], &mut pending) {
                Ok(()) => {}
                Err(v) => {
                    violation = Some(v);
                    break;
                }
            }
            if !pending.is_empty() {
                if up_tls.write_all(&chunk_frame(&pending)).await.is_err() {
                    return mitm_abort(
                        &mut tls,
                        shared,
                        id,
                        502,
                        "Bad Gateway",
                        "Bad Gateway: upstream closed during the request body\n",
                    )
                    .await;
                }
                pending.clear();
            }
        }
        // M-01: the placeholder-violation check runs BEFORE the
        // incomplete-body 502 — a multi-chunk Content-Length body that
        // trips the rewriter must answer 403, not be masked by the
        // leftover-bytes error (the violating push leaves `remaining > 0`).
        // The upstream connection is dropped without its terminating chunk
        // (abort), so no partial body is trusted by the origin.
        if let Some(violation) = violation {
            return mitm_abort(
                &mut tls,
                shared,
                id,
                403,
                "Forbidden",
                &format!("Forbidden: {violation}\n"),
            )
            .await;
        }
        if remaining > 0 {
            // Client ended before the declared body completed: abort upstream.
            return mitm_abort(
                &mut tls,
                shared,
                id,
                502,
                "Bad Gateway",
                "Bad Gateway: client closed before the request body completed\n",
            )
            .await;
        }
    }
    if let Some(violation) = violation {
        // Chunked-guest path: the violation was recorded mid de-chunking.
        return mitm_abort(&mut tls, shared, id, 403, "Forbidden", &format!("Forbidden: {violation}\n")).await;
    }
    if has_body {
        rewriter.finish(&mut pending);
        if !pending.is_empty() {
            if up_tls.write_all(&chunk_frame(&pending)).await.is_err() {
                return mitm_abort(&mut tls, shared, id, 502, "Bad Gateway", "Bad Gateway: upstream write failed\n")
                    .await;
            }
            pending.clear();
        }
        if up_tls.write_all(b"0\r\n\r\n").await.is_err() {
            return mitm_abort(&mut tls, shared, id, 502, "Bad Gateway", "Bad Gateway: upstream write failed\n").await;
        }
    }
    // Do NOT half-close the upstream here (no `up_tls.shutdown()`): the request
    // is already complete by framing (the terminating 0-chunk above, or a
    // bodyless head) and `connection: close` was sent, so the origin answers
    // without waiting for EOF. A TLS close_notify (and the FIN tokio-rustls
    // forwards with it) puts the socket in FIN_WAIT_1/2 and collapses the
    // download window exactly as `forward_plain` documents — see the NOTE in
    // `forward.rs`. The TS oracle matches: it pipes the body into
    // `https.request`, which ends the message, not the socket.

    // 11. Response head: read PAST any interim 1xx (M-02: an upstream that
    //     answers `Expect: 100-continue` emits the real `200` head in the
    //     same segment — it must be parsed and sanitized, never relayed raw
    //     as an over-read "body prefix"), sanitize every head that reaches
    //     the guest (HSTS/HPKP/Expect-CT), and inject `Connection: close`:
    //     this driver serves exactly one response per TLS connection, so a
    //     keep-alive hint from the origin must not make the guest pool the
    //     connection. The body then relays raw until upstream EOF.
    let (rh, interims, body_prefix, raw_head) = match wait_or_stopped(
        shared,
        HEAD_READ_TIMEOUT,
        read_final_response_head(&mut up_tls),
    )
    .await
    {
        Wait::Value(Ok(v)) => v,
        _ => {
            return mitm_abort(
                &mut tls,
                shared,
                id,
                502,
                "Bad Gateway",
                "Bad Gateway: upstream sent no valid response head\n",
            )
            .await;
        }
    };
    let mut wire_resp: Vec<u8> = Vec::with_capacity(raw_head.len() + 64);
    for interim in &interims {
        let clean = sanitize_response_headers(&interim.headers);
        wire_resp.extend_from_slice(&render_response(interim, &clean, None));
    }
    let mut clean = sanitize_response_headers(&rh.headers);
    clean.retain(|(n, _)| n != "connection" && n != "keep-alive" && n != "proxy-connection");
    wire_resp.extend_from_slice(&render_response(&rh, &clean, Some(("connection", "close"))));
    {
        let mut svc = shared.service.lock().await;
        svc.push_upstream_bytes(id, &raw_head);
    }
    if tls.write_all(&wire_resp).await.is_err() {
        return end_session(shared, id).await;
    }
    if !body_prefix.is_empty() && tls.write_all(&body_prefix).await.is_err() {
        return end_session(shared, id).await;
    }

    loop {
        // The bound only exists so `Stopped` (shutdown) is a prompt exit
        // from an idle read; normal progress wakes on upstream bytes.
        let n = match wait_or_stopped(shared, Duration::from_secs(3600), up_tls.read(&mut buf)).await {
            Wait::Value(Ok(0)) | Wait::Value(Err(_)) | Wait::Stopped | Wait::Timeout => break,
            Wait::Value(Ok(n)) => n,
        };
        {
            let mut svc = shared.service.lock().await;
            svc.push_upstream_bytes(id, &buf[..n]);
        }
        if shared.stopping.load(Ordering::SeqCst) || tls.write_all(&buf[..n]).await.is_err() {
            break;
        }
    }
    let _ = tls.shutdown().await; // close_notify to the guest
    end_session(shared, id).await;
}
#[cfg(test)]
mod chunked_tests {
    use super::*;
    use tokio::io::AsyncRead;

    /// Test reader: hands out the remaining bytes in one-shot chunks of at
    /// most `slice` bytes (exercises inter-read framing splits).
    struct Seeded(Vec<u8>, usize, usize);
    impl AsyncRead for Seeded {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            if self.0.is_empty() {
                return std::task::Poll::Ready(Ok(()));
            }
            let n = std::cmp::min(buf.remaining(), self.1.min(self.0.len()));
            buf.put_slice(&self.0[..n]);
            self.2 += n;
            self.0.drain(..n);
            std::task::Poll::Ready(Ok(()))
        }
    }

    fn chunk(data: &str, ext: Option<&str>) -> String {
        let mut f = format!("{:x}", data.len());
        if let Some(e) = ext {
            f.push(';');
            f.push_str(e);
        }
        f.push_str("\r\n");
        f.push_str(data);
        f.push_str("\r\n");
        f
    }

    async fn parse_all(prefix: &[u8], wire: &[u8], max: usize, slice: usize) -> Result<Vec<u8>, String> {
        let mut p = ChunkedBodyParser::new(prefix.to_vec());
        let mut src = Seeded(wire.to_vec(), slice, 0);
        let mut out = Vec::new();
        loop {
            match p.next_payload(&mut src, max).await {
                Ok(Some(w)) => {
                    assert!(!w.is_empty(), "payload windows must be nonempty");
                    out.extend_from_slice(&w);
                }
                Ok(None) => return Ok(out),
                Err(ChunkedError::Malformed(m)) => return Err(m),
                Err(ChunkedError::Eof) => return Err("eof".to_string()),
            }
        }
    }

    #[tokio::test]
    async fn dechunks_extensions_trailers_and_splits() {
        // The e2e scenario: placeholder split across chunk boundaries, a
        // chunk extension, a dropped trailer, and the prefix (bytes that
        // arrived with the request head) carrying the first size line.
        let body = format!(
            "{}{}{}0\r\nX-Dropped-Trailer: gone\r\n\r\n",
            chunk("grant_type=client_credentials&key=psbx-sec-a", None),
            chunk("aaaaaaaaaaa", Some("ext=\"a\"")),
            chunk("aaaaaaaaaaaa&scope=read", None),
        );
        let prefix = &body.as_bytes()[..4]; // "2c\r\n" arrives with the head
        let payload = parse_all(prefix, &body.as_bytes()[4..], 64 * 1024, 4096)
            .await
            .unwrap_or_else(|m| panic!("parse failed: {m}"));
        assert_eq!(
            String::from_utf8(payload).unwrap(),
            "grant_type=client_credentials&key=psbx-sec-aaaaaaaaaaaaaaaaaaaaaaaa&scope=read"
        );

        // Bounded windows: a 3 KiB chunk must come out in several windows,
        // never buffered whole.
        let big = "x".repeat(3 * 1024);
        let wire = format!("{}0\r\n\r\n", chunk(&big, None));
        let parts = parse_all(&[], wire.as_bytes(), 1024, 4096).await.unwrap();
        assert_eq!(parts.len(), 3 * 1024);
        assert_eq!(parts, big.into_bytes());
    }

    #[tokio::test]
    async fn malformed_framing_is_refused() {
        let cases: [(String, &str); 5] = [
            ("zz\r\nhello\r\n0\r\n\r\n".to_string(), "chunk size is not hexadecimal"),
            ("5\r\nhelloWORLD\r\n0\r\n\r\n".to_string(), "chunk data not followed by CRLF"),
            ("\r\nhello\r\n0\r\n\r\n".to_string(), "empty chunk size line"),
            (format!("2c\r\n{}\r\n", "x".repeat(8 * 1024)), "chunk data not followed by CRLF"),
            ("fffffffffffffffff\r\nok\r\n0\r\n\r\n".to_string(), "chunk size out of range"),
        ];
        for (wire, want) in cases {
            let err = parse_all(&[], wire.as_bytes(), 64 * 1024, 4096).await.unwrap_err();
            assert_eq!(err, want, "for wire: {wire:?}");
        }
    }
}

#[cfg(test)]
mod response_head_tests {
    use super::*;

    /// Test reader: hands out bytes in `slice`-sized chunks (inter-read
    /// framing splits).
    struct Seeded(Vec<u8>, usize);
    impl AsyncRead for Seeded {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            if self.0.is_empty() {
                return std::task::Poll::Ready(Ok(()));
            }
            let n = std::cmp::min(buf.remaining(), self.1.min(self.0.len()));
            buf.put_slice(&self.0[..n]);
            self.0.drain(..n);
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// M-03: a bare `\r` inside a response line fails the parse (and the
    /// final-head read) instead of smuggling an embedded line into the
    /// sanitized head.
    #[tokio::test]
    async fn response_head_rejects_bare_cr_mid_line() {
        let wire = b"HTTP/1.1 200 OK\r\nX-A: 1\rbad\r\nContent-Length: 5\r\n\r\nhello".to_vec();
        assert!(parse_response_head(&wire).is_none());
        let mut r = Seeded(wire, 7);
        assert!(read_final_response_head(&mut r).await.is_err());
    }

    /// M-02: `Expect: 100-continue` servers emit the interim `100` and the
    /// real final head in one segment; the read must return the final head
    /// and the parsed interim separately (never a raw concatenation), with
    /// the over-read body prefix plus the still-in-flight remainder
    /// reconstructing the body, and `raw` accumulating the bytes actually
    /// read (volume accounting for `push_upstream_bytes`) — a prefix of the
    /// wire, since the final read stops at the head-end marker.
    #[tokio::test]
    async fn final_head_read_parses_interim_1xx() {
        let wire = b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello"
            .to_vec();
        let mut r = Seeded(wire.clone(), 11);
        let (rh, interims, body_prefix, raw) =
            read_final_response_head(&mut r).await.expect("final head");
        assert_eq!(rh.status_line, "HTTP/1.1 200 OK");
        assert_eq!(interims.len(), 1);
        assert_eq!(interims[0].status_line, "HTTP/1.1 100 Continue");
        // The remaining body bytes still sit in the reader (read-chunk
        // dependent): prefix + remainder must reconstruct the full body.
        let mut rest: Vec<u8> = Vec::new();
        loop {
            let mut tmp = [0u8; 64];
            let n = r.read(&mut tmp).await.expect("read rest");
            if n == 0 {
                break;
            }
            rest.extend_from_slice(&tmp[..n]);
        }
        let mut body = body_prefix;
        body.extend_from_slice(&rest);
        assert_eq!(body, b"hello", "prefix + in-flight bytes must be the full body");
        assert!(
            wire.starts_with(&raw) && raw.len() <= wire.len(),
            "raw must be exactly the bytes read so far (a prefix of the wire), got len {} of {}",
            raw.len(),
            wire.len()
        );
    }

    #[test]
    fn interims_exclude_101_and_finals() {
        assert!(is_interim_status("HTTP/1.1 100 Continue"));
        assert!(is_interim_status("HTTP/1.1 102 Processing"));
        assert!(!is_interim_status("HTTP/1.1 101 Switching Protocols"));
        assert!(!is_interim_status("HTTP/1.1 200 OK"));
        assert!(!is_interim_status("garbage"));
    }

    /// H-02: an upstream dribbling interim 1xx heads forever must fail
    /// closed — more than `MAX_INTERIM_HEADS` of them is an endless-interim
    /// DoS, not a legitimate response.
    #[tokio::test]
    async fn endless_interim_chain_fails_closed() {
        let mut wire = Vec::new();
        for _ in 0..(MAX_INTERIM_HEADS + 1) {
            wire.extend_from_slice(b"HTTP/1.1 100 Continue\r\n\r\n");
        }
        wire.extend_from_slice(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
        let mut r = Seeded(wire, 8192);
        let err = match read_final_response_head(&mut r).await {
            Ok(_) => panic!("endless interims must fail closed"),
            Err(e) => e,
        };
        assert!(err.contains("too many interim"), "got: {err}");
    }

    /// H-02: even under the interim count, the CUMULATIVE bytes consumed
    /// (which are re-rendered to the guest) are capped at `HEADER_LIMIT`.
    #[tokio::test]
    async fn interim_chain_bytes_are_cumulatively_capped() {
        let mut wire = Vec::new();
        let big = "X-Filler: ".repeat(HEADER_LIMIT / MAX_INTERIM_HEADS / 10); // ~8 KiB per head
        for _ in 0..MAX_INTERIM_HEADS {
            wire.extend_from_slice(format!("HTTP/1.1 100 Continue\r\n{big}\r\n\r\n").as_bytes());
        }
        wire.extend_from_slice(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
        // 8 heads × ~8.2 KiB > 64 KiB: the cumulative cap must trip before
        // the final head is reached.
        let mut r = Seeded(wire, 16 * 1024);
        let err = match read_final_response_head(&mut r).await {
            Ok(_) => panic!("the interim chain must hit the cumulative byte cap"),
            Err(e) => e,
        };
        assert!(err.contains("64 KiB"), "got: {err}");
    }

    /// M-02 rendering: `Connection: close` is injected on the final head
    /// (one response per TLS connection) and keep-alive framing headers are
    /// dropped; interims are rendered bare.
    #[test]
    fn render_response_injects_connection_close() {
        let head = ResponseHead {
            status_line: "HTTP/1.1 200 OK".to_string(),
            headers: vec![
                ("content-length".to_string(), "5".to_string()),
                ("keep-alive".to_string(), "timeout=5".to_string()),
                ("connection".to_string(), "keep-alive".to_string()),
            ],
        };
        let clean: Vec<(String, String)> = head
            .headers
            .iter()
            .filter(|(n, _)| n != "keep-alive" && n != "connection")
            .cloned()
            .collect();
        let rendered = render_response(&head, &clean, Some(("connection", "close")));
        let text = String::from_utf8_lossy(&rendered);
        assert!(text.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(text.contains("content-length: 5\r\n"));
        assert!(text.contains("connection: close\r\n"));
        assert!(!text.contains("keep-alive"), "keep-alive must be dropped: {text}");
        assert!(text.ends_with("\r\n\r\n"));
    }
}

#[cfg(test)]
mod leaf_cache_tests {
    use super::*;
    use std::time::Duration;

    /// Poll a tokio oneshot to completion from a sync test.
    fn recv_blocking(rx: &mut oneshot::Receiver<LeafResult>) -> LeafResult {
        for _ in 0..400 {
            if let Ok(v) = rx.try_recv() {
                return v;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        panic!("leaf material never arrived");
    }

    /// M-02: the in-memory leaf cache serves repeat connections to the same
    /// host without touching disk (or spawning a thread). After the first
    /// generation, the on-disk `certs/` dir is deleted; a second leaf
    /// request must still deliver byte-identical material — the cache-hit
    /// path is the only way it can.
    #[test]
    fn leaf_cache_serves_material_without_disk() {
        let dir = std::env::temp_dir().join(format!(
            "vb-egress-io-leaf-cache-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let ca = crate::certs::ensure_ca(&dir).expect("CA");
        let cache_dir = dir.join("certs");
        let slot: LeafSlot = Arc::new(StdMutex::new(None));
        let mut provider = RealMitmLeafProvider::new(slot.clone(), cache_dir.clone(), ca);

        // First call: thread + disk generation.
        let (tx, mut rx) = oneshot::channel();
        *slot.lock().expect("slot") = Some(PendingLeaf { outcome_tx: tx });
        let status = provider.leaf("127.0.0.1", 443);
        assert!(matches!(status, LeafStatus::Pending));
        let first = recv_blocking(&mut rx).expect("first material");
        // The generated leaf must have hit the disk cache.
        assert!(cache_dir.join(cache_key("127.0.0.1") + ".pem").is_file());

        // Delete the disk cache: only the in-memory cache can serve now.
        std::fs::remove_dir_all(&cache_dir).expect("remove cache dir");
        let (tx, mut rx) = oneshot::channel();
        *slot.lock().expect("slot") = Some(PendingLeaf { outcome_tx: tx });
        let status = provider.leaf("127.0.0.1", 443);
        assert!(matches!(status, LeafStatus::Pending));
        // Cache hit: delivered synchronously through the oneshot.
        let second = rx.try_recv().expect("cache hit must deliver immediately").expect("second material");
        assert_eq!(first.cert_der, second.cert_der);
        assert_eq!(first.key_der, second.key_der);
    }

    fn cache_key(host: &str) -> String {
        vb_hash::sha256_hex(normalize_host(host).as_bytes())
    }

    /// H-04: an in-memory cache entry whose material is NOT signed by the
    /// provider's current CA (rotated/foreign CA) must be dropped and
    /// regenerated — never served.
    #[test]
    fn cached_wrong_ca_entry_is_regenerated() {
        let dir = std::env::temp_dir().join(format!(
            "vb-egress-io-leaf-wrongca-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let ca = crate::certs::ensure_ca(&dir).expect("CA");
        let cache_dir = dir.join("certs");
        let slot: LeafSlot = Arc::new(StdMutex::new(None));
        let mut provider = RealMitmLeafProvider::new(slot.clone(), cache_dir.clone(), ca);
        std::fs::create_dir_all(&cache_dir).expect("cache dir");

        // Plant a leaf minted under a DIFFERENT CA (fresh scratch dir) into
        // the in-memory cache: the per-hit CA check must reject it.
        let other_dir = std::env::temp_dir().join(format!(
            "vb-egress-io-leaf-wrongca-other-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let other_ca = crate::certs::ensure_ca(&other_dir).expect("other CA");
        let foreign = crate::certs::generate_leaf(
            "wrongca.example.com",
            &other_ca,
            &other_dir.join("certs"),
        )
        .expect("foreign leaf");
        provider.cache.lock().expect("cache").insert(
            normalize_host("wrongca.example.com").to_string(),
            CachedLeaf {
                material: Arc::new(foreign.clone()),
                seq: 0,
            },
        );

        let (tx, mut rx) = oneshot::channel();
        *slot.lock().expect("slot") = Some(PendingLeaf { outcome_tx: tx });
        let status = provider.leaf("wrongca.example.com", 443);
        assert!(matches!(status, LeafStatus::Pending));
        let got = recv_blocking(&mut rx).expect("regenerated material");
        assert_ne!(
            got.cert_der, foreign.cert_der,
            "wrong-CA in-memory entry must NOT be served"
        );
        assert!(
            crate::certs::leaf_reusable(&got.cert_der, &provider.ca),
            "regenerated material must be signed by the CURRENT CA"
        );
        // The stale entry was dropped and the fresh one inserted.
        let cache = provider.cache.lock().expect("cache");
        let entry = cache.get(&normalize_host("wrongca.example.com").to_string()).expect("fresh entry");
        assert_eq!(entry.material.cert_der, got.cert_der);
    }

    /// H-04: the in-memory cache is capped (FIFO): past `LEAF_CACHE_CAP`
    /// entries the oldest are evicted, and the newest generation survives.
    #[test]
    fn leaf_cache_is_capped_fifo() {
        let dir = std::env::temp_dir().join(format!(
            "vb-egress-io-leaf-cap-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let ca = crate::certs::ensure_ca(&dir).expect("CA");
        let cache_dir = dir.join("certs");
        let slot: LeafSlot = Arc::new(StdMutex::new(None));
        let mut provider = RealMitmLeafProvider::new(slot.clone(), cache_dir.clone(), ca);
        std::fs::create_dir_all(&cache_dir).expect("cache dir");

        // Preload past the cap with dummy entries (oldest first). Their
        // seqs stay below the real counter, so the real generation below
        // is never the eviction victim.
        provider
            .seq
            .store((LEAF_CACHE_CAP + 16) as u64, std::sync::atomic::Ordering::Relaxed);
        let mut cache = provider.cache.lock().expect("cache");
        let dummy = Arc::new(LeafMaterial { cert_der: Vec::new(), key_der: Vec::new() });
        for i in 0..LEAF_CACHE_CAP + 8 {
            cache.insert(
                format!("old-{i}.example.com"),
                CachedLeaf { material: Arc::clone(&dummy), seq: i as u64 },
            );
        }
        drop(cache);

        // One real miss: drives the insert-side eviction.
        let (tx, mut rx) = oneshot::channel();
        *slot.lock().expect("slot") = Some(PendingLeaf { outcome_tx: tx });
        assert!(matches!(provider.leaf("fresh.example.com", 443), LeafStatus::Pending));
        recv_blocking(&mut rx).expect("fresh material");

        let cache = provider.cache.lock().expect("cache");
        assert_eq!(cache.len(), LEAF_CACHE_CAP, "cache must be trimmed to the cap");
        assert!(
            cache.contains_key(&normalize_host("fresh.example.com").to_string()),
            "the newest entry must survive eviction"
        );
        assert!(
            !cache.contains_key("old-0.example.com") && !cache.contains_key("old-7.example.com"),
            "the OLDEST preloaded entries must be evicted"
        );
    }

    /// H-04: concurrent first-time misses for the SAME host coalesce in
    /// memory — every caller receives the winner's material, the in-flight
    /// cell is deregistered, and nothing deadlocks even when 8 callers
    /// arrive while generation is still under way.
    #[test]
    fn concurrent_misses_coalesce_to_identical_material() {
        let dir = std::env::temp_dir().join(format!(
            "vb-egress-io-leaf-coalesce-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let ca = crate::certs::ensure_ca(&dir).expect("CA");
        let cache_dir = dir.join("certs");
        let provider = Arc::new(StdMutex::new(RealMitmLeafProvider::new(
            Arc::new(StdMutex::new(None)),
            cache_dir,
            ca,
        )));

        const N: usize = 8;
        let mut handles = Vec::new();
        for _ in 0..N {
            let provider = Arc::clone(&provider);
            handles.push(std::thread::spawn(move || {
                // The pending-leaf handoff must be atomic with leaf() (as
                // the session driver does under the service lock), or a
                // racer may steal a peer's one-shot.
                let (status, mut rx) = {
                    let mut provider = provider.lock().expect("provider");
                    let (tx, rx) = oneshot::channel();
                    provider
                        .slot
                        .lock()
                        .expect("slot")
                        .replace(PendingLeaf { outcome_tx: tx });
                    (provider.leaf("coalesce.example.com", 443), rx)
                };
                assert!(matches!(status, LeafStatus::Pending));
                recv_blocking(&mut rx).expect("coalesced material")
            }));
        }
        let mut materials = Vec::new();
        for h in handles {
            materials.push(h.join().expect("caller thread"));
        }
        let first = &materials[0].cert_der;
        for m in &materials[1..] {
            assert_eq!(&m.cert_der, first, "all coalesced callers must receive identical material");
        }
        // The in-flight cell is deregistered once generation completes.
        let provider = provider.lock().expect("provider");
        assert!(
            provider.inflight.lock().expect("inflight").is_empty(),
            "in-flight entry must be removed after generation"
        );
        assert!(provider.cache.lock().expect("cache").contains_key("coalesce.example.com"));
    }
}

#[cfg(test)]
mod trust_tests {
    //! C-14 regressions for the upstream trust store: the OS-native loader
    //! must honour a set `SSL_CERT_FILE` (the pre-fix fixed-path list ignored
    //! it entirely), `egress.caCertFile` must stay additive with the native
    //! bundle, and the combined store must verify a fixture-issued chain
    //! against a real TLS origin. The rcgen fixture PKI mirrors the
    //! `tests/mitm.rs` upstream-origin machinery (no new test deps).

    use super::*;
    use rcgen::{
        date_time_ymd, BasicConstraints, Certificate, CertificateParams, DnType,
        ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair, KeyUsagePurpose, SanType,
        PKCS_ECDSA_P256_SHA256,
    };
    use std::ffi::OsString;

    /// The env-var-mutating tests serialize on this (the process env is
    /// global; `cargo test` runs tests in threads).
    static ENV_LOCK: StdMutex<()> = StdMutex::new(());

    /// Normalizes BOTH `SSL_CERT_FILE` and `SSL_CERT_DIR` for one test and
    /// restores their previous values on drop. `SSL_CERT_DIR` must be
    /// removed even when a test only cares about `SSL_CERT_FILE`: the
    /// loader's env dispatch prefers the directory branch when it is set,
    /// and an ambient dir (some dev hosts inject one) would otherwise leak
    /// unrelated roots into the assertions.
    struct TrustEnvGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
        prev_file: Option<OsString>,
        prev_dir: Option<OsString>,
    }

    impl TrustEnvGuard {
        /// `SSL_CERT_FILE` = `path`, `SSL_CERT_DIR` removed.
        fn with_file(path: &Path) -> Self {
            let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let guard = TrustEnvGuard {
                _lock: lock,
                prev_file: std::env::var_os("SSL_CERT_FILE"),
                prev_dir: std::env::var_os("SSL_CERT_DIR"),
            };
            std::env::set_var("SSL_CERT_FILE", path);
            std::env::remove_var("SSL_CERT_DIR");
            guard
        }

        /// Both removed — tests that need the platform-store path regardless
        /// of the ambient environment.
        fn cleared() -> Self {
            let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let guard = TrustEnvGuard {
                _lock: lock,
                prev_file: std::env::var_os("SSL_CERT_FILE"),
                prev_dir: std::env::var_os("SSL_CERT_DIR"),
            };
            std::env::remove_var("SSL_CERT_FILE");
            std::env::remove_var("SSL_CERT_DIR");
            guard
        }
    }

    impl Drop for TrustEnvGuard {
        fn drop(&mut self) {
            match &self.prev_file {
                Some(v) => std::env::set_var("SSL_CERT_FILE", v),
                None => std::env::remove_var("SSL_CERT_FILE"),
            }
            match &self.prev_dir {
                Some(v) => std::env::set_var("SSL_CERT_DIR", v),
                None => std::env::remove_var("SSL_CERT_DIR"),
            }
        }
    }

    /// Write `bytes` to a unique temp `.pem` and return the path (callers
    /// remove it after the assertion).
    fn scratch_pem(tag: &str, bytes: &[u8]) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "vb-egress-io-c14-{tag}-{}-{nanos}.pem",
            std::process::id()
        ));
        std::fs::write(&path, bytes).expect("write fixture pem");
        path
    }

    /// Fixture upstream CA (mirrors `tests/mitm.rs::test_ca`; ECDSA P-256
    /// like the pinned production seam): (key, cert, PEM bytes).
    fn fixture_ca() -> (KeyPair, Certificate, Vec<u8>) {
        let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).expect("fixture CA key");
        let cert = ca_params().self_signed(&key).expect("fixture CA self-sign");
        let pem = cert.pem().into_bytes();
        (key, cert, pem)
    }

    fn ca_params() -> CertificateParams {
        let mut params = CertificateParams::new(Vec::new()).expect("empty SAN params");
        params
            .distinguished_name
            .push(DnType::CommonName, "ValenceBox C-14 Test CA");
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        params.not_before = date_time_ymd(2026, 1, 1);
        params.not_after = date_time_ymd(2036, 1, 1);
        params
    }

    /// Origin leaf for 127.0.0.1 signed by the fixture CA (IP SAN — the
    /// upstream path verifies the literal, C-01 routing included).
    fn fixture_leaf(ca_key: &KeyPair) -> (KeyPair, Certificate) {
        let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).expect("fixture leaf key");
        let mut params = CertificateParams::new(Vec::new()).expect("empty SAN params");
        params.distinguished_name.push(DnType::CommonName, "127.0.0.1");
        params.is_ca = IsCa::ExplicitNoCa;
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature, KeyUsagePurpose::KeyEncipherment];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        params.subject_alt_names = vec![SanType::IpAddress("127.0.0.1".parse().expect("ip"))];
        params.not_before = date_time_ymd(2026, 1, 1);
        params.not_after = date_time_ymd(2036, 1, 1);
        let issuer = Issuer::new(ca_params(), ca_key);
        let cert = params.signed_by(&key, &issuer).expect("fixture leaf sign");
        (key, cert)
    }

    fn leaf_material(leaf_key: &KeyPair, leaf_cert: &Certificate) -> LeafMaterial {
        LeafMaterial {
            cert_der: leaf_cert.der().as_ref().to_vec(),
            key_der: leaf_key.serialize_der(),
        }
    }

    /// One-shot TLS origin serving the fixture leaf (accepts one connection,
    /// answers one request, closes). Returns the bound address.
    async fn spawn_fixture_origin(material: &LeafMaterial) -> std::net::SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind fixture origin");
        let addr = listener.local_addr().expect("fixture origin addr");
        let material = material.clone();
        tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else { return };
            let Ok(config) = build_server_config(&material) else { return };
            let Ok(mut tls) = TlsAcceptor::from(config).accept(stream).await else { return };
            let mut buf = [0u8; 4096];
            let _ = tls.read(&mut buf).await; // consume the request head
            let _ = tls
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok")
                .await;
            let _ = tls.shutdown().await;
        });
        addr
    }

    /// Connect to `addr` with the client config, verify the fixture chain,
    /// and exchange one request/response. Every step is bounded; a trust
    /// failure surfaces as a failed `.expect` (the driver's 502 class).
    async fn handshake_verifies_chain(client_tls: &Arc<rustls::ClientConfig>, addr: std::net::SocketAddr) {
        let connector = TlsConnector::from(client_tls.clone());
        let name = rustls::pki_types::ServerName::try_from("127.0.0.1".to_string()).expect("server name");
        let stream = tokio::time::timeout(Duration::from_secs(10), tokio::net::TcpStream::connect(addr))
            .await
            .expect("tcp connect timeout")
            .expect("tcp connect");
        let mut tls = tokio::time::timeout(Duration::from_secs(10), connector.connect(name, stream))
            .await
            .expect("TLS handshake timeout")
            .expect("upstream TLS must verify the fixture-issued chain");
        tls.write_all(b"GET / HTTP/1.1\r\nhost: 127.0.0.1\r\nconnection: close\r\n\r\n")
            .await
            .expect("write request");
        let mut resp = Vec::new();
        tokio::time::timeout(Duration::from_secs(10), tls.read_to_end(&mut resp))
            .await
            .expect("response read timeout")
            .expect("response read");
        assert!(resp.starts_with(b"HTTP/1.1 200"), "response: {}", String::from_utf8_lossy(&resp));
    }

    /// C-14 core regression: a set `SSL_CERT_FILE` pointing at a fixture
    /// bundle must populate the upstream trust store. Pre-fix the fixed-path
    /// loader ignored the env var entirely (the store held only the two
    /// hard-coded bundles, never the fixture). With the env override the
    /// platform store is not consulted, so exactly one root must load.
    #[test]
    fn ssl_cert_file_fixture_populates_store() {
        let (_ca_key, _ca_cert, ca_pem) = fixture_ca();
        let bundle = scratch_pem("bundle-store", &ca_pem);
        let _guard = TrustEnvGuard::with_file(&bundle);
        let roots = build_upstream_root_store(None).expect("root store");
        assert_eq!(roots.len(), 1, "SSL_CERT_FILE fixture must be the only root (OpenSSL override semantics)");
        let _ = std::fs::remove_file(&bundle);
    }

    /// `egress.caCertFile` stays additive with the native bundle: with
    /// `SSL_CERT_FILE` carrying a first fixture and `caCertFile` a second,
    /// the store must hold both (2 distinct CAs).
    #[test]
    fn ca_cert_file_is_additive_with_native_bundle() {
        let (_key_a, _cert_a, pem_a) = fixture_ca();
        let (_key_b, _cert_b, pem_b) = fixture_ca();
        let bundle = scratch_pem("bundle-additive", &pem_b);
        let _guard = TrustEnvGuard::with_file(&bundle);
        let ca_file = scratch_pem("cacert-additive", &pem_a);
        let roots = build_upstream_root_store(Some(&ca_file)).expect("root store");
        assert_eq!(roots.len(), 2, "caCertFile must add to the SSL_CERT_FILE bundle");
        let _ = std::fs::remove_file(&bundle);
        let _ = std::fs::remove_file(&ca_file);
    }

    /// The fail-closed read contract: an unreadable `egress.caCertFile` is a
    /// hard error (unchanged by C-14; the explicit anchor must never be
    /// silently dropped).
    #[test]
    fn missing_ca_cert_file_is_a_hard_error() {
        let _guard = TrustEnvGuard::cleared();
        let err = build_upstream_root_store(Some(Path::new("/nonexistent/vb-c14-missing-ca.pem"))).unwrap_err();
        assert!(err.contains("egress.caCertFile read failed"), "unexpected error: {err}");
    }

    /// End-to-end red/green: the `SSL_CERT_FILE`-loaded store verifies a
    /// fixture-issued chain against a real TLS origin. Pre-fix this fails at
    /// the handshake (the env bundle was ignored; the fixture CA was never
    /// trusted — the driver's 502 class).
    #[tokio::test]
    async fn ssl_cert_file_bundle_verifies_fixture_chain() {
        let (ca_key, _ca_cert, ca_pem) = fixture_ca();
        let (leaf_key, leaf_cert) = fixture_leaf(&ca_key);
        let material = leaf_material(&leaf_key, &leaf_cert);
        let bundle = scratch_pem("bundle-e2e", &ca_pem);
        let _guard = TrustEnvGuard::with_file(&bundle);
        let addr = spawn_fixture_origin(&material).await;
        let client_tls = build_client_config(None).expect("client config");
        handshake_verifies_chain(&client_tls, addr).await;
        let _ = std::fs::remove_file(&bundle);
    }

    /// End-to-end guard: the explicit `caCertFile` path (no env override)
    /// verifies the same fixture chain — the documented corporate-root
    /// anchor keeps working alongside the native loader.
    #[tokio::test]
    async fn ca_cert_file_verifies_fixture_chain() {
        let (ca_key, _ca_cert, ca_pem) = fixture_ca();
        let (leaf_key, leaf_cert) = fixture_leaf(&ca_key);
        let material = leaf_material(&leaf_key, &leaf_cert);
        let ca_file = scratch_pem("cacert-e2e", &ca_pem);
        let _guard = TrustEnvGuard::cleared();
        let addr = spawn_fixture_origin(&material).await;
        let client_tls = build_client_config(Some(&ca_file)).expect("client config");
        handshake_verifies_chain(&client_tls, addr).await;
        let _ = std::fs::remove_file(&ca_file);
    }
}

