//! In-process fake-QEMU peer tests: real `vb-serial` channel behavior over
//! Unix and TCP chardev sockets, driven through the public [`Console`] API.
//!
//! The fake QEMU peer plays the chardev *server* role (the emitted chardev
//! args carry `server,nowait`, so QEMU listens and the adapter dials): tests
//! bind a `UnixListener`/`TcpListener`, let [`Console::connect`] dial it, and
//! script the guest-output / host-input byte flow on the accepted socket.

#[cfg(unix)]
use std::path::PathBuf;
#[cfg(unix)]
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
// The fake chardev for the POSIX tests is an AF_UNIX listener; the win32
// target runs only the TCP-shaped tests (mirrors `address.rs` gating).
#[cfg(unix)]
use tokio::net::UnixListener;
use tokio::time::timeout;

use vb_serial::SerialEvent;
#[cfg(unix)]
use vb_serial::SerialChannelConfig;

use crate::address::Address;
use crate::error::Error;
use crate::transport::{Console, ConsoleEvent, ConsoleOptions, Retry};
#[cfg(unix)]
use crate::transport::SessionEnd;

const WAIT: Duration = Duration::from_secs(5);

/// Fast, test-friendly options: generous reconnect budget for a chardev that
/// comes back late, small bounded queues (RS-05 still exercised).
fn fast_options() -> ConsoleOptions {
    ConsoleOptions {
        retry: Retry::new(20, Duration::from_millis(10)),
        event_queue_capacity: 64,
        input_queue_capacity: 16,
        ..ConsoleOptions::default()
    }
}

#[cfg(unix)]
static SOCK_SEQ: AtomicU32 = AtomicU32::new(0);

#[cfg(unix)]
fn temp_sock_path() -> PathBuf {
    let n = SOCK_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("vbserialio-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join(format!("s{n}.sock"));
    let _ = std::fs::remove_file(&path);
    path
}

async fn recv_event(console: &mut Console) -> ConsoleEvent {
    timeout(WAIT, console.next_event())
        .await
        .expect("event timeout")
        .expect("event stream closed")
}

/// Await the next `Reconnected` lifecycle event.
#[cfg(unix)]
async fn await_reconnected(console: &mut Console) {
    match recv_event(console).await {
        ConsoleEvent::Reconnected => {}
        other => panic!("expected Reconnected, got {other:?}"),
    }
}

/// Collect events until the next `Line`, returning it together with the
/// `Serial` events that preceded it (in order).
async fn next_line(console: &mut Console) -> (SerialEvent, Vec<SerialEvent>) {
    let mut preceding = Vec::new();
    loop {
        match recv_event(console).await {
            ConsoleEvent::Serial(SerialEvent::Line { seq, bytes }) => {
                return (SerialEvent::Line { seq, bytes }, preceding);
            }
            ConsoleEvent::Serial(ev) => preceding.push(ev),
            ConsoleEvent::Lost { reason } => {
                panic!("session lost before a line emerged: {reason:?}")
            }
            other => panic!("expected more events, got {other:?}"),
        }
    }
}

/// The content bytes of a `Line` event.
#[cfg(unix)]
fn line_bytes(ev: &SerialEvent) -> &[u8] {
    match ev {
        SerialEvent::Line { bytes, .. } => bytes,
        other => panic!("expected Line, got {other:?}"),
    }
}

/// Await `Lost { reason }`.
#[cfg(unix)]
async fn await_lost(console: &mut Console, expected: SessionEnd) {
    match recv_event(console).await {
        ConsoleEvent::Lost { reason } => {
            // Compare via Debug since io::Error is not PartialEq.
            assert_eq!(
                format!("{reason:?}"),
                format!("{expected:?}"),
                "wrong session end reason"
            );
        }
        other => panic!("expected Lost, got {other:?}"),
    }
}

// -- tests -------------------------------------------------------------------

#[cfg(unix)]
#[tokio::test]
async fn unix_chardev_pump_is_bidirectional_and_fifo() {
    let path = temp_sock_path();
    let listener = UnixListener::bind(&path).expect("bind fake chardev");
    let mut console = Console::connect(Address::unix(&path), fast_options())
        .await
        .expect("connect to chardev");

    // Fake QEMU (chardev server) emits guest console output in chunks.
    let (mut peer, _addr) = timeout(WAIT, listener.accept())
        .await
        .expect("accept timeout")
        .expect("accept failed");
    for chunk in [b"one\n".as_slice(), b"two\n", b"three\n"] {
        peer.write_all(chunk).await.expect("peer write");
    }

    // Line events emerge through the vb-serial line discipline in FIFO
    // order with monotonic sequence numbers. Socket chunk boundaries are
    // transport behavior (the three writes may coalesce into one feed), so
    // the raw Data assertion is cumulative over all feeds: every guest byte
    // is observed exactly once, in arrival order.
    let mut seen_data: Vec<u8> = Vec::new();
    for (seq, expected) in [(0u64, "one\n"), (1, "two\n"), (2, "three\n")] {
        let (line, preceding) = next_line(&mut console).await;
        assert_eq!(line, SerialEvent::Line {
            seq,
            bytes: expected.trim_end().as_bytes().to_vec(),
        });
        for ev in preceding {
            if let SerialEvent::Data(b) = ev {
                seen_data.extend_from_slice(&b);
            }
        }
    }
    assert_eq!(seen_data, b"one\ntwo\nthree\n".to_vec());

    // Host input flows back through the channel's ByteSink path to the peer.
    console.send_input(b"reboot\n").expect("input queued");
    let mut buf = [0u8; 32];
    let n = timeout(WAIT, peer.read(&mut buf))
        .await
        .expect("input timeout")
        .expect("peer read failed");
    assert_eq!(&buf[..n], b"reboot\n");

    // Peer close is a clean session end: model flush (Eof) then Lost.
    drop(peer);
    match recv_event(&mut console).await {
        ConsoleEvent::Serial(SerialEvent::Eof) => {}
        other => panic!("expected Eof after peer close, got {other:?}"),
    }
    await_lost(&mut console, SessionEnd::Eof).await;

    console.shutdown().await;
}

#[tokio::test]
async fn tcp_chardev_shape_pumps_bidirectionally() {
    // win32 chardev shape: loopback TCP (transports.ts win32 branch).
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind tcp chardev");
    let port = listener.local_addr().expect("local addr").port();
    let mut console = Console::connect(Address::tcp(port), fast_options())
        .await
        .expect("connect tcp chardev");

    let (mut peer, _addr) = timeout(WAIT, listener.accept())
        .await
        .expect("accept timeout")
        .expect("accept failed");
    peer.write_all(b"guest says hi\r\n").await.expect("peer write");

    // CRLF is normalized by the line discipline; Data carries the raw bytes.
    let (line, preceding) = next_line(&mut console).await;
    assert_eq!(
        line,
        SerialEvent::Line {
            seq: 0,
            bytes: b"guest says hi".to_vec(),
        }
    );
    assert!(preceding.contains(&SerialEvent::Data(b"guest says hi\r\n".to_vec())));

    console.send_input(b"\x03").expect("input queued"); // Ctrl-C
    let mut buf = [0u8; 8];
    let n = timeout(WAIT, peer.read(&mut buf))
        .await
        .expect("input timeout")
        .expect("peer read failed");
    assert_eq!(&buf[..n], b"\x03");

    console.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn line_discipline_emits_framed_lines_with_seq_attribution() {
    let path = temp_sock_path();
    let listener = UnixListener::bind(&path).expect("bind");
    let mut console = Console::connect(Address::unix(&path), fast_options())
        .await
        .expect("connect");
    let (mut peer, _addr) = timeout(WAIT, listener.accept())
        .await
        .expect("accept")
        .expect("accept failed");

    // One chunk with two lines, then a split line across chunks.
    peer.write_all(b"alpha\nbeta\n").await.expect("write");
    let (line0, _) = next_line(&mut console).await;
    assert_eq!(
        line0,
        SerialEvent::Line {
            seq: 0,
            bytes: b"alpha".to_vec(),
        }
    );
    let (line1, _) = next_line(&mut console).await;
    assert_eq!(
        line1,
        SerialEvent::Line {
            seq: 1,
            bytes: b"beta".to_vec(),
        }
    );
    peer.write_all(b"par").await.expect("write");
    peer.write_all(b"tial\n").await.expect("write");
    let (line2, _) = next_line(&mut console).await;
    assert_eq!(
        line2,
        SerialEvent::Line {
            seq: 2,
            bytes: b"partial".to_vec(),
        }
    );

    console.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn redaction_masks_secrets_in_data_and_line_events() {
    let path = temp_sock_path();
    let listener = UnixListener::bind(&path).expect("bind");
    let mut opts = fast_options();
    opts.channel = SerialChannelConfig::with_secrets(vec!["hunter2".to_string()]);
    let mut console = Console::connect(Address::unix(&path), opts)
        .await
        .expect("connect");
    let (mut peer, _addr) = timeout(WAIT, listener.accept())
        .await
        .expect("accept")
        .expect("accept failed");

    // Streaming redaction holds back `len(secret) - 1` bytes at chunk ends,
    // so the trailing context (and even the line terminator) can ride in the
    // carry until the stream flushes. Closing the peer triggers the model's
    // `finish()` flush (carry + partial line), which is where the Line
    // emerges — the adapter must deliver it, redacted.
    peer.write_all(b"password=hunter2 ok!!\n").await.expect("write");
    drop(peer);
    let (line, preceding) = next_line(&mut console).await;

    let mut observed: Vec<u8> = Vec::new();
    for ev in &preceding {
        if let SerialEvent::Data(b) = ev {
            observed.extend_from_slice(b);
        }
    }
    if let SerialEvent::Line { bytes, .. } = &line {
        observed.extend_from_slice(bytes);
    }
    // The secret never reaches any event, in any chunk.
    assert!(
        !observed.windows(7).any(|w| w == b"hunter2"),
        "secret leaked into events: {observed:?}"
    );
    assert!(observed.windows(10).any(|w| w == b"[redacted]"));
    assert_eq!(
        line,
        SerialEvent::Line {
            seq: 0,
            bytes: b"password=[redacted] ok!!".to_vec(),
        }
    );

    console.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn reconnects_after_chardev_drop_and_keeps_seq_attribution() {
    let path = temp_sock_path();
    let listener = UnixListener::bind(&path).expect("bind");
    let mut console = Console::connect(Address::unix(&path), fast_options())
        .await
        .expect("connect");
    let (mut peer, _addr) = timeout(WAIT, listener.accept())
        .await
        .expect("accept")
        .expect("accept failed");
    peer.write_all(b"first\n").await.expect("write");
    let (line0, _) = next_line(&mut console).await;
    assert_eq!(line_bytes(&line0), b"first");

    // The chardev drops (VM stop): peer and listener go away.
    drop(peer);
    drop(listener);
    match recv_event(&mut console).await {
        ConsoleEvent::Serial(SerialEvent::Eof) => {}
        other => panic!("expected Eof on chardev drop, got {other:?}"),
    }
    await_lost(&mut console, SessionEnd::Eof).await;

    // The chardev comes back (VM restart): unlink + rebind the same path.
    std::fs::remove_file(&path).expect("unlink stale socket");
    let listener2 = UnixListener::bind(&path).expect("rebind chardev");
    await_reconnected(&mut console).await;
    let (mut peer2, _addr) = timeout(WAIT, listener2.accept())
        .await
        .expect("accept")
        .expect("accept failed");
    peer2.write_all(b"second\n").await.expect("write");

    // The channel (and its line seq) persists across reconnects.
    let (line1, _) = next_line(&mut console).await;
    assert_eq!(line_bytes(&line1), b"second");
    let seq0 = match &line0 {
        SerialEvent::Line { seq, .. } => *seq,
        other => panic!("expected Line, got {other:?}"),
    };
    let seq1 = match &line1 {
        SerialEvent::Line { seq, .. } => *seq,
        other => panic!("expected Line, got {other:?}"),
    };
    assert_eq!(seq0 + 1, seq1);

    console.shutdown().await;
}

// The dead-chardev budget check dials an AF_UNIX path (POSIX chardev shape).
#[cfg(unix)]
#[tokio::test]
async fn connect_fails_typed_after_retry_budget() {
    let path = temp_sock_path(); // never bound
    let opts = ConsoleOptions {
        retry: Retry::new(2, Duration::from_millis(1)),
        ..ConsoleOptions::default()
    };
    let err = Console::connect(Address::unix(path), opts)
        .await
        .expect_err("must fail on a dead chardev");
    match err {
        Error::Connect { attempts, .. } => assert_eq!(attempts, 2),
        other => panic!("expected Connect, got {other:?}"),
    }
}

#[tokio::test]
async fn invalid_bounds_are_rejected_fail_closed() {
    // Zero queue capacity (RS-06 fail-closed).
    let mut opts = fast_options();
    opts.event_queue_capacity = 0;
    assert!(matches!(
        Console::connect(Address::tcp(1), opts).await,
        Err(Error::Config(_))
    ));

    // Invalid vb-serial channel bound (zero line width).
    let mut opts = fast_options();
    opts.channel.line.max_line_bytes = 0;
    assert!(matches!(
        Console::connect(Address::tcp(1), opts).await,
        Err(Error::Config(_))
    ));
}