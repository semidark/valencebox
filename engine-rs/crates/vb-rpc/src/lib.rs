//! vb-rpc — transport-independent control-plane RPC codec + session policy.
//!
//! Mirrors `sandbox/src/core/mux-rpc.ts` and the RPC contracts in
//! `docs/rewrite/contracts.md` (RPC-01..RPC-06, CD-01):
//!
//! * [`codec`] — typed NDJSON request/response codec: the six frozen error
//!   codes, malformed-request rejection (id -1), client-side response
//!   validation (id correlation, error fallbacks), `vm.hello` params/result.
//! * [`line`] — NDJSON line decoder with the oracle's 1 MiB cap measured in
//!   UTF-16 code units (JS string length semantics), cap checked before the
//!   newline scan.
//! * [`session`] — the per-connection policy state machine: nonce auth
//!   before version disclosure, handshake gating, the authenticated
//!   `vm.stop` escape hatch pre-handshake and post-mismatch, mismatch
//!   guidance text, and non-`rpc` target gating.
//! * [`json`] — the minimal zero-dependency JSON codec the wire format needs.
//!
//! This crate is deliberately transport-free: no sockets, no mux framing,
//! no process model. Real worker interop (socket transport, pidfile nonce
//! publication, mux stream lifecycle) lives outside this boundary.
//!
//! OPEN target namespacing lives here too: `rpc`, `attach`, and
//! `fwd:<1..65535>` (see [`is_fwd_target`], [`fwd_target`], [`fwd_port`]).

#![forbid(unsafe_code)]

pub mod codec;
pub mod json;
pub mod line;
pub mod session;

pub use codec::{
    fwd_port, fwd_target, is_fwd_target, parse_client_response, HelloResult, ParseReject, RpcClientError,
    RpcErrorCode, RpcRequest, RpcResponse, ATTACH_TARGET, PROTOCOL_VERSION, RPC_TARGET,
};
pub use line::{Feed, LineDecoder, MAX_REQUEST_LINE};
pub use session::{client_hello_params, RpcServer, RpcSession, ServerConfig};

#[cfg(test)]
mod tests;