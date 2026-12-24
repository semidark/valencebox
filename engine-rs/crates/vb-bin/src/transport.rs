//! The real `worker.sock` transport: a [`Connector`] implementing
//! `vb_client::transport::Connector` over AF_UNIX.
//!
//! Wire shape: each RPC is one connection — write the request line,
//! half-close, read the single response line, close (`vb_client::VmClient`
//! `one_call` drives exactly this through [`ByteStream`]). Addressing matches
//! the oracle's `controlSocket(runtimeDir, "worker")` =
//! `<runtime dir>/worker.sock`.
//!
//! KNOWN INTEROP GAP: the shipped TypeScript worker speaks the mux-framed
//! channel protocol on `worker.sock` (`sandbox/docs/mux-protocol.md`), not
//! bare NDJSON. This connector speaks the `vb-rpc` line codec directly, so it
//! is proven against the Rust fake worker in `tests/cli.rs`; mux framing (and
//! the `attach`/`fwd:` stream targets that need it) is a separate adapter
//! item. Non-`rpc` targets fail closed. Windows named-pipe transport (the TS
//! `sock.ts` win32 branch) is not ported: the connector fails closed there.

use vb_client::transport::{ByteStream, ConnectRequest, Connector, ControlConn, TransportError};

#[cfg(unix)]
mod unix {
    use super::*;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::path::PathBuf;
    use vb_rpc::codec::RPC_TARGET;

    /// ENOENT (2) / ECONNREFUSED (111 linux, 61 macOS) without a libc dep.
    fn is_not_running(code: Option<i32>) -> bool {
        matches!(code, Some(2) | Some(111) | Some(61))
    }

    pub(super) fn connect_stream(address: &PathBuf) -> Result<UnixStream, TransportError> {
        match UnixStream::connect(address) {
            Ok(stream) => Ok(stream),
            Err(err) if is_not_running(err.raw_os_error()) => Err(TransportError::NotRunning {
                address: address.display().to_string(),
            }),
            Err(err) => Err(TransportError::Other(format!(
                "{}: {err}",
                address.display()
            ))),
        }
    }

    /// A live control connection: address + per-call stream factory.
    struct SocketConn {
        address: PathBuf,
    }

    impl ControlConn for SocketConn {
        fn open_stream(&self, target: &str) -> Result<Box<dyn ByteStream>, TransportError> {
            if target != RPC_TARGET {
                return Err(TransportError::Other(format!(
                    "stream target '{target}' needs the mux-framed transport (not implemented)"
                )));
            }
            let stream = connect_stream(&self.address)?;
            Ok(Box::new(SockStream { stream }))
        }

        fn close(&self) {
            // Per-call connections: nothing persistent to tear down.
        }
    }

    /// One RPC stream: the socket itself (write → FIN → read → close).
    struct SockStream {
        stream: UnixStream,
    }

    impl ByteStream for SockStream {
        fn write_all(&mut self, data: &[u8]) -> Result<(), TransportError> {
            self.stream
                .write_all(data)
                .map_err(|e| TransportError::Other(e.to_string()))
        }

        fn half_close(&mut self) -> Result<(), TransportError> {
            self.stream
                .shutdown(std::net::Shutdown::Write)
                .map_err(|e| TransportError::Other(e.to_string()))
        }

        fn read(&mut self, buf: &mut [u8]) -> Result<usize, TransportError> {
            self.stream
                .read(buf)
                .map_err(|e| TransportError::Other(e.to_string()))
        }

        fn close(&mut self) {
            let _ = self.stream.shutdown(std::net::Shutdown::Both);
        }
    }

    impl Connector for super::UnixConnector {
        fn connect(&self, req: &ConnectRequest) -> Result<Box<dyn ControlConn>, TransportError> {
            let address = PathBuf::from(&req.runtime_dir).join("worker.sock");
            // The probe connect proves the listener is there; each RPC opens
            // its own connection (one-call semantics), so the conn only owns
            // the address.
            connect_stream(&address)?;
            Ok(Box::new(SocketConn { address }))
        }
    }

    /// Bridge one Unix socket to this process' stdin/stdout (the
    /// `vb __sshbridge` data path): pump socket→stdout on a side thread and
    /// stdin→socket on the caller until either direction EOFs.
    ///
    /// The socket→stdout pump flushes after every chunk on purpose:
    /// `std::io::stdout()` is a `LineWriter`, so binary payloads without a
    /// newline (e.g. SSH KEX packets) would sit in the line buffer forever
    /// if we used `io::copy` (which only flushes at the end).
    pub fn bridge_socket_to_stdio(address: &std::path::Path) -> Result<(), String> {
        let stream = UnixStream::connect(address)
            .map_err(|e| format!("connect {}: {e}", address.display()))?;
        let mut outbound = stream
            .try_clone()
            .map_err(|e| format!("clone: {e}"))?;
        let reader = std::thread::spawn(move || {
            use std::io::{Read, Write};
            let mut sink = std::io::stdout();
            let mut buf = [0u8; 32 * 1024];
            loop {
                match outbound.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if sink.write_all(&buf[..n]).and_then(|()| sink.flush()).is_err() {
                            break;
                        }
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            let _ = sink.flush();
        });
        let mut inbound = stream;
        let _ = std::io::copy(&mut std::io::stdin(), &mut inbound);
        let _ = inbound.shutdown(std::net::Shutdown::Write);
        let _ = reader.join();
        Ok(())
    }
}

/// AF_UNIX connector for per-VM `worker.sock`.
pub struct UnixConnector;

#[cfg(not(unix))]
impl Connector for UnixConnector {
    fn connect(&self, req: &ConnectRequest) -> Result<Box<dyn ControlConn>, TransportError> {
        Err(TransportError::Other(format!(
            "control sockets over AF_UNIX are not implemented on this platform (runtime dir {})",
            req.runtime_dir
        )))
    }
}

/// `vb __sshbridge` data path entry (platform-dispatched).
pub fn bridge_socket_to_stdio(address: &std::path::Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        unix::bridge_socket_to_stdio(address)
    }
    #[cfg(not(unix))]
    {
        let _ = address;
        Err("AF_UNIX bridge transport is not available on this platform".to_string())
    }
}
