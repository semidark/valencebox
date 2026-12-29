//! QMP control-socket endpoints.
//!
//! The TS oracle reaches QEMU over exactly two socket shapes
//! (`sandbox/src/core/qmp.ts`): a Unix domain socket path
//! (`connectPath`, `qmp.ts:31-33`) and a loopback TCP `host:port`
//! (`connect`, `qmp.ts:27-29`). [`QmpEndpoint`] names one of those two;
//! [`crate::transport::QmpTransport`] turns it into a real connection.
//! Windows QEMU chardevs are loopback TCP per `docs/mux-protocol.md`, so the
//! TCP variant is the only one on non-Unix platforms (the Unix variant is
//! `cfg(unix)`-gated).

use std::fmt;
#[cfg(unix)]
use std::path::PathBuf;

/// Where the QMP control socket lives.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QmpEndpoint {
    /// Unix domain socket path (POSIX control sockets; the QEMU monitor
    /// socket shape `connectPath` uses). Unix platforms only.
    #[cfg(unix)]
    Unix(PathBuf),
    /// TCP `host:port` (the QEMU `-qmp tcp:…` shape; also the win32 chardev
    /// transport per `docs/mux-protocol.md`).
    Tcp {
        /// Hostname or IP literal.
        host: String,
        /// TCP port.
        port: u16,
    },
}

impl fmt::Display for QmpEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            #[cfg(unix)]
            QmpEndpoint::Unix(path) => write!(f, "{}", path.display()),
            QmpEndpoint::Tcp { host, port } => write!(f, "{host}:{port}"),
        }
    }
}