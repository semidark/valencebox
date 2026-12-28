//! The `vb __sshbridge` data path: bridge one per-VM forward socket to this
//! process' stdin/stdout, for use as an OpenSSH `ProxyCommand`. POSIX uses
//! the worker's forward socket file (`<runtime dir>/<name>.sock`); win32
//! uses the scoped named pipe the worker serves per forward
//! (`\\.\pipe\valencebox-<scope16>-<name>`, `sock.ts`), with the scope
//! derivation mirrored from the worker ([`forward_scope_hex16`]).
//!
//! Teardown (H-31): both bridges return when the REMOTE side closes, after
//! flushing pending stdout — never waiting on stdin EOF. The old shape
//! blocked the caller in `std::io::copy(&mut stdin, ...)`, so a live ssh
//! hung whenever the guest closed the forward first. The stdin side ends
//! per platform: POSIX half-closes the socket's write side on stdin EOF
//! (the oracle's `sock.end()` FIN — `sandbox/src/core/client.ts`
//! `bridgeSocketToStdio`); win32 full-closes (named pipes have no
//! client-side half-close, and the oracle's `sock.end()` on a pipe is a
//! full close too). Mid-session errors are swallowed (`Ok` → exit 0); only
//! connect failures are `Err` (exit 1) — the oracle additionally rejects
//! mid-session socket errors, a recorded residual deviation.
//!
//! The `worker.sock` control connector lives in [`crate::mux_transport`]
//! (mux-framed, the production protocol). The earlier bare-NDJSON
//! `UnixConnector` was retired once the CLI test fake moved onto the real
//! `vb-rpc-io` control server, so nothing speaks unframed NDJSON anymore.
//! The win32 CONTROL transport (the `worker.sock` win32 branch of `sock.ts`)
//! is still unported; only this forward bridge is win32-ready here.

use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::net::UnixStream;

/// `vb __sshbridge` data path entry (platform-dispatched): bridge the named
/// forward socket to this process' real stdin/stdout.
pub fn bridge_socket_to_stdio(address: &std::path::Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        bridge_socket_with(address, std::io::stdin(), std::io::stdout())
    }
    #[cfg(windows)]
    {
        bridge_pipe_with(address, std::io::stdin(), std::io::stdout())
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = address;
        Err("AF_UNIX bridge transport is not available on this platform".to_string())
    }
}

/// win32 forward-pipe scope (`sock.ts:23-24`, ADDR-01): the first 16 hex
/// chars of SHA-256 of the **lowercased** runtime dir. Byte-identical to the
/// worker's private `forward_scope_hex16` (`vb-workerd/src/assembly.rs`) and
/// its lock twin (`vb-workerd/src/lock.rs::pipe_scope_hex16`); both copies
/// are private, so the consumer mirrors the derivation here and
/// `tests/sshbridge_win32.rs` pins the worker's unit-test vectors to keep
/// the crates in lockstep. Compiled on every platform (pure string math) so
/// the cross-crate vectors run on the host test gate.
#[must_use]
pub fn forward_scope_hex16(runtime_dir: &std::path::Path) -> String {
    let digest = vb_hash::sha256_hex(runtime_dir.display().to_string().to_lowercase().as_bytes());
    digest[..16].to_string()
}

/// The win32 address a forward named pipe is served on:
/// `\\.\pipe\valencebox-<scope16>-<name>` — the composition of
/// `vb_forwards::name::forward_named_pipe_name` (not a dependency of this
/// crate, so the prefix literal is mirrored here; the test file pins it).
#[must_use]
pub fn forward_pipe_address(runtime_dir: &std::path::Path, name: &str) -> String {
    format!(r"\\.\pipe\valencebox-{}-{name}", forward_scope_hex16(runtime_dir))
}

/// Bridge a client Unix socket to generic reader/writer endpoints — the
/// `vb __sshbridge` data path with the stdio endpoints injectable, so tests
/// can pump binary payloads through in-memory endpoints (the real stdout is
/// process-global and uncapturable in-process).
///
/// Teardown (H-31): the calling thread pumps socket→writer and returns as
/// soon as the remote side closes — after a final flush — and never blocks
/// on stdin. The writer→socket direction runs on a DETACHED thread that
/// half-closes the socket (`shutdown(Write)`) when stdin EOFs or errors:
/// the oracle's `process.stdin.once("end", () => sock.end())` FIN
/// (`client.ts` `bridgeSocketToStdio`); socket→writer keeps flowing until
/// the remote closes. The socket→writer pump flushes after every chunk on
/// purpose: the writer may be a `LineWriter` (byte-for-byte
/// `std::io::stdout()`), so a binary payload without a newline (e.g. SSH
/// KEX packets) would otherwise sit in the line buffer forever.
///
/// Detached-thread caveat: if the remote closes while stdin is still open,
/// the writer→socket thread stays blocked in its `reader.read()` until the
/// process exits (the ProxyCommand data path exits right after this
/// returns, which kills the thread). Joining it here is exactly the H-31
/// hang, and a blocking `Read` cannot be interrupted safely (fd select /
/// self-pipe on a raw fd need unsafe, which is forbidden).
///
/// Mid-session errors are swallowed (`Ok` → exit 0); only connect failures
/// are `Err` (the CLI maps that to exit 1 via `bridge_error`) — preserving
/// current behavior; the oracle additionally rejects mid-session socket
/// errors (recorded residual deviation).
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
    // writer→socket on a detached thread (see the doc comment): it owns the
    // write-side clone and half-closes it on stdin EOF/error.
    let mut outbound = stream
        .try_clone()
        .map_err(|e| format!("clone: {e}"))?;
    std::thread::spawn(move || {
        let mut buf = [0u8; 32 * 1024];
        loop {
            match reader.read(&mut buf) {
                Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Ok(0) | Err(_) => {
                    // stdin EOF or error: FIN the write side (oracle
                    // `sock.end()`); the remote may still be sending.
                    let _ = outbound.shutdown(std::net::Shutdown::Write);
                    return;
                }
                Ok(n) => {
                    if outbound.write_all(&buf[..n]).is_err() {
                        // The remote went away mid-write; nothing left to
                        // signal (its close already EOFed us).
                        return;
                    }
                }
            }
        }
    });
    // socket→writer on the calling thread: the remote close (H-31) is what
    // ends the bridge — never stdin.
    let mut inbound = stream;
    let mut buf = [0u8; 32 * 1024];
    loop {
        match inbound.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if writer.write_all(&buf[..n]).and_then(|()| writer.flush()).is_err() {
                    break;
                }
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            // Mid-session read error: swallow (see the fn doc).
            Err(_) => break,
        }
    }
    let _ = writer.flush();
    Ok(())
}

/// Bridge a win32 forward named pipe to generic reader/writer endpoints —
/// the win32 twin of [`bridge_socket_with`] (same pump shape, same
/// flush-per-chunk rationale), with the endpoints injectable for tests.
///
/// Client choice (sync std, deliberately NOT tokio's `named_pipe`): this
/// bridge is a synchronous `std::io::copy` + side-thread pump (the
/// ProxyCommand data path runs with no runtime). tokio's
/// `ClientOptions::open` registers the handle with the CURRENT runtime's IO
/// driver and panics outside a runtime (`PollEvented::new`), and tokio
/// 1.55's `NamedPipeClient` offers no safe conversion back to a
/// `std::fs::File` (no `into_inner`; `from_raw_handle` is unsafe and
/// `unsafe_code` is forbidden), so using it here would mean standing up a
/// runtime and async pumps for zero benefit. `std::fs::OpenOptions` is
/// CreateFileW(OPEN_EXISTING) behind std's safe surface: a synchronous
/// byte-mode client handle (the server's OVERLAPPED flag is per-instance —
/// clients may open synchronously), and `File::try_clone` (DuplicateHandle)
/// gives the pump its own handle. No unsafe, no new deps.
///
/// Half-close difference: AF_UNIX can FIN the write side while reads
/// continue; a named pipe has no client-side half-close, and dropping our
/// handle cannot EOF the server while the pump's duplicate keeps the
/// instance alive — and the pump cannot be interrupted inside a blocking
/// read. So on stdin EOF the bridge ends the way the oracle's win32 bridge
/// does (`client.ts` `bridgeSocketToStdio`: stdin `end` → `sock.end()`, a
/// full close on a pipe): drop our handle, detach the pump and return — the
/// process exit closes the pump's handle, the worker sees EOF and closes
/// the mux stream. Joining here instead would hang when the guest sends
/// nothing after ssh exits.
#[cfg(windows)]
pub fn bridge_pipe_with<R, W>(
    pipe: &std::path::Path,
    mut reader: R,
    mut writer: W,
) -> Result<(), String>
where
    R: Read + Send + 'static,
    W: Write + Send + 'static,
{
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(pipe)
        .map_err(|e| format!("connect {}: {e}", pipe.display()))?;
    let mut outbound = file
        .try_clone()
        .map_err(|e| format!("clone: {e}"))?;
    // pipe→writer on a side thread so both directions flow concurrently.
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
    let mut inbound = file;
    let _ = std::io::copy(&mut reader, &mut inbound);
    // No `shutdown(Write)` equivalent (see the half-close note above): drop
    // our handle and detach the pump — process exit closes the pump's
    // duplicate, the worker sees EOF and closes the mux stream.
    drop(inbound);
    drop(pump);
    Ok(())
}
