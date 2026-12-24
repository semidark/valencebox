//! vb-client — transport-independent VM client intent model.
//!
//! Mirrors the CLIENT side of `sandbox/src/core/client.ts` (`VmClient`:
//! probe → pidfile-nonce auth → `vm.hello` handshake → typed
//! `vm.get`/`vm.start`/`vm.stop`, the protocol-mismatch escape hatch,
//! attach/forward; `spawnWorker`/`spawnAndConnect`: worker argv, env
//! sanitization, startup retry) and the client role of
//! `sandbox/src/core/mux-rpc.ts` (`RpcClient`: request serialization,
//! single-line response reads, frozen error handling).
//!
//! The spawn target is the **native workerd binary** (`vb-workerd`): the
//! caller resolves the path and hands it to [`spawn::Spawn`]. The Node-era
//! `findNodeBinary` mirror stays in [`env`] (characterization-pinned) but is
//! unused by the spawn path.
//!
//! The wire codec, line decoder and session policy live in `vb-rpc`; this
//! crate is the pure consumer-side state machine over *injected* effects:
//!
//! * [`transport`] — `Connector`/`ControlConn`/`ByteStream`/`Clock` traits
//!   (no sockets, no processes, no timers of its own);
//! * [`env`] — worker-env sanitization and system-Node resolution as pure
//!   functions over injected env/executability observations;
//! * [`methods`] — typed decode of `vm.get`/`vm.start`/`vm.stop` results;
//! * [`client`] — the handshake/guard/escape-hatch state machine and the
//!   typed `ClientError`;
//! * [`spawn`] — worker argv construction and the spawn-and-retry loop.
//!
//! Contracts RPC-01..RPC-06 and CD-01 apply (`docs/rewrite/contracts.md`).
//! Real `worker.sock` transport, real process spawn, per-call timeout
//! enforcement and mux framing are deliberately out of this boundary.

#![forbid(unsafe_code)]

pub mod client;
pub mod env;
pub mod methods;
pub mod spawn;
pub mod transport;

pub use client::{
    ClientError, ClientState, ConnectOptions, ProtocolMismatch, VmClient,
};
pub use env::{
    resolve_node_binary, sanitize_worker_env, NO_SYSTEM_NODE_ERROR, WORKER_ENV_DENY,
};
pub use methods::{
    parse_vm_state, StartAck, StopAck, VmGetResult, METHOD_GET, METHOD_HELLO, METHOD_START,
    METHOD_STOP,
};
pub use spawn::{
    build_worker_argv, spawn_and_connect, Spawn, SpawnAndConnectOptions, SpawnedWorker,
    SpawnRequest, WorkerArgs, ATTEMPT_CONNECT_TIMEOUT_MS, DEFAULT_STARTUP_TIMEOUT_MS,
    LOG_TAIL_LINES, RETRY_INTERVAL_MS,
};
pub use transport::{
    ByteStream, Clock, ConnectRequest, Connector, ControlConn, TransportError,
};

#[cfg(test)]
mod tests;