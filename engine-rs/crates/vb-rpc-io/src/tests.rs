//! End-to-end tests over real Unix sockets with a hand-rolled mux client
//! (guest-role frames via `vb-mux`'s codec, mirroring what `vb-client`'s
//! wire expectations encode: `vm.hello` handshake, one NDJSON line per
//! `rpc` stream, `attach`/`fwd:<port>` OPEN targets).
//!
//! The suite drives the POSIX `worker.sock` shape (AF_UNIX listeners); the
//! win32 pipe transport is exercised by the win32 integration gates, not
//! here, so the whole module is unix-only (mirrors the `server`/`pipe` cfg
//! split in `lib.rs`).
#![cfg(unix)]

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use vb_mux::{Frame, FrameDecoder, FrameType};
use vb_rpc::json::{self, Value};
use vb_rpc::{RpcRequest, RpcSession, ServerConfig, PROTOCOL_VERSION};

use crate::connection::{OnRequestFn, StreamDoneFn, StreamHandlerFn};
use crate::methods::MethodRegistry;
use crate::stream::StreamHandle;
use crate::{ControlServer, ControlServerHandle, ControlServerOptions};

const NONCE: &str = "test-nonce-0123456789abcdef";
const CALL_TIMEOUT: Duration = Duration::from_secs(5);
/// Effectively disables liveness pings for the (fast) test connections.
const NO_TICK: Duration = Duration::from_secs(3600);

/// Frame-type codes as consts so tests can match on them directly.
const FT_DATA: u8 = FrameType::Data.value();
const FT_FIN: u8 = FrameType::Fin.value();
const FT_CREDIT: u8 = FrameType::Credit.value();

static SOCK_SEQ: AtomicU32 = AtomicU32::new(0);

/// Bind `worker.sock` inside a test-owned runtime (tokio net types need a
/// runtime context at creation; the runtime stays alive for the test).
fn bind_listener() -> (PathBuf, tokio::net::UnixListener, tokio::runtime::Runtime) {
    let dir = PathBuf::from("/tmp/vb-rpc-io-tests");
    std::fs::create_dir_all(&dir).expect("temp dir");
    let seq = SOCK_SEQ.fetch_add(1, Ordering::Relaxed);
    let path = dir.join(format!("vb-rpc-io-{}-{seq}.sock", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let _guard = runtime.enter();
    let listener = tokio::net::UnixListener::bind(&path).expect("bind worker.sock");
    drop(_guard);
    (path, listener, runtime)
}

/// The caller-side method table: `vm.get` echoes its params back next to a
/// fixed state, `vm.start`/`vm.stop` ack, `vm.boom` always fails.
struct FakeMethods;

impl MethodRegistry for FakeMethods {
    fn names(&self) -> Vec<String> {
        ["vm.get", "vm.start", "vm.stop", "vm.boom"].map(str::to_string).to_vec()
    }

    fn call(
        &self,
        method: &str,
        params: Option<&Value>,
        _session: &RpcSession,
    ) -> Result<Value, String> {
        match method {
            "vm.get" => {
                let mut fields = vec![("state".to_string(), Value::Str("running".to_string()))];
                if let Some(Value::Obj(entries)) = params {
                    for (key, value) in entries {
                        fields.push((key.clone(), value.clone()));
                    }
                }
                Ok(Value::Obj(fields))
            }
            "vm.start" => Ok(Value::Str("starting".to_string())),
            "vm.stop" => Ok(Value::Str("stopping".to_string())),
            "vm.boom" => Err("boom".to_string()),
            other => Err(format!("unhandled {other}")),
        }
    }
}

fn start_server(
    nonce: Option<&str>,
    on_stream: Option<StreamHandlerFn>,
) -> (PathBuf, tokio::runtime::Runtime, ControlServerHandle) {
    let (path, listener, runtime) = bind_listener();
    let mut config =
        ServerConfig::new(PROTOCOL_VERSION, "vb-rpc-io-test", std::process::id() as i64);
    if let Some(nonce) = nonce {
        config = config.with_auth_nonce(nonce);
    }
    let opts = ControlServerOptions {
        on_stream,
        tick_interval: NO_TICK,
        ..ControlServerOptions::new(config, Arc::new(FakeMethods))
    };
    let handle = ControlServer::spawn(listener, opts).expect("spawn control server");
    (path, runtime, handle)
}

/// Echo bridge: every inbound chunk is written straight back; peer EOF
/// (read -> None) is answered with a half-close.
fn echo_handler() -> StreamHandlerFn {
    Arc::new(|_target: String, mut stream: StreamHandle| {
        Box::pin(async move {
            while let Some(chunk) = stream.read().await {
                let mut offset = 0;
                while offset < chunk.len() {
                    match stream.write(&chunk[offset..]).await {
                        Ok(0) => tokio::time::sleep(Duration::from_millis(5)).await,
                        Ok(n) => offset += n,
                        Err(_) => return,
                    }
                }
            }
            let _ = stream.half_close().await;
        })
    })
}

/// Blocking guest-role mux client: HELLO on connect, even stream ids,
/// one NDJSON line per `rpc` stream (write + FIN, read one response line).
struct TestClient {
    sock: StdUnixStream,
    decoder: FrameDecoder,
    next_id: u32,
    /// Decoded-but-unconsumed frames. A single socket read can decode
    /// several frames (large DATA + the answering FIN); without this queue
    /// a `wait_for` that returns the first match would drop the rest.
    pending: VecDeque<Frame>,
}

impl TestClient {
    fn connect(path: &Path) -> TestClient {
        let sock = StdUnixStream::connect(path).expect("client connect");
        sock.set_read_timeout(Some(CALL_TIMEOUT)).expect("read timeout");
        let mut client = TestClient {
            sock,
            decoder: FrameDecoder::new(),
            next_id: 2,
            pending: VecDeque::new(),
        };
        client.send(Frame::new(FrameType::Hello.value(), 0, b"1".to_vec()));
        client
    }

    fn send(&mut self, frame: Frame) {
        self.sock.write_all(&frame.to_bytes()).expect("write frame");
    }

    fn send_raw(&mut self, bytes: &[u8]) {
        self.sock.write_all(bytes).expect("write raw");
    }

    fn alloc_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id += 2;
        id
    }

    /// One blocking socket read, decoded into frames (panics on timeout or
    /// EOF). Timeout is the socket read timeout (CALL_TIMEOUT).
    fn read_frames(&mut self) -> Vec<Frame> {
        let mut buf = [0u8; 8192];
        match self.sock.read(&mut buf) {
            Ok(0) => panic!("server closed the connection"),
            Ok(n) => self.decoder.push(&buf[..n]).expect("frame decode"),
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                panic!("timed out waiting for frames");
            }
            Err(err) => panic!("client read error: {err}"),
        }
    }

    fn wait_for(&mut self, pred: impl Fn(&Frame) -> bool) -> Frame {
        loop {
            if let Some(i) = self.pending.iter().position(&pred) {
                return self.pending.remove(i).unwrap();
            }
            // Nothing queued matches: block on the socket for more frames.
            // A single read can decode several frames (a large DATA and the
            // FIN that answers it, or DATA for another stream). Every
            // decoded frame is kept in `pending` for the wait that matches
            // it — the queue only ever loses the frame being returned.
            let fresh = self.read_frames();
            self.pending.extend(fresh);
        }
    }

    fn open_target(&mut self, target: &str) -> u32 {
        let id = self.alloc_id();
        self.send(Frame::new(FrameType::Open.value(), id, target.as_bytes().to_vec()));
        id
    }

    fn expect_open_ok(&mut self, id: u32) {
        self.wait_for(|f| f.frame_type == FrameType::OpenOk.value() && f.stream_id == id);
    }

    fn expect_open_fail(&mut self, id: u32) -> String {
        let frame =
            self.wait_for(|f| f.frame_type == FrameType::OpenFail.value() && f.stream_id == id);
        String::from_utf8_lossy(&frame.payload).into_owned()
    }

    fn call(&mut self, method: &str, params: Option<Value>) -> Value {
        self.call_with_op(method, params, None)
    }

    fn call_with_op(&mut self, method: &str, params: Option<Value>, op: Option<&str>) -> Value {
        let id = self.alloc_id();
        self.send(Frame::new(FrameType::Open.value(), id, b"rpc".to_vec()));
        let mut line = RpcRequest::encode(f64::from(id), method, params.as_ref(), op);
        line.push('\n');
        self.send(Frame::new(FrameType::Data.value(), id, line.into_bytes()));
        self.send(Frame::control(FrameType::Fin.value(), id));
        let frame =
            self.wait_for(|f| f.frame_type == FrameType::Data.value() && f.stream_id == id);
        let payload = String::from_utf8_lossy(&frame.payload).into_owned();
        let response = json::parse(payload.trim()).expect("response json");
        // The oracle client destroys the stream after the exchange.
        self.send(Frame::control(FrameType::Reset.value(), id));
        response
    }

    fn hello(&mut self, nonce: Option<&str>, protocol_version: f64) -> Value {
        let mut fields = vec![("protocolVersion".to_string(), Value::Number(protocol_version))];
        if let Some(nonce) = nonce {
            fields.push(("nonce".to_string(), Value::Str(nonce.to_string())));
        }
        self.call("vm.hello", Some(Value::Obj(fields)))
    }

    fn expect_eof(&mut self) {
        let mut buf = [0u8; 1];
        match self.sock.read(&mut buf) {
            Ok(0) => {}
            Ok(n) => panic!("expected EOF, got {n} byte(s)"),
            Err(err) => panic!("expected EOF, got error: {err}"),
        }
    }

    /// Grant the server `amount` more bytes of send credit for `id`
    /// (server -> client direction). A real mux peer grants automatically
    /// as it drains; this raw client grants manually so tests can hold a
    /// stream at zero credit to exercise backpressure (H-13/H-14).
    fn grant_credit(&mut self, id: u32, amount: u32) {
        self.send(Frame::new(FrameType::Credit.value(), id, amount.to_be_bytes().to_vec()));
    }

    /// Drain whatever is immediately available without a quiet-socket
    /// timeout (sets the socket non-blocking for the drain; restores the
    /// blocking mode afterwards). Returns the decoded frames, empty when
    /// the server has nothing pending.
    fn try_frames(&mut self) -> Vec<Frame> {
        if !self.pending.is_empty() {
            return self.pending.drain(..).collect();
        }
        self.sock.set_nonblocking(true).expect("set nonblocking");
        let mut out = Vec::new();
        let mut buf = [0u8; 8192];
        loop {
            match self.sock.read(&mut buf) {
                Ok(0) => {
                    self.sock.set_nonblocking(false).expect("restore blocking");
                    panic!("server closed the connection while draining");
                }
                Ok(n) => {
                    let decoded = self.decoder.push(&buf[..n]).expect("frame decode");
                    out.extend(decoded);
                }
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    break;
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(err) => {
                    self.sock.set_nonblocking(false).expect("restore blocking");
                    panic!("client drain error: {err}");
                }
            }
        }
        self.sock.set_nonblocking(false).expect("restore blocking");
        out
    }
}

fn obj(fields: Vec<(&str, Value)>) -> Value {
    Value::Obj(fields.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

fn is_ok(response: &Value) -> bool {
    matches!(response.get("ok"), Some(Value::Bool(true)))
}

fn code(response: &Value) -> String {
    response.get("code").and_then(Value::as_str).unwrap_or_default().to_string()
}

fn error_text(response: &Value) -> String {
    response.get("error").and_then(Value::as_str).unwrap_or_default().to_string()
}

fn result(response: &Value) -> Value {
    response.get("result").cloned().unwrap_or(Value::Null)
}

#[test]
fn hello_success_and_method_roundtrip() {
    let (path, _rt, handle) = start_server(Some(NONCE), None);
    let mut client = TestClient::connect(&path);

    let hello = client.hello(Some(NONCE), 1.0);
    assert!(is_ok(&hello), "hello refused: {hello:?}");
    let hello_result = result(&hello);
    assert_eq!(hello_result.get("protocolVersion").and_then(Value::as_f64), Some(1.0));
    assert_eq!(
        hello_result.get("buildVersion").and_then(Value::as_str),
        Some("vb-rpc-io-test")
    );
    assert!(hello_result.get("pid").and_then(Value::as_f64).is_some());

    // Params round-trip through the injected registry.
    let get = client.call("vm.get", Some(obj(vec![("probe", Value::Number(7.0))])));
    assert!(is_ok(&get), "vm.get refused: {get:?}");
    let get_result = result(&get);
    assert_eq!(get_result.get("state").and_then(Value::as_str), Some("running"));
    assert_eq!(get_result.get("probe").and_then(Value::as_f64), Some(7.0));

    let start = client.call("vm.start", None);
    assert_eq!(result(&start).as_str(), Some("starting"));
    let stop = client.call("vm.stop", None);
    assert_eq!(result(&stop).as_str(), Some("stopping"));

    // A registered method that fails surfaces as method-error.
    let boom = client.call("vm.boom", None);
    assert!(!is_ok(&boom));
    assert_eq!(code(&boom), "method-error");
    assert_eq!(error_text(&boom), "boom");

    handle.shutdown(Duration::from_secs(5)).expect("clean shutdown");
}

#[test]
fn wrong_nonce_refused_and_gates_every_request() {
    let (path, _rt, handle) = start_server(Some(NONCE), None);
    let mut client = TestClient::connect(&path);

    // RPC-02: a wrong nonce learns nothing, not even the version.
    let bad = client.hello(Some("wrong-nonce"), 1.0);
    assert!(!is_ok(&bad));
    assert_eq!(code(&bad), "auth-required");

    // The nonce gates every request, `stop` included (RPC-04).
    let get = client.call("vm.get", None);
    assert_eq!(code(&get), "auth-required");
    let stop = client.call("vm.stop", None);
    assert_eq!(code(&stop), "auth-required");

    // A failed auth must not poison a later valid one.
    let hello = client.hello(Some(NONCE), 1.0);
    assert!(is_ok(&hello), "retry hello refused: {hello:?}");
    let get = client.call("vm.get", None);
    assert!(is_ok(&get));

    handle.shutdown(Duration::from_secs(5)).expect("clean shutdown");
}

#[test]
fn protocol_mismatch_keeps_stop_alive() {
    let (path, _rt, handle) = start_server(Some(NONCE), Some(echo_handler()));
    let mut client = TestClient::connect(&path);

    let mismatch = client.hello(Some(NONCE), 999.0);
    assert!(!is_ok(&mismatch));
    assert_eq!(code(&mismatch), "protocol-mismatch");
    // RPC-06: the message names the worker pid for the manual fallback.
    assert!(error_text(&mismatch).contains("pid "), "mismatch text: {mismatch:?}");

    // The escape hatch: `vm.stop` stays served post-mismatch.
    let stop = client.call("vm.stop", None);
    assert!(is_ok(&stop), "stop refused post-mismatch: {stop:?}");
    assert_eq!(result(&stop).as_str(), Some("stopping"));

    // Everything else stays refused with the mismatch guidance.
    let get = client.call("vm.get", None);
    assert_eq!(code(&get), "protocol-mismatch");

    // Stream targets are gated the same way (OPEN_FAIL, not a live console).
    let id = client.open_target("attach");
    let reason = client.expect_open_fail(id);
    assert!(reason.contains("protocol mismatch"), "open fail: {reason}");

    handle.shutdown(Duration::from_secs(5)).expect("clean shutdown");
}

#[test]
fn handshake_required_and_malformed_requests() {
    // Nonce-less server (POSIX 0600-socket mode): handshake gating is bare.
    let (path, _rt, handle) = start_server(None, None);
    let mut client = TestClient::connect(&path);

    let get = client.call("vm.get", None);
    assert_eq!(code(&get), "handshake-required");

    // Malformed line: id -1 / bad-request, before any state change.
    let id = client.alloc_id();
    client.send(Frame::new(FrameType::Open.value(), id, b"rpc".to_vec()));
    client.send(Frame::new(FrameType::Data.value(), id, b"not json\n".to_vec()));
    client.send(Frame::control(FrameType::Fin.value(), id));
    let frame =
        client.wait_for(|f| f.frame_type == FrameType::Data.value() && f.stream_id == id);
    let response =
        json::parse(String::from_utf8_lossy(&frame.payload).trim()).expect("response json");
    assert_eq!(response.get("id").and_then(Value::as_f64), Some(-1.0));
    assert_eq!(code(&response), "bad-request");
    assert_eq!(error_text(&response), "malformed rpc request");

    // After the handshake, unknown methods get the frozen refusal.
    let hello = client.hello(None, 1.0);
    assert!(is_ok(&hello));
    let unknown = client.call("vm.nope", None);
    assert_eq!(code(&unknown), "unknown-method");
    assert_eq!(error_text(&unknown), "unknown method 'vm.nope'");

    handle.shutdown(Duration::from_secs(5)).expect("clean shutdown");
}

#[test]
fn stream_bridge_bridges_both_directions() {
    let (path, _rt, handle) = start_server(Some(NONCE), Some(echo_handler()));
    let mut client = TestClient::connect(&path);
    assert!(is_ok(&client.hello(Some(NONCE), 1.0)));

    for target in ["attach", "fwd:2222"] {
        let id = client.open_target(target);
        client.expect_open_ok(id);
        client.send(Frame::new(FrameType::Data.value(), id, b"ping-bytes".to_vec()));
        let echoed =
            client.wait_for(|f| f.frame_type == FrameType::Data.value() && f.stream_id == id);
        assert_eq!(echoed.payload, b"ping-bytes".to_vec(), "echo for {target}");
        // Peer half-close: the echo bridge answers with a FIN of its own.
        client.send(Frame::control(FrameType::Fin.value(), id));
        client.wait_for(|f| f.frame_type == FrameType::Fin.value() && f.stream_id == id);
    }

    handle.shutdown(Duration::from_secs(5)).expect("clean shutdown");
}

#[test]
fn split_halves_pump_both_directions() {
    // The attach/fwd bridge pattern: read and write halves driven
    // independently (here trivially sequential, but disjoint-borrow clean).
    let handler: StreamHandlerFn = Arc::new(|_target: String, stream: StreamHandle| {
        Box::pin(async move {
            let (mut rd, wr) = stream.split();
            while let Some(chunk) = rd.read().await {
                if wr.write_all(&chunk).await.is_err() {
                    break;
                }
            }
            let _ = wr.half_close().await;
        })
    });
    let (path, _rt, handle) = start_server(Some(NONCE), Some(handler));
    let mut client = TestClient::connect(&path);
    assert!(is_ok(&client.hello(Some(NONCE), 1.0)));
    let id = client.open_target("fwd:9");
    client.expect_open_ok(id);
    client.send(Frame::new(FrameType::Data.value(), id, b"split-echo".to_vec()));
    let echoed =
        client.wait_for(|f| f.frame_type == FrameType::Data.value() && f.stream_id == id);
    assert_eq!(echoed.payload, b"split-echo".to_vec());
    handle.shutdown(Duration::from_secs(5)).expect("clean shutdown");
}

#[test]
fn stream_refused_before_handshake() {
    let (path, _rt, handle) = start_server(Some(NONCE), Some(echo_handler()));
    let mut client = TestClient::connect(&path);

    let id = client.open_target("attach");
    let reason = client.expect_open_fail(id);
    assert_eq!(reason, "handshake required: call vm.hello first");

    // And after a successful handshake the same target opens fine.
    assert!(is_ok(&client.hello(Some(NONCE), 1.0)));
    let id = client.open_target("attach");
    client.expect_open_ok(id);

    handle.shutdown(Duration::from_secs(5)).expect("clean shutdown");
}

#[test]
fn stream_gate_refuses_with_caller_message() {    // The caller's pre-accept gate (oracle `onStream` throw): a busy
    // single-attach refuses OPEN with the exact message; other targets
    // still open.
    let (path, listener, runtime) = bind_listener();
    let config = ServerConfig::new(PROTOCOL_VERSION, "vb-rpc-io-test", std::process::id() as i64)
        .with_auth_nonce(NONCE);
    let gate: crate::StreamGateFn = Arc::new(|target| {
        (target == "attach").then(|| "already attached (single-attach v1)".to_owned())
    });
    let opts = ControlServerOptions {
        on_stream: Some(echo_handler()),
        stream_gate: Some(gate),
        tick_interval: NO_TICK,
        ..ControlServerOptions::new(config, Arc::new(FakeMethods))
    };
    let handle = ControlServer::spawn(listener, opts).expect("spawn control server");

    let mut client = TestClient::connect(&path);
    assert!(is_ok(&client.hello(Some(NONCE), 1.0)));
    let id = client.open_target("attach");
    assert_eq!(client.expect_open_fail(id), "already attached (single-attach v1)");
    let id = client.open_target("fwd:2222");
    client.expect_open_ok(id);

    handle.shutdown(Duration::from_secs(5)).expect("clean shutdown");
    let _ = runtime;
}

#[test]
fn concurrent_connections_are_isolated() {
    let (path, _rt, handle) = start_server(Some(NONCE), Some(echo_handler()));
    let mut healthy = TestClient::connect(&path);
    assert!(is_ok(&healthy.hello(Some(NONCE), 1.0)));

    // A mismatched session on another connection must not disturb it.
    let mut broken = TestClient::connect(&path);
    assert_eq!(code(&broken.hello(Some(NONCE), 42.0)), "protocol-mismatch");
    assert_eq!(code(&broken.call("vm.get", None)), "protocol-mismatch");

    let get = healthy.call("vm.get", None);
    assert!(is_ok(&get), "healthy client disturbed: {get:?}");

    // A protocol-broken third connection (oversize frame header) dies
    // alone; the healthy connection keeps serving.
    let mut garbage = TestClient::connect(&path);
    garbage.send_raw(&[0xFF; 24]);
    garbage.expect_eof();

    let get = healthy.call("vm.get", None);
    assert!(is_ok(&get), "healthy client died with the broken one: {get:?}");
    let echoed_id = healthy.open_target("fwd:8080");
    healthy.expect_open_ok(echoed_id);
    healthy.send(Frame::new(FrameType::Data.value(), echoed_id, b"x".to_vec()));
    let echoed =
        healthy.wait_for(|f| f.frame_type == FrameType::Data.value() && f.stream_id == echoed_id);
    assert_eq!(echoed.payload, b"x".to_vec());

    handle.shutdown(Duration::from_secs(5)).expect("clean shutdown");
}

#[test]
fn shutdown_stops_accepting_and_drains() {
    let (path, _rt, handle) = start_server(Some(NONCE), Some(echo_handler()));
    let mut client = TestClient::connect(&path);
    assert!(is_ok(&client.hello(Some(NONCE), 1.0)));
    // A live bridge must be drained (handler sees EOF, half-closes) too.
    let stream_id = client.open_target("attach");
    client.expect_open_ok(stream_id);

    let started = Instant::now();
    handle.shutdown(Duration::from_secs(5)).expect("graceful shutdown");
    assert!(started.elapsed() < Duration::from_secs(4), "drain took too long");

    // The live connection was flushed and closed (client sees EOF)...
    client.expect_eof();
    // ...and the listener is gone (tokio unlinks the socket on drop).
    assert!(StdUnixStream::connect(&path).is_err(), "accept loop still running");
}

#[test]
fn on_request_trail_records_method_and_op() {
    type Trail = Arc<Mutex<Vec<(String, Option<String>)>>>;
    let trail: Trail = Arc::new(Mutex::new(Vec::new()));
    let (path, listener, _rt) = bind_listener();
    let config = ServerConfig::new(PROTOCOL_VERSION, "vb-rpc-io-test", std::process::id() as i64)
        .with_auth_nonce(NONCE);
    let hook: OnRequestFn = {
        let trail = Arc::clone(&trail);
        Arc::new(move |method: &str, op: Option<&str>| {
            trail.lock().unwrap().push((method.to_string(), op.map(str::to_string)));
        })
    };
    let opts = ControlServerOptions {
        on_request: Some(hook),
        tick_interval: NO_TICK,
        ..ControlServerOptions::new(config, Arc::new(FakeMethods))
    };
    let handle = ControlServer::spawn(listener, opts).expect("spawn");

    let mut client = TestClient::connect(&path);
    assert!(is_ok(&client.hello(Some(NONCE), 1.0)));
    assert!(is_ok(&client.call_with_op("vm.get", None, Some("op-42"))));

    let entries = trail.lock().unwrap();
    assert!(entries.contains(&("vm.hello".to_string(), None)), "trail: {entries:?}");
    assert!(
        entries.contains(&("vm.get".to_string(), Some("op-42".to_string()))),
        "trail: {entries:?}"
    );
    drop(entries);

    handle.shutdown(Duration::from_secs(5)).expect("clean shutdown");
}

#[test]
fn rpc_single_batch_open_data_fin_yields_full_response() {
    // C-06 regression: OPEN + request line + FIN arrive in ONE transport
    // batch (a burst read by the connection). The request must be fully
    // decoded and answered; an early stream release would drop the line.
    let (path, _rt, handle) = start_server(Some(NONCE), None);
    let mut client = TestClient::connect(&path);
    assert!(is_ok(&client.hello(Some(NONCE), 1.0)));

    let id = client.alloc_id();
    let mut line = RpcRequest::encode(
        f64::from(id),
        "vm.get",
        Some(&obj(vec![("probe", Value::Number(9.0))])),
        None,
    );
    line.push('\n');
    let mut one_batch = Vec::new();
    one_batch.extend_from_slice(&Frame::new(FrameType::Open.value(), id, b"rpc".to_vec()).to_bytes());
    one_batch.extend_from_slice(&Frame::new(FrameType::Data.value(), id, line.into_bytes()).to_bytes());
    one_batch.extend_from_slice(&Frame::control(FrameType::Fin.value(), id).to_bytes());
    client.send_raw(&one_batch);

    let frame =
        client.wait_for(|f| f.frame_type == FrameType::Data.value() && f.stream_id == id);
    let response = json::parse(String::from_utf8_lossy(&frame.payload).trim()).expect("response json");
    assert!(is_ok(&response), "single-batch rpc refused: {response:?}");
    assert_eq!(
        result(&response).get("probe").and_then(Value::as_f64),
        Some(9.0),
        "response: {response:?}"
    );
    client.send(Frame::control(FrameType::Reset.value(), id));

    handle.shutdown(Duration::from_secs(5)).expect("clean shutdown");
}

#[test]
fn bridge_one_batch_data_fin_echoes_every_byte() {
    // C-06 regression at the bridge level: DATA + FIN in one read batch.
    // The echo handler must see every byte before EOF, and every echoed
    // byte must arrive before the answering FIN (no truncation from an
    // early stream release).
    let (path, _rt, handle) = start_server(Some(NONCE), Some(echo_handler()));
    let mut client = TestClient::connect(&path);
    assert!(is_ok(&client.hello(Some(NONCE), 1.0)));

    let id = client.open_target("attach");
    client.expect_open_ok(id);
    let payload = b"c-06 single-batch payload: every one of these bytes must survive the echo"
        .to_vec();
    let mut one_batch = Vec::new();
    one_batch.extend_from_slice(&Frame::new(FrameType::Data.value(), id, payload.clone()).to_bytes());
    one_batch.extend_from_slice(&Frame::control(FrameType::Fin.value(), id).to_bytes());
    client.send_raw(&one_batch);

    let mut echoed = Vec::new();
    loop {
        let frame = client.wait_for(|f| f.stream_id == id);
        match frame.frame_type {
            FT_DATA => echoed.extend_from_slice(&frame.payload),
            FT_FIN => break,
            FT_CREDIT => {} // server-side drain grant, not data
            other => panic!("unexpected frame type {other} on bridge stream"),
        }
    }
    assert_eq!(echoed, payload, "echo truncated or reordered");

    handle.shutdown(Duration::from_secs(5)).expect("clean shutdown");
}

#[test]
fn sustained_transfer_beyond_mux_window_completes() {
    // H-13 regression: a single write_all larger than the 256 KiB mux send
    // window must survive temporary credit exhaustion. The pump queues the
    // overflow and emits it as CREDIT grants arrive, instead of failing
    // the write (which used to kill `vb __sshbridge`/`vb attach` streams).
    const PAYLOAD: usize = 700 * 1024;
    let handler: StreamHandlerFn = Arc::new(|_target: String, stream: StreamHandle| {
        Box::pin(async move {
            let payload = vec![0xA5u8; PAYLOAD];
            let (rd, wr) = stream.split();
            let _ = rd;
            if wr.write_all(&payload).await.is_err() {
                return;
            }
            let _ = wr.half_close().await;
        })
    });
    let (path, _rt, handle) = start_server(Some(NONCE), Some(handler));
    let mut client = TestClient::connect(&path);
    assert!(is_ok(&client.hello(Some(NONCE), 1.0)));

    let id = client.open_target("attach");
    client.expect_open_ok(id);

    let mut received = 0usize;
    let mut corruption = false;
    loop {
        let frame = client.wait_for(|f| f.stream_id == id);
        match frame.frame_type {
            FT_DATA => {
                if frame.payload.iter().any(|b| *b != 0xA5) {
                    corruption = true;
                }
                received += frame.payload.len();
                // Mirror the consumed bytes so the parked overflow keeps
                // flowing (the real peer grants as it drains its mux).
                client.grant_credit(id, u32::try_from(frame.payload.len()).expect("frame fits u32"));
            }
            FT_FIN => break,
            FT_CREDIT => {} // server-side drain grant, not data
            other => panic!("unexpected frame type {other} on bridge stream"),
        }
    }
    assert_eq!(received, PAYLOAD, "payload truncated by credit exhaustion");
    assert!(!corruption, "payload corrupted across chunk boundaries");
    client.send(Frame::control(FrameType::Reset.value(), id));

    handle.shutdown(Duration::from_secs(5)).expect("clean shutdown");
}

#[test]
fn stalled_bridge_does_not_wedge_the_control_plane() {
    // H-14 AB-BA deadlock regression: the bridge handler parks on a large
    // write_all (the client grants no send credit) while the client floods
    // the pump's bridge data queue full. The pump must skip the full queue
    // instead of blocking in tx.send().await, so sibling `rpc` calls on
    // the same connection keep getting answers; afterwards, resuming
    // credit delivers the whole parked payload.
    const PAYLOAD: usize = 600 * 1024;
    const CHUNK: usize = 64 * 1024;
    // 1 chunk is consumed by the handler's first read; 32 saturate the
    // pump's 32-slot bridge data queue, so chunk 34 would park the base
    // pump inside tx.send().await (<= 64 KiB left in the mux recv buffer,
    // far under the 512 KiB hard cap, so no H-21 reset interferes).
    const FEED_CHUNKS: usize = 34;
    let handler: StreamHandlerFn = Arc::new(|_target: String, stream: StreamHandle| {
        Box::pin(async move {
            let (mut rd, wr) = stream.split();
            if rd.read().await.is_none() {
                return;
            }
            let payload = vec![0xC3u8; PAYLOAD];
            if wr.write_all(&payload).await.is_err() {
                return;
            }
            while rd.read().await.is_some() {}
            let _ = wr.half_close().await;
        })
    });
    let (path, _rt, handle) = start_server(Some(NONCE), Some(handler));
    let mut client = TestClient::connect(&path);
    assert!(is_ok(&client.hello(Some(NONCE), 1.0)));

    let id = client.open_target("attach");
    client.expect_open_ok(id);

    // Flood the bridge's data queue (34 chunks), delivering no credit. The
    // flood runs on a side thread (owning a cloned handle of the same
    // socket) while this thread drains continuously: the parked write's
    // initial-window DATA and the drain CREDITs must keep flowing, or raw
    // TCP flow control wedges the socket pair — which is not the bug under
    // test. The handler's parked write_all emits only the initial 256 KiB
    // window before it stalls on credit.
    let feed_bytes: Vec<u8> = (0..FEED_CHUNKS)
        .flat_map(|_| Frame::new(FrameType::Data.value(), id, vec![0x5Au8; CHUNK]).to_bytes())
        .collect();
    let feed_sock = client.sock.try_clone().expect("clone flood socket");
    let feed_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let feed_flag = Arc::clone(&feed_done);
    let feeder = std::thread::Builder::new()
        .name("h14-flood".to_owned())
        .spawn(move || {
            // The main thread toggles O_NONBLOCK on the shared file
            // description while draining (try_frames). A blocking write_all
            // can then fail with EAGAIN mid-frame, which would set the done
            // flag early and abort the flood — the flaky failure mode this
            // harness used to reproduce. Retry hardened, offset-tracking
            // writes instead: every byte arrives or the flag never fires.
            let mut sock = feed_sock;
            let mut written = 0usize;
            while written < feed_bytes.len() {
                match sock.write(&feed_bytes[written..]) {
                    Ok(0) => break,
                    Ok(n) => written += n,
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => continue,
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            feed_flag.store(true, Ordering::SeqCst);
        })
        .expect("spawn flood thread");
    let mut payload_so_far = Vec::new();
    loop {
        for frame in client.try_frames() {
            if frame.stream_id != id {
                continue;
            }
            match frame.frame_type {
                FT_DATA => payload_so_far.extend_from_slice(&frame.payload),
                FT_CREDIT | FT_FIN => {}
                other => panic!("unexpected frame type {other} while flooding"),
            }
        }
        if feed_done.load(Ordering::SeqCst) {
            break;
        }
    }
    feeder.join().expect("join flood thread");
    // The parked write can only have emitted its initial window: no credit
    // was granted during the flood (the real assertion is the full-payload
    // check after credit resumes). Frames still in flight are collected by
    // the next phases (TestClient buffers decoded frames, never drops).
    assert!(
        payload_so_far.len() <= 256 * 1024,
        "more than the initial send window arrived before any credit"
    );

    // The control plane must stay live while the bridge is parked: a
    // vm.get on the SAME connection answers promptly (at base the pump is
    // blocked in tx.send() and this read times out).
    let rpc_id = client.alloc_id();
    client.send(Frame::new(FrameType::Open.value(), rpc_id, b"rpc".to_vec()));
    let mut line = RpcRequest::encode(f64::from(rpc_id), "vm.get", None, None);
    line.push('\n');
    client.send(Frame::new(FrameType::Data.value(), rpc_id, line.into_bytes()));
    client.send(Frame::control(FrameType::Fin.value(), rpc_id));
    let get_frame =
        client.wait_for(|f| f.frame_type == FrameType::Data.value() && f.stream_id == rpc_id);
    let response = json::parse(String::from_utf8_lossy(&get_frame.payload).trim()).expect("response json");
    assert!(is_ok(&response), "control plane wedged by stalled bridge: {response:?}");

    // Resume: grant the outstanding remainder and let the parked write
    // finish (the client half-closes once the payload is complete so the
    // handler sees EOF and answers with its FIN).
    let mut expected: Vec<u8> = payload_so_far;
    client.grant_credit(id, u32::try_from(PAYLOAD - expected.len()).expect("remainder fits u32"));
    let mut client_fin_sent = false;
    loop {
        let frame = client.wait_for(|f| f.stream_id == id);
        match frame.frame_type {
            FT_DATA => {
                expected.extend_from_slice(&frame.payload);
                client.grant_credit(id, u32::try_from(frame.payload.len()).expect("frame fits u32"));
                if expected.len() == PAYLOAD && !client_fin_sent {
                    client.send(Frame::control(FrameType::Fin.value(), id));
                    client_fin_sent = true;
                }
            }
            FT_CREDIT => {} // server-side drain grant, not data
            FT_FIN => break,
            other => panic!("unexpected frame type {other} on bridge stream"),
        }
    }
    assert_eq!(expected.len(), PAYLOAD, "parked write never completed");
    assert!(expected.iter().all(|b| *b == 0xC3), "payload corrupted");

    handle.shutdown(Duration::from_secs(5)).expect("clean shutdown");
}

#[test]
fn stalled_bridge_read_resumes_within_50ms_after_queue_drains() {
    // R2-H06 regression: when the pump's bridge data queue is full, the
    // overflow stays in the mux receive buffer and the pump parks. A
    // stream read that frees a queue slot must wake the pump so the
    // stranded bytes resume flowing in milliseconds — NOT on the next
    // liveness tick (60 s here; the reviewed bug stalled reads at the
    // default 5 s tick).
    const CHUNK: usize = 64 * 1024;
    const FEED_CHUNKS: usize = 34; // 32 fill the bridge queue; >= 1 strands
                                   // in the mux receive buffer (H-14 math)
    const SLOW_TICK: Duration = Duration::from_secs(60);

    let (go_tx, go_rx) = tokio::sync::oneshot::channel::<()>();
    let (result_tx, result_rx) = tokio::sync::oneshot::channel::<(u64, usize, bool)>();
    // The handler closure is `Fn` (StreamHandlerFn), so the oneshot halves
    // ride in Mutex<Option<…>> and are taken on the handler's first run.
    let go = Arc::new(std::sync::Mutex::new(Some(go_rx)));
    let result = Arc::new(std::sync::Mutex::new(Some(result_tx)));
    let handler: StreamHandlerFn = Arc::new(move |_target: String, stream: StreamHandle| {
        let go_rx = go.lock().unwrap().take().expect("handler ran twice");
        let result_tx = result.lock().unwrap().take().expect("handler ran twice");
        Box::pin(async move {
            let (mut rd, wr) = stream.split();
            let _ = wr;
            // The test gates the burst: the flood is fully fed and the pump
            // is parked with the queue full and the overflow stranded.
            let _ = go_rx.await;
            let t0 = std::time::Instant::now();
            let mut seen = 0usize;
            let mut all_pattern = true;
            while seen < FEED_CHUNKS {
                match rd.read().await {
                    Some(chunk) => {
                        all_pattern &= chunk.iter().all(|b| *b == 0x5A);
                        seen += 1;
                    }
                    // EOF before every chunk arrived: the pump never
                    // drained the stranded bytes (the stall under test).
                    None => break,
                }
            }
            let ms = u64::try_from(t0.elapsed().as_millis()).unwrap_or(u64::MAX);
            let _ = result_tx.send((ms, seen, all_pattern));
            // Clean end: drain to EOF and half-close.
            while rd.read().await.is_some() {}
            let _ = wr.half_close().await;
        })
    });
    let (path, listener, rt) = bind_listener();
    let config = ServerConfig::new(PROTOCOL_VERSION, "vb-rpc-io-test", std::process::id() as i64)
        .with_auth_nonce(NONCE);
    let opts = ControlServerOptions {
        on_stream: Some(handler),
        tick_interval: SLOW_TICK,
        ..ControlServerOptions::new(config, Arc::new(FakeMethods))
    };
    let handle = ControlServer::spawn(listener, opts).expect("spawn control server");

    let mut client = TestClient::connect(&path);
    assert!(is_ok(&client.hello(Some(NONCE), 1.0)));
    let id = client.open_target("attach");
    client.expect_open_ok(id);

    // Flood 34 x 64 KiB chunks, no send credit needed (the client is the
    // sender). Same shape as H-14: a side-thread feeder while this thread
    // drains the server's CREDIT frames, so TCP flow control never wedges
    // the socket pair mid-flood.
    let feed_bytes: Vec<u8> = (0..FEED_CHUNKS)
        .flat_map(|_| Frame::new(FrameType::Data.value(), id, vec![0x5Au8; CHUNK]).to_bytes())
        .collect();
    let feed_sock = client.sock.try_clone().expect("clone flood socket");
    let feed_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let feed_flag = Arc::clone(&feed_done);
    let feeder = std::thread::Builder::new()
        .name("h06-flood".to_owned())
        .spawn(move || {
            let mut sock = feed_sock;
            let mut written = 0usize;
            while written < feed_bytes.len() {
                match sock.write(&feed_bytes[written..]) {
                    Ok(0) => break,
                    Ok(n) => written += n,
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => continue,
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            feed_flag.store(true, Ordering::SeqCst);
        })
        .expect("spawn flood thread");
    while !feed_done.load(Ordering::SeqCst) {
        for frame in client.try_frames() {
            if frame.stream_id == id {
                match frame.frame_type {
                    FT_CREDIT => {} // server-side drain grants
                    other => panic!("unexpected frame type {other} while flooding"),
                }
            }
        }
    }
    feeder.join().expect("join flood thread");
    // Let the pump feed the last batch and park with the queue full; the
    // overflow remains stranded in the mux receive buffer (the stall).
    std::thread::sleep(Duration::from_millis(100));
    go_tx.send(()).expect("handler gone before go");

    let (ms, seen, all_pattern) = rt
        .block_on(async {
            tokio::time::timeout(Duration::from_secs(5), result_rx)
                .await
                .expect("handler never reported: stalled bridge read")
                .expect("handler dropped the result channel")
        });
    assert!(
        ms < 50,
        "stalled bridge read recovered only after {ms} ms (tick is {SLOW_TICK:?})"
    );
    assert_eq!(seen, FEED_CHUNKS, "stranded chunks never arrived");
    assert!(all_pattern, "chunk content corrupted");

    // Clean up: FIN lets the handler drain to EOF and answer its FIN.
    client.send(Frame::control(FrameType::Fin.value(), id));
    loop {
        let frame = client.wait_for(|f| f.stream_id == id);
        match frame.frame_type {
            FT_FIN => break,
            FT_CREDIT | FT_DATA => {}
            other => panic!("unexpected frame type {other} on cleanup"),
        }
    }
    client.send(Frame::control(FrameType::Reset.value(), id));
    handle.shutdown(Duration::from_secs(5)).expect("clean shutdown");
}

#[test]
fn stream_done_fires_once_per_stream_and_on_connection_death() {
    // H-22 regression: the reservation-rollback trail must fire exactly
    // once per bridged stream — on clean StreamDone for streams that end
    // while the connection lives, and at connection teardown for streams
    // the connection dies with (the vb-workerd single-attach leak).
    let done: Arc<Mutex<Vec<(u32, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let trail = Arc::clone(&done);
    let (path, listener, _rt) = bind_listener();
    let config = ServerConfig::new(PROTOCOL_VERSION, "vb-rpc-io-test", std::process::id() as i64)
        .with_auth_nonce(NONCE);
    let hook: StreamDoneFn = Arc::new(move |id: u32, target: &str| {
        trail.lock().unwrap().push((id, target.to_string()));
    });
    let opts = ControlServerOptions {
        on_stream: Some(echo_handler()),
        stream_done: Some(hook),
        tick_interval: NO_TICK,
        ..ControlServerOptions::new(config, Arc::new(FakeMethods))
    };
    let handle = ControlServer::spawn(listener, opts).expect("spawn control server");

    let mut client = TestClient::connect(&path);
    assert!(is_ok(&client.hello(Some(NONCE), 1.0)));

    // Clean exchange: the echo answers FIN, the stream is released, and
    // stream_done fires on the StreamDone event (not on teardown).
    let clean_id = client.open_target("attach");
    client.expect_open_ok(clean_id);
    client.send(Frame::new(FrameType::Data.value(), clean_id, b"bye".to_vec()));
    client.send(Frame::control(FrameType::Fin.value(), clean_id));
    client.wait_for(|f| f.frame_type == FrameType::Fin.value() && f.stream_id == clean_id);

    // Dangling bridge: the connection dies with it still registered.
    let dangling_id = client.open_target("fwd:2222");
    client.expect_open_ok(dangling_id);

    handle.shutdown(Duration::from_secs(5)).expect("clean shutdown");
    client.expect_eof(); // teardown callbacks ran before the writer closed

    let trail_guard = done.lock().unwrap();
    assert_eq!(trail_guard.len(), 2, "trail fired more than once per stream: {trail_guard:?}");
    let mut targets: Vec<&str> = trail_guard.iter().map(|(_, t)| t.as_str()).collect();
    targets.sort_unstable();
    // The rpc streams (vm.hello etc.) never enter the trail.
    assert_eq!(targets, ["attach", "fwd:2222"], "trail: {trail_guard:?}");
}

#[test]
fn peer_restart_drains_bridges_and_rpc_streams() {
    // R2-M07: a client re-HELLO (guest daemon restart) resets the channel
    // registry wholesale — NO StreamDone events follow, so the pump must
    // drain its own bookkeeping: every bridge handler's read reports EOF
    // (data sender dropped), the stream_done trail fires once per bridged
    // stream (H-22), and the partial-line `rpc` slots vanish. Pre-fix the
    // stale bridge hung forever (its handler never saw EOF) and the rpc
    // slot leaked.
    let done: Arc<Mutex<Vec<(u32, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let trail = Arc::clone(&done);
    let (path, listener, _rt) = bind_listener();
    let config = ServerConfig::new(PROTOCOL_VERSION, "vb-rpc-io-test", std::process::id() as i64)
        .with_auth_nonce(NONCE);
    let hook: StreamDoneFn = Arc::new(move |id: u32, target: &str| {
        trail.lock().unwrap().push((id, target.to_string()));
    });
    // A handler that reports the moment its read side ends (the R2-M07
    // drain must drop the data sender so this resolves promptly).
    let (eof_tx, eof_rx) = std::sync::mpsc::channel();
    let handler: StreamHandlerFn = Arc::new(move |_target: String, mut stream: StreamHandle| {
        let eof_tx = eof_tx.clone();
        Box::pin(async move {
            while stream.read().await.is_some() {}
            let _ = eof_tx.send(());
        })
    });
    let opts = ControlServerOptions {
        on_stream: Some(handler),
        stream_done: Some(hook),
        tick_interval: NO_TICK,
        ..ControlServerOptions::new(config, Arc::new(FakeMethods))
    };
    let handle = ControlServer::spawn(listener, opts).expect("spawn control server");

    let mut client = TestClient::connect(&path);
    assert!(is_ok(&client.hello(Some(NONCE), 1.0)));

    // One live bridged stream…
    let attach_id = client.open_target("attach");
    client.expect_open_ok(attach_id);
    // …and one `rpc` stream awaiting its request line (partial-line slot).
    let rpc_id = client.alloc_id();
    client.send(Frame::new(FrameType::Open.value(), rpc_id, b"rpc".to_vec()));

    // The guest daemon restarts: a second HELLO arrives on the connection.
    client.send(Frame::new(FrameType::Hello.value(), 0, b"1".to_vec()));

    // The bridge handler must see EOF — pre-fix it hung forever.
    eof_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("bridge handler must see EOF on peer restart — pre-fix it hung");
    // The trail fired exactly once, for the bridged stream only.
    let trail_guard = done.lock().unwrap();
    assert_eq!(trail_guard.len(), 1, "trail: {trail_guard:?}");
    assert_eq!(trail_guard[0], (attach_id, "attach".to_string()));
    drop(trail_guard);

    // The restarted connection still serves fresh rpc streams (the old
    // partial-line slot was released).
    let get = client.call("vm.get", None);
    assert!(is_ok(&get), "post-restart session must still serve: {get:?}");

    handle.shutdown(Duration::from_secs(5)).expect("clean shutdown");
}

#[test]
fn timed_out_write_does_not_brick_the_stream() {
    // R2-M07: a handler write that exceeds the mux window parks its
    // reply in `bridge.pending_reply` until credit admits the remainder.
    // When the writer gives up on `cmd_timeout`, the parked entry is
    // stale (its oneshot receiver is gone). The pre-fix code left it in
    // place, so every later write hit the parked-slot refusal `Ok(0)`
    // (→ Closed) even though the stream was alive. The fix replaces the
    // stale entry; the second write must time out on credit, not fail
    // closed.
    let (path, listener, _rt) = bind_listener();
    let config = ServerConfig::new(PROTOCOL_VERSION, "vb-rpc-io-test", std::process::id() as i64)
        .with_auth_nonce(NONCE);
    let (res_tx, res_rx) = std::sync::mpsc::channel();
    let handler: StreamHandlerFn = Arc::new(move |_target: String, stream: StreamHandle| {
        let res_tx = res_tx.clone();
        Box::pin(async move {
            let first = stream.write(&[0u8; 300 * 1024]).await;
            let second = stream.write(&[0u8; 64 * 1024]).await;
            let _ = res_tx.send(format!("{first:?} / {second:?}"));
        })
    });
    let opts = ControlServerOptions {
        on_stream: Some(handler),
        tick_interval: NO_TICK,
        cmd_timeout: Duration::from_millis(100),
        ..ControlServerOptions::new(config, Arc::new(FakeMethods))
    };
    let handle = ControlServer::spawn(listener, opts).expect("spawn control server");

    let mut client = TestClient::connect(&path);
    assert!(is_ok(&client.hello(Some(NONCE), 1.0)));
    let id = client.open_target("attach");
    client.expect_open_ok(id);
    // The client grants no credit: the 256 KiB mux window is admitted and
    // the write parks forever behind it.

    let report = res_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("handler never reported");
    assert!(
        report.contains("Timeout") && !report.contains("Ok(0)"),
        "the second write must time out on credit, not answer the stale \
         parked-slot refusal: {report}"
    );

    handle.shutdown(Duration::from_secs(5)).expect("clean shutdown");
}
