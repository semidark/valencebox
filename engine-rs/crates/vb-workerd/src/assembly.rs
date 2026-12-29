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
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::AsyncWriteExt;
// AF_UNIX exists only on POSIX hosts; the win32 mux chardev is loopback TCP
// (docs/mux-protocol.md, RESULTS-windows.md), so the unix-only import is
// cfg-gated and the windows target dials the TCP chardev alone (mirrors
// `vb-mux-io/src/address.rs`).
#[cfg(unix)]
use tokio::net::UnixStream;
#[cfg(not(unix))]
use tokio::net::TcpStream;
// win32 forward sockets are named pipes (sock.ts: libuv has no AF_UNIX on
// Windows; `\\.\pipe\valencebox-<scope16>-<name>`, first-instance-free so
// multiple server instances may wait for clients like libuv's `net.Server`).
#[cfg(not(unix))]
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use tokio::sync::{broadcast, mpsc, watch};
use tokio::time::Instant;
use vb_egress::config::EgressConfigInput;
use vb_egress::secrets::{is_valid_env_name, placeholder_from_seed, ResolvedSecret};
use vb_egress_io::{ProxyConfig, ProxyServer};
use vb_forwards::name::fwd_target;
// unix-only: the win32 forward arm binds named pipes (see forward_named_pipe_name).
#[cfg(unix)]
use vb_forwards::name::forward_socket_path;
#[cfg(not(unix))]
use vb_forwards::name::forward_named_pipe_name;
use vb_forwards::registry::{ForwardPolicy, ForwardRegistry, MUX_OPEN_FAILED};
use vb_forwards::ForwardConfig;
use vb_model::domain::{FailureKind, StopReason};
use vb_model::dto::last_exit::LastExit;
use vb_mux::{MuxChannel, Role};
use vb_mux_svc::MuxBridge;
use vb_qmp_io::{IoConfig, IoEvent, QmpEndpoint, QmpIo};
use vb_serial::SerialEvent;
use vb_serial_io::{Address as SerialAddress, Console, ConsoleEvent, ConsoleOptions, Retry};
use vb_share::config::{ShareConfig, ShareToken};
use vb_share_fs::DiskStore;
use vb_share_http::{ShareHttp, ShareHttpServer};

use crate::child::{ChildExit, ChildHandle, QemuProcess};
use crate::conditions::ConditionSink;
use crate::gates::write_last_exit;
use crate::nonce::{new_nonce, new_seed};

/// Spec default for the balloon's lower bound (oracle `DEFAULT_BALLOON_FLOOR_MB`,
/// `config.ts`); the Option B controller's floor when the spec omits
/// `balloonFloorMb` (design §Option B: target ∈ [floor, memMb]).
pub const DEFAULT_BALLOON_FLOOR_MB: u64 = 512;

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

/// Chunk-boundary-tolerant login scan over the serial fan-out. The oracle
/// regexed the WHOLE accumulated serial log (`vm-manager.ts` `_serialLog`);
/// the serial hub here broadcasts per-read chunks and the win32 TCP serial
/// transport delivers them 1 byte at a time, so `login:` straddles chunk
/// boundaries on every boot. Carries the last `login:`.len()-1 bytes into
/// the next chunk so a split prompt still matches — chunk-local matching
/// missed it and every win32 boot burned the full 240 s boot deadline.
#[derive(Default)]
pub struct LoginScan {
    tail: Vec<u8>,
}

impl LoginScan {
    /// Feed one serial chunk; returns true once `login:` has been seen.
    pub fn login_chunk(&mut self, bytes: &[u8]) -> bool {
        self.tail.extend_from_slice(bytes);
        let hit = is_login_line(&self.tail);
        let keep = b"login:".len() - 1;
        if self.tail.len() > keep {
            let start = self.tail.len() - keep;
            self.tail.drain(..start);
        }
        hit
    }
}

/// Resolve configured secrets to concrete values with generated placeholders
/// (`egress-proxy.ts` `resolveSecrets`; runs at pre-spawn so a bad source
/// fails the boot before QEMU starts). Priority: `value` > `fromFile`
/// (trimEnd) > `fromEnv`. Messages mirror the TS throws verbatim.
fn resolve_secrets(cfg: &EgressConfigInput) -> Result<Vec<ResolvedSecret>, String> {
    let mut out = Vec::with_capacity(cfg.secrets.len());
    for spec in &cfg.secrets {
        // The TS re-validates the env name here too (config already checked
        // it, but a regression must not ship a malformed cmdline pair).
        if !is_valid_env_name(&spec.env) {
            return Err(format!(
                "egress secret: invalid environment variable name '{}'",
                spec.env
            ));
        }
        let value = if let Some(v) = &spec.value {
            v.clone()
        } else if let Some(file) = &spec.from_file {
            let file_path = expand_home(file);
            let raw = std::fs::read_to_string(&file_path).map_err(|e| {
                format!(
                    "egress secret '{}': failed to read file '{}': {e}",
                    spec.env,
                    file_path.display()
                )
            })?;
            let trimmed = raw.trim_end().to_string();
            if trimmed.is_empty() {
                return Err(format!(
                    "egress secret '{}': file '{}' is empty",
                    spec.env,
                    file_path.display()
                ));
            }
            trimmed
        } else if let Some(env) = &spec.from_env {
            match std::env::var(env) {
                Ok(v) if !v.is_empty() => v,
                _ => {
                    return Err(format!(
                        "egress secret '{}': host environment variable '{env}' is not set or empty",
                        spec.env
                    ))
                }
            }
        } else {
            return Err(format!(
                "egress secret '{}': must specify 'value', 'fromFile', or 'fromEnv'",
                spec.env
            ));
        };
        out.push(ResolvedSecret {
            env: spec.env.clone(),
            value,
            placeholder: placeholder_from_seed(&new_seed().map_err(|e| {
                format!("egress secret '{}': placeholder entropy: {e}", spec.env)
            })?),
            hosts: spec.hosts.clone(),
        });
    }
    Ok(out)
}

/// `valencebox.secrets=` cmdline value: `"ENV=ph,ENV2=ph"` — placeholders
/// only, never values (`spec.ts` `secretPlaceholdersArg`). `None` renders no
/// cmdline entry (equivalent to the oracle's empty string being falsy).
fn secret_placeholders_arg(secrets: &[ResolvedSecret]) -> Option<String> {
    if secrets.is_empty() {
        return None;
    }
    Some(
        secrets
            .iter()
            .map(|s| format!("{}={}", s.env, s.placeholder))
            .collect::<Vec<_>>()
            .join(","),
    )
}

/// Tilde expansion for secret `fromFile` paths (oracle `resolvePath`,
/// H-11 fix): only bare `~`, `~/…` and `~\…` expand — the oracle's
/// `startsWith("~")` mis-expands `~foo`, and on Windows `~\certs\ca.pem`
/// joins the rooted `\certs\ca.pem` onto the home dir, replacing
/// `C:\Users\alice` with `C:\certs\ca.pem`. Trimming the leading
/// separators after the `~/` / `~\` match keeps the remainder relative.
fn expand_home(raw: &str) -> PathBuf {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"));
    expand_home_in(raw, &home)
}

/// [`expand_home`] with the home dir injected — the test seam (the env
/// read stays in [`expand_home`] so tests never touch the process env).
fn expand_home_in(raw: &str, home: &Path) -> PathBuf {
    let rest = if raw == "~" {
        Some("")
    } else {
        raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\"))
    };
    match rest {
        Some(rest) => home.join(rest.trim_start_matches(['/', '\\'])),
        None => PathBuf::from(raw),
    }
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
    /// MITM CA store dir (state-wide default `<state-dir>/mitm-ca`, or
    /// `mitmCaDir` from host config; the proxy generates/persists
    /// `mitm-ca-cert.pem`/`mitm-ca-key.pem` + the `certs/` leaf cache here
    /// when `egress.enableMitm`).
    pub mitm_ca_dir: Option<PathBuf>,
    /// `egress.caCertFile` (already tilde-expanded): extra upstream-TLS
    /// trust anchors for the MITM re-encryption (in addition to the system
    /// bundle; verification stays on).
    pub upstream_ca_file: Option<PathBuf>,
    /// Resolved port forwards (socket inversion: `<name>.sock` ↔ `fwd:<port>`).
    pub forwards: Vec<ForwardConfig>,
    /// Shared boot deadline (oracle `bootTimeoutMs`).
    pub boot_timeout: Duration,
    /// Graceful-stop grace (oracle `stopGraceMs` resolution).
    pub stop_grace: Duration,
    pub qmp_path: PathBuf,
    pub mux_path: PathBuf,
    /// win32: loopback TCP address of the mux chardev. QEMU owns the
    /// listener (`server,nowait`) and the worker dials it — the win32 shape
    /// of the TS oracle's `allocMuxTransport` + `net.createConnection(port,
    /// "127.0.0.1")` (docs/mux-protocol.md, RESULTS-windows.md). Populated
    /// by the win32 branch of `main.rs::prepare` (port allocated there, in
    /// the oracle's order); `mux_path` is unused on win32.
    #[cfg(not(unix))]
    pub mux_tcp_addr: SocketAddr,
    /// win32: loopback TCP port of the QMP chardev (TS `allocQmpTransport`;
    /// QEMU binds `-qmp tcp:127.0.0.1:<port>,server,nowait`, the worker
    /// dials [`vb_qmp_io::QmpEndpoint::Tcp`]). `qmp_path` is unused on win32.
    #[cfg(not(unix))]
    pub qmp_tcp_port: u16,
    /// win32: loopback TCP port of the serial chardev (TS
    /// `allocSerialTransport`; QEMU binds
    /// `-serial tcp:127.0.0.1:<port>,server,nowait`, the worker dials via
    /// [`vb_serial_io::Address::tcp`]). `serial_path` is unused on win32.
    #[cfg(not(unix))]
    pub serial_tcp_port: u16,
    pub serial_path: PathBuf,
    /// Option B balloon controller inputs (design §Option B): the resolved
    /// `balloon` config block plus the per-VM bounds from the spec — `memMb`
    /// (full guest size; the balloon is unset at boot, so it is also the
    /// controller's initial "current") and `balloonFloorMb` (lower bound,
    /// spec default 512, [`DEFAULT_BALLOON_FLOOR_MB`]). When the target
    /// stored here says `enabled: false` the controller task does not start;
    /// the device-line properties stay on unconditionally (stats are cheap
    /// and diagnostic).
    pub balloon: BalloonPlan,
}

/// What the Option B balloon controller needs from the plan (design §Option B
/// "Config" + "Controller task"): the resolved `balloon` block (via
/// `vb_config::balloon::resolve_balloon`) and the spec's memory bounds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BalloonPlan {
    /// The validated `balloon` configuration block (absent → defaults;
    /// `enabled: false` → no controller task).
    pub config: vb_balloon::BalloonConfig,
    /// The spec's `memMb` — the guest's full memory: the balloon's upper
    /// bound and the initial `current` belief (the balloon is unset at boot).
    pub mem_mb: u64,
    /// The spec's `balloonFloorMb` (default 512): the balloon's lower bound.
    pub floor_mb: u64,
}

impl WorkerPlan {
    /// The mux chardev endpoint [`dial_chardev`] connects to: the AF_UNIX
    /// path on POSIX, the loopback TCP address on win32.
    fn mux_endpoint(&self) -> ChardevEndpoint {
        #[cfg(unix)]
        {
            ChardevEndpoint::Unix(self.mux_path.clone())
        }
        #[cfg(not(unix))]
        {
            ChardevEndpoint::Tcp(self.mux_tcp_addr)
        }
    }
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
    /// Rendered `valencebox.secrets=ENV=ph,ENV2=ph` cmdline value from the
    /// resolved secrets (None when no secrets are configured).
    pub proxy_secrets: Option<String>,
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

/// M-13 condition code: a win32 forward named pipe stopped listening for a
/// FATAL reason (the accept loop surfaces the error instead of spinning on
/// it silently; boot-time failures go through `fail_boot` instead).
#[cfg(not(unix))]
const FORWARD_PIPE_FAILED: &str = "PIPE_LISTEN_FAILED";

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
    /// Rendered `valencebox.secrets` cmdline value (None = no secrets).
    proxy_secrets: Option<String>,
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
            proxy_secrets: None,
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

    /// The connected QMP channel (post-start; `None` before `start()`). The
    /// handle is clone-able, so the Option B balloon controller and other
    /// background tasks can share the same run loop without holding `&self`.
    #[must_use]
    pub fn qmp_io(&self) -> Option<QmpIo> {
        self.qmp.clone()
    }

    /// The plan's Option B balloon inputs, copied (small, `Copy`).
    #[must_use]
    pub fn balloon(&self) -> BalloonPlan {
        self.plan.balloon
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

    /// C-07: watch the child's death at runtime (oracle: the
    /// `qemuProcess.on("exit")` handler fires `fail(failureFor(qemuExit))`
    /// when no stop/kill was requested). The returned future owns a cloned
    /// [`ChildHandle`] — it borrows nothing from `self`, so the worker can
    /// race it against the stop latch and still take `&mut self` for the
    /// stop ladder afterwards.
    ///
    /// Waits in 30 s [`ChildHandle::wait_exit`] slices: a runtime watch must
    /// not carry an overall deadline (a VM may legitimately run for days),
    /// the slice only bounds a single wait. No child ever spawned → wait
    /// forever (the worker calls this only after a successful boot;
    /// fail-closed beats fabricating an exit).
    ///
    /// (No `#[must_use]`: the *future* is the value — dropping it cancels
    /// the watch, and `clippy::double_must_use` rejects the attribute on
    /// an `impl Future` return.)
    pub fn wait_child_exit(&self) -> impl std::future::Future<Output = ChildExit> + Send + 'static {
        let child = self.child.clone();
        async move {
            if let Some(child) = child {
                loop {
                    if let Some(exit) = child.wait_exit(Duration::from_secs(30)).await {
                        return exit;
                    }
                    // Slice deadline: the child is still alive; keep
                    // watching (each iteration re-checks the published
                    // exit first, so a death mid-slice is never missed).
                }
            }
            loop {
                tokio::time::sleep(Duration::from_secs(60)).await;
            }
        }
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
            proxy_secrets: self.proxy_secrets.clone(),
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
                let mut scan = LoginScan::default();
                while !seen {
                    match serial_rx.recv().await {
                        // The oracle regexed the WHOLE accumulated serial log
                        // (`vm-manager.ts` `_serialLog`); the serial hub here
                        // fans out per-read chunks (win32 TCP delivers 1 byte
                        // at a time), so `login:` routinely straddles chunk
                        // boundaries. `LoginScan` carries the overlap window
                        // across chunks — chunk-local matching missed the
                        // prompt on win32 and every boot burned the full
                        // 240 s deadline.
                        Ok(bytes) => seen = scan.login_chunk(&bytes),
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
        if was_running {
            if self.child_running() {
                let mut shutdown_requested = false;
                if *self.mux_ready.borrow() {
                    if let Some(bridge) = self.bridge.clone() {
                        let opened =
                            tokio::time::timeout(Duration::from_secs(3), bridge.open("shutdown")).await;
                        if let Ok(Ok(mut stream)) = opened {
                            // The guest powers out and the tunnel dies; the
                            // stop path awaits the QEMU exit, it does not
                            // read this stream. FIN (oracle `s.end()`), then
                            // drop.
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
        } else if self.child_running() {
            // M-12: stop-during-boot. The guest never booted: there is no
            // final unison flush to protect (the host dir is canonical and
            // the initial pull only reads from the host), microvm QMP
            // powerdown is a no-op — and the finding demands prompt
            // termination, not the full grace wait (up to 120 s of a
            // pointless powerdown + wait). Force-stop the child and take
            // the ladder tail directly.
            //
            // Deliberate oracle deviation: the oracle's doStop `!wasRunning`
            // branch still sends the shutdown and waits out the grace;
            // during boot that grace protects nothing and the user's stop
            // is a direct command, so this port terminates promptly.
            let child = self.child.clone().expect("child_running checked");
            child.force_stop().await;
            child.wait_exit(Duration::from_secs(5)).await;
            killed = true;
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

        // Per-VM egress proxy: loopback bind, per-VM token, MITM secrets.
        let mut policy = plan.egress.to_policy_config();
        let proxy_token = new_nonce()?;
        policy.auth_token = proxy_token.clone();
        // Resolve secret values + placeholders (TS `resolveSecrets`:
        // value > fromFile(trimEnd) > fromEnv; placeholder from /dev/urandom).
        let secrets = resolve_secrets(&plan.egress).map_err(StartError)?;
        self.proxy_secrets = secret_placeholders_arg(&secrets);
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
            enable_mitm: plan.egress.enable_mitm,
            secrets,
            mitm_ca_dir: plan.mitm_ca_dir.clone(),
            upstream_ca_file: plan.upstream_ca_file.clone(),
            // H-08: wire the validated `maxConnections`/`rateLimitPerMin`
            // knobs (P06 stores them as `Option`; absent key = the spec.ts
            // `buildProxyConfig` defaults 256 / 0 — NOT
            // `ProxyConfig::default()`'s 128, whose vb-egress-io default is
            // deliberately left untouched by this wiring).
            max_connections: plan.egress.max_connections.unwrap_or(256),
            rate_limit_per_min: plan.egress.rate_limit_per_min.unwrap_or(0),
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
        // fw_cfg guest CA: `guestCaFile` wins; otherwise the proxy's own
        // MITM CA certificate (only present when `enableMitm`), mirroring
        // the oracle (`vm-instance.ts:290`).
        let mut mitm_ca = None;
        let ca_src = match (&plan.guest_ca_file, self.proxy.as_ref().and_then(|p| p.mitm_ca_cert_path())) {
            (Some(guest), _) => Some(guest.clone()),
            (None, Some(proxy_ca)) => Some(proxy_ca.to_path_buf()),
            (None, None) => None,
        };
        if let Some(ca) = ca_src {
            let dest = plan.runtime_dir.join("mitm-ca.pem");
            // H-06: atomic 0600 install (temp+rename) — a concurrent
            // reader can never see a torn or umask-exposed CA file.
            copy_private(&ca, &dest)?;
            mitm_ca = Some(dest);
        }
        self.mitm_ca_file = mitm_ca;
        Ok(())
    }

    async fn connect_qmp(&mut self, remaining: Duration) -> Result<(), String> {
        let cfg = IoConfig {
            connect_timeout_ms: u64::try_from(remaining.as_millis().max(1)).unwrap_or(u64::MAX),
            ..Default::default()
        };
        // Chardev endpoint: POSIX unix socket (`qmp.sock`), win32 loopback
        // TCP (`qmp.ts` `connect(port, "127.0.0.1")`; QEMU owns the
        // `-qmp tcp:127.0.0.1:<port>,server,nowait` listener).
        #[cfg(unix)]
        let endpoint = QmpEndpoint::Unix(self.plan.qmp_path.clone());
        #[cfg(not(unix))]
        let endpoint = QmpEndpoint::Tcp {
            host: "127.0.0.1".to_string(),
            port: self.plan.qmp_tcp_port,
        };
        let (qmp, mut events) = QmpIo::spawn(endpoint, cfg)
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
        // H4 (review W4-1): negotiate before any command. The session now
        // enforces real QEMU's rule locally (every command except
        // qmp_capabilities is refused pre-negotiation), and negotiate() is
        // settled: it resolves when QEMU's reply lands.
        match tokio::time::timeout(Duration::from_secs(5), qmp.negotiate(5_000)).await {
            Err(_) => return Err("qmp: qmp_capabilities negotiate timed out".into()),
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(format!("qmp: {e}")),
        }
        // Drain QMP events (SHUTDOWN etc.) so the bounded queue never
        // stalls the pump; the oracle only logs them. W3-F3 note: this
        // drain is the consumer of `event_queue_cap` (RS-05) — a burst of
        // unconsumed events drops at the bounded channel instead of growing
        // memory on the QMP pump thread.
        tokio::spawn(async move {
            while events.next_async().await.is_some() {}
        });
        // No balloon command at boot — oracle parity. The TS oracle never
        // inflates the balloon on start: the guest keeps its full `memMb`
        // and `balloonFloorMb` is only the clamp of the runtime
        // `VmInstance.setBalloon` control (`vm-manager.ts:124-127`), which
        // nothing calls today. NOTE the QMP `balloon` value is the memory
        // the GUEST KEEPS (`virtio_balloon_to_target`: `num_pages =
        // ram_size - value`), so the previous boot-time
        // `set_balloon(balloonFloorMb)` shrank every guest to the floor
        // (4 GiB spec → 331 MiB usable, OOM-killing `apt`); it was a
        // mistranslation of "floor" as a boot target. The field stays in
        // the plan as spec metadata for a future runtime balloon verb.
        self.qmp = Some(qmp);
        Ok(())
    }

    fn start_mux_thread(&mut self) {
        let proxy = self.proxy.clone();
        let share_addr = self.share.as_ref().map(ShareHttpServer::local_addr);
        let ready_tx = self.mux_ready_tx.clone();
        let thread_ready_tx = self.mux_ready_tx.clone();
        let stop = Arc::clone(&self.mux_stop);
        let mux_endpoint = self.plan.mux_endpoint();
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
                    if let Some(stream) = dial_chardev(&mux_endpoint, &stop).await {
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
        // paths are only pushed in the unix arm below (win32 pipes need no
        // unlink-on-drop); the binding itself is shared by both arms.
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut paths = Vec::new();
        // POSIX: one `<runtimeDir>/<name>.sock` UnixListener per forward
        // (socket inversion; stale files unlinked before bind).
        #[cfg(unix)]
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
                    let accept_bridge = accept_bridge.clone();
                    let target = target.clone();
                    let ready = ready.clone();
                    let label = label.clone();
                    let conditions = Arc::clone(&conditions);
                    let streams = Arc::clone(&streams);
                    tokio::spawn(async move {
                        bridge_forward_client(
                            client,
                            accept_bridge,
                            target,
                            ready,
                            label,
                            conditions,
                            streams,
                        )
                        .await
                    });
                }
            }));
            paths.push(path);
        }
        // win32: one scoped named pipe per forward (`\\.\pipe\valencebox-
        // <scope16>-<name>`, `sock.ts`). No stale-file case (pipes vanish
        // with the worker process) and no chmod (the pipe's default DACL +
        // the mux-RPC auth token are the boundary, like `worker.sock`).
        // ServerOptions default allows multiple instances of one name
        // (`first_pipe_instance(false)`), so the accept loop keeps exactly
        // one instance waiting while the accepted one is bridged — libuv's
        // `net.Server.listen(pipe)` instance churn in miniature. The TS
        // oracle's `close()` unlinks are no-ops on win32; dropping the
        // instance handles here closes the pipes.
        //
        // M-13: the FIRST waiting instance is created synchronously here —
        // a fatal error (bad name, access denied) fails the boot like the
        // unix branch's `UnixListener::bind?`, instead of hiding inside a
        // spawned task's silent retry loop. In-task recreation retries
        // ONLY ERROR_PIPE_BUSY, bounded, and records + stops on any other
        // error (`create_waiting_pipe`).
        #[cfg(not(unix))]
        for fwd in &self.plan.forwards {
            let scope = forward_scope_hex16(&self.plan.runtime_dir);
            let name = forward_named_pipe_name(&scope, fwd);
            let first = ServerOptions::new().create(&name)?;
            let target = fwd_target(fwd.guest_port);
            let ready = self.mux_ready.clone();
            let accept_bridge = bridge.clone();
            let label = fwd.label_or_default();
            let conditions = Arc::clone(&self.conditions);
            let streams = Arc::clone(&self.mux_streams);
            tasks.push(tokio::spawn(async move {
                let mut waiting = first;
                loop {
                    match waiting.connect().await {
                        Ok(()) => {
                            // M-13: re-create the next waiting instance
                            // BEFORE spawning the bridge for the accepted
                            // client — the name must not sit without a
                            // listener while this task handles the client
                            // (the pre-fix loop's zero-listener window
                            // made a concurrent dialer see
                            // ERROR_FILE_NOT_FOUND). A residual
                            // microsecond gap between `connect()`
                            // consuming the instance and `create()`
                            // returning is inherent to the tokio API.
                            let next = create_waiting_pipe(&name, &conditions).await;
                            spawn_forward_bridge(
                                waiting,
                                accept_bridge.clone(),
                                target.clone(),
                                ready.clone(),
                                label.clone(),
                                Arc::clone(&conditions),
                                Arc::clone(&streams),
                            );
                            match next {
                                Some(next) => waiting = next,
                                // Fatal: the condition is recorded inside
                                // the helper. The accepted client above is
                                // still bridged; stop listening.
                                None => break,
                            }
                        }
                        Err(_) => {
                            // Client dropped before the session pumped;
                            // the instance is discarded — recreate and
                            // keep listening (or stop on a fatal error).
                            match create_waiting_pipe(&name, &conditions).await {
                                Some(next) => waiting = next,
                                None => break,
                            }
                        }
                    }
                }
            }));
            // No file to clean up on stop (pipes die with the worker).
        }
        Ok(ForwardBridges { tasks, paths })
    }

    async fn connect_serial(&mut self, remaining: Duration) -> Result<(), String> {
        let attempts = usize::try_from(remaining.as_millis() / 200).unwrap_or(1).max(1);
        let options = ConsoleOptions {
            retry: Retry::new(attempts, Duration::from_millis(200)),
            ..Default::default()
        };
        // Chardev address: POSIX unix socket (`serial.sock`), win32 loopback
        // TCP (`serial-io` dials `tcp:127.0.0.1:<port>`, QEMU's
        // `server,nowait` listener).
        #[cfg(unix)]
        let address = SerialAddress::unix(self.plan.serial_path.clone());
        #[cfg(not(unix))]
        let address = SerialAddress::tcp(self.plan.serial_tcp_port);
        let console = Console::connect(address, options)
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
                        // H-17: forward ONLY `Data` to the fan-out.
                        // `SerialChannel::feed` emits the `Data` chunk AND
                        // the `Line`/`LineOverflow` outcomes of that same
                        // chunk (the model contract: line-framing consumers
                        // need `Line`); broadcasting both duplicated every
                        // byte on `serial_tx` (each `vb attach` line twice).
                        // The fan-out is the oracle's `serial:data` byte
                        // stream — `Data` alone is the complete stream (`Line`
                        // outcomes carry no bytes the `Data` chunk lacks).
                        Some(ConsoleEvent::Serial(SerialEvent::Data(bytes))) => {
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

    /// C-07 runtime classification: an unrequested child death after a
    /// successful boot (crash, OOM kill — or the guest's `poweroff`, for
    /// which the oracle's `StopReason` has no variant: every unrequested
    /// exit takes the `fail()` path). Records the honest last-exit
    /// (`failed`/`qemu-exit` with the exit code), runs the teardown tail
    /// (forwards, QMP, proxy, share — the child already exited, so the
    /// force-stop there is a no-op) and returns the same [`BootFailure`]
    /// shape `start()` returns, so the worker's runtime-fail arm records
    /// the condition identically to a boot failure.
    pub async fn fail_runtime(&mut self, exit: ChildExit) -> BootFailure {
        let message = format!(
            "qemu exited unexpectedly (code {}, signal {})",
            exit.code.map_or("?".into(), |c| c.to_string()),
            exit.signal.map_or("none".into(), |s| s.to_string()),
        );
        // `fail_boot` always returns `Err` (it IS the failure path): the
        // record and the message ride back out through the error.
        self.fail_boot(message).await.expect_err("fail_boot always fails")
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

/// The mux chardev endpoint the worker dials. Only the platform-relevant
/// shape exists per target (mirrors `vb-mux-io::Address`): an AF_UNIX path
/// on POSIX, a loopback TCP address on win32 (QEMU binds `server,nowait`
/// either way; the host connects).
#[derive(Debug, Clone)]
enum ChardevEndpoint {
    #[cfg(unix)]
    Unix(PathBuf),
    #[cfg(not(unix))]
    Tcp(SocketAddr),
}

/// The connected mux chardev stream (POSIX: AF_UNIX; win32: loopback TCP).
#[cfg(unix)]
type ChardevStream = UnixStream;
#[cfg(not(unix))]
type ChardevStream = TcpStream;

/// Dial the mux chardev (QEMU binds `server,nowait`) until it answers or
/// the stop flag trips. POSIX: the AF_UNIX socket path. win32: loopback TCP
/// — QEMU owns the listener and the host connects (`docs/mux-protocol.md`,
/// `docs/spike-strict-portability/RESULTS-windows.md`; the TS oracle dials
/// the win32 chardev with `net.createConnection(port, "127.0.0.1")`).
async fn dial_chardev(endpoint: &ChardevEndpoint, stop: &AtomicBool) -> Option<ChardevStream> {
    loop {
        if stop.load(Ordering::SeqCst) {
            return None;
        }
        let dialed = match endpoint {
            #[cfg(unix)]
            ChardevEndpoint::Unix(path) => UnixStream::connect(path).await,
            #[cfg(not(unix))]
            ChardevEndpoint::Tcp(addr) => TcpStream::connect(addr).await,
        };
        match dialed {
            Ok(stream) => return Some(stream),
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
}

/// One accepted forward client, bridged to its `fwd:<guestPort>` mux
/// stream. Shared by the POSIX (UnixListener accept) and win32 (named-pipe
/// connect) accept loops. The body is the oracle's connection handler
/// (`port-forwards.ts:88-105`):
///
/// W2-F6 (review W2-F6): the whole open — tunnel wait plus OPEN
/// confirmation — is bounded by one ~30 s deadline, mirroring the oracle's
/// `openStream(target, 30_000)`: a client accepted before the guest HELLO
/// must not hang forever. On timeout or refusal the client is dropped and
/// the oracle's `MUX_OPEN_FAILED` condition recorded. A successfully opened
/// worker-side stream counts on `selfStats.muxStreams` for its whole
/// lifetime (M7; guard dropped with the stream).
async fn bridge_forward_client<C>(
    mut client: C,
    bridge: MuxBridge,
    target: String,
    mut ready: watch::Receiver<bool>,
    label: String,
    conditions: Arc<ConditionSink>,
    streams: Arc<AtomicUsize>,
) where
    C: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let opened = tokio::time::timeout(FORWARD_OPEN_DEADLINE, async {
        let _ = ready.wait_for(|r| *r).await;
        bridge.open(&target).await
    })
    .await;
    match opened {
        Ok(Ok(mut stream)) => {
            let _guard = StreamCountGuard::acquire(&streams);
            let _ = tokio::io::copy_bidirectional(&mut client, &mut stream).await;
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

/// M-13: classify a win32 forward-pipe create error for the accept loop.
/// `ERROR_PIPE_BUSY` (231 — the pipe manager is saturated or another
/// instance is mid-connect) is TRANSIENT: retry within the bounded budget.
/// Every other error (bad name, access denied, …) is FATAL: record the
/// condition and stop listening instead of spinning silently forever on an
/// error that will never clear. Pure — the unit tests below exercise it on
/// every platform (the `lock.rs::classify_pipe_error` precedent).
#[cfg(any(test, not(unix)))]
#[derive(Debug, PartialEq, Eq)]
enum PipeCreateOutcome {
    /// Transient: retry within the bounded busy budget.
    Busy,
    /// Fatal: record the condition and stop listening.
    Fatal,
}

/// M-13 error classification (see [`PipeCreateOutcome`]).
#[cfg(any(test, not(unix)))]
fn classify_pipe_create_error(e: &std::io::Error) -> PipeCreateOutcome {
    match e.raw_os_error() {
        Some(231) => PipeCreateOutcome::Busy,
        _ => PipeCreateOutcome::Fatal,
    }
}

/// M-13: create the next waiting pipe instance for `name` (win32 forward
/// accept loop).
///
/// `ERROR_PIPE_BUSY` (231) is transient: retry with 100 ms sleeps up to a
/// BOUNDED budget (~5 s). Every other error is fatal: record the
/// `port-forward` condition and return `None` so the accept loop stops
/// instead of spinning silently forever.
#[cfg(not(unix))]
async fn create_waiting_pipe(name: &str, conditions: &ConditionSink) -> Option<NamedPipeServer> {
    /// Bounded busy-retry budget: 50 tries × 100 ms ≈ 5 s.
    const MAX_BUSY_TRIES: u32 = 50;

    for _ in 0..MAX_BUSY_TRIES {
        match ServerOptions::new().create(name) {
            Ok(pipe) => return Some(pipe),
            Err(e) => match classify_pipe_create_error(&e) {
                PipeCreateOutcome::Busy => {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                PipeCreateOutcome::Fatal => {
                    conditions.record(
                        "port-forward",
                        FORWARD_PIPE_FAILED,
                        format!("named pipe '{name}' listen failed: {e}"),
                    );
                    return None;
                }
            },
        }
    }
    conditions.record(
        "port-forward",
        FORWARD_PIPE_FAILED,
        format!("named pipe '{name}' stayed busy for {MAX_BUSY_TRIES} attempts"),
    );
    None
}

/// Spawn one accepted forward client's bridge task (win32 accept loop;
/// mirrors the unix branch's per-accept spawn).
#[cfg(not(unix))]
fn spawn_forward_bridge<C>(
    client: C,
    bridge: MuxBridge,
    target: String,
    ready: watch::Receiver<bool>,
    label: String,
    conditions: Arc<ConditionSink>,
    streams: Arc<AtomicUsize>,
) where
    C: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        bridge_forward_client(client, bridge, target, ready, label, conditions, streams).await;
    });
}

/// win32 forward-pipe scope (`sock.ts:23-24`, ADDR-01): the first 16 hex
/// chars of SHA-256 of the **lowercased** runtime dir — the same digest the
/// `worker` lock pipe uses (`lock.rs::pipe_scope_hex16`, pinned vectors
/// there). Kept here because the lock module is not shared surface; the
/// pure derivation stays byte-identical with the lock's copy.
#[cfg(not(unix))]
fn forward_scope_hex16(runtime_dir: &Path) -> String {
    let digest = vb_hash::sha256_hex(runtime_dir.display().to_string().to_lowercase().as_bytes());
    digest[..16].to_string()
}

/// H-06 (docs/REVIEW-2026-12-28-pre-merge.md): write private material
/// (proxy.token, share-config.json) with 0600 from the very first open —
/// no default-umask window where the file exists group/other-readable —
/// and install it via an atomic temp+rename so no reader ever observes a
/// torn/partial target. Same pattern as the merged
/// `vb-egress-io/src/certs.rs`; kept in-crate because the two crates share
/// no file-write surface (no cross-crate dependency introduced).
fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    atomic_write(path, bytes, 0o600)
}

/// Copy `src` to `dest` with the same atomic 0600 install as
/// [`write_private`] (the `mitm-ca.pem` guest-CA delivery, H-06). The
/// source is only ever read, never modified; the CA bundle is small, so
/// buffering it and installing via one atomic rename keeps the copy
/// semantics.
fn copy_private(src: &Path, dest: &Path) -> io::Result<()> {
    let bytes = std::fs::read(src)?;
    atomic_write(dest, &bytes, 0o600)
}

/// Atomically replace `path` with `bytes` (H-06): the content goes to a
/// unique temp file in the SAME directory — created with `create_new` and
/// the final permission bits applied at open — is fsynced, then renamed
/// over the target (atomic on POSIX). A concurrent or crashed writer can
/// never leave a torn or partially written target; at worst an inert temp
/// survives a kill. On Windows `rename` over an existing file is refused
/// (std uses MoveFileExW without REPLACE_EXISTING), so the target is
/// removed first on that platform only — the create_new temp + unique
/// name still guarantee every complete file is one writer's full output.
/// (Port of `vb-egress-io`'s `certs.rs::atomic_write`.)
fn atomic_write(path: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    let dir = path.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "no parent dir for atomic write")
    })?;
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no file name for atomic write"))?
        .to_string_lossy()
        .into_owned();
    let (tmp, mut file) = create_temp(dir, &name, mode)?;
    let flushed = (|| -> io::Result<()> {
        use std::io::Write as _;
        file.write_all(bytes)?;
        file.sync_all()
    })();
    // R2-H08: close the temp handle BEFORE the rename — on Windows an open
    // handle on `tmp` makes `rename` fail with ERROR_SHARING_VIOLATION.
    // (Dropping also happens on the error path, so the `remove_file` below
    // can unlink the temp.)
    drop(file);
    let outcome = flushed.and_then(|()| rename_over(&tmp, path));
    if outcome.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    outcome
}

/// `rename(tmp, path)`, tolerating a pre-existing target on Windows
/// (POSIX rename replaces the target atomically and never takes this
/// branch).
fn rename_over(tmp: &Path, path: &Path) -> io::Result<()> {
    match std::fs::rename(tmp, path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            std::fs::remove_file(path)?;
            std::fs::rename(tmp, path)
        }
        Err(e) => Err(e),
    }
}

/// Per-process unique temp-name sequence (pid + counter).
static NEXT_TMP: AtomicU64 = AtomicU64::new(0);

/// Open a unique `.name.tmp<pid>-<seq>` file next to `dir` with
/// `create_new` and the final mode applied at creation (unix:
/// `OpenOptionsExt::mode`; the umask can only strip bits a freshly created
/// file — 0600 has none to spare — and the chmod re-applies the full mode
/// before any content is written, so the target path itself only ever
/// appears via the rename, already 0600, H-06). `create_new` gives
/// concurrent writers in one directory each their own temp; the first
/// rename wins and later identical writes converge on the same content.
fn create_temp(dir: &Path, name: &str, mode: u32) -> io::Result<(PathBuf, std::fs::File)> {
    for _ in 0..64 {
        let seq = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
        let candidate = dir.join(format!(".{name}.tmp{}-{}", std::process::id(), seq));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(mode);
        }
        match opts.open(&candidate) {
            Ok(f) => {
                chmod(&candidate, mode)?;
                return Ok((candidate, f));
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate a unique temp file name",
    ))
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
    fn login_scan_matches_when_prompt_straddles_chunks() {
        // win32 serial fan-out delivers 1 byte per chunk: the prompt must
        // still be detected (the bug that burned the full boot deadline).
        let stream = b"Ubuntu 24.04.5 LTS demo ttyS0\r\n\r\ndemo login: root\r\n";
        let mut scan = LoginScan::default();
        let mut hit_at = None;
        for (i, b) in stream.iter().enumerate() {
            if scan.login_chunk(std::slice::from_ref(b)) {
                hit_at = Some(i);
                break;
            }
        }
        // Matched exactly when the final ':' of "login:" arrived.
        let want = stream.windows(6).position(|w| w == b"login:").unwrap() + 5;
        assert_eq!(hit_at, Some(want));
    }

    #[test]
    fn login_scan_matches_at_every_split_point() {
        let stream: &[u8] = b"demo login: root";
        for split in 1..stream.len() {
            let mut scan = LoginScan::default();
            let a = scan.login_chunk(&stream[..split]);
            let b = scan.login_chunk(&stream[split..]);
            assert!(a || b, "no match with split at {split}");
        }
    }

    #[test]
    fn login_scan_no_false_positive_across_chunks() {
        let mut scan = LoginScan::default();
        assert!(!scan.login_chunk(b"Login inc"));
        assert!(!scan.login_chunk(b"orrect\r\n"));
        assert!(!scan.login_chunk(b"booting ubuntu"));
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

    // ---- secret resolution + placeholder arg (MITM wiring) ----

    fn scratch_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("vb-workerd-secrets-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn secret_spec(env: &str, from_file: Option<&str>) -> vb_egress::config::SecretSpec {
        vb_egress::config::SecretSpec {
            env: env.to_string(),
            value: None,
            from_file: from_file.map(str::to_string),
            from_env: None,
            hosts: vec!["example.com".to_string()],
        }
    }

    fn cfg_with(specs: Vec<vb_egress::config::SecretSpec>) -> EgressConfigInput {
        EgressConfigInput {
            policy: vb_model::domain::EgressPolicy::None,
            allow_hosts: Vec::new(),
            deny_hosts: Vec::new(),
            allow_ports: vec![80, 443],
            allow_all: false,
            enable_mitm: true,
            secrets: specs,
            upstream_proxy: None,
            upstream_no_proxy: None,
            // H-08 test-literal fix (P15 handoff): the config layer now
            // stores these validated knobs; None = key absent (the
            // spec.ts defaults 256/0 are applied downstream). Production
            // ProxyConfig wiring stays P10/P11's.
            max_connections: None,
            rate_limit_per_min: None,
        }
    }

    #[test]
    fn secret_arg_renders_env_placeholder_pairs() {
        let a = ResolvedSecret {
            env: "API_TOKEN".into(),
            value: "real".into(),
            placeholder: "psbx-sec-aaaaaaaaaaaaaaaaaaaaaaaa".into(),
            hosts: vec![],
        };
        let b = ResolvedSecret {
            env: "DB_PW".into(),
            value: "real2".into(),
            placeholder: "psbx-sec-bbbbbbbbbbbbbbbbbbbbbbbb".into(),
            hosts: vec![],
        };
        assert_eq!(
            secret_placeholders_arg(&[a, b]).as_deref(),
            Some("API_TOKEN=psbx-sec-aaaaaaaaaaaaaaaaaaaaaaaa,DB_PW=psbx-sec-bbbbbbbbbbbbbbbbbbbbbbbb")
        );
        // Empty secret list renders no cmdline entry (oracle: "" is falsy).
        assert_eq!(secret_placeholders_arg(&[]), None);
    }

    #[test]
    fn resolve_secrets_value_beats_from_file() {
        let dir = scratch_dir("value");
        let file = dir.join("secret.txt");
        std::fs::write(&file, b"from-file").unwrap();
        let mut spec = secret_spec("A", Some(file.to_str().unwrap()));
        spec.value = Some("inline".to_string());
        let out = resolve_secrets(&cfg_with(vec![spec])).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].value, "inline");
        assert!(out[0].placeholder.starts_with("psbx-sec-"));
        assert_eq!(out[0].placeholder.len(), "psbx-sec-".len() + 24);
    }

    #[test]
    fn resolve_secrets_trims_from_file_trailing_newlines() {
        let dir = scratch_dir("trim");
        let file = dir.join("secret.txt");
        std::fs::write(&file, b"tok\n\n").unwrap();
        let out =
            resolve_secrets(&cfg_with(vec![secret_spec("A", Some(file.to_str().unwrap()))])).unwrap();
        assert_eq!(out[0].value, "tok");
    }

    #[test]
    fn resolve_secrets_from_env_missing_is_error() {
        let env = format!("VB_RS_TEST_UNSET_{}", std::process::id());
        let mut spec = secret_spec("A", None);
        spec.from_env = Some(env.clone());
        let err = resolve_secrets(&cfg_with(vec![spec])).unwrap_err();
        assert!(
            err.contains(&format!("host environment variable '{env}' is not set or empty")),
            "got: {err}"
        );
    }

    #[test]
    fn resolve_secrets_requires_a_source() {
        let err = resolve_secrets(&cfg_with(vec![secret_spec("A", None)])).unwrap_err();
        assert!(err.contains("must specify 'value', 'fromFile', or 'fromEnv'"), "got: {err}");
    }

    #[test]
    fn win32_pipe_create_error_retries_only_busy() {
        // M-13: the win32 forward accept loop must retry ONLY
        // ERROR_PIPE_BUSY (231 — bounded) and surface every other error as
        // fatal (record + stop listening). The pre-fix loop retried ALL
        // errors silently forever — a 100 ms spin with no condition, on
        // errors that will never clear. Pure classification table, run on
        // every platform (the lock.rs precedent).
        // Transient: pipe manager saturated / another instance mid-connect.
        assert_eq!(
            classify_pipe_create_error(&std::io::Error::from_raw_os_error(231)),
            PipeCreateOutcome::Busy
        );
        // Fatal: name held by another process (ERROR_ACCESS_DENIED).
        assert_eq!(
            classify_pipe_create_error(&std::io::Error::from_raw_os_error(5)),
            PipeCreateOutcome::Fatal
        );
        // Fatal: path not found (ERROR_FILE_NOT_FOUND).
        assert_eq!(
            classify_pipe_create_error(&std::io::Error::from_raw_os_error(2)),
            PipeCreateOutcome::Fatal
        );
        // Fatal: any non-Win32 error (no raw OS code at all).
        assert_eq!(
            classify_pipe_create_error(&std::io::Error::other("x")),
            PipeCreateOutcome::Fatal
        );
    }

    // ---- H-11: tilde expansion — only `~`, `~/`, `~\` expand ----

    #[test]
    fn expand_home_only_bare_tilde_forms_expand() {
        let home = PathBuf::from("/home/alice");
        // Bare ~ and the ~/…/~\… forms expand onto the home dir.
        assert_eq!(expand_home_in("~", &home), home);
        assert_eq!(expand_home_in("~/", &home), home);
        assert_eq!(
            expand_home_in("~/certs/ca.pem", &home),
            PathBuf::from("/home/alice/certs/ca.pem")
        );
        // The ~\ remainder is trimmed of leading separators, so it joins
        // onto the home dir instead of replacing its root (H-11).
        assert_eq!(
            expand_home_in("~\\certs\\ca.pem", &home),
            home.join("certs\\ca.pem")
        );
        // ~foo does NOT expand (the oracle's startsWith("~") mis-expands it).
        assert_eq!(expand_home_in("~foo", &home), PathBuf::from("~foo"));
        // Non-tilde paths pass through untouched.
        assert_eq!(expand_home_in("/abs/path", &home), PathBuf::from("/abs/path"));
        assert_eq!(expand_home_in("rel/path", &home), PathBuf::from("rel/path"));
    }

    #[test]
    fn expand_home_backslash_form_never_leaks_a_rooted_remainder() {
        // H-11 regression shape: pre-fix, `~\certs\ca.pem` produced
        // `home.join("\certs\ca.pem")` — a component that starts with a
        // separator; on Windows that replaced `C:\Users\alice` with
        // `C:\certs\ca.pem`. Post-fix the remainder is separator-free.
        // The rooted-remainder property is platform-typed:
        // - unix: a stale `\certs` component is a LITERAL backslash name
        //   (unix has no `\` separator), so the string check sees the leak;
        // - windows: `\` IS the separator, so a correctly-joined
        //   `<home>\certs\ca.pem` NECESSARILY contains `\certs` — the
        //   property there is component-based: the home dir must stay a
        //   PATH PREFIX (a rooted remainder replaces it — the observed
        //   `C:\certs\ca.pem` corruption). `out.starts_with(home)` also
        //   verifies the post-fix home-prefix shape for the unix-style
        //   injected home used by this seam.
        let home = Path::new("/home/alice");
        let out = expand_home_in("~\\certs\\ca.pem", home);
        #[cfg(not(windows))]
        assert!(
            !out.to_string_lossy().contains("\\certs"),
            "rooted remainder leaked: {out:?}"
        );
        #[cfg(windows)]
        assert!(
            out.starts_with(home),
            "rooted remainder leaked: {out:?}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn expand_home_windows_form_keeps_the_home_root() {
        // The exact H-11 corruption: `~\certs\ca.pem` used to join the
        // rooted `\certs\ca.pem` onto `C:\Users\alice`, yielding
        // `C:\certs\ca.pem` (drive-root replacement).
        let home = PathBuf::from("C:\\Users\\alice");
        let out = expand_home_in("~\\certs\\ca.pem", &home);
        assert_eq!(out, PathBuf::from("C:\\Users\\alice\\certs\\ca.pem"));
        assert_ne!(out, PathBuf::from("C:\\certs\\ca.pem"));
    }

    // ---- H-06: atomic 0600 private writes (proxy.token, share-config,
    //      mitm-ca.pem) — no default-umask window, no torn reads ----
    //
    // The pre-fix `std::fs::write` + `chmod(0600)` (and `std::fs::copy` +
    // `chmod` for the CA) exposed every file twice: freshly created with a
    // default-umask mode (0644 under umask 022) before the chmod, and
    // truncate-then-stream, so a concurrent reader could observe torn
    // content. The fix installs every private file atomically via a temp
    // created 0600 in the same directory + rename (the merged
    // `vb-egress-io/src/certs.rs` pattern, ported in-crate).

    fn atomic_scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "vb-workerd-atomic-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::SystemTime::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn no_temp_leftovers(dir: &Path) {
        for entry in std::fs::read_dir(dir).expect("read dir") {
            let name = entry.expect("dir entry").file_name().to_string_lossy().into_owned();
            assert!(!name.contains(".tmp"), "temp file left behind: {name}");
        }
    }

    #[cfg(unix)]
    fn file_mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).expect("metadata").permissions().mode() & 0o777
    }

    /// H-06 (a): `write_private` output is 0600 at rest, stays 0600 across
    /// overwrite, and the install leaves no `.tmp*` sibling behind.
    #[test]
    fn write_private_is_0600_with_no_temp_litter() {
        let dir = atomic_scratch("mode");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let path = dir.join("proxy.token");
        write_private(&path, b"first").expect("write");
        assert_eq!(std::fs::read(&path).unwrap(), b"first");
        #[cfg(unix)]
        assert_eq!(file_mode(&path), 0o600, "private file must be 0600");
        write_private(&path, b"second").expect("rewrite");
        assert_eq!(std::fs::read(&path).unwrap(), b"second");
        #[cfg(unix)]
        assert_eq!(file_mode(&path), 0o600, "overwritten private file must stay 0600");
        no_temp_leftovers(&dir);
    }

    /// R2-H08 regression (Windows-only; compiles on every platform):
    /// `atomic_write` must close the temp handle BEFORE the rename.
    /// Windows refuses to rename a file that still has an open handle
    /// (ERROR_SHARING_VIOLATION), so the pre-fix ordering made every
    /// `atomic_write` fail on win32 and leave the temp unremovable.
    #[cfg(windows)]
    #[test]
    fn atomic_write_closes_temp_handle_before_rename() {
        let dir = atomic_scratch("h08-rename");
        let path = dir.join("secret.json");
        atomic_write(&path, b"{\"a\":1}\n", 0o600).expect(
            "atomic write must succeed (temp handle must be closed before rename)",
        );
        assert_eq!(
            std::fs::read(&path).expect("target readable").as_slice(),
            b"{\"a\":1}\n",
            "target must contain the full payload"
        );
        no_temp_leftovers(&dir);
    }

    /// H-06 (a), the WINDOW claim: under a default umask (0o022), the
    /// pre-fix path created each fresh private file 0644 (0666 & ~umask)
    /// and only chmod'd it 0600 AFTER the payload was fully written — a
    /// poller could observe a secret file with group/other-read bits for
    /// the whole streaming duration. The atomic install creates the temp
    /// 0600 from the first open, so the target path either does not exist
    /// or is 0600. The test executes in a spawned child (`sh -c 'umask 022
    /// && exec …'`) so the forced umask cannot race the other tests in
    /// this process; a spy thread tight-polls the target's mode while the
    /// write streams 32 MiB. Pre-fix the spy observes 0644; post-fix it
    /// never can (structurally — not probabilistically).
    #[cfg(unix)]
    #[test]
    fn write_private_mode_window_never_exposes_umask_mode() {
        const CHILD_FLAG: &str = "VB_WORKERD_MODE_WINDOW_CHILD";
        if std::env::var_os(CHILD_FLAG).is_some() {
            // Child half: forced umask 022, one large fresh write.
            let dir = atomic_scratch("window-child");
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
            }
            let path = dir.join("token");
            let payload = vec![0x41u8; 32 * 1024 * 1024];
            let done = Arc::new(AtomicBool::new(false));
            let spy_done = Arc::clone(&done);
            let spy_path = path.clone();
            let saw_wrong_mode = Arc::new(AtomicBool::new(false));
            let spy_flag = Arc::clone(&saw_wrong_mode);
            let saw_any = Arc::new(AtomicBool::new(false));
            let spy_saw = Arc::clone(&saw_any);
            let armed = Arc::new(AtomicBool::new(false));
            let spy_armed = Arc::clone(&armed);
            let spy = std::thread::spawn(move || {
                // Probe before checking `done` so the loop always observes
                // once after the write completes — the installed file is then
                // guaranteed present. Probing only while `!done` left the
                // spy's only real window (the instant between the atomic
                // temp+rename and `done` flipping) racy: on a loaded hosted
                // runner the spy could exit without a single successful
                // sighting, tripping the vacuous-test guard below.
                loop {
                    if let Ok(md) = std::fs::metadata(&spy_path) {
                        spy_saw.store(true, Ordering::SeqCst);
                        use std::os::unix::fs::PermissionsExt;
                        let mode = md.permissions().mode() & 0o777;
                        if mode != 0o600 {
                            spy_flag.store(true, Ordering::SeqCst);
                        }
                    }
                    // Armed after the FIRST probe (any outcome): the writer
                    // below does not start until the spy has actually polled,
                    // so even a starved runner cannot finish the whole write
                    // before the spy's first sighting (this guard tripped on a
                    // loaded hosted runner: the spy never ran at all).
                    spy_armed.store(true, Ordering::SeqCst);
                    // Break only once the spy has BOTH seen the target and the
                    // writer reports done. `done` flips only AFTER the rename,
                    // so once it is true the target exists and the next probe
                    // must succeed — no hang. Breaking on `done` alone was the
                    // remaining race (observed on a loaded macos runner): a
                    // pre-rename probe fails, `done` flips before the spy's
                    // check, and the spy exits with zero successful sightings.
                    // Requiring `saw_any` makes the overlap structurally
                    // guaranteed, not probabilistic.
                    if spy_done.load(Ordering::SeqCst) && spy_saw.load(Ordering::SeqCst) {
                        break;
                    }
                }
            });
            // Deterministic overlap: the spy must poll the target for the
            // whole write duration, so the writer waits for its first probe.
            while !armed.load(Ordering::SeqCst) {
                std::thread::yield_now();
            }
            write_private(&path, &payload).expect("write");
            done.store(true, Ordering::SeqCst);
            spy.join().expect("spy");
            assert!(saw_any.load(Ordering::SeqCst), "spy never saw the target — vacuous test");
            assert!(
                !saw_wrong_mode.load(Ordering::SeqCst),
                "observed the private file with a umask-derived (non-0600) mode"
            );
            assert_eq!(file_mode(&path), 0o600);
            no_temp_leftovers(&dir);
        } else {
            // Parent half: re-exec the test under `umask 022` so the mode
            // window is deterministic regardless of the ambient umask.
            let exe = std::env::current_exe().expect("test binary");
            let status = std::process::Command::new("sh")
                .arg("-c")
                .arg("umask 022 && exec \"$0\" --exact assembly::tests::write_private_mode_window_never_exposes_umask_mode --nocapture")
                .arg(&exe)
                .env(CHILD_FLAG, "1")
                .status()
                .expect("spawn mode-window child");
            assert!(status.success(), "mode-window child failed: {status:?}");
        }
    }

    /// H-06 (b): concurrent `write_private` calls to one target must never
    /// present a torn/partial file to a reader — every snapshot is exactly
    /// one writer's full payload. Pre-fix `std::fs::write` truncates the
    /// target first and streams the payload in, so a reader observes
    /// empty/partial files; the atomic temp+rename install wins.
    #[test]
    fn concurrent_write_private_never_presents_torn_content() {
        const SIZE: usize = 1024 * 1024;
        const N: usize = 150;
        let dir = atomic_scratch("torn-write");
        let path = dir.join("token");
        let payloads: Arc<Vec<Vec<u8>>> = Arc::new(vec![
            vec![0x41u8; SIZE], // writer 0
            vec![0x42u8; SIZE], // writer 1
            vec![0x43u8; SIZE], // writer 2
        ]);
        let done = Arc::new(AtomicBool::new(false));
        let reader_done = Arc::clone(&done);
        let reader_payloads = Arc::clone(&payloads);
        let reader_path = path.clone();
        let reader = std::thread::spawn(move || {
            while !reader_done.load(Ordering::SeqCst) {
                // Target briefly absent (Windows remove+rename) — the
                // reader skips; never a partial state.
                if let Ok(bytes) = std::fs::read(&reader_path) {
                    let hits = reader_payloads
                        .iter()
                        .filter(|p| p.as_slice() == bytes.as_slice())
                        .count();
                    assert_eq!(
                        hits,
                        1,
                        "torn snapshot: {} bytes that are not exactly one writer's full payload",
                        bytes.len()
                    );
                }
            }
        });
        let mut writers = Vec::new();
        for i in 0..3 {
            let w_path = path.clone();
            let w_payloads = Arc::clone(&payloads);
            writers.push(std::thread::spawn(move || {
                for _ in 0..N {
                    write_private(&w_path, &w_payloads[i]).unwrap();
                }
            }));
        }
        for w in writers {
            w.join().expect("writer");
        }
        done.store(true, Ordering::SeqCst);
        reader.join().expect("reader");
        // Final on-disk state: one complete payload, still 0600.
        let bytes = std::fs::read(&path).unwrap();
        assert!(
            payloads.contains(&bytes),
            "final content torn ({} bytes)",
            bytes.len()
        );
        #[cfg(unix)]
        assert_eq!(file_mode(&path), 0o600);
        no_temp_leftovers(&dir);
    }

    /// H-06 (c): the `mitm-ca.pem` install produces a 0600 destination
    /// with the complete source content and never modifies the source.
    #[test]
    fn copy_private_installs_0600_complete_content() {
        let dir = atomic_scratch("copy-complete");
        let src = dir.join("ca.pem");
        let body =
            b"-----BEGIN CERTIFICATE-----\nfake-ca-payload\n-----END CERTIFICATE-----\n".to_vec();
        std::fs::write(&src, &body).unwrap();
        let dest = dir.join("mitm-ca.pem");
        copy_private(&src, &dest).expect("copy");
        assert_eq!(std::fs::read(&dest).unwrap(), body, "dest content differs from source");
        #[cfg(unix)]
        assert_eq!(file_mode(&dest), 0o600, "copied CA must be 0600");
        assert_eq!(std::fs::read(&src).unwrap(), body, "source was modified");
        // Overwrite with different source content keeps 0600 + complete.
        let body2 =
            b"-----BEGIN CERTIFICATE-----\nsecond-ca-payload\n-----END CERTIFICATE-----\n".to_vec();
        std::fs::write(&src, &body2).unwrap();
        copy_private(&src, &dest).expect("recopy");
        assert_eq!(std::fs::read(&dest).unwrap(), body2, "dest not updated");
        #[cfg(unix)]
        assert_eq!(file_mode(&dest), 0o600);
        no_temp_leftovers(&dir);
    }

    /// H-06 (c), torn-copy half: while writers copy distinct sources onto
    /// one destination, a reader must never observe a torn destination.
    /// Pre-fix `std::fs::copy` truncates the destination and streams the
    /// source in — empty/partial destinations are observable.
    #[test]
    fn concurrent_copy_private_never_presents_torn_content() {
        const SIZE: usize = 1024 * 1024;
        const N: usize = 150;
        let dir = atomic_scratch("torn-copy");
        let dest = dir.join("mitm-ca.pem");
        let sources: Vec<PathBuf> = (0..3)
            .map(|i| {
                let p = dir.join(format!("ca-src-{i}.pem"));
                std::fs::write(&p, vec![0x44u8 + i as u8; SIZE]).unwrap();
                p
            })
            .collect();
        let payloads: Arc<Vec<Vec<u8>>> =
            Arc::new(sources.iter().map(|p| std::fs::read(p).unwrap()).collect());
        let done = Arc::new(AtomicBool::new(false));
        let reader_done = Arc::clone(&done);
        let reader_payloads = Arc::clone(&payloads);
        let reader_path = dest.clone();
        let reader = std::thread::spawn(move || {
            while !reader_done.load(Ordering::SeqCst) {
                if let Ok(bytes) = std::fs::read(&reader_path) {
                    let hits = reader_payloads
                        .iter()
                        .filter(|p| p.as_slice() == bytes.as_slice())
                        .count();
                    assert_eq!(
                        hits,
                        1,
                        "torn destination snapshot: {} bytes that are not exactly one source's full content",
                        bytes.len()
                    );
                }
            }
        });
        let mut writers = Vec::new();
        for src in &sources {
            let w_dest = dest.clone();
            let w_src = src.clone();
            writers.push(std::thread::spawn(move || {
                for _ in 0..N {
                    copy_private(&w_src, &w_dest).unwrap();
                }
            }));
        }
        for w in writers {
            w.join().expect("writer");
        }
        done.store(true, Ordering::SeqCst);
        reader.join().expect("reader");
        let bytes = std::fs::read(&dest).unwrap();
        assert!(
            payloads.contains(&bytes),
            "final destination torn ({} bytes)",
            bytes.len()
        );
        #[cfg(unix)]
        assert_eq!(file_mode(&dest), 0o600);
        // The sources are only ever read by the copy, never modified.
        for (i, p) in sources.iter().enumerate() {
            assert_eq!(std::fs::read(p).unwrap(), payloads[i], "source {i} was modified");
        }
        no_temp_leftovers(&dir);
    }
}
