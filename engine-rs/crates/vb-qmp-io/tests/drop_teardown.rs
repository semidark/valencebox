//! Drop-teardown contracts for the QMP run loop.
//!
//! Regression for the drop-order deadlock found by the Option B balloon
//! integration suite (`docs/designs/host-memory-overcommit-ballooning.md`
//! Follow-ups): while the loop ran on the caller runtime's blocking pool,
//! dropping a struct that declared its `Runtime` before its `QmpIo` hung
//! forever — `Runtime::drop` waits for blocking tasks, the loop waits for
//! every command sender, and the last sender sat in the very struct whose
//! runtime drop was blocked. The loop now lives on its own named thread
//! (`QmpIo::spawn`), so the cycle cannot form.

use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use vb_qmp_io::{IoConfig, IoEvents, QmpEndpoint, QmpIo};

const GREETING: &str =
    r#"{"QMP":{"version":{"qemu":{"micro":0,"minor":11,"major":8},"package":""},"capabilities":["oob","cap-shell"]}}"#;

/// Minimal fake QEMU: greet, then drain until the peer closes.
fn spawn_peer() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind peer");
    let port = listener.local_addr().expect("peer addr").port();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { continue };
            let _ = s.write_all(GREETING.as_bytes());
            let _ = s.write_all(b"\n");
            let _ = s.flush();
            let mut buf = [0u8; 4096];
            loop {
                match s.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        }
    });
    port
}

/// Run `f` on a fresh thread; true if it finished within `secs`. A false
/// return leaks the worker thread (parked in the very hang under test) —
/// acceptable in a failing test; the process still exits when main returns.
fn finished_within(secs: u64, f: impl FnOnce() + Send + 'static) -> bool {
    let done = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&done);
    thread::spawn(move || {
        f();
        flag.store(true, Ordering::SeqCst);
    });
    let deadline = Instant::now() + Duration::from_secs(secs);
    while !done.load(Ordering::SeqCst) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    done.load(Ordering::SeqCst)
}

/// The exact hazard shape: `rt` declared before `io`, so field-drop order
/// puts the blocked `Runtime::drop` in front of the last command sender.
/// The fields are never read — their declaration ORDER is the test.
#[allow(dead_code)]
struct Harness {
    rt: tokio::runtime::Runtime,
    io: QmpIo,
    events: IoEvents,
}

#[test]
fn dropping_the_caller_runtime_does_not_wait_for_the_loop() {
    let port = spawn_peer();
    let rt = tokio::runtime::Builder::new_current_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("test runtime");
    let endpoint = QmpEndpoint::Tcp {
        host: "127.0.0.1".to_string(),
        port,
    };
    let (io, mut events) = rt
        .block_on(async move { QmpIo::spawn(endpoint, IoConfig::default()) })
        .expect("spawn run loop");
    // Connected: the greeting proves the loop is live and serving.
    let mut greeted = false;
    for _ in 0..8 {
        match events.next() {
            Some(vb_qmp_io::IoEvent::Greeting) => {
                greeted = true;
                break;
            }
            Some(_) => continue,
            None => break,
        }
    }
    assert!(greeted, "fake peer greeting never arrived");

    let harness = Harness { rt, io, events };
    // No shutdown was called: before the fix this drop blocked forever.
    assert!(
        finished_within(5, move || drop(harness)),
        "dropping the caller runtime blocked: the QMP run loop must not live \
         on the caller's runtime (drop-order deadlock, design doc Follow-ups)"
    );
}

#[test]
fn dropping_every_sender_ends_the_loop_thread() {
    let port = spawn_peer();
    let rt = tokio::runtime::Builder::new_current_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("test runtime");
    let endpoint = QmpEndpoint::Tcp {
        host: "127.0.0.1".to_string(),
        port,
    };
    let (io, events) = rt
        .block_on(async move { QmpIo::spawn(endpoint, IoConfig::default()) })
        .expect("spawn run loop");
    // Every drop happens on the bounded watchdog thread: a regression that
    // re-puts the loop on the caller runtime hangs THAT thread (and fails
    // the assert) instead of parking the main test thread forever.
    let ended = finished_within(5, move || {
        drop(rt);
        drop(io);
        // The loop must notice the closed command channel and stop: the
        // event stream drains and ends (ev_tx drops with the loop).
        let mut ev = events;
        while ev.next().is_some() {}
    });
    assert!(ended, "run loop did not stop after every QmpIo sender dropped");
}

#[test]
fn spawn_needs_no_caller_runtime() {
    // The dedicated-thread design dropped the runtime-context requirement:
    // spawn is plain channel setup + thread start outside any runtime.
    let port = spawn_peer();
    let endpoint = QmpEndpoint::Tcp {
        host: "127.0.0.1".to_string(),
        port,
    };
    let (io, mut events) = QmpIo::spawn(endpoint, IoConfig::default()).expect("spawn without a runtime");
    let greeted = Arc::new(AtomicBool::new(false));
    let greeted_flag = Arc::clone(&greeted);
    let observed = finished_within(5, move || {
        for _ in 0..8 {
            match events.next() {
                Some(vb_qmp_io::IoEvent::Greeting) => {
                    greeted_flag.store(true, Ordering::SeqCst);
                    break;
                }
                Some(_) => continue,
                None => break,
            }
        }
    });
    drop(io);
    assert!(
        observed && greeted.load(Ordering::SeqCst),
        "loop did not greet without a caller runtime"
    );
}
