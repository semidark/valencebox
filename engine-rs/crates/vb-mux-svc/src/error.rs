//! Typed bridge errors (RS-06): what can end a mux bridge session.

use std::fmt;

/// Why a [`crate::MuxBridge::serve`] session ended.
#[derive(Debug)]
pub enum Error {
    /// The transport byte stream failed or was closed by the peer mid-session
    /// (the chardev died; the worker layer owns the reconnect decision).
    Io(std::io::Error),
    /// Host liveness expired: no PONG within `PONG_TIMEOUT_MS` of the last
    /// one. All streams were torn down.
    LivenessTimeout,
    /// Unrecoverable mux protocol violation (garbage/oversize framing). The
    /// channel is dead; all streams were torn down.
    Protocol(&'static str),
    /// `serve` was handed a `MuxChannel` that is not in the host role.
    NotHostRole,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "mux transport io error: {e}"),
            Error::LivenessTimeout => write!(f, "mux liveness timeout (no PONG)"),
            Error::Protocol(msg) => write!(f, "mux protocol error: {msg}"),
            Error::NotHostRole => write!(f, "MuxBridge requires a host-role MuxChannel"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}
