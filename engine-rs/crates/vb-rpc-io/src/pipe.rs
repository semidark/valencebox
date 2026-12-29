//! win32 control-plane transport: the pipe binder + accept thread.
//!
//! The TS oracle serves the control protocol over named pipes on Windows:
//! `sock.ts:21-25` maps `worker.sock` to `\\.\pipe\valencebox-<scope16>-<name>`
//! and `worker-main.ts` treats the FIRST pipe instance as the per-VM lock
//! (`FILE_FLAG_FIRST_PIPE_INSTANCE`, second bind fails EADDRINUSE just like a
//! POSIX socket file; a crashed server's pipe vanishes with the process — no
//! stale-file case).
//!
//! # Why this thread exists (IOCP driver binding)
//!
//! tokio's named-pipe types register the OS handle with the I/O driver of
//! the runtime that calls [`ServerOptions::create`] — eagerly, at
//! construction (`PollEvented::new`), and the handle is then bound to that
//! runtime's completion port for its lifetime (mio's `check_association`
//! refuses re-registration with a different registry). Unlike the unix
//! socket path (which converts to std and re-registers on the connection
//! thread's own runtime), a `NamedPipeServer` must be created AND polled on
//! ONE runtime forever.
//!
//! So on win32 the lock, the accept loop and every connection pump share a
//! dedicated OS thread with a current-thread tokio runtime:
//!
//! 1. the **binder phase** runs the oracle's stale-rebind loop (create
//!    first instance → probe → retry ≤10 × 200 ms, decided by
//!    `vb_worker::ownership::decide_bind` — the loop lives in `vb-workerd`
//!    `lock.rs`, this crate only performs the pipe effects here);
//! 2. the **accept phase** ([`PipeServerThread::serve`]) keeps one pending
//!    instance armed at all times (the doc'd tokio pattern: never drop the
//!    only pending instance, or clients see transient `NotFound`), and runs
//!    every accepted connection as a `LocalSet` task on the same runtime.
//!    This mirrors the oracle's single-threaded libuv event loop (Node has
//!    no thread-per-connection either); per-connection error isolation is
//!    preserved because a panicking local task fails alone (the runtime and
//!    the other connections continue).
//!
//! The lock is bind-before-publication (OWN-02): [`PipeServerThread::create_first_instance`]
//! succeeds only for the worker that wins `FILE_FLAG_FIRST_PIPE_INSTANCE`,
//! and the pidfile is published by the caller after that. Early client
//! connections made before [`PipeServerThread::serve`] are not lost: a client
//! can complete `CreateFile` while no `ConnectNamedPipe` is pending, and the
//! first `connect()` on the armed instance then returns immediately with
//! ERROR_PIPE_CONNECTED — the win32 equivalent of the oracle's early-socket
//! queue.
//!
//! Security boundary: the pipe's default DACL plus the RPC auth nonce gate
//! every connection — the exact oracle model (`worker-main.ts:284-287` and
//! the `authNonce` comment at :509-510: "required on every connection, win32
//! especially, where named pipes carry the token's default DACL"). No ACL
//! hardening is attempted (spike-dependencies.md §8.4 HOLDS windows-sys
//! unless a spike proves tokio's surface insufficient).
//!
//! Shutdown mirrors the unix server: the accept loop observes the shared
//! shutdown watch, each connection registers a completion channel, and
//! `ControlServerHandle::shutdown` drains within its deadline, counting
//! stragglers as abandoned (their pipes close with the runtime when the
//! thread exits — peers see EOF).

use std::sync::mpsc::Receiver as StdReceiver;
use std::sync::{Arc, Mutex};

use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions};
use tokio::sync::{mpsc, oneshot, watch, OwnedSemaphorePermit, Semaphore};
use tokio::task::LocalSet;

use crate::connection::{self, ConnSettings};
use crate::error::Error;
use crate::server::{ControlServerHandle, ControlServerOptions, MAX_CONNECTIONS};

/// How long the accept loop waits for a fresh pending instance after a
/// creation hiccup before retrying (safe-Rust stand-in for a hot spin).
const ARM_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(100);
/// How long the win32 accept thread waits for straggler connections to
/// finish after the accept loop stopped, before abandoning them (the
/// caller's `ControlServerHandle::shutdown` deadline remains authoritative
/// for the return value; this bounds the detached thread's own linger).
const EXIT_GRACE: std::time::Duration = std::time::Duration::from_secs(1);

/// Driver-bound owner of the win32 control pipe for one worker.
///
/// Spawns the dedicated pipe thread (current-thread tokio runtime). The
/// thread performs every pipe effect: first-instance create (the lock),
/// liveness probes, and — after [`serve`](Self::serve) — the accept loop
/// plus all per-connection pumps. The bound instance never leaves the
/// thread (IOCP driver binding, see the module docs).
///
/// Dropping the handle asks the thread to stop; the bound pipe's OS name
/// vanishes when the thread exits and the instance handle closes (the
/// "pipes vanish with the process" property of `sock.ts:15-16`).
pub struct PipeServerThread {
    tx: mpsc::Sender<PipeCmd>,
}

enum PipeCmd {
    /// Create the FIRST pipe instance (FILE_FLAG_FIRST_PIPE_INSTANCE — the
    /// lock). `Err` is the raw OS error for the caller's classification.
    CreateFirst {
        reply: oneshot::Sender<std::io::Result<()>>,
    },
    /// Best-effort liveness probe: can a client open the pipe right now?
    Probe {
        reply: oneshot::Sender<bool>,
    },
    /// Enter the accept phase with the RPC settings. Consumes the bound
    /// instance; the reply carries the running-server handle.
    Serve {
        opts: ControlServerOptions,
        reply: oneshot::Sender<Result<ControlServerHandle, Error>>,
    },
    /// Stop, closing the bound instance (name released).
    Stop,
}

impl PipeServerThread {
    /// Spawn the pipe thread for `pipe_name` (e.g.
    /// `\\.\pipe\valencebox-<scope16>-worker`). The thread is idle until
    /// [`create_first_instance`](Self::create_first_instance) is called.
    ///
    /// # Errors
    ///
    /// `Err` when the OS thread cannot be spawned.
    pub fn spawn(pipe_name: impl Into<String>) -> std::io::Result<PipeServerThread> {
        let pipe_name = pipe_name.into();
        let (tx, mut rx) = mpsc::channel::<PipeCmd>(16);
        std::thread::Builder::new()
            .name("vb-rpc-io-pipe".to_owned())
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build();
                let Ok(runtime) = runtime else { return };
                runtime.block_on(async move {
                    let mut bound: Option<NamedPipeServer> = None;
                    while let Some(cmd) = rx.recv().await {
                        match cmd {
                            PipeCmd::CreateFirst { reply } => {
                                // Safe Rust: `create` is tokio's safe wrapper
                                // over CreateNamedPipeW with FIRST_PIPE_INSTANCE.
                                match ServerOptions::new()
                                    .first_pipe_instance(true)
                                    .create(pipe_name.as_str())
                                {
                                    Ok(instance) => {
                                        let already = bound.replace(instance).is_some();
                                        let result = if already {
                                            Err(std::io::Error::new(
                                                std::io::ErrorKind::AlreadyExists,
                                                "pipe server already bound",
                                            ))
                                        } else {
                                            Ok(())
                                        };
                                        let _ = reply.send(result);
                                    }
                                    Err(e) => {
                                        let _ = reply.send(Err(e));
                                    }
                                }
                            }
                            PipeCmd::Probe { reply } => {
                                // `open` is a synchronous CreateFileW; on an
                                // armed (listening) instance it succeeds
                                // immediately, on a dead name it fails
                                // immediately, and on an all-instances-busy
                                // pipe it waits up to the pipe's default
                                // timeout (~50 ms) — the same bounded block
                                // libuv's probe performs on its loop thread.
                                let alive = ClientOptions::new().open(pipe_name.as_str()).is_ok();
                                let _ = reply.send(alive);
                            }
                            PipeCmd::Serve { opts, reply } => match bound.take() {
                                None => {
                                    let _ = reply.send(Err(Error::Io(
                                        "win32 control pipe: serve before a bound first instance".into(),
                                    )));
                                }
                                Some(first) => {
                                    serve_accept(first, pipe_name.clone(), opts, reply).await;
                                    return;
                                }
                            },
                            PipeCmd::Stop => return,
                        }
                    }
                });
            })
            .map_err(|e| std::io::Error::new(e.kind(), format!("vb-rpc-io-pipe thread: {e}")))?;
        Ok(PipeServerThread { tx })
    }

    /// Bind the FIRST instance of the pipe (the per-VM lock). `Ok` means
    /// this worker owns the pipe name; `Err` carries the raw OS error for
    /// the caller's EADDRINUSE classification (ERROR_ACCESS_DENIED /
    /// ERROR_PIPE_BUSY → taken).
    pub async fn create_first_instance(&self) -> std::io::Result<()> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(PipeCmd::CreateFirst { reply: reply_tx })
            .await
            .map_err(|_| std::io::Error::other("win32 pipe thread gone"))?;
        reply_rx
            .await
            .map_err(|_| std::io::Error::other("win32 pipe thread gone"))?
    }

    /// Liveness probe on the pipe name (oracle `probeSocket`: a client
    /// open that succeeds within a short window). `true` = something live
    /// answers on the name — the caller refuses the lock (OWN-02).
    pub async fn probe(&self) -> bool {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self.tx.send(PipeCmd::Probe { reply: reply_tx }).await.is_err() {
            return false;
        }
        // Mirrors the unix probe's short timeout; the binder thread's own
        // CreateFileW block is bounded (~pipe default timeout) so this
        // upper bound is defensive only.
        tokio::time::timeout(std::time::Duration::from_millis(250), reply_rx)
            .await
            .map(|r| r.unwrap_or(false))
            .unwrap_or(false)
    }

    /// Enter the accept phase: serve every client on the bound pipe with
    /// `opts`, on this thread's runtime. Returns the running-server handle
    /// (same type as the unix path — shutdown/drain semantics identical).
    ///
    /// # Errors
    ///
    /// [`Error::Io`] if the pipe was not bound first.
    pub async fn serve(self, opts: ControlServerOptions) -> Result<ControlServerHandle, Error> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(PipeCmd::Serve { opts, reply: reply_tx })
            .await
            .map_err(|_| Error::Io("win32 pipe thread gone".into()))?;
        reply_rx
            .await
            .map_err(|_| Error::Io("win32 pipe thread gone".into()))?
    }

    /// Best-effort stop (name released when the thread exits). Idempotent.
    pub fn stop(&self) {
        let _ = self.tx.try_send(PipeCmd::Stop);
    }
}

impl Drop for PipeServerThread {
    fn drop(&mut self) {
        self.stop();
    }
}

impl std::fmt::Debug for PipeServerThread {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PipeServerThread").finish_non_exhaustive()
    }
}

/// The accept phase. Runs on the pipe thread's runtime; never returns until
/// the server is told to shut down (it is the thread's root future after
/// `serve`).
async fn serve_accept(
    first: NamedPipeServer,
    name: String,
    opts: ControlServerOptions,
    reply: oneshot::Sender<Result<ControlServerHandle, Error>>,
) {
    let settings = Arc::new(opts.into_conn_settings());
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (accept_done_tx, accept_done_rx) = std::sync::mpsc::channel();
    let connections: Arc<Mutex<Vec<StdReceiver<()>>>> = Arc::new(Mutex::new(Vec::new()));
    let permits = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let handle = ControlServerHandle::new(shutdown_tx, accept_done_rx, Arc::clone(&connections));
    let _ = reply.send(Ok(handle));

    let local = LocalSet::new();
    // Bind the reference OUTSIDE the coroutine: inside an `async move`
    // block, `&local` would capture `local` by value (moving it), which
    // then collides with the `run_until` receiver borrow. `local_ref` is a
    // `Copy` reference; its borrow ends after the await below, freeing
    // `local` for the drain.
    let local_ref = &local;
    let conns = Arc::clone(&connections);
    local
        .run_until(async move {
            accept_loop(first, &name, settings, shutdown_rx, conns, permits, accept_done_tx, local_ref).await;
        })
        .await;
    // Drain remaining connection tasks within a bounded grace; stragglers
    // are dropped with the runtime when this future returns (their clients
    // see EOF) and are reported as abandoned via `ControlServerHandle::shutdown`.
    let _ = tokio::time::timeout(EXIT_GRACE, local).await;
}

/// The win32 accept loop: keep one pending instance armed at all times,
/// hand each connected instance to a `LocalSet` connection task, and stop
/// on the shutdown watch (dropping the pending instance closes the pipe
/// name; a fresh connect then fails — the oracle's socket-equivalent
/// refusal).
#[allow(clippy::too_many_arguments)]
async fn accept_loop(
    first: NamedPipeServer,
    name: &str,
    settings: Arc<ConnSettings>,
    mut shutdown_rx: watch::Receiver<bool>,
    connections: Arc<Mutex<Vec<StdReceiver<()>>>>,
    permits: Arc<Semaphore>,
    accept_done: std::sync::mpsc::Sender<()>,
    local: &LocalSet,
) {
    let mut pending: Option<NamedPipeServer> = Some(first);
    loop {
        let Some(instance) = pending.as_ref() else {
            // No pending instance (re-arm hiccup after a connect): back off
            // briefly, then retry the create.
            tokio::select! {
                biased;
                _ = shutdown_rx.changed() => break,
                _ = tokio::time::sleep(ARM_RETRY_DELAY) => {}
            }
            if let Ok(next) = ServerOptions::new().create(name) {
                pending = Some(next);
            }
            continue;
        };
        tokio::select! {
            biased;
            _ = shutdown_rx.changed() => break,
            result = instance.connect() => {
                match result {
                    Ok(()) => {
                        // Safe Rust: `connect` completed — move the
                        // connected instance into its own connection task
                        // (same thread, same runtime, same driver).
                        let connected = pending.take().expect("select holds the instance");
                        // M-09 admission: beyond the cap the instance is
                        // dropped unserved (the client sees its pipe close).
                        // R2-M07: the acquired permit is handed to the
                        // connection task directly — the pre-fix re-acquire
                        // dropped the admission permit after the check and
                        // took a second one inside `spawn_pipe_connection`,
                        // double-counting against the semaphore.
                        if let Ok(permit) = permits.clone().try_acquire_owned() {
                            spawn_pipe_connection(
                                connected,
                                Arc::clone(&settings),
                                shutdown_rx.clone(),
                                &connections,
                                permit,
                                local,
                            );
                        }
                    }
                    Err(_) => {
                        // Connect failed (client vanished mid-open or an
                        // OS error): the instance is spent; replace it.
                        pending.take();
                    }
                }
                // Re-arm eagerly: clients must never find the name without
                // a listening instance (the tokio doc'd pattern, and the
                // oracle's steady state). If the create fails here the
                // `None` arm above retries with backoff.
                if pending.is_none() {
                    if let Ok(next) = ServerOptions::new().create(name) {
                        pending = Some(next);
                    }
                }
            }
        }
    }
    drop(pending);
    // Stop accepting: no pending instance stays armed, so a fresh client
    // open fails instead of queueing (mirrors the unix "the listener is
    // gone" comment).
    let _ = accept_done.send(());
}

/// One accepted pipe connection as a `LocalSet` task on the accept thread:
/// identical pump to the unix path, plus the completion signal for
/// `ControlServerHandle::shutdown` accounting. A panic inside the pump
/// fails only this task (tokio records it on the JoinHandle); the accept
/// loop and every other connection continue.
fn spawn_pipe_connection(
    instance: NamedPipeServer,
    settings: Arc<ConnSettings>,
    shutdown_rx: watch::Receiver<bool>,
    connections: &Arc<Mutex<Vec<StdReceiver<()>>>>,
    permit: OwnedSemaphorePermit,
    local: &LocalSet,
) {
    // M-09: prune completion channels whose connection already finished, so
    // the drain set stays bounded by the live-connection count.
    let mut pending = connections
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    pending.retain(|done| matches!(done.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)));
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    pending.push(done_rx);
    drop(pending);
    local.spawn_local(async move {
        connection::run(instance, settings, shutdown_rx).await;
        drop(permit);
        let _ = done_tx.send(());
    });
}
