//! Typed request/response codec for the `rpc` stream contract.
//!
//! Wire format (RPC-01): one request line in, one response line out, ids
//! correlate. The six error codes are frozen (RPC-03); malformed requests
//! fail with id `-1` and `bad-request` / "malformed rpc request"
//! (`mux-rpc.ts` `handleRequest`). Field order in serialized objects
//! mirrors the TS object-literal insertion order so byte fixtures stay
//! comparable (`JSON.stringify({ id, ok, result })` etc.).

use crate::json::{self, Value};

/// RPC protocol version (RPC-01). Bumped on any breaking wire change.
pub const PROTOCOL_VERSION: i64 = 1;

/// OPEN target for the RPC stream itself.
pub const RPC_TARGET: &str = "rpc";
/// OPEN target for the serial/pty console stream.
pub const ATTACH_TARGET: &str = "attach";

/// Namespaced OPEN target for a guest port bridge (TS `fwdTarget`).
pub fn fwd_target(guest_port: u16) -> String {
    format!("fwd:{guest_port}")
}

/// True for `fwd:<1..65535>` (TS `isFwdTarget`: `^fwd:(\d{1,5})$`, then
/// `Number(digits)` in 1..=65535). Six or more digits are rejected; leading
/// zeros are accepted only while the numeric value stays in range —
/// `fwd:00007` is valid, `fwd:00000` is not (`Number("00000")` is 0).
pub fn is_fwd_target(target: &str) -> bool {
    let Some(digits) = target.strip_prefix("fwd:") else {
        return false;
    };
    if digits.is_empty() || digits.len() > 5 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    match digits.parse::<u32>() {
        Ok(p) => (1..=65535).contains(&p),
        Err(_) => false,
    }
}

/// Guest port encoded in a `fwd:<port>` target (TS `fwdPort`); `None` when
/// the target is not a valid fwd target.
pub fn fwd_port(target: &str) -> Option<u16> {
    if !is_fwd_target(target) {
        return None;
    }
    target[4..].parse().ok()
}

/// The six frozen RPC error codes (RPC-03).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RpcErrorCode {
    ProtocolMismatch,
    HandshakeRequired,
    AuthRequired,
    UnknownMethod,
    BadRequest,
    MethodError,
}

impl RpcErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ProtocolMismatch => "protocol-mismatch",
            Self::HandshakeRequired => "handshake-required",
            Self::AuthRequired => "auth-required",
            Self::UnknownMethod => "unknown-method",
            Self::BadRequest => "bad-request",
            Self::MethodError => "method-error",
        }
    }

    /// Parse a wire code; unknown strings map to `method-error`, matching
    /// the client fallback `res.code || "method-error"` when `code` is a
    /// string the client does not recognize.
    pub fn from_wire(s: &str) -> Self {
        match s {
            "protocol-mismatch" => Self::ProtocolMismatch,
            "handshake-required" => Self::HandshakeRequired,
            "auth-required" => Self::AuthRequired,
            "unknown-method" => Self::UnknownMethod,
            "bad-request" => Self::BadRequest,
            _ => Self::MethodError,
        }
    }
}

/// A decoded request line. `params`/`op` are optional (TS omits the keys
/// entirely when undefined); `op` is an observability hint (design:
/// Per-VM observability) and must never affect policy.
#[derive(Clone, Debug, PartialEq)]
pub struct RpcRequest {
    pub id: f64,
    pub method: String,
    pub params: Option<Value>,
    pub op: Option<String>,
}

impl RpcRequest {
    /// `JSON.parse` + shape validation, mirroring `handleRequest`: the
    /// payload must be a non-null object with a string `method` and a
    /// numeric `id`. Anything else is a malformed request.
    pub fn parse(line: &str) -> Result<Self, ParseReject> {
        let parsed = json::parse(line).map_err(|_| ParseReject)?;
        let Value::Obj(_) = &parsed else {
            return Err(ParseReject);
        };
        let method = match parsed.get("method") {
            Some(Value::Str(s)) => s.clone(),
            _ => return Err(ParseReject),
        };
        let id = match parsed.get("id") {
            Some(v) if v.as_f64().is_some() => v.as_f64().expect("checked"),
            _ => return Err(ParseReject),
        };
        Ok(Self {
            id,
            method,
            params: parsed.get("params").cloned(),
            op: match parsed.get("op") {
                Some(Value::Str(s)) => Some(s.clone()),
                _ => None,
            },
        })
    }

    /// Client-side request serialization (TS `oneCall`: keys inserted as
    /// `id`, `method`, then `params`/`op` when defined).
    pub fn encode(id: f64, method: &str, params: Option<&Value>, op: Option<&str>) -> String {
        let mut fields = vec![
            ("id".to_string(), Value::Number(id)),
            ("method".to_string(), Value::Str(method.to_string())),
        ];
        if let Some(p) = params {
            fields.push(("params".to_string(), p.clone()));
        }
        if let Some(o) = op {
            fields.push(("op".to_string(), Value::Str(o.to_string())));
        }
        Value::Obj(fields).to_json()
    }
}

/// Marker for "this line is not a valid RPC request"; the caller answers
/// with id -1 / `bad-request` / "malformed rpc request".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParseReject;

/// A serialized response line.
#[derive(Clone, Debug, PartialEq)]
pub struct RpcResponse {
    pub id: f64,
    pub ok: bool,
    pub result: Option<Value>,
    pub code: Option<RpcErrorCode>,
    pub error: Option<String>,
}

impl RpcResponse {
    /// `okRes`: `{ id, ok: true, result? }` — the `result` key is omitted
    /// when the method returned undefined (TS `JSON.stringify` drops
    /// undefined values).
    pub fn ok(id: f64, result: Option<Value>) -> Self {
        Self { id, ok: true, result, code: None, error: None }
    }

    /// `errRes`: `{ id, ok: false, code, error }`.
    pub fn err(id: f64, code: RpcErrorCode, error: impl Into<String>) -> Self {
        Self { id, ok: false, result: None, code: Some(code), error: Some(error.into()) }
    }

    /// Serialize with the oracle's key order: `id, ok, result` on success;
    /// `id, ok, code, error` on failure.
    pub fn encode(&self) -> String {
        let mut fields = vec![
            ("id".to_string(), Value::Number(self.id)),
            ("ok".to_string(), Value::Bool(self.ok)),
        ];
        if self.ok {
            if let Some(r) = &self.result {
                fields.push(("result".to_string(), r.clone()));
            }
        } else {
            if let Some(c) = self.code {
                fields.push(("code".to_string(), Value::Str(c.as_str().to_string())));
            }
            if let Some(e) = &self.error {
                fields.push(("error".to_string(), Value::Str(e.clone())));
            }
        }
        Value::Obj(fields).to_json()
    }
}

/// Client-side error for a bad/failed response (TS `RpcError`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RpcClientError {
    pub code: RpcErrorCode,
    pub message: String,
}

/// Client-side response handling, mirroring `oneCall`'s post-read checks:
/// malformed JSON → `bad-request`; id mismatch → `bad-request`; `ok: false`
/// → the wire code (default `method-error`) and message (default "rpc
/// error"); success → the `result` value.
pub fn parse_client_response(method: &str, expected_id: f64, line: &str) -> Result<Value, RpcClientError> {
    let bad = |message: String| RpcClientError { code: RpcErrorCode::BadRequest, message };
    let parsed = json::parse(line).map_err(|_| bad(format!("malformed rpc response for '{method}'")))?;
    let id = match parsed.get("id").and_then(Value::as_f64) {
        Some(id) => id,
        None => {
            // TS `res.id !== id` is true for undefined; keep the same
            // observable behavior with a rendered placeholder.
            return Err(bad(format!(
                "rpc id mismatch for '{method}': sent {}, got undefined",
                json::format_number(expected_id)
            )));
        }
    };
    if id != expected_id {
        return Err(bad(format!(
            "rpc id mismatch for '{method}': sent {}, got {}",
            json::format_number(expected_id),
            json::format_number(id)
        )));
    }
    if !parsed.get("ok").and_then(Value::as_bool).unwrap_or(false) {
        let code = parsed
            .get("code")
            .and_then(Value::as_str)
            .map(RpcErrorCode::from_wire)
            .unwrap_or(RpcErrorCode::MethodError);
        let message = match parsed.get("error").and_then(Value::as_str) {
            Some(e) if !e.is_empty() => e.to_string(),
            _ => "rpc error".to_string(),
        };
        return Err(RpcClientError { code, message });
    }
    Ok(parsed.get("result").cloned().unwrap_or(Value::Null))
}

/// `vm.hello` params builder (TS `RpcClient.hello`): `protocolVersion` is
/// always the compiled-in version; `clientVersion`/`nonce` ride when given.
pub fn encode_hello_params(
    client_version: Option<&str>,
    nonce: Option<&str>,
) -> Value {
    let mut fields = vec![("protocolVersion".to_string(), Value::Number(PROTOCOL_VERSION as f64))];
    if let Some(cv) = client_version {
        fields.push(("clientVersion".to_string(), Value::Str(cv.to_string())));
    }
    if let Some(n) = nonce {
        fields.push(("nonce".to_string(), Value::Str(n.to_string())));
    }
    Value::Obj(fields)
}

/// `vm.hello` result decoder (TS `HelloResult`): tolerant — the server
/// owns this shape; missing fields decode as `None`.
pub fn decode_hello_result(value: &Value) -> HelloResult {
    HelloResult {
        protocol_version: value.get("protocolVersion").and_then(Value::as_f64),
        build_version: value.get("buildVersion").and_then(Value::as_str).map(str::to_string),
        pid: value.get("pid").and_then(Value::as_f64),
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct HelloResult {
    pub protocol_version: Option<f64>,
    pub build_version: Option<String>,
    pub pid: Option<f64>,
}