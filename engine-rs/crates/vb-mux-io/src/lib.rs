//! vb-mux-io — tokio socket transport for the mux channel, host role.
//!
//! Real-socket adapter behind the pure `vb-mux` codec/state machine: connects
//! to the QEMU chardev `SocketAddress` ([`Address`]: Unix socket on POSIX,
//! loopback TCP on win32), wires the established connection's byte stream
//! into [`MuxChannel::feed`]/[`MuxChannel::drain_out`] through bounded mpsc
//! queues and spawned tasks, forwards channel events to the caller, serves
//! the stream data plane (open/write/read/fin/reset), drives liveness ticks,
//! and re-establishes the session when it drops ("reconnect at least once"
//! per [`Retry`]).
//!
//! Transport-only by construction: framing, per-stream credit, liveness and
//! protocol state all stay in `vb-mux`; this crate moves bytes and calls the
//! state machine (`feed` for inbound, `drain_out` for outbound frames).
//! FIFO is preserved end-to-end: inbound socket chunks are fed in arrival
//! order, and outbound frames are written in emission order
//! ([`Transport::connect`] → [`Transport::open_stream`] /
//! [`Transport::stream_write`] / [`Transport::stream_read`]).
//!
//! Design constraints honored (RUST-STANDARDS.md): bounded queues and
//! backpressure (RS-05), deadlines on every command (RS-04), typed errors
//! (RS-06, [`Error`]) and no unsafe in host code (RS-07, crate-wide
//! `#![forbid(unsafe_code)]`; mio/socket2/libc/windows-link are
//! dependency-level inventory). tokio 1.55.0 is the spike-approved pin
//! (docs/rewrite/spike-dependencies.md §3.1/§9); the feature set is the
//! minimal one this adapter exercises (see Cargo.toml header).
//!
//! Not implemented here (separate work items per vb-mux and the rewrite
//! plan): real-chardev integration against a live QEMU and byte-level
//! interoperability against the frozen `guest-mux` daemon (spike §10.4) —
//! this crate ships loopback-only tests with a real `vb-mux` guest-role peer.

#![forbid(unsafe_code)]

mod address;
mod error;
mod transport;

pub use address::{Address, Socket};
pub use error::Error;
pub use transport::{Retry, SessionEnd, Transport, TransportEvent, TransportOptions};

#[cfg(test)]
mod tests;
