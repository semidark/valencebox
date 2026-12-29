//! Chardev socket addressing for the mux tunnel (host role).
//!
//! Mirrors the QEMU chardev `SocketAddress` shapes: a Unix-domain socket on
//! POSIX hosts and a loopback TCP listener on win32 (the win32 chardev is a
//! TCP server, per `sandbox/docs/mux-protocol.md` and spike-dependencies.md
//! §8.1). QEMU owns the listening end; the host role connects to it.

use std::io;
use std::net::SocketAddr as TcpSocketAddr;
#[cfg(unix)]
use std::path::PathBuf;
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
// AF_UNIX exists only on POSIX hosts; the win32 chardev is loopback TCP
// (docs/mux-protocol.md), so the `Unix` variants and this import are both
// cfg-gated and the windows target compiles the TCP path alone.
#[cfg(unix)]
use tokio::net::UnixStream;

/// The QEMU chardev `SocketAddress` the host role connects to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Address {
    /// POSIX: an AF_UNIX stream socket path.
    #[cfg(unix)]
    Unix(PathBuf),
    /// win32 (and loopback tests): TCP. QEMU's chardev socket on Windows is
    /// a loopback TCP listener.
    Tcp(TcpSocketAddr),
}

impl Address {
    /// Build a Unix-socket address (POSIX hosts).
    #[cfg(unix)]
    #[must_use]
    pub fn unix<P: Into<PathBuf>>(path: P) -> Address {
        Address::Unix(path.into())
    }

    /// Build a TCP address.
    #[must_use]
    pub const fn tcp(addr: TcpSocketAddr) -> Address {
        Address::Tcp(addr)
    }

    /// Human-readable form for typed errors ([`crate::Error::Connect`]).
    #[must_use]
    pub fn describe(&self) -> String {
        match self {
            #[cfg(unix)]
            Address::Unix(path) => format!("unix:{}", path.display()),
            Address::Tcp(addr) => format!("tcp:{addr}"),
        }
    }

    /// Connect (async) to the chardev address.
    ///
    /// # Errors
    ///
    /// Returns the underlying socket error (connection refused, no such
    /// file, etc.) — typically surfaced as [`crate::Error::Connect`] once a
    /// [`crate::Retry`] budget is spent.
    pub async fn connect(&self) -> io::Result<Socket> {
        match self {
            #[cfg(unix)]
            Address::Unix(path) => UnixStream::connect(path).await.map(Socket::Unix),
            Address::Tcp(addr) => TcpStream::connect(addr).await.map(Socket::Tcp),
        }
    }
}

/// A connected chardev stream, unified over the two platform shapes. The
/// session pump splits it into read/write halves with `tokio::io::split`.
#[derive(Debug)]
pub enum Socket {
    /// Unix-domain stream (POSIX chardev).
    #[cfg(unix)]
    Unix(UnixStream),
    /// Loopback TCP stream (win32 chardev, and tests).
    Tcp(TcpStream),
}

impl AsyncRead for Socket {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            #[cfg(unix)]
            Socket::Unix(stream) => Pin::new(stream).poll_read(cx, buf),
            Socket::Tcp(stream) => Pin::new(stream).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Socket {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            #[cfg(unix)]
            Socket::Unix(stream) => Pin::new(stream).poll_write(cx, buf),
            Socket::Tcp(stream) => Pin::new(stream).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            #[cfg(unix)]
            Socket::Unix(stream) => Pin::new(stream).poll_flush(cx),
            Socket::Tcp(stream) => Pin::new(stream).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            #[cfg(unix)]
            Socket::Unix(stream) => Pin::new(stream).poll_shutdown(cx),
            Socket::Tcp(stream) => Pin::new(stream).poll_shutdown(cx),
        }
    }
}
