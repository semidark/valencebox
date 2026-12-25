//! The `Connect` implementation over real tokio sockets.
//!
//! Upstream dials resolve the target host to ALL addresses and try them in
//! DNS resolution order with a per-address cap ([`PER_ADDRESS_DIAL_TIMEOUT`]),
//! mirroring the TS oracle where Node's `net.connect` walks every resolved
//! address: a blackholed first address (e.g. a dead IPv6 mirror replica) must
//! cost one per-address timeout, not the whole dial budget, and must not 502
//! while a working replica exists. Sequential fallback in DNS order is
//! deliberate — Happy Eyeballs (RFC 8305) interleaving is not required for
//! parity with Node's default behavior and is deferred.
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

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{lookup_host, TcpStream};
use tokio::sync::mpsc;
use vb_proxy::{Connect, DialStatus, DialTarget};

/// Per-address cap for one dial attempt (TS parity: Node `net.connect` walks
/// every resolved address instead of stalling on the first). The total dial
/// cost is bounded by `PER_ADDRESS_DIAL_TIMEOUT × N` resolved addresses (a
/// dead-first-address stall costs 5 s, not the full 10 s `dial_timeout`);
/// callers additionally cap each attempt at their own `dial_timeout` budget
/// via [`per_attempt_timeout`].
pub(crate) const PER_ADDRESS_DIAL_TIMEOUT: Duration = Duration::from_secs(5);

/// Per-attempt cap: never exceed the caller's overall dial budget.
fn per_attempt_timeout(budget: Duration) -> Duration {
    budget.min(PER_ADDRESS_DIAL_TIMEOUT)
}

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

/// Resolve ALL addresses for `host:port` in resolver order (TS parity: Node
/// `net.connect` dials every resolved address, not just the first). Errors
/// are bare details; callers add their own route-specific prefix.
async fn resolve_all(host: &str, port: u16) -> Result<Vec<SocketAddr>, String> {
    let (h, p) = dial_addr(host, port);
    let addrs: Vec<SocketAddr> = match lookup_host((h.as_str(), p)).await {
        Ok(iter) => iter.collect(),
        Err(e) => return Err(format!("resolve failed: {e}")),
    };
    if addrs.is_empty() {
        return Err("resolve failed: no addresses".to_string());
    }
    Ok(addrs)
}

/// Try each address sequentially (DNS order) with a per-attempt timeout.
/// On success returns the connected stream; on all-fail returns an aggregate
/// describing every attempted address and its outcome (better 502 body than
/// a single-address error). Split out from [`dial_target`] so tests can feed
/// a hand-built address list.
pub(crate) async fn dial_addrs(
    addrs: &[SocketAddr],
    per_attempt: Duration,
) -> Result<TcpStream, String> {
    let mut attempts = Vec::with_capacity(addrs.len());
    for addr in addrs {
        match tokio::time::timeout(per_attempt, TcpStream::connect(*addr)).await {
            Ok(Ok(stream)) => return Ok(stream),
            Ok(Err(e)) => attempts.push(format!("{addr}: {e}")),
            Err(_) => attempts.push(format!(
                "{addr}: timed out after {} ms",
                per_attempt.as_millis()
            )),
        }
    }
    Err(format!(
        "tried {} addresses [{}]",
        addrs.len(),
        attempts.join("; ")
    ))
}

/// Direct dial of `host:port`: resolve all addresses, try each with the
/// per-address cap (bounded by `timeout`). Error messages keep the
/// `upstream connect failed:` prefix the 502 body surfaces.
pub(crate) async fn dial_host_port(
    host: &str,
    port: u16,
    timeout: Duration,
) -> Result<TcpStream, String> {
    let addrs = resolve_all(host, port)
        .await
        .map_err(|detail| format!("upstream connect failed: {host}:{port}: {detail}"))?;
    dial_addrs(&addrs, per_attempt_timeout(timeout))
        .await
        .map_err(|detail| format!("upstream connect failed: {host}:{port}: {detail}"))
}

/// Real dial for one route: direct connect, or chain through the upstream
/// proxy with `CONNECT target:port` (+ pre-rendered `Proxy-Authorization`),
/// validating the 2xx status line and returning trailing payload bytes.
/// Both routes try every resolved address (see module docs).
pub(crate) async fn dial_target(target: &DialTarget, timeout: Duration) -> DialResult {
    match target {
        DialTarget::Direct { host, port } => {
            let stream = dial_host_port(host, *port, timeout).await?;
            Ok((stream, Vec::new()))
        }
        DialTarget::ViaUpstream {
            target_host,
            target_port,
            upstream,
        } => {
            let addrs = resolve_all(&upstream.host, upstream.port)
                .await
                .map_err(|e| {
                    format!(
                        "upstream proxy connect failed: {}:{}: {e}",
                        upstream.host, upstream.port
                    )
                })?;
            let mut stream = dial_addrs(&addrs, per_attempt_timeout(timeout))
                .await
                .map_err(|detail| {
                    format!(
                        "upstream proxy connect failed: {}:{}: {detail}",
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

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    /// Short per-attempt cap for tests: TEST-NET addresses blackhole, so the
    /// timeout path (not an instant refusal) is what gets exercised.
    const TEST_ATTEMPT: Duration = Duration::from_millis(250);

    /// RFC 5737 TEST-NET-1: guaranteed unroutable, no traffic leaves.
    fn test_net(port: u16) -> SocketAddr {
        SocketAddr::from(([192, 0, 2, 1], port))
    }

    #[tokio::test]
    async fn dial_addrs_falls_back_to_second_address() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let live = listener.local_addr().unwrap();
        // Dead first address (TEST-NET blackhole) must not sink the dial:
        // Node's `net.connect` walks all resolved addresses, so we must too.
        let stream = dial_addrs(&[test_net(80), live], TEST_ATTEMPT)
            .await
            .expect("second address must be dialed after the first stalls");
        assert_eq!(stream.peer_addr().unwrap(), live);
    }

    #[tokio::test]
    async fn dial_addrs_all_fail_aggregates_attempts() {
        let dead2 = SocketAddr::from(([192, 0, 2, 2], 80));
        let err = dial_addrs(&[test_net(80), dead2], TEST_ATTEMPT)
            .await
            .expect_err("all addresses unreachable");
        assert!(err.contains("tried 2 addresses"), "got: {err}");
        assert!(err.contains("192.0.2.1:80"), "got: {err}");
        assert!(err.contains("192.0.2.2:80"), "got: {err}");
    }

    #[tokio::test]
    async fn dial_target_direct_connects() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let live = listener.local_addr().unwrap();
        let target = DialTarget::Direct {
            host: "127.0.0.1".to_string(),
            port: live.port(),
        };
        let (stream, prefill) = dial_target(&target, Duration::from_secs(5))
            .await
            .expect("direct dial to live listener");
        assert!(prefill.is_empty());
        assert_eq!(stream.peer_addr().unwrap(), live);
    }

    #[tokio::test]
    async fn dial_target_direct_unreachable_host_reports_attempts() {
        let target = DialTarget::Direct {
            host: "192.0.2.1".to_string(),
            port: 80,
        };
        let err = dial_target(&target, TEST_ATTEMPT)
            .await
            .expect_err("TEST-NET is unreachable");
        assert!(
            err.starts_with("upstream connect failed: 192.0.2.1:80:"),
            "got: {err}"
        );
        assert!(err.contains("192.0.2.1:80"), "got: {err}");
    }
}
