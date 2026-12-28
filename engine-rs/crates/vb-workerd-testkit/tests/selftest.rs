//! Self-tests: prove the fake behaves like the TS oracles expect —
//! greeting + query-status round-trip through the real vb-qmp session,
//! the negotiation gates on both sides (the fake refuses pre-negotiation
//! commands on the wire, the session refuses them before the wire),
//! mux HELLO/OPEN/echo observed through the real vb-mux host-side channel,
//! the serial login prompt (`LOGIN_DETECTOR` = `/login:/`), the `shutdown`
//! mux target powering the fake off, and `die_after` recording a qemu-exit.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::UnixStream;
use vb_mux::{Event, MuxChannel, Role};
use vb_qmp::session::{QmpSession, SessionError, Settled, SubmitResult};
use vb_workerd_testkit::{ExitReason, FakeEvent, FakeExit, FakeQemu};

/// Process-scoped disposable socket paths (same pattern as vb-mux-io tests).
fn tmp_path(tag: &str) -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "vb-workerd-testkit-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir.join(tag)
}

async fn wait_gone(path: &Path) -> bool {
    for _ in 0..100 {
        if !path.exists() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    !path.exists()
}

/// Read one transport chunk into the host-side channel, write the frames it
/// emits, and return the non-frame events.
async fn pump(rd: &mut OwnedReadHalf, wr: &mut OwnedWriteHalf, host: &mut MuxChannel) -> Vec<Event> {
    let mut buf = [0u8; 8192];
    let n = tokio::time::timeout(Duration::from_secs(5), rd.read(&mut buf))
        .await
        .expect("mux read timeout")
        .expect("mux read");
    host.feed(&buf[..n]);
    let mut events = Vec::new();
    let mut bytes = Vec::new();
    for event in host.drain_out() {
        match event {
            Event::Frame(frame) => frame.encode(&mut bytes),
            other => events.push(other),
        }
    }
    if !bytes.is_empty() {
        wr.write_all(&bytes).await.expect("mux write");
    }
    events
}

async fn send_frames(host: &mut MuxChannel, wr: &mut OwnedWriteHalf) {
    let mut bytes = Vec::new();
    for event in host.drain_out() {
        if let Event::Frame(frame) = event {
            frame.encode(&mut bytes);
        }
    }
    if !bytes.is_empty() {
        wr.write_all(&bytes).await.expect("mux write");
    }
}

/// Negotiate a fresh fake QMP session (H4: real QEMU rejects everything but
/// `qmp_capabilities` pre-negotiation; the fake enforces the same rule).
async fn negotiate(
    lines: &mut tokio::io::Lines<BufReader<OwnedReadHalf>>,
    wr: &mut OwnedWriteHalf,
) {
    wr.write_all(b"{\"execute\":\"qmp_capabilities\",\"id\":\"0\"}\n").await.unwrap();
    let reply = lines.next_line().await.unwrap().expect("capabilities reply");
    assert!(reply.contains("\"return\""), "capabilities reply: {reply}");
}

#[tokio::test]
async fn qmp_greeting_then_query_status_via_vb_qmp_session() {
    let qmp = tmp_path("qmp.sock");
    let fake = FakeQemu::builder().qmp_unix(&qmp).spawn().expect("spawn fake");
    let stream = UnixStream::connect(&qmp).await.expect("qmp connect");
    let (rd, mut wr) = stream.into_split();
    let mut lines = BufReader::new(rd).lines();

    let greeting = lines.next_line().await.unwrap().expect("greeting line");
    assert!(
        greeting.contains("\"QMP\"") && greeting.contains("{\"fake\":true}"),
        "greeting: {greeting}"
    );

    // Drive the real vb-qmp session state machine against the fake.
    let mut session = QmpSession::new();
    session.transport_established(5_000);
    // QmpSession::feed is NDJSON framing: it needs the line terminator.
    assert!(session.feed(&format!("{greeting}\n")).greeting, "session consumed the greeting");

    let SubmitResult::Send { command } =
        session.submit("qmp_capabilities", None, 5_000).expect("submit capabilities")
    else {
        panic!("first submit must be in flight");
    };
    wr.write_all(command.request.as_bytes()).await.expect("write capabilities");
    let line = lines.next_line().await.unwrap().expect("capabilities reply");
    assert_eq!(
        session.feed(&format!("{line}\n")).settled.len(),
        1,
        "capabilities settled"
    );

    let SubmitResult::Send { command } =
        session.submit("query-status", None, 5_000).expect("submit query-status")
    else {
        panic!("second submit must be in flight");
    };
    wr.write_all(command.request.as_bytes()).await.expect("write query-status");
    let line = lines.next_line().await.unwrap().expect("query-status reply");
    let outcome = session.feed(&format!("{line}\n"));
    match outcome.settled.first() {
        Some(Settled::Ok { ret: Some(value), .. }) => {
            assert_eq!(value.get("status").and_then(|v| v.as_str()), Some("running"));
        }
        other => panic!("query-status must settle Ok with status: {other:?}"),
    }

    // query-balloon answers with the configured value; unknown commands get a
    // GenericError carrying the request id (mirrors the TS fake).
    wr.write_all(b"{\"execute\":\"query-balloon\",\"id\":\"3\"}\n").await.unwrap();
    let line = lines.next_line().await.unwrap().expect("balloon reply");
    assert!(line.contains("\"actual\":268435456") && line.contains("\"id\":\"3\""), "reply: {line}");
    wr.write_all(b"{\"execute\":\"bogus\",\"id\":\"9\"}\n").await.unwrap();
    let line = lines.next_line().await.unwrap().expect("error reply");
    assert!(line.contains("GenericError") && line.contains("\"id\":\"9\""), "reply: {line}");

    assert_eq!(
        fake.qmp_commands(),
        vec![
            "qmp_capabilities".to_owned(),
            "query-status".to_owned(),
            "query-balloon".to_owned(),
            "bogus".to_owned(),
        ]
    );
    fake.shutdown().await.expect("shutdown");
    assert!(wait_gone(&qmp).await, "qmp socket removed on shutdown");
}

#[tokio::test]
async fn mux_hello_open_and_echo_via_vb_mux_host_channel() {
    let mux = tmp_path("mux.sock");
    let fake = FakeQemu::builder().mux_unix(&mux).spawn().expect("spawn fake");
    let stream = UnixStream::connect(&mux).await.expect("mux connect");
    let (mut rd, mut wr) = stream.into_split();
    let mut host = MuxChannel::new(Role::Host);

    let events = pump(&mut rd, &mut wr, &mut host).await;
    assert!(events.contains(&Event::Ready), "guest HELLO makes the host channel ready");

    let id = host.open_stream("proxy").expect("open proxy stream");
    send_frames(&mut host, &mut wr).await;
    let events = pump(&mut rd, &mut wr, &mut host).await;
    assert!(events.contains(&Event::Opened { id, target: "proxy".to_owned() }));

    let payload = b"guest-service-echo";
    assert_eq!(host.stream_write(id, payload), payload.len());
    send_frames(&mut host, &mut wr).await;
    let mut echoed = Vec::new();
    for _ in 0..100 {
        pump(&mut rd, &mut wr, &mut host).await;
        let data = host.stream_read(id, 1024);
        if !data.is_empty() {
            echoed.extend_from_slice(&data);
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(echoed, b"guest-service-echo");
    assert!(fake.mux_targets().contains(&"proxy".to_owned()));
    fake.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn serial_trail_ends_in_the_login_detector_prompt() {
    let serial = tmp_path("serial.sock");
    let fake = FakeQemu::builder()
        .serial_unix(&serial)
        .boot_delay(Duration::from_millis(50))
        .login_after(Duration::from_millis(50))
        .spawn()
        .expect("spawn fake");
    let mut stream = UnixStream::connect(&serial).await.expect("serial connect");
    // LOGIN_DETECTOR oracle: /login:/ (sandbox/src/core/vm-instance.ts).
    let trail = tokio::time::timeout(Duration::from_secs(10), async {
        let mut acc = String::new();
        let mut buf = [0u8; 256];
        while !acc.contains("login:") {
            let n = stream.read(&mut buf).await.expect("serial read");
            assert_ne!(n, 0, "serial closed before the login prompt");
            acc.push_str(&String::from_utf8_lossy(&buf[..n]));
        }
        acc
    })
    .await
    .expect("login prompt within timeout");
    assert!(trail.contains("Ubuntu 24.04.1 LTS"), "trail: {trail:?}");
    fake.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn mux_shutdown_stream_powers_off_the_fake() {
    let mux = tmp_path("mux.sock");
    let fake = FakeQemu::builder().mux_unix(&mux).spawn().expect("spawn fake");
    let stream = UnixStream::connect(&mux).await.expect("mux connect");
    let (mut rd, mut wr) = stream.into_split();
    let mut host = MuxChannel::new(Role::Host);
    pump(&mut rd, &mut wr, &mut host).await;

    let id = host.open_stream("shutdown").expect("open shutdown stream");
    send_frames(&mut host, &mut wr).await;
    let events = pump(&mut rd, &mut wr, &mut host).await;
    assert!(events.contains(&Event::Opened { id, target: "shutdown".to_owned() }));

    let exit = fake.wait_for_exit(Duration::from_secs(5)).await.expect("exit after shutdown stream");
    assert_eq!(exit, FakeExit::exit_code(0, ExitReason::MuxShutdown));
    assert!(
        fake.wait_for_event(Duration::from_secs(2), |event| {
            *event == FakeEvent::MuxStreamOpened("shutdown".to_owned())
        })
        .await,
        "shutdown open recorded"
    );
    assert!(wait_gone(&mux).await, "mux socket removed on exit");
    assert!(UnixStream::connect(&mux).await.is_err(), "connect after exit must fail");
}

#[tokio::test]
async fn die_after_records_the_qemu_exit() {
    let qmp = tmp_path("qmp.sock");
    let fake = FakeQemu::builder()
        .qmp_unix(&qmp)
        .die_after(Duration::from_millis(100), FakeExit::terminated(9, ExitReason::DieAfter))
        .spawn()
        .expect("spawn fake");
    let exit = fake.wait_for_exit(Duration::from_secs(5)).await.expect("die_after exit");
    assert_eq!(exit.signal, Some(9));
    assert_eq!(exit.code, None);
    assert_eq!(exit.reason, ExitReason::DieAfter);
    assert!(fake.events().contains(&FakeEvent::Exit(exit)));
    assert!(wait_gone(&qmp).await, "qmp socket removed on exit");
    assert!(UnixStream::connect(&qmp).await.is_err(), "connect after exit must fail");
}

#[tokio::test]
async fn commands_before_qmp_capabilities_are_refused() {
    // H4: like real QEMU, the fake refuses every pre-negotiation command
    // (including `quit`) with CommandNotSupported; qmp_capabilities unlocks
    // the session, and a duplicate qmp_capabilities stays accepted.
    let qmp = tmp_path("qmp.sock");
    let fake = FakeQemu::builder().qmp_unix(&qmp).spawn().expect("spawn fake");
    let stream = UnixStream::connect(&qmp).await.expect("qmp connect");
    let (rd, mut wr) = stream.into_split();
    let mut lines = BufReader::new(rd).lines();
    let _greeting = lines.next_line().await.unwrap().expect("greeting line");

    wr.write_all(b"{\"execute\":\"query-status\",\"id\":\"1\"}\n").await.unwrap();
    let refused = lines.next_line().await.unwrap().expect("refused reply");
    assert!(
        refused.contains("CommandNotSupported") && refused.contains("\"id\":\"1\""),
        "pre-negotiation query-status must be refused: {refused}"
    );

    wr.write_all(b"{\"execute\":\"quit\",\"id\":\"2\"}\n").await.unwrap();
    let refused = lines.next_line().await.unwrap().expect("refused reply");
    assert!(
        refused.contains("CommandNotSupported") && !refused.contains("\"return\""),
        "pre-negotiation quit must be refused: {refused}"
    );
    assert!(
        fake.wait_for_exit(Duration::from_millis(200)).await.is_none(),
        "refused quit must not exit the fake"
    );

    // Negotiation unlocks the session; a duplicate stays legal (idempotent).
    negotiate(&mut lines, &mut wr).await;
    wr.write_all(b"{\"execute\":\"qmp_capabilities\",\"id\":\"3\"}\n").await.unwrap();
    let reply = lines.next_line().await.unwrap().expect("dup capabilities reply");
    assert!(reply.contains("\"return\""), "duplicate capabilities: {reply}");

    wr.write_all(b"{\"execute\":\"query-status\",\"id\":\"4\"}\n").await.unwrap();
    let reply = lines.next_line().await.unwrap().expect("query-status reply");
    assert!(reply.contains("\"return\"") && reply.contains("\"id\":\"4\""), "reply: {reply}");

    assert_eq!(
        fake.qmp_commands(),
        vec![
            "query-status".to_owned(),
            "quit".to_owned(),
            "qmp_capabilities".to_owned(),
            "qmp_capabilities".to_owned(),
            "query-status".to_owned(),
        ]
    );
    fake.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn session_gate_refuses_pre_negotiation_before_the_wire() {
    // W4-1: the vb-qmp session refuses ordinary commands locally before
    // qmp_capabilities settles — the rejection real QEMU (and this fake)
    // would send never has to hit the wire. After negotiation the same
    // command flows and settles normally.
    let qmp = tmp_path("qmp.sock");
    let fake = FakeQemu::builder().qmp_unix(&qmp).spawn().expect("spawn fake");
    let stream = UnixStream::connect(&qmp).await.expect("qmp connect");
    let (rd, mut wr) = stream.into_split();
    let mut lines = BufReader::new(rd).lines();
    let greeting = lines.next_line().await.unwrap().expect("greeting line");

    let mut session = QmpSession::new();
    session.transport_established(5_000);
    assert!(session.feed(&format!("{greeting}\n")).greeting);
    assert!(!session.negotiated());
    assert_eq!(
        session.submit("query-status", None, 5_000).unwrap_err(),
        SessionError::NotNegotiated,
        "the session gate refuses pre-negotiation commands"
    );

    // Negotiate through the session; the fake answers.
    let SubmitResult::Send { command } = session.negotiate(5_000).expect("negotiate") else {
        panic!("negotiation must be in flight");
    };
    wr.write_all(command.request.as_bytes()).await.expect("write capabilities");
    let line = lines.next_line().await.unwrap().expect("capabilities reply");
    assert!(session.feed(&format!("{line}\n")).negotiated, "session negotiated");
    assert!(session.negotiated());

    let SubmitResult::Send { command } =
        session.submit("query-status", None, 5_000).expect("query-status after negotiation")
    else {
        panic!("query-status must be in flight");
    };
    wr.write_all(command.request.as_bytes()).await.expect("write query-status");
    let line = lines.next_line().await.unwrap().expect("query-status reply");
    assert_eq!(session.feed(&format!("{line}\n")).settled.len(), 1);

    // The refused command never reached the fake: only the negotiation and
    // the settled query-status were recorded.
    assert_eq!(
        fake.qmp_commands(),
        vec!["qmp_capabilities".to_owned(), "query-status".to_owned()],
        "pre-negotiation refusal must stay local"
    );
    fake.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn system_powerdown_is_recorded_and_exits() {
    let qmp = tmp_path("qmp.sock");
    let fake = FakeQemu::builder().qmp_unix(&qmp).spawn().expect("spawn fake");
    let stream = UnixStream::connect(&qmp).await.expect("qmp connect");
    let (rd, mut wr) = stream.into_split();
    let mut lines = BufReader::new(rd).lines();
    let _greeting = lines.next_line().await.unwrap().expect("greeting line");
    negotiate(&mut lines, &mut wr).await;

    wr.write_all(b"{\"execute\":\"system_powerdown\",\"id\":\"1\"}\n").await.unwrap();
    let reply = lines.next_line().await.unwrap().expect("powerdown reply");
    assert!(reply.contains("\"return\"") && reply.contains("\"id\":\"1\""), "reply: {reply}");

    let exit = fake.wait_for_exit(Duration::from_secs(5)).await.expect("powerdown exit");
    assert_eq!(exit, FakeExit::exit_code(0, ExitReason::SystemPowerdown));
    assert!(fake.qmp_commands().contains(&"system_powerdown".to_owned()));
    assert!(fake.events().contains(&FakeEvent::Powerdown));
}

#[tokio::test]
async fn stall_mode_answers_powerdown_but_never_exits() {
    let qmp = tmp_path("qmp.sock");
    let fake = FakeQemu::builder()
        .qmp_unix(&qmp)
        .poweroff_on_shutdown(false)
        .spawn()
        .expect("spawn fake");
    let stream = UnixStream::connect(&qmp).await.expect("qmp connect");
    let (rd, mut wr) = stream.into_split();
    let mut lines = BufReader::new(rd).lines();
    let _greeting = lines.next_line().await.unwrap().expect("greeting line");
    negotiate(&mut lines, &mut wr).await;

    wr.write_all(b"{\"execute\":\"system_powerdown\",\"id\":\"1\"}\n").await.unwrap();
    let reply = lines.next_line().await.unwrap().expect("powerdown reply");
    assert!(reply.contains("\"return\""), "reply: {reply}");
    assert!(
        fake.wait_for_exit(Duration::from_millis(300)).await.is_none(),
        "stalled fake must not exit (grace-timeout fixture)"
    );
    assert!(fake.events().contains(&FakeEvent::Powerdown));
    fake.shutdown().await.expect("shutdown");
    assert!(wait_gone(&qmp).await);
}

#[tokio::test]
async fn quit_exits_and_shutdown_cleans_all_sockets() {
    let qmp = tmp_path("qmp.sock");
    let mux = tmp_path("mux.sock");
    let serial = tmp_path("serial.sock");
    let fake = FakeQemu::builder()
        .qmp_unix(&qmp)
        .mux_unix(&mux)
        .serial_unix(&serial)
        .spawn()
        .expect("spawn fake");
    let stream = UnixStream::connect(&qmp).await.expect("qmp connect");
    let (rd, mut wr) = stream.into_split();
    let mut lines = BufReader::new(rd).lines();
    let _greeting = lines.next_line().await.unwrap().expect("greeting line");
    negotiate(&mut lines, &mut wr).await;

    wr.write_all(b"{\"execute\":\"quit\",\"id\":\"1\"}\n").await.unwrap();
    let exit = fake.wait_for_exit(Duration::from_secs(5)).await.expect("quit exit");
    assert_eq!(exit, FakeExit::exit_code(0, ExitReason::QmpQuit));
    assert!(wait_gone(&qmp).await && wait_gone(&mux).await && wait_gone(&serial).await);
    // shutdown after an exit is a clean no-op.
    fake.shutdown().await.expect("shutdown after exit");
}
