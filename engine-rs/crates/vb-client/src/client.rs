//! The client state machine: connect + handshake, guard, the
//! protocol-mismatch escape hatch, typed calls, close gating.
//!
//! Mirrors `client.ts` `VmClient` (:183-290) over injected transports:
//!
//! * `connect` opens the `rpc` stream, performs `vm.hello` (pidfile-nonce
//!   auth happens *server-side* first — the client only presents the
//!   nonce), and on `protocol-mismatch` keeps the connection alive in the
//!   `Mismatched` state instead of tearing it down;
//! * `get`/`start`/`attach`/`forward` are guarded (refused while
//!   mismatched); `stop` is the escape hatch and is **never** guarded
//!   (:265-268);
//! * every RPC is one `rpc` stream: write the request line, half-close,
//!   read exactly one response line, destroy the stream (`mux-rpc.ts`
//!   `oneCall` :352-380);
//! * ids count up from 1 per connection; a fresh client restarts at 1.

use std::fmt;

use vb_rpc::codec::{
    encode_hello_params, fwd_target, parse_client_response, RpcClientError, RpcErrorCode,
    RpcRequest, RPC_TARGET,
};
use vb_rpc::json::Value;
use vb_rpc::line::{Feed, LineDecoder};
use vb_rpc::ATTACH_TARGET;

use crate::methods::{StartAck, StopAck, VmGetResult, METHOD_GET, METHOD_HELLO, METHOD_START, METHOD_STOP};
use crate::transport::{ByteStream, ControlConn, TransportError};

/// Read-buffer size for response reads; the oracle accumulates chunks of
/// arbitrary size, the framing is identical.
const READ_CHUNK: usize = 8192;

/// What `vm.hello` refused with when versions disagree (RPC-06).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProtocolMismatch {
    /// The server's message verbatim (it names the worker pid).
    pub message: String,
    /// The pid parsed out of `pid <digits>` — the manual-kill fallback the
    /// message advertises; `None` when the text carries no parseable pid.
    pub pid: Option<u32>,
}

impl fmt::Display for ProtocolMismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

/// Post-handshake session state (`mux-rpc.ts` RpcSession, client view).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClientState {
    /// `vm.hello` succeeded; all methods are live.
    Connected,
    /// Version mismatch: only the `stop` escape hatch remains.
    Mismatched,
}

/// Typed client failure. Variants mirror the oracle's throw sites:
/// transport errors and `RpcError` pass through verbatim; mismatch becomes
/// a typed guard refusal; shape violations become `UnexpectedResult`.
#[derive(Clone, Debug, PartialEq)]
pub enum ClientError {
    /// A connector/stream failure (`TransportError` Display carries the
    /// oracle's socket messages).
    Transport(TransportError),
    /// A server refusal or a malformed/mis-correlated response line.
    Rpc(RpcClientError),
    /// The session is mismatched and this method is guarded.
    ProtocolMismatch(ProtocolMismatch),
    /// The worker answered, but not with the contract's shape.
    UnexpectedResult { method: String, got: String },
    /// The client is closed; every method refuses.
    Closed,
    /// Worker process launch failed (oracle: "failed to spawn worker").
    Spawn(String),
    /// The startup retry window elapsed; carries the last transport error
    /// and the tail of `worker.log` (oracle `spawnAndConnect` :316-318).
    WorkerDidNotComeUp { last_error: String, log_tail: String },
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transport(e) => write!(f, "{e}"),
            // The oracle's RpcError *is* its message; the code is a field.
            Self::Rpc(e) => f.write_str(&e.message),
            Self::ProtocolMismatch(m) => write!(f, "{m}"),
            Self::UnexpectedResult { method, got } => {
                write!(f, "unexpected result for '{method}': {got}")
            }
            Self::Closed => f.write_str("client is closed"),
            Self::Spawn(msg) => f.write_str(msg),
            Self::WorkerDidNotComeUp {
                last_error,
                log_tail,
            } => write!(
                f,
                "worker did not come up: {last_error}\n--- worker.log tail ---\n{log_tail}"
            ),
        }
    }
}

impl std::error::Error for ClientError {}

/// Options for [`VmClient::connect`].
///
/// The oracle reads the pidfile nonce *inside* connect (`client.ts:230`);
/// here file reads are injected effects, so the caller (or `spawn_and_connect`
/// via `Spawn::read_pidfile`) supplies the nonce. The connect budget rides
/// on the transport's `ConnectRequest` instead.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConnectOptions {
    /// Reported to the worker as `clientVersion` (informational).
    pub build_version: Option<String>,
    /// The worker pidfile nonce (access boundary; `read_worker_nonce` of
    /// the pidfile JSON). `None` when the pidfile is missing/unparseable —
    /// the server's `auth-required` then answers, not a local error.
    pub nonce: Option<String>,
    /// Operation id stamped onto every RPC of this session
    /// (`mux-rpc.ts` RpcClient.op; observability only).
    pub op: Option<String>,
}

/// A connected control session. A protocol-version mismatch does NOT kill
/// the connection: `stop()` stays available (the design's escape hatch),
/// while every other call is refused with the actionable mismatch error
/// naming the pid.
pub struct VmClient {
    conn: Box<dyn ControlConn>,
    state: ClientState,
    mismatch: Option<ProtocolMismatch>,
    /// Next request id; starts at 1 per connection (oracle `nextId = 1`).
    next_id: f64,
    op: Option<String>,
    closed: bool,
}

impl fmt::Debug for VmClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VmClient")
            .field("state", &self.state)
            .field("mismatch", &self.mismatch)
            .field("next_id", &self.next_id)
            .field("op", &self.op)
            .field("closed", &self.closed)
            .finish_non_exhaustive()
    }
}

impl VmClient {
    /// Connect + handshake. `conn` must already be established (the
    /// transport's job); this performs the `vm.hello` exchange and applies
    /// the mismatch rules. Non-mismatch handshake failures close the
    /// connection and propagate (oracle `client.ts:234-243`).
    pub fn connect(conn: Box<dyn ControlConn>, opts: ConnectOptions) -> Result<Self, ClientError> {
        let mut client = Self {
            conn,
            state: ClientState::Connected,
            mismatch: None,
            next_id: 1.0,
            op: opts.op,
            closed: false,
        };
        let params = encode_hello_params(opts.build_version.as_deref(), opts.nonce.as_deref());
        match client.one_call(METHOD_HELLO, Some(&params)) {
            // The oracle discards the handshake result (the server owns the
            // shape; `vb_rpc::codec::decode_hello_result` decodes it for
            // callers that care).
            Ok(_result) => Ok(client),
            Err(ClientError::Rpc(err)) if err.code == RpcErrorCode::ProtocolMismatch => {
                // Escape hatch: keep the session alive, record the refusal.
                client.mismatch = Some(ProtocolMismatch {
                    message: err.message.clone(),
                    pid: parse_mismatch_pid(&err.message),
                });
                client.state = ClientState::Mismatched;
                Ok(client)
            }
            Err(err) => {
                client.conn.close();
                Err(err)
            }
        }
    }

    /// The recorded mismatch refusal, when the handshake hit a version
    /// mismatch.
    pub fn protocol_mismatch(&self) -> Option<&ProtocolMismatch> {
        self.mismatch.as_ref()
    }

    /// Current session state.
    pub fn state(&self) -> ClientState {
        self.state
    }

    /// True after [`VmClient::close`].
    pub fn is_closed(&self) -> bool {
        self.closed
    }

    /// Refuse guarded methods while mismatched (oracle `guard()` :247-249).
    fn guard(&self) -> Result<(), ClientError> {
        if self.closed {
            return Err(ClientError::Closed);
        }
        match &self.mismatch {
            Some(m) => Err(ClientError::ProtocolMismatch(m.clone())),
            None => Ok(()),
        }
    }

    /// `vm.get`: worker-derived state + status detail. Guarded.
    pub fn get(&mut self) -> Result<VmGetResult, ClientError> {
        self.guard()?;
        let value = self.one_call(METHOD_GET, None)?;
        VmGetResult::decode(&value).map_err(|got| ClientError::UnexpectedResult {
            method: METHOD_GET.to_string(),
            got,
        })
    }

    /// `vm.start`: answers `"starting"`. Guarded.
    pub fn start(&mut self) -> Result<StartAck, ClientError> {
        self.guard()?;
        let value = self.one_call(METHOD_START, None)?;
        StartAck::decode(&value).map_err(|got| ClientError::UnexpectedResult {
            method: METHOD_START.to_string(),
            got,
        })
    }

    /// `vm.stop`: answers `"stopping"`. **Always permitted** — even on
    /// protocol mismatch (the escape hatch, `client.ts:265-268`).
    pub fn stop(&mut self) -> Result<StopAck, ClientError> {
        if self.closed {
            return Err(ClientError::Closed);
        }
        let value = self.one_call(METHOD_STOP, None)?;
        StopAck::decode(&value).map_err(|got| ClientError::UnexpectedResult {
            method: METHOD_STOP.to_string(),
            got,
        })
    }

    /// Serial console bridge stream (caller pipes it to a terminal).
    /// Guarded.
    pub fn attach(&mut self) -> Result<Box<dyn ByteStream>, ClientError> {
        self.guard()?;
        self.conn.open_stream(ATTACH_TARGET).map_err(ClientError::Transport)
    }

    /// Bridge stream to a guest forwarded port (`fwd:<guest-port>`).
    /// Guarded.
    pub fn forward(&mut self, guest_port: u16) -> Result<Box<dyn ByteStream>, ClientError> {
        self.guard()?;
        self.conn
            .open_stream(&fwd_target(guest_port))
            .map_err(ClientError::Transport)
    }

    /// Tear the session down (oracle `close()`: channel disconnect +
    /// socket destroy). Idempotent; subsequent calls refuse with `Closed`.
    pub fn close(&mut self) {
        if !self.closed {
            self.closed = true;
            self.conn.close();
        }
    }

    /// One unary call: open an `rpc` stream, write the request line,
    /// half-close, read the single response line, destroy the stream.
    fn one_call(&mut self, method: &str, params: Option<&Value>) -> Result<Value, ClientError> {
        if self.closed {
            return Err(ClientError::Closed);
        }
        let id = self.next_id;
        self.next_id += 1.0;
        let mut stream = self.conn.open_stream(RPC_TARGET).map_err(ClientError::Transport)?;
        let result = self.exchange(&mut *stream, id, method, params);
        stream.close();
        result
    }

    /// Write + half-close + read one response line + parse it. Split out so
    /// the stream is always destroyed by the caller exactly once.
    fn exchange(
        &self,
        stream: &mut dyn ByteStream,
        id: f64,
        method: &str,
        params: Option<&Value>,
    ) -> Result<Value, ClientError> {
        let req = RpcRequest::encode(id, method, params, self.op.as_deref());
        let mut line = req.into_bytes();
        line.push(b'\n');
        stream.write_all(&line).map_err(ClientError::Transport)?;
        stream.half_close().map_err(ClientError::Transport)?;
        let response = read_response_line(stream)?;
        parse_client_response(method, id, &response).map_err(ClientError::Rpc)
    }
}

/// Read exactly one response line off the stream (oracle `readResponseLine`
/// :382-421, minus the timer — budgets are transport concerns here):
/// EOF → `method-error`/"rpc stream closed without response"; over the
/// 1 MiB UTF-16 line cap → `bad-request`/"rpc response too large".
fn read_response_line(stream: &mut dyn ByteStream) -> Result<String, ClientError> {
    let mut decoder = LineDecoder::new();
    let mut buf = [0u8; READ_CHUNK];
    loop {
        let n = stream.read(&mut buf).map_err(ClientError::Transport)?;
        if n == 0 {
            return Err(ClientError::Rpc(RpcClientError {
                code: RpcErrorCode::MethodError,
                message: "rpc stream closed without response".to_string(),
            }));
        }
        match decoder.feed(&buf[..n]) {
            Feed::Line(line) => return Ok(line),
            Feed::TooLarge => {
                return Err(ClientError::Rpc(RpcClientError {
                    code: RpcErrorCode::BadRequest,
                    message: "rpc response too large".to_string(),
                }))
            }
            Feed::Partial => {}
        }
    }
}

/// `client.ts:237-238`: the mismatched-worker pid parse, `/pid (\d+)/`.
/// Returns the first run of digits following the literal `pid ` — the text
/// RPC-06 freezes so the client can name the manual-kill fallback. (Re-
/// created locally; the `vb-worker` copy is server-side reference only and
/// this crate must not depend on it.)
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

/// Bounded digits-only parse; overflowing runs return `None` (u32 covers
/// realistic pids).
fn parse_u32_digits(s: &str) -> Option<u32> {
    let mut acc: u64 = 0;
    for b in s.bytes() {
        acc = acc.checked_mul(10)?.checked_add(u64::from(b - b'0'))?;
        if acc > u32::MAX as u64 {
            return None;
        }
    }
    Some(acc as u32)
}

/// `client.ts:168-172` `readWorkerNonce`: the pidfile JSON's `nonce` when
/// it is a **non-empty string**; `None` when the pidfile is missing,
/// unparseable, or the nonce is absent/empty/non-string. The handshake then
/// fails with the server's `auth-required` (the client never invents a
/// nonce). `pidfile_json` is the raw pidfile text (`Spawn::read_pidfile`).
pub fn read_worker_nonce(pidfile_json: &str) -> Option<String> {
    let value = vb_rpc::json::parse(pidfile_json).ok()?;
    let nonce = value.get("nonce").and_then(Value::as_str)?;
    if nonce.is_empty() {
        None
    } else {
        Some(nonce.to_string())
    }
}