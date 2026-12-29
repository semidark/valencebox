//! Typed transport errors (RS-06: no stringly-typed failures at the seam).

use std::fmt;
use std::io;

use crate::transport::SessionEnd;

/// Everything that can go wrong on the transport seam.
///
/// Protocol-level failures (malformed frames, liveness timeout) are NOT
/// errors here: they are channel state and surface as
/// [`crate::TransportEvent`]s, after which the adapter reconnects with a
/// fresh `MuxChannel`.
#[derive(Debug)]
pub enum Error {
    /// The chardev connect failed after the [`crate::Retry`] budget was
    /// spent. Carries the [`crate::Address`] description and the last
    /// socket error.
    Connect {
        /// `Address::describe()` of the failed target.
        address: String,
        /// Last socket error seen.
        source: io::Error,
    },
    /// The transport is gone: the supervisor exited (shutdown requested or
    /// reconnect budget spent) or a reply channel was dropped.
    Closed,
    /// The command could not run in the current channel state: no HELLO
    /// yet (host may not open streams), or the channel is closed.
    NotReady,
    /// A command reply did not arrive within the configured deadline
    /// (RS-04: every command await is bounded).
    Timeout,
    /// The session ended while the command was in flight.
    SessionEnded(SessionEnd),
    /// The channel died with a protocol error (malformed/oversize frame).
    Protocol(&'static str),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Connect { address, source } => {
                write!(f, "mux chardev connect to {address} failed: {source}")
            }
            Error::Closed => write!(f, "mux transport is closed"),
            Error::NotReady => write!(
                f,
                "mux channel is not ready (no HELLO from the guest yet)"
            ),
            Error::Timeout => write!(f, "mux command timed out"),
            Error::SessionEnded(end) => write!(f, "mux session ended: {end}"),
            Error::Protocol(msg) => write!(f, "mux protocol error: {msg}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Connect { source, .. } => Some(source),
            _ => None,
        }
    }
}

impl From<SessionEnd> for Error {
    fn from(end: SessionEnd) -> Error {
        Error::SessionEnded(end)
    }
}
