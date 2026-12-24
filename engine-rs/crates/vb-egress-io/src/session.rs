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

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::rc::Rc;
use std::sync::Arc;

use std::time::{Duration, Instant};

use tokio::io::AsyncReadExt;
use tokio::net::tcp::OwnedReadHalf;
use tokio::net::TcpStream;
use tokio::sync::{mpsc, Mutex, Notify};
use vb_egress::decision::{parse_connect_target, ProxyRequest};
use vb_egress::host::normalize_host;
use vb_proxy::{
    Acceptance, Action, CloseCause, EgressProxyService, SessionId, SubmitOutcome, Transport,
};

use crate::config::ProxyConfig;
use crate::dial::{ConnectSlot, DialResult, PendingDial};
use crate::forward::{forward_plain, ForwardReq};
use crate::stream::{spawn_upstream_read_pump, spawn_write_pump, StreamCmd, TokioDuplex, UpEvent};

/// Request-head size cap (fail-closed; TS relies on the HTTP parser limits).
const HEADER_LIMIT: usize = 64 * 1024;
/// Transparent peek window (`egress-proxy.ts` `peekTimer`).
const PEEK_WINDOW: Duration = Duration::from_millis(150);
/// Stream queue depth per direction (bounded copies; see `stream.rs`).
const STREAM_QUEUE: usize = 64;

/// Shared server state owned by every session task.
pub(crate) struct Shared {
    pub(crate) service: Rc<Mutex<EgressProxyService>>,
    pub(crate) connect_slot: ConnectSlot,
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

/// Counts live session tasks so `shutdown` can await the drain.
pub(crate) struct ActiveGuard(pub(crate) Rc<Shared>);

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

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4)
}

/// Parse a complete request head from `buf`; `None` until `\r\n\r\n` arrives.
fn parse_head(buf: &[u8]) -> Option<(ReqHead, usize)> {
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

fn content_len(head: &ReqHead) -> Option<u64> {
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
fn request_path(target: &str) -> String {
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
    let _guard = ActiveGuard(shared.clone());
    let peer = socket.peer_addr().map(|a| a.ip().to_string()).unwrap_or_else(|_| "?".into());
    let (mut rr, wh) = socket.into_split();
    let Some(head) = read_head(&mut rr).await else { return };
    let (tx, rx) = mpsc::channel::<StreamCmd>(STREAM_QUEUE);
    spawn_write_pump(wh, rx);

    let (req, forward_path) = match classify_explicit(&head) {
        Classified::Bad { status, body } => {
            let reason = match status {
                403 => "Forbidden",
                501 => "Not Implemented",
                _ => "Bad Request",
            };
            let _ = tx.send(StreamCmd::Data(raw_response(status, reason, &body))).await;
            let _ = tx.send(StreamCmd::End).await;
            return;
        }
        Classified::Connect { host, port } => (ProxyRequest::Connect { host, port }, String::new()),
        Classified::Forward { host, port, path } => (ProxyRequest::ForwardHttp { host, port }, path),
    };
    let auth = header(&head, "proxy-authorization").map(str::to_string);

    let (outcome_tx, outcome_rx) = mpsc::channel::<DialResult>(1);
    let (up_tx, up_rx) = mpsc::channel::<UpEvent>(8);
    let duplex = TokioDuplex::new(tx.clone());
    let id: SessionId = {
        let mut svc = shared.service.lock().await;
        match svc.accept(Transport::Explicit, peer, Box::new(duplex)) {
            Acceptance::Admitted(id) => id,
            _ => return, // 503 written / stopping: the pump tears the socket down
        }
    };
    let outcome = {
        let mut svc = shared.service.lock().await;
        *shared.connect_slot.lock().expect("connect slot") = Some(PendingDial { outcome_tx });
        let outcome = svc.submit_request(id, &req, auth.as_deref());
        // Clear an unconsumed slot (forward/deny paths never dial).
        let _ = shared.connect_slot.lock().expect("connect slot").take();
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
                // MITM is disabled in this driver (the leaf provider always
                // fails); unreachable. Tear down defensively.
                let mut svc = shared.service.lock().await;
                svc.client_closed(id, CloseCause::Error);
            }
            Action::None | Action::Dial { .. } => {
                // CONNECT with a dial in flight: buffer the head bytes now so
                // the machine flushes them in order on attach, then relay.
                if !head.rest.is_empty() {
                    let mut svc = shared.service.lock().await;
                    svc.push_client_bytes(id, &head.rest);
                }
                tunnel_relay(&shared, id, rr, outcome_rx, up_rx, up_tx).await;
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
                        let (ur, uw) = tokio::io::split(stream);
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

pub(crate) async fn run_transparent(shared: Rc<Shared>, socket: TcpStream, host: String, port: u16) {
    let _guard = ActiveGuard(shared.clone());
    let peer = socket.peer_addr().map(|a| a.ip().to_string()).unwrap_or_else(|_| "?".into());
    let (mut rr, wh) = socket.into_split();
    let (tx, rx) = mpsc::channel::<StreamCmd>(STREAM_QUEUE);
    spawn_write_pump(wh, rx);
    let (outcome_tx, outcome_rx) = mpsc::channel::<DialResult>(1);
    let (up_tx, up_rx) = mpsc::channel::<UpEvent>(8);
    let duplex = TokioDuplex::new(tx.clone());
    let id: SessionId = {
        let mut svc = shared.service.lock().await;
        match svc.accept(Transport::Transparent, peer, Box::new(duplex)) {
            Acceptance::Admitted(id) => id,
            _ => return,
        }
    };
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
    let mut buf = vec![0u8; shared.cfg.copy_chunk];
    let first: Option<Vec<u8>> = match tokio::time::timeout(PEEK_WINDOW, rr.read(&mut buf)).await {
        Ok(Ok(n)) if n > 0 => Some(buf[..n].to_vec()),
        _ => None,
    };
    let action = match &first {
        Some(bytes) => {
            let mut svc = shared.service.lock().await;
            *shared.connect_slot.lock().expect("connect slot") = Some(PendingDial { outcome_tx });
            let action = svc.push_client_bytes(id, bytes);
            let _ = shared.connect_slot.lock().expect("connect slot").take();
            action
        }
        None => {
            let mut svc = shared.service.lock().await;
            *shared.connect_slot.lock().expect("connect slot") = Some(PendingDial { outcome_tx });
            svc.tick(shared.now_ms());
            let _ = shared.connect_slot.lock().expect("connect slot").take();
            Action::None
        }
    };
    match action {
        Action::Forward { target, .. } => {
            // Plain HTTP: the peek chunk may be a partial head; complete it.
            let mut acc = first.clone().unwrap_or_default();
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
                match rr.read(&mut tmp).await {
                    Ok(0) | Err(_) => {
                        let mut svc = shared.service.lock().await;
                        svc.client_closed(id, CloseCause::End);
                        return;
                    }
                    Ok(n) => acc.extend_from_slice(&tmp[..n]),
                }
            };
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
            // Raw tunnel (or dial pending): the peeked head is already
            // buffered by the machine's peek dispatch.
            tunnel_relay(&shared, id, rr, outcome_rx, up_rx, up_tx).await;
        }
    }
}
