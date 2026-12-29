//! `fake_worker` self-tests: the fake control-plane worker's `attach`
//! surface is proven through a real guest-role [`MuxChannel`] client —
//! the echo round-trip, the server-FIN close (release knob) and the
//! single-attach busy refusal. The `vb` binary's own end-to-end (spawning
//! the compiled CLI against the same fixture shape) lives in
//! `vb-bin/tests/attach.rs`.

#![cfg(unix)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::UnixStream;
use vb_mux::{Event, FrameDecoder, MuxChannel, Role};
use vb_rpc::codec::{encode_hello_params, RpcRequest};
use vb_rpc::json::{parse, Value};
use vb_rpc::{ATTACH_TARGET, RPC_TARGET};
use vb_workerd_testkit::{FakeWorker, BUSY_MESSAGE, FAKE_PID, NONCE};

/// Process-scoped disposable fixture roots (same pattern as the QMP
/// self-tests). The `vbtk-` prefix is intentionally short: on a macos
/// runner the ~50-char `/var/folders/.../T/` temp root plus the
/// `<tag>/testvm/worker.sock` suffix must stay under SUN_LEN 104 — the
/// previous `vb-workerd-testkit-attach-<pid>-<n>` prefix pushed the bind
/// path to 107 (hosted macos run 52424564963).
fn tmp_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "vbtk-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir.join(tag)
}

/// A guest-role mux client over the fake's `worker.sock`, speaking the
/// production wire protocol (the same pump pattern the QMP self-tests use
/// against the fake's chardevs).
///
/// Transport chunks are fed **frame-by-frame, draining every stream buffer
/// after each frame** — the release-on-final-FIN race the production
/// client solves the same way (`vb-bin/src/mux_transport.rs`
/// `MuxConn::on_bytes`): a chunk that carries a stream's last DATA frame
/// plus its FIN would otherwise release (and drop) the stream before the
/// consumer reads the buffered bytes.
struct Client {
    rd: OwnedReadHalf,
    wr: OwnedWriteHalf,
    ch: MuxChannel,
    decoder: FrameDecoder,
    /// Stream bytes drained out of the channel, keyed by stream id.
    bufs: HashMap<u32, Vec<u8>>,
}

impl Client {
    async fn connect(sock: &Path) -> Client {
        let stream = UnixStream::connect(sock).await.expect("connect worker.sock");
        let (rd, wr) = stream.into_split();
        let mut client = Client {
            rd,
            wr,
            ch: MuxChannel::new(Role::Guest),
            decoder: FrameDecoder::new(),
            bufs: HashMap::new(),
        };
        // `MuxChannel::new(Guest)` emits the HELLO; push it onto the wire.
        client.flush().await;
        client
    }

    /// Drain emitted frames onto the wire.
    async fn flush(&mut self) {
        let mut bytes = Vec::new();
        for event in self.ch.drain_out() {
            if let Event::Frame(frame) = event {
                frame.encode(&mut bytes);
            }
        }
        if !bytes.is_empty() {
            self.wr.write_all(&bytes).await.expect("mux write");
        }
    }

    /// Read one transport chunk, feed it frame-by-frame (draining stream
    /// buffers after every frame), write the frames the channel emits and
    /// return the non-frame events.
    async fn pump(&mut self) -> Vec<Event> {
        let mut buf = [0u8; 8192];
        let n = tokio::time::timeout(Duration::from_secs(5), self.rd.read(&mut buf))
            .await
            .expect("mux read timeout")
            .expect("mux read");
        let frames = self.decoder.push(&buf[..n]).expect("decode mux frames");
        for frame in frames {
            self.ch.feed(&frame.to_bytes());
            for id in self.ch.registry().ids() {
                let data = self.ch.stream_read(id, usize::MAX);
                if !data.is_empty() {
                    self.bufs.entry(id).or_default().extend(data);
                }
            }
        }
        let mut events = Vec::new();
        let mut bytes = Vec::new();
        for event in self.ch.drain_out() {
            match event {
                Event::Frame(frame) => frame.encode(&mut bytes),
                other => events.push(other),
            }
        }
        if !bytes.is_empty() {
            self.wr.write_all(&bytes).await.expect("mux write");
        }
        events
    }

    /// Pump until an event satisfies `pred`; returns every event of the
    /// matching batch (panics on timeout — every call site has a bound the
    /// fixture must meet).
    async fn pump_until(&mut self, pred: impl Fn(&Event) -> bool) -> Vec<Event> {
        for _ in 0..200 {
            let events = self.pump().await;
            let matched: Vec<Event> = events.into_iter().filter(|e| pred(e)).collect();
            if !matched.is_empty() {
                return matched;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("no matching mux event within 2 s");
    }

    /// Buffered bytes for a stream (drained by [`Client::pump`]); empty
    /// when nothing arrived.
    fn read(&mut self, id: u32) -> Vec<u8> {
        self.bufs.get_mut(&id).map(std::mem::take).unwrap_or_default()
    }

    /// One RPC round-trip on a fresh `rpc` stream (one NDJSON request line
    /// in + FIN, one response line out — the oracle's mux-rpc shape).
    async fn call(&mut self, id: f64, method: &str, params: Option<&Value>) -> Value {
        let stream = self.ch.open_stream(RPC_TARGET).expect("open rpc stream");
        self.flush().await;
        self.pump_until(|e| matches!(e, Event::Opened { id: sid, .. } if *sid == stream))
            .await;
        let line = format!("{}\n", RpcRequest::encode(id, method, params, None));
        assert_eq!(self.ch.stream_write(stream, line.as_bytes()), line.len());
        self.ch.stream_fin(stream);
        self.flush().await;
        let mut acc = Vec::new();
        for _ in 0..200 {
            self.pump().await;
            acc.extend_from_slice(&self.read(stream));
            if let Some(pos) = acc.iter().position(|b| *b == b'\n') {
                let text = String::from_utf8_lossy(&acc[..pos]).to_string();
                let response =
                    parse(&text).unwrap_or_else(|err| panic!("response {text:?}: {err:?}"));
                assert_eq!(
                    response.get("ok").and_then(Value::as_bool),
                    Some(true),
                    "rpc '{method}' failed: {text}"
                );
                return response.get("result").cloned().unwrap_or(Value::Null);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("no rpc response line within 2 s");
    }

    /// Open a stream and wait for the accept (`Event::Opened`).
    async fn open(&mut self, target: &str) -> u32 {
        let stream = self.ch.open_stream(target).expect("open stream");
        self.flush().await;
        self.pump_until(|e| matches!(e, Event::Opened { id, .. } if *id == stream))
            .await;
        stream
    }

    /// Pump until the stream reports end (both FINs crossed → release).
    async fn wait_done(&mut self, stream: u32) {
        self.pump_until(|e| matches!(e, Event::StreamDone { id } if *id == stream))
            .await;
    }

    /// Pump until `want` bytes were echoed for the stream; returns them.
    async fn read_bytes(&mut self, stream: u32, want: usize) -> Vec<u8> {
        let mut acc = Vec::new();
        for _ in 0..200 {
            self.pump().await;
            acc.extend_from_slice(&self.read(stream));
            if acc.len() >= want {
                return acc;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("stream {stream} never echoed {want} bytes (got {})", acc.len());
    }
}

/// Wait (bounded) for the fake's attach handler to be running — the gate
/// reserved the slot when the OPEN was processed; the handler start is the
/// observable the tests synchronize on.
async fn wait_attach_opened(fake: &FakeWorker) {
    for _ in 0..200 {
        if fake.attach_opened() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("fake worker attach handler never started");
}

#[tokio::test]
async fn attach_echoes_bytes_and_the_release_knob_closes_the_console() {
    let dir = tmp_dir("echo");
    let mut fake = FakeWorker::spawn(&dir, "testvm");
    let mut client = Client::connect(fake.socket_path()).await;

    // The nonce gate: `attach` opens require a handshaked session, and the
    // fake reports its identity in the hello result.
    let hello = client
        .call(1.0, "vm.hello", Some(&encode_hello_params(Some("test"), Some(NONCE))))
        .await;
    assert_eq!(hello.get("pid").and_then(Value::as_f64), Some(FAKE_PID as f64));

    // Open the console; the echo handler takes over.
    let console = client.open(ATTACH_TARGET).await;
    wait_attach_opened(&fake).await;
    assert!(fake.attach_active(), "single-attach slot reserved");

    // stdin → stream → echo → stdout.
    assert_eq!(client.ch.stream_write(console, b"ping"), 4);
    client.flush().await;
    assert_eq!(client.read_bytes(console, 4).await, b"ping");

    // The release knob stands in for the guest serial ending: the handler
    // half-closes (server FIN). Our FIN completes the exchange and the
    // stream releases; the slot frees for the next client.
    fake.release_attach();
    client.ch.stream_fin(console);
    client.flush().await;
    client.wait_done(console).await;
    assert!(!fake.attach_active(), "slot released once the handler ended");

    fake.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_second_concurrent_attach_is_refused_with_the_busy_message() {
    let dir = tmp_dir("busy");
    let mut fake = FakeWorker::spawn(&dir, "testvm");
    let mut client = Client::connect(fake.socket_path()).await;
    client
        .call(1.0, "vm.hello", Some(&encode_hello_params(Some("test"), Some(NONCE))))
        .await;

    // The first client holds the console (slot reserved at OPEN, handler
    // running once `attach_opened` flips).
    let first = client.open(ATTACH_TARGET).await;
    wait_attach_opened(&fake).await;

    // The second OPEN on the same session is refused with the workerd's
    // exact busy text; OPEN_FAIL carries the stream out as Refused +
    // StreamDone in one batch (both asserted from that batch).
    let second = client.ch.open_stream(ATTACH_TARGET).expect("open second attach");
    client.flush().await;
    let refused = client
        .pump_until(|e| {
            matches!(e, Event::Refused { id, reason } if *id == second && reason == BUSY_MESSAGE)
                || matches!(e, Event::StreamDone { id } if *id == second)
        })
        .await;
    assert!(
        refused.iter().any(|e| matches!(
            e,
            Event::Refused { id, reason } if *id == second && reason == BUSY_MESSAGE
        )),
        "second attach must be refused busy: {refused:?}"
    );
    assert!(
        refused.iter().any(|e| matches!(e, Event::StreamDone { id } if *id == second)),
        "refused stream must report StreamDone: {refused:?}"
    );
    assert!(fake.attach_active(), "the refusal must not free the first client's slot");

    // Clean up: release the first console and let it close.
    fake.release_attach();
    client.ch.stream_fin(first);
    client.flush().await;
    client.wait_done(first).await;

    fake.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}