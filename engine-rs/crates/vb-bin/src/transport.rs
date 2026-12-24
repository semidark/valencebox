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

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;

/// `vb __sshbridge` data path entry (platform-dispatched): bridge the named
/// forward socket to this process' real stdin/stdout.
pub fn bridge_socket_to_stdio(address: &std::path::Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        bridge_socket_with(address, std::io::stdin(), std::io::stdout())
    }
    #[cfg(not(unix))]
    {
        let _ = address;
        Err("AF_UNIX bridge transport is not available on this platform".to_string())
    }
}

/// Bridge a client Unix socket to generic reader/writer endpoints — the
/// `vb __sshbridge` data path with the stdio endpoints injectable, so tests
/// can pump binary payloads through in-memory endpoints (the real stdout is
/// process-global and uncapturable in-process). Returns when either
/// direction EOFs or errors; the socket→writer pump flushes after every
/// chunk on purpose: the writer may be a `LineWriter` (byte-for-byte
/// `std::io::stdout()`), so a binary payload without a newline (e.g. SSH
/// KEX packets) would otherwise sit in the line buffer forever.
#[cfg(unix)]
pub fn bridge_socket_with<R, W>(
    address: &std::path::Path,
    mut reader: R,
    mut writer: W,
) -> Result<(), String>
where
    R: Read + Send + 'static,
    W: Write + Send + 'static,
{
    let stream = UnixStream::connect(address)
        .map_err(|e| format!("connect {}: {e}", address.display()))?;
    let mut outbound = stream
        .try_clone()
        .map_err(|e| format!("clone: {e}"))?;
    // socket→writer on a side thread so both directions flow concurrently.
    let pump = std::thread::spawn(move || {
        let mut buf = [0u8; 32 * 1024];
        loop {
            match outbound.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if writer.write_all(&buf[..n]).and_then(|()| writer.flush()).is_err() {
                        break;
                    }
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        let _ = writer.flush();
    });
    let mut inbound = stream;
    let _ = std::io::copy(&mut reader, &mut inbound);
    let _ = inbound.shutdown(std::net::Shutdown::Write);
    let _ = pump.join();
    Ok(())
}
