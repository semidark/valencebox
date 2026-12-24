//! Injected transport effects: connector, control connection, byte stream
//! and clock.
//!
//! The oracle (`client.ts`) opens a Unix named pipe / Windows named pipe per
//! `VmClient.connect` and reads/writes mux-framed streams over it. This crate
//! keeps the *sequencing* pure: how the bytes actually move is the
//! `Connector`/`ControlConn`/`ByteStream` implementor's problem (real
//! `worker.sock` transport is out of scope here).
//!
//! Error-message fidelity is preserved where the oracle names the socket:
//! `TransportError::{NotRunning, NoResponse}` carry the address so
//! `Display` reproduces `client.ts:202,208` verbatim.

use std::fmt;
use std::time::Duration;

/// What the caller wants before a connect attempt can be made.
///
/// `runtime_dir` is where the worker publishes `worker.pid`/`worker.sock`
/// (oracle: `controlSocket(runtimeDir, "worker")`); the transport resolves
/// the concrete address. `connect_timeout_ms` is the oracle's per-attempt
/// connect budget (`spawnAndConnect` passes 5 000); *enforcement* belongs to
/// the transport — the pure model only carries the value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectRequest {
    pub runtime_dir: String,
    pub connect_timeout_ms: u64,
}

/// Connect failures the oracle distinguishes by message
/// (`client.ts:200-210`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TransportError {
    /// ENOENT / ECONNREFUSED: nothing is listening on the control socket.
    NotRunning { address: String },
    /// The connect/read deadline expired before any answer.
    NoResponse { address: String },
    /// Any other transport failure; the message passes through unchanged.
    Other(String),
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotRunning { address } => {
                write!(f, "no worker on {address} (not running)")
            }
            Self::NoResponse { address } => {
                write!(f, "no response from worker on {address} (is the vm running?)")
            }
            Self::Other(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for TransportError {}

/// Establishes the control connection to a worker. Implementations own the
/// address resolution, the connect timeout and (for the real transport) the
/// mux channel handshake; they must return a ready [`ControlConn`].
pub trait Connector {
    fn connect(&self, req: &ConnectRequest) -> Result<Box<dyn ControlConn>, TransportError>;
}

/// A connected worker control channel. The oracle's `MuxChannel` + socket
/// pair; here only the two things the client state machine needs are left.
pub trait ControlConn {
    /// Open a namespaced stream (`rpc`, `attach`, `fwd:<port>`).
    fn open_stream(&self, target: &str) -> Result<Box<dyn ByteStream>, TransportError>;

    /// Tear the connection down (`VmClient.close`: channel disconnect +
    /// socket destroy). Must be idempotent at the call level; the client
    /// already guards with its own closed flag.
    fn close(&self);
}

/// One direction-pair of bytes on an opened stream. The RPC contract is
/// write-once + half-close, then read the single response line
/// (`mux-rpc.ts` `oneCall`).
pub trait ByteStream {
    /// Write the request bytes (the client appends the trailing `\n`).
    fn write_all(&mut self, data: &[u8]) -> Result<(), TransportError>;

    /// Signal end-of-input (FIN). The RPC server answers and FINs back.
    fn half_close(&mut self) -> Result<(), TransportError>;

    /// Read into `buf`; `Ok(0)` means end-of-stream (the oracle's `end`
    /// event → "rpc stream closed without response").
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, TransportError>;

    /// Override this stream's read budget after opening. `None` (the
    /// default for long-lived bridges) blocks until data, EOF or
    /// connection death; `Some(d)` makes `read` give up after `d` with
    /// `NoResponse` so the caller can interleave other work (e.g. the
    /// attach pump polling stdin) and safely retry. Implementations
    /// without a pollable read may ignore this.
    fn set_read_deadline(&mut self, _deadline: Option<Duration>) {}

    /// Destroy the stream (the oracle's `finally { stream.destroy() }`).
    fn close(&mut self);
}

/// Injected time source for the spawn-and-retry loop (oracle: `Date.now` +
/// `setTimeout`). The pure model never sleeps on its own; it asks the clock.
pub trait Clock {
    fn now_ms(&self) -> u64;
    fn sleep_ms(&self, ms: u64);
}