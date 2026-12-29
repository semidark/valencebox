//! The control server: owns the bound `UnixListener`, accepts clients and
//! gives each connection its own thread + runtime + mux channel + session.
//!
//! The caller (vb-workerd) binds `worker.sock` as part of its worker lock
//! and hands the live [`UnixListener`] here — the lock and the listener
//! lifetime stay with the caller's startup code, this crate only serves it.
//!
//! Threading model (forced by `vb_mux::MuxChannel: !Send`, same pattern as
//! `vb-mux-io`): one dedicated OS thread with a current-thread tokio
//! runtime for the accept loop, and one more per accepted connection. All
//! cross-thread signalling uses runtime-agnostic primitives (`tokio::sync`
//! watch/oneshot sends, `std::sync::mpsc` completion channels) so no thread
//! ever blocks on another runtime's context.
//!
//! win32: the TS oracle serves the identical protocol over named pipes on
//! Windows (`worker.sock` maps to `\\.\pipe\valencebox-<scope16>-<name>`).
//! [`PipeServerThread`](crate::PipeServerThread) (cfg `windows`, `pipe.rs`)
//! is the win32 twin of this accept path: same [`ControlServerOptions`] and
//! the same [`ControlServerHandle`] shutdown/drain contract, hosted on a
//! dedicated pipe thread (a named-pipe handle is bound to one runtime's I/O
//! driver for life, so win32 connections share the accept thread's runtime
//! instead of getting per-connection threads). Everything below is the
//! POSIX (`UnixListener`) path.

use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::watch;
#[cfg(unix)]
use tokio::sync::Semaphore;

#[cfg(unix)]
use tokio::net::{UnixListener, UnixStream};

use vb_mux::PING_INTERVAL_MS;
use vb_rpc::ServerConfig;

#[cfg(unix)]
use crate::connection::{self, ConnSettings, OnRequestFn, StreamDoneFn, StreamHandlerFn};
#[cfg(not(unix))]
use crate::connection::{ConnSettings, OnRequestFn, StreamDoneFn, StreamHandlerFn};
use crate::error::Error;
use crate::methods::MethodRegistry;

/// Hard cap on concurrently accepted connections (M-09 admission policy):
/// each POSIX connection owns an OS thread (and every connection, on any
/// transport, owns a mux channel + bounded queues + an RPC session), so an
/// un-capped flood of local clients would exhaust OS threads. The control
/// plane serves a handful of CLI/UI clients; 64 is generous. Connections
/// beyond the cap are refused immediately (the peer sees EOF).
pub(crate) const MAX_CONNECTIONS: usize = 64;

/// Tunables for [`ControlServer::spawn`].
pub struct ControlServerOptions {
    /// Protocol/build/pid/nonce identity reported by `vm.hello` (RPC-02:
    /// when `auth_nonce` is set it gates every request, `stop` included).
    pub config: ServerConfig,
    /// The method table (`vm.get` / `vm.start` / `vm.stop` provided by the
    /// caller; `vm.hello` is built into `vb-rpc`).
    pub methods: Arc<dyn MethodRegistry>,
    /// Delegation for `attach` / `fwd:<port>` streams. Without it those
    /// targets are refused (OPEN_FAIL) like the oracle's missing handler.
    pub on_stream: Option<StreamHandlerFn>,
    /// Pre-accept refusal for delegated targets (single-attach busy,
    /// tunnel-not-up): `Some(message)` answers OPEN with OPEN_FAIL + the
    /// message, mirroring the oracle's `onStream` throw.
    pub stream_gate: Option<crate::connection::StreamGateFn>,
    /// Teardown trail for accepted bridged streams (H-22): called exactly
    /// once per stream — on `StreamDone`, or at connection teardown for any
    /// bridge the connection died with (including the case where the
    /// stream handler never ran). This is the rollback channel for
    /// reservations made synchronously inside `stream_gate` (e.g.
    /// vb-workerd's single-attach slot).
    pub stream_done: Option<StreamDoneFn>,
    /// Accept-time claim trail (R2-H05): called once per accepted bridged
    /// stream — id + target — before the handler spawns. The mirror of
    /// `stream_done`: binds a reservation made in `stream_gate` (which has
    /// no stream id yet) to the accepted stream id.
    pub accept_claim: Option<crate::connection::StreamClaimFn>,
    /// Observability trail (TS `onRequest`): method + `op` per request.
    pub on_request: Option<OnRequestFn>,
    /// Real-time cadence driving mux liveness ticks (default: half the
    /// 10 s PING interval).
    pub tick_interval: Duration,
    /// Deadline for every bridge command reply (RS-04, default: 30 s).
    pub cmd_timeout: Duration,
}

impl ControlServerOptions {
    /// Options with the design defaults (nonce-less config as given, 5 s
    /// tick, 30 s command deadline).
    #[must_use]
    pub fn new(config: ServerConfig, methods: Arc<dyn MethodRegistry>) -> Self {
        Self {
            config,
            methods,
            on_stream: None,
            stream_gate: None,
            stream_done: None,
            accept_claim: None,
            on_request: None,
            tick_interval: Duration::from_millis(PING_INTERVAL_MS / 2),
            cmd_timeout: Duration::from_secs(30),
        }
    }

    /// Fold into the per-server settings shared by every connection. Used
    /// by the POSIX path ([`ControlServer::spawn`]) and the win32 path
    /// ([`crate::PipeServerThread::serve`]) alike, so both transports serve
    /// byte-identical sessions.
    pub(crate) fn into_conn_settings(self) -> ConnSettings {
        ConnSettings {
            config: self.config,
            methods: self.methods,
            on_stream: self.on_stream,
            stream_gate: self.stream_gate,
            stream_done: self.stream_done,
            accept_claim: self.accept_claim,
            on_request: self.on_request,
            tick_interval: self.tick_interval,
            cmd_timeout: self.cmd_timeout,
        }
    }
}

/// The control-plane RPC server over `worker.sock` (POSIX only; win32 is
/// served by [`crate::PipeServerThread`] with the same options/handle
/// contract).
#[cfg(unix)]
pub struct ControlServer;

#[cfg(unix)]
impl ControlServer {
    /// Start serving `listener`. Returns immediately; the accept loop runs
    /// on its own thread. Dropping the returned handle (or
    /// [`ControlServerHandle::shutdown`]) stops the server.
    ///
    /// # Errors
    ///
    /// [`Error::Io`] when the accept thread cannot be spawned.
    pub fn spawn(listener: UnixListener, opts: ControlServerOptions) -> Result<ControlServerHandle, Error> {
        let settings = Arc::new(opts.into_conn_settings());
        // tokio IO objects are bound to the runtime that created them;
        // hand the bound listener over as std and re-register it on the
        // accept thread's own runtime.
        let std_listener = listener
            .into_std()
            .map_err(|err| Error::Io(format!("worker.sock into_std: {err}")))?;
        std_listener
            .set_nonblocking(true)
            .map_err(|err| Error::Io(format!("worker.sock nonblocking: {err}")))?;
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (accept_done_tx, accept_done_rx) = std::sync::mpsc::channel();
        let connections: Arc<Mutex<Vec<Receiver<()>>>> = Arc::new(Mutex::new(Vec::new()));
        let accept_connections = Arc::clone(&connections);
        let permits = Arc::new(Semaphore::new(MAX_CONNECTIONS));
        let accept_permits = Arc::clone(&permits);
        let describe = "worker.sock accept loop".to_owned();
        std::thread::Builder::new()
            .name("vb-rpc-io-accept".to_owned())
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
                match runtime {
                    Ok(runtime) => {
                        // from_std registers with the *current* runtime, so
                        // the conversion happens inside block_on.
                        runtime.block_on(accept_loop(
                            std_listener,
                            settings,
                            shutdown_rx,
                            accept_connections,
                            accept_permits,
                            accept_done_tx,
                        ));
                    }
                    Err(_) => {
                        let _ = accept_done_tx.send(());
                    }
                }
            })
            .map_err(|err| Error::Io(format!("{describe}: {err}")))?;
        Ok(ControlServerHandle::new(
            shutdown_tx,
            accept_done_rx,
            connections,
        ))
    }
}

/// Running-server handle. Shutdown is graceful: the listener is dropped
/// (no new connections), every live connection is asked to flush and close,
/// and the drain waits up to the caller's deadline.
pub struct ControlServerHandle {
    shutdown_tx: watch::Sender<bool>,
    accept_done_rx: Receiver<()>,
    connections: Arc<Mutex<Vec<Receiver<()>>>>,
}

impl std::fmt::Debug for ControlServerHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ControlServerHandle").finish_non_exhaustive()
    }
}

impl ControlServerHandle {
    /// Running-server handle used by both transports: the POSIX accept
    /// thread constructs it here, the win32 pipe thread ([`pipe.rs`])
    /// constructs the same shape over its `LocalSet` connections.
    pub(crate) fn new(
        shutdown_tx: watch::Sender<bool>,
        accept_done_rx: Receiver<()>,
        connections: Arc<Mutex<Vec<Receiver<()>>>>,
    ) -> Self {
        Self {
            shutdown_tx,
            accept_done_rx,
            connections,
        }
    }

    /// Stop accepting, drain live connections within `drain`, and finish.
    ///
    /// # Errors
    ///
    /// [`Error::Timeout`] if the accept loop does not stop within `drain`;
    /// [`Error::DrainTimeout`] if some connections outlive the deadline
    /// (they are abandoned, not killed — safe Rust cannot stop a thread).
    pub fn shutdown(self, drain: Duration) -> Result<(), Error> {
        let _ = self.shutdown_tx.send(true);
        let deadline = std::time::Instant::now() + drain;
        // The accept loop must stop first: it registers a completion
        // channel per connection at spawn time, so the set is final only
        // after it exits.
        self.accept_done_rx
            .recv_timeout(drain)
            .map_err(|_| Error::Timeout)?;
        let pending: Vec<Receiver<()>> = {
            let mut guard = self.connections.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut *guard)
        };
        let mut abandoned = 0usize;
        for done in pending {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            match done.recv_timeout(remaining) {
                // Disconnected means the connection thread never ran (or
                // died without a completion); nothing is left to drain.
                Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => abandoned += 1,
            }
        }
        if abandoned == 0 {
            Ok(())
        } else {
            Err(Error::DrainTimeout { abandoned })
        }
    }
}

impl Drop for ControlServerHandle {
    fn drop(&mut self) {
        // Best effort: a dropped handle stops the server (the watch
        // disconnect alone also wakes the accept loop and every pump).
        let _ = self.shutdown_tx.send(true);
    }
}

/// The accept loop: one connection thread per accepted socket, until
/// shutdown or a listener error (the oracle logs and stops too — a broken
/// listener cannot be retried without rebinding).
#[cfg(unix)]
async fn accept_loop(
    std_listener: std::os::unix::net::UnixListener,
    settings: Arc<ConnSettings>,
    mut shutdown_rx: watch::Receiver<bool>,
    connections: Arc<Mutex<Vec<Receiver<()>>>>,
    permits: Arc<Semaphore>,
    accept_done: std::sync::mpsc::Sender<()>,
) {
    let listener = match UnixListener::from_std(std_listener) {
        Ok(listener) => listener,
        Err(_) => {
            let _ = accept_done.send(());
            return;
        }
    };
    loop {
        tokio::select! {
            biased;
            _ = shutdown_rx.changed() => break,
            accepted = listener.accept() => match accepted {
                Ok((socket, _addr)) => {
                    // M-09 admission: refuse connections beyond the cap
                    // (each owns an OS thread + runtime + bounded queues).
                    let Ok(permit) = permits.clone().try_acquire_owned() else {
                        continue; // socket dropped: the peer sees EOF
                    };
                    // Hand the socket to the connection thread via std:
                    // tokio IO objects must be (re)registered on the
                    // runtime that polls them, and each connection owns
                    // its own current-thread runtime.
                    let std_socket = match socket.into_std() {
                        Ok(std_socket) => std_socket,
                        Err(_) => continue,
                    };
                    if std_socket.set_nonblocking(true).is_err() {
                        continue;
                    }
                    // M-09: prune completion channels whose connection
                    // already finished, so the drain set stays bounded by
                    // the live-connection count instead of growing with the
                    // number of clients ever accepted.
                    let mut pending = connections
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    pending.retain(|done| {
                        matches!(
                            done.try_recv(),
                            Err(std::sync::mpsc::TryRecvError::Empty)
                        )
                    });
                    let (done_tx, done_rx) = std::sync::mpsc::channel();
                    pending.push(done_rx);
                    drop(pending);
                    let conn_shutdown = shutdown_rx.clone();
                    let settings = Arc::clone(&settings);
                    // On spawn failure the closure (and `done_tx`) is
                    // dropped: the completion channel disconnects, which
                    // shutdown counts as finished — nothing is left to drain.
                    let _spawned = std::thread::Builder::new()
                        .name("vb-rpc-io-conn".to_owned())
                        .spawn(move || {
                            // Per-connection error isolation: a panic in
                            // this thread (pump or spawned bridge task)
                            // kills only this connection.
                            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                if let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                                    .enable_all()
                                    .build()
                                {
                                    // from_std binds to the current
                                    // runtime: convert inside block_on.
                                    runtime.block_on(async move {
                                        if let Ok(socket) = UnixStream::from_std(std_socket) {
                                            connection::run(socket, settings, conn_shutdown).await;
                                        }
                                    });
                                }
                            }));
                            drop(permit);
                            let _ = done_tx.send(());
                        });
                }
                Err(_) => break,
            },
        }
    }
    // Stop accepting: dropping the listener closes the bound socket; a
    // fresh connect then refuses (POSIX) instead of queueing forever.
    drop(listener);
    let _ = accept_done.send(());
}
