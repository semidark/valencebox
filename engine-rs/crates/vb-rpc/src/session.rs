//! Per-connection session policy state machine (server side).
//!
//! Mirrors `RpcSession` + `RpcServer.handleRequest` in `mux-rpc.ts`.
//! Ordering rules encoded here (each is a contract, not an implementation
//! detail):
//!
//! 1. A malformed line fails with id `-1` / `bad-request` /
//!    "malformed rpc request" before any state changes.
//! 2. When a nonce is configured, authentication is checked **before** the
//!    version check inside `vm.hello`: an unauthenticated peer learns
//!    nothing, not even the worker's protocol/build version (RPC-02).
//! 3. A failed authentication must not poison a later valid one —
//!    `authenticated` is only ever set on success.
//! 4. When a nonce is configured it gates **every** request, `stop`
//!    included (the nonce lives in the owner-only pidfile).
//! 5. An *authenticated* `vm.stop` (or bare `stop` alias) is answered
//!    pre-handshake and post-mismatch, so a version-mismatched worker is
//!    never unkillable (RPC-03, CD-01: production registers `vm.stop`;
//!    the bare alias exists so the exemption cannot drift — whether a
//!    given deployment registers the alias is the method table's call).
//! 6. Post-mismatch, every non-stop method fails with `protocol-mismatch`
//!    whose message names protocol/build/pid and points at manual kill.
//! 7. Non-`rpc` targets (`attach`, `fwd:<port>`) are gated by the same
//!    session state before delegation.

use std::collections::HashMap;
use std::sync::Arc;

use crate::codec::{self, ParseReject, RpcErrorCode, RpcRequest, RpcResponse, PROTOCOL_VERSION};
use crate::json::Value;

/// Per-connection session state (TS `RpcSession`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RpcSession {
    /// True after a successful `vm.hello`.
    pub handshaked: bool,
    /// True after a `vm.hello` version mismatch (only `stop` remains).
    pub mismatched: bool,
    /// True after the pidfile-nonce check passed (when required).
    pub authenticated: bool,
}

/// Server configuration (TS `RpcServerOptions`, policy-relevant subset).
#[derive(Clone, Debug)]
pub struct ServerConfig {
    /// The worker's compiled-in protocol version.
    pub protocol_version: i64,
    /// Build/package version reported by `vm.hello`.
    pub build_version: String,
    /// Worker pid, named in mismatch errors as the manual fallback.
    pub pid: i64,
    /// Worker pidfile nonce. When set, no request — `vm.stop` included —
    /// is served on an unauthenticated session. When unset, the protocol
    /// stays unauthenticated (POSIX relies on the 0600 socket file).
    pub auth_nonce: Option<String>,
}

impl ServerConfig {
    pub fn new(protocol_version: i64, build_version: impl Into<String>, pid: i64) -> Self {
        Self { protocol_version, build_version: build_version.into(), pid, auth_nonce: None }
    }

    pub fn with_auth_nonce(mut self, nonce: impl Into<String>) -> Self {
        self.auth_nonce = Some(nonce.into());
        self
    }
}

/// A registered method. `params` is the raw `params` value (`None` when
/// the request omitted it); returning `Err(message)` becomes a
/// `method-error` response with that message.
pub type MethodHandler = Arc<dyn Fn(Option<&Value>, &RpcSession) -> Result<Value, String> + Send + Sync>;

/// Observability hook signature (TS `onRequest`): method + client `op`.
type OnRequestHook = dyn FnMut(&str, Option<&str>);

/// Server-side RPC dispatcher bound to one session's policy state.
///
/// Transport-free: callers feed request lines (from their [`LineDecoder`],
/// `crate::line`) in and get response lines out.
pub struct RpcServer {
    config: ServerConfig,
    session: RpcSession,
    methods: HashMap<String, MethodHandler>,
    /// Observability hook (TS `onRequest`): method + client `op` for every
    /// parsed request. Must not influence policy; a panicking hook is not
    /// tolerated by design, so call sites must keep it side-effect-safe.
    on_request: Option<Box<OnRequestHook>>,
}

impl RpcServer {
    pub fn new(config: ServerConfig, methods: HashMap<String, MethodHandler>) -> Self {
        Self { config, session: RpcSession::default(), methods, on_request: None }
    }

    pub fn with_on_request<F>(mut self, f: F) -> Self
    where
        F: FnMut(&str, Option<&str>) + 'static,
    {
        self.on_request = Some(Box::new(f));
        self
    }

    pub fn session(&self) -> &RpcSession {
        &self.session
    }

    /// The mismatch guidance text (TS `mismatchMessage`), including the
    /// `pid <digits>` substring the TS client's `/pid (\d+)/` parser
    /// relies on (RPC-06). `client_version_repr` is the rendered client
    /// protocol value (`"<unknown>"` for post-mismatch refusals).
    pub fn mismatch_message(&self, client_version_repr: &str) -> String {
        format!(
            "protocol mismatch: worker protocol {} (build {}, pid {}), \
client protocol {}; only 'stop' is accepted — \
kill pid {} manually if stop cannot be reached",
            self.config.protocol_version,
            self.config.build_version,
            self.config.pid,
            client_version_repr,
            self.config.pid,
        )
    }

    /// Handle one decoded request line; returns the response to write.
    /// Mirrors `handleRequest` exactly, including error message text.
    pub fn handle_request(&mut self, line: &str) -> RpcResponse {
        let req = match RpcRequest::parse(line) {
            Ok(req) => req,
            Err(ParseReject) => {
                return RpcResponse::err(-1.0, RpcErrorCode::BadRequest, "malformed rpc request");
            }
        };
        if let Some(hook) = self.on_request.as_mut() {
            hook(&req.method, req.op.as_deref());
        }
        self.dispatch(&req)
    }

    fn dispatch(&mut self, req: &RpcRequest) -> RpcResponse {
        // `vm.hello` is handled before any gating (a mismatched session may
        // re-handshake; an unauthenticated one must still be refused).
        if req.method == "vm.hello" {
            return self.handle_hello(req);
        }

        // Nonce auth gates every non-hello request, `stop` included.
        if self.config.auth_nonce.is_some() && !self.session.authenticated {
            return RpcResponse::err(
                req.id,
                RpcErrorCode::AuthRequired,
                "authentication required: call vm.hello with the worker pidfile nonce first",
            );
        }

        let is_stop = req.method == "vm.stop" || req.method == "stop";
        if !self.session.handshaked && !self.session.mismatched && !is_stop {
            return RpcResponse::err(
                req.id,
                RpcErrorCode::HandshakeRequired,
                "handshake required: call vm.hello first",
            );
        }
        if self.session.mismatched && !is_stop {
            let msg = self.mismatch_message("<unknown>");
            return RpcResponse::err(req.id, RpcErrorCode::ProtocolMismatch, msg);
        }

        let handler = match self.methods.get(&req.method) {
            Some(h) => Arc::clone(h),
            None => {
                return RpcResponse::err(
                    req.id,
                    RpcErrorCode::UnknownMethod,
                    format!("unknown method '{}'", req.method),
                )
            }
        };
        match handler(req.params.as_ref(), &self.session) {
            Ok(result) => RpcResponse::ok(req.id, Some(result)),
            Err(message) => RpcResponse::err(req.id, RpcErrorCode::MethodError, message),
        }
    }

    fn handle_hello(&mut self, req: &RpcRequest) -> RpcResponse {
        let params = req.params.clone().unwrap_or(Value::Obj(Vec::new()));

        // Authentication precedes everything, including the version check:
        // an unauthenticated peer learns nothing, not even the worker's
        // version (RPC-02).
        if let Some(expected) = &self.config.auth_nonce {
            let candidate = match params.get("nonce") {
                Some(Value::Str(s)) if !s.is_empty() => s.clone(),
                _ => {
                    return RpcResponse::err(
                        req.id,
                        RpcErrorCode::AuthRequired,
                        "authentication required: present the worker pidfile nonce in vm.hello",
                    )
                }
            };
            if !timing_safe_eq(expected.as_bytes(), candidate.as_bytes()) {
                return RpcResponse::err(
                    req.id,
                    RpcErrorCode::AuthRequired,
                    "authentication required: present the worker pidfile nonce in vm.hello",
                );
            }
            self.session.authenticated = true;
        }

        // Strict version comparison: only a JSON number equal to the
        // compiled-in version matches (TS `params.protocolVersion !== ...`).
        let presented = params.get("protocolVersion").and_then(Value::as_f64);
        // Strict equality against the compiled-in version: `1.5`, `"1"`,
        // `null` and a missing field are all mismatches (TS `!==`).
        if presented != Some(self.config.protocol_version as f64) {
            self.session.mismatched = true;
            let repr = match params.get("protocolVersion") {
                Some(v) => v.js_string(),
                None => "undefined".to_string(),
            };
            let msg = self.mismatch_message(&repr);
            return RpcResponse::err(req.id, RpcErrorCode::ProtocolMismatch, msg);
        }

        self.session.handshaked = true;
        self.session.mismatched = false;
        let result = Value::Obj(vec![
            ("protocolVersion".to_string(), Value::Number(self.config.protocol_version as f64)),
            ("buildVersion".to_string(), Value::Str(self.config.build_version.clone())),
            ("pid".to_string(), Value::Number(self.config.pid as f64)),
        ]);
        RpcResponse::ok(req.id, Some(result))
    }

    /// Gate a non-`rpc` OPEN target (`attach`, `fwd:<port>`) on the session
    /// state, mirroring `RpcServer.attach`'s stream handler. `Ok(())` means
    /// delegate; the `Err` message is what the transport surfaces (TS
    /// throws it, becoming an OPEN_FAIL).
    pub fn gate_target(&self, target: &str, has_stream_handler: bool) -> Result<(), String> {
        if self.session.mismatched {
            return Err(self.mismatch_message("<unknown>"));
        }
        if !self.session.handshaked {
            return Err("handshake required: call vm.hello first".to_string());
        }
        if !has_stream_handler {
            return Err(format!("no handler for target '{target}'"));
        }
        Ok(())
    }
}

/// Timing-safe byte comparison (TS `crypto.timingSafeEqual` with a length
/// pre-check). Constant-time in the length of the shorter input; the
/// length difference itself is not a secret here (both sides are nonce
/// material of the same expected length in practice).
fn timing_safe_eq(expected: &[u8], candidate: &[u8]) -> bool {
    if expected.len() != candidate.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in expected.iter().zip(candidate.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

/// The default client handshake params (convenience for tests/interop
/// fixtures): version 1 with the given client version and nonce.
pub fn client_hello_params(client_version: Option<&str>, nonce: Option<&str>) -> Value {
    codec::encode_hello_params(client_version, nonce)
}

/// Re-exported so interop fixtures can assert against the pinned version.
pub const PROTOCOL_VERSION_V1: i64 = PROTOCOL_VERSION;