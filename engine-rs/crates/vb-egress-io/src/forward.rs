//! The plain-HTTP forward path — the driver side of `Action::Forward`
//! (TS `forwardRequest` / `forwardRequestWithSecrets`). The machine has
//! already admitted the request (auth/rate/host/port) and chosen the route;
//! this module performs the exchange over real sockets:
//!
//! - direct route: origin-form request to `host:port`;
//! - chained route: absolute-form request (`http://host:port/path`) to the
//!   upstream proxy with its pre-rendered `Proxy-Authorization`
//!   (`egress-proxy.ts` plain-HTTP chaining);
//! - proxy hop-by-hop headers stripped, secret placeholders rewritten through
//!   the machine's blessed `rewrite_headers` gate (fail-closed 403 on a
//!   violation), `Connection: close` injected so the raw response relay has
//!   a defined end (no HTTP/1.1 keep-alive reuse in this driver).

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::sync::Mutex;
use vb_proxy::dial::DialTarget;
use vb_proxy::EgressProxyService;

use crate::config::ProxyConfig;
use crate::stream::StreamCmd;

/// The parsed request head the driver forwards.
pub(crate) struct ForwardReq<'a> {
    pub(crate) method: &'a str,
    /// Origin-form path (guaranteed to start with `/`).
    pub(crate) path: &'a str,
    /// Header name/value pairs (names lowercased by the parser).
    pub(crate) headers: Vec<(String, String)>,
    /// `Content-Length` body size to relay from the client, if any.
    pub(crate) content_len: Option<u64>,
}

/// Execute one forward exchange. On success the upstream has reached EOF and
/// the response was relayed to the client queue (which the caller's write
/// pump drains). Errors are messages for logging/teardown.
pub(crate) async fn forward_plain<R>(
    service: &Mutex<EgressProxyService>,
    id: u64,
    target: &DialTarget,
    fq: &ForwardReq<'_>,
    client_read: &mut R,
    client_tx: &tokio::sync::mpsc::Sender<StreamCmd>,
    cfg: &ProxyConfig,
) -> Result<(), String>
where
    R: AsyncRead + Unpin,
{
    // Route: dial host + request line shape (TS forwardRequest chaining).
    let (dial_host, dial_port, request_path, upstream_auth, policy_host) = match target {
        DialTarget::Direct { host, port } => {
            (host.clone(), *port, fq.path.to_string(), None, host.clone())
        }
        DialTarget::ViaUpstream {
            target_host,
            target_port,
            upstream,
        } => {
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
            )
        }
    };

    // Race every resolved address Happy-Eyeballs style (a blackholed first
    // replica costs the 250 ms stagger, not the per-attempt cap; the total
    // stays bounded by `dial_timeout`). See `crate::dial`.
    let mut upstream = crate::dial::dial_host_port(&dial_host, dial_port, cfg.dial_timeout).await?;

    // Strip proxy hop-by-hop headers, keep everything else (TS spreads
    // req.headers and deletes proxy-authorization/proxy-connection).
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
        headers.push(("host".to_string(), format!("{policy_host}:{dial_port}")));
    }
    if let Some(auth) = &upstream_auth {
        headers.push(("proxy-authorization".to_string(), auth.clone()));
    }
    // Secret placeholder gate (machine-blessed rewrite; identity with no
    // secrets). A violation is fail-closed 403 before contacting upstream.
    let rewritten = {
        let svc = service.lock().await;
        svc.rewrite_headers(&headers, &policy_host)
    }
    .map_err(|v| format!("placeholder violation: {v:?}"))?;

    let mut request = format!("{} {} HTTP/1.1\r\n", fq.method, request_path);
    for (name, value) in &rewritten {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str("Connection: close\r\n\r\n");
    upstream
        .write_all(request.as_bytes())
        .await
        .map_err(|e| format!("upstream write failed: {e}"))?;

    // Request body (only framed bodies are relayed: Content-Length; chunked
    // request bodies through this proxy are out of scope, see crate report).
    if let Some(len) = fq.content_len {
        let mut remaining = len;
        let mut buf = vec![0u8; cfg.copy_chunk];
        while remaining > 0 {
            let want = std::cmp::min(remaining, buf.len() as u64) as usize;
            let n = client_read
                .read(&mut buf[..want])
                .await
                .map_err(|e| format!("client body read failed: {e}"))?;
            if n == 0 {
                return Err("client ended before body completed".to_string());
            }
            upstream
                .write_all(&buf[..n])
                .await
                .map_err(|e| format!("upstream body write failed: {e}"))?;
            remaining -= n as u64;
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

    // Raw response relay until upstream EOF (Connection: close guarantees
    // the end), accounting through the machine like the TS byte counters.
    let (mut ur, uw) = tokio::io::split(upstream);
    drop(uw);
    let mut buf = vec![0u8; cfg.copy_chunk];
    loop {
        let n = ur
            .read(&mut buf)
            .await
            .map_err(|e| format!("upstream read failed: {e}"))?;
        if n == 0 {
            break;
        }
        {
            let mut svc = service.lock().await;
            svc.push_upstream_bytes(id, &buf[..n]);
        }
        client_tx
            .send(StreamCmd::Data(buf[..n].to_vec()))
            .await
            .map_err(|_| "client write pump gone".to_string())?;
    }
    let _ = client_tx.send(StreamCmd::End).await;
    Ok(())
}
