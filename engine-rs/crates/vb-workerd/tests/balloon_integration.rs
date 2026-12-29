//! Option B balloon controller — worker-level integration tests.
//!
//! Contract: `docs/designs/host-memory-overcommit-ballooning.md` §Option B →
//! "Shared contract" → "Integration tests": the real `balloon_controller`
//! task driven against a fake QEMU (the `vb-qmp-io/tests/e2e.rs` pattern —
//! mock QMP server over the real `QmpIo` transport) with scripted
//! `qom-get`/`query-balloon`/`balloon` responses and injected `HostPressure`
//! samples. Asserts the `set_balloon` sequence, the hold paths (no stats,
//! stale stats, host read failure), the confirm budget + self-heal, and the
//! target bounds. No real QEMU, no real `/proc` reads.
//!
//! W4-1: the harness negotiates `qmp_capabilities` once per connection
//! before the controller starts (the session gate refuses every other
//! command until then, exactly like real QEMU).

use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use vb_balloon::{next_target, BalloonAction, BalloonConfig, GuestSample, HostSample};
use vb_model::json;
use vb_qmp_io::{IoConfig, IoEvent, QmpEndpoint, QmpIo, Value};
use vb_workerd::balloon::{balloon_controller, HostPressure};

const GREETING: &str = r#"{"QMP":{"version":{"qemu":{"micro":0,"minor":11,"major":8},"package":""},"capabilities":["oob","cap-shell"]}}"#;

// Shared scenario geometry: 4 GiB guest, 512 MiB floor, 256 MiB step and
// reserve (the contract defaults), 25 ms poll so multi-cycle traces run fast.
const MEM_MB: u64 = 4096;
const FLOOR_MB: u64 = 512;
const STEP_MB: u64 = 256;
const RESERVE_MB: u64 = 256;
const POLL_MS: u64 = 25;
const GUEST_AVAIL_MB: u64 = 1024;
const HOST_TOTAL_KB: u64 = 8_388_608; // 8 GiB host
const MIB: u64 = 1_048_576;

/// Contract-default controller config with the fast test poll.
fn cfg(enabled: bool) -> BalloonConfig {
    BalloonConfig {
        enabled,
        poll_ms: POLL_MS,
        step_mb: STEP_MB,
        host_low_watermark_pct: 25,
        host_high_watermark_pct: 10,
        guest_reserve_mb: RESERVE_MB,
        log_adjustments: true,
    }
}

/// Host sample at `pct` % available (integer math matches the policy's).
fn host(pct: u64) -> HostSample {
    HostSample {
        mem_total_kb: HOST_TOTAL_KB,
        mem_available_kb: HOST_TOTAL_KB * pct / 100,
    }
}
const RECLAIM_PCT: u64 = 5; // ≤ high watermark (10) → reclaim
const BAND_PCT: u64 = 15; // inside the hysteresis band → Hold
const EASE_PCT: u64 = 90; // ≥ low watermark (25) → deflate fully

/// How the fake answers `qom-get guest-stats`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum StatsMode {
    /// Full dict, `last-update` stamped at reply time (always fresh).
    Ok,
    /// Full dict, `last-update` one hour old (always stale).
    Stale,
    /// Both device paths error (no stats at all).
    Error,
}

/// One recorded peer interaction (kept in request order, same lock as the
/// raw lines, so a snapshot is a consistent cycle trace).
#[derive(Clone, Copy, Debug)]
enum PeerEvent {
    /// A `query-balloon` reply served, with the `actual` (MB) it carried.
    Query(u64),
    /// A `balloon` command received, with the target (MB) it carried.
    Move(u64),
}

/// Fake QEMU peer: greeting + deterministic replies, recording every request
/// line and a structured event per balloon-relevant command. `follow` models
/// QEMU applying a target (`query-balloon` returns the last applied value);
/// `false` pins `actual` at the boot value (the guest never conforms).
#[derive(Clone)]
struct FakeQemu {
    inner: Arc<Mutex<PeerInner>>,
    stats: Arc<Mutex<StatsMode>>,
    follow: Arc<AtomicBool>,
    last_applied_mb: Arc<Mutex<Option<u64>>>,
    /// When set, `balloon` commands get an error reply and are NOT recorded
    /// as applied (the M-14 fixture: QEMU rejecting a target).
    reject_moves: Arc<AtomicBool>,
}

struct PeerInner {
    lines: Vec<String>,
    events: Vec<PeerEvent>,
}

impl FakeQemu {
    fn new() -> Self {
        FakeQemu {
            inner: Arc::new(Mutex::new(PeerInner {
                lines: Vec::new(),
                events: Vec::new(),
            })),
            stats: Arc::new(Mutex::new(StatsMode::Ok)),
            follow: Arc::new(AtomicBool::new(true)),
            last_applied_mb: Arc::new(Mutex::new(None)),
            reject_moves: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Bind now, serve on a thread (accept loop survives reconnects).
    fn spawn(&self) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind peer");
        let port = listener.local_addr().expect("peer addr").port();
        let peer = self.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                match stream {
                    Ok(s) => peer.serve(s),
                    Err(_) => return,
                }
            }
        });
        port
    }

    fn serve(&self, mut stream: TcpStream) {
        if stream
            .write_all(format!("{GREETING}\n").as_bytes())
            .is_err()
        {
            return;
        }
        let _ = stream.flush();
        let mut buf = [0u8; 8192];
        let mut acc = String::new();
        loop {
            let n = match stream.read(&mut buf) {
                Ok(0) | Err(_) => return,
                Ok(n) => n,
            };
            acc.push_str(&String::from_utf8_lossy(&buf[..n]));
            while let Some(pos) = acc.find('\n') {
                let line: String = acc.drain(..=pos).collect();
                let line = line.trim_end_matches('\n').to_string();
                if line.is_empty() {
                    continue;
                }
                let reply = self.handle(&line);
                if reply.is_empty() {
                    continue;
                }
                if stream.write_all(format!("{reply}\n").as_bytes()).is_err() {
                    return;
                }
                let _ = stream.flush();
            }
        }
    }

    /// Record the request and build the reply under one lock.
    fn handle(&self, line: &str) -> String {
        let req = match json::parse(line) {
            Ok(v) => v,
            Err(_) => return String::new(),
        };
        let id = req
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let cmd = req
            .get("execute")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let mut inner = self.inner.lock().expect("peer lock");
        inner.lines.push(line.to_string());
        let reply = match cmd.as_str() {
            "qom-get" => match *self.stats.lock().expect("stats lock") {
                StatsMode::Error => format!(
                    r#"{{"error":{{"class":"DeviceNotFound","desc":"Device 'vb-balloon' not found"}},"id":"{id}"}}"#
                ),
                StatsMode::Ok => self.stats_reply(&id, now_s_ceil()),
                StatsMode::Stale => self.stats_reply(&id, now_s_ceil().saturating_sub(3_600)),
            },
            "query-balloon" => {
                let mb = match (
                    self.follow.load(Ordering::SeqCst),
                    *self.last_applied_mb.lock().expect("applied lock"),
                ) {
                    (true, Some(m)) => m,
                    _ => MEM_MB,
                };
                inner.events.push(PeerEvent::Query(mb));
                format!(r#"{{"return":{{"actual":{}}},"id":"{id}"}}"#, mb * MIB)
            }
            "balloon" => {
                if self.reject_moves.load(Ordering::SeqCst) {
                    // M-14 fixture: QEMU rejects the target. The settled
                    // set_balloon must surface this error, not ack it.
                    format!(
                        r#"{{"error":{{"class":"GenericError","desc":"fake-qemu: balloon target rejected"}},"id":"{id}"}}"#
                    )
                } else if let Some(v) = req
                    .get("arguments")
                    .and_then(|a| a.get("value"))
                    .and_then(Value::as_f64)
                {
                    let mb = (v / MIB as f64) as u64;
                    *self.last_applied_mb.lock().expect("applied lock") = Some(mb);
                    inner.events.push(PeerEvent::Move(mb));
                    format!(r#"{{"return":{{}},"id":"{id}"}}"#)
                } else {
                    format!(
                        r#"{{"error":{{"class":"GenericError","desc":"fake-qemu: missing value"}},"id":"{id}"}}"#
                    )
                }
            }
            _ => format!(r#"{{"return":{{}},"id":"{id}"}}"#),
        };
        reply
    }

    fn stats_reply(&self, id: &str, last_update_s: u64) -> String {
        // Real QEMU schema (virtio-balloon-stats.rst): `last-update` is
        // host wall-clock SECONDS and the stat keys are nested under
        // `stats`, values in bytes.
        format!(
            r#"{{"return":{{"last-update":{last_update_s},"stats":{{"stat-swap-in":0,"stat-free-memory":{},"stat-total-memory":{},"stat-available-memory":{},"stat-disk-caches":{}}}}},"id":"{id}"}}"#,
            GUEST_AVAIL_MB * MIB,
            MEM_MB * MIB,
            GUEST_AVAIL_MB * MIB,
            128 * MIB,
        )
    }

    /// Every `balloon` target (MB) received, in order.
    fn moves(&self) -> Vec<u64> {
        self.inner
            .lock()
            .expect("peer lock")
            .events
            .iter()
            .filter_map(|e| match e {
                PeerEvent::Move(m) => Some(*m),
                PeerEvent::Query(_) => None,
            })
            .collect()
    }

    /// Request lines containing `needle`.
    fn count_lines(&self, needle: &str) -> usize {
        self.inner
            .lock()
            .expect("peer lock")
            .lines
            .iter()
            .filter(|l| l.contains(needle))
            .count()
    }

    /// Consistent per-cycle trace: each `query-balloon` reply opens a cycle
    /// (its `actual`), a following `balloon` command closes it with a move.
    fn cycles(&self) -> Vec<(u64, Option<u64>)> {
        let inner = self.inner.lock().expect("peer lock");
        let mut out: Vec<(u64, Option<u64>)> = Vec::new();
        for ev in &inner.events {
            match ev {
                PeerEvent::Query(a) => out.push((*a, None)),
                PeerEvent::Move(m) => {
                    if let Some(last) = out.last_mut() {
                        last.1 = Some(*m);
                    }
                }
            }
        }
        out
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Wall-clock seconds, rounded up: `last-update` is whole seconds, and the
/// test poll (25 ms) is far below the second boundary — rounding up keeps a
/// "fresh" sample at-or-after the controller's own clock despite the
/// seconds truncation (a floored stamp would read up to 999 ms stale).
fn now_s_ceil() -> u64 {
    now_ms().div_ceil(1000)
}

/// Injectable host pressure (design §Option B: "Host pressure source behind a
/// small trait so integration tests inject samples"). The rule sees the
/// number of completed controller cycles (one `query-balloon` per cycle) and
/// whether the controller has logged a confirmation give-up — both observable
/// facts the controller itself produced, so phase switches are race-free and
/// advance even while the policy holds.
struct ScriptedPressure {
    peer: FakeQemu,
    log: Arc<Mutex<Vec<String>>>,
    rule: Box<dyn Fn(usize, bool) -> Option<HostSample> + Send + Sync>,
}

impl ScriptedPressure {
    fn new(
        peer: &FakeQemu,
        log: &Arc<Mutex<Vec<String>>>,
        rule: impl Fn(usize, bool) -> Option<HostSample> + Send + Sync + 'static,
    ) -> Self {
        ScriptedPressure {
            peer: peer.clone(),
            log: Arc::clone(log),
            rule: Box::new(rule),
        }
    }
}

impl HostPressure for ScriptedPressure {
    fn sample(&self) -> Option<HostSample> {
        let cycles = self.peer.count_lines(r#""execute":"query-balloon""#);
        let healed = self
            .log
            .lock()
            .expect("log lock")
            .iter()
            .any(|l| l.contains("failed confirmation"));
        (self.rule)(cycles, healed)
    }
}

/// Test harness: fake peer + real `QmpIo` run loop + the controller task.
struct Harness {
    rt: tokio::runtime::Runtime,
    io: QmpIo,
    log: Arc<Mutex<Vec<String>>>,
    final_rx: mpsc::Receiver<Vec<IoEvent>>,
}

impl Harness {
    fn start(peer: FakeQemu) -> Harness {
        let h = Harness::start_raw(peer);
        // W4-1: negotiate before the controller starts — the session gate
        // refuses every command until qmp_capabilities settles, and the
        // peer's catch-all arm answers it with {"return":{}}.
        h.rt.block_on(h.io.negotiate(2_000)).expect("qmp negotiate");
        h
    }

    /// Same plumbing WITHOUT the W4-1 negotiation: the session gate stays
    /// closed and refuses every command with `IoError::NotNegotiated` (the
    /// terminal-path fixture — the gate refusal never reaches the wire).
    fn start_without_negotiation(peer: FakeQemu) -> Harness {
        Harness::start_raw(peer)
    }

    fn start_raw(peer: FakeQemu) -> Harness {
        let port = peer.spawn();
        let endpoint = QmpEndpoint::Tcp {
            host: "127.0.0.1".to_string(),
            port,
        };
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("test runtime");
        let cfg = IoConfig {
            pump_tick_ms: 1,
            ..IoConfig::default()
        };
        let (io, events) = rt
            .block_on(async move { QmpIo::spawn(endpoint, cfg) })
            .expect("spawn QmpIo");
        let (ev_rx, final_rx) = mirror_events(events);
        await_greeting(&ev_rx);
        Harness {
            rt,
            io,
            log: Arc::new(Mutex::new(Vec::new())),
            final_rx,
        }
    }

    /// Spawn the real controller task (same call shape as `main.rs`).
    fn run(&self, cfg: BalloonConfig, pressure: ScriptedPressure) {
        let log = Arc::clone(&self.log);
        self.rt.handle().spawn(balloon_controller(
            self.io.clone(),
            cfg,
            MEM_MB,
            FLOOR_MB,
            Arc::new(pressure),
            move |m: &str| log.lock().expect("log lock").push(m.to_string()),
        ));
    }

    fn logs(&self) -> Vec<String> {
        self.log.lock().expect("log lock").clone()
    }

    fn log_count(&self, needle: &str) -> usize {
        self.logs().iter().filter(|l| l.contains(needle)).count()
    }

    fn wait_for(&self, what: &str, f: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !f() {
            if Instant::now() >= deadline {
                panic!("timed out waiting for {what}; logs: {:?}", self.logs());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Tear the QMP run loop down; the controller must observe it and end
    /// (design: the task dies with the worker / QMP teardown).
    fn stop(&mut self) {
        self.rt.block_on(self.io.shutdown());
        let _ = self.final_rx.recv_timeout(Duration::from_secs(5));
    }

    /// After `stop`: the controller wakes, sees `IoError::Shutdown`, logs and
    /// returns (bounded).
    fn await_controller_end(&self) {
        self.wait_for("controller end", || self.log_count("controller ends") >= 1);
    }
}

/// A test panic must not deadlock: `Runtime::drop` would block forever on the
/// QmpIo run loop's blocking-pool task if it were still connected. Shut the
/// loop down first (idempotent with `stop`).
impl Drop for Harness {
    fn drop(&mut self) {
        self.rt.block_on(self.io.shutdown());
    }
}

/// Std-thread consumer mirroring the event stream (drains the bounded queue
/// so the run loop never stalls; keeps the tail for the disconnect check).
fn mirror_events(
    events: vb_qmp_io::IoEvents,
) -> (mpsc::Receiver<IoEvent>, mpsc::Receiver<Vec<IoEvent>>) {
    let (ev_tx, ev_rx) = mpsc::channel();
    let (final_tx, final_rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut all = Vec::new();
        for ev in events {
            let done = matches!(ev, IoEvent::Disconnected);
            all.push(ev.clone());
            let _ = ev_tx.send(ev);
            if done {
                break;
            }
        }
        let _ = final_tx.send(all);
    });
    (ev_rx, final_rx)
}

fn await_greeting(ev_rx: &mpsc::Receiver<IoEvent>) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let timeout = deadline.saturating_duration_since(Instant::now());
        match ev_rx.recv_timeout(timeout) {
            Ok(IoEvent::Greeting) => return,
            Ok(IoEvent::Disconnected) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                panic!("run loop stopped before greeting")
            }
            Err(mpsc::RecvTimeoutError::Timeout) => panic!("greeting timed out"),
            Ok(_) => continue,
        }
    }
}

/// Contract invariants over a whole run: every emitted target ∈ [floor, mem],
/// every step ≤ step_mb from the previous applied value (boot: mem), and no
/// reclaim below `used + reserve` of the cycle's own sample.
fn assert_bounds(cycles: &[(u64, Option<u64>)], moves: &[u64]) {
    let mut prev = MEM_MB;
    let mut i = 0;
    for (actual, mv) in cycles {
        let Some(mv) = mv else { continue };
        assert!(
            *mv >= FLOOR_MB && *mv <= MEM_MB,
            "target {mv} outside [{FLOOR_MB}, {MEM_MB}]"
        );
        assert!(
            mv.abs_diff(prev) <= STEP_MB,
            "step {prev} → {mv} exceeds {STEP_MB}"
        );
        // Reclaim floor: used + reserve = actual − available + reserve.
        let used_plus_reserve = actual.saturating_sub(GUEST_AVAIL_MB - RESERVE_MB);
        assert!(
            *mv >= used_plus_reserve,
            "target {mv} below used+reserve {used_plus_reserve} (actual {actual})"
        );
        assert_eq!(*mv, moves[i], "move #{i} mismatch against trace");
        prev = *mv;
        i += 1;
    }
    assert_eq!(i, moves.len(), "trace missed moves");
}

/// Settle window: no balloon command for this many poll cycles.
fn settle() {
    std::thread::sleep(Duration::from_millis(POLL_MS * 6));
}

// 1. Rising host pressure: stepped reclaim, step ≤ step_mb, floor and
//    used+reserve honored, converging then holding.
#[test]
fn rising_pressure_steps_reclaim_within_bounds() {
    let peer = FakeQemu::new();
    let mut h = Harness::start(peer.clone());
    h.run(
        cfg(true),
        ScriptedPressure::new(&peer, &h.log, |_, _| Some(host(RECLAIM_PCT))),
    );
    h.wait_for("reclaim to floor", || peer.moves().len() >= 14);
    settle();
    // desired = clamp(actual−1024+256) tracks the shrinking `actual`, so the
    // controller steps 256 MiB per cycle all the way down to the floor.
    assert_eq!(
        peer.moves(),
        vec![3840u64, 3584, 3328, 3072, 2816, 2560, 2304, 2048, 1792, 1536, 1280, 1024, 768, 512]
    );
    assert_bounds(&peer.cycles(), &peer.moves());
    h.stop();
    h.await_controller_end();
}

// 2. Pressure eases above the low watermark: step-limited deflate back to a
//    full relinquish of mem_mb, then hold.
#[test]
fn easing_pressure_deflates_step_limited_to_full_memory() {
    let peer = FakeQemu::new();
    let mut h = Harness::start(peer.clone());
    // Reclaim two steps, then ease (rule keys on moves the peer saw — no race).
    h.run(
        cfg(true),
        ScriptedPressure::new(&peer, &h.log, |m, _| {
            Some(host(if m < 2 { RECLAIM_PCT } else { EASE_PCT }))
        }),
    );
    h.wait_for("deflate to full memory", || peer.moves().len() >= 4);
    settle();
    assert_eq!(peer.moves(), vec![3840u64, 3584, 3840, 4096]);
    assert_eq!(
        *peer.moves().last().expect("moves"),
        MEM_MB,
        "must end at full relinquish"
    );
    assert_bounds(&peer.cycles(), &peer.moves());
    h.stop();
    h.await_controller_end();
}

// 3. No guest stats (qom-get errors on both paths): Hold, zero balloon
//    commands, controller keeps polling.
#[test]
fn missing_guest_stats_holds_without_balloon_calls() {
    let peer = FakeQemu::new();
    *peer.stats.lock().expect("stats lock") = StatsMode::Error;
    let mut h = Harness::start(peer.clone());
    h.run(
        cfg(true),
        ScriptedPressure::new(&peer, &h.log, |_, _| Some(host(RECLAIM_PCT))),
    );
    // Wait on the asserted condition itself: the peer records the qom-get
    // line before it replies, so a line-count wait can return before the
    // controller has logged the cycle that produced it (pre-existing flake).
    h.wait_for("4 stats-less cycles", || {
        h.log_count("guest stats unavailable") >= 4
    });
    assert!(
        peer.moves().is_empty(),
        "no balloon call without guest stats"
    );
    assert!(
        h.log_count("guest stats unavailable") >= 4,
        "logs: {:?}",
        h.logs()
    );
    settle();
    assert!(
        peer.count_lines("qom-get") > 8,
        "controller must keep running"
    );
    assert!(peer.moves().is_empty());
    h.stop();
    h.await_controller_end();
}

// 4. Stale stats (last_update older than 3 × poll interval): treated as no
//    stats → Hold, no balloon call.
#[test]
fn stale_guest_stats_hold_without_balloon_calls() {
    let peer = FakeQemu::new();
    *peer.stats.lock().expect("stats lock") = StatsMode::Stale;
    let mut h = Harness::start(peer.clone());
    h.run(
        cfg(true),
        ScriptedPressure::new(&peer, &h.log, |_, _| Some(host(RECLAIM_PCT))),
    );
    h.wait_for("stale-stats hold", || h.log_count("guest stats stale") >= 3);
    assert!(peer.moves().is_empty(), "no balloon call on stale stats");
    h.stop();
    h.await_controller_end();
}

// 5. Host pressure read failure (trait returns None): Hold + no balloon calls.
#[test]
fn host_pressure_read_failure_holds_without_balloon_calls() {
    let peer = FakeQemu::new();
    let mut h = Harness::start(peer.clone());
    h.run(cfg(true), ScriptedPressure::new(&peer, &h.log, |_, _| None));
    h.wait_for("host-read-failure hold", || {
        h.log_count("host pressure unavailable") >= 3
    });
    assert!(
        peer.moves().is_empty(),
        "no balloon call without a host sample"
    );
    // The "host pressure unavailable" log line precedes the cycle's qom-get
    // (balloon.rs step 1 before step 2), so the 3rd log line can land before
    // the 3rd poll is recorded — same flake shape as test 3 above (hosted
    // macos run 52487582608). Settle so the in-flight cycle completes.
    settle();
    assert!(peer.count_lines("qom-get") >= 3, "controller keeps polling");
    assert!(
        peer.moves().is_empty(),
        "still no balloon call after settling"
    );
    h.stop();
    h.await_controller_end();
}

// 6. `enabled: false`: the worker gate (main.rs: spawn only when enabled)
//    means no controller task and no balloon command, even with reclaim-zone
//    pressure and fresh stats. Also pins resolve_balloon's parsing.
#[test]
fn disabled_config_never_starts_the_controller() {
    let off = vb_config::balloon::resolve_balloon(
        &json::parse(r#"{"balloon":{"enabled":false}}"#).expect("json"),
    )
    .expect("resolve");
    assert!(!off.enabled);
    let on = vb_config::balloon::resolve_balloon(&json::parse("{}").expect("json"))
        .expect("resolve defaults");
    assert!(on.enabled, "contract default is enabled: true");

    let peer = FakeQemu::new();
    let mut h = Harness::start(peer.clone());
    let pressure = ScriptedPressure::new(&peer, &h.log, |_, _| Some(host(RECLAIM_PCT)));
    // The worker's spawn gate, verbatim from main.rs.
    if off.enabled {
        h.run(off, pressure);
    }
    settle();
    std::thread::sleep(Duration::from_millis(POLL_MS * 6));
    assert!(
        peer.moves().is_empty(),
        "enabled:false must not move the balloon"
    );
    h.stop();
}

// 7. Confirm path: applied target never confirmed (actual pinned at boot
//    value, ≥ CONFIRM_TOLERANCE_MB off) → bounded retries (CONFIRM_RETRIES)
//    then log + self-heal + hold; recovery once actual matches again.
#[test]
fn unconfirmed_target_retries_bounded_then_self_heals_and_recovers() {
    let peer = FakeQemu::new();
    peer.follow.store(false, Ordering::SeqCst); // query-balloon stuck at 4096
    let mut h = Harness::start(peer.clone());
    // One reclaim step, then band pressure so the policy holds while the
    // confirmation chain burns its retry budget.
    h.run(
        cfg(true),
        ScriptedPressure::new(&peer, &h.log, |m, healed| {
            Some(host(if m == 0 || healed {
                RECLAIM_PCT
            } else {
                BAND_PCT
            }))
        }),
    );
    h.wait_for("confirmation give-up", || {
        h.log_count("failed confirmation") >= 1
    });
    assert_eq!(h.log_count("failed confirmation"), 1, "give-up is bounded");
    assert!(
        h.logs()
            .iter()
            .any(|l| l.contains("failed confirmation after 3 cycles")),
        "logs: {:?}",
        h.logs()
    );
    assert_eq!(
        peer.moves(),
        vec![3840u64],
        "retries must not re-issue the balloon"
    );
    // Recovery: actual starts matching again → the controller resumes moving.
    peer.follow.store(true, Ordering::SeqCst);
    h.wait_for("recovery moves", || peer.moves().len() >= 3);
    settle();
    assert_eq!(
        h.log_count("failed confirmation"),
        1,
        "recovered chain confirms"
    );
    let moves = peer.moves();
    assert_eq!(
        &moves[1..3],
        &[3840u64, 3584][..],
        "post-give-up sequence: {moves:?}"
    );
    assert_bounds(&peer.cycles(), &moves);
    h.stop();
    h.await_controller_end();
}

// 8. Deterministic pressure walk across all three zones: every emitted
//    balloon value ∈ [floor, mem_mb], steps bounded, and the whole observed
//    trace replays exactly through the pure policy crate.
#[test]
fn pressure_walk_keeps_targets_in_bounds_and_matches_policy() {
    const WALK: [u64; 12] = [5, 15, 30, 8, 20, 60, 3, 40, 12, 90, 7, 25];
    let peer = FakeQemu::new();
    let mut h = Harness::start(peer.clone());
    h.run(
        cfg(true),
        ScriptedPressure::new(&peer, &h.log, |c, _| Some(host(WALK[c % 12]))),
    );
    h.wait_for("12 walk moves", || peer.moves().len() >= 12);
    let cycles = peer.cycles();
    let moves = peer.moves();
    assert_bounds(&cycles, &moves);
    // Cross-check against the pure policy: replay the exact inputs (the
    // controller sampled `WALK[cycle_index % 12]` each cycle).
    let mut current = MEM_MB;
    for (i, (actual, mv)) in cycles.iter().enumerate() {
        let sample = host(WALK[i % 12]);
        let guest = GuestSample {
            actual_mb: *actual,
            available_mb: GUEST_AVAIL_MB,
        };
        let action = next_target(
            &cfg(true),
            FLOOR_MB,
            MEM_MB,
            current,
            Some(&sample),
            Some(&guest),
        );
        match action {
            BalloonAction::MoveTo { target_mb } => {
                assert_eq!(*mv, Some(target_mb), "cycle {i} policy replay")
            }
            BalloonAction::Hold => assert_eq!(*mv, None, "cycle {i} policy replay (hold)"),
        }
        if let Some(t) = mv {
            assert!(t.abs_diff(current) <= STEP_MB);
            current = *t;
        }
    }
    h.stop();
    h.await_controller_end();
}

// 9. M-14 consumer contract: a QEMU that REJECTS the balloon command (error
//    reply, not an ack) must not be treated as applied. With the settled
//    `set_balloon` the rejection surfaces: the controller logs "no move
//    applied", keeps its model at the boot value, and re-issues the same
//    first step next cycle instead of confirming a move that never happened.
#[test]
fn rejected_balloon_move_is_retried_not_confirmed() {
    let peer = FakeQemu::new();
    peer.reject_moves.store(true, Ordering::SeqCst);
    let mut h = Harness::start(peer.clone());
    h.run(
        cfg(true),
        ScriptedPressure::new(&peer, &h.log, |_, _| Some(host(RECLAIM_PCT))),
    );
    h.wait_for("two rejected moves", || {
        h.log_count("no move applied") >= 2
    });
    // Nothing was applied: the peer records no move and `actual` stays at the
    // boot value, so every retry carries the same first step (3840 MiB).
    assert!(
        peer.moves().is_empty(),
        "a rejected command must not record a move"
    );
    assert!(
        peer.count_lines("\"value\":4026531840") >= 2,
        "the same target must be re-issued every cycle"
    );
    // A QMP-level rejection does not end the controller (only
    // Shutdown/NotConnected/NotNegotiated do): it keeps cycling after the
    // rejections.
    settle();
    assert!(
        h.log_count("no move applied") >= 3,
        "controller keeps cycling after rejections; logs: {:?}",
        h.logs()
    );
    h.stop();
    h.await_controller_end();
}

// 10. H-12 regression: a guest that never conforms to a target must burn the
//     bounded retry budget — CONFIRM_RETRIES confirmation-only cycles, no
//     re-issue — and then self-heal. Pre-fix the confirm state fell through
//     to the policy every cycle: the re-issued move re-armed `confirm` with
//     `misses = 0`, so under sustained reclaim pressure the controller walked
//     3840 → 512 (14 moves, every one unconfirmed) and only gave up once the
//     floor made the policy hold. Post-fix exactly one move precedes the
//     give-up, and the give-up log proves the budget reached 3.
#[test]
fn stuck_balloon_burns_retry_budget_then_self_heals() {
    let peer = FakeQemu::new();
    peer.follow.store(false, Ordering::SeqCst); // query-balloon stuck at 4096
    let mut h = Harness::start(peer.clone());
    // Sustained reclaim pressure: unlike test 7's band hold, the policy would
    // re-issue a move every cycle if the confirm state fell through.
    h.run(
        cfg(true),
        ScriptedPressure::new(&peer, &h.log, |_, _| Some(host(RECLAIM_PCT))),
    );
    h.wait_for("confirmation give-up", || {
        h.log_count("failed confirmation") >= 1
    });
    assert!(
        h.logs()
            .iter()
            .any(|l| l.contains("failed confirmation after 3 cycles")),
        "the budget must reach CONFIRM_RETRIES: {:?}",
        h.logs()
    );
    assert_eq!(
        peer.moves(),
        vec![3840u64],
        "no stepped walk before the give-up (H-12: the retry budget must not reset)"
    );
    h.stop();
    h.await_controller_end();
}

// 11. P07 handoff §6.1 decision: `IoError::NotNegotiated` is terminal for the
//     controller (fail-closed). A session that never negotiated has the W4-1
//     gate refuse every command locally; the controller must end with one
//     honest "QMP gone" log instead of warning every cycle — and must not
//     sample further cycles after it ended.
#[test]
fn unnegotiated_session_ends_controller_once() {
    let peer = FakeQemu::new();
    let mut h = Harness::start_without_negotiation(peer.clone());
    h.run(
        cfg(true),
        ScriptedPressure::new(&peer, &h.log, |_, _| Some(host(RECLAIM_PCT))),
    );
    h.wait_for("controller end on NotNegotiated", || {
        h.log_count("controller ends") >= 1
    });
    assert!(
        h.logs()
            .iter()
            .any(|l| l.contains("not negotiated")),
        "the log must name the gate rejection: {:?}",
        h.logs()
    );
    // The task returned: no further cycles are sampled, and the terminal
    // error is logged exactly once.
    let cycles_before = peer.count_lines("qom-get");
    settle();
    std::thread::sleep(Duration::from_millis(POLL_MS * 6));
    assert_eq!(
        h.log_count("controller ends"),
        1,
        "the terminal error is logged once: {:?}",
        h.logs()
    );
    assert_eq!(
        peer.count_lines("qom-get"),
        cycles_before,
        "no controller cycles after the task ended"
    );
    h.stop();
}
