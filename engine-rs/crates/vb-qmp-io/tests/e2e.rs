//! End-to-end: fake QEMU peer (std threads) ↔ `QmpIo` run loop over TCP.
//!
//! Mirrors `test/qmp-frozen.test.ts` / `test/vb-qmpclient.test.ts`: exact
//! request lines (wire.rs format), greeting, typed events, query-balloon
//! byte math, and the `NotConnected` submit gate during phase 1 retry.

use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use vb_model::json;
use vb_qmp_io::{IoConfig, QmpIo};

const GREETING: &str =
    r#"{"QMP":{"version":{"qemu":{"micro":0,"minor":11,"major":8},"package":""},"capabilities":["oob","cap-shell"]}}"#;

const STOP_EVENT: &str = r#"{"event":"STOP","timestamp":{"seconds":0}}"#;

/// Fake QEMU peer: greets (+ optional STOP event), records every request
/// line BEFORE replying (deterministic ordering), replies deterministically.
struct Peer {
    lines: Arc<Mutex<Vec<String>>>,
}

impl Peer {
    fn serve(&self, mut stream: TcpStream, send_stop_event: bool, qom: Arc<Mutex<QomPolicy>>) {
        if stream.write_all(GREETING.as_bytes()).is_err() {
            return;
        }
        if stream.write_all(b"\n").is_err() {
            return;
        }
        if send_stop_event {
            if stream.write_all(STOP_EVENT.as_bytes()).is_err() {
                return;
            }
            if stream.write_all(b"\n").is_err() {
                return;
            }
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
                self.lines.lock().expect("peer lock").push(line.clone());
                let reply = reply_for(&line, &qom);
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
}

/// Deterministic replies keyed on the command name; the correlation id is
/// echoed back verbatim.
fn reply_for(line: &str, qom: &Mutex<QomPolicy>) -> String {
    let req: vb_qmp_io::Value = match json::parse(line) {
        Ok(v) => v,
        Err(_) => return String::new(),
    };
    let id = req
        .get("id")
        .and_then(vb_qmp_io::Value::as_str)
        .unwrap_or("")
        .to_string();
    let cmd = req
        .get("execute")
        .and_then(vb_qmp_io::Value::as_str)
        .unwrap_or("")
        .to_string();
    match cmd.as_str() {
        "query-status" => format!(r#"{{"return":{{"running":true,"status":"running"}},"id":"{id}"}}"#),
        "query-balloon" => format!(r#"{{"return":{{"actual":268435456}},"id":"{id}"}}"#),
        "qom-get" => {
            let path = req
                .get("arguments")
                .and_then(|a| a.get("path"))
                .and_then(vb_qmp_io::Value::as_str)
                .unwrap_or("");
            let primary = path == "/machine/peripheral/vb-balloon";
            match *qom.lock().expect("qom policy lock") {
                QomPolicy::Ok => guest_stats_ok(id),
                QomPolicy::Fallback if primary => guest_stats_device_missing(id, path),
                QomPolicy::Fallback => guest_stats_ok(id),
                QomPolicy::BothError => guest_stats_device_missing(id, path),
                QomPolicy::MalformedPrimary if primary => {
                    // Real-schema reply that lacks the one stat key the
                    // controller reads (nested dict present, key absent).
                    format!(
                        r#"{{"return":{{"last-update":1475399199,"stats":{{"stat-free-memory":1,"stat-total-memory":2}}}},"id":"{id}"}}"#
                    )
                }
                QomPolicy::MalformedPrimary => guest_stats_ok(id),
            }
        }
        "boom" => format!(
            r#"{{"error":{{"class":"CommandNotFound","desc":"Command 'boom' not found"}},"id":"{id}"}}"#
        ),
        _ if id.is_empty() => String::new(),
        _ => format!(r#"{{"return":{{}},"id":"{id}"}}"#),
    }
}

/// A full `guest-stats` reply in the real QEMU schema
/// (`docs/interop/virtio-balloon-stats.rst`): top-level `last-update` in
/// host wall-clock seconds, stat keys nested under `stats` with values in
/// bytes — `stat-available-memory` 3221225472 bytes = 3072 MB. The extra
/// stat keys mirror what a real guest reports and must not disturb the
/// decode.
fn guest_stats_ok(id: String) -> String {
    format!(
        r#"{{"return":{{"last-update":1475399199,"stats":{{"stat-swap-in":0,"stat-free-memory":2147483648,"stat-total-memory":4294967296,"stat-available-memory":3221225472,"stat-disk-caches":536870912}}}},"id":"{id}"}}"#
    )
}

/// A QMP error reply for a missing qom-get device path.
fn guest_stats_device_missing(id: String, path: &str) -> String {
    format!(
        r#"{{"error":{{"class":"DeviceNotFound","desc":"Device '{path}' not found"}},"id":"{id}"}}"#
    )
}

/// How the fake peer answers `qom-get guest-stats` (design §Option B QMP
/// surface fallback: `/machine/peripheral/vb-balloon` first, then `vb-balloon`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QomPolicy {
    /// Both device paths answer with a full stats dict.
    Ok,
    /// The primary path errors (device not found), the fallback answers.
    Fallback,
    /// Both paths error.
    BothError,
    /// The primary path answers malformed (nested `stats` dict without
    /// `stat-available-memory`), the fallback answers.
    MalformedPrimary,
}

/// Bind a peer listener NOW (so the port is known), serve on a thread.
fn spawn_peer(send_stop_event: bool) -> (u16, Arc<Mutex<Vec<String>>>) {
    spawn_peer_with(send_stop_event, QomPolicy::Ok)
}

fn spawn_peer_with(
    send_stop_event: bool,
    qom: QomPolicy,
) -> (u16, Arc<Mutex<Vec<String>>>) {
    let lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let peer = Peer { lines: Arc::clone(&lines) };
    let qom: Arc<Mutex<QomPolicy>> = Arc::new(Mutex::new(qom));
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind peer");
    let port = listener.local_addr().expect("peer addr").port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            match stream {
                Ok(s) => {
                    let policy = Arc::clone(&qom);
                    peer.serve(s, send_stop_event, policy)
                }
                Err(_) => return,
            }
        }
    });
    (port, lines)
}

/// Std-thread consumer: mirrors every event into `ev_tx` (so the test can
/// await the greeting) and keeps the full ordered list for `final_tx`.
fn spawn_consumer(
    events: vb_qmp_io::IoEvents,
) -> (mpsc::Receiver<vb_qmp_io::IoEvent>, mpsc::Receiver<Vec<vb_qmp_io::IoEvent>>) {
    let (ev_tx, ev_rx) = mpsc::channel();
    let (final_tx, final_rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut all = Vec::new();
        for ev in events {
            let done = matches!(ev, vb_qmp_io::IoEvent::Disconnected);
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

/// Wait for `IoEvent::Greeting` on the mirrored stream (bounded).
fn await_greeting(ev_rx: &mpsc::Receiver<vb_qmp_io::IoEvent>) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let timeout = deadline.saturating_duration_since(Instant::now());
        match ev_rx.recv_timeout(timeout) {
            Ok(vb_qmp_io::IoEvent::Greeting) => return,
            Ok(vb_qmp_io::IoEvent::Disconnected) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                panic!("run loop stopped before greeting")
            }
            Err(mpsc::RecvTimeoutError::Timeout) => panic!("greeting timed out"),
            Ok(_) => continue,
        }
    }
}

/// Wait until at least `n` `Settled` events have been mirrored on the
/// consumer stream (bounded). Guarantees the run loop processed every reply
/// before shutdown, so `shutdown()` cannot cut off pending settlements.
fn await_settled_count(ev_rx: &mpsc::Receiver<vb_qmp_io::IoEvent>, n: usize) {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut seen = 0;
    while seen < n {
        let timeout = deadline.saturating_duration_since(Instant::now());
        match ev_rx.recv_timeout(timeout) {
            Ok(vb_qmp_io::IoEvent::Settled(_)) => seen += 1,
            Ok(vb_qmp_io::IoEvent::Disconnected) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                panic!("run loop stopped before {n} settlements (seen {seen})")
            }
            Err(mpsc::RecvTimeoutError::Timeout) => panic!("timed out waiting for {n} settlements"),
            Ok(_) => {}
        }
    }
}

#[test]
fn tcp_lifecycle_exact_lines_and_typed_events() {
    let (port, lines) = spawn_peer(true);
    let endpoint = vb_qmp_io::QmpEndpoint::Tcp { host: "127.0.0.1".to_string(), port };
    let cfg = IoConfig { pump_tick_ms: 1, ..IoConfig::default() };

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    // Runtime context for spawn (spawn_blocking needs Handle::current).
    let (io, events) = rt
        .block_on(async move { QmpIo::spawn(endpoint, cfg) })
        .expect("spawn");
    let (ev_rx, final_rx) = spawn_consumer(events);
    await_greeting(&ev_rx);

    // Four commands: ids 1-4 (single in-flight + FIFO queue).
    assert_eq!(rt.block_on(io.submit("query-status", None, 2_000)), Ok(()));
    assert_eq!(rt.block_on(io.submit("boom", None, 2_000)), Ok(()));
    // query_balloon now resolves with the reply's `actual` in MB instead of
    // discarding it (Option B controller surface): 268435456 bytes → 256 MB.
    assert_eq!(rt.block_on(io.query_balloon(2_000)), Ok(256));
    assert_eq!(rt.block_on(io.set_balloon(256, 2_000)), Ok(()));

    // Wait until the run loop has settled all four commands before shutting
    // down, so shutdown() cannot cut off a pending reply.
    await_settled_count(&ev_rx, 4);

    rt.block_on(io.shutdown());
    let all = final_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("consumer finished");

    // Exact request lines recorded by the peer (wire.rs format, arguments
    // omitted when None; MB→bytes for the balloon value).
    let recorded = lines.lock().expect("lines lock").clone();
    let expected = [
        r#"{"execute":"query-status","id":"1"}"#.to_string(),
        r#"{"execute":"boom","id":"2"}"#.to_string(),
        r#"{"execute":"query-balloon","id":"3"}"#.to_string(),
        r#"{"execute":"balloon","arguments":{"value":268435456},"id":"4"}"#.to_string(),
    ];
    for line in &expected {
        assert!(
            recorded.iter().any(|r| r == line),
            "missing {line:?} in {recorded:?}"
        );
    }

    // Event stream shape: TransportUp → Greeting → … → Disconnected last.
    assert!(
        matches!(all.first(), Some(vb_qmp_io::IoEvent::TransportUp)),
        "events: {all:?}"
    );
    assert!(
        matches!(all.get(1), Some(vb_qmp_io::IoEvent::Greeting)),
        "events: {all:?}"
    );
    assert!(
        matches!(all.last(), Some(vb_qmp_io::IoEvent::Disconnected)),
        "events: {all:?}"
    );

    // The STOP event the peer pushed right after the greeting.
    let stop = all
        .iter()
        .find_map(|ev| match ev {
            vb_qmp_io::IoEvent::QmpEvent(v) => Some(v),
            _ => None,
        })
        .expect("STOP event");
    assert_eq!(stop.as_str(), Some("STOP"));

    // Settled commands: ids 1-4 in order.
    let settled: Vec<&vb_qmp_io::Settled> = all
        .iter()
        .filter_map(|ev| match ev {
            vb_qmp_io::IoEvent::Settled(s) => Some(s),
            _ => None,
        })
        .collect();
    assert_eq!(settled.len(), 4, "settled: {all:?}");
    let ids: Vec<&str> = settled
        .iter()
        .map(|s| match s {
            vb_qmp_io::Settled::Ok { id, .. } => id.as_str(),
            vb_qmp_io::Settled::Err { id, .. } => id.as_str(),
        })
        .collect();
    assert_eq!(ids, vec!["1", "2", "3", "4"]);

    // id 2: the boom error reply (QMP error object).
    match &settled[1] {
        vb_qmp_io::Settled::Err { error, .. } => match error {
            vb_qmp_io::SessionError::Qmp { class, desc } => {
                assert_eq!(class, "CommandNotFound");
                assert!(desc.contains("boom"), "{desc}");
            }
            other => panic!("expected Qmp error, got {other:?}"),
        },
        other => panic!("expected Settled::Err, got {other:?}"),
    }

    // id 3: query-balloon reply `actual` = 268435456 bytes.
    match &settled[2] {
        vb_qmp_io::Settled::Ok { ret, .. } => {
            let actual = ret
                .as_ref()
                .and_then(|v| v.get("actual"))
                .and_then(vb_qmp_io::Value::as_f64);
            assert_eq!(actual, Some(268435456.0), "balloon reply: {all:?}");
        }
        other => panic!("expected Settled::Ok, got {other:?}"),
    }
}

/// Spawn + greet a [`QmpIo`] against `port`; returns a fresh runtime (so the
/// caller can `block_on` its IO), the io handle and the mirrored event
/// consumer. The runtime is current_thread; the run loop itself lives on
/// tokio's blocking pool.
fn spawn_connected(port: u16) -> (tokio::runtime::Runtime, vb_qmp_io::QmpIo, mpsc::Receiver<vb_qmp_io::IoEvent>, mpsc::Receiver<Vec<vb_qmp_io::IoEvent>>) {
    let endpoint = vb_qmp_io::QmpEndpoint::Tcp { host: "127.0.0.1".to_string(), port };
    let cfg = IoConfig { pump_tick_ms: 1, ..IoConfig::default() };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let (io, events) = rt
        .block_on(async move { QmpIo::spawn(endpoint, cfg) })
        .expect("spawn");
    let (ev_rx, final_rx) = spawn_consumer(events);
    await_greeting(&ev_rx);
    (rt, io, ev_rx, final_rx)
}

#[test]
fn guest_stats_reads_the_primary_device_path() {
    let (port, lines) = spawn_peer(false);
    let (rt, io, _ev_rx, final_rx) = spawn_connected(port);

    let stats = rt.block_on(io.guest_stats(2_000)).expect("guest stats");
    assert_eq!(
        stats,
        vb_qmp_io::GuestStats { last_update_ms: 1_475_399_199_000, available_mb: 3072 }
    );

    rt.block_on(io.shutdown());
    let recorded = lines.lock().expect("lines lock").clone();
    // Exactly one qom-get, on the primary path, for the guest-stats property.
    let qom_gets: Vec<&String> = recorded.iter().filter(|l| l.contains("qom-get")).collect();
    assert_eq!(qom_gets.len(), 1, "{recorded:?}");
    assert!(qom_gets[0].contains("/machine/peripheral/vb-balloon"), "{qom_gets:?}");
    assert!(qom_gets[0].contains("guest-stats"), "{qom_gets:?}");
    // No fallback attempt on success.
    assert!(!recorded.iter().any(|l| l.contains(r#""path":"vb-balloon""#)), "{recorded:?}");
    // The settle is still forwarded on the event stream (additive channel).
    let all = final_rx.recv_timeout(Duration::from_secs(5)).expect("consumer finished");
    assert_eq!(
        all.iter().filter(|ev| matches!(ev, vb_qmp_io::IoEvent::Settled(_))).count(),
        1,
        "events: {all:?}"
    );
    assert!(matches!(all.last(), Some(vb_qmp_io::IoEvent::Disconnected)), "events: {all:?}");
}

#[test]
fn guest_stats_falls_back_to_the_bare_device_id() {
    let (port, lines) = spawn_peer_with(false, QomPolicy::Fallback);
    let (rt, io, _ev_rx, _final_rx) = spawn_connected(port);

    let stats = rt.block_on(io.guest_stats(2_000)).expect("fallback guest stats");
    assert_eq!(stats.last_update_ms, 1_475_399_199_000);
    assert_eq!(stats.available_mb, 3072);

    rt.block_on(io.shutdown());
    let recorded = lines.lock().expect("lines lock").clone();
    // Two attempts: the primary path errored, the bare id answered.
    let qom_gets: Vec<&String> = recorded.iter().filter(|l| l.contains("qom-get")).collect();
    assert_eq!(qom_gets.len(), 2, "{recorded:?}");
    assert!(qom_gets[0].contains("/machine/peripheral/vb-balloon"), "{qom_gets:?}");
    assert!(qom_gets[1].contains(r#""path":"vb-balloon","property":"guest-stats""#), "{qom_gets:?}");
}

#[test]
fn guest_stats_surfaces_the_qmp_error_when_both_paths_fail() {
    let (port, lines) = spawn_peer_with(false, QomPolicy::BothError);
    let (rt, io, _ev_rx, _final_rx) = spawn_connected(port);

    match rt.block_on(io.guest_stats(2_000)) {
        Err(vb_qmp_io::IoError::Qmp(msg)) => {
            assert!(msg.contains("DeviceNotFound"), "{msg}");
            assert!(msg.contains("vb-balloon"), "{msg}");
        }
        other => panic!("expected Qmp error after both paths failed, got {other:?}"),
    }

    rt.block_on(io.shutdown());
    let recorded = lines.lock().expect("lines lock").clone();
    assert_eq!(recorded.iter().filter(|l| l.contains("qom-get")).count(), 2, "{recorded:?}");
}

#[test]
fn guest_stats_retries_the_fallback_on_a_malformed_primary_reply() {
    let (port, lines) = spawn_peer_with(false, QomPolicy::MalformedPrimary);
    let (rt, io, _ev_rx, _final_rx) = spawn_connected(port);

    // The primary reply's nested `stats` dict lacked
    // `stat-available-memory`; the fallback path supplies a complete dict
    // (the "stats.stat-available-memory present" half of the freshness rule
    // is enforced during decode, option B "QMP surface").
    let stats = rt.block_on(io.guest_stats(2_000)).expect("fallback after malformed primary");
    assert_eq!(stats.available_mb, 3072);

    rt.block_on(io.shutdown());
    let recorded = lines.lock().expect("lines lock").clone();
    let qom_gets: Vec<&String> = recorded.iter().filter(|l| l.contains("qom-get")).collect();
    assert_eq!(qom_gets.len(), 2, "{recorded:?}");
    assert!(qom_gets[1].contains(r#""path":"vb-balloon""#), "{qom_gets:?}");
}

#[test]
fn submit_during_connect_retry_is_rejected_not_connected() {
    // Reserve a port, then release it: nothing will ever accept on it, so
    // phase 1 keeps retrying (ECONNREFUSED on loopback is instant).
    let port = {
        let l = TcpListener::bind("127.0.0.1:0").expect("bind probe");
        l.local_addr().expect("probe addr").port()
    };
    let endpoint = vb_qmp_io::QmpEndpoint::Tcp { host: "127.0.0.1".to_string(), port };
    let cfg = IoConfig {
        connect_timeout_ms: 5_000,
        attempt_timeout_ms: 200,
        backoff_cap_ms: 100,
        ..IoConfig::default()
    };

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let (io, events) = rt
        .block_on(async move { QmpIo::spawn(endpoint, cfg) })
        .expect("spawn");
    let (_ev_rx, final_rx) = spawn_consumer(events);

    // Let phase 1 fail its first attempts and sit in backoff (t≈350ms:
    // attempts at ~0/100/200/300ms, connect budget 5s — still retrying).
    std::thread::sleep(Duration::from_millis(350));

    // TS execute gate (qmp.ts:108): the socket is down while retrying.
    let ack = rt.block_on(io.submit("query-status", None, 500));
    assert_eq!(ack, Err(vb_qmp_io::IoError::NotConnected));

    rt.block_on(io.shutdown());
    let all = final_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("consumer finished");
    assert!(
        matches!(all.last(), Some(vb_qmp_io::IoEvent::Disconnected)),
        "events: {all:?}"
    );
    assert!(
        !all.iter().any(|ev| matches!(ev, vb_qmp_io::IoEvent::Greeting)),
        "no greeting without a peer: {all:?}"
    );
}