// Control-plane session policy — the gating order and error codes of
// `sandbox/src/core/mux-rpc.ts` (`RpcServer.handleRequest`) plus the
// client-side facts of `sandbox/src/core/client.ts`.
//
// Contracts RPC-01..RPC-06 and CD-01. This module is the *policy state
// machine* over one request/response line pair; the wire codec (line framing,
// JSON serialization of requests/responses) belongs to `vb-rpc`/`vb-mux`.
//
// Exact gate order (mux-rpc.ts:237-315):
//
//  1. JSON parse + shape check (`method` string, `id` number) → else
//     `bad-request` with id -1.
//  2. `vm.hello`: **authentication precedes everything**, including the
//     version check (RPC-02) — an unauthenticated peer learns nothing, not
//     even the worker's version. Wrong/missing/empty nonce → `auth-required`.
//     A failed authentication must not poison a later valid one.
//  3. `vm.hello` version check: mismatch → `mismatched = true` +
//     `protocol-mismatch` naming the worker pid (RPC-06); match →
//     `handshaked = true`, `mismatched = false`, ok with
//     `{protocolVersion, buildVersion, pid}` (RPC-01).
//  4. All other methods: auth gate (`auth-required` when a nonce is required
//     and the session has not authenticated) — `stop` is gated too (RPC-02).
//  5. Handshake gate: `handshake-required` unless handshaked, mismatched, or
//     the method is a stop (`vm.stop` || `stop`).
//  6. Mismatch gate: `protocol-mismatch` (message with `<unknown>` client
//     version) unless the method is a stop — the version-mismatched worker
//     is never unkillable (RPC-03).
//  7. Method lookup → `unknown-method`; method throw → `method-error`.
//
// CD-01: `isStop` accepts both `vm.stop` and bare `stop`, but production
// registers only `vm.stop` — bare `stop` passes the gates and then hits
// `unknown-method`. Do not claim a production alias exists.

use alloc::string::{String, ToString};
use alloc::format;

use vb_model::json::{json_number, parse, Value};

/// The control protocol version (`mux-rpc.ts` `PROTOCOL_VERSION`, RPC-01).
pub const PROTOCOL_VERSION: i64 = 1;

/// The six control-plane error codes (RPC-03).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RpcErrorCode {
    ProtocolMismatch,
    HandshakeRequired,
    AuthRequired,
    UnknownMethod,
    BadRequest,
    MethodError,
}

impl RpcErrorCode {
    pub const ALL: [RpcErrorCode; 6] = [
        RpcErrorCode::ProtocolMismatch,
        RpcErrorCode::HandshakeRequired,
        RpcErrorCode::AuthRequired,
        RpcErrorCode::UnknownMethod,
        RpcErrorCode::BadRequest,
        RpcErrorCode::MethodError,
    ];

    /// The wire spelling (also the TS `RpcErrorCode` union member name).
    pub fn as_str(self) -> &'static str {
        match self {
            RpcErrorCode::ProtocolMismatch => "protocol-mismatch",
            RpcErrorCode::HandshakeRequired => "handshake-required",
            RpcErrorCode::AuthRequired => "auth-required",
            RpcErrorCode::UnknownMethod => "unknown-method",
            RpcErrorCode::BadRequest => "bad-request",
            RpcErrorCode::MethodError => "method-error",
        }
    }

    /// Parse the wire spelling; `None` for unknown values (fail-closed).
    pub fn parse(s: &str) -> Option<RpcErrorCode> {
        RpcErrorCode::ALL.into_iter().find(|c| c.as_str() == s)
    }
}

/// A parsed RPC request (the shape `handleRequest` accepts: JSON object with
/// a string `method` and a number `id`; anything else is a bad-request).
#[derive(Clone, Debug, PartialEq)]
pub struct RpcRequest {
    /// Correlation id (JS number semantics; echoed verbatim in the reply).
    pub id: f64,
    pub method: String,
    /// Optional operation id (observability trail; any string).
    pub op: Option<String>,
    /// `params.nonce` — only read for `vm.hello`; kept as the raw string so
    /// non-string nonce values parse to `None` (TS `nonceMatches` rejects
    /// non-strings, same outcome).
    pub nonce: Option<String>,
    /// `params.protocolVersion` — only read for `vm.hello`.
    pub protocol_version: Option<f64>,
}

/// A parse failure of one RPC request line: the caller answers with
/// `bad-request`/id -1 (`mux-rpc.ts:237-252`). The kind is deliberately
/// unit-like — the TS never distinguishes malformed JSON from a wrong shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RpcParseError;

/// Parse one RPC request line. Mirrors the `JSON.parse` + shape gate of
/// `mux-rpc.ts:237-252`: the top level must be a JSON object with a string
/// `method` and a number `id`. Anything else (including malformed JSON,
/// arrays, scalars) is an error the caller answers with
/// `bad-request`/id -1.
pub fn parse_request(line: &str) -> Result<RpcRequest, RpcParseError> {
    let value = parse(line).map_err(|_| RpcParseError)?;
    if !matches!(value, Value::Obj(_)) {
        return Err(RpcParseError);
    }
    let method = value.get("method").and_then(Value::as_str).ok_or(RpcParseError)?.to_string();
    let id = value.get("id").and_then(Value::as_f64).ok_or(RpcParseError)?;
    let op = value
        .get("op")
        .and_then(Value::as_str)
        .map(str::to_string);
    let params = value.get("params");
    let nonce = params
        .and_then(|p| p.get("nonce"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let protocol_version = params
        .and_then(|p| p.get("protocolVersion"))
        .and_then(Value::as_f64);
    Ok(RpcRequest {
        id,
        method,
        op,
        nonce,
        protocol_version,
    })
}

/// The `vm.hello` result (RPC-01: protocol version, build version, PID).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HelloResult {
    pub protocol_version: i64,
    pub build_version: String,
    pub pid: u32,
}

/// A method result value. Production methods return `"starting"`/`"stopping"`
/// (RPC-04) or a status object; the policy model only needs to carry the
/// successful value through to the reply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReplyResult {
    Hello(HelloResult),
    Text(String),
}

/// The error body of a reply (`mux-rpc.ts` `errRes`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RpcErrorBody {
    pub code: RpcErrorCode,
    pub message: String,
}

/// One RPC reply line's payload.
///
/// `id` is a JS-number echo (`f64`), so the struct is only `PartialEq`, never
/// `Eq`/`Hash` — IEEE-754 NaN is not reflexive.
#[derive(Clone, Debug, PartialEq)]
pub struct RpcReply {
    pub id: f64,
    pub result: Option<ReplyResult>,
    pub error: Option<RpcErrorBody>,
}

fn ok_reply(id: f64, result: ReplyResult) -> RpcReply {
    RpcReply {
        id,
        result: Some(result),
        error: None,
    }
}

fn err_reply(id: f64, code: RpcErrorCode, message: String) -> RpcReply {
    RpcReply {
        id,
        result: None,
        error: Some(RpcErrorBody { code, message }),
    }
}

/// Constant-time byte equality (models `crypto.timingSafeEqual`: same-length
/// inputs compared without data-dependent branching; different lengths are
/// rejected before comparison, matching the TS guard).
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Server-side control session: the mutable policy state of one connection
/// (`mux-rpc.ts` `RpcSession` + `RpcServer` options).
///
/// RS-08/CD-09 hygiene: the required nonce is never rendered by `Debug`
/// (redacted) and never appears in error messages.
pub struct ControlSession {
    /// The server was constructed with `authNonce` (RPC-02): every request —
    /// `stop` included — is gated on presenting it.
    auth_nonce: Option<String>,
    protocol_version: i64,
    build_version: String,
    /// Worker pid, named in mismatch errors as the manual fallback (RPC-06).
    pid: u32,
    /// True after a version-mismatched hello (`mismatched=true`).
    pub mismatched: bool,
    /// True after the pidfile-nonce check passed.
    pub authenticated: bool,
    /// True after a successful same-version hello.
    pub handshaked: bool,
}

impl ControlSession {
    /// Construct a server session. `auth_nonce: Some(nonce)` when the worker
    /// requires pidfile-nonce authentication (production always does).
    pub fn new(
        auth_nonce: Option<String>,
        protocol_version: i64,
        build_version: String,
        pid: u32,
    ) -> ControlSession {
        ControlSession {
            auth_nonce,
            protocol_version,
            build_version,
            pid,
            mismatched: false,
            authenticated: false,
            handshaked: false,
        }
    }

    /// Redacted debug: never renders the nonce (RS-08).
    fn fmt_debug(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ControlSession")
            .field("auth_nonce", &self.auth_nonce.as_ref().map(|_| "<redacted>"))
            .field("protocol_version", &self.protocol_version)
            .field("build_version", &self.build_version)
            .field("pid", &self.pid)
            .field("mismatched", &self.mismatched)
            .field("authenticated", &self.authenticated)
            .field("handshaked", &self.handshaked)
            .finish()
    }

    /// The mismatch guidance (mux-rpc.ts:190-197). `client_version` renders
    /// as the TS `String(clientVersion)` for the hello path (`"undefined"`
    /// when absent) or the literal `"<unknown>"` for post-handshake
    /// requests. The `pid <digits>` text is load-bearing: `client.ts` parses
    /// it with `/pid (\d+)/` (RPC-06).
    fn mismatch_message(&self, client_version: MismatchClientVersion) -> String {
        let client = match client_version {
            MismatchClientVersion::Hello(Some(v)) => json_number(v),
            MismatchClientVersion::Hello(None) => "undefined".to_string(),
            MismatchClientVersion::Unknown => "<unknown>".to_string(),
        };
        format!(
            "protocol mismatch: worker protocol {} (build {}, pid {}), client protocol {}; only 'stop' is accepted — kill pid {} manually if stop cannot be reached",
            self.protocol_version, self.build_version, self.pid, client, self.pid
        )
    }

    /// Apply one parsed request to the session (the gate order documented at
    /// the top of this module).
    pub fn handle(&mut self, req: &RpcRequest) -> HandleOutcome {
        if req.method == "vm.hello" {
            return self.handle_hello(req);
        }

        // Auth gate: when the server requires a nonce, it gates `stop` too —
        // the nonce is in the owner-only pidfile, so the legitimate operator
        // always has it (RPC-02).
        if self.auth_nonce.is_some() && !self.authenticated {
            return HandleOutcome::Replied(err_reply(
                req.id,
                RpcErrorCode::AuthRequired,
                "authentication required: call vm.hello with the worker pidfile nonce first".to_string(),
            ));
        }

        // `vm.stop` is always answered to an *authenticated* session —
        // pre-handshake and post-mismatch — so a version-mismatched worker is
        // never unkillable (RPC-03). Production registers `vm.stop`; bare
        // `stop` is accepted by the gate too so the exemption cannot drift
        // from the registered method name unnoticed (CD-01) — but it is not a
        // registered method, so it later hits `unknown-method`.
        let is_stop = is_stop_method(&req.method);
        if !self.handshaked && !self.mismatched && !is_stop {
            return HandleOutcome::Replied(err_reply(
                req.id,
                RpcErrorCode::HandshakeRequired,
                "handshake required: call vm.hello first".to_string(),
            ));
        }
        if self.mismatched && !is_stop {
            return HandleOutcome::Replied(err_reply(
                req.id,
                RpcErrorCode::ProtocolMismatch,
                self.mismatch_message(MismatchClientVersion::Unknown),
            ));
        }

        HandleOutcome::Invoke {
            id: req.id,
            method: req.method.clone(),
        }
    }

    fn handle_hello(&mut self, req: &RpcRequest) -> HandleOutcome {
        // Authentication precedes everything, including the version check: an
        // unauthenticated peer learns nothing, not even the worker's version
        // (RPC-02). A failed attempt leaves `authenticated` untouched, so a
        // later valid attempt still succeeds (no poisoning).
        if let Some(expected) = self.auth_nonce.as_deref() {
            match req.nonce.as_deref() {
                Some(candidate) if !candidate.is_empty() && ct_eq(expected.as_bytes(), candidate.as_bytes()) => {
                    self.authenticated = true;
                }
                _ => {
                    return HandleOutcome::Replied(err_reply(
                        req.id,
                        RpcErrorCode::AuthRequired,
                        "authentication required: present the worker pidfile nonce in vm.hello".to_string(),
                    ));
                }
            }
        }
        // Version check: strict equality against the server protocol version.
        // Missing or different → mismatch (mismatched=true) + protocol-mismatch
        // naming the client version (RPC-06).
        match req.protocol_version {
            Some(v) if v == self.protocol_version as f64 => {
                self.handshaked = true;
                self.mismatched = false;
                HandleOutcome::Replied(ok_reply(
                    req.id,
                    ReplyResult::Hello(HelloResult {
                        protocol_version: self.protocol_version,
                        build_version: self.build_version.clone(),
                        pid: self.pid,
                    }),
                ))
            }
            other => {
                self.mismatched = true;
                HandleOutcome::Replied(err_reply(
                    req.id,
                    RpcErrorCode::ProtocolMismatch,
                    self.mismatch_message(MismatchClientVersion::Hello(other)),
                ))
            }
        }
    }

    /// Complete a dispatched method call (step 7 of the gate order): the
    /// caller resolves the registered method (`vb-rpc`'s job) and feeds the
    /// outcome back. Success → ok reply; throw → `method-error` with the
    /// thrown message (mux-rpc.ts:309-314).
    pub fn complete(&self, id: f64, outcome: Result<String, String>) -> RpcReply {
        match outcome {
            Ok(value) => ok_reply(id, ReplyResult::Text(value)),
            Err(msg) => err_reply(id, RpcErrorCode::MethodError, msg),
        }
    }
}

impl core::fmt::Debug for ControlSession {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.fmt_debug(f)
    }
}

/// How a `vm.hello` mismatch renders the client version in the message.
#[derive(Clone, Debug)]
pub enum MismatchClientVersion {
    /// Hello path: `String(params.protocolVersion)` — `None` renders
    /// `"undefined"` (TS `undefined` stringification).
    Hello(Option<f64>),
    /// Post-handshake mismatch gate: the literal `"<unknown>"`.
    Unknown,
}

/// The outcome of applying one request (mux-rpc.ts splits gate answers from
/// method dispatch).
///
/// Carries an `f64` request id (`Invoke.id`, and the id echoed inside
/// `Replied(RpcReply)`), so equality is only `PartialEq` — JS numbers do not
/// give `Eq` (NaN is not reflexive).
#[derive(Clone, Debug, PartialEq)]
pub enum HandleOutcome {
    /// A gate-level answer; reply to the client now.
    Replied(RpcReply),
    /// All gates passed; the caller dispatches the registered method and
    /// feeds the outcome to [`ControlSession::complete`].
    Invoke { id: f64, method: String },
}

/// `mux-rpc.ts:297`: `isStop = req.method === "vm.stop" || req.method === "stop"`.
/// Production registers only `vm.stop` (worker-main.ts:456); bare `stop`
/// passes the gates but then hits `unknown-method` (CD-01).
pub fn is_stop_method(method: &str) -> bool {
    method == "vm.stop" || method == "stop"
}

// ---- client side (client.ts) ------------------------------------------------

/// `client.ts` `readWorkerNonce` (:168-172): the pidfile JSON's `nonce` when
/// it is a **non-empty string**; `None` when the pidfile is missing,
/// unparseable, or the nonce is absent/empty/non-string. The handshake then
/// fails with the server's `auth-required` (the client does not invent a nonce).
pub fn read_worker_nonce(pidfile_json: &str) -> Option<String> {
    let value = parse(pidfile_json).ok()?;
    let nonce = value.get("nonce")?.as_str()?;
    if nonce.is_empty() {
        None
    } else {
        Some(nonce.to_string())
    }
}

/// `client.ts:237-238`: the mismatched-worker pid parse, `/pid (\d+)/`.
/// Returns the first run of digits following the literal `pid ` — the text
/// RPC-06 freezes so the client can name the manual-kill fallback.
pub fn parse_mismatch_pid(message: &str) -> Option<u32> {
    let bytes = message.as_bytes();
    let marker = b"pid ";
    let mut i = 0;
    while i + marker.len() <= bytes.len() {
        if &bytes[i..i + marker.len()] == marker {
            let mut j = i + marker.len();
            let start = j;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j > start {
                if let Some(n) = parse_u32_digits(&message[start..j]) {
                    return Some(n);
                }
            }
            i = j;
        } else {
            i += 1;
        }
    }
    None
}

/// Bounded digits-only parse (the caller has already verified the slice is
/// pure ASCII digits), avoiding std's `FromStr` error types. Overflowing
/// runs return `None` (the TS regex capture would yield the string; the
/// client only needs a printable pid, and u32 covers realistic pids).
fn parse_u32_digits(s: &str) -> Option<u32> {
    let mut acc: u64 = 0;
    for b in s.bytes() {
        acc = acc * 10 + u64::from(b - b'0');
        if acc > u32::MAX as u64 {
            return None;
        }
    }
    Some(acc as u32)
}

/// Client-side call policy after a handshake failure (`client.ts:179-181,
/// 234-267`): on `protocol-mismatch` the client records a
/// `ProtocolMismatchError` (message + parsed pid) and then **only `vm.stop`
/// stays callable** — every other call throws the actionable mismatch error
/// naming the pid. On any other failure the client keeps working normally.
#[derive(Clone, Debug, Default)]
pub struct ClientPolicy {
    /// The recorded mismatch error message (client-side state).
    pub protocol_mismatch_message: Option<String>,
    /// The pid parsed from it (`/pid (\d+)/`), when present.
    pub protocol_mismatch_pid: Option<u32>,
}

impl ClientPolicy {
    /// Record the result of a `vm.hello` attempt. Only `protocol-mismatch`
    /// poisons the client; other error codes (e.g. `auth-required`) leave the
    /// policy untouched — the client may retry with a fresh nonce.
    pub fn note_hello_failure(&mut self, code: RpcErrorCode, message: &str) {
        if code == RpcErrorCode::ProtocolMismatch {
            self.protocol_mismatch_pid = parse_mismatch_pid(message);
            self.protocol_mismatch_message = Some(message.to_string());
        }
    }

    /// Whether a client call may proceed: `vm.stop` always (the escape
    /// hatch — a mismatched worker must always be stoppable through the
    /// client); every other call only while no mismatch is recorded.
    pub fn can_call(&self, method: &str) -> bool {
        if method == "vm.stop" {
            return true;
        }
        self.protocol_mismatch_message.is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session() -> ControlSession {
        ControlSession::new(
            Some("000102030405060708090a0b0c0d0e0f".to_string()),
            PROTOCOL_VERSION,
            "test-build".to_string(),
            4242,
        )
    }

    fn hello(id: f64, nonce: Option<&str>, version: Option<f64>) -> RpcRequest {
        RpcRequest {
            id,
            method: "vm.hello".to_string(),
            op: None,
            nonce: nonce.map(str::to_string),
            protocol_version: version,
        }
    }

    fn call(id: f64, method: &str) -> RpcRequest {
        RpcRequest {
            id,
            method: method.to_string(),
            op: None,
            nonce: None,
            protocol_version: None,
        }
    }

    #[test]
    fn error_code_table() {
        assert_eq!(RpcErrorCode::ALL.len(), 6);
        for code in RpcErrorCode::ALL {
            assert_eq!(RpcErrorCode::parse(code.as_str()), Some(code));
        }
        assert_eq!(RpcErrorCode::parse("nope"), None);
    }

    #[test]
    fn parse_request_shape_gate() {
        assert!(parse_request("not json").is_err());
        assert!(parse_request("[1,2]").is_err());
        assert!(parse_request("\"str\"").is_err());
        assert!(parse_request("{\"id\":1}").is_err()); // no method
        assert!(parse_request("{\"method\":\"vm.get\"}").is_err()); // no id
        assert!(parse_request("{\"method\":1,\"id\":1}").is_err()); // method not string
        assert!(parse_request("{\"method\":\"vm.get\",\"id\":\"1\"}").is_err()); // id not number
        let req = parse_request("{\"id\":7,\"method\":\"vm.get\",\"op\":\"op1\"}").unwrap();
        assert_eq!(req.id, 7.0);
        assert_eq!(req.method, "vm.get");
        assert_eq!(req.op.as_deref(), Some("op1"));
    }

    #[test]
    fn rpc02_auth_precedes_version_and_does_not_poison() {
        let mut s = session();
        // Wrong nonce + correct version: auth-required, learns nothing (not
        // even the version), session stays unauthenticated.
        let out = s.handle(&hello(1.0, Some("wrong"), Some(1.0)));
        match out {
            HandleOutcome::Replied(r) => {
                assert_eq!(r.error.as_ref().unwrap().code, RpcErrorCode::AuthRequired);
                assert!(r.result.is_none());
            }
            _ => panic!("expected gate reply"),
        }
        assert!(!s.authenticated);
        assert!(!s.handshaked);
        assert!(!s.mismatched);

        // Missing nonce: same refusal.
        let out = s.handle(&hello(2.0, None, Some(1.0)));
        assert!(matches!(out, HandleOutcome::Replied(_)));
        assert!(!s.authenticated);

        // Empty nonce: same refusal (nonceMatches length guard).
        let out = s.handle(&hello(3.0, Some(""), Some(1.0)));
        assert!(matches!(out, HandleOutcome::Replied(_)));

        // A later valid auth succeeds — failed attempts did not poison it.
        let out = s.handle(&hello(4.0, Some("000102030405060708090a0b0c0d0e0f"), Some(1.0)));
        match out {
            HandleOutcome::Replied(r) => {
                let ReplyResult::Hello(h) = r.result.unwrap() else { panic!("expected hello result") };
                assert_eq!(h.protocol_version, 1);
                assert_eq!(h.build_version, "test-build");
                assert_eq!(h.pid, 4242);
            }
            _ => panic!("expected hello reply"),
        }
        assert!(s.authenticated && s.handshaked && !s.mismatched);
    }

    #[test]
    fn rpc06_mismatch_names_pid_and_client_version() {
        let mut s = session();
        let out = s.handle(&hello(1.0, Some("000102030405060708090a0b0c0d0e0f"), Some(2.0)));
        let HandleOutcome::Replied(r) = out else { panic!("expected reply") };
        let err = r.error.unwrap();
        assert_eq!(err.code, RpcErrorCode::ProtocolMismatch);
        // RPC-06: the `pid <digits>` text the client parser freezes.
        assert!(err.message.contains("pid 4242"), "{}", err.message);
        assert!(err.message.contains("client protocol 2"), "{}", err.message);
        assert!(s.mismatched && s.authenticated && !s.handshaked);

        // Missing client version renders "undefined".
        let mut s2 = session();
        let out = s2.handle(&hello(1.0, Some("000102030405060708090a0b0c0d0e0f"), None));
        let HandleOutcome::Replied(r) = out else { panic!("expected reply") };
        assert!(r.error.unwrap().message.contains("client protocol undefined"));
    }

    #[test]
    fn rpc03_stop_escape_hatch() {
        // Authenticated but NOT handshaked: vm.stop is served.
        let mut s = session();
        s.handle(&hello(1.0, Some("000102030405060708090a0b0c0d0e0f"), Some(1.0)));
        s.handshaked = false; // simulate pre-handshake stop
        let out = s.handle(&call(2.0, "vm.stop"));
        assert!(matches!(out, HandleOutcome::Invoke { .. }));

        // Mismatched + authenticated: vm.stop still served (never unkillable).
        let mut s = session();
        s.handle(&hello(1.0, Some("000102030405060708090a0b0c0d0e0f"), Some(2.0)));
        assert!(s.mismatched);
        let out = s.handle(&call(2.0, "vm.stop"));
        assert!(matches!(out, HandleOutcome::Invoke { .. }));
        // ...but other methods get protocol-mismatch.
        let out = s.handle(&call(3.0, "vm.get"));
        let HandleOutcome::Replied(r) = out else { panic!("expected reply") };
        assert_eq!(r.error.unwrap().code, RpcErrorCode::ProtocolMismatch);
    }

    #[test]
    fn cd01_bare_stop_reaches_unknown_method() {
        let mut s = session();
        s.handle(&hello(1.0, Some("000102030405060708090a0b0c0d0e0f"), Some(1.0)));
        // Bare "stop" passes the gates (isStop) but is not registered —
        // the caller's method lookup yields unknown-method. The policy model
        // surfaces it as Invoke; production dispatch (worker-main methods map)
        // has no "stop" key, so the reply is unknown-method.
        let out = s.handle(&call(2.0, "stop"));
        match out {
            HandleOutcome::Invoke { method, .. } => assert_eq!(method, "stop"),
            _ => panic!("bare stop must pass the gates"),
        }
        // And the reply the caller produces for an unregistered method:
        let reply = err_reply(2.0, RpcErrorCode::UnknownMethod, "unknown method 'stop'".to_string());
        assert_eq!(reply.error.unwrap().code, RpcErrorCode::UnknownMethod);
    }

    #[test]
    fn auth_gate_covers_stop_before_handshake() {
        // Unauthenticated: even vm.stop is refused (RPC-02).
        let mut s = session();
        let out = s.handle(&call(1.0, "vm.stop"));
        let HandleOutcome::Replied(r) = out else { panic!("expected reply") };
        assert_eq!(r.error.unwrap().code, RpcErrorCode::AuthRequired);
    }

    #[test]
    fn handshake_gate_order() {
        // No nonce required server: unauthenticated session can still handshake-gate.
        let mut s = ControlSession::new(None, PROTOCOL_VERSION, "b".to_string(), 1);
        let out = s.handle(&call(1.0, "vm.get"));
        let HandleOutcome::Replied(r) = out else { panic!("expected reply") };
        assert_eq!(r.error.unwrap().code, RpcErrorCode::HandshakeRequired);
        // hello (no nonce required) → handshaked.
        let out = s.handle(&hello(2.0, None, Some(1.0)));
        assert!(matches!(out, HandleOutcome::Replied(_)));
        assert!(s.handshaked);
        let out = s.handle(&call(3.0, "vm.get"));
        assert!(matches!(out, HandleOutcome::Invoke { .. }));
    }

    #[test]
    fn method_error_passthrough() {
        let reply = ControlSession::new(None, 1, "b".to_string(), 1).complete(
            5.0,
            Err("already running".to_string()),
        );
        let err = reply.error.unwrap();
        assert_eq!(err.code, RpcErrorCode::MethodError);
        assert_eq!(err.message, "already running");
    }

    #[test]
    fn nonce_never_rendered_in_debug() {
        // RS-08/CD-09: the nonce must not leak through Debug.
        let s = session();
        let rendered = format!("{:?}", s);
        assert!(!rendered.contains("000102030405060708090a0b0c0d0e0f"));
        assert!(rendered.contains("<redacted>"));
    }

    #[test]
    fn client_nonce_read() {
        assert_eq!(
            read_worker_nonce(r#"{"pid":1,"nonce":"abc123","startedAt":"x","protocolVersion":1}"#)
                .as_deref(),
            Some("abc123")
        );
        // Empty nonce → None (any nonempty string is accepted otherwise).
        assert_eq!(read_worker_nonce(r#"{"pid":1,"nonce":""}"#), None);
        // Missing/unparseable → None.
        assert_eq!(read_worker_nonce(r#"{"pid":1}"#), None);
        assert_eq!(read_worker_nonce("garbage"), None);
        // Non-string nonce → None.
        assert_eq!(read_worker_nonce(r#"{"nonce":42}"#), None);
    }

    #[test]
    fn client_pid_parse() {
        assert_eq!(
            parse_mismatch_pid("protocol mismatch: worker protocol 1 (build x, pid 4242), client protocol 2; only 'stop' is accepted — kill pid 4242 manually if stop cannot be reached"),
            Some(4242)
        );
        assert_eq!(parse_mismatch_pid("no pid here"), None);
        // First occurrence wins (TS regex is unanchored, first match).
        assert_eq!(parse_mismatch_pid("pid 7 then pid 9"), Some(7));
    }

    #[test]
    fn client_policy_escape_hatch() {
        let mut p = ClientPolicy::default();
        assert!(p.can_call("vm.get"));
        p.note_hello_failure(RpcErrorCode::ProtocolMismatch, "protocol mismatch: worker protocol 1 (build x, pid 99), client protocol 2");
        assert_eq!(p.protocol_mismatch_pid, Some(99));
        // Only the escape hatch survives the mismatch.
        assert!(p.can_call("vm.stop"));
        assert!(!p.can_call("vm.get"));
        assert!(!p.can_call("vm.start"));
        // Other hello failures do not poison the client.
        let mut p2 = ClientPolicy::default();
        p2.note_hello_failure(RpcErrorCode::AuthRequired, "authentication required");
        assert!(p2.protocol_mismatch_message.is_none());
        assert!(p2.can_call("vm.get"));
    }

    #[test]
    fn ct_eq_rejects_length_mismatch() {
        assert!(!ct_eq(b"abc", b"abcd"));
        assert!(ct_eq(b"abc", b"abc"));
        assert!(!ct_eq(b"abc", b"abd"));
    }
}