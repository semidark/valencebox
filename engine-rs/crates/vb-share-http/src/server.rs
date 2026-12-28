//! The tokio server: loopback listener, bounded accept loop, and the
//! per-connection driver that stitches the pure crates together.
//!
//! # Per-connection pipeline
//!
//! ```text
//! TcpStream ─read chunks─▶ vb_share::request::RequestParser (framing)
//!                              │ ParsedRequest
//!                              ▼
//!            vb_share::policy::evaluate (auth → raw path → method → Depth →
//!                              │          normalize; the http-share.ts order)
//!                              ▼ Allowed{path}          ▼ Refused(err)
//!            vb_sharefs::ShareFs::handle        response::from_share_error
//!                              │ Outcome
//!                              ▼
//!            response::from_outcome ─serialize─▶ write_all ─▶ keep-alive loop
//! ```
//!
//! # tokio API facts (verified via Context7, docs.rs/tokio 1.55)
//!
//! - `TcpListener::bind`/`accept` (`tokio::net`), accept is cancel-safe in
//!   `select!`;
//! - `AsyncReadExt::read` / `AsyncWriteExt::write_all` (`tokio::io::io-util`);
//! - `tokio::spawn` + `JoinSet` for the bounded task pool (completed tasks
//!   are reaped in the accept loop, H-33), `Semaphore` (`acquire_owned`) for
//!   the connection bound, `Notify` + `AtomicBool` for the shutdown
//!   broadcast (task cancellation drops losing `select!` branches, which is
//!   what makes the drain prompt);
//! - `tokio::task::spawn_blocking` for every blocking store call (the
//!   dispatch and the streamed-GET reads, M-27) so disk I/O never parks a
//!   worker thread;
//!
//! # Bounds and shutdown (RS-04/RS-05)
//!
//! - At most [`DEFAULT_MAX_CONNECTIONS`] connections are served at once
//!   (configurable); excess clients wait in the kernel accept queue.
//! - A connection idle for [`DEFAULT_IDLE_TIMEOUT`] is closed (configurable).
//!   The TS oracle sets no timeout; this is bounded-resource hardening for
//!   the worker context.
//! - `ShareHttpServer::shutdown` triggers the broadcast, stops accepting,
//!   and drains in-flight connection tasks; every task re-checks the flag at
//!   its next checkpoint (between reads, inside reads via `select!`, and
//!   before each response), so the drain is prompt — it does not wait out
//!   idle deadlines.
//!
//! # Fail-closed choices (documented deviations)
//!
//! - **Parse errors answer 400 and close** the connection: the codec
//!   contract is that a broken head is never re-parsed (source stack
//!   behaviour).
//! - **Accept errors stop the listener** (except `Interrupted`): there is no
//!   logger here to retry against; the worker layer observes a dead share
//!   and owns the restart decision.
//! - **MKCOL with a body is 415** before the service (`nephele/dist/Methods/
//!   MKCOL.js`; `ShareFs::handle` docs pin it as wire-layer behavior).
//! - **The share fs lock recovers from poisoning** (`into_inner`): the
//!   service is total, pure logic; a poisoned lock would otherwise take the
//!   whole share down over one connection's panic.
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, Semaphore};
use tokio::task::JoinSet;

use vb_share::config::ShareConfig;
use vb_share::method::WebDavMethod;
use vb_share::policy::{self, PolicyOutcome, PolicyRequest};
use vb_share::request::{HttpVersion, ParsedRequest, RequestParser, RequestParseError};
use vb_sharefs::model::{BodyClass, EntryKind, PropfindDepth};
use vb_sharefs::path::StorePath;
use vb_sharefs::service::{RequestHeaders, ShareFs};
use vb_sharefs::store::{MemStore, ShareStore};

use crate::multistatus;
use crate::response::{self, ConnMode, Response};

/// Default per-connection idle deadline (RS-04): a connection that exchanges
/// no bytes for this long is closed.
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// Default maximum number of simultaneously served connections (RS-05).
pub const DEFAULT_MAX_CONNECTIONS: usize = 64;

/// Per-connection read buffer (8 KiB; request bodies are fully buffered by
/// the codec — see the crate docs on streaming).
const READ_BUF_SIZE: usize = 8 * 1024;

/// State shared by every connection task.
#[derive(Clone)]
struct Shared {
    config: ShareConfig,
    /// `ShareFs::handle` is `&mut self` and synchronous (in-memory store in
    /// tests; the worker injects the blocking `DiskStore`), so a plain std
    /// mutex held only for the dispatch is correct; no await happens under
    /// the lock. The store is type-erased (`Box<dyn ShareStore + Send>`) so
    /// the wire layer serves any backend without becoming generic.
    fs: Arc<std::sync::Mutex<ShareFs<Box<dyn ShareStore + Send>>>>,
    idle_timeout: Duration,
    /// H-33 regression observability (test-only): the accept loop publishes
    /// its live `JoinSet` length here so a test can prove completed
    /// connection tasks are reaped during the run, not only at shutdown.
    #[cfg(test)]
    tasks_gauge: Arc<AtomicUsize>,
}

/// The share HTTP server configuration + builder.
///
/// Construct with [`ShareHttp::new`] (fw_cfg [`ShareConfig`]) and bind with
/// [`ShareHttp::bind`] (explicit address, loopback enforced) or
/// [`ShareHttp::bind_loopback`] (the fw_cfg port on `127.0.0.1` — the exact
/// product wiring).
pub struct ShareHttp {
    config: ShareConfig,
    store: Box<dyn ShareStore + Send>,
    idle_timeout: Duration,
    max_connections: usize,
}

impl ShareHttp {
    /// A server for `config` over a fresh in-memory store (tests, fixtures).
    #[must_use]
    pub fn new(config: ShareConfig) -> Self {
        Self {
            config,
            store: Box::new(MemStore::new()),
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            max_connections: DEFAULT_MAX_CONNECTIONS,
        }
    }

    /// Production seam: serve a real store (e.g. `vb_share_fs::DiskStore` on
    /// the host workspace dir) instead of the in-memory default.
    #[must_use]
    pub fn with_store(mut self, store: impl ShareStore + Send + 'static) -> Self {
        self.store = Box::new(store);
        self
    }

    /// Override the per-connection idle deadline ([`DEFAULT_IDLE_TIMEOUT`]).
    #[must_use]
    pub fn with_idle_timeout(mut self, idle_timeout: Duration) -> Self {
        self.idle_timeout = idle_timeout;
        self
    }

    /// Override the simultaneous-connection bound ([`DEFAULT_MAX_CONNECTIONS`]).
    #[must_use]
    pub fn with_max_connections(mut self, max_connections: usize) -> Self {
        self.max_connections = max_connections;
        self
    }

    /// Bind `addr` (an explicit `IP:PORT`) and start serving.
    ///
    /// **Loopback is enforced**: the share is a host-internal service reached
    /// by the guest through the mux tunnel, never a network-facing listener
    /// (strict containment; `http-share.ts` hard-codes `127.0.0.1`). A port
    /// of `0` lets the OS assign one (read it back via
    /// [`ShareHttpServer::local_addr`]).
    pub async fn bind(self, addr: &str) -> io::Result<ShareHttpServer> {
        let addr: SocketAddr = addr.parse().map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "bind address must be an explicit IP:PORT (e.g. 127.0.0.1:0)",
            )
        })?;
        if !addr.ip().is_loopback() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the share binds loopback addresses only (strict containment)",
            ));
        }
        let listener = TcpListener::bind(addr).await?;
        let local_addr = listener.local_addr()?;

        let shutdown = ShutdownHandle::new();
        let shared = Arc::new(Shared {
            config: self.config,
            fs: Arc::new(std::sync::Mutex::new(ShareFs::new(self.store))),
            idle_timeout: self.idle_timeout,
            #[cfg(test)]
            tasks_gauge: Arc::new(AtomicUsize::new(0)),
        });
        let join = tokio::spawn(run_listener(
            shared,
            listener,
            shutdown.clone(),
            self.max_connections.max(1),
        ));
        Ok(ShareHttpServer { local_addr, shutdown, join: Some(join) })
    }

    /// Bind the fw_cfg port on `127.0.0.1` — the product's wiring
    /// (`http-share.ts`: `server.listen(port, "127.0.0.1")`).
    pub async fn bind_loopback(self) -> io::Result<ShareHttpServer> {
        let addr = crate::fwcfg::loopback_bind_address(self.config.port);
        self.bind(&addr).await
    }
}

/// A bound, running share server.
///
/// Dropping it triggers shutdown and aborts the accept loop (best effort);
/// call [`ShareHttpServer::shutdown`] for the graceful path.
pub struct ShareHttpServer {
    local_addr: SocketAddr,
    shutdown: ShutdownHandle,
    join: Option<tokio::task::JoinHandle<()>>,
}

impl ShareHttpServer {
    /// The address the listener is actually bound to (useful with port `0`).
    #[must_use]
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// A cheap handle that triggers shutdown (hand it to a supervisor/IPC
    /// layer without owning the server).
    #[must_use]
    pub fn shutdown_handle(&self) -> ShutdownHandle {
        self.shutdown.clone()
    }

    /// Graceful shutdown: stop accepting, let in-flight connection tasks
    /// finish (they honor the shutdown flag at their next checkpoint), and
    /// wait for the accept loop to drain.
    pub async fn shutdown(mut self) {
        self.shutdown.trigger();
        if let Some(handle) = self.join.take() {
            // A panicked accept loop surfaces as a JoinError; there is no
            // logger in this crate, and the worker layer owns restart
            // decisions, so the failure is intentionally not propagated.
            let _ = handle.await;
        }
    }
}

impl Drop for ShareHttpServer {
    fn drop(&mut self) {
        self.shutdown.trigger();
        if let Some(handle) = self.join.take() {
            handle.abort();
        }
    }
}

/// A cloneable shutdown signal: `trigger` wakes every `wait` (the flag makes
/// the broadcast race-free even for waiters that register mid-trigger).
#[derive(Clone)]
pub struct ShutdownHandle {
    flag: Arc<AtomicBool>,
    notify: Arc<Notify>,
}

impl ShutdownHandle {
    fn new() -> Self {
        Self { flag: Arc::new(AtomicBool::new(false)), notify: Arc::new(Notify::new()) }
    }

    /// Signal every connection and the accept loop to stop. Idempotent.
    pub fn trigger(&self) {
        self.flag.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    /// Whether [`ShutdownHandle::trigger`] has been called.
    #[must_use]
    pub fn is_triggered(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }

    /// Wait until shutdown is triggered (for `select!` branches).
    pub async fn wait(&self) {
        loop {
            if self.is_triggered() {
                return;
            }
            // Register the waiter *before* re-checking the flag: a trigger
            // landing between the two steps must not be missed (a bare
            // `notified().await` can, because `notify_waiters` stores no
            // permit for future waiters).
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_triggered() {
                return;
            }
            notified.await;
        }
    }
}

/// The accept loop: bounded spawns, shutdown-aware, drains on exit.
async fn run_listener(
    shared: Arc<Shared>,
    listener: TcpListener,
    shutdown: ShutdownHandle,
    max_connections: usize,
) {
    let semaphore = Arc::new(Semaphore::new(max_connections));
    let mut tasks: JoinSet<()> = JoinSet::new();
    loop {
        if shutdown.is_triggered() {
            break;
        }
        // H-33: reap every finished connection task each iteration.
        // Completed tasks are otherwise only drained after shutdown, so a
        // long-lived share server accumulated one dead task per connection
        // forever (unbounded `JoinSet` growth).
        while tasks.try_join_next().is_some() {}
        #[cfg(test)]
        shared.tasks_gauge.store(tasks.len(), Ordering::SeqCst);
        tokio::select! {
            accepted = listener.accept() => {
                let (stream, _peer) = match accepted {
                    Ok(pair) => pair,
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    // No logger here to retry against: an accept failure
                    // stops the listener (fail-closed; the worker layer
                    // owns restart decisions).
                    Err(_) => break,
                };
                // Bounded concurrency (RS-05): hold a permit for the
                // connection's lifetime — but never let the permit wait
                // swallow the shutdown signal.
                let permit = tokio::select! {
                    acquired = Arc::clone(&semaphore).acquire_owned() => match acquired {
                        Ok(permit) => permit,
                        Err(_) => break, // semaphore dropped; nothing to spawn
                    },
                    _ = shutdown.wait() => break,
                };
                let conn = Arc::clone(&shared);
                let handle = shutdown.clone();
                tasks.spawn(async move {
                    let _permit = permit;
                    serve_connection(conn, stream, handle).await;
                });
                #[cfg(test)]
                shared.tasks_gauge.store(tasks.len(), Ordering::SeqCst);
            }
            // Wake the loop when a connection finishes so the reap above
            // runs even while no new connections arrive (idle server with
            // a long-tail GET finishing). `join_next` is cancel-safe.
            Some(_) = tasks.join_next(), if !tasks.is_empty() => {}
            _ = shutdown.wait() => break,
        }
    }
    // Graceful drain: connection tasks honor the shutdown flag at every
    // checkpoint (between reads, inside reads, before responses), so this
    // completes promptly instead of waiting out idle deadlines.
    while tasks.join_next().await.is_some() {}
}

/// One connection: framed requests in, policy-checked responses out, until
/// the client closes, the deadline hits, or shutdown is triggered.
async fn serve_connection(shared: Arc<Shared>, mut stream: TcpStream, shutdown: ShutdownHandle) {
    let mut parser = RequestParser::new();
    let mut buf = [0u8; READ_BUF_SIZE];
    loop {
        if shutdown.is_triggered() {
            return;
        }
        // The shutdown branch cancels a blocked read (select! drops the
        // loser), which is what keeps the drain prompt.
        let outcome = tokio::select! {
            outcome = read_request(&mut stream, &mut parser, &mut buf, shared.idle_timeout) => outcome,
            _ = shutdown.wait() => return,
        };
        let outcome = match outcome {
            Ok(outcome) => outcome,
            // The peer died mid-read; nothing left to serve.
            Err(_) => return,
        };
        match outcome {
            ReadOutcome::Request(req) => {
                let mode = if request_wants_close(&req) { ConnMode::Close } else { ConnMode::KeepAlive };
                // M-27: dispatch locks the share fs and runs blocking
                // store I/O (`DiskStore` syscalls) — run it on the blocking
                // pool so a slow disk never parks a tokio worker thread
                // (and with it the accept loop and every other worker
                // service sharing the runtime).
                let dispatch = {
                    let shared = Arc::clone(&shared);
                    tokio::task::spawn_blocking(move || handle_request(&shared, &req, mode)).await
                };
                let mut response = match dispatch {
                    Ok(response) => response,
                    // A panicked dispatch is a store/service bug; the
                    // connection cannot be answered — drop it (the mutex
                    // poisoning a panic leaves is recovered on next lock).
                    Err(_) => return,
                };
                // Streamed GET bodies (H3): write the head, then drain the
                // store's reader in bounded chunks instead of buffering the
                // whole file in memory.
                if let Some(reader) = response.take_stream() {
                    // H-32: the head promised exactly `Content-Length`
                    // bytes and the body must deliver exactly that many.
                    // The share root is a live workspace — a concurrent
                    // host-side truncation or append would otherwise
                    // desynchronize the client's framing (extra bytes leak
                    // into the next response, or a short body leaves the
                    // client hanging on a keep-alive connection).
                    let expected = response
                        .headers
                        .iter()
                        .find(|(name, _)| name.eq_ignore_ascii_case("Content-Length"))
                        .and_then(|(_, value)| value.parse::<u64>().ok())
                        .unwrap_or(0);
                    if !matches!(
                        write_all_or_shutdown(&mut stream, &response.head_bytes(), &shutdown).await,
                        Ok(true)
                    ) {
                        return;
                    }
                    let sent = match pump_reader(&mut stream, reader, expected, &shutdown).await {
                        Ok(sent) => sent,
                        Err(_) => return,
                    };
                    if sent < expected {
                        // Short body (store truncation mid-stream, or the
                        // pump interrupted by shutdown): never keep-alive a
                        // truncated response — the client would parse the
                        // next response as body bytes. Close instead.
                        return;
                    }
                } else if !matches!(
                    write_all_or_shutdown(&mut stream, &response.serialize(), &shutdown).await,
                    Ok(true)
                ) {
                    return;
                }
                if mode == ConnMode::Close {
                    return;
                }
            }
            ReadOutcome::ParseError(err) => {
                // 400 + close: the codec contract — a broken head is never
                // re-parsed on this connection.
                let response = response::from_parse_error(&err, ConnMode::Close);
                let _ = stream.write_all(&response.serialize()).await;
                return;
            }
            ReadOutcome::Eof | ReadOutcome::Idle => return,
        }
    }
}

/// What one `read_request` call yielded.
enum ReadOutcome {
    /// A complete request (head + `Content-Length` body) was framed.
    Request(ParsedRequest),
    /// The buffered head is malformed; the connection must die (400 + close).
    ParseError(RequestParseError),
    /// The peer closed (EOF).
    Eof,
    /// The idle deadline elapsed before a complete request arrived.
    Idle,
}

/// Read + frame requests until one is complete, the peer closes, the idle
/// deadline hits, or a read fails.
async fn read_request(
    stream: &mut TcpStream,
    parser: &mut RequestParser,
    buf: &mut [u8],
    idle_timeout: Duration,
) -> io::Result<ReadOutcome> {
    loop {
        // Yield an already-buffered (pipelined) request first; a broken
        // buffered head is reported immediately.
        match parser.try_parse() {
            Ok(Some(request)) => return Ok(ReadOutcome::Request(request)),
            Ok(None) => {}
            Err(err) => return Ok(ReadOutcome::ParseError(err)),
        }
        let n = tokio::select! {
            read = stream.read(buf) => read?,
            // The deadline restarts per received chunk: activity (even
            // partial) keeps the connection alive; silence kills it.
            _ = tokio::time::sleep(idle_timeout) => return Ok(ReadOutcome::Idle),
        };
        if n == 0 {
            return Ok(ReadOutcome::Eof);
        }
        parser.feed(&buf[..n]);
    }
}

/// Keep-alive decision, per HTTP version semantics: HTTP/1.0 connections
/// close unless `Connection: keep-alive` is present; HTTP/1.1 connections
/// keep alive unless `Connection: close` is.
fn request_wants_close(req: &ParsedRequest) -> bool {
    let connection = req.headers.get("Connection").map(str::to_ascii_lowercase);
    match (req.http_version, connection) {
        (HttpVersion::V1_0, Some(connection)) => !connection.contains("keep-alive"),
        (HttpVersion::V1_0, None) => true,
        (HttpVersion::V1_1, Some(connection)) => connection.contains("close"),
        (HttpVersion::V1_1, None) => false,
    }
}

/// Chunk size for streamed response bodies (H3): the store reader fills it,
/// the socket drains it, repeat — no file is ever materialized whole. This
/// is the same bounded-chunk contract as `vb_share_fs::DISK_IO_CHUNK_BYTES`
/// (kept local: the wire layer must not grow a dependency on the adapter).
const STREAM_CHUNK_BYTES: usize = 64 * 1024;

/// `write_all` that gives up when shutdown is triggered (M-27): a client
/// that stopped reading (full TCP window) must not hang the shutdown drain.
/// Cancelling mid-write is safe here — the caller tears the connection down
/// either way. `Ok(true)` wrote everything; `Ok(false)` means shutdown won.
async fn write_all_or_shutdown(
    stream: &mut TcpStream,
    bytes: &[u8],
    shutdown: &ShutdownHandle,
) -> io::Result<bool> {
    tokio::select! {
        written = stream.write_all(bytes) => { written?; Ok(true) }
        _ = shutdown.wait() => Ok(false),
    }
}

/// Pump a streamed body to the socket in bounded chunks, capped to the
/// `Content-Length` the head promised (H-32: a concurrent host-side append
/// must not leak bytes past the declared length). The blocking store read
/// runs on the blocking pool (M-27: disk I/O never parks a tokio worker
/// thread), and both the read join and the socket write honor the shutdown
/// broadcast — a stalled disk or a stalled client cannot hang the drain
/// (the detached blocking read finishes on its own once the store
/// unblocks; the connection task does not wait for it). Returns the number
/// of body bytes written; `sent < expected` means the body was truncated
/// (short EOF or shutdown) and the caller must close the connection.
async fn pump_reader(
    stream: &mut TcpStream,
    mut reader: Box<dyn std::io::Read + Send>,
    expected: u64,
    shutdown: &ShutdownHandle,
) -> io::Result<u64> {
    let mut chunk = vec![0u8; STREAM_CHUNK_BYTES];
    let mut sent: u64 = 0;
    loop {
        if sent >= expected || shutdown.is_triggered() {
            return Ok(sent);
        }
        let want = std::cmp::min(expected - sent, STREAM_CHUNK_BYTES as u64) as usize;
        let join = tokio::task::spawn_blocking(move || {
            let read = reader.read(&mut chunk[..want]);
            (reader, chunk, read)
        });
        let (reader_, chunk_buf, read) = tokio::select! {
            joined = join => match joined {
                Ok(triple) => triple,
                Err(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "stream reader task died",
                    ));
                }
            },
            _ = shutdown.wait() => return Ok(sent),
        };
        reader = reader_;
        chunk = chunk_buf;
        let n = read?;
        if n == 0 {
            return Ok(sent);
        }
        sent += n as u64;
        if !write_all_or_shutdown(stream, &chunk[..n], shutdown).await? {
            return Ok(sent);
        }
    }
}

/// Policy + service dispatch for one request → wire response.
fn handle_request(shared: &Shared, req: &ParsedRequest, mode: ConnMode) -> Response {
    let policy_request = PolicyRequest::from_parsed(req);
    match policy::evaluate(&shared.config, &policy_request) {
        PolicyOutcome::Allowed { path, .. } => {
            // MKCOL body refusal AFTER policy — auth first, the oracle's
            // order (W5-F7): `nephele/dist/Methods/MKCOL.js` only faces the
            // body while `create` streams it, so parent/resource checks win
            // over the 415. The codec's trim semantics (blank bodies are
            // "no body") decide; a would-be 201 with a non-blank body is the
            // 415, while 409/403/405 keep their service statuses. Preflight
            // the store exactly like `ShareFs::mkcol` would so nothing is
            // created for the refused request.
            if req.method == WebDavMethod::Mkcol
                && vb_webdav::mkcol::check_body(Some(req.body.as_slice())).is_err()
            {
                let store_path = StorePath::from(&path);
                let would_create = {
                    let fs = shared.fs.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    let store = fs.store();
                    !store_path.is_root()
                        && !store_path.ancestors_including_self().iter().any(|a| {
                            store.kind(a) == Some(EntryKind::Symlink)
                        })
                        && store.kind(&store_path.parent().expect("non-root has a parent"))
                            == Some(EntryKind::Collection)
                        && store.kind(&store_path).is_none()
                };
                if would_create {
                    return response::unsupported_media_type(mode);
                }
            }

            // The policy layer has already validated Depth for the methods
            // that carry semantics; `from_header` defaults a missing header
            // to infinity (source behaviour), and any unparseable value
            // (ignored by the policy for other methods) falls back to it.
            let depth =
                PropfindDepth::from_header(req.headers.get("Depth")).unwrap_or(PropfindDepth::Infinity);
            // MOVE reads `Destination`/`Overwrite` (express `req.get`:
            // case-insensitive, first value wins — same as the policy layer's
            // Authorization/Depth extraction).
            let headers = RequestHeaders {
                destination: req.headers.get("Destination"),
                overwrite: req.headers.get("Overwrite"),
            };
            let (outcome, stream) = {
                let mut fs = shared.fs.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                let outcome = fs.handle(&req.method, &path, depth, Some(&req.body), headers);
                // A streamed GET's reader is opened under the same lock as
                // the dispatch (the service just validated existence/kind);
                // a store error here is the race answer the service would
                // have mapped itself.
                let stream = match &outcome.body {
                    BodyClass::StreamFile { .. } => {
                        let store_path = StorePath::from(&path);
                        match fs.store().open_read(&store_path) {
                            Ok(reader) => Some(reader),
                            Err(err) => {
                                drop(fs);
                                return response::from_store_error(&err, mode);
                            }
                        }
                    }
                    _ => None,
                };
                (outcome, stream)
            };
            // PROPFIND 207s render through the vb-webdav codec, honoring the
            // request body's prop/allprop/include/propname selection (the
            // oracle parses the body only after the resource lookup, so a
            // malformed body on a missing target stays a 404).
            if req.method == WebDavMethod::Propfind {
                if let BodyClass::Multistatus { entries } = &outcome.body {
                    return match multistatus::render_propfind(entries, Some(&req.body)) {
                        Ok(xml) => response::multistatus(xml, mode),
                        Err(err) => response::bad_request_body(err.message(), mode),
                    };
                }
            }
            let response = response::from_outcome(&outcome, mode);
            match stream {
                Some(reader) => response.with_stream(reader),
                None => response,
            }
        }
        PolicyOutcome::Refused(err) => response::from_share_error(&err, mode),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// H-33 regression: completed connection tasks must be reaped by the
    /// accept loop while it runs, not only after shutdown. Pre-fix the
    /// `JoinSet` accumulated every finished task (unbounded leak on a
    /// long-lived share server); the gauge publishes `tasks.len()` so the
    /// drain is observable. Red pre-fix: the gauge stays at the number of
    /// served connections; green post-fix: it returns to 0.
    #[tokio::test]
    async fn accept_loop_reaps_completed_connection_tasks() {
        let token = vb_share::config::ShareToken::parse("0123456789abcdef0123456789abcdef")
            .expect("fixture token");
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let gauge = Arc::new(AtomicUsize::new(0));
        let shared = Arc::new(Shared {
            config: ShareConfig::new(0, token),
            fs: Arc::new(std::sync::Mutex::new(ShareFs::new(Box::new(MemStore::new())))),
            idle_timeout: Duration::from_secs(30),
            tasks_gauge: Arc::clone(&gauge),
        });
        let shutdown = ShutdownHandle::new();
        let loop_handle =
            tokio::spawn(run_listener(Arc::clone(&shared), listener, shutdown.clone(), 64));

        // 24 short-lived connections, each fully served and closed by the
        // server (`Connection: close`).
        for _ in 0..24 {
            let mut stream = TcpStream::connect(addr).await.expect("connect");
            stream
                .write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
                .await
                .expect("write");
            let mut sink = [0u8; 128];
            let _ = stream.read(&mut sink).await;
        }

        // Every connection task has finished (each socket was closed by the
        // server); the accept loop must drain the finished ones: the gauge
        // returns to 0 within a bounded time.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while gauge.load(Ordering::SeqCst) > 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let leaked = gauge.load(Ordering::SeqCst);
        shutdown.trigger();
        let _ = loop_handle.await;
        assert_eq!(leaked, 0, "completed connection tasks must be reaped in the accept loop");
    }
}