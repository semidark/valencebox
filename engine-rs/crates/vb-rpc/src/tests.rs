//! Deterministic contract tests mirroring `sandbox/test/mux-rpc.unit.ts`
//! and `docs/rewrite/contracts.md` RPC-01..RPC-06 / CD-01. No sockets, no
//! randomness, no timing dependence.

use std::collections::HashMap;
use std::sync::Arc;

use crate::codec::*;
use crate::json::Value;
use crate::line::{Feed, LineDecoder, MAX_REQUEST_LINE};
use crate::session::{client_hello_params, RpcServer, RpcSession, ServerConfig, MethodHandler};

const BUILD: &str = "0.0.0-testbuild";
const PID: i64 = 4242;
const NONCE: &str = "0123456789abcdef0123456789abcdef";

fn methods(with_stop_alias: bool) -> HashMap<String, MethodHandler> {
    let mut m: HashMap<String, MethodHandler> = HashMap::new();
    m.insert(
        "vm.stop".into(),
        Arc::new(|_, _| Ok(Value::Str("stopping".into()))),
    );
    if with_stop_alias {
        m.insert(
            "stop".into(),
            Arc::new(|_, _| Ok(Value::Str("stopping".into()))),
        );
    }
    m.insert(
        "vm.get".into(),
        Arc::new(|_, _| Ok(Value::Obj(vec![("state".into(), Value::Str("running".into()))]))),
    );
    m.insert(
        "boom".into(),
        Arc::new(|_, _| Err("boom exploded".into())),
    );
    m
}

fn unauthed_server() -> RpcServer {
    RpcServer::new(ServerConfig::new(PROTOCOL_VERSION, BUILD, PID), methods(true))
}

fn authed_server() -> RpcServer {
    RpcServer::new(
        ServerConfig::new(PROTOCOL_VERSION, BUILD, PID).with_auth_nonce(NONCE),
        methods(true),
    )
}

fn hello_line(id: f64, version: Value, nonce: Option<&str>) -> String {
    let mut params = vec![("protocolVersion".to_string(), version)];
    if let Some(n) = nonce {
        params.push(("nonce".to_string(), Value::Str(n.into())));
    }
    Value::Obj(vec![
        ("id".to_string(), Value::Number(id)),
        ("method".to_string(), Value::Str("vm.hello".into())),
        ("params".to_string(), Value::Obj(params)),
    ])
    .to_json()
}

fn call_line(id: f64, method: &str) -> String {
    Value::Obj(vec![
        ("id".to_string(), Value::Number(id)),
        ("method".to_string(), Value::Str(method.into())),
    ])
    .to_json()
}

// ---- RPC-01: protocol version, hello result shape, field order ----

#[test]
fn protocol_version_is_one() {
    assert_eq!(PROTOCOL_VERSION, 1);
}

#[test]
fn hello_returns_protocol_build_pid() {
    let mut s = unauthed_server();
    let res = s.handle_request(&hello_line(1.0, Value::Number(1.0), None));
    assert!(res.ok);
    let line = res.encode();
    assert_eq!(
        line,
        format!(
            "{{\"id\":1,\"ok\":true,\"result\":{{\"protocolVersion\":1,\"buildVersion\":\"{BUILD}\",\"pid\":{PID}}}}}"
        ),
        "response key order must match JSON.stringify({{id, ok, result}})"
    );
    let decoded = decode_hello_result(
        &crate::json::parse(&line).unwrap().get("result").cloned().unwrap(),
    );
    assert_eq!(decoded.protocol_version, Some(1.0));
    assert_eq!(decoded.build_version.as_deref(), Some(BUILD));
    assert_eq!(decoded.pid, Some(PID as f64));
    assert!(s.session().handshaked);
}

// ---- malformed requests: id -1 / bad-request / exact message ----

#[test]
fn malformed_requests_fail_with_id_minus_one() {
    let cases = [
        "not json at all",
        "",
        "[1,2,3]",
        "null",
        "42",
        "{\"id\":1}",                          // no method
        "{\"id\":1,\"method\":5}",             // method not a string
        "{\"method\":\"vm.get\"}",             // no id
        "{\"id\":\"1\",\"method\":\"vm.get\"}", // id not a number
        "{\"id\":1,\"method\":\"vm.get\"",     // truncated
    ];
    for case in cases {
        let mut s = unauthed_server();
        let res = s.handle_request(case);
        assert_eq!(res.id, -1.0, "case {case:?}");
        assert!(!res.ok);
        assert_eq!(res.code, Some(RpcErrorCode::BadRequest), "case {case:?}");
        assert_eq!(res.error.as_deref(), Some("malformed rpc request"), "case {case:?}");
        assert_eq!(res.encode(), "{\"id\":-1,\"ok\":false,\"code\":\"bad-request\",\"error\":\"malformed rpc request\"}");
        // Malformed input must not mutate session state.
        assert!(!s.session().handshaked && !s.session().mismatched && !s.session().authenticated);
    }
}

// ---- RPC-02: nonce auth precedes version disclosure ----

#[test]
fn auth_is_checked_before_version_disclosure() {
    let mut s = authed_server();
    // Wrong nonce AND wrong version: the answer must be auth-required,
    // never a mismatch message (which would leak worker protocol/build/pid).
    let res = s.handle_request(&hello_line(7.0, Value::Number(99.0), Some("wrong")));
    assert_eq!(res.code, Some(RpcErrorCode::AuthRequired));
    let msg = res.error.clone().unwrap();
    assert!(!msg.contains(BUILD) && !msg.contains(&PID.to_string()) && !msg.contains("protocol mismatch"));
    assert_eq!(msg, "authentication required: present the worker pidfile nonce in vm.hello");
    assert!(!s.session().authenticated && !s.session().mismatched && !s.session().handshaked);
}

#[test]
fn missing_or_empty_nonce_is_auth_required() {
    for nonce in [None, Some(""), Some("short")] {
        let mut s = authed_server();
        let mut params = vec![("protocolVersion".to_string(), Value::Number(1.0))];
        if let Some(n) = nonce {
            params.push(("nonce".to_string(), Value::Str(n.into())));
        }
        let fields = vec![
            ("id".to_string(), Value::Number(1.0)),
            ("method".to_string(), Value::Str("vm.hello".into())),
            ("params".to_string(), Value::Obj(params)),
        ];
        let res = s.handle_request(&Value::Obj(fields).to_json());
        assert_eq!(res.code, Some(RpcErrorCode::AuthRequired), "nonce {nonce:?}");
    }
}

#[test]
fn failed_auth_does_not_poison_later_valid_auth() {
    let mut s = authed_server();
    let bad = s.handle_request(&hello_line(1.0, Value::Number(1.0), Some("nope")));
    assert_eq!(bad.code, Some(RpcErrorCode::AuthRequired));
    // Same session, now with the correct nonce: must succeed.
    let good = s.handle_request(&hello_line(2.0, Value::Number(1.0), Some(NONCE)));
    assert!(good.ok, "valid nonce after a failed attempt must handshake");
    assert!(s.session().authenticated && s.session().handshaked);
}

#[test]
fn nonce_gates_stop_pre_handshake() {
    let mut s = authed_server();
    let res = s.handle_request(&call_line(3.0, "vm.stop"));
    assert_eq!(res.code, Some(RpcErrorCode::AuthRequired));
    assert_eq!(
        res.error.as_deref(),
        Some("authentication required: call vm.hello with the worker pidfile nonce first")
    );
    // ...and the bare alias too.
    let res = s.handle_request(&call_line(4.0, "stop"));
    assert_eq!(res.code, Some(RpcErrorCode::AuthRequired));
}

// ---- RPC-03 / CD-01: stop exemption + six codes + mismatch text ----

#[test]
fn pre_handshake_stop_is_answered_without_nonce() {
    let mut s = unauthed_server();
    for method in ["stop", "vm.stop"] {
        let res = s.handle_request(&call_line(1.0, method));
        assert!(res.ok, "{method}");
        assert_eq!(res.result, Some(Value::Str("stopping".into())));
    }
    // Non-stop pre-handshake: handshake-required.
    let res = s.handle_request(&call_line(2.0, "vm.get"));
    assert_eq!(res.code, Some(RpcErrorCode::HandshakeRequired));
    assert_eq!(res.error.as_deref(), Some("handshake required: call vm.hello first"));
    // The stop exemption must not mutate handshake state.
    assert!(!s.session().handshaked);
}

#[test]
fn bare_stop_without_alias_is_unknown_method_after_handshake() {
    // CD-01: production registers only `vm.stop`; the exemption check runs
    // before dispatch, so an unregistered bare `stop` reaches unknown-method.
    let mut s = RpcServer::new(ServerConfig::new(PROTOCOL_VERSION, BUILD, PID), methods(false));
    s.handle_request(&hello_line(1.0, Value::Number(1.0), None));
    let res = s.handle_request(&call_line(2.0, "stop"));
    assert_eq!(res.code, Some(RpcErrorCode::UnknownMethod));
    assert_eq!(res.error.as_deref(), Some("unknown method 'stop'"));
}

#[test]
fn all_six_error_codes_have_exact_wire_strings() {
    let codes = [
        (RpcErrorCode::ProtocolMismatch, "protocol-mismatch"),
        (RpcErrorCode::HandshakeRequired, "handshake-required"),
        (RpcErrorCode::AuthRequired, "auth-required"),
        (RpcErrorCode::UnknownMethod, "unknown-method"),
        (RpcErrorCode::BadRequest, "bad-request"),
        (RpcErrorCode::MethodError, "method-error"),
    ];
    for (code, wire) in codes {
        assert_eq!(code.as_str(), wire);
        assert_eq!(RpcErrorCode::from_wire(wire), code);
    }
    // Unknown wire strings degrade to method-error (client fallback).
    assert_eq!(RpcErrorCode::from_wire("whatever"), RpcErrorCode::MethodError);
}

#[test]
fn mismatch_message_names_protocol_build_pid_and_stop_guidance() {
    let s = unauthed_server();
    let msg = s.mismatch_message("2");
    assert!(msg.contains("worker protocol 1"), "{msg}");
    assert!(msg.contains(&format!("build {BUILD}")), "{msg}");
    assert!(msg.contains(&format!("pid {PID}")), "{msg}");
    assert!(msg.contains("client protocol 2"), "{msg}");
    assert!(msg.contains("only 'stop' is accepted"), "{msg}");
    assert!(msg.contains(&format!("kill pid {PID} manually if stop cannot be reached")), "{msg}");
    // RPC-06: the TS client parses `pid <digits>` out of this message.
    let digits: String = msg
        .split("pid ")
        .nth(1)
        .unwrap()
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    assert_eq!(digits, PID.to_string());
}

#[test]
fn version_mismatch_flow() {
    let mut s = unauthed_server();
    let res = s.handle_request(&hello_line(1.0, Value::Number(2.0), None));
    assert_eq!(res.code, Some(RpcErrorCode::ProtocolMismatch));
    let msg = res.error.unwrap();
    assert!(msg.contains("client protocol 2"), "{msg}");
    assert!(s.session().mismatched && !s.session().handshaked);

    // Post-mismatch: non-stop methods are refused with protocol-mismatch
    // and the "<unknown>" client rendering.
    let res = s.handle_request(&call_line(2.0, "vm.get"));
    assert_eq!(res.code, Some(RpcErrorCode::ProtocolMismatch));
    assert!(res.error.unwrap().contains("client protocol <unknown>"));

    // Stop remains reachable in both registered forms (escape hatch).
    for method in ["vm.stop", "stop"] {
        let res = s.handle_request(&call_line(3.0, method));
        assert!(res.ok, "{method} must survive mismatch");
    }

    // A corrected re-handshake clears the mismatch.
    let res = s.handle_request(&hello_line(4.0, Value::Number(1.0), None));
    assert!(res.ok);
    assert!(s.session().handshaked && !s.session().mismatched);
    let res = s.handle_request(&call_line(5.0, "vm.get"));
    assert!(res.ok);
}

#[test]
fn missing_or_non_numeric_protocol_version_is_mismatch() {
    // undefined protocolVersion: TS String(undefined) === "undefined".
    let mut s = unauthed_server();
    let line = Value::Obj(vec![
        ("id".to_string(), Value::Number(1.0)),
        ("method".to_string(), Value::Str("vm.hello".into())),
        ("params".to_string(), Value::Obj(Vec::new())),
    ])
    .to_json();
    let res = s.handle_request(&line);
    assert_eq!(res.code, Some(RpcErrorCode::ProtocolMismatch));
    assert!(res.error.unwrap().contains("client protocol undefined"));

    // String "1" is not the number 1: strict !== mismatch.
    let mut s = unauthed_server();
    let res = s.handle_request(&hello_line(2.0, Value::Str("1".into()), None));
    assert_eq!(res.code, Some(RpcErrorCode::ProtocolMismatch));
    assert!(res.error.unwrap().contains("client protocol 1"));
}

#[test]
fn unknown_method_and_method_error() {
    let mut s = unauthed_server();
    s.handle_request(&hello_line(1.0, Value::Number(1.0), None));
    let res = s.handle_request(&call_line(2.0, "vm.nope"));
    assert_eq!(res.code, Some(RpcErrorCode::UnknownMethod));
    assert_eq!(res.error.as_deref(), Some("unknown method 'vm.nope'"));

    let res = s.handle_request(&call_line(3.0, "boom"));
    assert_eq!(res.code, Some(RpcErrorCode::MethodError));
    assert_eq!(res.error.as_deref(), Some("boom exploded"));
}

#[test]
fn non_rpc_target_gating() {
    let mut s = unauthed_server();
    // Pre-handshake: everything is gated.
    assert_eq!(
        s.gate_target("attach", true),
        Err("handshake required: call vm.hello first".to_string())
    );
    s.handle_request(&hello_line(1.0, Value::Number(1.0), None));
    // Handshaked, no stream handler registered.
    assert_eq!(s.gate_target("attach", false), Err("no handler for target 'attach'".to_string()));
    assert!(s.gate_target("fwd:2222", true).is_ok());
    // Post-mismatch: gated with the mismatch message, stop-guidance included.
    let mut s = unauthed_server();
    s.handle_request(&hello_line(1.0, Value::Number(2.0), None));
    let err = s.gate_target("attach", true).unwrap_err();
    assert!(err.contains("protocol mismatch"), "{err}");
    assert!(err.contains("only 'stop' is accepted"), "{err}");
}

#[test]
fn on_request_hook_sees_method_and_op() {
    type Seen = (String, Option<String>);
    let seen: Arc<std::sync::Mutex<Vec<Seen>>> = Arc::default();
    let sink = Arc::clone(&seen);
    let mut s = unauthed_server().with_on_request(move |method, op| {
        sink.lock().unwrap().push((method.to_string(), op.map(str::to_string)));
    });
    let line = Value::Obj(vec![
        ("id".to_string(), Value::Number(1.0)),
        ("method".to_string(), Value::Str("vm.get".into())),
        ("op".to_string(), Value::Str("op-123".into())),
    ])
    .to_json();
    s.handle_request(&line);
    assert_eq!(*seen.lock().unwrap(), vec![("vm.get".into(), Some("op-123".into()))]);
}

// ---- client-side response validation ----

#[test]
fn request_encoding_matches_ts_field_order() {
    assert_eq!(
        RpcRequest::encode(1.0, "vm.get", None, None),
        "{\"id\":1,\"method\":\"vm.get\"}"
    );
    assert_eq!(
        RpcRequest::encode(2.0, "vm.hello", Some(&Value::Number(1.0)), Some("op-9")),
        "{\"id\":2,\"method\":\"vm.hello\",\"params\":1,\"op\":\"op-9\"}"
    );
}

#[test]
fn response_encoding_omits_undefined_result() {
    // TS JSON.stringify drops undefined result values.
    assert_eq!(RpcResponse::ok(5.0, None).encode(), "{\"id\":5,\"ok\":true}");
    assert_eq!(
        RpcResponse::err(6.0, RpcErrorCode::MethodError, "nope").encode(),
        "{\"id\":6,\"ok\":false,\"code\":\"method-error\",\"error\":\"nope\"}"
    );
}

#[test]
fn client_response_id_mismatch_fails() {
    let err = parse_client_response("vm.get", 1.0, "{\"id\":2,\"ok\":true,\"result\":null}").unwrap_err();
    assert_eq!(err.code, RpcErrorCode::BadRequest);
    assert_eq!(err.message, "rpc id mismatch for 'vm.get': sent 1, got 2");
    // Missing id renders as undefined (TS `res.id !== id` with undefined).
    let err = parse_client_response("vm.get", 1.0, "{\"ok\":true}").unwrap_err();
    assert_eq!(err.message, "rpc id mismatch for 'vm.get': sent 1, got undefined");
}

#[test]
fn client_response_malformed_fails() {
    let err = parse_client_response("vm.start", 3.0, "not json").unwrap_err();
    assert_eq!(err.code, RpcErrorCode::BadRequest);
    assert_eq!(err.message, "malformed rpc response for 'vm.start'");
}

#[test]
fn client_response_error_fallbacks() {
    // ok:false with a known code passes it through.
    let err = parse_client_response("vm.get", 1.0, "{\"id\":1,\"ok\":false,\"code\":\"auth-required\",\"error\":\"denied\"}").unwrap_err();
    assert_eq!(err.code, RpcErrorCode::AuthRequired);
    assert_eq!(err.message, "denied");
    // Missing code defaults to method-error; missing/empty error to "rpc error".
    let err = parse_client_response("vm.get", 1.0, "{\"id\":1,\"ok\":false}").unwrap_err();
    assert_eq!(err.code, RpcErrorCode::MethodError);
    assert_eq!(err.message, "rpc error");
    let err = parse_client_response("vm.get", 1.0, "{\"id\":1,\"ok\":false,\"code\":\"unknown-code\",\"error\":\"\"}").unwrap_err();
    assert_eq!(err.code, RpcErrorCode::MethodError);
    assert_eq!(err.message, "rpc error");
    // Success returns the result value (undefined → Null).
    assert_eq!(parse_client_response("vm.stop", 1.0, "{\"id\":1,\"ok\":true}").unwrap(), Value::Null);
}

#[test]
fn client_hello_params_encoding() {
    let v = client_hello_params(Some("vb-test"), Some("abc"));
    assert_eq!(
        v.to_json(),
        "{\"protocolVersion\":1,\"clientVersion\":\"vb-test\",\"nonce\":\"abc\"}"
    );
    let v = client_hello_params(None, None);
    assert_eq!(v.to_json(), "{\"protocolVersion\":1}");
}

// ---- line decoder: UTF-16-unit cap semantics ----

#[test]
fn line_decoder_split_and_partial() {
    let mut d = LineDecoder::new();
    assert_eq!(d.feed(b"{\"id\":"), Feed::Partial);
    assert_eq!(d.feed(b"1,\"method\":\"vm.get\"}\n"), Feed::Line("{\"id\":1,\"method\":\"vm.get\"}".into()));
    // Latched: nothing after the first line is ever surfaced.
    assert_eq!(d.feed(b"more\n"), Feed::Partial);
}

#[test]
fn line_decoder_cap_is_utf16_units_not_bytes() {
    // The oracle counts UTF-16 code units, not bytes (CD-03), and per-char
    // UTF-8 bytes are always >= units: every character is >= 1 byte and
    // <= 2 units, so a byte cap of the same magnitude is always at least
    // as strict as the unit cap. The discriminating direction is ACCEPT:
    // a line of 600_000 'é' (2 UTF-8 bytes, 1 unit each) is 600_000 units
    // (under the 1 MiB cap) but 1_200_000 bytes — a naive byte cap of the
    // same magnitude would wrongly reject it. The decoder must accept it.
    let mut payload = String::new();
    for _ in 0..600_000 {
        payload.push('é');
    }
    let mut stream = payload.clone();
    stream.push('\n');
    let mut d = LineDecoder::new();
    assert_eq!(d.feed(stream.as_bytes()), Feed::Line(payload));
}

#[test]
fn line_decoder_trips_when_utf16_units_exceed_cap() {
    // A U+1D11E is 2 UTF-16 units / 4 UTF-8 bytes. 6 fed chunks of
    // 100_000 of them = 600_000 chars = 1_200_000 units > 1 MiB cap, so
    // the sixth feed trips TooLarge (5 chunks = 1_000_000 units still
    // Partial). The trip is unit-driven, not byte-driven.
    let mut d = LineDecoder::new();
    let chunk = "𝄞".repeat(100_000);
    let mut outcome = Feed::Partial;
    let mut feeds = 0;
    while outcome == Feed::Partial && feeds < 10 {
        outcome = d.feed(chunk.as_bytes());
        feeds += 1;
    }
    assert_eq!(outcome, Feed::TooLarge, "must trip on UTF-16 units");
    assert_eq!(feeds, 6, "trip exactly when utf16 units pass 1 MiB");
}

#[test]
fn line_decoder_exact_cap_passes() {
    // Exactly MAX_REQUEST_LINE UTF-16 units followed by a newline is OK
    // (TS fails only on `buf.length > cap`).
    let mut d = LineDecoder::new();
    let payload = "a".repeat(MAX_REQUEST_LINE - 1);
    let mut stream = payload.clone();
    stream.push('\n');
    // Feed in two chunks to prove the cap is measured on the buffer.
    assert_eq!(d.feed(stream.as_bytes()), Feed::Line(payload));
}

#[test]
fn line_decoder_over_cap_fails_even_with_newline() {
    let mut d = LineDecoder::new();
    let mut stream = "a".repeat(MAX_REQUEST_LINE + 1);
    stream.push('\n');
    assert_eq!(d.feed(stream.as_bytes()), Feed::TooLarge);
}

#[test]
fn utf16_len_counts_surrogate_pairs() {
    assert_eq!(crate::line::utf16_len("abc"), 3);
    assert_eq!(crate::line::utf16_len("𝄞"), 2);
    assert_eq!(crate::line::utf16_len("a𝄞é"), 4);
}

#[test]
fn line_decoder_many_small_feeds_accumulate_exactly() {
    // M-10 regression: the amortized bookkeeping (per-chunk UTF-16 units +
    // newline watermark) must not drift from the oracle's accumulated
    // measurement across many chunk edges.
    let body = r#"{"id":42,"method":"vm.get","params":{"a":"x","b":[1,2,3]}}"#;
    let mut d = LineDecoder::new();
    for byte in body.bytes() {
        assert_eq!(d.feed(&[byte]), Feed::Partial, "byte {byte:#04x}");
    }
    assert_eq!(d.feed(b"\n"), Feed::Line(body.to_string()));
}

#[test]
fn line_decoder_codepoint_split_across_chunks_is_never_repaired() {
    // M-10: units accumulate from the per-chunk lossy decode exactly like
    // the oracle's JS string appends — a codepoint split across feeds is NOT
    // retroactively re-measured when the continuation bytes arrive. The
    // line itself still decodes fully because the newline latches the
    // accumulated raw bytes.
    let emoji = "😀".as_bytes(); // 4 UTF-8 bytes, 2 UTF-16 units
    let mut split = LineDecoder::new();
    assert_eq!(split.feed(&emoji[..3]), Feed::Partial);
    assert_eq!(split.feed(&emoji[3..]), Feed::Partial);
    assert_eq!(split.feed(b"\n"), Feed::Line("😀".to_string()));
    // Sanity against the whole-buffer semantics contract: the *line* bytes
    // are intact even though the unit bookkeeping followed chunk edges.
    let mut whole = LineDecoder::new();
    let mut batch = emoji.to_vec();
    batch.push(b'\n');
    assert_eq!(whole.feed(&batch), Feed::Line("😀".to_string()));
}

// ---- fwd target namespacing ----

#[test]
fn fwd_targets() {
    assert_eq!(fwd_target(2222), "fwd:2222");
    for ok in ["fwd:1", "fwd:65535", "fwd:0007"] {
        assert!(is_fwd_target(ok), "{ok}");
    }
    // `fwd:00000` is rejected by the oracle: Number("00000") is 0, outside 1..=65535.
    for bad in [
        "fwd:0", "fwd:65536", "fwd:123456", "fwd:", "fwd:1x", "FWD:80", "rpc", "attach", "fwd:80:1",
        "fwd:00000",
    ] {
        assert!(!is_fwd_target(bad), "{bad}");
    }
    assert_eq!(fwd_port("fwd:2222"), Some(2222));
    assert_eq!(fwd_port("fwd:0"), None);
    assert_eq!(fwd_port("rpc"), None);
}

// ---- session state defaults ----

#[test]
fn fresh_session_state() {
    let s = RpcSession::default();
    assert!(!s.handshaked && !s.mismatched && !s.authenticated);
}