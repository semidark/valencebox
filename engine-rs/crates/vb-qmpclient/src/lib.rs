//! ValenceBox QMP client connection machine (transport-independent), layered
//! on the [`vb_qmp::session`] state machine.
//!
//! Behavioral oracle: `sandbox/src/core/qmp.ts` (`QmpClient`) — specifically
//! `connectRetry` (:35-53: deadline-bounded retry loop with 200 ms capped
//! backoff and generation guards), `tryConnect` (:55-71: socket replacement +
//! greeting timer), `cleanup` (:73-90), `disconnect` (:102-105), `execute`
//! (:107-128: single in-flight + FIFO queue + timeout invalidation) and the
//! balloon helpers (:92-100: MB→bytes conversion). The protocol semantics
//! themselves (framing, id correlation, greeting precedence, teardown
//! rejection order) live in `vb-qmp` and are NOT duplicated here; this crate
//! adds the client-facing layer that state machine deliberately leaves to its
//! caller:
//!
//! * [`transport`] — the injected [`Transport`] trait (connect/read/write/
//!   close; no real sockets) and [`TransportError`].
//! * [`client`] — [`QmpClient`]: deadline-bounded connect retry with capped
//!   backoff, generation/replacement semantics, greeting wait with timeout,
//!   [`QmpClient::submit`] (delegating to `vb-qmp`), per-command timeout →
//!   connection invalidation, balloon helpers, and disconnect/reconnect.
//!
//! Caller-driven contract (same posture as `vb-qmp`): no async runtime, no
//! threads, no timers — the caller owns the transport and the clock and drives
//! the machine with [`QmpClient::pump`](client::QmpClient::pump) (one pump =
//! one clock tick: retry-loop progress, transport reads, deadline checks).
//! The real chardev/QMP-socket adapter implements [`Transport`] and supplies
//! the clock; it is deliberately not part of this crate.
//!
//! Hard constraints (enforced):
//!   - `#![no_std]` + alloc-only: no sockets, filesystem, environment,
//!     process spawning, GUI, threads, or async runtime are reachable.
//!   - `#![forbid(unsafe_code)]`.
//!   - Two direct dependencies, both paths: `vb-model` (JSON value model) and
//!     `vb-qmp` (session state machine). No third-party crates.
#![no_std]
#![forbid(unsafe_code)]
extern crate alloc;

pub mod client;
pub mod transport;

pub use client::{
    balloon_actual_bytes, ClientConfig, ClientEvent, ClientPhase, QmpClient,
};
pub use transport::{Transport, TransportError};