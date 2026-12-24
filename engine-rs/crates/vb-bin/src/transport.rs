//! The `vb __sshbridge` data path: bridge one per-VM forward socket
//! (`<runtime dir>/<name>.sock`, bound by the worker's mux forward) to this
//! process' stdin/stdout, for use as an OpenSSH `ProxyCommand`.
//!
//! The `worker.sock` control connector lives in [`crate::mux_transport`]
//! (mux-framed, the production protocol). The earlier bare-NDJSON
//! `UnixConnector` was retired once the CLI test fake moved onto the real
//! `vb-rpc-io` control server, so nothing speaks unframed NDJSON anymore.
//! Windows named-pipe transports (the TS `sock.ts` win32 branch) remain
//! unported and fail closed.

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

#[cfg(unix)]
mod unix {
    use std::os::unix::net::UnixStream;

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
