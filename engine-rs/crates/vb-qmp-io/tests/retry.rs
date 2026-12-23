//! Phase 1 connect-retry coverage (TS `connectRetry`, `qmp.ts:35-53`) over
//! Unix control sockets, plus the phase 2 greeting-timeout teardown.
//!
//! Fake peers are loopback std threads only — no QEMU, no guest, no VM
//! (this crate never spawns processes; RS-07).

#![cfg(unix)]

use std::io::{Read as _, Write as _};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use vb_qmp_io::{IoConfig, IoEvent, QmpEndpoint, QmpIo, SessionError};

const GREETING: &str =
    r#"{"QMP":{"version":{"qemu":{"micro":0,"minor":11,"major":8},"package":""},"capabilities":["oob","cap-shell"]}}"#;

static SOCKET_COUNTER: AtomicU64 = AtomicU64::new(0);

/// A unique temp-socket path for this test run (pid + counter keeps
/// parallel test binaries from colliding).
fn temp_socket_path(tag: &str) -> PathBuf {
    let n = SOCKET_COUNTER.fetch_add(1, Ordering::SeqCst);
    let pid = std::process::id();
    std::env::temp_dir().join(format!("vb-qmp-io-{tag}-{pid}-{n}.sock"))
}

/// Removes the socket file when the test ends (a never-bound path simply
/// does not exist; `remove_file` errors are ignored).
struct SocketCleanup(PathBuf);

impl Drop for SocketCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime")
}

/// A socket that only appears 250ms after the run loop starts: the retry
/// grid keeps attempting on the backoff until the bind, then phase 1 emits
/// `TransportUp` and the greeting resolves the connect promise.
#[test]
fn late_bind_unix_socket_completes_connect_and_greeting() {
    let path = temp_socket_path("late-bind");
    let _cleanup = SocketCleanup(path.clone());

    let peer = {
        let path = path.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(250));
            let listener = UnixListener::bind(&path).expect("late bind");
            let (mut stream, _) = listener.accept().expect("accept");
            stream
                .write_all(format!("{GREETING}\n").as_bytes())
                .expect("send greeting");
            let mut buf = [0u8; 64];
            while stream.read(&mut buf).unwrap_or(0) > 0 {}
        })
    };

    let cfg = IoConfig {
        connect_timeout_ms: 3_000,
        attempt_timeout_ms: 100,
        backoff_cap_ms: 50,
        pump_tick_ms: 2,
        ..IoConfig::default()
    };
    let start = Instant::now();
    let (first, second, third) = rt().block_on(async move {
        let (io, mut events) =
            QmpIo::spawn(QmpEndpoint::Unix(path), cfg).expect("spawn run loop");
        let a = events.next_async().await;
        let b = events.next_async().await;
        io.shutdown().await;
        let c = events.next_async().await;
        (a, b, c)
    });
    let elapsed = start.elapsed();
    assert!(
        elapsed >= Duration::from_millis(250),
        "retry grid should have run before the bind: {elapsed:?}"
    );
    match first {
        Some(IoEvent::TransportUp) => {}
        other => panic!("expected TransportUp first, got {other:?}"),
    }
    match second {
        Some(IoEvent::Greeting) => {}
        other => panic!("expected Greeting second, got {other:?}"),
    }
    match third {
        Some(IoEvent::Disconnected) => {}
        other => panic!("expected Disconnected after shutdown, got {other:?}"),
    }
    peer.join().expect("peer thread");
}

/// Nothing ever binds the socket: every attempt on the backoff grid fails
/// with the OS error, and the give-up carries `lastErr` (TS `qmp.ts:52`) —
/// not the timeout fallback.
#[test]
fn never_bound_socket_gives_up_with_last_error() {
    let path = temp_socket_path("never-bound");
    let _cleanup = SocketCleanup(path.clone());

    let cfg = IoConfig {
        connect_timeout_ms: 300,
        attempt_timeout_ms: 100,
        backoff_cap_ms: 50,
        pump_tick_ms: 2,
        ..IoConfig::default()
    };
    let start = Instant::now();
    let (first, second, third) = rt().block_on(async move {
        let (_io, mut events) =
            QmpIo::spawn(QmpEndpoint::Unix(path), cfg).expect("spawn run loop");
        let a = events.next_async().await;
        let b = events.next_async().await;
        let c = events.next_async().await; // channel closed after Disconnected
        (a, b, c)
    });
    let elapsed = start.elapsed();
    assert!(
        elapsed >= Duration::from_millis(250),
        "the backoff grid should have run most of the budget: {elapsed:?}"
    );
    match first {
        Some(IoEvent::ConnectFailed(SessionError::Transport(msg))) => {
            assert!(
                msg.contains("No such file or directory"),
                "give-up should carry the last attempt error, got: {msg}"
            );
        }
        other => panic!("expected ConnectFailed, got {other:?}"),
    }
    match second {
        Some(IoEvent::Disconnected) => {}
        other => panic!("expected Disconnected after ConnectFailed, got {other:?}"),
    }
    assert!(
        third.is_none(),
        "channel should close after Disconnected, got {third:?}"
    );
}

/// A zero connect budget gives up before a single attempt, with the TS
/// fallback message (TS `qmp.ts:52`: `lastErr`, else the timeout text).
#[test]
fn zero_connect_timeout_gives_up_with_fallback_message() {
    let path = temp_socket_path("zero-timeout");
    let _cleanup = SocketCleanup(path.clone());

    let cfg = IoConfig {
        connect_timeout_ms: 0,
        ..IoConfig::default()
    };
    let start = Instant::now();
    let (first, second) = rt().block_on(async move {
        let (_io, mut events) =
            QmpIo::spawn(QmpEndpoint::Unix(path), cfg).expect("spawn run loop");
        let a = events.next_async().await;
        let b = events.next_async().await;
        (a, b)
    });
    assert!(
        start.elapsed() < Duration::from_millis(500),
        "no attempts should have run"
    );
    match first {
        Some(IoEvent::ConnectFailed(SessionError::Transport(msg))) => {
            assert_eq!(msg, "QMP connect timeout after 0ms");
        }
        other => panic!("expected ConnectFailed, got {other:?}"),
    }
    match second {
        Some(IoEvent::Disconnected) => {}
        other => panic!("expected Disconnected, got {other:?}"),
    }
}

/// A peer that accepts but never greets: phase 1 succeeds (`TransportUp`),
/// then the phase 2 greeting deadline (the remaining connect budget)
/// expires and the greeting is rejected — TS `greetingReject?.(err)`,
/// `qmp.ts:78`.
#[test]
fn silent_peer_rejects_greeting_then_disconnects() {
    let path = temp_socket_path("silent-peer");
    let _cleanup = SocketCleanup(path.clone());
    let listener = UnixListener::bind(&path).expect("bind");

    let peer = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        // Accept and hold the connection, but never send a greeting.
        let mut buf = [0u8; 16];
        while stream.read(&mut buf).unwrap_or(0) > 0 {}
    });

    let cfg = IoConfig {
        connect_timeout_ms: 400,
        attempt_timeout_ms: 100,
        backoff_cap_ms: 50,
        pump_tick_ms: 2,
        ..IoConfig::default()
    };
    let (first, second, third, fourth) = rt().block_on(async move {
        let (_io, mut events) =
            QmpIo::spawn(QmpEndpoint::Unix(path), cfg).expect("spawn run loop");
        let a = events.next_async().await;
        let b = events.next_async().await;
        let c = events.next_async().await;
        let d = events.next_async().await;
        (a, b, c, d)
    });
    match first {
        Some(IoEvent::TransportUp) => {}
        other => panic!("expected TransportUp (connect succeeded), got {other:?}"),
    }
    match second {
        Some(IoEvent::GreetingRejected(SessionError::GreetingTimeout)) => {}
        other => panic!("expected GreetingRejected(GreetingTimeout), got {other:?}"),
    }
    match third {
        Some(IoEvent::Disconnected) => {}
        other => panic!("expected Disconnected, got {other:?}"),
    }
    assert!(
        fourth.is_none(),
        "channel should close after Disconnected, got {fourth:?}"
    );
    peer.join().expect("peer thread");
}