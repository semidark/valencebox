//! The server surface: a dedicated proxy thread running a current-thread
//! tokio runtime + `LocalSet` (the vb-proxy trait objects are `!Send`, and
//! the service machine is a single logical actor anyway), binding the
//! loopback listener (TS `EgressProxy.start()` binds `127.0.0.1`), accepting
//! explicit-proxy connections, accepting mux-style transparent injections
//! (`injectTransparentConnection` with the `tproxy:<host>:<port>` target
//! convention), and shutting down gracefully (`stop()`: stop admitting,
//! force-stop in-flight sessions, drain).

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self as std_mpsc};
use std::rc::Rc;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc as tokio_mpsc, Mutex, Notify};
use vb_egress::decision::parse_transparent_target;
use vb_proxy::{Action, EgressProxyService, FixedWindowRateLimiter, MitmLeafProvider, ServiceConfig};

use crate::certs::ensure_ca;
use crate::config::ProxyConfig;
use crate::dial::{ConnectSlot, TokioConnect};
use crate::mitm::{build_client_config, MitmUnavailable, RealMitmLeafProvider, LeafSlot};
use crate::session::{drive_tick_dial, run_explicit, run_transparent, DialEcho, Shared};

/// Grace period for in-flight sessions to join after `stop()` (the TS
/// `stop()` resolves on the server close callback; `forceStop` tears sockets
/// down immediately, so this only bounds stragglers).
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);
/// How long `shutdown()` waits for the proxy thread to finish.
const SHUTDOWN_JOIN: Duration = Duration::from_secs(10);
/// Housekeeping cadence: advances the machine clock (rate-limit windows) and
/// drives transparent peek deadlines between session events.
const HOUSEKEEPING: Duration = Duration::from_millis(250);

/// Why `inject_transparent` refused a stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InjectError {
    /// The proxy is shutting down; the stream was not adopted.
    Stopping,
    /// The `tproxy:<host>:<port>` target failed fail-closed parsing.
    BadTarget(String),
    /// The stream could not be handed to the proxy thread.
    Transport(String),
}

impl std::fmt::Display for InjectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            InjectError::Stopping => write!(f, "proxy is stopping"),
            InjectError::BadTarget(t) => write!(f, "invalid transparent target: {t}"),
            InjectError::Transport(e) => write!(f, "inject transport error: {e}"),
        }
    }
}

impl std::error::Error for InjectError {}

/// MITM leaf provider when `egress.enableMitm` is false — defense in depth
/// only (the machine never asks for a leaf on a non-secret host).
///
/// When MITM is enabled the real [`RealMitmLeafProvider`] takes over; leaf
/// generation spills to a `std::thread` so key-pair issuance never blocks
/// the accept/relay loop.
/// Preflight result of the MITM setup (`mitm_preflight`).
enum MitmSetup {
    Disabled,
    Enabled {
        slot: LeafSlot,
        provider: RealMitmLeafProvider,
        client_tls: Arc<rustls::ClientConfig>,
        cert_path: PathBuf,
    },
}

/// Synchronous MITM preflight, before the listener binds: when
/// `enable_mitm`, require `mitm_ca_dir`, load-or-generate the CA
/// (fail-closed on load errors), and build the upstream-re-encryption
/// trust config (system bundle + `egress.caCertFile`; a read failure of
/// `caCertFile` is a hard error).
fn mitm_preflight(cfg: &ProxyConfig) -> Result<MitmSetup, String> {
    if !cfg.enable_mitm {
        return Ok(MitmSetup::Disabled);
    }
    let ca_dir = cfg
        .mitm_ca_dir
        .as_ref()
        .ok_or_else(|| "egress.enableMitm requires egress.mitmCaDir (the host-side CA store)".to_string())?;
    let ca = ensure_ca(ca_dir).map_err(|e| format!("MITM CA setup failed: {e}"))?;
    let client_tls = build_client_config(cfg.upstream_ca_file.as_deref())?;
    let slot: LeafSlot = Arc::new(StdMutex::new(None));
    let provider = RealMitmLeafProvider::new(Arc::clone(&slot), ca_dir.join("certs"), ca);
    Ok(MitmSetup::Enabled {
        slot,
        provider,
        client_tls,
        cert_path: ca_dir.join("mitm-ca-cert.pem"),
    })
}

/// Startup outcome reported back from the proxy thread.
struct StartInfo {
    local_addr: SocketAddr,
    /// MITM CA certificate path when `egress.enableMitm` is on (the fw_cfg
    /// CA source; workerd prefers `egress.guestCaFile` over this).
    mitm_ca_cert_path: Option<PathBuf>,
}

/// Cross-thread control messages into the proxy thread.
enum Control {
    Inject {
        stream: std::net::TcpStream,
        host: String,
        port: u16,
    },
    Shutdown(std_mpsc::Sender<()>),
}

/// A running egress proxy: loopback listener + injected-stream entry, driving
/// one `vb-proxy` service machine over real sockets on its own thread.
pub struct ProxyServer {
    local_addr: SocketAddr,
    control: tokio_mpsc::UnboundedSender<Control>,
    stopping: Arc<AtomicBool>,
    /// Live session-task counter (the machine's `activeConnections`).
    active: Arc<AtomicUsize>,
    /// MITM CA certificate path (`mitm-ca-cert.pem` under `mitm_ca_dir`),
    /// when `egress.enableMitm` — the fw_cfg CA source for the guest trust
    /// store (the worker prefers `egress.guestCaFile` over this).
    mitm_ca_cert_path: Option<PathBuf>,
    thread: StdMutex<Option<std::thread::JoinHandle<()>>>,
}

impl ProxyServer {
    /// Start the proxy thread and bind `127.0.0.1:cfg.listen_port`
    /// (0 = ephemeral). Returns once the listener is up; config errors
    /// (malformed `no_proxy`, bind failure, MITM CA/upstream trust setup)
    /// surface here.
    pub fn start(cfg: ProxyConfig) -> Result<ProxyServer, String> {
        let (addr_tx, addr_rx) = std_mpsc::channel::<Result<StartInfo, String>>();
        let (control_tx, control_rx) = tokio_mpsc::unbounded_channel::<Control>();
        let stopping = Arc::new(AtomicBool::new(false));
        let active = Arc::new(AtomicUsize::new(0));
        let thread_stopping = Arc::clone(&stopping);
        let thread_active = Arc::clone(&active);
        let thread = std::thread::Builder::new()
            .name("vb-egress-io".to_string())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                    Ok(rt) => rt,
                    Err(e) => {
                        let _ = addr_tx.send(Err(format!("runtime: {e}")));
                        return;
                    }
                };
                let local = tokio::task::LocalSet::new();
                local.block_on(&rt, run_server(cfg, control_rx, thread_stopping, thread_active, addr_tx));
            })
            .map_err(|e| format!("spawn proxy thread: {e}"))?;
        match addr_rx.recv() {
            Ok(Ok(info)) => Ok(ProxyServer {
                local_addr: info.local_addr,
                control: control_tx,
                stopping,
                active,
                mitm_ca_cert_path: info.mitm_ca_cert_path,
                thread: StdMutex::new(Some(thread)),
            }),
            Ok(Err(e)) => Err(e),
            Err(_) => Err("proxy thread exited before binding".to_string()),
        }
    }

    /// The bound loopback address (the guest mux relay points at the proxy
    /// port; production uses the fixed 3128/3129 loopback relays).
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Path of the persisted MITM CA certificate, when MITM is enabled.
    #[must_use]
    pub fn mitm_ca_cert_path(&self) -> Option<&std::path::Path> {
        self.mitm_ca_cert_path.as_deref()
    }

    pub fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }

    /// Live session count (`egressStats.activeConnections`, oracle
    /// `proxy.getStats()`).
    #[must_use]
    pub fn active_connections(&self) -> usize {
        self.active.load(Ordering::SeqCst)
    }

    /// Adopt a mux transparent stream (`injectTransparentConnection`): the
    /// target arrives as the `tproxy:<host>:<port>` mux convention (the
    /// SO_ORIGINAL_DST equivalent in this architecture). The stream is moved
    /// onto the proxy thread and switched to non-blocking there.
    pub fn inject_transparent(&self, stream: std::net::TcpStream, target: &str) -> Result<(), InjectError> {
        if self.is_stopping() {
            return Err(InjectError::Stopping);
        }
        let (host, port) =
            parse_transparent_target(target).map_err(|e| InjectError::BadTarget(format!("{e:?}")))?;
        stream
            .set_nonblocking(true)
            .map_err(|e| InjectError::Transport(e.to_string()))?;
        self.control
            .send(Control::Inject { stream, host, port })
            .map_err(|_| InjectError::Stopping)
    }


    /// Graceful shutdown (`stop()`): stop admitting, force-stop in-flight
    /// sessions (the machine destroys every stream), drain, join the thread.
    /// Idempotent; also happens on `drop`.
    pub fn shutdown(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        let (done_tx, done_rx) = std_mpsc::channel();
        if self.control.send(Control::Shutdown(done_tx)).is_ok() {
            let _ = done_rx.recv_timeout(SHUTDOWN_JOIN);
        }
        let handle = self.thread.lock().expect("proxy thread slot").take();
        if let Some(thread) = handle {
            let _ = thread.join();
        }
    }
}

impl Drop for ProxyServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// The proxy thread body: build the machine (MITM preflight first, so CA /
/// trust mistakes fail before the listener binds), bind, run accept/control/
/// housekeeping tasks in a `LocalSet`, and drain on shutdown.
async fn run_server(
    cfg: ProxyConfig,
    mut control_rx: tokio_mpsc::UnboundedReceiver<Control>,
    stopping: Arc<AtomicBool>,
    active: Arc<AtomicUsize>,
    addr_tx: std_mpsc::Sender<Result<StartInfo, String>>,
) {
    let (leaf_slot, leaf, client_tls, mitm_ca_cert_path) = match mitm_preflight(&cfg) {
        Ok(MitmSetup::Disabled) => (
            Arc::new(StdMutex::new(None)),
            Box::new(MitmUnavailable) as Box<dyn MitmLeafProvider>,
            None,
            None,
        ),
        Ok(MitmSetup::Enabled { slot, provider, client_tls, cert_path }) => {
            (slot, Box::new(provider) as Box<dyn MitmLeafProvider>, Some(client_tls), Some(cert_path))
        }
        Err(msg) => {
            let _ = addr_tx.send(Err(msg));
            return;
        }
    };
    let connect_slot: ConnectSlot = Arc::new(StdMutex::new(None));
    let service_config = ServiceConfig {
        policy: cfg.policy.clone(),
        secrets: cfg.secrets.clone(),
        enable_mitm: cfg.enable_mitm,
        max_connections: cfg.max_connections,
        upstream: cfg.upstream.clone(),
        no_proxy_entries: cfg.no_proxy_entries.clone(),
        connect: Box::new(TokioConnect {
            slot: Arc::clone(&connect_slot),
            timeout: cfg.dial_timeout,
        }),
        leaf,
        limiter: Box::new(FixedWindowRateLimiter::new(cfg.rate_limit_per_min, 60_000)),
    };
    let service = match EgressProxyService::new(service_config) {
        Ok(service) => service,
        Err(e) => {
            let _ = addr_tx.send(Err(format!("service: {e}")));
            return;
        }
    };
    let listener = match TcpListener::bind(("127.0.0.1", cfg.listen_port)).await {
        Ok(listener) => listener,
        Err(e) => {
            let _ = addr_tx.send(Err(format!("bind 127.0.0.1:{}: {e}", cfg.listen_port)));
            return;
        }
    };
    let local_addr = match listener.local_addr() {
        Ok(addr) => addr,
        Err(e) => {
            let _ = addr_tx.send(Err(format!("local_addr: {e}")));
            return;
        }
    };
    let shared = Rc::new(Shared {
        service: Rc::new(Mutex::new(service)),
        connect_slot,
        leaf_slot,
        dial_echo: DialEcho::new(),
        client_tls,
        cfg,
        epoch: Instant::now(),
        active,
        stopping: Arc::clone(&stopping),
        drained: Notify::new(),
        stopped: Notify::new(),
    });
    let _ = addr_tx.send(Ok(StartInfo {
        local_addr,
        mitm_ca_cert_path,
    }));

    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();

    // Control loop: mux-style injections + shutdown signal.
    {
        let shared = Rc::clone(&shared);
        tokio::task::spawn_local(async move {
            let mut done_tx = Some(done_tx);
            loop {
                let msg = match control_rx.recv().await {
                    Some(msg) => msg,
                    // ProxyServer dropped: shut down like `stop()`.
                    None => Control::Shutdown(std_mpsc::channel().0),
                };
                match msg {
                    Control::Inject { stream, host, port } => {
                        if shared.stopping.load(Ordering::SeqCst) {
                            continue;
                        }
                        if let Ok(stream) = TcpStream::from_std(stream) {
                            let shared = Rc::clone(&shared);
                            tokio::task::spawn_local(run_transparent(shared, stream, host, port));
                        }
                    }
                    Control::Shutdown(reply) => {
                        shared.stopping.store(true, Ordering::SeqCst);
                        // M-02: wake every driver wait (MITM TLS/handshake or
                        // head reads, leaf waits) racing `shared.stopped`.
                        shared.stopped.notify_waiters();
                        let _ = reply.send(());
                        if let Some(tx) = done_tx.take() {
                            let _ = tx.send(());
                        }
                        break;
                    }
                }
            }
        });
    }

    // Accept loop: explicit proxy connections (TS `server.on("connection")`).
    {
        let shared = Rc::clone(&shared);
        tokio::task::spawn_local(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let shared = Rc::clone(&shared);
                tokio::task::spawn_local(run_explicit(shared, socket));
            }
        });
    }

    // Housekeeping: advance the machine clock (rate windows, peek deadlines).
    // H-01: ticked sessions surface as `Action::Dial` — performed here, with
    // the action's own session attribution, through `drive_tick_dial` (the
    // outcome reaches the owning session's relay via the dial echo). The
    // clock never dials through a shared connect slot.
    let house = {
        let shared = Rc::clone(&shared);
        tokio::task::spawn_local(async move {
            let mut ticker = tokio::time::interval(HOUSEKEEPING);
            loop {
                ticker.tick().await;
                if shared.stopping.load(Ordering::SeqCst) {
                    // M-02: keep re-notifying `stopped` on the housekeeping
                    // beat while stopping: `Notify::notify_waiters` does not
                    // store a permit, so a driver wait that registered its
                    // `notified()` future AFTER the shutdown notify would
                    // otherwise never wake (the `stopping` pre-check inside
                    // `wait_or_stopped` covers stops already in progress;
                    // the beat closes the register-after-notify race).
                    shared.stopped.notify_waiters();
                    continue;
                }
                let now = shared.now_ms();
                let actions = {
                    let mut svc = shared.service.lock().await;
                    svc.tick(now)
                };
                for action in actions {
                    if let Action::Dial { id, target } = action {
                        drive_tick_dial(&shared, id, target);
                    }
                }
            }
        })
    };

    let _ = done_rx.await;
    {
        let mut svc = shared.service.lock().await;
        svc.stop();
    }
    // Drain: wait for every session task to join (bounded). The house task
    // stays alive through the drain (re-notifying `stopped` on its beat) so
    // late `notified()` registrations still wake; it is aborted after.
    if shared.active.load(Ordering::SeqCst) > 0 {
        let deadline = tokio::time::Instant::now() + SHUTDOWN_GRACE;
        loop {
            if shared.active.load(Ordering::SeqCst) == 0 {
                break;
            }
            let notified = shared.drained.notified();
            tokio::select! {
                () = notified => {}
                () = tokio::time::sleep_until(deadline) => break,
            }
        }
    }
    house.abort();
}

