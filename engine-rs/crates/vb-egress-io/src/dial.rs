//! The `Connect` implementation over real tokio sockets.
//!
//! The machine calls `dial` synchronously inside a session transition; this
//! actor answers `DialStatus::Pending` and spawns the real async dial
//! (mirroring the TS `Promise`-shaped `connectDirect` /
//! `connectViaUpstreamProxy`), delivering the outcome to the owning session
//! task over a per-session channel. The session task — the only code that
//! holds the service lock for that session — then calls
//! `EgressProxyService::dial_outcome`, exactly the contract `dial.rs`
//! documents for `Pending`.
//!
//! Session attribution: the machine's `Connect` trait carries no session id,
//! so the driver sets a one-shot slot immediately before each service call
//! that can dial, under the same service-lock hold; `dial` takes it. The
//! slot is consumed within one lock hold, so sessions cannot interleave.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use vb_proxy::{Connect, DialStatus, DialTarget};

/// Dial outcome delivered to the owning session task: the connected socket
/// plus any bytes the upstream proxy sent after its `CONNECT` response
/// (TS `socket.unshift(rest)`), which the session pushes as upstream bytes.
pub(crate) type DialResult = Result<(TcpStream, Vec<u8>), String>;

/// One-shot handoff set by the session driver before a dialing service call.
pub(crate) struct PendingDial {
    pub(crate) outcome_tx: mpsc::Sender<DialResult>,
}

pub(crate) type ConnectSlot = Arc<Mutex<Option<PendingDial>>>;

/// The injected `Connect` actor: spawns real dials, answers `Pending`.
pub(crate) struct TokioConnect {
    pub(crate) slot: ConnectSlot,
    pub(crate) timeout: Duration,
}

impl Connect for TokioConnect {
    fn dial(&mut self, target: &DialTarget) -> DialStatus {
        let Some(pending) = self.slot.lock().expect("connect slot").take() else {
            return DialStatus::Failed("dial requested without session context".to_string());
        };
        let target = target.clone();
        let timeout = self.timeout;
        tokio::task::spawn_local(async move {
            let result = dial_target(&target, timeout).await;
            let _ = pending.outcome_tx.send(result).await;
        });
        DialStatus::Pending
    }
}

/// Strip IPv6 brackets for the resolver (`normalize_host` keeps them).
fn dial_addr(host: &str, port: u16) -> (String, u16) {
    let h = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    (h.to_string(), port)
}

/// Real dial for one route: direct connect, or chain through the upstream
/// proxy with `CONNECT target:port` (+ pre-rendered `Proxy-Authorization`),
/// validating the 2xx status line and returning trailing payload bytes.
pub(crate) async fn dial_target(target: &DialTarget, timeout: Duration) -> DialResult {
    match target {
        DialTarget::Direct { host, port } => {
            let addr = dial_addr(host, *port);
            let stream = tokio::time::timeout(timeout, TcpStream::connect(addr))
                .await
                .map_err(|_| format!("upstream connection timeout: {host}:{port}"))?
                .map_err(|e| format!("upstream connect failed: {e}"))?;
            Ok((stream, Vec::new()))
        }
        DialTarget::ViaUpstream {
            target_host,
            target_port,
            upstream,
        } => {
            let addr = dial_addr(&upstream.host, upstream.port);
            let mut stream = tokio::time::timeout(timeout, TcpStream::connect(addr))
                .await
                .map_err(|_| {
                    format!(
                        "upstream proxy timeout: {}:{}",
                        upstream.host, upstream.port
                    )
                })?
                .map_err(|e| {
                    format!(
                        "upstream proxy connect failed: {}:{}: {e}",
                        upstream.host, upstream.port
                    )
                })?;
            let mut req = format!(
                "CONNECT {target_host}:{target_port} HTTP/1.1\r\nHost: {target_host}:{target_port}\r\n"
            );
            if let Some(auth) = &upstream.auth_header {
                req.push_str(&format!("Proxy-Authorization: {auth}\r\n"));
            }
            req.push_str("\r\n");
            stream
                .write_all(req.as_bytes())
                .await
                .map_err(|e| format!("upstream proxy write failed: {e}"))?;
            // Read the CONNECT response head (bounded 16 KiB, TS parity).
            let mut buf: Vec<u8> = Vec::new();
            let head_end = loop {
                if let Some(pos) = find_header_end(&buf) {
                    break pos;
                }
                if buf.len() > 16_384 {
                    return Err("upstream proxy CONNECT response too large".to_string());
                }
                let mut tmp = [0u8; 4096];
                let n = stream
                    .read(&mut tmp)
                    .await
                    .map_err(|e| format!("upstream proxy read failed: {e}"))?;
                if n == 0 {
                    return Err(format!(
                        "upstream proxy connection closed: {}:{}",
                        upstream.host, upstream.port
                    ));
                }
                buf.extend_from_slice(&tmp[..n]);
            };
            let status_line = String::from_utf8_lossy(&buf[..head_end.min(buf.len())])
                .lines()
                .next()
                .unwrap_or("")
                .to_string();
            let status_ok = status_line.starts_with("HTTP/1.")
                && status_line.split(' ').nth(1).is_some_and(|s| s.starts_with('2'));
            if !status_ok {
                return Err(format!("upstream proxy CONNECT failed: {}", status_line.trim()));
            }
            let prefill = buf[head_end..].to_vec();
            Ok((stream, prefill))
        }
    }
}

/// Index just past `\r\n\r\n`, or `None`.
fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4)
}
