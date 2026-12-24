//! The server surface: a dedicated proxy thread running a current-thread
//! tokio runtime + `LocalSet` (the vb-proxy trait objects are `!Send`, and
//! the service machine is a single logical actor anyway), binding the
//! loopback listener (TS `EgressProxy.start()` binds `127.0.0.1`), accepting
//! explicit-proxy connections, accepting mux-style transparent injections
//! (`injectTransparentConnection` with the `tproxy:<host>:<port>` target
//! convention), and shutting down gracefully (`stop()`: stop admitting,
//! force-stop in-flight sessions, drain).

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self as std_mpsc};
use std::rc::Rc;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc as tokio_mpsc, Mutex, Notify};
use vb_egress::decision::parse_transparent_target;
use vb_proxy::{EgressProxyService, FixedWindowRateLimiter, LeafStatus, MitmLeafProvider, ServiceConfig};

use crate::config::ProxyConfig;
use crate::dial::{ConnectSlot, TokioConnect};
use crate::session::{run_explicit, run_transparent, Shared};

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

/// MITM is out of scope for this transport crate: the leaf provider always
/// fails, so the machine's secret-host gate answers 502 (see crate report).
/// H1: `egress.enableMitm` / nonempty `egress.secrets` are rejected at
/// config load, so this provider is never reached with a real knob set.
struct NoMitm;

impl MitmLeafProvider for NoMitm {
    fn leaf(&mut self, host: &str, port: u16) -> LeafStatus {
        let _ = (host, port);
        LeafStatus::Failed(
            "MITM TLS interception is not implemented in the native runtime \
             (egress.enableMitm/egress.secrets are rejected at config load)"
                .to_string(),
        )
    }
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
    thread: StdMutex<Option<std::thread::JoinHandle<()>>>,
}

impl ProxyServer {
    /// Start the proxy thread and bind `127.0.0.1:cfg.listen_port`
    /// (0 = ephemeral). Returns once the listener is up; config errors
    /// (malformed `no_proxy`, bind failure) surface here.
    pub fn start(cfg: ProxyConfig) -> Result<ProxyServer, String> {
        let (addr_tx, addr_rx) = std_mpsc::channel::<Result<SocketAddr, String>>();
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
            Ok(Ok(local_addr)) => Ok(ProxyServer {
                local_addr,
                control: control_tx,
                stopping,
                active,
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

/// The proxy thread body: build the machine, bind, run accept/control/
/// housekeeping tasks in a `LocalSet`, and drain on shutdown.
async fn run_server(
    cfg: ProxyConfig,
    mut control_rx: tokio_mpsc::UnboundedReceiver<Control>,
    stopping: Arc<AtomicBool>,
    active: Arc<AtomicUsize>,
    addr_tx: std_mpsc::Sender<Result<SocketAddr, String>>,
) {
    let connect_slot: ConnectSlot = Arc::new(StdMutex::new(None));
    let service_config = ServiceConfig {
        policy: cfg.policy.clone(),
        secrets: Vec::new(),
        enable_mitm: false,
        max_connections: cfg.max_connections,
        upstream: cfg.upstream.clone(),
        no_proxy_entries: cfg.no_proxy_entries.clone(),
        connect: Box::new(TokioConnect {
            slot: Arc::clone(&connect_slot),
            timeout: cfg.dial_timeout,
        }),
        leaf: Box::new(NoMitm),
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
        cfg,
        epoch: Instant::now(),
        active,
        stopping: Arc::clone(&stopping),
        drained: Notify::new(),
    });
    let _ = addr_tx.send(Ok(local_addr));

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
    let house = {
        let shared = Rc::clone(&shared);
        tokio::task::spawn_local(async move {
            let mut ticker = tokio::time::interval(HOUSEKEEPING);
            loop {
                ticker.tick().await;
                let now = shared.now_ms();
                let mut svc = shared.service.lock().await;
                svc.tick(now);
            }
        })
    };

    let _ = done_rx.await;
    house.abort();
    {
        let mut svc = shared.service.lock().await;
        svc.stop();
    }
    // Drain: wait for every session task to join (bounded).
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
}

