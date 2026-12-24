//! Typed decode of the worker's method results and the frozen method names.
//!
//! The oracle casts RPC results unchecked (`client.ts:255-268`:
//! `(await this.rpc.call("vm.get")) as VmGetResult`); this crate makes the
//! shapes explicit so a misbehaving worker surfaces as a typed
//! `ClientError::UnexpectedResult` instead of a silent misuse.

use vb_model::domain::{FailureKind, StopReason, VmState};
use vb_rpc::json::Value;
use vb_transform::state::VmStatus;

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

/// One structured, non-fatal VM condition (`VmCondition` in
/// `vm-instance.ts`), carried on `vm.get` so `vb ls` and the UI print the
/// same shape. Bounded server-side (oldest dropped past the cap); never
/// fatal by contract.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Condition {
    /// Stable short identifier (e.g. `port-forward-bind`).
    pub name: String,
    /// Optional machine code.
    pub code: Option<String>,
    /// Human-readable message.
    pub message: String,
}

/// Per-host octet totals from the proxy counters (`EgressProxy#getStats`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostTraffic {
    pub host: String,
    pub in_bytes: u64,
    pub out_bytes: u64,
}

/// Proxy counter sample (`egressStats`, oracle `proxy.getStats()`): live
/// connection count plus per-host octet totals. Counters, not complete
/// resource accounting (oracle source caveat).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EgressStats {
    pub active_connections: u64,
    pub hosts: Vec<HostTraffic>,
}

/// Worker self-stats (`selfStats`): RSS/fd are null-able, the stream
/// counters are plain integers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SelfStats {
    pub rss_mb: Option<u64>,
    pub fd_count: Option<u64>,
    pub mux_streams: u64,
    pub proxy_connections: u64,
}

/// Result shape of the `vm.get` RPC (`client.ts:142-145`): the worker-derived
/// `VmStatus` (`worker-main.ts` `vmGet` returns `deriveState(...)` — a
/// `state.ts` VmStatus **object**, not a bare string — as `state`) plus the
/// status detail object.
#[derive(Clone, Debug, PartialEq)]
pub struct VmGetResult {
    pub state: VmStatus,
    /// Raw `status` object, preserved verbatim so callers that render it
    /// directly (and tests asserting `status.to_json()`) stay intact.
    pub status: Value,
    /// `status.egressStats` (proxy counters; M7). `None` when absent or
    /// malformed — the field is optional (pre-M7 workers omit it) and must
    /// never turn a `vm.get` into an error.
    pub egress_stats: Option<EgressStats>,
    /// `status.conditions` (M7): decoded defensively — malformed elements
    /// are skipped, a missing/foreign `conditions` yields `[]`.
    pub conditions: Vec<Condition>,
    /// `status.selfStats` (M7): defaults when absent or malformed. The
    /// oracle always sends it, but old workers may not — never an error.
    pub self_stats: SelfStats,
}

/// A `status.egressStats` sample → typed counters; `None` on an absent or
/// malformed object.
fn decode_egress_stats(value: &Value) -> Option<EgressStats> {
    let active_connections = value.get("activeConnections").and_then(Value::as_f64)?;
    let mut hosts = Vec::new();
    if let Some(Value::Obj(entries)) = value.get("hosts") {
        for (host, traffic) in entries {
            hosts.push(HostTraffic {
                host: host.clone(),
                in_bytes: traffic
                    .get("in")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0) as u64,
                out_bytes: traffic
                    .get("out")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0) as u64,
            });
        }
    }
    Some(EgressStats {
        active_connections: active_connections as u64,
        hosts,
    })
}

/// One `status.conditions` element → typed; `None` when the element does not
/// carry a `name` string.
fn decode_condition(value: &Value) -> Option<Condition> {
    let name = value.get("name")?.as_str()?.to_string();
    let code = value.get("code").and_then(Value::as_str).map(str::to_string);
    let message = value
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    Some(Condition { name, code, message })
}

/// A `status.selfStats` object → typed; `None` when the value is not an
/// object (fall back to [`SelfStats::default`]).
fn decode_self_stats(value: &Value) -> Option<SelfStats> {
    if !matches!(value, Value::Obj(_)) {
        return None;
    }
    let as_u64 = |key: &str| value.get(key).and_then(Value::as_f64).map(|n| n as u64);
    Some(SelfStats {
        rss_mb: as_u64("rssMb"),
        fd_count: as_u64("fdCount"),
        mux_streams: as_u64("muxStreams").unwrap_or(0),
        proxy_connections: as_u64("proxyConnections").unwrap_or(0),
    })
}

impl VmGetResult {
    /// Decode a `vm.get` result; `Err(got_json)` when the shape or the
    /// state string is not what the worker contract promises (the `state`
    /// key must be an object whose own `state` string is a known `VmState`).
    /// A missing `status` decodes as `Value::Null` (the oracle's unchecked
    /// cast would yield `undefined`).
    ///
    /// Documented deviation from the oracle: the TS client passes the
    /// VmStatus through unchecked, so an unknown `reason`/`failure` string
    /// would survive to the UI there. Our domain enums are closed, so an
    /// unknown `reason`/`failure` string (or a non-numeric `exitCode`)
    /// decodes as `None` instead of erroring — the state itself stays
    /// strict.
    pub fn decode(value: &Value) -> Result<Self, String> {
        let got = value.to_json();
        let Value::Obj(_) = value else {
            return Err(got);
        };
        let status_obj = value
            .get("state")
            .filter(|v| matches!(v, Value::Obj(_)))
            .ok_or_else(|| got.clone())?;
        let state = status_obj
            .get("state")
            .and_then(Value::as_str)
            .and_then(parse_vm_state)
            .ok_or_else(|| got.clone())?;
        let reason = status_obj
            .get("reason")
            .and_then(Value::as_str)
            .and_then(StopReason::parse);
        let failure = status_obj
            .get("failure")
            .and_then(Value::as_str)
            .and_then(FailureKind::parse);
        let exit_code = status_obj.get("exitCode").and_then(Value::as_f64);
        let status = value.get("status").cloned().unwrap_or(Value::Null);
        // M7: the new `status` fields (`egressStats`, `conditions`,
        // `selfStats`) are optional on the wire and decoded defensively —
        // a pre-M7 worker or a malformed value never makes `vm.get` fail.
        let egress_stats = status.get("egressStats").and_then(decode_egress_stats);
        let conditions = match status.get("conditions") {
            Some(Value::Arr(items)) => items.iter().filter_map(decode_condition).collect(),
            _ => Vec::new(),
        };
        let self_stats = status
            .get("selfStats")
            .and_then(decode_self_stats)
            .unwrap_or_default();
        Ok(Self {
            state: VmStatus {
                state,
                reason,
                failure,
                exit_code,
            },
            status,
            egress_stats,
            conditions,
            self_stats,
        })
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