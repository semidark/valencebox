//! POSIX `vb __sshbridge` teardown regressions (H-31): the bridge must tear
//! down on the REMOTE close — never waiting on stdin EOF — and must
//! half-close the socket's write side on stdin EOF (the oracle's
//! `process.stdin.once("end", () => sock.end())` FIN, `client.ts`
//! `bridgeSocketToStdio`). The real stdin/stdout are process-global and
//! uncapturable in-process, so the bridge runs against in-memory endpoints
//! via `bridge_socket_with` (the same honest deviation as the L1a test in
//! `cli.rs`, which pins the flush-per-chunk data path).

#![cfg(unix)]

use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use vb_bin::transport::bridge_socket_with;

/// Bounded-wait budget: generous for a loaded CI box, still finite — a hung
/// bridge (the H-31 shape) must fail the test, not hang the suite.
const BOUND: Duration = Duration::from_secs(10);

/// Writer double: commits every byte on write (flush is a no-op) so the
/// test can assert the flushed payload after the bridge returns.
#[derive(Default)]
struct Sink(Arc<Mutex<Vec<u8>>>);

impl Write for Sink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "vb-sshbridge-{tag}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// H-31 regression: the guest/worker closes the forward first while ssh is
/// still alive (its stdin never EOFs). The bridge must return on the remote
/// close with the pending stdout flushed — the old shape blocked the caller
/// in `std::io::copy(&mut stdin, ...)`, hanging until stdin EOF.
#[test]
fn h31_remote_close_first_returns_without_stdin_eof() {
    let dir = temp_dir("h31");
    let sock = dir.join("fwd.sock");
    let listener = UnixListener::bind(&sock).unwrap();

    // Multi-chunk, newline-free (SSH KEX shape) so the flush path is
    // exercised on the way out.
    let payload: Vec<u8> = (0u8..=255).cycle().take(70 * 1024).collect();
    let payload_for_server = payload.clone();
    let server = std::thread::spawn(move || {
        let (mut conn, _) = listener.accept().unwrap();
        conn.write_all(&payload_for_server).unwrap();
        conn.flush().unwrap();
        drop(conn); // the remote close — stdin below never EOFs
    });

    // never-EOF stdin: hold the peer of a socket pair so the bridge's stdin
    // reader blocks forever (exactly the H-31 hang condition).
    let (stdin, _stdin_keep) = UnixStream::pair().unwrap();
    let got = Arc::new(Mutex::new(Vec::new()));
    let got_for_sink = Arc::clone(&got);
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(bridge_socket_with(&sock, stdin, Sink(got_for_sink)));
    });

    let res = rx.recv_timeout(BOUND).unwrap_or_else(|e| {
        panic!("bridge must return on the remote close without stdin EOF (H-31): {e}")
    });
    assert!(res.is_ok(), "bridge_socket_with: {res:?}");
    assert_eq!(
        &*got.lock().unwrap(),
        &payload,
        "pending stdout must be flushed"
    );
    // The server thread owns `listener` and drops it when it finishes.
    server.join().expect("server thread");
    let _ = std::fs::remove_dir_all(&dir);
}

/// stdin EOF must FIN the bridge→socket direction (half-close), NOT end the
/// bridge: socket→stdout keeps flowing until the remote closes. A full
/// close on stdin EOF would break the server's write below (EPIPE).
#[test]
fn stdin_eof_half_closes_the_socket_write_side() {
    let dir = temp_dir("halfclose");
    let sock = dir.join("fwd.sock");
    let listener = UnixListener::bind(&sock).unwrap();

    // stdin that EOFs immediately: drop the peer of a socket pair.
    let (stdin, stdin_other) = UnixStream::pair().unwrap();
    drop(stdin_other);

    let got = Arc::new(Mutex::new(Vec::new()));
    let got_for_sink = Arc::clone(&got);
    let (tx, rx) = mpsc::channel();
    let sock_for_bridge = sock.clone();
    std::thread::spawn(move || {
        let _ = tx.send(bridge_socket_with(&sock_for_bridge, stdin, Sink(got_for_sink)));
    });

    let (mut conn, _) = listener.accept().unwrap();
    // The half-close landed: the server's read EOFs …
    let mut eof = Vec::new();
    conn.read_to_end(&mut eof).unwrap();
    assert!(eof.is_empty(), "the write side must EOF cleanly, got {eof:?}");
    // … while the write side is still open: the bridge is still pumping
    // remote→stdout (a full close would fail this write with EPIPE).
    conn.write_all(b"still-flowing").unwrap();
    conn.flush().unwrap();

    // stdin EOF alone must NOT return the bridge — it waits for the remote.
    assert!(
        rx.recv_timeout(Duration::from_millis(300)).is_err(),
        "the bridge must not return on stdin EOF alone (it half-closes \
         and keeps pumping until the remote closes)"
    );
    // Now the remote closes → the bridge returns Ok with the marker flushed.
    drop(conn);
    let res = rx
        .recv_timeout(BOUND)
        .unwrap_or_else(|e| panic!("bridge must return on the remote close: {e}"));
    assert!(res.is_ok(), "bridge_socket_with: {res:?}");
    assert_eq!(&*got.lock().unwrap(), b"still-flowing");
    drop(listener);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Exit-code contract (oracle `vb-cli.md`): a bridge that cannot connect
/// returns `Err` → `bridge_error` → exit 1. The address must appear in the
/// message (the CLI prints `error: ssh bridge: <message>`).
#[test]
fn connect_failure_is_an_err() {
    let dir = temp_dir("connect-fail");
    let missing = dir.join("nope.sock");
    // stdin is irrelevant: the connect fails first.
    let (stdin, stdin_other) = UnixStream::pair().unwrap();
    drop(stdin_other);
    let err = bridge_socket_with(&missing, stdin, Sink::default())
        .expect_err("a missing forward socket must not bridge silently");
    assert!(err.contains("connect"), "err: {err}");
    assert!(err.contains("nope.sock"), "err: {err}");
    let _ = std::fs::remove_dir_all(&dir);
}