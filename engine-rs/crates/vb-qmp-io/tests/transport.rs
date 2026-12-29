//! `QmpTransport` direct coverage: the sync `Transport` facade, the
//! in-runtime connect guard, UTF-8 chunking across split reads, EOF and
//! invalid-UTF-8 fail-closed behaviour, the RS-05 write-buffer bound and
//! `connect_async` idempotence.
//!
//! Fake peers are loopback std threads only — no QEMU, no guest, no VM
//! (this crate never spawns processes; RS-07).

#![cfg(unix)]

use std::io::{Read as _, Write as _};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use vb_qmp_io::{QmpEndpoint, QmpTransport, WRITE_BUFFER_CAP};
// The `Transport` trait is deliberately NOT re-exported by vb-qmp-io; the
// integration tests import it from vb-qmpclient (a regular dependency).
use vb_qmpclient::transport::{Transport, TransportError};

static SOCKET_COUNTER: AtomicU64 = AtomicU64::new(0);

/// A unique temp-socket path for this test run (pid + counter keeps
/// parallel test binaries from colliding).
fn temp_socket_path(tag: &str) -> PathBuf {
    let n = SOCKET_COUNTER.fetch_add(1, Ordering::SeqCst);
    let pid = std::process::id();
    std::env::temp_dir().join(format!("vb-qmp-io-{tag}-{pid}-{n}.sock"))
}

/// Removes the socket file when the test ends.
struct SocketCleanup(PathBuf);

impl Drop for SocketCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Poll `read` until it yields data or fails (`Ok(None)` = "nothing yet";
/// non-blocking streams return that between arrivals).
fn poll_read(tr: &mut QmpTransport) -> Result<Option<String>, TransportError> {
    const MAX_POLLS: u32 = 200;
    for _ in 0..MAX_POLLS {
        match tr.read() {
            Ok(Some(chunk)) => return Ok(Some(chunk)),
            Ok(None) => std::thread::sleep(Duration::from_millis(5)),
            Err(err) => return Err(err),
        }
    }
    panic!("read never settled after {MAX_POLLS} polls");
}

/// The sync facade outside any runtime: connect (temp-runtime bounded),
/// write/read an echo, close twice (idempotent, TS `sock?.destroy()`),
/// read-after-close fails.
#[test]
fn sync_facade_connect_echo_and_close() {
    let path = temp_socket_path("sync-facade");
    let _cleanup = SocketCleanup(path.clone());
    let listener = UnixListener::bind(&path).expect("bind");

    let peer = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let mut buf = [0u8; 256];
        let n = stream.read(&mut buf).expect("read request");
        stream.write_all(&buf[..n]).expect("echo");
    });

    let mut tr = QmpTransport::new(QmpEndpoint::Unix(path));
    tr.connect().expect("connect outside a runtime");
    assert!(tr.is_connected());
    tr.write("ping\n").expect("write");
    assert_eq!(
        poll_read(&mut tr).expect("read echo").as_deref(),
        Some("ping\n")
    );
    tr.close();
    tr.close(); // idempotent
    assert!(!tr.is_connected());
    assert_eq!(tr.read().unwrap_err().message(), "QMP transport closed");
    peer.join().expect("peer thread");
}

/// Inside a tokio runtime, the sync `connect` facade fails closed and
/// points at `connect_async` (a blocking connect would stall the reactor).
#[test]
fn connect_inside_runtime_points_at_connect_async() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime");
    rt.block_on(async {
        let mut tr = QmpTransport::new(QmpEndpoint::Unix(PathBuf::from(
            "/nonexistent/vb-qmp-io-runtime-guard.sock",
        )));
        let err = tr.connect().unwrap_err();
        assert!(
            err.message().contains("connect_async"),
            "guard should direct callers to connect_async, got: {}",
            err.message()
        );
    });
}

/// A multi-byte code point split across two socket reads: the 0xC3 lead
/// byte is held until 0xA9 arrives, then decoded as one "é" (TS
/// `sock.setEncoding("utf8")` buffering, `qmp.ts:65`).
#[test]
fn utf8_tail_split_across_reads_is_held_until_complete() {
    let path = temp_socket_path("utf8-tail");
    let _cleanup = SocketCleanup(path.clone());
    let listener = UnixListener::bind(&path).expect("bind");

    let peer = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        stream.write_all(&[0xC3]).expect("lead byte");
        std::thread::sleep(Duration::from_millis(50));
        stream.write_all(&[0xA9]).expect("trail byte");
        let mut buf = [0u8; 16];
        while stream.read(&mut buf).unwrap_or(0) > 0 {}
    });

    let mut tr = QmpTransport::new(QmpEndpoint::Unix(path));
    tr.connect().expect("connect");
    let chunk = poll_read(&mut tr).expect("read after tail completes");
    assert_eq!(chunk.as_deref(), Some("é"));
    tr.close();
    peer.join().expect("peer thread");
}

/// A byte that can never be valid UTF-8 fails closed (no silent
/// replacement characters on the control path).
#[test]
fn invalid_utf8_fails_closed() {
    let path = temp_socket_path("invalid-utf8");
    let _cleanup = SocketCleanup(path.clone());
    let listener = UnixListener::bind(&path).expect("bind");

    let peer = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        stream.write_all(&[0xFF]).expect("invalid byte");
        let mut buf = [0u8; 16];
        while stream.read(&mut buf).unwrap_or(0) > 0 {}
    });

    let mut tr = QmpTransport::new(QmpEndpoint::Unix(path));
    tr.connect().expect("connect");
    let err = poll_read(&mut tr).unwrap_err();
    assert_eq!(err.message(), "QMP stream contained invalid UTF-8");
    tr.close();
    peer.join().expect("peer thread");
}

/// A peer that accepts and immediately drops: the next read sees EOF and
/// fails with the connection-closed error (TS socket `close`, `qmp.ts:68`).
#[test]
fn peer_close_surfaces_as_connection_closed() {
    let path = temp_socket_path("peer-close");
    let _cleanup = SocketCleanup(path.clone());
    let listener = UnixListener::bind(&path).expect("bind");

    let peer = std::thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept");
        drop(stream); // accept and drop: EOF on the next read
    });

    let mut tr = QmpTransport::new(QmpEndpoint::Unix(path));
    tr.connect().expect("connect");
    let err = poll_read(&mut tr).unwrap_err();
    assert_eq!(err.message(), "QMP connection closed");
    tr.close();
    peer.join().expect("peer thread");
}

/// M-11 regression: a peer that writes a full read-chunk (4096 bytes) and
/// closes must have every byte delivered — the EOF is reported only AFTER
/// the bytes drained in the same read call were handed over. The old code
/// returned the closed-connection error the moment `read` returned `Ok(0)`,
/// dropping the message that had just arrived behind it (a trailing SHUTDOWN
/// event lost on clean QEMU exit).
#[test]
fn eof_after_partial_drain_delivers_bytes_before_the_error() {
    let path = temp_socket_path("eof-flush");
    let _cleanup = SocketCleanup(path.clone());
    let listener = UnixListener::bind(&path).expect("bind");

    // Exactly one READ_CHUNK (4096) bytes: a greeting line padded with a
    // whitespace filler line, then clean close — staged before the first
    // transport read so EOF lands in the same drain as the bytes.
    let mut payload = String::from("{\"QMP\":{\"version\":{}}}\n");
    payload.extend(std::iter::repeat_n(' ', 4096 - payload.len()));
    assert_eq!(payload.len(), 4096);
    let peer = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        stream.write_all(payload.as_bytes()).expect("write payload");
        let _ = stream.flush();
        drop(stream); // clean EOF right behind the bytes
    });

    let mut tr = QmpTransport::new(QmpEndpoint::Unix(path));
    tr.connect().expect("connect");
    // Drain until the transport reports closure: every byte must arrive
    // BEFORE the error, never swallowed by it.
    let mut acc = String::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    let err = loop {
        match tr.read() {
            Ok(Some(chunk)) => {
                acc.push_str(&chunk);
                assert!(acc.len() <= 4096, "transport invented bytes");
            }
            Ok(None) => {
                assert!(Instant::now() < deadline, "EOF never surfaced");
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(e) => break e,
        }
    };
    assert_eq!(err.message(), "QMP connection closed");
    assert_eq!(acc.len(), 4096, "bytes buffered at EOF were dropped (M-11)");
    assert!(acc.starts_with("{\"QMP\":{\"version\":{}}}\n"));
    // The EOF is sticky: the connection stays closed after delivery.
    assert_eq!(tr.read().unwrap_err().message(), "QMP connection closed");
    tr.close();
    peer.join().expect("peer thread");
}

/// A single request line larger than the RS-05 write bound fails before
/// touching the socket (a peer that stops reading cannot grow the buffer).
#[test]
fn write_buffer_cap_rejects_oversized_lines() {
    let path = temp_socket_path("write-cap");
    let _cleanup = SocketCleanup(path.clone());
    let listener = UnixListener::bind(&path).expect("bind");

    let peer = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        // Hold the connection open but never read.
        let mut buf = [0u8; 16];
        while stream.read(&mut buf).unwrap_or(0) > 0 {}
    });

    let mut tr = QmpTransport::new(QmpEndpoint::Unix(path));
    tr.connect().expect("connect");
    let oversized = "x".repeat(WRITE_BUFFER_CAP + 1024);
    let err = tr.write(&oversized).unwrap_err();
    assert_eq!(err.message(), "QMP write buffer exceeded 65536 bytes");
    tr.close();
    peer.join().expect("peer thread");
}

/// `connect_async` on an already-connected transport is `Ok(())` — the run
/// loop's phase 2 hands an already-up transport to the client machine,
/// whose first pump must not open a second socket.
#[test]
fn connect_async_is_idempotent() {
    let path = temp_socket_path("idempotent");
    let _cleanup = SocketCleanup(path.clone());
    let listener = UnixListener::bind(&path).expect("bind");

    let peer = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let mut buf = [0u8; 16];
        while stream.read(&mut buf).unwrap_or(0) > 0 {}
    });

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime");
    rt.block_on(async {
        let mut tr = QmpTransport::new(QmpEndpoint::Unix(path));
        tr.connect_async(Duration::from_secs(2))
            .await
            .expect("first connect_async");
        tr.connect_async(Duration::from_secs(2))
            .await
            .expect("second connect_async (idempotent)");
        assert!(tr.is_connected());
        tr.close();
    });
    peer.join().expect("peer thread");
}

/// R2-H07: `read()` drains at most [`READ_CAP`] bytes per call. Without
/// the cap, a peer bursting 4× the cap in one go makes the drain loop
/// buffer all of it before `decode`/`feed` ever saw a line — an OOM months
/// before the session's 1 MiB line cap could respond.
#[test]
fn read_caps_bytes_drained_per_call() {
    use vb_qmp_io::READ_CAP;

    const BURST_BYTES: usize = 4 * 64 * 1024; // 4× the per-call cap
    let path = temp_socket_path("read-cap");
    let _cleanup = SocketCleanup(path.clone());
    let listener = UnixListener::bind(&path).expect("bind");

    let peer = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        // One logical burst; the socket buffer may split it, so the peer
        // loops until every byte is in flight (the client drains as it
        // polls below).
        let burst = vec![b'Q'; BURST_BYTES];
        let mut written = 0usize;
        while written < burst.len() {
            match stream.write(&burst[written..]) {
                Ok(0) => panic!("peer write stalled"),
                Ok(n) => written += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => panic!("peer write failed: {e}"),
            }
        }
        // Keep the connection open long enough for the client to observe
        // the cap (not an early EOF), then close.
        std::thread::sleep(Duration::from_millis(50));
    });

    let mut tr = QmpTransport::new(QmpEndpoint::Unix(path));
    tr.connect().expect("connect");
    let first = poll_read(&mut tr).expect("first capped read").expect("some data");
    assert!(
        first.len() <= READ_CAP,
        "read() drained {} bytes in one call (cap {READ_CAP})",
        first.len()
    );

    // The remainder arrives on subsequent calls; nothing is lost or
    // oversized across the capped reads (EOF closes the connection).
    let mut total = first.len();
    loop {
        match tr.read() {
            Ok(Some(chunk)) => {
                assert!(
                    chunk.len() <= READ_CAP,
                    "later call drained {} bytes (cap {READ_CAP})",
                    chunk.len()
                );
                total += chunk.len();
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(5)),
            Err(_) => break, // closed after the peer's EOF was delivered
        }
    }
    assert_eq!(total, BURST_BYTES, "drain lost bytes across capped reads");
    peer.join().expect("peer thread");
}