//! §3/§5 service assembly + lifecycle — the `vm-instance.ts` equivalent.
//!
//! [`VmAssembly`] owns, for exactly one VM: the QEMU child (via
//! [`ChildHandle`]), the share server (first — port+token must exist before
//! fw_cfg is written), the egress proxy, the QMP session, the mux tunnel
//! (guest streams routed by `vb-mux-svc`), the forward sockets, and the
//! serial console. Start order, boot waits, failure classification and the
//! stop ladder mirror the oracle section by section.
//!
//! The child is injected through [`crate::child::QemuProcess`] so tests run
//! against the `vb-workerd-testkit` fake (QMP + guest mux + serial login)
//! with no real QEMU; `vb-bin` injects the staged-binary `vb-qemu-proc`
//! child.

use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::AsyncWriteExt;
use tokio::net::UnixStream;
use tokio::sync::{broadcast, mpsc, watch};
use tokio::time::Instant;
use vb_egress::config::EgressConfigInput;
use vb_egress_io::{ProxyConfig, ProxyServer};
use vb_forwards::name::{forward_socket_path, fwd_target};
use vb_forwards::registry::{ForwardPolicy, ForwardRegistry, MUX_OPEN_FAILED};
use vb_forwards::ForwardConfig;
use vb_model::domain::{FailureKind, StopReason};
use vb_model::dto::last_exit::LastExit;
use vb_mux::{MuxChannel, Role};
use vb_mux_svc::MuxBridge;
use vb_qmp_io::{IoConfig, IoEvent, QmpEndpoint, QmpIo, Settled};
use vb_serial::SerialEvent;
use vb_serial_io::{Address as SerialAddress, Console, ConsoleEvent, ConsoleOptions, Retry};
use vb_share::config::{ShareConfig, ShareToken};
use vb_share_fs::DiskStore;
use vb_share_http::{ShareHttp, ShareHttpServer};

use crate::child::{ChildExit, ChildHandle, QemuProcess};
use crate::conditions::ConditionSink;
use crate::gates::write_last_exit;
use crate::nonce::new_nonce;

/// Guest-side mux relay port for the proxy (fixed by `spec.ts`; the guest
/// reaches the proxy at this loopback port, bridged over the tunnel).
pub const GUEST_PROXY_RELAY_PORT: u16 = 3128;
/// Share relay port (fw_cfg `share-config.json` carries this + the token).
pub const GUEST_SHARE_RELAY_PORT: u16 = 8081;

/// Login detector: the oracle's `LOGIN_DETECTOR = /login:/` applied to
/// serial console lines (`vm-instance.ts:45`).
#[must_use]
pub fn is_login_line(line: &[u8]) -> bool {
    line.windows(b"login:".len()).any(|w| w == b"login:")
}

/// Everything the assembly needs, resolved by the caller (gates + config).
/// The chardev paths are the endpoints QEMU binds (`server,nowait`): the
/// worker dials all three with retry.
pub struct WorkerPlan {
    /// `<state-dir>/vms/<id>`: meta.json, overlay, logs, proxy.token, state/.
    pub vm_dir: PathBuf,
    /// Per-VM runtime dir: chardev sockets, fw_cfg payloads, forward socks.
    pub runtime_dir: PathBuf,
    /// Host workspace (canonical dir; share store root + sync marker).
    pub workspace_dir: PathBuf,
    /// Validated `egress` config (host-config precedence already applied).
    pub egress: EgressConfigInput,
    /// `egress.guestCaFile` (already tilde-expanded): copied to fw_cfg PEM.
    pub guest_ca_file: Option<PathBuf>,
    /// Resolved port forwards (socket inversion: `<name>.sock` ↔ `fwd:<port>`).
    pub forwards: Vec<ForwardConfig>,
    /// Shared boot deadline (oracle `bootTimeoutMs`).
    pub boot_timeout: Duration,
    /// Graceful-stop grace (oracle `stopGraceMs` resolution).
    pub stop_grace: Duration,
    pub qmp_path: PathBuf,
    pub mux_path: PathBuf,
    pub serial_path: PathBuf,
    /// Balloon floor applied best-effort after QMP is up.
    pub balloon_floor_mb: Option<u64>,
}

/// Why a boot failed, already classified exactly like the oracle's `fail()`.
#[derive(Debug)]
pub struct BootFailure {
    /// The last-exit record persisted (`qemu-exit` / `boot-timeout`).
    pub record: LastExit,
    /// Human-readable cause (the oracle logs it verbatim).
    pub message: String,
}

#[derive(PartialEq, Eq, Clone, Copy, Debug)]
enum Phase {
    New,
    Starting,
    Running,
    Stopping,
    Stopped,
    Failed,
}

/// Boot milestone timestamps (oracle `BootMilestones`: spawn, qmp,
/// muxHello, login). Epoch milliseconds, like the oracle's `Date.now()`
/// (the `vm.get` status surface reports these verbatim).
#[derive(Clone, Copy, Default, Debug)]
pub struct Milestones {
    pub spawn: Option<u64>,
    pub qmp: Option<u64>,
    pub mux_hello: Option<u64>,
    pub login: Option<u64>,
}

/// What a [`ChildLauncher`] needs to build the QEMU argv: everything
/// pre-spawn setup produced (tokens, fw_cfg payload paths) plus the chardev
/// endpoints. The oracle spawns QEMU inside `start()` precisely because the
/// fw_cfg payloads and the proxy token must exist before boot.
#[derive(Debug)]
pub struct LaunchFacts {
    pub vm_dir: PathBuf,
    pub runtime_dir: PathBuf,
    pub workspace_dir: PathBuf,
    /// Per-VM proxy auth token (also in `proxy.token`; kernel cmdline).
    pub proxy_token: String,
    /// `runtimeDir/share-config.json` (fw_cfg `valencebox.share_config`).
    pub share_config_file: PathBuf,
    /// `runtimeDir/mitm-ca.pem` when a guest CA was delivered.
    pub mitm_ca_file: Option<PathBuf>,
    /// Fixed guest relay ports (the cmdline carries these, not the
    /// host-side ephemeral ports).
    pub guest_proxy_relay_port: u16,
    pub guest_share_relay_port: u16,
    pub qmp_path: PathBuf,
    pub mux_path: PathBuf,
    pub serial_path: PathBuf,
}

/// Spawns the QEMU child after pre-spawn setup completed. Returns the
/// process implementation (real `vb-qemu-proc` child in production, the
/// testkit fake in tests); the assembly wraps it in a [`ChildHandle`].
pub type ChildLauncher =
    Box<dyn FnOnce(&LaunchFacts) -> Result<Box<dyn QemuProcess>, String> + Send>;

/// Host-side forward bridges: `<name>.sock` listeners whose accepted
/// connections are bridged to `fwd:<guestPort>` mux streams (30 s open
/// deadline, oracle `startForwardSockets`).
struct ForwardBridges {
    tasks: Vec<tokio::task::JoinHandle<()>>,
    paths: Vec<PathBuf>,
}

impl ForwardBridges {
    fn close(self) {
        for t in &self.tasks {
            t.abort();
        }
        for p in &self.paths {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// Forward-open deadline for one accepted client (W2-F6: bounds the tunnel
/// wait AND the mux OPEN confirmation, mirroring the oracle's
/// `openStream(target, 30_000)`).
const FORWARD_OPEN_DEADLINE: Duration = Duration::from_secs(30);

/// RAII increment on a successfully opened **worker-side** mux stream
/// (M7 `selfStats.muxStreams`; the oracle's `mux.streamCount()` counts live
/// streams). Released when the stream is dropped.
///
/// Countability limitation: only streams this layer opens are countable —
/// guest-initiated streams (`proxy`/`share`/`tproxy:`) live inside
/// vb-mux-svc and are not observable from here, so the counter is a floor on
/// the tunnel's live streams, not a complete accounting.
pub(crate) struct StreamCountGuard {
    count: Arc<AtomicUsize>,
}

impl StreamCountGuard {
    pub(crate) fn acquire(count: &Arc<AtomicUsize>) -> StreamCountGuard {
        count.fetch_add(1, Ordering::SeqCst);
        StreamCountGuard { count: Arc::clone(count) }
    }
}

impl Drop for StreamCountGuard {
    fn drop(&mut self) {
        self.count.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The per-VM service assembly. One instance per worker process; `start`
/// then `stop` mirror the oracle's `VmInstance.start()` / `doStop()`.
pub struct VmAssembly {
    plan: WorkerPlan,
    launcher: Option<ChildLauncher>,
    child: Option<ChildHandle>,
    /// Shared views for the RPC surface (`vm.get` facts, `fwd` opens): the
    /// child appears when the launcher runs, the bridge when the mux
    /// thread starts.
    child_slot: Arc<Mutex<Option<ChildHandle>>>,
    bridge_slot: Arc<Mutex<Option<MuxBridge>>>,
    /// Shared condition sink (M7): bounded `VmCondition` list read by the
    /// RPC surface (`vm.get` → `vb ls` condition lines).
    conditions: Arc<ConditionSink>,
    /// Worker-opened mux stream counter (M7 `selfStats.muxStreams`; see
    /// [`StreamCountGuard`] for what is countable from this layer).
    mux_streams: Arc<AtomicUsize>,
    /// The running proxy handle, published for `vm.get` counters
    /// (`egressStats`/`proxyConnections`); `None` before pre-spawn.
    proxy_slot: Arc<Mutex<Option<Arc<ProxyServer>>>>,
    phase: Phase,
    milestones: Milestones,
    share: Option<ShareHttpServer>,
    proxy: Option<Arc<ProxyServer>>,
    /// The generated proxy auth token (also in `proxy.token`).
    proxy_token: String,
    mitm_ca_file: Option<PathBuf>,
    qmp: Option<QmpIo>,
    bridge: Option<MuxBridge>,
    mux_ready: watch::Receiver<bool>,
    mux_ready_tx: watch::Sender<bool>,
    mux_stop: Arc<AtomicBool>,
    forwards: Option<ForwardBridges>,
    /// Serial hub: output bytes fan out on `serial_tx` (login detection and
    /// `attach` are subscribers); input arrives on `serial_in_tx` and the
    /// hub task forwards it to the console (oracle `serial:data` /
    /// `manager.sendInput`).
    serial_tx: broadcast::Sender<Vec<u8>>,
    serial_in_tx: mpsc::Sender<Vec<u8>>,
    serial_in_rx: Option<mpsc::Receiver<Vec<u8>>>,
    serial_stop: Arc<AtomicBool>,
    last_reason: Option<StopReason>,
}

/// Serial hub fan-out capacity (console lines) and host-input queue.
const SERIAL_HUB_CAPACITY: usize = 1024;
const SERIAL_INPUT_QUEUE: usize = 64;

impl VmAssembly {
    /// New assembly over a [`ChildLauncher`]: QEMU is spawned inside
    /// `start()` (after pre-spawn setup), mirroring the oracle's ordering.
    #[must_use]
    pub fn new(plan: WorkerPlan, launcher: ChildLauncher) -> Self {
        let (mux_ready_tx, mux_ready) = watch::channel(false);
        let (serial_tx, _) = broadcast::channel(SERIAL_HUB_CAPACITY);
        let (serial_in_tx, serial_in_rx) = mpsc::channel(SERIAL_INPUT_QUEUE);
        VmAssembly {
            plan,
            launcher: Some(launcher),
            child: None,
            child_slot: Arc::new(Mutex::new(None)),
            bridge_slot: Arc::new(Mutex::new(None)),
            conditions: Arc::new(ConditionSink::new()),
            mux_streams: Arc::new(AtomicUsize::new(0)),
            proxy_slot: Arc::new(Mutex::new(None)),
            phase: Phase::New,
            milestones: Milestones::default(),
            share: None,
            proxy: None,
            proxy_token: String::new(),
            mitm_ca_file: None,
            qmp: None,
            bridge: None,
            mux_ready,
            mux_ready_tx,
            mux_stop: Arc::new(AtomicBool::new(false)),
            forwards: None,
            serial_tx,
            serial_in_tx,
            serial_in_rx: Some(serial_in_rx),
            serial_stop: Arc::new(AtomicBool::new(false)),
            last_reason: None,
        }
    }

    /// Shared child-handle slot (populated once QEMU is spawned): the RPC
    /// surface reads `qemuRunning` through it.
    #[must_use]
    pub fn child_slot(&self) -> Arc<Mutex<Option<ChildHandle>>> {
        Arc::clone(&self.child_slot)
    }

    /// Shared mux-bridge slot (populated once the tunnel thread starts):
    /// `fwd:<port>` opens go through it.
    #[must_use]
    pub fn bridge_slot(&self) -> Arc<Mutex<Option<MuxBridge>>> {
        Arc::clone(&self.bridge_slot)
    }

    /// The shared condition sink (the RPC surface reads `vm.get` conditions
    /// through it; the worker task records gate/boot-failure conditions).
    #[must_use]
    pub fn condition_sink(&self) -> Arc<ConditionSink> {
        Arc::clone(&self.conditions)
    }

    /// The worker-opened mux stream counter (`selfStats.muxStreams`).
    #[must_use]
    pub fn mux_streams(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.mux_streams)
    }

    /// The running proxy handle slot (`egressStats`/`proxyConnections`),
    /// populated by pre-spawn.
    #[must_use]
    pub fn proxy_slot(&self) -> Arc<Mutex<Option<Arc<ProxyServer>>>> {
        Arc::clone(&self.proxy_slot)
    }

    /// Subscribe to guest serial output (login detection, `attach`).
    #[must_use]
    pub fn serial_events(&self) -> broadcast::Receiver<Vec<u8>> {
        self.serial_tx.subscribe()
    }

    /// The serial output fan-out sender (the RPC surface subscribes the
    /// `attach` bridges through this; login detection uses [`Self::
    /// serial_events`] receivers).
    #[must_use]
    pub fn serial_fanout(&self) -> broadcast::Sender<Vec<u8>> {
        self.serial_tx.clone()
    }

    /// Host→guest serial input queue (`attach` writes go here).
    #[must_use]
    pub fn serial_input(&self) -> mpsc::Sender<Vec<u8>> {
        self.serial_in_tx.clone()
    }

    /// The guest-tunnel readiness watch (HELLO observed).
    #[must_use]
    pub fn mux_ready_rx(&self) -> watch::Receiver<bool> {
        self.mux_ready.clone()
    }

    /// Current lifecycle phase as the oracle's `phaseName` string.
    #[must_use]
    pub fn phase_name(&self) -> &'static str {
        match self.phase {
            Phase::New => "new",
            Phase::Starting => "starting",
            Phase::Running => "running",
            Phase::Stopping => "stopping",
            Phase::Stopped => "stopped",
            Phase::Failed => "failed",
        }
    }

    /// Boot milestone timestamps (for status surfaces / tests).
    #[must_use]
    pub fn milestones(&self) -> &Milestones {
        &self.milestones
    }

    /// The bound share server address (post-start).
    #[must_use]
    pub fn share_addr(&self) -> Option<SocketAddr> {
        self.share.as_ref().map(ShareHttpServer::local_addr)
    }

    /// The running proxy handle (post-start).
    #[must_use]
    pub fn proxy(&self) -> Option<&Arc<ProxyServer>> {
        self.proxy.as_ref()
    }

    /// The mux bridge (post-start): host opens (`shutdown`, `fwd:<port>`).
    #[must_use]
    pub fn bridge(&self) -> Option<&MuxBridge> {
        self.bridge.as_ref()
    }

    /// Whether the guest tunnel observed HELLO.
    #[must_use]
    pub fn mux_ready(&self) -> bool {
        *self.mux_ready.borrow()
    }

    /// §3 boot sequence. Every throw before the child spawn is a
    /// config-error; after spawn, failures classify like the oracle.
    pub async fn start(&mut self) -> Result<(), BootFailure> {
        if self.phase != Phase::New {
            return Err(BootFailure {
                record: LastExit::Failed {
                    failure: FailureKind::ConfigError,
                    exit_code: None,
                    at: now_iso(),
                },
                message: format!("vm instance already {:?}", self.phase),
            });
        }
        self.phase = Phase::Starting;
        let deadline = Instant::now() + self.plan.boot_timeout;
        let remaining = || deadline.saturating_duration_since(Instant::now());

        // Pre-spawn setup: every throw here is a config-error failure.
        if let Err(e) = self.pre_spawn().await {
            self.phase = Phase::Failed;
            return Err(BootFailure {
                record: LastExit::Failed {
                    failure: FailureKind::ConfigError,
                    exit_code: None,
                    at: now_iso(),
                },
                message: e.to_string(),
            });
        }

        // §3 step 7: spawn QEMU now — the fw_cfg payloads and the proxy
        // token it embeds have existed since pre_spawn (oracle ordering:
        // share/proxy first, tokens, fw_cfg files, then spawn).
        let launcher = self.launcher.take().ok_or_else(|| BootFailure {
            record: LastExit::Failed {
                failure: FailureKind::ConfigError,
                exit_code: None,
                at: now_iso(),
            },
            message: "child launcher already consumed".into(),
        })?;
        let facts = LaunchFacts {
            vm_dir: self.plan.vm_dir.clone(),
            runtime_dir: self.plan.runtime_dir.clone(),
            workspace_dir: self.plan.workspace_dir.clone(),
            proxy_token: self.proxy_token.clone(),
            share_config_file: self.plan.runtime_dir.join("share-config.json"),
            mitm_ca_file: self.mitm_ca_file.clone(),
            guest_proxy_relay_port: GUEST_PROXY_RELAY_PORT,
            guest_share_relay_port: GUEST_SHARE_RELAY_PORT,
            qmp_path: self.plan.qmp_path.clone(),
            mux_path: self.plan.mux_path.clone(),
            serial_path: self.plan.serial_path.clone(),
        };
        let process = launcher(&facts).map_err(|message| BootFailure {
            record: LastExit::Failed {
                failure: FailureKind::ConfigError,
                exit_code: None,
                at: now_iso(),
            },
            message,
        })?;
        let handle = ChildHandle::spawn(process);
        *self.child_slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(handle.clone());
        self.child = Some(handle);
        self.milestones.spawn = Some(epoch_ms());

        // QMP: connect-retry to the chardev; greeting marks `qmp`.
        match self.connect_qmp(remaining()).await {
            Ok(()) => self.milestones.qmp = Some(epoch_ms()),
            Err(message) => return self.fail_boot(message).await,
        }

        // mux tunnel (strict: required). The pump runs on a dedicated
        // thread (MuxChannel is !Send); HELLO flips the ready watch.
        self.start_mux_thread();

        // Forward sockets ride the tunnel (socket inversion).
        let bridge = self.bridge.clone().expect("bridge set above");
        match self.start_forwards(bridge).await {
            Ok(b) => self.forwards = Some(b),
            Err(e) => return self.fail_boot(format!("forwards: {e}")).await,
        }

        // Serial console: dial the chardev (retry); the hub task fans out
        // every serial byte for login detection and `attach` subscribers.
        if let Err(message) = self.connect_serial(remaining()).await {
            return self.fail_boot(message).await;
        }

        // Guest up = mux HELLO and the login prompt, any arrival order,
        // raced against QEMU death and the shared boot deadline.
        let mut ready_rx = self.mux_ready.clone();
        let mut serial_rx = self.serial_tx.subscribe();
        let boot = async move {
            let hello = async {
                if *ready_rx.borrow_and_update() {
                    return true;
                }
                ready_rx.changed().await.is_ok() && *ready_rx.borrow_and_update()
            };
            let login = async move {
                let mut seen = false;
                while !seen {
                    match serial_rx.recv().await {
                        Ok(bytes) => seen = is_login_line(&bytes),
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(_) => break,
                    }
                }
                seen
            };
            tokio::join!(hello, login)
        };
        tokio::pin!(boot);
        let (hello_ok, login_ok) = loop {
            tokio::select! {
                pair = &mut boot => break pair,
                _ = tokio::time::sleep(Duration::from_millis(20)) => {
                    if let Some(exit) = self.child_exit() {
                        // bootAbort: a QEMU death during boot aborts the
                        // waits immediately (teardown owns everything else).
                        return self
                            .fail_boot(format!(
                                "qemu exited unexpectedly (code {}, signal {})",
                                exit.code.map_or("?".into(), |c| c.to_string()),
                                exit.signal.map_or("none".into(), |s| s.to_string()),
                            ))
                            .await;
                    }
                    if remaining().is_zero() {
                        return self.fail_boot("boot timeout".into()).await;
                    }
                }
            }
        };
        if !hello_ok || !login_ok {
            let why = if !hello_ok {
                "mux HELLO not observed"
            } else {
                "login prompt not observed"
            };
            return self.fail_boot(why.to_string()).await;
        }
        self.milestones.mux_hello = Some(epoch_ms());
        self.milestones.login = Some(epoch_ms());

        self.phase = Phase::Running;
        Ok(())
    }

    /// §5 graceful stop. Idempotent: a second stop returns the first
    /// reason (the oracle awaits the shared stop promise).
    pub async fn stop(&mut self) -> StopReason {
        if let Some(reason) = self.last_reason {
            return reason;
        }
        if self.phase == Phase::Failed {
            return StopReason::UserStop;
        }
        let was_running = self.phase == Phase::Running;
        self.phase = Phase::Stopping;
        let grace = self.plan.stop_grace;
        let mut killed = false;

        // Step "vm stop": mux shutdown stream FIRST (microvm has no ACPI;
        // the guest's systemd shutdown runs the final unison flush). QMP
        // powerdown ONLY as fallback — sending both races two shutdowns
        // (documented oracle defect).
        if self.child_running() {
            let mut shutdown_requested = false;
            if *self.mux_ready.borrow() {
                if let Some(bridge) = self.bridge.clone() {
                    let opened =
                        tokio::time::timeout(Duration::from_secs(3), bridge.open("shutdown")).await;
                    if let Ok(Ok(mut stream)) = opened {
                        // The guest powers out and the tunnel dies; the
                        // stop path awaits the QEMU exit, it does not read
                        // this stream. FIN (oracle `s.end()`), then drop.
                        let _ = stream.shutdown().await;
                        drop(stream);
                        shutdown_requested = true;
                    }
                }
            }
            if !shutdown_requested {
                if let Some(qmp) = &self.qmp {
                    let _ = tokio::time::timeout(
                        Duration::from_secs(2),
                        qmp.submit("system_powerdown", None, 2_000),
                    )
                    .await;
                }
            }
            let child = self.child.clone().expect("child_running checked");
            if child.wait_exit(grace).await.is_none() {
                killed = true;
                child.force_stop().await;
                child.wait_exit(Duration::from_secs(5)).await;
            }
        }

        // Ladder tail: forwards (2 s) → proxy (2 s) → share (2 s).
        if let Some(forwards) = self.forwards.take() {
            forwards.close();
        }
        self.serial_stop.store(true, Ordering::SeqCst);
        self.mux_stop.store(true, Ordering::SeqCst);
        if let Some(qmp) = &self.qmp {
            qmp.shutdown().await;
        }
        if let Some(proxy) = &self.proxy {
            proxy.shutdown();
        }
        if let Some(share) = self.share.take() {
            let _ = tokio::time::timeout(Duration::from_secs(2), share.shutdown()).await;
        }

        let reason = if !was_running || !killed {
            StopReason::UserStop
        } else {
            StopReason::GraceTimeout
        };
        self.last_reason = Some(reason);
        self.phase = Phase::Stopped;
        let _ = write_last_exit(
            &self.plan.vm_dir,
            &LastExit::Stopped {
                reason,
                at: now_iso(),
            },
        );
        reason
    }

    // ---- internals ---------------------------------------------------------

    /// Recorded child exit, if the child exists and died (`None` before the
    /// launcher ran).
    fn child_exit(&self) -> Option<ChildExit> {
        self.child.as_ref().and_then(|c| c.exit())
    }

    /// Whether the child exists and is still running.
    fn child_running(&self) -> bool {
        self.child.as_ref().is_some_and(|c| c.running())
    }

    /// §3 steps 2–6: dirs, share first, marker, proxy, tokens, fw_cfg files.
    async fn pre_spawn(&mut self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let plan = &self.plan;
        std::fs::create_dir_all(plan.vm_dir.join("state"))?;
        chmod(&plan.vm_dir, 0o700)?;
        std::fs::create_dir_all(plan.vm_dir.join("logs"))?;
        std::fs::create_dir_all(&plan.runtime_dir)?;
        chmod(&plan.runtime_dir, 0o700)?;

        // Share server FIRST: port+token must exist before fw_cfg is written.
        let share_token = ShareToken::parse(&new_nonce()?)
            .map_err(|e| format!("share token: {e:?}"))?;
        let share_cfg = ShareConfig {
            port: GUEST_SHARE_RELAY_PORT,
            token: share_token.clone(),
        };
        let share = ShareHttp::new(share_cfg)
            .with_store(DiskStore::new(plan.workspace_dir.clone()))
            .bind("127.0.0.1:0")
            .await?;
        let share_port = share.local_addr().port();
        self.share = Some(share);

        // Sync marker: unison refuses to run when this is unreachable
        // (mount loss must not read as "host workspace is empty").
        std::fs::write(plan.workspace_dir.join(".valence-sync-marker"), "")?;

        // Per-VM egress proxy: loopback bind, per-VM token.
        let mut policy = plan.egress.to_policy_config();
        let proxy_token = new_nonce()?;
        policy.auth_token = proxy_token.clone();
        let proxy_cfg = ProxyConfig {
            listen_port: 0,
            policy,
            upstream: plan.egress.upstream_proxy.clone(),
            // M1: wire the resolved `upstreamNoProxy` set through the only
            // connecting layer. `upstream_no_proxy_entries()` re-serializes
            // the parsed set (domains normalized, CIDRs canonicalized); the
            // service re-parses it with the always-loopback set appended,
            // exactly like the TS `EgressProxy` constructor.
            no_proxy_entries: plan.egress.upstream_no_proxy_entries(),
            ..Default::default()
        };
        let proxy = ProxyServer::start(proxy_cfg).map_err(StartError)?;
        let proxy = Arc::new(proxy);
        let proxy_port = proxy.local_addr().port();
        self.proxy = Some(Arc::clone(&proxy));
        *self.proxy_slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(proxy);
        self.proxy_token = proxy_token;

        // Per-VM credentials AND listener ports (host-side only, 0600): the
        // multi-VM isolation assertions read this file.
        let token_body = format!(
            "{{\"proxyToken\":\"{}\",\"shareToken\":\"{}\",\"proxyPort\":{},\"sharePort\":{}}}\n",
            vb_model::json::json_escape(&self.proxy_token),
            share_token.as_str(),
            proxy_port,
            share_port
        );
        write_private(&plan.vm_dir.join("proxy.token"), token_body.as_bytes())?;

        // fw_cfg payloads in the per-VM runtime dir.
        let share_payload = format!(
            "{{\"port\":{GUEST_SHARE_RELAY_PORT},\"token\":\"{}\"}}",
            share_token.as_str()
        );
        write_private(
            &plan.runtime_dir.join("share-config.json"),
            share_payload.as_bytes(),
        )?;
        let mut mitm_ca = None;
        if let Some(ca) = &plan.guest_ca_file {
            let dest = plan.runtime_dir.join("mitm-ca.pem");
            std::fs::copy(ca, &dest)?;
            chmod(&dest, 0o600)?;
            mitm_ca = Some(dest);
        }
        // Gap: the proxy's own MITM CA is not exposed by vb-egress-io (no CA
        // accessor); `guestCaFile` is the delivered-CA path today.
        self.mitm_ca_file = mitm_ca;
        Ok(())
    }

    async fn connect_qmp(&mut self, remaining: Duration) -> Result<(), String> {
        let cfg = IoConfig {
            connect_timeout_ms: u64::try_from(remaining.as_millis().max(1)).unwrap_or(u64::MAX),
            ..Default::default()
        };
        let (qmp, mut events) =
            QmpIo::spawn(QmpEndpoint::Unix(self.plan.qmp_path.clone()), cfg)
                .map_err(|e| format!("qmp: {e}"))?;
        loop {
            match events.next_async().await {
                Some(IoEvent::Greeting) => break,
                Some(IoEvent::ConnectFailed(_)) | Some(IoEvent::GreetingRejected(_)) => {
                    return Err("qmp connect failed".into())
                }
                Some(IoEvent::Disconnected) => return Err("qmp disconnected".into()),
                Some(_) => continue,
                None => return Err("qmp event stream ended".into()),
            }
        }
        // H4 (review W4-1): negotiate before any command. Real QEMU rejects
        // every command except `qmp_capabilities` pre-negotiation, so the
        // balloon command and the stop-path powerdown fallback would have
        // been silently rejected (submit is ack-only, rejections dropped by
        // the drain). Submit, then await this command's settle — nothing
        // else is in flight, so the first settlement is its reply.
        let submit = tokio::time::timeout(
            Duration::from_secs(5),
            qmp.submit("qmp_capabilities", None, 5_000),
        )
        .await;
        match submit {
            Err(_) => return Err("qmp: qmp_capabilities submit timed out".into()),
            Ok(Err(e)) => return Err(format!("qmp: {e}")),
            Ok(Ok(())) => {}
        }
        let settle = async {
            loop {
                match events.next_async().await {
                    Some(IoEvent::Settled(Settled::Ok { .. })) => return Ok(()),
                    Some(IoEvent::Settled(Settled::Err { .. })) | Some(IoEvent::Rejected(_)) => {
                        return Err("qmp: qmp_capabilities rejected".to_string())
                    }
                    Some(IoEvent::Disconnected) => return Err("qmp disconnected".to_string()),
                    Some(IoEvent::ConnectFailed(_)) | Some(IoEvent::GreetingRejected(_)) => {
                        return Err("qmp connect failed".to_string())
                    }
                    Some(_) => continue, // e.g. a QMP event; skip
                    None => return Err("qmp event stream ended".to_string()),
                }
            }
        };
        match tokio::time::timeout(Duration::from_secs(5), settle).await {
            Ok(Ok(())) => {}
            Ok(Err(message)) => return Err(message),
            Err(_) => return Err("qmp: qmp_capabilities settle timed out".into()),
        }
        // Drain QMP events (SHUTDOWN etc.) so the bounded queue never
        // stalls the pump; the oracle only logs them. W3-F3 note: this
        // drain is the consumer of `event_queue_cap` (RS-05) — a burst of
        // unconsumed events drops at the bounded channel instead of growing
        // memory on the QMP pump thread.
        tokio::spawn(async move {
            while events.next_async().await.is_some() {}
        });
        if let Some(floor) = self.plan.balloon_floor_mb {
            let _ = qmp.set_balloon(floor, 5_000).await;
        }
        self.qmp = Some(qmp);
        Ok(())
    }

    fn start_mux_thread(&mut self) {
        let proxy = self.proxy.clone();
        let share_addr = self.share.as_ref().map(ShareHttpServer::local_addr);
        let ready_tx = self.mux_ready_tx.clone();
        let thread_ready_tx = self.mux_ready_tx.clone();
        let stop = Arc::clone(&self.mux_stop);
        let mux_path = self.plan.mux_path.clone();
        let mut builder = MuxBridge::builder().on_ready(move || {
            ready_tx.send_replace(true);
        });
        if let Some(p) = proxy {
            builder = builder.proxy(p);
        }
        if let Some(a) = share_addr {
            builder = builder.share_addr(a);
        }
        let bridge = builder.build();
        self.bridge = Some(bridge.clone());
        *self.bridge_slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(bridge.clone());
        std::thread::spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            rt.block_on(async move {
                loop {
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    if let Some(stream) = dial_chardev(&mux_path, &stop).await {
                        // A dead channel is replaced per reconnect (a guest
                        // daemon restart is a repeated HELLO).
                        let _ = bridge.serve(MuxChannel::new(Role::Host), stream).await;
                        thread_ready_tx.send_replace(false);
                    } else {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            });
        });
    }

    async fn start_forwards(&self, bridge: MuxBridge) -> io::Result<ForwardBridges> {
        // M2 (review W2-F3): duplicate socket names are a hard config error,
        // exactly like the oracle's throw inside `startForwardSockets` — two
        // forwards resolving to the same `<name>.sock` would shadow each
        // other on a raw first-wins bind. Reuse the registry's duplicate
        // check before binding anything; the forward limit is set to the
        // actual plan size so only the duplicate rule can fire here.
        let mut registry = ForwardRegistry::new(ForwardPolicy {
            max_forwards: self.plan.forwards.len().max(1),
            max_connections_per_forward: 128,
        });
        for fwd in &self.plan.forwards {
            registry
                .register(fwd.clone())
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
        }

        let mut tasks = Vec::new();
        let mut paths = Vec::new();
        for fwd in &self.plan.forwards {
            let path = forward_socket_path(&self.plan.runtime_dir, fwd);
            let _ = std::fs::remove_file(&path);
            let listener = tokio::net::UnixListener::bind(&path)?;
            chmod(&path, 0o600)?;
            let target = fwd_target(fwd.guest_port);
            let ready = self.mux_ready.clone();
            let accept_bridge = bridge.clone();
            let label = fwd.label_or_default();
            let conditions = Arc::clone(&self.conditions);
            let streams = Arc::clone(&self.mux_streams);
            tasks.push(tokio::spawn(async move {
                loop {
                    let Ok((client, _)) = listener.accept().await else {
                        break;
                    };
                    let bridge = accept_bridge.clone();
                    let target = target.clone();
                    let mut ready = ready.clone();
                    let label = label.clone();
                    let conditions = Arc::clone(&conditions);
                    let streams = Arc::clone(&streams);
                    tokio::spawn(async move {
                        // W2-F6 (review W2-F6): the whole open — tunnel wait
                        // plus OPEN confirmation — is bounded by one ~30 s
                        // deadline, mirroring the oracle's
                        // `openStream(target, 30_000)`: a client accepted
                        // before the guest HELLO must not hang forever. On
                        // timeout or refusal the client is dropped and the
                        // oracle's `MUX_OPEN_FAILED` condition recorded.
                        let opened = tokio::time::timeout(FORWARD_OPEN_DEADLINE, async {
                            let _ = ready.wait_for(|r| *r).await;
                            bridge.open(&target).await
                        })
                        .await;
                        match opened {
                            Ok(Ok(mut stream)) => {
                                // M7: a successfully opened worker-side
                                // stream counts on `selfStats.muxStreams`
                                // for its whole lifetime (guard dropped with
                                // the stream).
                                let _guard = StreamCountGuard::acquire(&streams);
                                let mut client = client;
                                let _ =
                                    tokio::io::copy_bidirectional(&mut client, &mut stream).await;
                            }
                            Ok(Err(e)) => {
                                conditions.record(
                                    "port-forward",
                                    MUX_OPEN_FAILED,
                                    format!("{label}: stream open failed: {e}"),
                                );
                            }
                            Err(_) => {
                                conditions.record(
                                    "port-forward",
                                    MUX_OPEN_FAILED,
                                    format!("{label}: stream open failed: open deadline exceeded"),
                                );
                            }
                        }
                    });
                }
            }));
            paths.push(path);
        }
        Ok(ForwardBridges { tasks, paths })
    }

    async fn connect_serial(&mut self, remaining: Duration) -> Result<(), String> {
        let attempts = usize::try_from(remaining.as_millis() / 200).unwrap_or(1).max(1);
        let options = ConsoleOptions {
            retry: Retry::new(attempts, Duration::from_millis(200)),
            ..Default::default()
        };
        let console = Console::connect(SerialAddress::Unix(self.plan.serial_path.clone()), options)
            .await
            .map_err(|e| format!("serial: {e:?}"))?;
        // Serial hub (oracle `serial:data` broadcast + `sendInput`): owns
        // the console; fans output bytes to subscribers (login detection,
        // `attach`) and forwards queued host input to the guest.
        // W3-F3 note: every queue this hub relies on is bounded — the
        // output fan-out is a bounded broadcast (`SERIAL_HUB_CAPACITY`;
        // lagged subscribers skip rather than buffer) and host→guest input
        // is a bounded mpsc (`SERIAL_INPUT_QUEUE`); no unbounded buffering
        // is introduced here.
        let mut in_rx = self
            .serial_in_rx
            .take()
            .ok_or("serial input queue already consumed")?;
        let out_tx = self.serial_tx.clone();
        let stop = Arc::clone(&self.serial_stop);
        tokio::spawn(async move {
            let mut console = console;
            loop {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                tokio::select! {
                    event = console.next_event() => match event {
                        Some(ConsoleEvent::Serial(SerialEvent::Line { bytes, .. }))
                        | Some(ConsoleEvent::Serial(SerialEvent::Data(bytes))) => {
                            let _ = out_tx.send(bytes);
                        }
                        Some(_) => {}
                        None => break,
                    },
                    input = in_rx.recv() => match input {
                        Some(bytes) => {
                            let _ = console.send_input(&bytes);
                        }
                        None => break,
                    },
                }
            }
            console.shutdown().await;
        });
        Ok(())
    }

    /// Oracle `fail()`: classify, record last-exit, fast teardown (a wedged
    /// boot does not get the full grace). Always returns `Err`.
    async fn fail_boot(&mut self, message: String) -> Result<(), BootFailure> {
        self.phase = Phase::Failed;
        let record = if let Some(exit) = self.child_exit() {
            LastExit::Failed {
                failure: FailureKind::QemuExit,
                exit_code: exit.code.map(f64::from),
                at: now_iso(),
            }
        } else {
            // Spawned but no QEMU exit and no clean timeout message: the
            // boot could not complete (oracle maps both to boot-timeout).
            LastExit::Failed {
                failure: FailureKind::BootTimeout,
                exit_code: None,
                at: now_iso(),
            }
        };
        let _ = write_last_exit(&self.plan.vm_dir, &record);
        self.fast_teardown().await;
        Err(BootFailure { record, message })
    }

    async fn fast_teardown(&mut self) {
        self.serial_stop.store(true, Ordering::SeqCst);
        self.mux_stop.store(true, Ordering::SeqCst);
        if let Some(child) = self.child.clone() {
            if child.running() {
                child.force_stop().await;
            }
        }
        if let Some(forwards) = self.forwards.take() {
            forwards.close();
        }
        if let Some(qmp) = &self.qmp {
            qmp.shutdown().await;
        }
        if let Some(proxy) = &self.proxy {
            proxy.shutdown();
        }
        if let Some(share) = self.share.take() {
            let _ = tokio::time::timeout(Duration::from_secs(2), share.shutdown()).await;
        }
    }
}

/// Dial a chardev socket (QEMU binds `server,nowait`) until it answers or
/// the stop flag trips.
async fn dial_chardev(path: &Path, stop: &AtomicBool) -> Option<UnixStream> {
    loop {
        if stop.load(Ordering::SeqCst) {
            return None;
        }
        match UnixStream::connect(path).await {
            Ok(stream) => return Some(stream),
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
}

fn chmod(path: &Path, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    }
    let _ = (path, mode);
    Ok(())
}

fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    std::fs::write(path, bytes)?;
    chmod(path, 0o600)
}

/// Epoch milliseconds (oracle `Date.now()`; milestone timestamps on the
/// `vm.get` status surface).
pub fn epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// ISO-8601 UTC timestamp (the oracle uses `new Date().toISOString()`;
/// seconds precision is sufficient for last-exit ordering).
pub fn now_iso() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let (days, rem) = (secs / 86_400, secs % 86_400);
    let (y, mo, d) = civil_from_days(days as i64);
    format!(
        "{y:04}-{mo:02}-{d:02}T{:02}:{:02}:{:02}.000Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// Howard Hinnant's `civil_from_days` (days since 1970-01-01 → Y-M-D UTC).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// `ProxyServer::start` error shim (its error is a bare `String`).
#[derive(Debug)]
struct StartError(String);
impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for StartError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_detector_matches_oracle_regex() {
        assert!(is_login_line(b"sandbox login: "));
        assert!(is_login_line(b"login:"));
        assert!(!is_login_line(b"Login incorrect")); // case-sensitive regex
        assert!(!is_login_line(b"ubuntu boot"));
    }

    #[test]
    fn now_iso_formats_utc_timestamps() {
        // Fixed vectors of the civil-date math (not wall clock):
        // 2026-12-23T00:00:00Z = 1797984000 epoch seconds.
        let (y, m, d) = civil_from_days(1797984000 / 86_400);
        assert_eq!((y, m, d), (2026, 12, 23));
        let (y, m, d) = civil_from_days(0);
        assert_eq!((y, m, d), (1970, 1, 1));
        // 2024-02-29T00:00:00Z = 1709164800 (leap-day check).
        let (y, m, d) = civil_from_days(1709164800 / 86_400);
        assert_eq!((y, m, d), (2024, 2, 29));
        let ts = now_iso();
        assert!(ts.ends_with('Z') && ts.contains('T'), "got {ts}");
    }
}
