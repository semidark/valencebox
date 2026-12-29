//! vb-rpc-io — the real control-plane RPC server over `worker.sock`
//! (host side), wiring `vb-rpc`'s transport-free `RpcServer` model to live
//! connections.
//!
//! Mirrors `sandbox/src/core/worker-main.ts` `serveConnection` (:501-521)
//! and the stream semantics of `sandbox/src/core/mux-rpc.ts`:
//!
//! * [`ControlServer`] owns the bound [`tokio::net::UnixListener`] the
//!   caller (vb-workerd) created as part of its worker lock. Each accepted
//!   connection gets a fresh `vb-mux` [`vb_mux::MuxChannel`] in the **host**
//!   role (the worker owns PING/PONG liveness) plus one
//!   [`vb_rpc::RpcServer`] session — nonce-before-version gating, the
//!   `vm.stop` escape hatch and the mismatch guidance all come from
//!   `vb-rpc` unchanged.
//! * One RPC = one `rpc` stream: a single NDJSON request line in, one
//!   response line out, FIN (the oracle's `handled` latch via
//!   [`vb_rpc::LineDecoder`]).
//! * `attach` and `fwd:<port>` OPEN targets are gated on the session state
//!   (mismatch → mismatch message; no handshake → handshake-required) and
//!   then delegated to the caller's `on_stream` callback as a duplex
//!   [`StreamHandle`] to bridge. A typical `fwd:<port>` bridge dials the
//!   guest tunnel with `vb-mux-io`'s `Transport` and pipes
//!   bytes both ways — that composition is the caller's (vb-workerd's)
//!   job; this crate only owns the accept side:
//!
//!   ```text
//!   client ── worker.sock ──▶ ControlServer ──▶ on_stream("fwd:22", handle)
//!                                                 │  handle.read()/write()
//!                                                 ▼
//!                                   vb_mux_io::Transport (guest tunnel)
//!   ```
//!
//! Threading: `vb_mux::MuxChannel` is `!Send`, so — exactly like
//! `vb-mux-io` — the accept loop and every connection pump run on dedicated
//! OS threads with current-thread tokio runtimes. All queues are bounded
//! (RS-05), every bridge command reply rides a deadline (RS-04), failures
//! are typed (RS-06) and the crate is `#![forbid(unsafe_code)]` (RS-07).
//!
//! Per-connection error isolation: a socket error, mux protocol error,
//! liveness timeout or even a panic inside one connection's bridge task
//! tears down only that connection; the accept loop and other connections
//! are unaffected.
//!
//! Graceful shutdown ([`ControlServerHandle::shutdown`]): stop accepting
//! (drop the listener), ask every live connection to flush queued frames
//! and close, and wait up to a caller-supplied deadline. Connections that
//! outlive the deadline are reported as [`Error::DrainTimeout`] and
//! abandoned (safe Rust cannot kill a thread; they end when their peer
//! goes away or mux liveness drops them).
//!
//! win32: the TS oracle serves this protocol over named pipes on Windows
//! (`worker.sock` maps to `\\.\pipe\valencebox-<scope16>-<name>`).
//! [`PipeServerThread`] (cfg `windows`, `pipe.rs`) is the win32 transport:
//! the first pipe instance is the per-VM lock, every connection shares the
//! pipe thread's current-thread runtime (a named-pipe handle binds one I/O
//! driver for life — see the module docs for why), and shutdown keeps the
//! exact [`ControlServerHandle`] contract of the POSIX path.

#![forbid(unsafe_code)]

mod connection;
mod error;
mod methods;
#[cfg(windows)]
mod pipe;
mod server;
mod stream;

pub use connection::{
    OnRequestFn, StreamClaimFn, StreamDoneFn, StreamFuture, StreamGateFn, StreamHandlerFn,
};
pub use error::{Error, StreamError};
pub use methods::{FnRegistry, MethodRegistry};
#[cfg(windows)]
pub use pipe::PipeServerThread;
#[cfg(unix)]
pub use server::ControlServer;
pub use server::{ControlServerHandle, ControlServerOptions};
pub use stream::{StreamHandle, StreamReceiver, StreamSender};

#[cfg(test)]
mod tests;
