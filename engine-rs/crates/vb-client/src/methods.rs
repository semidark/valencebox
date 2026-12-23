//! Typed decode of the worker's method results and the frozen method names.
//!
//! The oracle casts RPC results unchecked (`client.ts:255-268`:
//! `(await this.rpc.call("vm.get")) as VmGetResult`); this crate makes the
//! shapes explicit so a misbehaving worker surfaces as a typed
//! `ClientError::UnexpectedResult` instead of a silent misuse.

use vb_model::domain::VmState;
use vb_rpc::json::Value;

/// Frozen method names the client invokes (`worker-main.ts` registry).
pub const METHOD_HELLO: &str = "vm.hello";
pub const METHOD_GET: &str = "vm.get";
pub const METHOD_START: &str = "vm.start";
pub const METHOD_STOP: &str = "vm.stop";

/// Parse a derived VM state string (`state.ts` VmState). `vb-model` only
/// provides `as_str` (the wire direction), so the client-side parse lives
/// here.
pub fn parse_vm_state(s: &str) -> Option<VmState> {
    match s {
        "starting" => Some(VmState::Starting),
        "running" => Some(VmState::Running),
        "stopping" => Some(VmState::Stopping),
        "stopped" => Some(VmState::Stopped),
        "orphaned" => Some(VmState::Orphaned),
        "failed" => Some(VmState::Failed),
        _ => None,
    }
}

/// Result shape of the `vm.get` RPC (`client.ts:142-145`): worker-derived
/// state plus the status detail object.
#[derive(Clone, Debug, PartialEq)]
pub struct VmGetResult {
    pub state: VmState,
    pub status: Value,
}

impl VmGetResult {
    /// Decode a `vm.get` result; `Err(got_json)` when the shape or the
    /// state string is not what the worker contract promises. A missing
    /// `status` decodes as `Value::Null` (the oracle's unchecked cast would
    /// yield `undefined`).
    pub fn decode(value: &Value) -> Result<Self, String> {
        let got = value.to_json();
        let Value::Obj(_) = value else {
            return Err(got);
        };
        let state = value
            .get("state")
            .and_then(Value::as_str)
            .and_then(parse_vm_state)
            .ok_or(got)?;
        let status = value.get("status").cloned().unwrap_or(Value::Null);
        Ok(Self { state, status })
    }
}

/// `vm.start` acknowledgement. The worker answers the literal string
/// `"starting"` (`worker-main.ts`); anything else is a contract violation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartAck {
    Starting,
}

impl StartAck {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
        }
    }

    /// Decode; `Err(got_json)` unless the result is the string `"starting"`.
    pub fn decode(value: &Value) -> Result<Self, String> {
        if value.as_str() == Some("starting") {
            Ok(Self::Starting)
        } else {
            Err(value.to_json())
        }
    }
}

/// `vm.stop` acknowledgement — the escape hatch's success signal. The
/// worker answers the literal string `"stopping"`; anything else is a
/// contract violation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopAck {
    Stopping,
}

impl StopAck {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stopping => "stopping",
        }
    }

    /// Decode; `Err(got_json)` unless the result is the string `"stopping"`.
    pub fn decode(value: &Value) -> Result<Self, String> {
        if value.as_str() == Some("stopping") {
            Ok(Self::Stopping)
        } else {
            Err(value.to_json())
        }
    }
}