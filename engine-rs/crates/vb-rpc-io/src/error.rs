//! Typed errors for the control server (RS-06).

use std::fmt;

/// Server- and stream-level failure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// An OS/transport failure (message is the OS error text).
    Io(String),
    /// The connection or queue closed before the operation completed.
    Closed,
    /// A command reply or accept-loop stop did not arrive within its
    /// deadline (RS-04).
    Timeout,
    /// Graceful shutdown drained the accept loop but `abandoned`
    /// connections did not finish within the drain deadline. Safe Rust
    /// cannot kill a stuck thread; those connections live on until their
    /// peer goes away or mux liveness drops them.
    DrainTimeout {
        /// Connections still running when the deadline expired.
        abandoned: usize,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(msg) => write!(f, "io error: {msg}"),
            Self::Closed => write!(f, "control connection closed"),
            Self::Timeout => write!(f, "operation timed out"),
            Self::DrainTimeout { abandoned } => {
                write!(f, "shutdown drain expired with {abandoned} connection(s) still running")
            }
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err.to_string())
    }
}

/// Stream-handle failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamError {
    /// The connection (or the stream) finished; the handle is inert.
    Closed,
    /// The pump did not answer the command within its deadline (RS-04).
    Timeout,
}

impl fmt::Display for StreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Closed => write!(f, "control connection closed"),
            Self::Timeout => write!(f, "stream command timed out"),
        }
    }
}

impl std::error::Error for StreamError {}
