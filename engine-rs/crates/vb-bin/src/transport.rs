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
//! `bridgeSocketToStdio`); win32 stops writing to the pipe (named pipes
//! have no client-side half-close, so the client handle stays open to
//! drain the remote's tail within a bounded window — R2-H10 — and then
//! full-closes). Mid-session errors are swallowed (`Ok` → exit 0); only
//! connect failures are `Err` (exit 1) — the oracle additionally rejects
//! mid-session socket errors, a recorded residual deviation.
//!
//! The `worker.sock` control connector lives in [`crate::mux_transport`]
//! (mux-framed, the production protocol): POSIX on the socket file, win32
//! on the worker's scoped named pipe. The earlier bare-NDJSON
//! `UnixConnector` was retired once the CLI test fake moved onto the real
//! `vb-rpc-io` control server, so nothing speaks unframed NDJSON anymore.

use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
#[cfg(windows)]
use std::time::Duration;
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

/// R2-H10(c): idle window for draining remote bytes after stdin EOF. The
/// bridge never waits on stdin (H-31), but exiting the moment stdin EOFs
/// drops the remote's in-flight tail (a `select!` race and a real-world
/// ssh-teardown race). After stdin EOF the read pump keeps forwarding while
/// bytes arrive within this window; a gap ends the drain and the bridge
/// full-closes. [`STDIN_EOF_DRAIN_CAP`] bounds the total.
#[cfg(windows)]
const STDIN_EOF_DRAIN: Duration = Duration::from_millis(250);

/// R2-H10(c): hard cap on the post-stdin-EOF drain regardless of how long
/// the remote keeps dribbling bytes — the bridge must terminate.
#[cfg(windows)]
const STDIN_EOF_DRAIN_CAP: Duration = Duration::from_secs(10);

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
/// doc's documented pattern), **bounded by [`PIPE_BUSY_DEADLINE`]** — an
/// instance that stays all-busy that long is a hung forward server, and
/// the connect fails like any other (exit 1) instead of looping forever
/// (R2-H10). A dead worker destroys the instance, so a missing name fails
/// with `ERROR_FILE_NOT_FOUND` → immediate `Err` (exit 1): the retry loop
/// cannot spin on a dead name.
///
/// Teardown (H-31): the bridge returns when the remote side closes — a
/// server-side close surfaces as a read EOF (`Ok(0)`; mio maps
/// `ERROR_BROKEN_PIPE` on read to `Ok(0)`) — after flushing pending
/// stdout. stdin EOF does not tear down immediately (R2-H10c): the read
/// half stays open and the bridge drains the remote's tail — bytes
/// arriving within the [`STDIN_EOF_DRAIN`] idle window, capped at
/// [`STDIN_EOF_DRAIN_CAP`] — then full-closes (the old
/// exit-on-stdin-EOF dropped bytes the remote had already sent; waiting
/// for the remote instead would hang an ssh parent that waits on its
/// ProxyCommand). Named pipes have no client-side half-close, so the full
/// close is the drop of both split halves; the worker's server sees the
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
    let outcome = rt.block_on(bridge_pipe(pipe, reader, writer, PIPE_BUSY_DEADLINE));
    // A stdin reader may still be blocked in its `spawn_blocking` task (no
    // stdin EOF arrived); a regular drop would wait for it forever.
    rt.shutdown_background();
    outcome
}

/// Bound on `ERROR_PIPE_BUSY` connect retries (R2-H10): the worker's
/// forward server rotates waiting instances with a 100 ms busy retry, so
/// 5 s covers ~50 worker-side retries — generous for a live-but-busy
/// worker, still finite for a hung one. The old loop retried forever.
#[cfg(windows)]
const PIPE_BUSY_DEADLINE: Duration = Duration::from_secs(5);

/// The runtime-side driver of [`bridge_pipe_with`]: genuinely concurrent
/// directions over the split overlapped pipe (R2-H10 / C-13 residual).
#[cfg(windows)]
async fn bridge_pipe<R, W>(
    pipe: &std::path::Path,
    reader: R,
    writer: W,
    busy_deadline: Duration,
) -> Result<(), String>
where
    R: Read + Send + 'static,
    W: Write + Send + 'static,
{
    // Connect, retrying while every instance is busy, bounded by the
    // deadline (see the fn doc): a busy pipe that never clears is a hung
    // forward server and must fail the connect, not spin forever.
    let deadline = tokio::time::Instant::now() + busy_deadline;
    let client = loop {
        match tokio::net::windows::named_pipe::ClientOptions::new()
            .open(pipe.display().to_string())
        {
            Ok(client) => break client,
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                if tokio::time::Instant::now() >= deadline {
                    return Err(format!(
                        "connect {}: ERROR_PIPE_BUSY persisted past {busy_deadline:?}",
                        pipe.display()
                    ));
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(e) => return Err(format!("connect {}: {e}", pipe.display())),
        }
    };
    let (mut pipe_read, pipe_write) = tokio::io::split(client);

    // stdin→pipe: the sync stdin read must not block the IO driver, so it
    // runs in a blocking task that forwards chunks through a bounded
    // channel. The task's end (EOF or error) drops the sender, which the
    // pipe-writer task below reads as stdin-done.
    let (chunk_tx, chunk_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(8);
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

    // pipe→stdout: the sync writer would block the reactor (real stdout
    // stalls under ssh backpressure), so a dedicated OS thread drains a
    // bounded channel — neither direction can starve the other's IOCP
    // completions (R2-H10: the old single select! loop ran the blocking
    // `writer.write_all` inline, stalling stdin→pipe under bidirectional
    // bulk traffic). A bounded queue caps buffered stdout so a stalled
    // writer back-pressures the pipe instead of buffering without limit.
    let (out_tx, mut out_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(16);
    let out_writer = std::thread::spawn(move || {
        let mut writer = writer;
        while let Some(chunk) = out_rx.blocking_recv() {
            if writer.write_all(&chunk).and_then(|()| writer.flush()).is_err() {
                break;
            }
        }
        // Final flush of anything queued before the drain was cut short
        // (a no-op after the per-chunk flushes, except when a write error
        // cut a chunk short).
        let _ = writer.flush();
    });

    // stdin→pipe as its own task: fully concurrent with the read loop
    // (R2-H10), so the read direction never waits on a slow pipe write.
    // When the stdin channel closes (EOF/error) it signals the read loop
    // to run the bounded tail drain (R2-H10c) — named pipes have no
    // client-side half-close, so nothing observable happens on the wire
    // until the full close at teardown.
    let (stdin_done_tx, mut stdin_done_rx) = tokio::sync::oneshot::channel::<()>();
    let pipe_writer_task = tokio::task::spawn(async move {
        let mut pipe_write = pipe_write;
        let mut chunk_rx = chunk_rx;
        while let Some(chunk) = chunk_rx.recv().await {
            if pipe_write.write_all(&chunk).await.is_err() {
                // Mid-session write error: swallow (see fn doc); the read
                // loop observes the same close on its side.
                break;
            }
        }
        let _ = stdin_done_tx.send(());
    });

    // pipe→stdout on this task: the remote close (H-31) is what ends the
    // bridge — never stdin. stdin EOF only starts the bounded tail drain
    // below (R2-H10c), so the response tail still lands, then the bridge
    // full-closes like the oracle's `sock.end()` (an ssh parent waits for
    // its ProxyCommand to exit; waiting for the REMOTE instead would hang
    // `vb ssh` teardown whenever the guest keeps the forward open).
    let mut buf = [0u8; 32 * 1024];
    let outcome = loop {
        tokio::select! {
            n = pipe_read.read(&mut buf) => match n {
                Ok(0) => break Ok(()), // remote close (H-31)
                Ok(read) => {
                    if out_tx.send(buf[..read].to_vec()).await.is_err() {
                        // Writer thread gone: nothing left to signal —
                        // its close already ended the drain.
                        break Ok(());
                    }
                }
                // Mid-session read error: swallow (see fn doc).
                Err(_) => break Ok(()),
            },
            // stdin EOF/error: forward remote bytes while they keep
            // arriving within the idle window (the tail sshd writes after
            // ssh closed stdin usually lands microseconds later), then
            // tear down. Bounded twice over — an idle gap or the hard cap
            // ends the drain, so the bridge always terminates (H-31).
            _ = &mut stdin_done_rx => {
                let cap = tokio::time::Instant::now() + STDIN_EOF_DRAIN_CAP;
                loop {
                    let budget = STDIN_EOF_DRAIN
                        .min(cap.saturating_duration_since(tokio::time::Instant::now()));
                    if budget.is_zero() {
                        break;
                    }
                    match tokio::time::timeout(budget, pipe_read.read(&mut buf)).await {
                        Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
                        Ok(Ok(read)) => {
                            if out_tx.send(buf[..read].to_vec()).await.is_err() {
                                break;
                            }
                        }
                    }
                }
                break Ok(());
            }
        }
    };
    drop(pipe_read);
    // Flush the tail before returning: the writer thread drains everything
    // queued (bounded queue, then close), so no pending remote byte is
    // dropped on exit (R2-H10 — the old exit-on-stdin-EOF cut the tail).
    drop(out_tx);
    let _ = out_writer.join();
    // Detach the stdin task if it is still blocked on its `reader.read()`
    // and the pipe-writer task if it is still mid-write; the caller's
    // `shutdown_background()` plus the process exit right after this
    // returns kill them.
    drop(stdin);
    drop(pipe_writer_task);
    outcome
}

#[cfg(all(test, windows))]
mod tests {
    //! win32 `__sshbridge` pipe regressions (C-13 + H-31). These only
    //! compile and run on a Windows host (they are the reason
    //! `bridge_pipe_with` is overlapped: a synchronous client handle
    //! serializes reads and writes on the instance's FILE_OBJECT lock).
    use super::{bridge_pipe, bridge_pipe_with};
    use std::io::{Read, Write};
    use std::sync::{mpsc, Arc, Mutex};
    use std::time::Duration;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::windows::named_pipe::NamedPipeServer;

    /// Bounded-wait budget: generous for a loaded CI box, still finite —
    /// a hung bridge must fail the test, not hang the suite.
    const BOUND: Duration = Duration::from_secs(10);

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

    /// stdin double that yields a fixed payload in `chunk`-sized pieces,
    /// then EOFs — a ssh whose input is finite (e.g. `echo … | vb ssh`).
    struct ChunkedReader {
        payload: Vec<u8>,
        pos: usize,
        chunk: usize,
    }

    impl Read for ChunkedReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.pos >= self.payload.len() {
                return Ok(0);
            }
            let n = self
                .chunk
                .min(buf.len())
                .min(self.payload.len() - self.pos);
            buf[..n].copy_from_slice(&self.payload[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    /// Writer double that sleeps `per_write` before committing each chunk
    /// — a slow ssh reader; commits every byte so the payload is
    /// assertable after the bridge returns.
    struct SluggishSink {
        data: Arc<Mutex<Vec<u8>>>,
        per_write: Duration,
    }

    impl Write for SluggishSink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            std::thread::sleep(self.per_write);
            self.data.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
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

    /// R2-H10 (c): stdin EOF must not cut the remote's tail. The bridge
    /// stops its own writes, drains every byte the remote still sends
    /// (here arriving 150 ms AFTER the client's stdin EOF), and only
    /// returns when the remote closes. The old select! loop could pick the
    /// stdin-done branch while `pipe_read` still held unread remote bytes
    /// and drop them.
    #[test]
    fn pipe_bridge_stdin_eof_drains_the_remote_tail() {
        let (name, server_thread, ready) = spawn_server("stdin-tail", |mut server| async move {
            server.write_all(b"head").await.unwrap();
            server.flush().await.unwrap();
            // Let the client observe stdin EOF and enter the drain state
            // while more remote bytes are on the way.
            tokio::time::sleep(Duration::from_millis(150)).await;
            server.write_all(b"-tail").await.unwrap();
            server.flush().await.unwrap();
            // `server` drops when the closure ends → the instance closes →
            // the client's read EOFs → the bridge returns after flushing.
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
                EofStdin,
                Sink(got_for_sink),
            ));
        });
        let res = rx
            .recv_timeout(BOUND)
            .unwrap_or_else(|e| panic!("bridge must return once the remote closes: {e}"));
        assert!(res.is_ok(), "bridge_pipe_with: {res:?}");
        assert_eq!(
            &*got.lock().unwrap(),
            b"head-tail",
            "the remote tail sent after stdin EOF must reach the writer"
        );
        server_thread.join().expect("server thread");
    }

    /// R2-H10 (b): bulk traffic in BOTH directions at once, with a slow
    /// stdout reader — the client→server direction must not depend on
    /// stdout progress (the old select! ran the blocking stdout write
    /// inline, stalling the pipe write under bidirectional load).
    #[test]
    fn pipe_bridge_full_duplex_bulk_with_slow_stdout() {
        const BULK: usize = 512 * 1024;
        let out_payload: Vec<u8> = vec![0x5A; BULK]; // server → client
        let in_payload: Vec<u8> = vec![0x3C; BULK]; // client → server
        let in_len = in_payload.len();
        // The async-move server future captures both payloads by move, but
        // the client thread (payload: in_payload below) and the final assert
        // (&out_payload[..]) need the originals afterward — give the future
        // its own copies (512 KiB each; test fixture only).
        let srv_out_payload = out_payload.clone();
        let srv_in_payload = in_payload.clone();
        let (name, server_thread, ready) = spawn_server("duplex", move |server| async move {
            let (mut srv_r, mut srv_w) = tokio::io::split(server);
            let client_data = tokio::task::spawn(async move {
                let mut got = Vec::with_capacity(in_len);
                let mut buf = vec![0u8; 32 * 1024];
                while got.len() < in_len {
                    match srv_r.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => got.extend_from_slice(&buf[..n]),
                    }
                }
                got
            });
            // Stream the outbound payload in chunks so both sides drain
            // concurrently (the client's slow stdout throttles its read
            // side, which must NOT throttle its write side).
            for chunk in srv_out_payload.chunks(64 * 1024) {
                srv_w.write_all(chunk).await.unwrap();
            }
            srv_w.flush().await.unwrap();
            let got = client_data.await.unwrap();
            assert_eq!(
                got.len(),
                in_len,
                "the server must receive the client's full payload"
            );
            assert_eq!(got, srv_in_payload);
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
                ChunkedReader {
                    payload: in_payload,
                    pos: 0,
                    chunk: 32 * 1024,
                },
                SluggishSink {
                    data: got_for_sink,
                    per_write: Duration::from_millis(20),
                },
            ));
        });
        let res = rx
            .recv_timeout(BOUND)
            .unwrap_or_else(|e| panic!("full-duplex bridge must complete: {e}"));
        assert!(res.is_ok(), "bridge_pipe_with: {res:?}");
        assert_eq!(
            &*got.lock().unwrap(),
            &out_payload[..],
            "the server's bulk payload must reach the (slow) writer"
        );
        server_thread.join().expect("server thread");
    }

    /// R2-H10 (a): a pipe whose every instance is busy must fail the
    /// connect after the deadline instead of retrying forever — the old
    /// `ERROR_PIPE_BUSY` loop had no bound. A held single instance is the
    /// deterministic busy state: the second open cannot complete.
    #[test]
    fn pipe_bridge_busy_pipe_fails_after_deadline() {
        let name = test_pipe_name("busy");
        let (ready_tx, ready_rx) = mpsc::channel();
        let (connected_tx, connected_rx) = mpsc::channel();
        let name_for_server = name.clone();
        let server_thread = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let server = tokio::net::windows::named_pipe::ServerOptions::new()
                    .max_instances(1)
                    .create(&name_for_server)
                    .unwrap();
                let _ = ready_tx.send(());
                server.connect().await.unwrap();
                let _ = connected_tx.send(());
                // Hold the only instance busy past the injected deadline;
                // the bridge must fail its connect in the meantime.
                tokio::time::sleep(Duration::from_secs(2)).await;
            });
        });
        ready_rx
            .recv_timeout(BOUND)
            .expect("server instance ready");
        // First client takes the only instance (its open completes when
        // the server's connect handshake lands, hence the signal).
        // `ClientOptions::open` registers the handle with the reactor
        // (PollEvented), so it must run in a Tokio runtime context — the
        // same current-thread runtime the server thread builds.
        let name_for_client = name.clone();
        let client_thread = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                tokio::net::windows::named_pipe::ClientOptions::new()
                    .open(&name_for_client)
                    .expect("first client connects");
            });
        });
        connected_rx
            .recv_timeout(BOUND)
            .expect("first client connected");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let res = rt.block_on(bridge_pipe(
            std::path::Path::new(&name),
            EofStdin,
            Sink::default(),
            Duration::from_millis(300),
        ));
        rt.shutdown_background();
        let err = res.expect_err("an all-busy pipe must fail the connect after the deadline");
        assert!(err.contains("connect"), "err: {err}");
        assert!(
            err.contains("ERROR_PIPE_BUSY"),
            "err: {err} must name the busy state"
        );
        server_thread.join().expect("server thread");
        client_thread.join().expect("busy client thread");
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
