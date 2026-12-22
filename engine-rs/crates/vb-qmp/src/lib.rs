//! ValenceBox QMP protocol/session model (M2, PLAN.md "protocols and
//! lightweight client": QMP encoding/decoding with transport-independent
//! semantics).
//!
//! This crate is the transport-independent core of the TS `QmpClient`
//! (`sandbox/src/core/qmp.ts`): NDJSON chunk framing, tolerant line parsing
//! via the `vb-model` JSON parser, QMP greeting/event precedence, one
//! in-flight command with a FIFO queue, exact-string id correlation, the
//! `QMP error: <class> — <desc>` formatting, and timeout/disconnect rejection
//! of all outstanding work. The behavioral oracle for the failure cases is
//! `sandbox/test/shutdown.test.ts` (`testQmpFailures`).
//!
//! Hard constraints (enforced):
//!   - `#![no_std]` + alloc-only: no sockets, filesystem, environment,
//!     process spawning, GUI, threads, or async runtime are reachable —
//!     the transport and the clock are owned by the caller (RS-02).
//!   - `#![forbid(unsafe_code)]`, re-enforced at workspace level via
//!     `[workspace.lints.rust]` (RS-07).
//!   - One direct dependency: `vb-model` (path). No third-party crates.
//!
//! See [`session`] for the state machine and [`wire`] for request/response
//! encoding helpers.
#![no_std]
#![forbid(unsafe_code)]
extern crate alloc;

pub mod session;
pub mod wire;
