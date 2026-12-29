//! The `Connect` implementation over real tokio sockets.
//!
//! Upstream dials resolve the target host to ALL addresses and race them
//! Happy-Eyeballs style (RFC 8305): addresses are interleaved by family
//! ([`race_order`]), the first dial starts immediately and each next one
//! starts [`HAPPY_EYEBALLS_DELAY`] later while earlier attempts are still
//! pending; the first success wins and the losing connects are dropped
//! (cancelled). A blackholed first address (e.g. a dead IPv6 mirror replica)
//! therefore costs at most the 250 ms stagger before a live address is
//! dialed — not the full per-attempt cap — and must not 502 while a working
//! replica exists. Each attempt is capped at
//! `min(budget, `[`PER_ADDRESS_DIAL_TIMEOUT`]`)` and no attempt starts after
//! the budget, so the total worst case is bounded by the caller's
//! `dial_timeout`. Racing replaces the earlier sequential DNS-order fallback
//! (which removed the 502s but paid the full per-address timeout per dead
//! address — measured 5 s and 15 s stalls for apt's many-short-connections
//! pattern when DNS sorted dead IPv6 replicas first).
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

use std::future::{poll_fn, Future};
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{lookup_host, TcpStream};
use tokio::sync::mpsc;
use tokio::time::{sleep_until, Instant, Sleep};
use vb_proxy::{Connect, DialStatus, DialTarget};

/// Per-attempt cap for one dial in the race (TS parity: Node `net.connect`
/// walks every resolved address instead of stalling on the first). A hung
/// attempt must not outlive the caller's overall dial budget: each attempt
/// is capped at `min(budget, PER_ADDRESS_DIAL_TIMEOUT)` and no attempt is
/// started once the budget has elapsed, so the whole race is bounded by the
/// caller's `dial_timeout`.
pub(crate) const PER_ADDRESS_DIAL_TIMEOUT: Duration = Duration::from_secs(5);

/// RFC 8305 §5 "ConnectionAttemptDelay" default: while earlier attempts are
/// still pending, the next address's dial starts this long after the
/// previous one began. If every started attempt has already failed the next
/// one starts immediately (no reason to wait).
pub(crate) const HAPPY_EYEBALLS_DELAY: Duration = Duration::from_millis(250);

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

/// Order addresses for a Happy Eyeballs race per RFC 8305 §5.3: interleave
/// by family — first IPv6, first IPv4, second IPv6, ... — so a pile of dead
/// IPv6 replicas never starves a live IPv4. Resolver order is preserved
/// within each family. Pure so tests can pin the ordering.
pub(crate) fn race_order(addrs: &[SocketAddr]) -> Vec<SocketAddr> {
    let family = |v6: bool| -> Vec<SocketAddr> {
        addrs
            .iter()
            .copied()
            .filter(|a| a.is_ipv6() == v6)
            .collect()
    };
    let (v6, v4) = (family(true), family(false));
    let mut out = Vec::with_capacity(addrs.len());
    for i in 0..v6.len().max(v4.len()) {
        if let Some(a) = v6.get(i) {
            out.push(*a);
        }
        if let Some(a) = v4.get(i) {
            out.push(*a);
        }
    }
    out
}

/// One capped dial attempt: `TcpStream::connect` bounded by `per_attempt`,
/// with the outcome shaped for the aggregate all-fail error.
async fn dial_one(addr: SocketAddr, per_attempt: Duration) -> Result<TcpStream, String> {
    match tokio::time::timeout(per_attempt, TcpStream::connect(addr)).await {
        Ok(Ok(stream)) => Ok(stream),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err(format!("timed out after {} ms", per_attempt.as_millis())),
    }
}

/// A boxed in-flight attempt. Boxed (not spawned): the race polls every
/// pending attempt from a single task via `poll_fn`, so dropping the race
/// — or returning early on a winner — cancels the losers by drop. No
/// `futures` dependency needed.
type Attempt = Pin<Box<dyn Future<Output = Result<TcpStream, String>>>>;

/// Race `addrs` Happy-Eyeballs style (RFC 8305): start the first dial
/// immediately, then start the next every [`HAPPY_EYEBALLS_DELAY`] while
/// earlier attempts are still pending (immediately once all started attempts
/// have failed). First success wins; losing connects are dropped. Each
/// attempt is capped at `min(budget, PER_ADDRESS_DIAL_TIMEOUT)` and no
/// attempt starts after `budget`, bounding the total by `budget`. On
/// all-fail returns an aggregate describing every attempted address (and
/// any skipped by budget exhaustion). Split out from [`dial_target`] so
/// tests can feed a hand-built address list.
///
/// Stagger is tracked relative to the **last attempt's actual start**
/// ([RFC 8305 §5] "ConnectAttemptDelay" counts from the previous attempt) and
/// a stagger timer is armed **only when its instant lies strictly inside the
/// race window** — a deadline at/after `budget` must never arm a past
/// instant, which would fire immediately and spin the loop heap-allocating
/// boxes until every in-flight attempt resolves (H-02); in-flight attempts
/// carry their own per-attempt caps, so they resolve no later than `budget`
/// and the race still terminates.
pub(crate) async fn dial_addrs(
    addrs: &[SocketAddr],
    budget: Duration,
) -> Result<TcpStream, String> {
    let order = race_order(addrs);
    let n = order.len();
    if n == 0 {
        return Err("tried 0 addresses []".to_string());
    }
    let per_attempt = budget.min(PER_ADDRESS_DIAL_TIMEOUT);
    // Outcome per race position: Some once the attempt finished; None while
    // pending or not yet started (None at the end = skipped by budget).
    let mut outcomes: Vec<Option<String>> = (0..n).map(|_| None).collect();
    let mut inflight: Vec<(usize, Attempt)> = Vec::new();
    let mut next_start = 0usize;
    let race_start = Instant::now();
    // Earliest instant the NEXT un-started attempt may begin: 250 ms after
    // the previous attempt actually started (RFC 8305 §5), refreshed on
    // every start; the first attempt starts immediately.
    let mut next_stagger = race_start;

    loop {
        // Start every attempt that is due: the first immediately; a later
        // one when all started attempts have already failed or its own
        // stagger slot has elapsed — but never after the budget.
        while next_start < n {
            let elapsed = race_start.elapsed();
            let due = next_start == 0
                || inflight.is_empty()
                || Instant::now() >= next_stagger;
            if !due || elapsed >= budget {
                break;
            }
            let addr = order[next_start];
            let cap = per_attempt.min(budget - elapsed);
            inflight.push((next_start, Box::pin(dial_one(addr, cap))));
            next_start += 1;
            next_stagger = Instant::now() + HAPPY_EYEBALLS_DELAY;
        }
        if inflight.is_empty() {
            // Budget exhausted with addresses never attempted; the
            // aggregate error below reports them as skipped.
            break;
        }
        // Arm the stagger timer for the next un-started attempt only when
        // its instant is strictly inside the race window (H-02). A stagger
        // at/after `budget` arms nothing: no attempt may start past the
        // budget anyway, and the in-flight attempts resolve by their own
        // caps, so the loop terminates without a past-timer spin.
        let mut timer: Option<Pin<Box<Sleep>>> = if next_start < n
            && next_stagger < race_start + budget
        {
            Some(Box::pin(sleep_until(next_stagger)))
        } else {
            None
        };
        // Wait for the first attempt to finish or the stagger timer to fire.
        enum Event {
            Attempt(usize, Result<TcpStream, String>),
            Timer,
        }
        let event = poll_fn(|cx| {
            for (idx, fut) in inflight.iter_mut() {
                if let Poll::Ready(res) = fut.as_mut().poll(cx) {
                    return Poll::Ready(Event::Attempt(*idx, res));
                }
            }
            if let Some(t) = timer.as_mut() {
                if t.as_mut().poll(cx).is_ready() {
                    return Poll::Ready(Event::Timer);
                }
            }
            Poll::Pending
        })
        .await;
        match event {
            Event::Timer => continue,
            Event::Attempt(idx, res) => {
                inflight.retain(|(i, _)| *i != idx);
                match res {
                    // First success wins; dropping `inflight` here aborts
                    // (cancels) every losing connect.
                    Ok(stream) => return Ok(stream),
                    Err(detail) => outcomes[idx] = Some(detail),
                }
            }
        }
    }

    let mut parts = Vec::with_capacity(n);
    let mut tried = 0usize;
    for (i, addr) in order.iter().enumerate() {
        match outcomes[i].take() {
            Some(detail) => {
                tried += 1;
                parts.push(format!("{addr}: {detail}"));
            }
            None => parts.push(format!("{addr}: not attempted (dial budget exhausted)")),
        }
    }
    Err(format!("tried {tried} addresses [{}]", parts.join("; ")))
}

/// Direct dial of `host:port`: resolve all addresses, race them with the
/// caller's budget (see [`dial_addrs`]). **H-10:** one remaining-budget
/// `tokio::time::timeout` spans DNS resolution **and** the connect race —
/// a stalled resolver can no longer hang a session past `timeout`. Error
/// messages keep the `upstream connect failed:` prefix the 502 body
/// surfaces.
pub(crate) async fn dial_host_port(
    host: &str,
    port: u16,
    timeout: Duration,
) -> Result<TcpStream, String> {
    let fut = async {
        let addrs = resolve_all(host, port)
            .await
            .map_err(|detail| format!("upstream connect failed: {host}:{port}: {detail}"))?;
        dial_addrs(&addrs, timeout).await.map_err(|detail| {
            format!("upstream connect failed: {host}:{port}: {detail}")
        })
    };
    match tokio::time::timeout(timeout, fut).await {
        Ok(Ok(stream)) => Ok(stream),
        Ok(Err(detail)) => Err(detail),
        Err(_) => Err(format!(
            "upstream connect failed: {host}:{port}: dial timed out after {} ms",
            timeout.as_millis()
        )),
    }
}

/// Real dial for one route: direct connect, or chain through the upstream
/// proxy with `CONNECT target:port` (+ pre-rendered `Proxy-Authorization`),
/// validating the 2xx status line and returning trailing payload bytes.
/// Both routes race every resolved address (see module docs).
/// **H-10:** one remaining-budget `tokio::time::timeout` spans the whole
/// operation — DNS resolution, the TCP connect race, AND the upstream
/// `CONNECT` write/read handshake — so a stalled corporate proxy or resolver
/// can never hold a session longer than `timeout`.
pub(crate) async fn dial_target(target: &DialTarget, timeout: Duration) -> DialResult {
    let fut = dial_target_unbounded(target, timeout);
    match tokio::time::timeout(timeout, fut).await {
        Ok(result) => result,
        Err(_) => Err(match target {
            DialTarget::Direct { host, port } => format!(
                "upstream connect failed: {host}:{port}: dial timed out after {} ms",
                timeout.as_millis()
            ),
            DialTarget::ViaUpstream { upstream, .. } => format!(
                "upstream proxy connect failed: {}:{}: dial timed out after {} ms",
                upstream.host,
                upstream.port,
                timeout.as_millis()
            ),
        }),
    }
}

/// The [`dial_target`] body without the outer remaining-budget timeout.
/// Inner budgets still use the caller's `timeout` (per-attempt caps and the
/// race's skip-by-budget bookkeeping stay `budget`-shaped); the outer
/// [`dial_target`] timeout remains the authoritative total bound, covering
/// DNS + connect + the upstream `CONNECT` handshake together.
async fn dial_target_unbounded(target: &DialTarget, timeout: Duration) -> DialResult {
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
            let mut stream = dial_addrs(&addrs, timeout).await.map_err(|detail| {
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
                && status_line
                    .split(' ')
                    .nth(1)
                    .is_some_and(|s| s.starts_with('2'));
            if !status_ok {
                return Err(format!(
                    "upstream proxy CONNECT failed: {}",
                    status_line.trim()
                ));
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
    use vb_egress::upstream::UpstreamProxy;

    /// Short overall budget for tests: TEST-NET addresses blackhole, so the
    /// timeout path (not an instant refusal) is what gets exercised.
    const TEST_BUDGET: Duration = Duration::from_millis(250);

    /// RFC 5737 TEST-NET-1: guaranteed unroutable, no traffic leaves.
    fn test_net(port: u16) -> SocketAddr {
        SocketAddr::from(([192, 0, 2, 1], port))
    }

    #[tokio::test]
    async fn dial_addrs_races_dead_first_address() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let live = listener.local_addr().unwrap();
        // Dead first address (TEST-NET blackhole) must not sink the dial and
        // must not cost the full per-attempt cap: the race starts the live
        // dial after the 250 ms stagger and it wins immediately.
        let started = std::time::Instant::now();
        let stream = dial_addrs(&[test_net(80), live], Duration::from_secs(5))
            .await
            .expect("live address must win the race against the blackholed one");
        let elapsed = started.elapsed();
        assert_eq!(stream.peer_addr().unwrap(), live);
        eprintln!("race elapsed: {elapsed:?}");
        // Sequential fallback would pay the full 5 s per-attempt cap here;
        // racing pays the 250 ms stagger.
        assert!(
            elapsed < Duration::from_secs(2),
            "racing must not pay the 5 s per-attempt cap: {elapsed:?}"
        );
    }

    #[test]
    fn race_order_interleaves_families() {
        let v6a: SocketAddr = "[2001:db8::1]:80".parse().unwrap();
        let v6b: SocketAddr = "[2001:db8::2]:80".parse().unwrap();
        let v4a: SocketAddr = "192.0.2.10:80".parse().unwrap();
        // RFC 8305 §5.3: first v6, first v4, second v6 — the live v4 is
        // second, never starved behind the dead v6 pile.
        assert_eq!(race_order(&[v6a, v6b, v4a]), vec![v6a, v4a, v6b]);
        // Family interleaving always leads with the first IPv6 (RFC 8305
        // §5.3 recommendation), resolver order is kept within a family.
        assert_eq!(race_order(&[v4a, v6a]), vec![v6a, v4a]);
        assert_eq!(race_order(&[v6b, v6a]), vec![v6b, v6a]);
        assert_eq!(race_order(&[v4a]), vec![v4a]);
    }

    #[tokio::test]
    async fn dial_addrs_all_fail_aggregates_attempts() {
        let dead2 = SocketAddr::from(([192, 0, 2, 2], 80));
        let err = dial_addrs(&[test_net(80), dead2], Duration::from_millis(600))
            .await
            .expect_err("all addresses unreachable");
        assert!(err.contains("tried 2 addresses"), "got: {err}");
        assert!(err.contains("192.0.2.1:80"), "got: {err}");
        assert!(err.contains("192.0.2.2:80"), "got: {err}");
    }

    #[tokio::test]
    async fn dial_addrs_budget_exhaustion_marks_unattempted() {
        // Budget shorter than the stagger × address count: the third
        // address is never started and the aggregate says so.
        let b = SocketAddr::from(([192, 0, 2, 2], 80));
        let c = SocketAddr::from(([192, 0, 2, 3], 80));
        let err = dial_addrs(&[test_net(80), b, c], Duration::from_millis(300))
            .await
            .expect_err("all addresses unreachable");
        assert!(
            err.contains("not attempted (dial budget exhausted)"),
            "got: {err}"
        );
        assert!(err.contains("192.0.2.3:80"), "got: {err}");
    }

    #[tokio::test]
    async fn dial_addrs_blackhole_budget_stagger_boundary_terminates_and_skips() {
        // H-02 regression: a budget that is an exact multiple of the stagger
        // delay puts the last address's stagger slot ON the budget boundary.
        // Such a timer must never be armed (it fires immediately and
        // busy-spins until an in-flight attempt's own cap ends it): the
        // race terminates at the budget, the boundary address is reported
        // skipped, and nothing starts after the budget.
        let b = SocketAddr::from(([192, 0, 2, 2], 80));
        let c = SocketAddr::from(([192, 0, 2, 3], 80));
        let started = std::time::Instant::now();
        let err = dial_addrs(
            &[test_net(80), b, c],
            HAPPY_EYEBALLS_DELAY * 2, // 500 ms: exact stagger multiple
        )
        .await
        .expect_err("TEST-NET addresses blackhole");
        let elapsed = started.elapsed();
        assert!(
            elapsed < HAPPY_EYEBALLS_DELAY * 3,
            "race must terminate at the budget even with a boundary stagger slot: {elapsed:?}"
        );
        assert!(err.contains("tried 2 addresses"), "got: {err}");
        // The third address's slot equals the budget: never started.
        assert!(
            err.contains("not attempted (dial budget exhausted)"),
            "got: {err}"
        );
        assert!(err.contains("192.0.2.3:80"), "got: {err}");
    }

    /// RFC 8305 §5 rebase timing — skipped on win32. The fixture MUST make
    /// the first address fail instantly (a refused SYN, not a timeout).
    /// Win32 cannot produce that: runs 10 AND 11 both observed the GH
    /// windows runner black-holing the SYN to any loopback port with no live
    /// listener — the dropped-listener fixture (run 10, "timed out after
    /// 449 ms") and the UDP-reserved port (run 11, "timed out after 450 ms",
    /// the full budget) both hung the first address, so the rebase never
    /// fired and the third was "not attempted". The rebase timing logic
    /// itself is platform-neutral (pure clock math over attempt outcomes);
    /// the suite's other ten dial tests (race, budget exhaustion, stagger
    /// boundary, all-fail, family interleave) exercise the race machinery on
    /// win32 and pass there, and e2e `dial_failure_returns_502` covers a
    /// real refused dial end-to-end.
    #[cfg(not(windows))]
    #[tokio::test]
    async fn dial_addrs_stagger_rebases_off_last_start() {
        // H-02: the next stagger slot counts 250 ms from the LAST attempt's
        // actual start (RFC 8305 §5), not from the race origin. Here the
        // first address refuses instantly, so the second starts immediately
        // (no reason to wait for a failed pile) and the third becomes due at
        // ~250 ms — inside a 450 ms budget. An index-times-delay stagger
        // would slot the third at 500 ms, skip it under the 450 ms budget,
        // and report only 2 attempts. Refusing port is reserved by a UDP
        // socket that stays bound for the whole dial: TCP to a UDP-only port
        // is refused instantly on POSIX and the port can't be stolen by a
        // concurrent test in the close→dial window.
        let udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = udp.local_addr().unwrap().port();
        let refused = SocketAddr::from(([127, 0, 0, 1], port));
        let b = SocketAddr::from(([192, 0, 2, 2], 80));
        let c = SocketAddr::from(([192, 0, 2, 3], 80));
        let started = std::time::Instant::now();
        let err = dial_addrs(&[refused, b, c], Duration::from_millis(450))
            .await
            .expect_err("all addresses unreachable");
        let elapsed = started.elapsed();
        assert!(
            elapsed < HAPPY_EYEBALLS_DELAY * 3,
            "rebased stagger must not stretch the race: {elapsed:?}"
        );
        // The third address was attempted at its REBASED slot (~250 ms), so
        // the aggregate reports all three.
        assert!(err.contains("tried 3 addresses"), "got: {err}");
        assert!(err.contains("192.0.2.3:80"), "got: {err}");
        assert!(
            !err.contains("not attempted"),
            "third address must be attempted at the rebased slot: {err}"
        );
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
        let err = dial_target(&target, TEST_BUDGET)
            .await
            .expect_err("TEST-NET is unreachable");
        assert!(
            err.starts_with("upstream connect failed: 192.0.2.1:80:"),
            "got: {err}"
        );
        assert!(err.contains("192.0.2.1:80"), "got: {err}");
    }

    #[tokio::test]
    async fn dial_target_direct_times_out_and_keeps_prefix() {
        // H-10: the outer remaining-budget timeout spans resolve + the
        // connect race; a blackholed target must fail with the 502-body
        // prefix and a timeout wording inside the budget — whichever of the
        // per-attempt caps or the outer budget wins the ~same-moment race.
        let target = DialTarget::Direct {
            host: "192.0.2.1".to_string(),
            port: 80,
        };
        let started = std::time::Instant::now();
        let err = dial_target(&target, TEST_BUDGET)
            .await
            .expect_err("TEST-NET blackholes");
        let elapsed = started.elapsed();
        assert!(
            err.starts_with("upstream connect failed: 192.0.2.1:80:"),
            "got: {err}"
        );
        assert!(err.contains("timed out after"), "got: {err}");
        assert!(
            elapsed < Duration::from_secs(3),
            "dial must fail at the budget: {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn dial_target_via_upstream_stalled_proxy_times_out() {
        // H-10: an upstream proxy that accepts the TCP connection but never
        // answers the CONNECT stalls the handshake; the outer timeout must
        // fail the whole dial (resolve + connect + CONNECT read) with the
        // chaining prefix rather than hang the session past the budget.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_port = listener.local_addr().unwrap().port();
        let holding = tokio::spawn(async move {
            // Accept and hold the socket open without writing a byte.
            if let Ok((_sock, _)) = listener.accept().await {
                tokio::time::sleep(Duration::from_secs(10)).await;
            }
        });
        let target = DialTarget::ViaUpstream {
            target_host: "example.test".to_string(),
            target_port: 443,
            upstream: UpstreamProxy {
                host: "127.0.0.1".to_string(),
                port: upstream_port,
                auth_header: None,
            },
        };
        let started = std::time::Instant::now();
        let err = dial_target(&target, Duration::from_millis(300))
            .await
            .expect_err("stalled upstream proxy");
        let elapsed = started.elapsed();
        assert!(
            err.starts_with(&format!("upstream proxy connect failed: 127.0.0.1:{upstream_port}:")),
            "got: {err}"
        );
        assert!(err.contains("dial timed out after 300 ms"), "got: {err}");
        assert!(
            elapsed < Duration::from_secs(3),
            "stalled CONNECT must fail at the budget: {elapsed:?}"
        );
        holding.abort();
    }
}
