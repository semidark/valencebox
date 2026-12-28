//! Per-connection driver tasks: the tokio side that feeds the vb-proxy
//! service machine and executes its actions. One task per session owns the
//! client socket's read half and the session's event channels; every service
//! call happens under the shared service lock, briefly, and the dial slot is
//! set/cleared inside the same lock hold so sessions cannot interleave dials.
//!
//! Explicit pipeline (TS `handleRequest`/`handleConnect` via `http.Server`
//! on the injected socket): parse the request head, admit, submit, then
//! either the forward exchange or the tunnel relay. Transparent pipeline
//! (`injectTransparentConnection`): admit, submit the `tproxy:` target,
//! peek the first bytes (150 ms window, TS `peekTimer`), dispatch on the
//! machine's classification.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;

use std::time::{Duration, Instant};

use tokio::io::AsyncReadExt;
use tokio::net::tcp::OwnedReadHalf;
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, Mutex, Notify};
use vb_egress::decision::{parse_connect_target, ProxyRequest};
use vb_egress::host::normalize_host;
use vb_proxy::dial::DialTarget;
use vb_proxy::{
    Acceptance, Action, CloseCause, EgressProxyService, LeafHandle, SessionId, SessionPhase,
    SubmitOutcome, Transport,
};

use crate::config::ProxyConfig;
use crate::dial::{dial_target, ConnectSlot, DialResult, PendingDial};
use crate::forward::{forward_plain, ForwardReq};
use crate::mitm::{run_mitm, LeafResult, LeafSlot, MitmHandoff, PendingLeaf};
use crate::stream::{spawn_upstream_read_pump, spawn_write_pump, StreamCmd, TokioDuplex, UpEvent};

/// Request-head size cap (fail-closed; TS relies on the HTTP parser limits).
pub(crate) const HEADER_LIMIT: usize = 64 * 1024;
/// Bound on reading a request head off an admitted explicit client (H-03):
/// a silent client holds its admission slot at most this long (the TS oracle
/// relies on socket timeouts; the cap makes idle-connection DoS bounded).
pub(crate) const HEAD_READ_TIMEOUT: Duration = Duration::from_secs(15);
/// Transparent peek window (`egress-proxy.ts` `peekTimer`).
const PEEK_WINDOW: Duration = Duration::from_millis(150);
/// Stream queue depth per direction (bounded copies; see `stream.rs`).
const STREAM_QUEUE: usize = 64;
/// How long a session waits for the injected leaf actor before
/// failing (the CA/leaf generation runs on a spawned std::thread).
const LEAF_TIMEOUT: Duration = Duration::from_secs(15);

/// Shared server state owned by every session task.
pub(crate) struct Shared {
    pub(crate) service: Rc<Mutex<EgressProxyService>>,
    pub(crate) connect_slot: ConnectSlot,
    /// One-shot leaf-outcome handoff for the MITM leaf actor (same
    /// session-attribution pattern as `connect_slot`; see `mitm.rs`).
    pub(crate) leaf_slot: LeafSlot,
    /// Tick-dial outcome echo (H-01): SessionId → the owning session task's
    /// dial-result channel, so an `Action::Dial` emitted by the injected
    /// clock (housekeeping beat or a session's own peek-timeout `tick`) is
    /// performed with session attribution and its outcome reaches the right
    /// relay — no global `connect_slot` is involved on the tick path.
    pub(crate) dial_echo: DialEcho,
    /// Upstream-re-encryption TLS config (system trust + `caCertFile`),
    /// built at server start when MITM is enabled.
    pub(crate) client_tls: Option<Arc<rustls::ClientConfig>>,
    pub(crate) cfg: ProxyConfig,
    pub(crate) epoch: Instant,
    /// Live session-task counter, shared with the server handle so the
    /// worker can surface `egressStats.activeConnections` (M7).
    pub(crate) active: Arc<AtomicUsize>,
    pub(crate) stopping: Arc<AtomicBool>,
    pub(crate) drained: Notify,
}

impl Shared {
    pub(crate) fn now_ms(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64
    }
}

/// The tick-dial outcome echo registry. Session tasks register their dial
/// result channel under their session id right after admission and
/// unregister when their task exits; whoever performs a tick-emitted
/// `Action::Dial` (server housekeeping or the session's own peek-timeout
/// path) delivers the outcome through `send`, so the owning session task —
/// the only code wiring that session's pumps under the service lock —
/// reports it via `dial_outcome`.
#[derive(Clone)]
pub(crate) struct DialEcho {
    map: Arc<StdMutex<BTreeMap<SessionId, mpsc::Sender<DialResult>>>>,
}

/// Unregisters a session's dial channel when the owning task exits.
pub(crate) struct DialEchoGuard {
    echo: DialEcho,
    id: SessionId,
}

impl DialEcho {
    pub(crate) fn new() -> Self {
        DialEcho { map: Arc::new(StdMutex::new(BTreeMap::new())) }
    }

    /// Register `tx` as the outcome channel for `id`; the returned guard
    /// removes the entry when the session task exits.
    pub(crate) fn register(&self, id: SessionId, tx: mpsc::Sender<DialResult>) -> DialEchoGuard {
        self.map.lock().expect("dial echo").insert(id, tx);
        DialEchoGuard { echo: self.clone(), id }
    }

    /// Deliver a dial outcome to the owning session's relay channel.
    /// Returns false when the session task is gone — the outcome (a
    /// connected stream or a failure) is dropped, which is the correct
    /// no-op: the machine was already joined by the task's close reports
    /// (or a late `dial_outcome` would just destroy the stream).
    pub(crate) fn send(&self, id: SessionId, result: DialResult) -> bool {
        let tx = self.map.lock().expect("dial echo").get(&id).cloned();
        match tx {
            Some(tx) => tx.try_send(result).is_ok(),
            None => false,
        }
    }
}

impl Drop for DialEchoGuard {
    fn drop(&mut self) {
        self.echo.map.lock().expect("dial echo").remove(&self.id);
    }
}

/// Drive one tick-emitted [`Action::Dial`](vb_proxy::Action): spawn a
/// per-session dial actor that performs the real dial (direct or chained)
/// and delivers the outcome through the session's registered dial channel
/// ([`DialEcho`]), attributed by the action's own session id (H-01). The
/// owning session task — the only code wiring that session's upstream pumps —
/// reports it via `dial_outcome`.
pub(crate) fn drive_tick_dial(shared: &Rc<Shared>, id: SessionId, target: DialTarget) {
    let shared = Rc::clone(shared);
    tokio::task::spawn_local(async move {
        let result = dial_target(&target, shared.cfg.dial_timeout).await;
        // Session gone (close reported / shutdown): dropping the outcome is
        // correct — the machine joins without waiting for a report.
        let _ = shared.dial_echo.send(id, result);
    });
}

/// Counts live session tasks so `shutdown` can await the drain. The count is
/// raised on construction and released on drop, so it is exactly the number of
/// session tasks between those two points (a decrement-only counter would
/// underflow `active` and make the shutdown drain wait out its whole grace).
pub(crate) struct ActiveGuard(Rc<Shared>);

impl ActiveGuard {
    pub(crate) fn new(shared: Rc<Shared>) -> Self {
        shared.active.fetch_add(1, Ordering::SeqCst);
        Self(shared)
    }
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::SeqCst);
        self.0.drained.notify_waiters();
    }
}

// ---- Request head parsing -------------------------------------------------

pub(crate) struct ReqHead {
    pub(crate) method: String,
    pub(crate) target: String,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) rest: Vec<u8>,
}

pub(crate) fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4)
}

/// Parse a complete request head from `buf`; `None` until `\r\n\r\n` arrives.
pub(crate) fn parse_head(buf: &[u8]) -> Option<(ReqHead, usize)> {
    let end = find_header_end(buf)?;
    let head = &buf[..end - 4];
    let mut lines = head
        .split(|b| *b == b'\n')
        .map(|line| if line.last() == Some(&b'\r') { &line[..line.len() - 1] } else { line });
    let request_line = lines.next()?;
    let mut parts = request_line.split(|b| *b == b' ');
    let method = String::from_utf8_lossy(parts.next()?).trim().to_string();
    let target = String::from_utf8_lossy(parts.next()?).trim().to_string();
    if method.is_empty() || target.is_empty() {
        return None;
    }
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let colon = line.iter().position(|b| *b == b':')?;
        let name = String::from_utf8_lossy(&line[..colon]).trim().to_ascii_lowercase();
        let value = String::from_utf8_lossy(&line[colon + 1..]).trim().to_string();
        headers.push((name, value));
    }
    Some((ReqHead { method, target, headers, rest: buf[end..].to_vec() }, end))
}

/// Read until a complete request head (bounded), like the TS parser's cap.
async fn read_head(r: &mut OwnedReadHalf) -> Option<ReqHead> {
    let mut buf: Vec<u8> = Vec::new();
    let mut tmp = [0u8; 8192];
    loop {
        if let Some((head, _)) = parse_head(&buf) {
            return Some(head);
        }
        if buf.len() >= HEADER_LIMIT {
            return None;
        }
        let n = r.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
}

fn header<'a>(head: &'a ReqHead, name: &str) -> Option<&'a str> {
    head.headers.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
}

pub(crate) fn content_len(head: &ReqHead) -> Option<u64> {
    header(head, "content-length").and_then(|v| v.trim().parse().ok())
}

/// Split `host[:port]` (bracketed IPv6 allowed); default port when absent.
fn split_hostport(raw: &str, default_port: u16) -> (String, u16) {
    let raw = raw.trim();
    if let Some(rest) = raw.strip_prefix('[') {
        if let Some(close) = rest.find(']') {
            let host = format!("[{}]", &rest[..close]);
            let port = rest[close + 1..].strip_prefix(':').and_then(|p| p.parse().ok());
            return (host, port.unwrap_or(default_port));
        }
    }
    match raw.rsplit_once(':') {
        Some((h, p)) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => {
            (h.to_string(), p.parse().unwrap_or(default_port))
        }
        _ => (raw.to_string(), default_port),
    }
}

/// `authority-and-path` (after `http://`) → (authority, origin-form path).
fn split_abs_url(rest: &str) -> (String, String) {
    let cut = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = rest[..cut].to_string();
    let tail = &rest[cut..];
    let path = if tail.is_empty() {
        "/".to_string()
    } else {
        let end = tail.find(['?', '#']).unwrap_or(tail.len());
        tail[..end].to_string()
    };
    (authority, path)
}

/// Origin-form/absolute-form request target → origin-form path for forwarding.
pub(crate) fn request_path(target: &str) -> String {
    if target.starts_with('/') || target.starts_with('*') {
        return target.to_string();
    }
    for scheme in ["http://", "https://"] {
        if let Some(rest) = target.strip_prefix(scheme) {
            let (_, path) = split_abs_url(rest);
            return path;
        }
    }
    format!("/{target}")
}

// ---- Explicit pipeline ----------------------------------------------------

enum Classified {
    Connect { host: String, port: u16 },
    Forward { host: String, port: u16, path: String },
    Bad { status: u16, body: String },
}

fn classify_explicit(head: &ReqHead) -> Classified {
    if head.method.eq_ignore_ascii_case("CONNECT") {
        return match parse_connect_target(&head.target) {
            Ok((host, port)) => Classified::Connect { host, port },
            Err(e) => Classified::Bad { status: 400, body: format!("invalid CONNECT target: {e:?}\n") },
        };
    }
    if let Some(rest) = head.target.strip_prefix("http://") {
        let (authority, path) = split_abs_url(rest);
        let (host, port) = split_hostport(&authority, 80);
        let host = normalize_host(&host);
        if host.is_empty() {
            return Classified::Bad { status: 400, body: "invalid request target\n".to_string() };
        }
        return Classified::Forward { host, port, path };
    }
    if head.target.starts_with("https://") {
        // Upstream TLS (TS `forwardRequest` https branch) is not implemented
        // by this driver — fail closed instead of forwarding in the clear.
        return Classified::Bad { status: 501, body: "https:// forwarding not implemented\n".to_string() };
    }
    if head.target.starts_with('/') {
        let Some(host_hdr) = header(head, "host") else {
            return Classified::Bad { status: 403, body: "Egress denied: no host header\n".to_string() };
        };
        let (host, port) = split_hostport(host_hdr, 80);
        let host = normalize_host(&host);
        if host.is_empty() {
            return Classified::Bad { status: 403, body: "Egress denied: no host header\n".to_string() };
        }
        return Classified::Forward { host, port, path: head.target.clone() };
    }
    Classified::Bad { status: 400, body: "unsupported request target\n".to_string() }
}

fn raw_response(status: u16, reason: &str, body: &str) -> Vec<u8> {
    format!("HTTP/1.1 {status} {reason}\r\nConnection: close\r\nContent-Type: text/plain\r\n\r\n{body}").into_bytes()
}

pub(crate) async fn run_explicit(shared: Rc<Shared>, socket: TcpStream) {
    let _guard = ActiveGuard::new(shared.clone());
    let peer = socket.peer_addr().map(|a| a.ip().to_string()).unwrap_or_else(|_| "?".into());
    let (mut rr, wh) = socket.into_split();
    let (tx, rx) = mpsc::channel::<StreamCmd>(STREAM_QUEUE);
    spawn_write_pump(wh, rx);
    let (outcome_tx, outcome_rx) = mpsc::channel::<DialResult>(1);
    let (leaf_tx, leaf_rx) = oneshot::channel::<LeafResult>();
    let (up_tx, up_rx) = mpsc::channel::<UpEvent>(8);
    let duplex = TokioDuplex::new(tx.clone());
    let id: SessionId = {
        let mut svc = shared.service.lock().await;
        match svc.accept(Transport::Explicit, peer, Box::new(duplex)) {
            Acceptance::Admitted(id) => id,
            _ => return, // 503 written / stopping: the pump tears the socket down
        }
    };
    // H-03: the connection is admitted BEFORE the request head arrives (TS
    // `trackConnection` runs when the socket connects, not when the request
    // parses), and the head read is bounded by HEAD_READ_TIMEOUT so a silent
    // client cannot occupy its admission slot forever. On head failure the
    // admitted session is joined (End), releasing the slot.
    let head = match tokio::time::timeout(HEAD_READ_TIMEOUT, read_head(&mut rr)).await {
        Ok(Some(head)) => head,
        Ok(None) | Err(_) => {
            let mut svc = shared.service.lock().await;
            svc.client_closed(id, CloseCause::End);
            return;
        }
    };

    let mut classified = classify_explicit(&head);
    // H-04 (explicit): an absolute-form target with a `Host:` header naming
    // a DIFFERENT host must not smuggle an unapproved target into the
    // route (TS `handleRequest` host-header check). Fail closed with the
    // standard deny body when the mismatched header host is not allowed by
    // policy; an allowed mismatch is tolerated and the URL authority still
    // routes (no header-driven redirection — TS's `isIpAddress` reroute is
    // intentionally not reproduced; see the H-04 deviation note).
    if let Classified::Forward { host, .. } = &classified {
        if let Some(hdr) = header(&head, "host") {
            let hdr_host = normalize_host(hdr);
            if hdr_host != *host {
                let allowed = {
                    let svc = shared.service.lock().await;
                    svc.host_allowed(&hdr_host)
                };
                if !allowed {
                    classified = Classified::Bad {
                        status: 403,
                        body: format!("Egress denied: host '{hdr_host}' is not allowed\n"),
                    };
                }
            }
        }
    }

    let (req, forward_path, mitm_host, mitm_port) = match classified {
        Classified::Bad { status, body } => {
            let reason = match status {
                403 => "Forbidden",
                501 => "Not Implemented",
                _ => "Bad Request",
            };
            let _ = tx.send(StreamCmd::Data(raw_response(status, reason, &body))).await;
            let _ = tx.send(StreamCmd::End).await;
            // H-03 join: the connection was already admitted above.
            let mut svc = shared.service.lock().await;
            svc.client_closed(id, CloseCause::End);
            return;
        }
        Classified::Connect { host, port } => {
            // Keep a copy for the MITM leaf handoff (the request owns the
            // original).
            let target = (host.clone(), port);
            (ProxyRequest::Connect { host, port }, String::new(), target.0, target.1)
        }
        Classified::Forward { host, port, path } => {
            (ProxyRequest::ForwardHttp { host, port }, path, String::new(), 0)
        }
    };
    let auth = header(&head, "proxy-authorization").map(str::to_string);
    let outcome = {
        let mut svc = shared.service.lock().await;
        // Both one-shot slots are primed: exactly one of dial/leaf fires
        // inside the transition, the other is cleared below (sessions cannot
        // interleave because the whole call happens under one lock hold).
        *shared.connect_slot.lock().expect("connect slot") = Some(PendingDial { outcome_tx });
        *shared.leaf_slot.lock().expect("leaf slot") = Some(PendingLeaf { outcome_tx: leaf_tx });
        let outcome = svc.submit_request(id, &req, auth.as_deref());
        let _ = shared.connect_slot.lock().expect("connect slot").take();
        let _ = shared.leaf_slot.lock().expect("leaf slot").take();
        outcome
    };
    match outcome {
        SubmitOutcome::Allowed { action } => match action {
            Action::Forward { target, .. } => {
                let fq = ForwardReq {
                    method: &head.method,
                    path: &forward_path,
                    headers: head.headers.clone(),
                    content_len: content_len(&head),
                };
                let result = forward_plain(
                    &shared.service,
                    id,
                    &target,
                    &fq,
                    &mut rr,
                    &tx,
                    &shared.cfg,
                )
                .await;
                if let Err(msg) = result {
                    let _ = tx
                        .send(StreamCmd::Data(raw_response(502, "Bad Gateway", &format!("{msg}\n"))))
                        .await;
                    let _ = tx.send(StreamCmd::End).await;
                }
                let mut svc = shared.service.lock().await;
                svc.client_closed(id, CloseCause::End);
                svc.upstream_closed(id, CloseCause::End);
            }
            Action::MitmConnect { .. } => {
                // The leaf actor answers `Pending` and delivers through
                // `leaf_outcome`, so a Ready handoff from submit is
                // unreachable with this driver's provider. Tear down
                // defensively.
                let mut svc = shared.service.lock().await;
                svc.client_closed(id, CloseCause::Error);
                svc.upstream_closed(id, CloseCause::Error);
            }
            Action::None | Action::Dial { .. } => {
                let mitm_pending = {
                    let svc = shared.service.lock().await;
                    svc.session_view(id)
                        .map(|v| v.phase == SessionPhase::MitmPreparing)
                        .unwrap_or(false)
                };
                if mitm_pending {
                    // Buffer early TLS bytes (the CONNECT head's rest) into
                    // the machine BEFORE leaf_outcome snapshots pending_head;
                    // they are replayed into the TLS handshake.
                    if !head.rest.is_empty() {
                        let mut svc = shared.service.lock().await;
                        svc.push_client_bytes(id, &head.rest);
                    }
                    await_leaf_and_run(&shared, id, leaf_rx, rr, tx, &mitm_host, mitm_port).await;
                } else {
                    // CONNECT with a dial in flight: buffer the head bytes now
                    // so the machine flushes them in order on attach, then
                    // relay.
                    if !head.rest.is_empty() {
                        let mut svc = shared.service.lock().await;
                        svc.push_client_bytes(id, &head.rest);
                    }
                    tunnel_relay(&shared, id, rr, outcome_rx, up_rx, up_tx).await;
                }
            }
        },
        _ => {
            // Denied / rate-limited / ignored: the machine wrote the response
            // (or destroyed the stream); join the session slot.
            let mut svc = shared.service.lock().await;
            svc.client_closed(id, CloseCause::End);
        }
    }
}

/// Secret-host MITM flow after the machine reported `Action::None` with the
/// session parked in `MitmPreparing`: wait for the leaf actor's material,
/// deliver `leaf_outcome` to the machine (which writes the explicit 200 and
/// hands back the TLS-able `head`), then hand the socket to [`run_mitm`].
async fn await_leaf_and_run(
    shared: &Rc<Shared>,
    id: SessionId,
    leaf_rx: oneshot::Receiver<LeafResult>,
    rr: OwnedReadHalf,
    tx: mpsc::Sender<StreamCmd>,
    host: &str,
    port: u16,
) {
    let material = match tokio::time::timeout(LEAF_TIMEOUT, leaf_rx).await {
        Ok(Ok(Ok(material))) => material,
        Ok(Ok(Err(msg))) => {
            // Fail-closed: the machine writes 502 (explicit) or destroys
            // (transparent); join both sides.
            let mut svc = shared.service.lock().await;
            svc.leaf_outcome(id, Err(msg));
            svc.client_closed(id, CloseCause::End);
            svc.upstream_closed(id, CloseCause::End);
            return;
        }
        Ok(Err(_)) | Err(_) => {
            let mut svc = shared.service.lock().await;
            svc.leaf_outcome(id, Err("leaf generation timed out".to_string()));
            svc.client_closed(id, CloseCause::End);
            svc.upstream_closed(id, CloseCause::End);
            return;
        }
    };
    let action = {
        let mut svc = shared.service.lock().await;
        svc.leaf_outcome(id, Ok(LeafHandle { host: host.to_string(), port }))
    };
    match action {
        Action::MitmConnect { host, port, head, .. } => {
            run_mitm(
                shared,
                id,
                MitmHandoff { rr, tx, host, port, material, head },
            )
            .await
        }
        _ => {
            // Session died while the leaf was cooking.
            let mut svc = shared.service.lock().await;
            svc.client_closed(id, CloseCause::Error);
            svc.upstream_closed(id, CloseCause::Error);
        }
    }
}

// ---- Tunnel relay ----------------------------------------------------------

/// Relay loop for an approved tunnel with a dial in flight: client bytes go
/// through the machine to the upstream duplex, upstream events through the
/// machine back to the client duplex; either side's close ends the session.
async fn tunnel_relay(
    shared: &Rc<Shared>,
    id: SessionId,
    mut rr: OwnedReadHalf,
    mut outcome_rx: mpsc::Receiver<DialResult>,
    mut up_rx: mpsc::Receiver<UpEvent>,
    up_tx: mpsc::Sender<UpEvent>,
) {
    let mut outcome_pending = true;
    let mut up_open = true;
    let mut buf = vec![0u8; shared.cfg.copy_chunk];
    loop {
        tokio::select! {
            outcome = outcome_rx.recv(), if outcome_pending => {
                outcome_pending = false;
                match outcome {
                    Some(Ok((stream, prefill))) => {
                        // Owned halves: the write pump takes `OwnedWriteHalf`
                        // (concrete now that FlushTake hands it back).
                        let (ur, uw) = stream.into_split();
                        let (utx, urx) = mpsc::channel::<StreamCmd>(STREAM_QUEUE);
                        spawn_write_pump(uw, urx);
                        spawn_upstream_read_pump(ur, up_tx.clone(), shared.cfg.copy_chunk);
                        let mut svc = shared.service.lock().await;
                        svc.dial_outcome(id, Ok(Box::new(TokioDuplex::new(utx))));
                        if !prefill.is_empty() {
                            svc.push_upstream_bytes(id, &prefill);
                        }
                    }
                    Some(Err(msg)) => {
                        let mut svc = shared.service.lock().await;
                        svc.dial_outcome(id, Err(msg)); // 502 written (explicit)
                        return;
                    }
                    None => return,
                }
            }
            n = rr.read(&mut buf) => {
                match n {
                    Ok(0) | Err(_) => {
                        let mut svc = shared.service.lock().await;
                        svc.client_closed(id, CloseCause::End);
                        return;
                    }
                    Ok(n) => {
                        let mut svc = shared.service.lock().await;
                        svc.push_client_bytes(id, &buf[..n]);
                    }
                }
            }
            ev = up_rx.recv(), if up_open => {
                up_open = matches!(ev, Some(UpEvent::Bytes(_)));
                match ev {
                    Some(UpEvent::Bytes(b)) => {
                        let mut svc = shared.service.lock().await;
                        svc.push_upstream_bytes(id, &b);
                    }
                    Some(UpEvent::Closed) | None => {
                        // TS: upstream close destroys the client socket too.
                        let mut svc = shared.service.lock().await;
                        svc.upstream_closed(id, CloseCause::End);
                        return;
                    }
                }
            }
        }
    }
}

// ---- Transparent (tproxy) pipeline -----------------------------------------

/// Result of the transparent peek read (`egress-proxy.ts` `peekTimer`
/// window). `Eof` and `Error` abort the session BEFORE any dial: a client
/// that closes during the peek must not consume a dial (the machine's
/// `tick` documents EOF as the peer of a timeout — reported via
/// `client_closed`, never a dial action).
enum Peek {
    /// Bytes arrived inside the window: dispatch protocol classification.
    Bytes(Vec<u8>),
    /// Clean EOF inside the window.
    Eof,
    /// Read error inside the window.
    Error,
    /// Window elapsed with no bytes: the injected clock's `tick` consumes
    /// the peek deadline and emits the raw-tunnel dial.
    TimedOut,
}

pub(crate) async fn run_transparent(shared: Rc<Shared>, socket: TcpStream, host: String, port: u16) {
    let _guard = ActiveGuard::new(shared.clone());
    let peer = socket.peer_addr().map(|a| a.ip().to_string()).unwrap_or_else(|_| "?".into());
    let (mut rr, wh) = socket.into_split();
    let (tx, rx) = mpsc::channel::<StreamCmd>(STREAM_QUEUE);
    spawn_write_pump(wh, rx);
    let (outcome_tx, outcome_rx) = mpsc::channel::<DialResult>(1);
    let (leaf_tx, leaf_rx) = oneshot::channel::<LeafResult>();
    let (up_tx, up_rx) = mpsc::channel::<UpEvent>(8);
    let duplex = TokioDuplex::new(tx.clone());
    let id: SessionId = {
        let mut svc = shared.service.lock().await;
        match svc.accept(Transport::Transparent, peer, Box::new(duplex)) {
            Acceptance::Admitted(id) => id,
            _ => return,
        }
    };
    // H-01: register this session's dial-result channel so a tick-emitted
    // `Action::Dial` (housekeeping beat or this session's own peek-timeout
    // tick) is performed with session attribution and the outcome reaches
    // this relay. The guard unregisters when the task exits.
    let _dial_echo = shared.dial_echo.register(id, outcome_tx.clone());
    let outcome = {
        let mut svc = shared.service.lock().await;
        *shared.connect_slot.lock().expect("connect slot") = Some(PendingDial { outcome_tx: outcome_tx.clone() });
        let outcome = svc.submit_transparent(id, host.clone(), port);
        let _ = shared.connect_slot.lock().expect("connect slot").take();
        outcome
    };
    if !matches!(outcome, SubmitOutcome::Allowed { action: Action::None }) {
        // Denied (machine destroyed the stream) / rate-limited / ignored.
        let mut svc = shared.service.lock().await;
        svc.client_closed(id, CloseCause::End);
        return;
    }
    // Peek window: first bytes dispatch the protocol, the deadline falls back
    // to a raw tunnel (`tick`).
    let mut peekable = vec![0u8; shared.cfg.copy_chunk];
    let peek = match tokio::time::timeout(PEEK_WINDOW, rr.read(&mut peekable)).await {
        Ok(Ok(0)) => Peek::Eof,
        Ok(Ok(n)) => Peek::Bytes(peekable[..n].to_vec()),
        Ok(Err(_)) => Peek::Error,
        Err(_) => Peek::TimedOut,
    };
    let action = match &peek {
        Peek::Bytes(data) => {
            let mut svc = shared.service.lock().await;
            // Both one-shot slots are primed: the peek dispatch may dial
            // (raw tunnel / forward route) or request a MITM leaf
            // (TLS + secret host); the other slot is cleared below.
            *shared.connect_slot.lock().expect("connect slot") = Some(PendingDial { outcome_tx: outcome_tx.clone() });
            *shared.leaf_slot.lock().expect("leaf slot") = Some(PendingLeaf { outcome_tx: leaf_tx });
            let action = svc.push_client_bytes(id, data);
            let _ = shared.connect_slot.lock().expect("connect slot").take();
            let _ = shared.leaf_slot.lock().expect("leaf slot").take();
            action
        }
        Peek::Eof | Peek::Error => {
            // Peek abort: join the session, never dial.
            let mut svc = shared.service.lock().await;
            svc.client_closed(id, CloseCause::End);
            return;
        }
        Peek::TimedOut => {
            // H-01: the peek deadline is consumed by the injected clock's
            // tick (never a connect-slot-primed submit). Drive every
            // emitted `Action::Dial` with the action's OWN session id —
            // the housekeeping beat can dial for sessions other than this
            // one — delivering outcomes through the dial echo.
            let actions = {
                let mut svc = shared.service.lock().await;
                svc.tick(shared.now_ms())
            };
            for act in actions {
                if let Action::Dial { id: dial_id, target } = act {
                    drive_tick_dial(&shared, dial_id, target);
                }
            }
            Action::None
        }
    };
    match action {
        Action::Forward { target, .. } => {
            // Plain HTTP: the peek chunk may be a partial head; complete it
            // (bounded by HEAD_READ_TIMEOUT, H-03).
            let mut acc = match &peek {
                Peek::Bytes(data) => data.clone(),
                _ => unreachable!("Forward dispatch only follows a Bytes peek"),
            };
            let mut tmp = [0u8; 8192];
            let head = loop {
                if let Some((h, _)) = parse_head(&acc) {
                    break h;
                }
                if acc.len() >= HEADER_LIMIT {
                    let mut svc = shared.service.lock().await;
                    svc.client_closed(id, CloseCause::Error);
                    return;
                }
                match tokio::time::timeout(HEAD_READ_TIMEOUT, rr.read(&mut tmp)).await {
                    Ok(Ok(0)) | Ok(Err(_)) | Err(_) => {
                        let mut svc = shared.service.lock().await;
                        svc.client_closed(id, CloseCause::End);
                        return;
                    }
                    Ok(Ok(n)) => acc.extend_from_slice(&tmp[..n]),
                }
            };
            // H-04 (transparent): a `Host:` header naming a DIFFERENT host
            // than the tproxy target must not smuggle an unapproved target
            // into the route (TS `handleTransparentHttpRequest` check). Fail
            // closed with the standard deny body when the mismatched header
            // host is not allowed by policy; an allowed mismatch is
            // tolerated and the tproxy target still routes.
            let target_host = normalize_host(&host);
            if let Some(hdr) = header(&head, "host") {
                let hdr_host = normalize_host(hdr);
                if hdr_host != target_host {
                    let allowed = {
                        let svc = shared.service.lock().await;
                        svc.host_allowed(&hdr_host)
                    };
                    if !allowed {
                        let _ = tx
                            .send(StreamCmd::Data(raw_response(
                                403,
                                "Forbidden",
                                &format!("Egress denied: host '{hdr_host}' is not allowed\n"),
                            )))
                            .await;
                        let _ = tx.send(StreamCmd::End).await;
                        let mut svc = shared.service.lock().await;
                        svc.client_closed(id, CloseCause::End);
                        return;
                    }
                }
            }
            let path = request_path(&head.target);
            let fq = ForwardReq {
                method: &head.method,
                path: &path,
                headers: head.headers.clone(),
                content_len: content_len(&head),
            };
            let result = forward_plain(
                &shared.service,
                id,
                &target,
                &fq,
                &mut rr,
                &tx,
                &shared.cfg,
            )
            .await;
            if let Err(msg) = result {
                let _ = tx
                    .send(StreamCmd::Data(raw_response(502, "Bad Gateway", &format!("{msg}\n"))))
                    .await;
                let _ = tx.send(StreamCmd::End).await;
            }
            let mut svc = shared.service.lock().await;
            svc.client_closed(id, CloseCause::End);
            svc.upstream_closed(id, CloseCause::End);
        }
        _ => {
            let mitm_pending = {
                let svc = shared.service.lock().await;
                svc.session_view(id)
                    .map(|v| v.phase == SessionPhase::MitmPreparing)
                    .unwrap_or(false)
            };
            if mitm_pending {
                // TLS + secret host under MITM: the peeked ClientHello is
                // already buffered in the machine's pending_head
                // (`start_mitm_with_head`) — do NOT push extra bytes here.
                await_leaf_and_run(&shared, id, leaf_rx, rr, tx, &host, port).await;
            } else {
                // Raw tunnel (or dial pending): the peeked head is already
                // buffered by the machine's peek dispatch.
                tunnel_relay(&shared, id, rr, outcome_rx, up_rx, up_tx).await;
            }
        }
    }
}
