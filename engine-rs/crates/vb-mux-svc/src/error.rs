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
    /// No pump is currently serving this bridge (not connected, or the
    /// session ended between `serve` calls), so a host-initiated open has
    /// nowhere to go.
    NotConnected,
    /// The channel has not observed the guest HELLO yet: streams cannot be
    /// opened against a not-yet-ready tunnel.
    NotReady,
    /// The guest refused a host-initiated OPEN (OPEN_FAIL carried `reason`).
    Refused(String),
    /// The channel died before a host-initiated open was confirmed.
    Closed,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "mux transport io error: {e}"),
            Error::LivenessTimeout => write!(f, "mux liveness timeout (no PONG)"),
            Error::Protocol(msg) => write!(f, "mux protocol error: {msg}"),
            Error::NotHostRole => write!(f, "MuxBridge requires a host-role MuxChannel"),
            Error::NotConnected => write!(f, "no mux pump is serving this bridge"),
            Error::NotReady => write!(f, "mux channel not ready (no HELLO yet)"),
            Error::Refused(reason) => write!(f, "guest refused open: {reason}"),
            Error::Closed => write!(f, "mux channel closed before the open was confirmed"),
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
