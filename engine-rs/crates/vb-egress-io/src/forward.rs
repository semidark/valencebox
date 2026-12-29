//! The plain-HTTP forward path — the driver side of `Action::Forward`
//! (TS `forwardRequest` / `forwardRequestWithSecrets`). The machine has
//! already admitted the request (auth/rate/host/port) and chosen the route;
//! this module performs the exchange over real sockets:
//!
//! - direct route: origin-form request to `host:port`;
//! - chained route: absolute-form request (`http://host:port/path`) to the
//!   upstream proxy with its pre-rendered `Proxy-Authorization`
//!   (`egress-proxy.ts` plain-HTTP chaining);
//! - secret placeholders are rewritten through the machine's blessed
//!   `rewrite_headers` gate (fail-closed 403 on a violation) BEFORE any
//!   dial, request bodies are streamed through `StreamingBodyRewriter`
//!   (re-framed as chunked upstream when rewriting may change their
//!   length), the response head is sanitized (HSTS/HPKP/Expect-CT) and
//!   `Connection: close` is injected so the raw response relay has a
//!   defined end (no HTTP/1.1 keep-alive reuse in this driver).
//!
//! Post-review fixes carried here (docs/REVIEW-2026-12-28-pre-merge.md):
//! C-08 (the `head.rest` body prefix is re-spliced into the upstream body
//! stream), C-10 (the upstream `Proxy-Authorization` is appended AFTER the
//! rewrite gate, which strips proxy headers), M-01 (dial after
//! `rewrite_headers`, 403 on `PlaceholderViolation`, body rewriting +
//! response-header sanitization, `Host:` synthesized with the TARGET port,
//! guest chunked bodies de-framed instead of forwarded with zero body).

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::sync::Mutex;
use vb_egress::secrets::{sanitize_response_headers, PlaceholderViolation, StreamingBodyRewriter};
use vb_proxy::dial::DialTarget;
use vb_proxy::EgressProxyService;

/// M-02: bound on ONE request-body read/write in the plain-forward driver
/// (the body may legitimately trickle, so per-operation, not whole-body; a
/// STALLED guest or origin still releases the session).
const BODY_IO_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

use crate::config::ProxyConfig;
use crate::mitm::{
    chunk_frame, render_response, ChunkedBodyParser, ChunkedError, ResponseHead, Unshift,
};
use crate::stream::StreamCmd;

/// The parsed request head the driver forwards.
pub(crate) struct ForwardReq<'a> {
    pub(crate) method: &'a str,
    /// Origin-form path (guaranteed to start with `/`).
    pub(crate) path: &'a str,
    /// Header name/value pairs (names lowercased by the parser).
    pub(crate) headers: Vec<(String, String)>,
    /// `Content-Length` body size to relay from the client, if any.
    /// Already validated by the session parser (M-03: invalid or
    /// conflicting duplicate values never reach this driver).
    pub(crate) content_len: Option<u64>,
}

/// A forward exchange failure, carrying the status the client must see:
/// 403 for machine-blessed placeholder violations (before any upstream
/// byte), 501/502 for framing/transport failures.
pub(crate) struct ForwardError {
    pub(crate) status: u16,
    pub(crate) reason: &'static str,
    pub(crate) message: String,
}

impl ForwardError {
    fn bad_request(message: impl Into<String>) -> Self {
        ForwardError { status: 400, reason: "Bad Request", message: message.into() }
    }
    fn bad_gateway(message: impl Into<String>) -> Self {
        ForwardError { status: 502, reason: "Bad Gateway", message: message.into() }
    }
    fn forbidden(message: impl Into<String>) -> Self {
        ForwardError { status: 403, reason: "Forbidden", message: message.into() }
    }
    fn not_implemented(message: impl Into<String>) -> Self {
        ForwardError { status: 501, reason: "Not Implemented", message: message.into() }
    }
}

/// Body framing classification for one request.
enum BodyFraming {
    /// No body (no `Content-Length`, no chunked transfer-encoding).
    None,
    /// `Content-Length`-framed; relayed 1:1 (lengths unchanged).
    Fixed(u64),
    /// Guest chunked framing, or a fixed-length body that secret rewriting
    /// may change: de-framed/streamed and re-framed as chunked upstream.
    Rewrite(u64),
}

/// Decide how the request body rides upstream. `fixed_len` is the already
/// validated Content-Length (M-03). A body that contains any non-empty
/// placeholder must be rewritten, so its length cannot be reused upstream:
/// those (and every chunked guest body) go through the chunked re-frame.
fn body_framing(fq: &ForwardReq<'_>, cfg: &ProxyConfig) -> Result<BodyFraming, ForwardError> {
    // M-03: any `Transfer-Encoding` other than a chunked-only coding is
    // unsupported framing (RFC 7230 §3.3.1 — only `chunked` may be the
    // final coding, and hop-by-hop codings are never relayed). Fail-closed
    // 501 BEFORE any dial.
    let te = fq
        .headers
        .iter()
        .any(|(n, v)| n == "transfer-encoding" && v.trim().eq_ignore_ascii_case("chunked"));
    if !te
        && fq
            .headers
            .iter()
            .any(|(n, _)| n == "transfer-encoding")
    {
        return Err(ForwardError::not_implemented(
            "unsupported transfer-encoding",
        ));
    }
    let chunked_guest = te;
    if chunked_guest && fq.content_len.is_some() {
        // RFC 7230 §3.3.3: a message must not declare both framings
        // (Node's parser rejects the same conflict; fail-closed).
        return Err(ForwardError::bad_request(
            "request declares both content-length and transfer-encoding: chunked",
        ));
    }
    if chunked_guest {
        return Ok(BodyFraming::Rewrite(0));
    }
    let Some(len) = fq.content_len else { return Ok(BodyFraming::None) };
    let may_rewrite = cfg.secrets.iter().any(|s| !s.placeholder.is_empty());
    if may_rewrite {
        Ok(BodyFraming::Rewrite(len))
    } else {
        Ok(BodyFraming::Fixed(len))
    }
}

/// M-03: a synthesized `Host:` omits the scheme's default port (`:443` /
/// `:80`) — RFC 7230 §5.4 treats an empty port as the default, and the
/// oracle's Host synthesis omits it.
pub(crate) fn authority_host(host: &str, port: u16) -> String {
    if port == 80 || port == 443 {
        host.to_string()
    } else {
        format!("{host}:{port}")
    }
}

/// Execute one forward exchange. On success the upstream has reached EOF and
/// the response was relayed to the client queue (which the caller's write
/// pump drains). Errors carry the status the client must see
/// ([`ForwardError`]).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn forward_plain<R>(
    service: &Mutex<EgressProxyService>,
    id: u64,
    target: &DialTarget,
    fq: &ForwardReq<'_>,
    rest: Vec<u8>,
    client_read: &mut R,
    client_tx: &tokio::sync::mpsc::UnboundedSender<StreamCmd>,
    cfg: &ProxyConfig,
) -> Result<(), ForwardError>
where
    R: AsyncRead + Unpin,
{
    // Route: dial host + request line shape (TS forwardRequest chaining).
    // `host_header_host:port` is the authority for a synthesized `Host:`
    // when the guest sent none — the TARGET authority, never the upstream
    // proxy's (M-01).
    let (dial_host, dial_port, request_path, upstream_auth, policy_host, host_authority) = match target
    {
        DialTarget::Direct { host, port } => {
            (host.clone(), *port, fq.path.to_string(), None, host.clone(), authority_host(host, *port))
        }
        DialTarget::ViaUpstream {
            target_host,
            target_port,
            upstream,
        } => {
            // C-04: `target_host` is spliced verbatim into the absolute-form
            // request line sent to the chained upstream proxy, which parses
            // it as a URL — `@`/`\`/`?` there would reroute the request to a
            // different authority than the one policy blessed. The policy
            // host (`target_host`) must 400 here, before any dial.
            if crate::session::host_has_forbidden_chars(target_host) {
                return Err(ForwardError::bad_request("invalid host in request target"));
            }
            let path = if fq.path.starts_with('/') {
                fq.path.to_string()
            } else {
                format!("/{}", fq.path)
            };
            (
                upstream.host.clone(),
                upstream.port,
                format!("http://{target_host}:{target_port}{path}"),
                upstream.auth_header.clone(),
                target_host.clone(),
                authority_host(target_host, *target_port),
            )
        }
    };

    // 1. Strip client proxy headers, then run the machine-blessed rewrite
    //    gate FIRST (TS `rewriteHeaders` runs before any dial). A
    //    placeholder violation is fail-closed 403 — before any upstream
    //    byte, whose dial would otherwise be wasted (M-01).
    let mut headers: Vec<(String, String)> = fq
        .headers
        .iter()
        .filter(|(name, _)| {
            !matches!(
                name.as_str(),
                "proxy-authorization" | "proxy-connection" | "connection"
            )
        })
        .cloned()
        .collect();
    if !headers.iter().any(|(name, _)| name == "host") {
        headers.push(("host".to_string(), host_authority));
    }
    let mut rewritten = {
        let svc = service.lock().await;
        svc.rewrite_headers(&headers, &policy_host)
    }
    .map_err(|v| ForwardError::forbidden(format!("placeholder violation: {v}")))?;

    // 2. The upstream proxy's `Proxy-Authorization` is appended AFTER the
    //    rewrite gate (C-10): `rewrite_headers` strips proxy headers, so
    //    appending before it made authenticated chaining fail with 407.
    if let Some(auth) = &upstream_auth {
        rewritten.push(("proxy-authorization".to_string(), auth.clone()));
    }

    // 3. Body framing FIRST (M-03): a malformed framing (non-chunked
    //    `Transfer-Encoding` / TE+CL conflicts) must 501/400 BEFORE any
    //    dial, so a rejected request never touches the network.
    let framing = body_framing(fq, cfg)?;

    // 4. Dial only after the gate: a 403/501/400 never touches the network.
    let mut upstream = crate::dial::dial_host_port(&dial_host, dial_port, cfg.dial_timeout)
        .await
        .map_err(ForwardError::bad_gateway)?;

    if matches!(framing, BodyFraming::Rewrite(_)) {
        rewritten.retain(|(n, _)| n != "content-length" && n != "transfer-encoding");
    }

    let mut request = format!("{} {} HTTP/1.1\r\n", fq.method, request_path);
    for (name, value) in &rewritten {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    if matches!(framing, BodyFraming::Rewrite(_)) {
        request.push_str("transfer-encoding: chunked\r\n");
    }
    request.push_str("Connection: close\r\n\r\n");
    upstream
        .write_all(request.as_bytes())
        .await
        .map_err(|e| ForwardError::bad_gateway(format!("upstream write failed: {e}")))?;

    // 5. Request body. C-08: the body bytes that arrived with the head
    //    (`rest`) are re-spliced into the client stream before any further
    //    read, so a POST/PUT body arriving in one read batch reaches the
    //    upstream complete instead of hanging on the first upstream read.
    match framing {
        BodyFraming::None => {}
        BodyFraming::Fixed(len) => {
            let mut client = Unshift::new(rest, client_read);
            let mut remaining = len;
            let mut buf = vec![0u8; cfg.copy_chunk];
            while remaining > 0 {
                let want = std::cmp::min(remaining, buf.len() as u64) as usize;
                // M-02: a stalled guest body read must not hold this session
                // (and its admission slot + the shutdown grace) forever.
                let n = tokio::time::timeout(BODY_IO_TIMEOUT, client.read(&mut buf[..want]))
                    .await
                    .map_err(|_| ForwardError::bad_gateway("client body read timed out"))?
                    .map_err(|e| ForwardError::bad_gateway(format!("client body read failed: {e}")))?;
                if n == 0 {
                    return Err(ForwardError::bad_gateway(
                        "client ended before body completed",
                    ));
                }
                {
                    let mut svc = service.lock().await;
                    svc.push_client_bytes(id, &buf[..n]);
                }
                // M-02: an origin that stops draining the upload must not
                // hold this session forever either.
                tokio::time::timeout(BODY_IO_TIMEOUT, upstream.write_all(&buf[..n]))
                    .await
                    .map_err(|_| ForwardError::bad_gateway("upstream body write timed out"))?
                    .map_err(|e| ForwardError::bad_gateway(format!("upstream body write failed: {e}")))?;
                remaining -= n as u64;
            }
        }
        BodyFraming::Rewrite(len) => {
            send_rewritten_body(
                service, id, cfg, &policy_host, rest, client_read, &mut upstream, fq, len,
            )
            .await?;
        }
    }
    // NOTE: the upstream write side is deliberately NOT half-closed here.
    // Sending a FIN before the response arrives moves the socket into
    // FIN_WAIT_1/FIN_WAIT_2, where Linux services reads on the TCP slow path
    // (`tcp_rcv_state_process`): receive-buffer autotuning and the
    // established-path ACK heuristics stop applying, the effective window
    // collapses to roughly one segment per (delayed-)RTT, and a WAN download
    // that streams 11 MB/s from userspace drops to ~0.3 MB/s. Measured on
    // this host/URL: 11.3 MB/s without the half-close vs 0.26 MB/s with it
    // (`Connection: close` and `TCP_NODELAY` change neither number). The TS
    // oracle never half-closes either: Node's `forwardReq.end()` finishes the
    // HTTP request message, not the TCP write side (`forwardRequest`).
    // `Connection: close` above already tells the origin this is one request
    // per connection, so the response still ends at upstream EOF.

    // 6. Response: parse past any interim 1xx, sanitize every head that
    //    reaches the guest (M-01: the plain path must strip HSTS/HPKP/
    //    Expect-CT like the MITM path), inject `Connection: close` so the
    //    guest never holds the relay open for a second response, then
    //    relay the body raw until upstream EOF (Connection: close
    //    guarantees the end; the byte counters account through the machine
    //    like the TS `addBytes`).
    let (mut ur, uw) = tokio::io::split(upstream);
    drop(uw);
    let (rh, interims, body_prefix, raw_head) = match tokio::time::timeout(
        crate::session::HEAD_READ_TIMEOUT,
        read_final_response_head(&mut ur),
    )
    .await
    {
        Ok(Ok(v)) => v,
        _ => {
            return Err(ForwardError::bad_gateway(
                "upstream sent no valid response head",
            ));
        }
    };
    let interim_bytes = render_interim_heads(&interims);
    let final_bytes = render_final_head(&rh, &body_prefix);
    {
        let mut svc = service.lock().await;
        svc.push_upstream_bytes(id, &raw_head);
    }
    let mut out = interim_bytes;
    out.extend_from_slice(&final_bytes);
    client_tx
        .send(StreamCmd::Data(out))
        .map_err(|_| ForwardError::bad_gateway("client write pump gone"))?;

    let mut buf = vec![0u8; cfg.copy_chunk];
    loop {
        let n = ur
            .read(&mut buf)
            .await
            .map_err(|e| ForwardError::bad_gateway(format!("upstream read failed: {e}")))?;
        if n == 0 {
            break;
        }
        {
            let mut svc = service.lock().await;
            svc.push_upstream_bytes(id, &buf[..n]);
        }
        client_tx
            .send(StreamCmd::Data(buf[..n].to_vec()))
            .map_err(|_| ForwardError::bad_gateway("client write pump gone"))?;
    }
    let _ = client_tx.send(StreamCmd::End);
    Ok(())
}

/// Frame and flush `pending` as one chunked body frame; clears it. Used by
/// [`send_rewritten_body`] after each rewriter window (a plain fn keeps the
/// two `&mut` borrows' lifetimes unambiguous).
async fn write_pending_frame(
    pending: &mut Vec<u8>,
    upstream: &mut tokio::net::TcpStream,
) -> Result<(), ForwardError> {
    if !pending.is_empty() {
        let frame = chunk_frame(pending);
        pending.clear();
        // M-02: an origin that stops draining the upload must not hold the
        // session (or the shutdown grace) forever.
        tokio::time::timeout(BODY_IO_TIMEOUT, upstream.write_all(&frame))
            .await
            .map_err(|_| ForwardError::bad_gateway("upstream body write timed out"))?
            .map_err(|e| ForwardError::bad_gateway(format!("upstream closed during the request body: {e}")))?;
    }
    Ok(())
}

/// Stream the request body through the placeholder rewriter, re-framed as
/// chunked upstream (the guest's declared `Content-Length` describes the
/// placeholder form, so it cannot be reused; chunked guest framing is
/// de-framed incrementally). Mirrors the MITM driver's body pipeline.
#[allow(clippy::too_many_arguments)]
async fn send_rewritten_body<R: AsyncRead + Unpin>(
    service: &Mutex<EgressProxyService>,
    id: u64,
    cfg: &ProxyConfig,
    policy_host: &str,
    rest: Vec<u8>,
    client_read: &mut R,
    upstream: &mut tokio::net::TcpStream,
    fq: &ForwardReq<'_>,
    declared: u64,
) -> Result<(), ForwardError> {
    let mut rewriter = StreamingBodyRewriter::new(&cfg.secrets, policy_host);
    let mut pending: Vec<u8> = Vec::new();
    let mut buf = vec![0u8; cfg.copy_chunk];
    let mut violation: Option<PlaceholderViolation> = None;

    let chunked_guest = fq
        .headers
        .iter()
        .any(|(n, v)| n == "transfer-encoding" && v.to_ascii_lowercase().contains("chunked"));
    if chunked_guest {
        // De-chunk the guest framing incrementally (bounded windows); the
        // head-over-read body bytes (`rest`) seed the parser.
        let mut parser = ChunkedBodyParser::new(rest);
        loop {
            // M-02: a stalled guest body read must not hold this session
            // (and its admission slot + the shutdown grace) forever.
            let window = match tokio::time::timeout(
                BODY_IO_TIMEOUT,
                parser.next_payload(client_read, buf.len()),
            )
            .await
            {
                Ok(Ok(Some(w))) => w,
                Ok(Ok(None)) => break,
                Ok(Err(ChunkedError::Malformed(msg))) => {
                    return Err(ForwardError::not_implemented(format!(
                        "malformed chunked request body: {msg}"
                    )));
                }
                Ok(Err(ChunkedError::Eof)) => {
                    return Err(ForwardError::bad_gateway(
                        "client closed before the request body completed",
                    ));
                }
                Err(_) => {
                    return Err(ForwardError::bad_gateway("client body read timed out"));
                }
            };
            {
                let mut svc = service.lock().await;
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
                write_pending_frame(&mut pending, upstream).await?;
            }
        }
    } else {
        // Content-Length body: the head-over-read prefix is unshifted first
        // (C-08 — `Unshift` replays the already-consumed `rest` bytes before
        // reading on).
        let mut remaining = declared;
        let mut client = Unshift::new(rest, client_read);
        while remaining > 0 {
            let want = std::cmp::min(remaining, buf.len() as u64) as usize;
            // M-02: a stalled guest body read must not hold this session
            // (and its admission slot + the shutdown grace) forever.
            let n = match tokio::time::timeout(BODY_IO_TIMEOUT, client.read(&mut buf[..want])).await
            {
                Ok(Ok(0)) | Ok(Err(_)) => break,
                Ok(Ok(n)) => n,
                Err(_) => {
                    return Err(ForwardError::bad_gateway("client body read timed out"));
                }
            };
            remaining -= n as u64;
            {
                let mut svc = service.lock().await;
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
                write_pending_frame(&mut pending, upstream).await?;
            }
        }
        // M-01: the placeholder-violation check runs BEFORE the
        // incomplete-body 502 — a multi-chunk Content-Length body that
        // trips the rewriter must answer 403, not be masked by the
        // leftover-bytes error (the violating push leaves `remaining > 0`).
        // The upstream connection is dropped without its terminating chunk
        // (abort), so no partial body is trusted by the origin.
        if let Some(violation) = violation {
            return Err(ForwardError::forbidden(format!("Forbidden: {violation}")));
        }
        if remaining > 0 {
            // Client ended before the declared body completed: abort upstream.
            return Err(ForwardError::bad_gateway(
                "client ended before body completed",
            ));
        }
    }
    if let Some(violation) = violation {
        // Chunked-guest path: the violation was recorded mid de-chunking.
        return Err(ForwardError::forbidden(format!("Forbidden: {violation}")));
    }
    rewriter.finish(&mut pending);
    write_pending_frame(&mut pending, upstream).await?;
    upstream
        .write_all(b"0\r\n\r\n")
        .await
        .map_err(|e| ForwardError::bad_gateway(format!("upstream write failed: {e}")))?;
    Ok(())
}

/// Read the final upstream response head past any interim 1xx responses
/// (shared with the MITM driver; see `crate::mitm`).
async fn read_final_response_head<R: AsyncRead + Unpin>(
    r: &mut R,
) -> Result<(ResponseHead, Vec<ResponseHead>, Vec<u8>, Vec<u8>), String> {
    crate::mitm::read_final_response_head(r).await
}

/// Render the sanitized interim 1xx heads exactly as they must reach the
/// guest (no framing headers are injected on interims).
fn render_interim_heads(interims: &[ResponseHead]) -> Vec<u8> {
    let mut out = Vec::new();
    for interim in interims {
        let clean = sanitize_response_headers(&interim.headers);
        out.extend_from_slice(&render_response(interim, &clean, None));
    }
    out
}

/// Render the final response head: sanitized, keep-alive framing headers
/// dropped, `Connection: close` injected (the raw relay ends at EOF), plus
/// any body bytes that arrived in the head read.
fn render_final_head(rh: &ResponseHead, body_prefix: &[u8]) -> Vec<u8> {
    let mut clean = sanitize_response_headers(&rh.headers);
    clean.retain(|(n, _)| n != "connection" && n != "keep-alive" && n != "proxy-connection");
    let mut out = render_response(rh, &clean, Some(("connection", "close")));
    out.extend_from_slice(body_prefix);
    out
}

#[cfg(test)]
mod m03_tests {
    use super::authority_host;

    /// M-03: synthesized `Host:` authorities drop the scheme's default
    /// port (`:80`/`:443`) but keep every other port.
    #[test]
    fn synthesized_host_omits_default_ports() {
        assert_eq!(authority_host("example.com", 80), "example.com");
        assert_eq!(authority_host("example.com", 443), "example.com");
        assert_eq!(authority_host("example.com", 8080), "example.com:8080");
        assert_eq!(authority_host("127.0.0.1", 2222), "127.0.0.1:2222");
    }
}
