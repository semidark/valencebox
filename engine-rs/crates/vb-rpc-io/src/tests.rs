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

use std::io::{Read, Write};
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use vb_mux::{Frame, FrameDecoder, FrameType};
use vb_rpc::json::{self, Value};
use vb_rpc::{RpcRequest, RpcSession, ServerConfig, PROTOCOL_VERSION};

use crate::connection::{OnRequestFn, StreamHandlerFn};
use crate::methods::MethodRegistry;
use crate::stream::StreamHandle;
use crate::{ControlServer, ControlServerHandle, ControlServerOptions};

const NONCE: &str = "test-nonce-0123456789abcdef";
const CALL_TIMEOUT: Duration = Duration::from_secs(5);
/// Effectively disables liveness pings for the (fast) test connections.
const NO_TICK: Duration = Duration::from_secs(3600);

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
}

impl TestClient {
    fn connect(path: &Path) -> TestClient {
        let sock = StdUnixStream::connect(path).expect("client connect");
        sock.set_read_timeout(Some(CALL_TIMEOUT)).expect("read timeout");
        let mut client = TestClient { sock, decoder: FrameDecoder::new(), next_id: 2 };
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

    fn next_frames(&mut self) -> Vec<Frame> {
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
            for frame in self.next_frames() {
                if pred(&frame) {
                    return frame;
                }
            }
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
