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
use crate::mitm::{
    wait_or_stopped, run_mitm, LeafResult, LeafSlot, MitmHandoff, PendingLeaf, Wait,
};
use crate::stream::{spawn_upstream_read_pump, spawn_write_pump, StreamCmd, TokioDuplex, UpEvent};

/// Request-head size cap (fail-closed; TS relies on the HTTP parser limits).
pub(crate) const HEADER_LIMIT: usize = 64 * 1024;
/// Bound on reading a request head off an admitted explicit client (H-03):
/// a silent client holds its admission slot at most this long (the TS oracle
/// relies on socket timeouts; the cap makes idle-connection DoS bounded).
pub(crate) const HEAD_READ_TIMEOUT: Duration = Duration::from_secs(15);
/// Transparent peek window (`egress-proxy.ts` `peekTimer`).
const PEEK_WINDOW: Duration = Duration::from_millis(150);
/// Stall threshold for the per-direction write-pump queues (C-02): the
/// session relay stops feeding a direction while its pump has this many
/// commands pending (the pump itself is unbounded; see `stream.rs`).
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
    /// Woken while `stopping` is set (on the shutdown control path and on
    /// every housekeeping beat): long driver waits — MITM TLS/handshake and
    /// head reads, leaf waits — race this so `ProxyServer::shutdown()` is
    /// not stalled by in-flight sessions (M-02).
    pub(crate) stopped: Notify,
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
/// Fail-closed on malformed line framing (M-03): a bare `\r` inside a
/// request or header line — anywhere but as the final byte of a CRLF line —
/// is rejected exactly like Node's HTTP parser rejects it.
pub(crate) fn parse_head(buf: &[u8]) -> Option<(ReqHead, usize)> {
    let end = find_header_end(buf)?;
    let head = &buf[..end - 4];
    let mut lines = head.split(|b| *b == b'\n').peekable();
    let mut request_line = lines.next()?;
    // The request line must not contain a bare `\r` either (a trailing CR
    // from its CRLF is stripped; any interior CR is request smuggling).
    if let Some(pos) = request_line.iter().position(|b| *b == b'\r') {
        if pos != request_line.len() - 1 {
            return None;
        }
        request_line = &request_line[..request_line.len() - 1];
    }
    let mut parts = request_line.split(|b| *b == b' ');
    let method = String::from_utf8_lossy(parts.next()?).trim().to_string();
    let target = String::from_utf8_lossy(parts.next()?).trim().to_string();
    if method.is_empty() || target.is_empty() {
        return None;
    }
    let mut headers = Vec::new();
    while let Some(line) = lines.next() {
        let is_last = lines.peek().is_none();
        // M-03: header lines must end CRLF (RFC 7230 §3.5) — a bare-LF
        // line (with or without content) is invalid framing and a known
        // request-smuggling shape. The split's trailing empty item (the
        // `\n` of the final CRLF) is the terminator artifact, not a line,
        // and the FINAL header line's `\r` is consumed by the terminator
        // itself — so only non-final lines are required to carry it.
        let ends_cr = line.last() == Some(&b'\r');
        let line = if ends_cr { &line[..line.len() - 1] } else { line };
        if line.contains(&b'\r') {
            return None; // stray interior CR — smuggling shape
        }
        if line.is_empty() {
            if is_last {
                break; // terminator artifact
            }
            return None; // bare-LF blank line
        }
        if !is_last && !ends_cr {
            return None; // bare-LF header line
        }
        let colon = line.iter().position(|b| *b == b':')?;
        let raw_name = String::from_utf8_lossy(&line[..colon]);
        let name = raw_name.trim();
        // M-03: an empty header name (`: value`) is malformed.
        if name.is_empty() {
            return None;
        }
        let value = String::from_utf8_lossy(&line[colon + 1..]).trim().to_string();
        headers.push((name.to_ascii_lowercase(), value));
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

/// How many headers with this (lowercased) name are present. RFC 7230 §5.4:
/// a request with more than one `Host:` field is malformed — the ambiguity
/// lets a second value bypass policy checks that only look at the first
/// (H-01), so it must be refused, not forwarded verbatim.
fn count_headers(head: &ReqHead, name: &str) -> usize {
    head.headers.iter().filter(|(n, _)| n == name).count()
}

/// Parse the request's declared Content-Length. `Ok(None)` when absent;
/// `Ok(Some(n))` when every `content-length` header agrees on a well-formed
/// decimal value. `Err` on an unparseable value or on conflicting
/// duplicates (M-03: the old code silently forwarded invalid or conflicting
/// lengths with `has_body = false` — fail closed with 400 instead).
pub(crate) fn content_len(head: &ReqHead) -> Result<Option<u64>, String> {
    let mut value: Option<u64> = None;
    for (name, v) in &head.headers {
        if name != "content-length" {
            continue;
        }
        let n = v
            .trim()
            .parse::<u64>()
            .map_err(|_| format!("invalid content-length: {v:?}"))?;
        match value {
            Some(p) if p != n => {
                return Err(format!("conflicting content-length: {p} and {n}"));
            }
            _ => value = Some(n),
        }
    }
    Ok(value)
}

/// Split `host[:port]` (bracketed IPv6 allowed); default port when absent.
/// `Err` on a port that is not a well-formed decimal or overflows `u16`
/// (M-03: `:99999` or `:abc` must be 400, not silently coerced to the
/// default port like Node's HTTP parser rejects them).
fn split_hostport(raw: &str, default_port: u16) -> Result<(String, u16), ()> {
    let raw = raw.trim();
    if let Some(rest) = raw.strip_prefix('[') {
        if let Some(close) = rest.find(']') {
            let host = format!("[{}]", &rest[..close]);
            let port = match rest[close + 1..].strip_prefix(':') {
                None => default_port,
                Some(p) => p.parse::<u16>().map_err(|_| ())?,
            };
            return Ok((host, port));
        }
    }
    match raw.rsplit_once(':') {
        Some((h, p)) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => {
            Ok((h.to_string(), p.parse::<u16>().map_err(|_| ())?))
        }
        // An explicit but malformed port (non-numeric, or overflowing u16)
        // fails closed instead of being treated as part of the hostname.
        Some((_h, p)) if !p.is_empty() => Err(()),
        _ => Ok((raw.to_string(), default_port)),
    }
}

/// C-04: fail-closed host validation. A host containing any of the WHATWG
/// "forbidden host code points" that can survive authority splitting —
/// `@ \ / ? # %`, whitespace, control chars, DEL, non-ASCII — must be 400.
/// (Mirror of `vb-egress::upstream::forbidden_host_char`, minus `:` and
/// brackets, which the host/port splitter has already consumed.)
///
/// The TS-era URL parser stripped `@` userinfo and treated `\` as a
/// separator, but this driver splits authorities verbatim, so without this
/// check `foo@evil.com` (or `evil.com\@allowed.com`) would reach policy as
/// a literal string — and hosts resolve by DNS ignoring userinfo, letting
/// such a target bypass a `denyHosts: ["evil.com"]` rule.
pub(crate) fn host_has_forbidden_chars(host: &str) -> bool {
    host.chars().any(|c| {
        (c as u32) <= 0x20
            || c == '\u{7f}'
            || !c.is_ascii()
            || matches!(c, '%' | '#' | '/' | '?' | '@' | '\\' | '<' | '>' | '^' | '|')
    })
}

/// `authority-and-path` (after `http://`) → (authority, origin-form path).
/// C-09: the path preserves the `?query` (a `GET http://host/search?q=1`
/// must forward `q=1`, matching the oracle's `pathname + search`); only the
/// `#fragment` is truncated.
fn split_abs_url(rest: &str) -> (String, String) {
    let cut = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = rest[..cut].to_string();
    let tail = &rest[cut..];
    if tail.is_empty() {
        return (authority, "/".to_string());
    }
    if tail.starts_with('?') {
        // Query-only target (`http://host?q=1`): the origin-form path is
        // `/?q=1`, never an empty path.
        return (authority, format!("/{tail}"));
    }
    if tail.starts_with('#') {
        return (authority, "/".to_string());
    }
    // Starts with '/': keep the query, truncate at the fragment.
    let end = tail.find('#').unwrap_or(tail.len());
    (authority, tail[..end].to_string())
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

#[derive(Debug)]
enum Classified {
    Connect { host: String, port: u16 },
    Forward { host: String, port: u16, path: String },
    Bad { status: u16, body: String },
}

fn classify_explicit(head: &ReqHead) -> Classified {
    // H-01: RFC 7230 §5.4 — more than one `Host:` makes the request
    // malformed before any routing or policy logic (a duplicate could name
    // an allowed second value while the first is denied, or vice versa).
    if count_headers(head, "host") > 1 {
        return Classified::Bad { status: 400, body: "multiple host headers\n".to_string() };
    }
    if head.method.eq_ignore_ascii_case("CONNECT") {
        return match parse_connect_target(&head.target) {
            Ok((host, port)) => {
                if host_has_forbidden_chars(&host) {
                    // C-04: `CONNECT foo@evil.com:443` must be 400 — the
                    // resolution host and the policy host would differ.
                    Classified::Bad { status: 400, body: "invalid host in CONNECT target\n".to_string() }
                } else {
                    Classified::Connect { host, port }
                }
            }
            Err(e) => Classified::Bad { status: 400, body: format!("invalid CONNECT target: {e:?}\n") },
        };
    }
    if let Some(rest) = head.target.strip_prefix("http://") {
        let (authority, path) = split_abs_url(rest);
        let (host, port) = match split_hostport(&authority, 80) {
            Ok(v) => v,
            // M-03: a port that overflows u16 must be 400, not silently
            // coerced to the default port.
            Err(()) => {
                return Classified::Bad { status: 400, body: "invalid port in request target\n".to_string() }
            }
        };
        let host = normalize_host(&host);
        if host.is_empty() {
            return Classified::Bad { status: 400, body: "invalid request target\n".to_string() };
        }
        if host_has_forbidden_chars(&host) {
            // C-04: `http://foo@evil.com/`, `http://evil.com\@allowed.com/`.
            return Classified::Bad { status: 400, body: "invalid host in request target\n".to_string() };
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
        let (host, port) = match split_hostport(host_hdr, 80) {
            Ok(v) => v,
            Err(()) => {
                return Classified::Bad { status: 400, body: "invalid port in host header\n".to_string() }
            }
        };
        let host = normalize_host(&host);
        if host.is_empty() {
            return Classified::Bad { status: 403, body: "Egress denied: no host header\n".to_string() };
        }
        if host_has_forbidden_chars(&host) {
            // C-04: userinfo/backslash smuggling via the Host header.
            return Classified::Bad { status: 400, body: "invalid host in host header\n".to_string() };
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
    let (tx, rx) = mpsc::unbounded_channel::<StreamCmd>();
    // C-02: the client write pump's depth counter + drain signal. The relay
    // stalls upstream consumption while this pump has STREAM_QUEUE commands
    // pending and wakes on `client_drained` (the unbounded channel's
    // capacity is infinite, so only the shared counter can measure depth).
    let client_pending = Arc::new(AtomicUsize::new(0));
    let client_drained = Arc::new(Notify::new());
    spawn_write_pump(wh, rx, Arc::clone(&client_pending), Arc::clone(&client_drained));
    let (outcome_tx, outcome_rx) = mpsc::channel::<DialResult>(1);
    let (leaf_tx, leaf_rx) = oneshot::channel::<LeafResult>();
    let (up_tx, up_rx) = mpsc::channel::<UpEvent>(8);
    // M-04: the upstream write pump's queue + drain signal. The channel is
    // created here so the relay can inspect the shared pending counter
    // before the dial lands; the receiver is moved into the pump when the
    // dial outcome arrives.
    let (up_write_tx, up_write_rx) = mpsc::unbounded_channel::<StreamCmd>();
    let up_pending = Arc::new(AtomicUsize::new(0));
    let up_drained = Arc::new(Notify::new());
    let duplex = TokioDuplex::new(tx.clone(), Arc::clone(&client_pending));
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

    let classified = classify_explicit(&head);

    let (req, forward_path, mitm_host, mitm_port) = match classified {
        Classified::Bad { status, body } => {
            let reason = match status {
                403 => "Forbidden",
                501 => "Not Implemented",
                _ => "Bad Request",
            };
            let _ = tx.send(StreamCmd::Data(raw_response(status, reason, &body)));
            let _ = tx.send(StreamCmd::End);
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
            let target = (host.clone(), port);
            (ProxyRequest::ForwardHttp { host, port }, path, target.0, target.1)
        }
    };
    let auth = header(&head, "proxy-authorization").map(str::to_string);
    let out_host = match &req {
        ProxyRequest::Connect { host, .. } | ProxyRequest::ForwardHttp { host, .. } => Some(host.as_str()),
        ProxyRequest::Transparent { .. } => None,
    };
    let outcome = {
        let mut svc = shared.service.lock().await;
        // Both one-shot slots are primed: exactly one of dial/leaf fires
        // inside the transition, the other is cleared below (sessions cannot
        // interleave because the whole call happens under one lock hold).
        *shared.connect_slot.lock().expect("connect slot") = Some(PendingDial { outcome_tx });
        *shared.leaf_slot.lock().expect("leaf slot") = Some(PendingLeaf { outcome_tx: leaf_tx });
        // H-03: judge against the current clock (a long head read may have
        // elapsed rate windows or peek deadlines since the last beat).
        svc.advance_clock(shared.now_ms());
        let outcome = svc.submit_request(id, &req, auth.as_deref());
        let _ = shared.connect_slot.lock().expect("connect slot").take();
        let _ = shared.leaf_slot.lock().expect("leaf slot").take();
        outcome
    };
    match outcome {
        SubmitOutcome::Allowed { action } => {
            // H-01: the H-04 host-mismatch gate runs AFTER the machine's
            // Proxy-Authorization (407) and rate-limit (429) checks — an
            // unauthenticated client must not be able to probe host policy.
            // A forward request with a `Host:` header naming a DIFFERENT
            // host than the route authority is refused unless policy allows
            // it (TS `handleRequest` host-header check; an allowed mismatch
            // is tolerated and the URL authority still routes — no
            // header-driven redirection). CONNECT keeps the TS oracle
            // behavior: only the CONNECT authority is policy-checked.
            if matches!(req, ProxyRequest::ForwardHttp { .. }) {
                if let (Some(out_host), Some(hdr)) = (out_host, header(&head, "host")) {
                    let hdr_host = normalize_host(hdr);
                    if !hdr_host.is_empty() && hdr_host != out_host {
                        let allowed = {
                            let svc = shared.service.lock().await;
                            svc.host_allowed(&hdr_host)
                        };
                        if !allowed {
                            let _ = tx.send(StreamCmd::Data(raw_response(
                                403,
                                "Forbidden",
                                &format!("Egress denied: host '{hdr_host}' is not allowed\n"),
                            )));
                            let _ = tx.send(StreamCmd::End);
                            let mut svc = shared.service.lock().await;
                            svc.client_closed(id, CloseCause::End);
                            svc.upstream_closed(id, CloseCause::End);
                            return;
                        }
                    }
                }
            }
            match action {
            Action::Forward { target, .. } => {
                // M-03: invalid or conflicting Content-Length headers are
                // fail-closed 400 before any upstream byte (the old driver
                // forwarded them verbatim with `has_body = false`).
                let content_len = match content_len(&head) {
                    Ok(v) => v,
                    Err(msg) => {
                        let _ = tx
                            .send(StreamCmd::Data(raw_response(400, "Bad Request", &format!("{msg}\n"))));
                        let _ = tx.send(StreamCmd::End);
                        let mut svc = shared.service.lock().await;
                        svc.client_closed(id, CloseCause::End);
                        svc.upstream_closed(id, CloseCause::End);
                        return;
                    }
                };
                let fq = ForwardReq {
                    method: &head.method,
                    path: &forward_path,
                    headers: head.headers.clone(),
                    content_len,
                };
                // C-08: the body bytes that arrived with the head (`rest`)
                // are re-spliced into the upstream body stream.
                let result = forward_plain(
                    &shared.service,
                    id,
                    &target,
                    &fq,
                    head.rest,
                    &mut rr,
                    &tx,
                    &shared.cfg,
                )
                .await;
                if let Err(err) = result {
                    let _ = tx
                        .send(StreamCmd::Data(raw_response(
                            err.status,
                            err.reason,
                            &format!("{}\n", err.message),
                        )));
                    let _ = tx.send(StreamCmd::End);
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
                    tunnel_relay(
                        &shared,
                        id,
                        rr,
                        outcome_rx,
                        up_rx,
                        up_tx,
                        up_write_tx,
                        up_pending,
                        Some(up_write_rx),
                        client_drained,
                        up_drained,
                        client_pending,
                    )
                    .await;
                }
            }
            }
        }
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
    tx: mpsc::UnboundedSender<StreamCmd>,
    host: &str,
    port: u16,
) {
    // M-02: race the leaf wait against proxy shutdown (a blocked/slow leaf
    // thread must not stall `ProxyServer::shutdown()`; the `stopping`
    // pre-check inside `wait_or_stopped` plus the housekeeping re-notify
    // close the register-after-notify race).
    let material = match wait_or_stopped(shared, LEAF_TIMEOUT, leaf_rx).await {
        Wait::Value(Ok(Ok(material))) => material,
        Wait::Value(Ok(Err(msg))) => {
            // Fail-closed: the machine writes 502 (explicit) or destroys
            // (transparent); join both sides.
            let mut svc = shared.service.lock().await;
            svc.leaf_outcome(id, Err(msg));
            svc.client_closed(id, CloseCause::End);
            svc.upstream_closed(id, CloseCause::End);
            return;
        }
        Wait::Value(Err(_)) | Wait::Timeout => {
            let mut svc = shared.service.lock().await;
            svc.leaf_outcome(id, Err("leaf generation timed out".to_string()));
            svc.client_closed(id, CloseCause::End);
            svc.upstream_closed(id, CloseCause::End);
            return;
        }
        Wait::Stopped => {
            // Shutdown: nothing to answer; join the parked session.
            let mut svc = shared.service.lock().await;
            svc.leaf_outcome(id, Err("proxy stopping".to_string()));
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
///
/// M-04 backpressure: a write pump whose queue saturates
/// (pending depth reaches `STREAM_QUEUE`) back-pressures at the SOURCE side
/// instead of destroying the tunnel (`stream.rs`): while the upstream pump
/// has `STREAM_QUEUE` commands pending it stops reading the client
/// (`stall_upstream`, waking on `up_drained`), and while the client pump is
/// saturated it stops consuming upstream events (`stall_client`, waking on
/// `client_drained`). The pump notifies after every command and on exit; a
/// stall set at saturation therefore always sees further drain notifies, and
/// the flags flip back as the queues empty. Both directions keep flowing;
/// neither ever aborts on momentary backpressure.
#[allow(clippy::too_many_arguments)]
async fn tunnel_relay(
    shared: &Rc<Shared>,
    id: SessionId,
    mut rr: OwnedReadHalf,
    mut outcome_rx: mpsc::Receiver<DialResult>,
    mut up_rx: mpsc::Receiver<UpEvent>,
    up_tx: mpsc::Sender<UpEvent>,
    up_write_tx: mpsc::UnboundedSender<StreamCmd>,
    up_pending: Arc<AtomicUsize>,
    // `Option` so the outcome arm can move it into the pump once (a
    // `select!` arm body may be recompiled across loop iterations).
    mut up_write_rx: Option<mpsc::UnboundedReceiver<StreamCmd>>,
    client_drained: Arc<Notify>,
    up_drained: Arc<Notify>,
    client_pending: Arc<AtomicUsize>,
) {
    let mut outcome_pending = true;
    let mut up_open = true;
    let mut buf = vec![0u8; shared.cfg.copy_chunk];
    loop {
        // C-01: the stall flags are recomputed from LIVE queue depth at the
        // top of every iteration — this is the authoritative stall state, so
        // the notified arms below carry no storage. `up_drained` /
        // `client_drained` notify_one() stores a permit, so saturation is
        // never raced into a lost-wakeup park; a drain that emptied the
        // queue WHILE a stall was set clears the flag here even when every
        // notification already fired, and a dead pump clears it too.
        let stall_upstream = up_pending.load(Ordering::SeqCst) >= STREAM_QUEUE;
        let stall_client = client_pending.load(Ordering::SeqCst) >= STREAM_QUEUE;
        tokio::select! {
            outcome = outcome_rx.recv(), if outcome_pending => {
                outcome_pending = false;
                match outcome {
                    Some(Ok((stream, prefill))) => {
                        // Owned halves: the write pump takes `OwnedWriteHalf`
                        // (concrete now that FlushTake hands it back). The
                        // upstream pump consumes the pre-made `up_write_rx`
                        // and carries this session's `up_drained` signal.
                        let (ur, uw) = stream.into_split();
                        let urx = up_write_rx.take().expect("dial outcome arrives once");
                        spawn_write_pump(uw, urx, Arc::clone(&up_pending), Arc::clone(&up_drained));
                        spawn_upstream_read_pump(ur, up_tx.clone(), shared.cfg.copy_chunk);
                        let mut svc = shared.service.lock().await;
                        svc.dial_outcome(id, Ok(Box::new(TokioDuplex::new(up_write_tx.clone(), Arc::clone(&up_pending)))));
                        if !prefill.is_empty() {
                            svc.push_upstream_bytes(id, &prefill);
                        }
                    }
                    Some(Err(msg)) => {
                        let mut svc = shared.service.lock().await;
                        svc.dial_outcome(id, Err(msg)); // 502 written (explicit)
                        // The machine's fail_500 already released the slot;
                        // report both sides so a late join cannot strand it.
                        svc.client_closed(id, CloseCause::End);
                        svc.upstream_closed(id, CloseCause::End);
                        return;
                    }
                    None => {
                        // Dial channel closed before any outcome (shutdown /
                        // slot torn down). Join both sides so the session can
                        // never park in Authorized forever (C-01).
                        let mut svc = shared.service.lock().await;
                        svc.client_closed(id, CloseCause::End);
                        svc.upstream_closed(id, CloseCause::End);
                        return;
                    }
                }
            }
            n = rr.read(&mut buf), if !stall_upstream => {
                match n {
                    Ok(0) | Err(_) => {
                        // Client EOF/error: join BOTH sides (C-01) — reporting
                        // only `client_closed` leaves the session in `Closing`
                        // forever (upstream_gone is still false), leaking the
                        // slot and the upstream pumps.
                        let mut svc = shared.service.lock().await;
                        svc.client_closed(id, CloseCause::End);
                        svc.upstream_closed(id, CloseCause::End);
                        return;
                    }
                    Ok(n) => {
                        let mut svc = shared.service.lock().await;
                        svc.push_client_bytes(id, &buf[..n]);
                    }
                }
            }
            _ = up_drained.notified(), if stall_upstream => {
                // Drain signal: wake and let the loop-top recompute
                // re-evaluate the stall from live depth.
            }
            ev = up_rx.recv(), if up_open && !stall_client => {
                up_open = matches!(ev, Some(UpEvent::Bytes(_)));
                match ev {
                    Some(UpEvent::Bytes(b)) => {
                        let mut svc = shared.service.lock().await;
                        svc.push_upstream_bytes(id, &b);
                    }
                    Some(UpEvent::Closed) | None => {
                        // TS: upstream close destroys the client socket too.
                        // Join BOTH sides (C-01): the machine's `maybe_join`
                        // needs client_gone && upstream_gone, so a relay exit
                        // that reports only one side would strand the
                        // admission slot forever.
                        let mut svc = shared.service.lock().await;
                        svc.upstream_closed(id, CloseCause::End);
                        svc.client_closed(id, CloseCause::End);
                        return;
                    }
                }
            }
            _ = client_drained.notified(), if stall_client => {
                // Drain signal: wake and let the loop-top recompute
                // re-evaluate the stall from live depth.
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
    let (tx, rx) = mpsc::unbounded_channel::<StreamCmd>();
    // M-04: the client write pump's depth counter + drain signal — the relay
    // stalls upstream consumption while this pump has STREAM_QUEUE commands
    // pending and wakes on it.
    let client_pending = Arc::new(AtomicUsize::new(0));
    let client_drained = Arc::new(Notify::new());
    spawn_write_pump(wh, rx, Arc::clone(&client_pending), Arc::clone(&client_drained));
    let (outcome_tx, outcome_rx) = mpsc::channel::<DialResult>(1);
    let (leaf_tx, leaf_rx) = oneshot::channel::<LeafResult>();
    let (up_tx, up_rx) = mpsc::channel::<UpEvent>(8);
    // M-04: the upstream write pump's queue + drain signal. The channel is
    // created here so the relay can inspect the shared pending counter
    // before the dial lands; the receiver is moved into the pump when the
    // dial outcome arrives.
    let (up_write_tx, up_write_rx) = mpsc::unbounded_channel::<StreamCmd>();
    let up_pending = Arc::new(AtomicUsize::new(0));
    let up_drained = Arc::new(Notify::new());
    let duplex = TokioDuplex::new(tx.clone(), Arc::clone(&client_pending));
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
        // H-03: refresh the machine clock before the peek window opens.
        svc.advance_clock(shared.now_ms());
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
            // M-02: ONE whole-head budget — the deadline is computed once,
            // and every continuation read races the REMAINING time against
            // proxy shutdown. The pre-fix per-read 15 s timeout let a
            // trickling client drip one byte per read and hold the session
            // (and its admission slot) open indefinitely.
            let deadline = tokio::time::Instant::now() + HEAD_READ_TIMEOUT;
            let head = loop {
                if let Some((h, _)) = parse_head(&acc) {
                    break h;
                }
                if acc.len() >= HEADER_LIMIT {
                    let mut svc = shared.service.lock().await;
                    svc.client_closed(id, CloseCause::Error);
                    return;
                }
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                match wait_or_stopped(&shared, remaining, rr.read(&mut tmp)).await {
                    Wait::Value(Ok(0)) | Wait::Value(Err(_)) | Wait::Timeout | Wait::Stopped => {
                        let mut svc = shared.service.lock().await;
                        svc.client_closed(id, CloseCause::End);
                        return;
                    }
                    Wait::Value(Ok(n)) => acc.extend_from_slice(&tmp[..n]),
                }
            };
            // H-01: RFC 7230 §5.4 — a duplicate `Host:` is malformed before
            // any policy routing (transparent path).
            if count_headers(&head, "host") > 1 {
                let _ = tx
                    .send(StreamCmd::Data(raw_response(400, "Bad Request", "multiple host headers\n")));
                let _ = tx.send(StreamCmd::End);
                let mut svc = shared.service.lock().await;
                svc.client_closed(id, CloseCause::End);
                return;
            }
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
                            )));
                        let _ = tx.send(StreamCmd::End);
                        let mut svc = shared.service.lock().await;
                        svc.client_closed(id, CloseCause::End);
                        return;
                    }
                }
            }
            let path = request_path(&head.target);
            // M-03: invalid or conflicting Content-Length headers are
            // fail-closed 400 before any upstream byte (the old driver
            // forwarded them verbatim with `has_body = false`).
            let content_len = match content_len(&head) {
                Ok(v) => v,
                Err(msg) => {
                    let _ = tx
                        .send(StreamCmd::Data(raw_response(400, "Bad Request", &format!("{msg}\n"))));
                    let _ = tx.send(StreamCmd::End);
                    let mut svc = shared.service.lock().await;
                    svc.client_closed(id, CloseCause::End);
                    svc.upstream_closed(id, CloseCause::End);
                    return;
                }
            };
            let fq = ForwardReq {
                method: &head.method,
                path: &path,
                headers: head.headers.clone(),
                content_len,
            };
            // C-08: the peek/head-read body bytes (`rest`) are re-spliced
            // into the upstream body stream.
            let result = forward_plain(
                &shared.service,
                id,
                &target,
                &fq,
                head.rest,
                &mut rr,
                &tx,
                &shared.cfg,
            )
            .await;
            if let Err(err) = result {
                let _ = tx
                    .send(StreamCmd::Data(raw_response(
                        err.status,
                        err.reason,
                        &format!("{}\n", err.message),
                    )));
                let _ = tx.send(StreamCmd::End);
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
                tunnel_relay(
                    &shared,
                    id,
                    rr,
                    outcome_rx,
                    up_rx,
                    up_tx,
                    up_write_tx,
                    up_pending,
                    Some(up_write_rx),
                    client_drained,
                    up_drained,
                    client_pending,
                )
                .await;
            }
        }
    }
}

// ---- parsing unit tests (M-03 / C-09) --------------------------------------

#[cfg(test)]
mod parse_tests {
    use super::*;

    fn parse_one(wire: &str) -> ReqHead {
        let (h, _) = parse_head(wire.as_bytes()).expect("head parses");
        h
    }

    #[test]
    fn parse_head_keeps_body_bytes_in_rest() {
        let head = parse_one(
            "POST /p HTTP/1.1\r\nHost: x\r\nContent-Length: 6\r\n\r\nBODY12",
        );
        assert_eq!(head.method, "POST");
        assert_eq!(head.target, "/p");
        assert_eq!(head.rest, b"BODY12");
    }

    /// M-03: a bare `\r` inside a request or header line (anywhere but as the
    /// final byte of a CRLF line) must fail the parse — the old parser kept
    /// it in the header value and could forward an embedded-CRLF request
    /// (request smuggling).
    #[test]
    fn parse_head_rejects_bare_cr_mid_line() {
        let cases = [
            "GET /p HTTP/1.1\r\nHost: a\rb\r\n\r\n",        // \r in a header value
            "GET /p H\rTTP/1.1\r\nHost: x\r\n\r\n",         // \r in the request line
            "GET /p HTTP/1.1\r\r\nHost: x\r\n\r\n",         // bare \r before \n
            "GET /p HTTP/1.1\nHost: x\r\n\r\n",             // LF-only still fine (classic)...
        ];
        for (i, wire) in cases.iter().enumerate() {
            // ...but the LF-only case remains parseable (HTTP allows bare LF
            // lines on the proxy from the TS parser's perspective).
            if *wire == "GET /p HTTP/1.1\nHost: x\r\n\r\n" {
                assert!(parse_head(wire.as_bytes()).is_some(), "case {i} must parse");
                continue;
            }
            assert!(parse_head(wire.as_bytes()).is_none(), "case {i} must fail: {wire:?}");
        }
    }

    /// M-03: bare-LF lines (anywhere in the header block) and empty header
    /// names are invalid framing — the old parser accepted both (a known
    /// request-smuggling shape). The LF-only REQUEST line stays parseable
    /// (classic HTTP tolerated it, covered in
    /// `parse_head_rejects_bare_cr_mid_line`).
    #[test]
    fn parse_head_rejects_bare_lf_lines_and_empty_names() {
        // CRLF twin of the first case parses.
        assert!(parse_head(b"GET /p HTTP/1.1\r\nHost: x\r\nFoo: y\r\n\r\n".as_slice()).is_some());
        // Bare-LF on a non-final header line.
        assert!(parse_head(b"GET /p HTTP/1.1\r\nHost: x\nFoo: y\r\n\r\n".as_slice()).is_none());
        // Bare-LF on the final header line.
        assert!(parse_head(b"GET /p HTTP/1.1\r\nHost: x\n\r\n\r\n".as_slice()).is_none());
        // Bare-LF BLANK line between headers.
        assert!(parse_head(b"GET /p HTTP/1.1\r\nHost: x\r\n\nFoo: y\r\n\r\n".as_slice()).is_none());
        // Empty header name (`: value`).
        assert!(parse_head(b"GET /p HTTP/1.1\r\n: v\r\n\r\n".as_slice()).is_none());
    }

    #[test]
    fn content_length_agrees_or_fails_closed() {
        let h = parse_one("POST /p HTTP/1.1\r\nHost: x\r\n\r\n");
        assert_eq!(content_len(&h).unwrap(), None);
        let h = parse_one("POST /p HTTP/1.1\r\nHost: x\r\nContent-Length: 42\r\n\r\n");
        assert_eq!(content_len(&h).unwrap(), Some(42));
        // Duplicates that agree are tolerated (RFC 7230 §3.3.3).
        let h = parse_one("POST /p HTTP/1.1\r\nHost: x\r\nContent-Length: 7\r\nContent-Length: 7\r\n\r\n");
        assert_eq!(content_len(&h).unwrap(), Some(7));
        // M-03: unparseable and conflicting duplicates fail closed.
        let h = parse_one("POST /p HTTP/1.1\r\nHost: x\r\nContent-Length: nope\r\n\r\n");
        assert!(content_len(&h).is_err());
        let h = parse_one("POST /p HTTP/1.1\r\nHost: x\r\nContent-Length: 5\r\nContent-Length: 7\r\n\r\n");
        assert!(content_len(&h).is_err());
    }

    #[test]
    fn split_hostport_defaults_and_rejects_overflow() {
        assert_eq!(split_hostport("h", 80).unwrap(), ("h".to_string(), 80));
        assert_eq!(split_hostport("h:8080", 80).unwrap(), ("h".to_string(), 8080));
        assert_eq!(split_hostport("[::1]:8443", 80).unwrap(), ("[::1]".to_string(), 8443));
        assert_eq!(split_hostport("[::1]", 80).unwrap(), ("[::1]".to_string(), 80));
        // M-03: a port that overflows u16 must be an error, not silently
        // coerced to the default port.
        assert!(split_hostport("h:99999", 80).is_err());
        assert!(split_hostport("h:abc", 80).is_err());
    }

    /// C-09: the query must survive; only the `#fragment` is truncated, and
    /// query-only / fragment-only targets gain a `/` origin-form path.
    #[test]
    fn split_abs_url_preserves_query_and_drops_fragment() {
        assert_eq!(split_abs_url("h/p?q=1#frag").0, "h");
        assert_eq!(split_abs_url("h/p?q=1#frag").1, "/p?q=1");
        assert_eq!(split_abs_url("h/p").1, "/p");
        assert_eq!(split_abs_url("h").1, "/");
        assert_eq!(split_abs_url("h?q=1").1, "/?q=1");
        assert_eq!(split_abs_url("h#frag").1, "/");
    }

    #[test]
    fn classify_port_overflow_is_400() {
        // URL authority port overflow.
        match classify_explicit(&parse_one("GET http://h:99999/x HTTP/1.1\r\nHost: h\r\n\r\n")) {
            Classified::Bad { status: 400, .. } => {}
            other => panic!("expected Bad 400, got: {other:?}"),
        }
        // Host header port overflow.
        match classify_explicit(&parse_one("GET /x HTTP/1.1\r\nHost: h:99999\r\n\r\n")) {
            Classified::Bad { status: 400, .. } => {}
            other => panic!("expected Bad 400, got: {other:?}"),
        }
    }

    #[test]
    fn classify_https_target_is_501() {
        match classify_explicit(&parse_one("GET https://h/x HTTP/1.1\r\nHost: h\r\n\r\n")) {
            Classified::Bad { status: 501, .. } => {}
            other => panic!("expected Bad 501, got: {other:?}"),
        }
    }
}
