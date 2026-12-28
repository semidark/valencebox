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
#[cfg(windows)]
use tokio::io::{AsyncReadExt, AsyncWriteExt};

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

/// `ERROR_PIPE_BUSY` (231): every instance of the pipe name is busy. The
/// bare code follows the convention in `vb-workerd/src/lock.rs` (no
/// windows-sys dependency here).
#[cfg(windows)]
const ERROR_PIPE_BUSY: i32 = 231;

/// Bridge a win32 forward named pipe to generic reader/writer endpoints —
/// the win32 twin of [`bridge_socket_with`], with the endpoints injectable
/// for tests.
///
/// Overlapped async (C-13): a synchronous named-pipe client handle
/// serializes every operation on the instance's FILE_OBJECT lock — a
/// blocked `ReadFile` (the pump) locks out `WriteFile` (stdin) on the
/// duplicate, so an SSH session that needs both directions at once
/// deadlocks. This bridge therefore runs tokio's overlapped
/// `NamedPipeClient` (`ClientOptions::open` = CreateFileW with
/// FILE_FLAG_OVERLAPPED, registered on the runtime's IOCP driver), where
/// reads and writes complete independently — the same surface
/// `vb-rpc-io`'s win32 control pipe already uses, on the crate's
/// established `new_current_thread().enable_all()` runtime pattern
/// (`create.rs`/`rebuild.rs`).
///
/// Connect: `ClientOptions::open` on an all-instances-busy pipe fails with
/// `ERROR_PIPE_BUSY` — the worker's forward server rotates a waiting
/// instance per forward (`vb-workerd` assembly: multi-instance
/// `ServerOptions`, one waiting instance per accepted client, 100 ms busy
/// retry), so busy is transient; retry with a short sleep (the tokio
/// doc's documented pattern). A dead worker destroys the instance, so a
/// missing name fails with `ERROR_FILE_NOT_FOUND` → immediate `Err`
/// (exit 1): the retry loop cannot spin on a dead name.
///
/// Teardown (H-31): the bridge returns when the remote side closes — a
/// server-side close surfaces as a read EOF (`Ok(0)`; mio maps
/// `ERROR_BROKEN_PIPE` on read to `Ok(0)`) — after flushing pending
/// stdout. stdin EOF full-closes instead of half-closing: named pipes have
/// no client-side half-close (`WriteHalf::poll_shutdown` is a no-op), and
/// the oracle's `process.stdin.once("end", () => sock.end())` is a full
/// close on a pipe too (`client.ts` `bridgeSocketToStdio`). Dropping both
/// split halves closes the client handle; the worker's server sees the
/// broken pipe and EOFs the mux stream.
///
/// A stdin read that never sees EOF (ssh still alive after the remote
/// closed) stays blocked in its `spawn_blocking` task, so the runtime is
/// torn down with `shutdown_background()` — a regular `Runtime` drop would
/// wait for that task forever — and the handle is detached (the process
/// exits right after this returns, killing the thread). Mid-session errors
/// are swallowed (`Ok` → exit 0); only connect failures are `Err` —
/// preserving current behavior; the oracle additionally rejects mid-session
/// socket errors (recorded residual deviation).
#[cfg(windows)]
pub fn bridge_pipe_with<R, W>(
    pipe: &std::path::Path,
    reader: R,
    writer: W,
) -> Result<(), String>
where
    R: Read + Send + 'static,
    W: Write + Send + 'static,
{
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("runtime: {e}"))?;
    let outcome = rt.block_on(bridge_pipe(pipe, reader, writer));
    // A stdin reader may still be blocked in its `spawn_blocking` task (no
    // stdin EOF arrived); a regular drop would wait for it forever.
    rt.shutdown_background();
    outcome
}

/// The runtime-side driver of [`bridge_pipe_with`]: one select! loop over
/// both directions on the split overlapped pipe.
#[cfg(windows)]
async fn bridge_pipe<R, W>(
    pipe: &std::path::Path,
    reader: R,
    mut writer: W,
) -> Result<(), String>
where
    R: Read + Send + 'static,
    W: Write + Send + 'static,
{
    // Connect, retrying while every instance is busy (see the fn doc).
    let client = loop {
        match tokio::net::windows::named_pipe::ClientOptions::new()
            .open(pipe.display().to_string())
        {
            Ok(client) => break client,
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            Err(e) => return Err(format!("connect {}: {e}", pipe.display())),
        }
    };
    let (mut pipe_read, mut pipe_write) = tokio::io::split(client);

    // stdin→pipe: the sync stdin read must not block the IO driver, so it
    // runs in a blocking task that forwards chunks through a bounded
    // channel to the async pipe writer in the select! below. The task's
    // end (EOF or error) drops the sender, which the select! reads as
    // stdin-done → full close (no client-side half-close on a pipe).
    let (chunk_tx, mut chunk_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(8);
    let stdin = tokio::task::spawn_blocking(move || {
        let mut reader = reader;
        let mut buf = [0u8; 32 * 1024];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => return, // EOF/error: the channel closes
                Ok(n) => {
                    if chunk_tx.blocking_send(buf[..n].to_vec()).is_err() {
                        return;
                    }
                }
            }
        }
    });

    // pipe→stdout on the same loop: the remote close (H-31) is what ends
    // the bridge — never stdin.
    let mut buf = [0u8; 32 * 1024];
    let outcome = loop {
        tokio::select! {
            // stdin→pipe
            chunk = chunk_rx.recv() => match chunk {
                Some(chunk) => {
                    if pipe_write.write_all(&chunk).await.is_err() {
                        // Mid-session write error: swallow (see fn doc).
                        break Ok(());
                    }
                }
                None => {
                    // stdin EOF/error: full close — dropping both split
                    // halves below closes the client handle (the worker's
                    // server sees the broken pipe and EOFs the mux
                    // stream).
                    break Ok(());
                }
            },
            // pipe→stdout
            n = pipe_read.read(&mut buf) => match n {
                Ok(0) => {
                    // Remote close (H-31): flush below, tear down.
                    break Ok(());
                }
                Ok(read) => {
                    // Flush per chunk (LineWriter rationale — see
                    // [`bridge_socket_with`]).
                    let flushed = writer
                        .write_all(&buf[..read])
                        .and_then(|()| writer.flush());
                    if flushed.is_err() {
                        break Ok(());
                    }
                }
                // Mid-session read error: swallow (see fn doc).
                Err(_) => break Ok(()),
            },
        }
    };
    // Final flush of anything pending (a no-op after the per-chunk flushes
    // above, except when a write error cut a chunk short).
    let _ = writer.flush();
    // Detach the stdin task if it is still blocked on its `reader.read()`;
    // the caller's `shutdown_background()` plus the process exit right
    // after this returns kill it.
    drop(stdin);
    drop(pipe_write);
    drop(pipe_read);
    outcome
}

#[cfg(all(test, windows))]
mod tests {
    //! win32 `__sshbridge` pipe regressions (C-13 + H-31). These only
    //! compile and run on a Windows host (they are the reason
    //! `bridge_pipe_with` is overlapped: a synchronous client handle
    //! serializes reads and writes on the instance's FILE_OBJECT lock).
    use super::bridge_pipe_with;
    use std::io::{Read, Write};
    use std::sync::{mpsc, Arc, Mutex};
    use std::time::Duration;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::windows::named_pipe::NamedPipeServer;

    /// Bounded-wait budget: generous for a loaded CI box, still finite —
    /// a hung bridge must fail the test, not hang the suite.
    const BOUND: Duration = Duration::from_secs(10);

    /// `ERROR_BROKEN_PIPE` (109): the peer closed the pipe.
    const ERROR_BROKEN_PIPE: i32 = 109;

    /// Writer double: commits every byte on write so the test can assert
    /// the flushed payload after the bridge returns.
    #[derive(Default)]
    struct Sink(Arc<Mutex<Vec<u8>>>);

    impl Write for Sink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// stdin double that never EOFs (the H-31 hang condition): blocks
    /// forever, like a live ssh's stdin. A blocking `Read` cannot be
    /// interrupted safely, which is exactly why the bridge's stdin side
    /// is detached.
    struct NeverEofStdin;

    impl Read for NeverEofStdin {
        fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
            loop {
                std::thread::park();
            }
        }
    }

    /// stdin double that EOFs immediately (ssh exited).
    struct EofStdin;

    impl Read for EofStdin {
        fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
            Ok(0)
        }
    }

    fn test_pipe_name(tag: &str) -> String {
        format!(r"\\.\pipe\vb-sshbridge-test-{}-{tag}", std::process::id())
    }

    /// Spawn a test pipe server on its own runtime thread: create one
    /// instance, signal readiness, wait for the bridge to connect, run
    /// `body` on the connected handle. Dropping the handle at the end of
    /// `body` closes the instance (server-side EOF for the client).
    fn spawn_server<F, Fut>(
        tag: &str,
        body: F,
    ) -> (String, std::thread::JoinHandle<()>, mpsc::Receiver<()>)
    where
        F: FnOnce(NamedPipeServer) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send,
    {
        let name = test_pipe_name(tag);
        let (ready_tx, ready_rx) = mpsc::channel();
        let name_for_thread = name.clone();
        let handle = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let server = tokio::net::windows::named_pipe::ServerOptions::new()
                    .create(&name_for_thread)
                    .unwrap();
                let _ = ready_tx.send(()); // the instance exists; clients may connect
                server.connect().await.unwrap();
                body(server).await;
            });
        });
        (name, handle, ready_rx)
    }

    /// H-31 on win32: the worker closes the forward (server instance
    /// dropped) while stdin never EOFs — the bridge must return on the
    /// remote close, with the pending stdout flushed. The old synchronous
    /// shape blocked the caller in `std::io::copy(&mut stdin, ...)`.
    #[test]
    fn pipe_bridge_returns_on_remote_close_without_stdin_eof() {
        let (name, server_thread, ready) = spawn_server("remote-close", |mut server| async move {
            server.write_all(b"hello-bridge").await.unwrap();
            server.flush().await.unwrap();
            // `server` drops when the closure ends → the instance closes →
            // the client's read EOFs (mio maps ERROR_BROKEN_PIPE to Ok(0)).
        });
        ready
            .recv_timeout(BOUND)
            .expect("server instance ready");
        let got = Arc::new(Mutex::new(Vec::new()));
        let got_for_sink = Arc::clone(&got);
        let (tx, rx) = mpsc::channel();
        let name_for_thread = name.clone();
        std::thread::spawn(move || {
            let _ = tx.send(bridge_pipe_with(
                std::path::Path::new(&name_for_thread),
                NeverEofStdin,
                Sink(got_for_sink),
            ));
        });
        let res = rx.recv_timeout(BOUND).unwrap_or_else(|e| {
            panic!("bridge must return on the remote close without stdin EOF (H-31): {e}")
        });
        assert!(res.is_ok(), "bridge_pipe_with: {res:?}");
        assert_eq!(&*got.lock().unwrap(), b"hello-bridge");
        server_thread.join().expect("server thread");
    }

    /// stdin EOF full-closes the pipe (no client-side half-close exists —
    /// the oracle's `sock.end()` on a pipe is a full close too), and the
    /// worker's server side must see it: the peer close surfaces as
    /// `ERROR_BROKEN_PIPE` on read, or as an EOF (`Ok(0)`) on hosts whose
    /// driver reports the full close that way.
    #[test]
    fn pipe_bridge_stdin_eof_full_closes_and_server_sees_it() {
        let broken = Arc::new(Mutex::new(None));
        let broken_for_server = Arc::clone(&broken);
        let (name, server_thread, ready) =
            spawn_server("stdin-eof", move |mut server| async move {
                let mut buf = [0u8; 16];
                let close_seen = match server.read(&mut buf).await {
                    Err(e) => e.raw_os_error() == Some(ERROR_BROKEN_PIPE),
                    Ok(0) => true, // peer full close surfaced as EOF
                    Ok(n) => panic!("unexpected {n} bytes after the client full close"),
                };
                *broken_for_server.lock().unwrap() = Some(close_seen);
            });
        ready
            .recv_timeout(BOUND)
            .expect("server instance ready");
        let (tx, rx) = mpsc::channel();
        let name_for_thread = name.clone();
        std::thread::spawn(move || {
            let _ = tx.send(bridge_pipe_with(
                std::path::Path::new(&name_for_thread),
                EofStdin,
                Sink::default(),
            ));
        });
        let res = rx
            .recv_timeout(BOUND)
            .unwrap_or_else(|e| panic!("bridge must return on stdin EOF (full close): {e}"));
        assert!(res.is_ok(), "bridge_pipe_with: {res:?}");
        server_thread.join().expect("server thread");
        assert_eq!(
            *broken.lock().unwrap(),
            Some(true),
            "the server side must observe the client full close (ERROR_BROKEN_PIPE or EOF)"
        );
    }

    /// Exit-code contract (oracle `vb-cli.md`): a missing pipe name fails
    /// the connect → `Err` → `bridge_error` → exit 1. (No server ever
    /// creates this name, so it cannot be ERROR_PIPE_BUSY.)
    #[test]
    fn pipe_bridge_connect_failure_is_err() {
        let name = test_pipe_name("missing");
        let err = bridge_pipe_with(std::path::Path::new(&name), EofStdin, Sink::default())
            .expect_err("a missing forward pipe must not bridge silently");
        assert!(err.contains("connect"), "err: {err}");
        assert!(err.contains("vb-sshbridge-test-"), "err: {err}");
    }
}
