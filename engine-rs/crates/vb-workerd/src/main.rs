//! `vb-workerd` — the native per-VM detached worker (the
//! `sandbox/src/core/worker-main.ts` equivalent). Blueprint:
//! `docs/rewrite/worker-entry-design.md`; section numbers below mirror both
//! that document and the oracle's numbered steps.
//!
//! Process model: one process per VM, spawned detached by the client with
//! stdio wired to `<vmDir>/worker.log`. Order: §0 argv → §1 lock → §2/§3
//! refusal gates + plan → §3 assembly (QEMU spawned inside `start()` via
//! the launcher) → §4 RPC surface → §5 auto-start + lifecycle → exit
//! (stopped → 0, failed → 1, both after the 250 ms response-flush grace).

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[cfg(unix)]
use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::mpsc;
use vb_arbitrate::{run_arbitration, ArbitrationInput};
use vb_config::defaults::resolve_stop_grace_ms;
use vb_egress::config::egress_config_from_json;
use vb_egress_io::ProxyServer;
use vb_forwards::config::validate_forward;
use vb_forwards::ForwardCandidate;
use vb_model::domain::FailureKind;
use vb_model::dto::last_exit::LastExit;
use vb_model::json::Value;
use vb_paths::{EnvContext, Exists, GuestArch, Paths, PathsOptions};
use vb_qemu::profile::{machine_for_resolved, Accel, Arch};
use vb_qemu::{GuestProfile, ProcessEnv, QemuOptions, Transport};
use vb_qemu_img::QemuImg;
use vb_registry::meta::GuestArch as MetaArch;
use vb_registry::Registry;
use vb_registry_fs::FsRegistryStore;
use vb_rpc::ServerConfig;
#[cfg(unix)]
use vb_rpc_io::ControlServer;
use vb_rpc_io::{ControlServerOptions, MethodRegistry};
use vb_workerd::args::{parse_worker_argv, WorkerArgs};
use vb_workerd::assembly::{
    now_iso, BalloonPlan, ChildLauncher, LaunchFacts, VmAssembly, WorkerPlan, DEFAULT_BALLOON_FLOOR_MB,
};
#[cfg(target_os = "linux")]
use vb_workerd::balloon::{balloon_controller, HostPressure, ProcMemInfo};
#[cfg(target_os = "macos")]
use vb_workerd::balloon::{balloon_controller, HostPressure, VmStatPressure};
#[cfg(windows)]
use vb_workerd::balloon::{balloon_controller, HostPressure, CimMemoryPressure};
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
use vb_workerd::balloon::{balloon_controller, HostPressure, NoHostPressure};
use vb_workerd::child::ProcChild;
use vb_workerd::gates::{
    base_gate, load_host_config, load_meta, record_config_error, write_boot_generation,
};
use vb_workerd::lifecycle::{race_start_with_stop, StartRace, StopSignal};
use vb_workerd::lock::{acquire_lock, LockedWorker};
use vb_workerd::nonce::new_nonce;
use vb_workerd::rpc::{EgressSummary, WorkerCmd, WorkerCore, WorkerPhase};

/// Oracle `DEFAULT_BOOT_TIMEOUT_MS` (`vm-instance.ts:48`).
const BOOT_TIMEOUT: Duration = Duration::from_secs(240);
/// Oracle `beginExit` flush grace before `process.exit`.
const EXIT_FLUSH: Duration = Duration::from_millis(250);

fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let args = match parse_worker_argv(&argv) {
        Ok(a) => a,
        Err(msg) => {
            eprintln!("{msg}");
            std::process::exit(1);
        }
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    runtime.block_on(run(args));
}

fn log_line(msg: &str) {
    println!("[{ts}] worker: {msg}", ts = now_iso());
    let _ = std::io::stdout().flush();
}

async fn run(args: WorkerArgs) -> ! {
    let vm_dir = PathBuf::from(&args.state_dir).join("vms").join(&args.vm_id);
    let runtime_dir = PathBuf::from(&args.runtime_dir);
    let nonce = match new_nonce() {
        Ok(n) => n,
        Err(e) => {
            log_line(&format!("nonce: {e}"));
            std::process::exit(1);
        }
    };

    // ---- §1 per-VM lock (bind-before-publication) ----
    let lock = match acquire_lock(&runtime_dir, &nonce, vb_rpc::PROTOCOL_VERSION).await {
        Ok(l) => l,
        Err(e) => {
            log_line(&format!("lock: {e}"));
            std::process::exit(1);
        }
    };
    if args.client_protocol_version != vb_rpc::PROTOCOL_VERSION {
        log_line(&format!(
            "client protocol {} != worker protocol {} — serving only for the handshake refusal and 'stop'",
            args.client_protocol_version,
            vb_rpc::PROTOCOL_VERSION
        ));
    }

    // ---- §2/§3 refusal gates + resolved plan (config-error failures) ----
    let setup = match prepare(&args, &vm_dir, &runtime_dir, &nonce).await {
        Ok(s) => s,
        Err(msg) => {
            log_line(&format!("config error: {msg}"));
            let _ = record_config_error(&vm_dir, &msg, &now_iso());
            lock.release();
            std::process::exit(1);
        }
    };

    // ---- §3 assembly (QEMU spawns inside start() via the launcher) ----
    let launcher = build_launcher(setup.launcher);
    let mut assembly = VmAssembly::new(setup.plan, launcher);

    // ---- §4 RPC surface ----
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<WorkerCmd>();
    // First-wins stop latch, shared with `WorkerCore` (R2-M06/C-07):
    // created up-front so `vm.stop` can request it synchronously inside
    // the RPC handler — the old stop-over-command path depended on the
    // forwarder below running before the child-exit watch, which
    // misclassified an intentional stop as `Failed/qemu-exit` when QEMU
    // exited first.
    let stop = std::sync::Arc::new(StopSignal::default());
    let core = std::sync::Arc::new(WorkerCore::new(
        vm_dir.clone(),
        assembly.child_slot(),
        assembly.bridge_slot(),
        assembly.mux_ready_rx(),
        assembly.serial_fanout(),
        assembly.serial_input(),
        cmd_tx,
        std::sync::Arc::clone(&stop),
        setup.egress,
        assembly.condition_sink(),
        assembly.mux_streams(),
        assembly.proxy_slot(),
    ));
    // M7: non-fatal §2 gate outcomes surface as structured `gate`
    // conditions (`BASE_MISMATCH` / `ARBITRATION`), so `vb ls` shows them
    // even after the worker's log line is long gone.
    for (code, message) in &setup.gate_warnings {
        core.record_condition("gate", code, message);
    }
    let mut opts = ControlServerOptions::new(
        ServerConfig::new(
            vb_rpc::PROTOCOL_VERSION,
            env!("CARGO_PKG_VERSION"),
            i64::from(std::process::id()),
        )
        .with_auth_nonce(nonce.clone()),
        std::sync::Arc::clone(&core) as std::sync::Arc<dyn MethodRegistry>,
    );
    opts.stream_gate = Some(WorkerCore::stream_gate(&core));
    opts.on_stream = Some(WorkerCore::stream_handler(&core));
    // R2-H05 accept-time claim trail (the pump half of the attach token):
    // binds the gate's in-flight attach claim to the accepted stream id so
    // `stream_done`/`AttachGuard` can release only their own token.
    opts.accept_claim = Some(WorkerCore::stream_claim(&core));
    // H-22 consumer half (the vb-rpc-io side landed in P12): the teardown
    // trail rolls the single-attach slot back when the transport ends a
    // bridged stream — even if the attach bridge task never ran — so a
    // connection that dies between the gate passing and the bridge being
    // polled cannot wedge `vb attach` for the worker's lifetime.
    opts.stream_done = Some(WorkerCore::stream_done(&core));
    opts.on_request = Some(std::sync::Arc::new(|method: &str, op: Option<&str>| {
        log_line(&format!("rpc{} {method}", op.map_or_else(String::new, |o| format!(" op={o}"))));
    }));
    // The bound control address IS the lock (OWN-02): POSIX hands the
    // `worker.sock` listener to `ControlServer::spawn`; win32 hands the
    // bound FIRST pipe instance to `PipeServerThread::serve` — the accept
    // loop and every connection pump then run on the pipe thread's runtime
    // (`vb-rpc-io/src/pipe.rs`), serving byte-identical sessions.
    #[cfg(unix)]
    let LockedWorker { listener, pidfile_path, sock_path, .. } = lock;
    #[cfg(windows)]
    let LockedWorker { pipe, pidfile_path, sock_path, .. } = lock;
    // The handle MUST stay alive for the worker's whole lifetime: dropping
    // it signals the accept loop to shut down and closes `worker.sock`
    // (the socket file would linger with nobody listening → ECONNREFUSED).
    // `begin_exit` exits via `process::exit`, so it is never dropped early.
    #[cfg(unix)]
    let _control = match ControlServer::spawn(listener, opts) {
        Ok(handle) => handle,
        Err(e) => {
            log_line(&format!("control server: {e:?}"));
            let _ = std::fs::remove_file(&pidfile_path);
            let _ = std::fs::remove_file(&sock_path);
            std::process::exit(1);
        }
    };
    // win32: `serve` consumes the pipe thread (the bound instance stays on
    // that thread until the process exits — the pipe name vanishes with it,
    // there is no stale-file case to retract). A serve failure means the
    // thread is gone or was never bound; the pidfile is the only artifact.
    #[cfg(windows)]
    let _control = match pipe.serve(opts).await {
        Ok(handle) => handle,
        Err(e) => {
            log_line(&format!("control server: {e:?}"));
            let _ = std::fs::remove_file(&pidfile_path);
            std::process::exit(1);
        }
    };

    // ---- §5 boot + lifecycle ----
    log_line(&format!(
        "worker up (pid {}, protocol {}, nonce {}…{})",
        std::process::id(),
        vb_rpc::PROTOCOL_VERSION,
        &nonce[..8],
        args.op.as_ref().map_or_else(String::new, |o| format!(", op={o}"))
    ));
    tokio::spawn(stats_task(assembly.mux_streams(), assembly.proxy_slot()));

    // Stop requests (`vm.stop` and SIGTERM/SIGINT) fold into one signal so
    // the boot wait and the running wait share a seam; the assembly's `&mut`
    // is only touched once the start future is gone (the oracle serializes
    // start/stop through its internal promises too).
    {
        let stop = std::sync::Arc::clone(&stop);
        // M-07: the signal path needs the `vm.stop` RPC handler's
        // mark-before-request ordering — without `mark_stopping()` a fast
        // `vm.get`/`vb ls` reports `running` for the entire graceful stop
        // (the phase only flips to Stopping once `graceful_stop` runs,
        // after the stop ladder starts). unix-only: win32 has no signal
        // path (`vm.stop` over the control pipe is the stop path, and its
        // handler already marks).
        #[cfg(unix)]
        let core = std::sync::Arc::clone(&core);
        tokio::spawn(async move {
            // POSIX: SIGTERM/SIGINT fold into the same stop seam as `vm.stop`.
            #[cfg(unix)]
            {
                let mut sigterm = signal(SignalKind::terminate()).expect("SIGTERM handler");
                let mut sigint = signal(SignalKind::interrupt()).expect("SIGINT handler");
                loop {
                    tokio::select! {
                        cmd = cmd_rx.recv() => if cmd.is_some() { stop.request(); return; },
                        _ = sigterm.recv() => { log_line("SIGTERM: graceful stop"); core.mark_stopping(); stop.request(); return; }
                        _ = sigint.recv() => { log_line("SIGINT: graceful stop"); core.mark_stopping(); stop.request(); return; }
                    }
                }
            }
            // win32: std delivers no SIGTERM/SIGINT to a detached worker
            // (the oracle's process signal handlers never fire there
            // either); `vm.stop` over the control pipe is the stop path.
            #[cfg(not(unix))]
            {
                if cmd_rx.recv().await.is_some() {
                    stop.request();
                }
            }
        });
    }

    core.set_phase(WorkerPhase::Starting);
    let start_res = race_start_with_stop(assembly.start(), &stop).await;
    let code: i32 = match start_res {
        StartRace::Finished(Ok(())) => {
            core.set_phase(WorkerPhase::Running);
            let milestones = *assembly.milestones();
            core.set_milestones(milestones);
            for (name, ms) in [
                ("spawn", milestones.spawn),
                ("qmp", milestones.qmp),
                ("muxHello", milestones.mux_hello),
                ("login", milestones.login),
            ] {
                if let Some(at) = ms {
                    log_line(&format!("milestone {name} at {at}"));
                }
            }
            log_line("vm running");
            // Option B (design §Option B "Controller task"): start the
            // host-pressure balloon controller now that QMP is up. Spawned
            // like stats_task — detached, never awaited by the stop paths,
            // dies with the worker (process::exit). `enabled: false` → the
            // task does not start; the device-line properties stay on
            // unconditionally (stats are diagnostic).
            let balloon = assembly.balloon();
            if balloon.config.enabled {
                match assembly.qmp_io() {
                    Some(qmp) => {
                        log_line(&format!(
                            "balloon: controller start (poll {}ms, floor {}MiB, mem {}MiB)",
                            balloon.config.poll_ms, balloon.floor_mb, balloon.mem_mb
                        ));
                        tokio::spawn(balloon_controller(
                            qmp,
                            balloon.config,
                            balloon.mem_mb,
                            balloon.floor_mb,
                            Arc::new(balloon_default_pressure()),
                            log_line,
                        ));
                    }
                    None => log_line("balloon: QMP not connected — controller not started"),
                }
            }
            // C-07: watch the child's death while running. An unrequested
            // QEMU exit (crash, OOM kill — or the guest's `poweroff`) must
            // fail the worker: classify + record `qemu-exit`, tear the
            // assembly down, exit 1 — instead of lingering as a zombie
            // holding worker.sock, forward sockets, proxy, share and
            // pidfile. The oracle's exit handler checks
            // `stopInProgress`/`killRequested` first, so a stop that wins
            // (or ties) the race keeps the graceful path below.
            let runtime_exit = if stop.requested() {
                None
            } else {
                let child_watch = assembly.wait_child_exit();
                tokio::pin!(child_watch);
                tokio::select! {
                    _ = stop.wait() => None,
                    exit = &mut child_watch => Some(exit),
                }
            };
            match runtime_exit {
                Some(exit) if !stop.requested() => {
                    let failure = assembly.fail_runtime(exit).await;
                    core.record_condition("runtime", "QEMU_EXIT", &failure.message);
                    core.set_phase(WorkerPhase::Failed);
                    log_line(&format!("vm failed ({}) — worker exiting", failure.message));
                    1
                }
                _ => graceful_stop(&mut assembly, &core).await,
            }
        }
        StartRace::Finished(Err(failure)) => {
            // The assembly already recorded the honest last-exit; surface
            // the failure as a structured `boot` condition too (M7), so
            // `vb ls` shows it even if the last-exit file was lost.
            let code = match failure.record {
                LastExit::Failed {
                    failure: kind, ..
                } => match kind {
                    FailureKind::BootTimeout => "BOOT_TIMEOUT",
                    FailureKind::QemuExit => "QEMU_EXIT",
                    FailureKind::ConfigError => "CONFIG_ERROR",
                },
                LastExit::Stopped { .. } => "BOOT_STOPPED",
            };
            core.record_condition("boot", code, &failure.message);
            core.set_phase(WorkerPhase::Failed);
            log_line(&format!("vm failed ({}) — worker exiting", failure.message));
            1
        }
        StartRace::StopRequested => {
            // W4-4: the stop request broke the boot wait immediately; run
            // the same §5 stop ladder over the partially-started assembly
            // (was_running=false → UserStop last-exit) and exit 0 — no
            // deferred `vm.stop`, no spurious stop-uncertainty.
            log_line("vm stopped during boot");
            graceful_stop(&mut assembly, &core).await
        }
    };
    begin_exit(&pidfile_path, &sock_path, code).await
}

/// `vm.stop` / signal path: run the §5 stop ladder, then exit 0 (the
/// oracle's `beginExit(0)` after `instance.stop()`).
async fn graceful_stop(assembly: &mut VmAssembly, core: &WorkerCore) -> i32 {
    core.set_phase(WorkerPhase::Stopping);
    let reason = assembly.stop().await;
    core.set_phase(WorkerPhase::Stopped);
    log_line(&format!("vm stopped ({}) — worker exiting", reason.as_str()));
    0
}

/// Oracle `beginExit`: first-wins, 250 ms flush so in-flight RPC responses
/// leave before the socket goes away, then the §1 exit cleanup (unlink
/// pidfile + `worker.sock`, idempotent).
async fn begin_exit(pidfile_path: &Path, sock_path: &Path, code: i32) -> ! {
    tokio::time::sleep(EXIT_FLUSH).await;
    let _ = std::fs::remove_file(pidfile_path);
    // POSIX: unlink the socket file. win32 has no file to unlink — the pipe
    // name vanishes when the process exits and the instance handle closes
    // (the same "no stale artifact" property as the lock's win32 branch).
    #[cfg(unix)]
    let _ = std::fs::remove_file(sock_path);
    #[cfg(not(unix))]
    let _ = sock_path;
    let _ = std::io::stdout().flush();
    std::process::exit(code);
}

/// 30 s self-stats line (oracle `selfStats`, M7/F-03): RSS/fd from `/proc`
/// on Linux, plus the live worker-opened mux-stream count
/// (`muxStreams` — a floor: guest-initiated streams are not countable from
/// this layer) and proxy connections (`proxyConns`, 0 while no proxy runs).
async fn stats_task(
    mux_streams: Arc<AtomicUsize>,
    proxy_slot: Arc<Mutex<Option<Arc<ProxyServer>>>>,
) {
    loop {
        tokio::time::sleep(Duration::from_secs(30)).await;
        let (rss, fds) = self_stats();
        let streams = mux_streams.load(Ordering::SeqCst);
        let conns = proxy_slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map_or(0, |p| p.active_connections());
        log_line(&format!(
            "stats rss={}MiB fds={} muxStreams={streams} proxyConns={conns}",
            rss.map_or_else(|| "n/a".to_string(), |v| v.to_string()),
            fds.map_or_else(|| "n/a".to_string(), |v| v.to_string()),
        ));
    }
}

#[cfg(target_os = "linux")]
fn self_stats() -> (Option<u64>, Option<u64>) {
    let rss_mb = std::fs::read_to_string("/proc/self/statm")
        .ok()
        .and_then(|s| s.split_whitespace().nth(1).and_then(|p| p.parse::<u64>().ok()))
        .map(|pages| pages * 4 / 1024);
    let fds = std::fs::read_dir("/proc/self/fd").map(|d| d.count() as u64).ok();
    (rss_mb, fds)
}

#[cfg(not(target_os = "linux"))]
fn self_stats() -> (Option<u64>, Option<u64>) {
    (None, None)
}

/// The controller task's default host-pressure source (C-17): `/proc/meminfo`
/// on Linux, `vm_stat` + `sysctl hw.memsize` on macOS, WMI
/// `Win32_OperatingSystem` via PowerShell on win32 — the Option B policy is
/// identical on every OS, only the pressure input differs. An unreadable
/// source yields `None` per cycle and the controller holds (the design's
/// fail-closed signal).
#[cfg(target_os = "linux")]
fn balloon_default_pressure() -> impl HostPressure + Send + Sync + 'static {
    ProcMemInfo
}

#[cfg(target_os = "macos")]
fn balloon_default_pressure() -> impl HostPressure + Send + Sync + 'static {
    VmStatPressure
}

#[cfg(windows)]
fn balloon_default_pressure() -> impl HostPressure + Send + Sync + 'static {
    CimMemoryPressure
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn balloon_default_pressure() -> impl HostPressure + Send + Sync + 'static {
    NoHostPressure
}

// ---- §2/§3 gates + plan ------------------------------------------------------

/// Everything the child launcher needs beyond the [`LaunchFacts`] the
/// assembly produces inside `start()`.
struct LauncherSetup {
    binary: PathBuf,
    firmware_dir: String,
    profile: GuestProfile,
    machine: vb_qemu::profile::Machine,
    accels: Vec<Accel>,
    memory_mb: u32,
    smp: u32,
    base_image: String,
    seed_image: Option<String>,
    /// PTY chardev transport (oracle `allocPtyTransport`, `qemu.ts:112`): the
    /// oracle allocates it on EVERY start and `buildArgs` emits it whenever it
    /// exists, so the native worker must too — the guest image enables
    /// `pty-daemon.service`, which opens `/dev/virtio-ports/pty` and exits(1)
    /// (then restart-loops) when the port is absent, leaving every native boot
    /// `degraded`. QEMU binds it `server=on,wait=off` (never a boot blocker)
    /// and the oracle dials it after spawn (`vm-manager.ts:65` →
    /// `PtyChannel.connect`); the worker mirrors that with
    /// [`spawn_pty_keepalive`], which is why the transport lives here next to
    /// the argv builder rather than in `WorkerPlan`/`LaunchFacts` (no dial
    /// backend needs it). unix: `<runtimeDir>/pty.sock` (oracle `tmpDir` ==
    /// the per-VM runtime dir); win32: the loopback port allocated in
    /// `prepare()`.
    pty: Transport,
    /// win32: loopback TCP ports of the qmp/serial/mux chardevs, allocated
    /// in `prepare()` (TS `allocQmpTransport`/`allocSerialTransport`/
    /// `allocMuxTransport`; QEMU binds `server,nowait` and the worker
    /// dials). The same ports flow into `WorkerPlan` for the dial backends.
    #[cfg(not(unix))]
    qmp_port: u16,
    #[cfg(not(unix))]
    mux_port: u16,
    #[cfg(not(unix))]
    serial_port: u16,
}

struct Prepared {
    plan: WorkerPlan,
    launcher: LauncherSetup,
    egress: EgressSummary,
    /// §2 gate warnings surfaced as structured `gate` conditions (M7):
    /// `(code, message)` pairs — `BASE_MISMATCH` (base-hash gate) and
    /// `ARBITRATION` (host arbitration warnings).
    gate_warnings: Vec<(String, String)>,
}

struct RealFs;
static REAL_FS: RealFs = RealFs;
impl Exists for RealFs {
    fn exists(&self, path: &Path) -> bool {
        path.exists()
    }
}

fn env_context() -> EnvContext {
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(if cfg!(windows) { "C:\\" } else { "/" }));
    EnvContext {
        platform: if cfg!(target_os = "windows") {
            vb_paths::Platform::Windows
        } else if cfg!(target_os = "macos") {
            vb_paths::Platform::Macos
        } else {
            vb_paths::Platform::Linux
        },
        home_dir: home.clone(),
        uid: current_uid(&home),
        tmp_dir: resolve_tmp_dir(),
        local_app_data: std::env::var_os("LOCALAPPDATA").map(PathBuf::from),
        xdg_data_home: std::env::var_os("XDG_DATA_HOME").map(PathBuf::from),
        xdg_runtime_dir: std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from),
    }
}

/// Resolve [`EnvContext`]'s `tmp_dir` — the `os.tmpdir()` fact (M-15).
///
/// Order: `TMPDIR` (POSIX convention, honored on every platform) →
/// Windows-only `TEMP` → `TMP` → the first candidate that actually exists
/// among `%SYSTEMROOT%\Temp`, `%WINDIR%\Temp`, `C:\Temp`. Node's
/// `os.tmpdir()` returns `%SystemRoot%\temp` unconditionally, which often
/// does not exist — the existence scan is the M-15 fix (mirrors
/// `vb-bin`'s `resolve_tmp_dir`; the two copies must stay in sync).
/// POSIX: `/tmp` (always present; `TEMP`/`TMP` are not POSIX conventions
/// and stay ignored).
fn resolve_tmp_dir() -> PathBuf {
    resolve_tmp_dir_with(
        cfg!(windows),
        |key| std::env::var(key).ok(),
        |path| path.exists(),
    )
}

/// [`resolve_tmp_dir`] with the env reader, the existence probe and the
/// platform injected — the test seam (the M-15 regression tests drive
/// every branch, Windows included, from any host).
fn resolve_tmp_dir_with(
    windows: bool,
    mut get: impl FnMut(&str) -> Option<String>,
    mut exists: impl FnMut(&Path) -> bool,
) -> PathBuf {
    let configured = |v: Option<String>| v.filter(|v| !v.is_empty()).map(PathBuf::from);
    if let Some(dir) = configured(get("TMPDIR")) {
        return dir;
    }
    if !windows {
        return PathBuf::from("/tmp");
    }
    if let Some(dir) = configured(get("TEMP")) {
        return dir;
    }
    if let Some(dir) = configured(get("TMP")) {
        return dir;
    }
    // No temp variable configured: prefer a candidate that actually exists
    // (Node returns `%SystemRoot%\temp` whether or not it exists).
    let mut candidates: Vec<PathBuf> = Vec::new();
    for root in ["SYSTEMROOT", "WINDIR"] {
        if let Some(root_dir) = configured(get(root)) {
            candidates.push(root_dir.join("Temp"));
        }
    }
    candidates.push(PathBuf::from("C:\\Temp"));
    candidates
        .into_iter()
        .find(|candidate| exists(candidate))
        .unwrap_or_else(|| PathBuf::from("C:\\Temp"))
}

/// Without libc there is no `getuid()`: the home-dir owner is the same user
/// for every realistic layout (mirrors the `vb-registry-fs` adapter).
fn current_uid(home: &Path) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(home).ok().map(|m| m.uid())
    }
    #[cfg(not(unix))]
    {
        let _ = home;
        None
    }
}

/// Hardware accelerator detection (oracle `QemuProcess.checkAccel` +
/// `checkWhpx`): Linux probes `/dev/kvm` read+write; macOS assumes HVF;
/// Windows probes the staged QEMU binary itself (C-18 — oracle parity
/// [`whpx_probe`]: `-accel whpx` + `-incoming defer`, parked at timeout =
/// available). WHPX is x86-64-only (oracle rule), so aarch64 guests keep the
/// TCG fallback; exotic-OS fallback is `None` (TCG).
fn detect_hw_accel(qemu_arch: Arch, qemu_binary: &Path, firmware_dir: &Path) -> Option<Accel> {
    #[cfg(target_os = "linux")]
    {
        let _ = (qemu_arch, qemu_binary, firmware_dir);
        std::fs::File::options()
            .read(true)
            .write(true)
            .open("/dev/kvm")
            .ok()
            .map(|_| Accel::Kvm)
    }
    #[cfg(target_os = "macos")]
    {
        let _ = (qemu_arch, qemu_binary, firmware_dir);
        Some(Accel::Hvf)
    }
    #[cfg(windows)]
    {
        // Oracle rule (qemu.ts checkAccel, win32 branch): WHPX is x86_64-only.
        if !matches!(qemu_arch, Arch::X86_64) {
            return None;
        }
        whpx_probe(qemu_binary, firmware_dir)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = (qemu_arch, qemu_binary, firmware_dir);
        None
    }
}

/// Oracle parity `QemuProcess.checkWhpx` (`sandbox/src/core/qemu.ts`, C-18):
/// probe WHPX availability by briefly starting the staged QEMU with
/// `-accel whpx` and `-incoming defer`. Do NOT probe with `-machine none`:
/// the x86 target aborts on the X86_MACHINE cast (fail-fast, ~320-390 ms)
/// without ever initializing the accelerator, so "still alive at N ms" there
/// just measures process startup. A real machine held in prelaunch
/// initializes the accelerator during machine creation: working WHPX parks
/// QEMU indefinitely (only the timeout ends it — that IS the availability
/// signal), while an unavailable accelerator exits non-zero in ~150 ms. The
/// oracle's 1500 ms budget applies; stdio is nulled (the oracle's
/// `windowsHide` equivalent — a detached worker has no console anyway).
/// Spawn failure or fast exit → `None`: the TCG fallback candidate list takes
/// over (oracle hint: "enable Windows Hypervisor Platform (Windows Features)
/// or use -accel tcg").
#[cfg(windows)]
fn whpx_probe(qemu_binary: &Path, firmware_dir: &Path) -> Option<Accel> {
    const PROBE_TIMEOUT: Duration = Duration::from_millis(1500);
    const POLL_STEP: Duration = Duration::from_millis(25);
    let fw_dir = firmware_dir.display().to_string();
    let mut cmd = std::process::Command::new(qemu_binary);
    cmd.args([
        "-accel",
        "whpx",
        "-machine",
        "pc",
        "-m",
        "512",
        "-display",
        "none",
        "-nodefaults",
        "-L",
        fw_dir.as_str(),
        "-incoming",
        "defer",
    ])
    .stdout(std::process::Stdio::null())
    .stderr(std::process::Stdio::null());
    // Console-subsystem child of the console-less worker: suppress the
    // console window (std-only windowsHide twin; see CREATE_NO_WINDOW docs).
    use std::os::windows::process::CommandExt as _;
    cmd.creation_flags(vb_workerd::CREATE_NO_WINDOW);
    let mut child = cmd.spawn().ok()?;
    // Bounded wait (std-only: the oracle's spawnSync blocks equivalently; no
    // tokio `process` feature needed for a once-per-startup probe).
    let deadline = std::time::Instant::now() + PROBE_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    // Still parked: WHPX initialized. Reap and report.
                    let _ = child.kill();
                    let _ = child.wait();
                    return Some(Accel::Whpx);
                }
                std::thread::sleep(POLL_STEP);
            }
            // Exited before the timeout: the accelerator refused the VM.
            Ok(Some(_)) => return None,
            // `try_wait` itself failed (waitpid error): the child's status
            // is unknown. R2-H09: kill + reap before giving up, so no exit
            // path leaks the probe process (the TCG fallback then takes
            // over, exactly as for a fast exit).
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

fn spec_i64(spec: &Value, key: &str) -> i64 {
    spec.get(key).and_then(Value::as_f64).map(|v| v as i64).unwrap_or(0)
}

/// `spec.portForwards[].protocol` decoding (M3): missing/null → `None`
/// (TCP by validation default); only the exact string `"tcp"` maps to TCP;
/// every other value maps to UDP so `validate_forward` rejects it with the
/// oracle's message — no silent coercion of e.g. `"sctp"` to TCP anymore.
fn forward_protocol(value: Option<&Value>) -> Option<vb_forwards::Protocol> {
    match value {
        None | Some(Value::Null) => None,
        Some(Value::Str(protocol)) if protocol == "tcp" => Some(vb_forwards::Protocol::Tcp),
        _ => Some(vb_forwards::Protocol::Udp),
    }
}

/// Tilde expansion for `egress.guestCaFile` (oracle `expandHome`, H-11
/// fix): only bare `~`, `~/…` and `~\…` expand. The oracle's
/// `startsWith("~")` + `join(homedir, p.slice(1))` mis-expands `~foo` to
/// `<home>foo`, and on Windows `~\certs\ca.pem` joins the rooted
/// `\certs\ca.pem` onto the home dir, replacing `C:\Users\alice` with
/// `C:\certs\ca.pem`. Trimming the leading separators after the `~/` /
/// `~\` match keeps the remainder relative on every platform.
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

async fn prepare(
    args: &WorkerArgs,
    vm_dir: &Path,
    runtime_dir: &Path,
    nonce: &str,
) -> Result<Prepared, String> {
    let meta = load_meta(vm_dir, &args.vm_id).map_err(|e| e.to_string())?;
    let host_cfg = load_host_config(Path::new(&args.host_config_path)).map_err(|e| e.to_string())?;
    // Option B `balloon` block (design §Option B "Config"): resolved from the
    // app config (sandbox.config.json), fail-closed (absent → defaults,
    // unknown keys / bad types / invalid ranges error here and abort the
    // worker start). The per-VM memory bounds come from the spec below.
    let balloon_cfg = vb_config::balloon::resolve_balloon(&host_cfg).map_err(|e| e.to_string())?;
    let ctx = env_context();
    let paths = Paths::new(
        PathsOptions {
            resource_root: PathBuf::from(&args.resource_root),
            images_root: PathBuf::from(&args.images_root),
            state_root: Some(PathBuf::from(&args.state_dir)),
            runtime_root: Some(
                runtime_dir.parent().map(std::path::Path::to_path_buf).unwrap_or_default(),
            ),
        },
        &ctx,
        &REAL_FS,
    )
    .map_err(|e| e.to_string())?;

    // Base-hash refusal (design item 22), override = --allow-base-mismatch.
    // The gate reads the per-arch images manifest name (build-guest.sh
    // stages `base-manifest-arm64.json` for arm64).
    let hash_arch = match meta.guest {
        vb_registry::GuestArch::X86_64 => vb_hash::Arch::X86_64,
        vb_registry::GuestArch::Aarch64 => vb_hash::Arch::Aarch64,
    };
    let mut gate_warnings: Vec<(String, String)> = Vec::new();
    if let Some(warning) = base_gate(
        &paths.bases_dir(),
        paths.images_dir(),
        &meta.base_hash,
        args.allow_base_mismatch,
        hash_arch,
    )
    .map_err(|e| e.to_string())?
    {
        log_line(&warning);
        gate_warnings.push(("BASE_MISMATCH".to_string(), warning));
    }
    // Boot-generation marker (`start` writes it; reconcile reads it).
    write_boot_generation(vm_dir, &meta.generation, nonce).map_err(|e| e.to_string())?;

    // Host arbitration (item 25) under the lock: uniqueness / free disk /
    // memory. The confirmation gate ran at create/start (skip_gate).
    let qemu_img = paths.qemu_img_path().ok();
    let staged_dir = paths.qemu_platform_dir();
    let store = FsRegistryStore::new(
        &args.state_dir,
        paths.runtime_root(),
        qemu_img.clone(),
        if staged_dir.is_dir() { Some(staged_dir) } else { None },
    );
    let registry = Registry::new(store);
    let overlay = vm_dir.join("overlay.qcow2");
    let overlay_actual = match &qemu_img {
        Some(img) => vb_arbitrate::overlay_actual_bytes(&QemuImg::new(img), &overlay).await,
        None => 0,
    };
    let spec = meta.spec.clone();
    let arbitration = run_arbitration(
        &paths,
        ArbitrationInput {
            registry: &registry,
            vm_id: &args.vm_id,
            workspace_dir: Path::new(&meta.workspace_dir),
            mem_mb: spec_i64(&spec, "memMb"),
            balloon_floor_mb: spec_i64(&spec, "balloonFloorMb"),
            overlay_actual_bytes: overlay_actual,
            allowlist: None,
            stdin_is_tty: false,
            yes: false,
            confirm: None,
            probe: None,
            skip_gate: true,
        },
    )
    .map_err(|e| e.to_string())?;
    for warning in arbitration.warnings {
        log_line(&format!("WARNING: {warning}"));
        gate_warnings.push(("ARBITRATION".to_string(), warning));
    }

    // Egress config (fail-closed) + guest CA (tilde-expanded).
    let egress_json = spec.get("egress").cloned().unwrap_or(Value::Obj(Vec::new()));
    let egress = egress_config_from_json(&egress_json).map_err(|e| e.to_string())?;
    let guest_ca_file = egress_json
        .get("guestCaFile")
        .and_then(Value::as_str)
        .map(expand_home);

    // MITM CA store: `mitmCaDir` host-config override, else the state-wide
    // default `<state-dir>/mitm-ca` (oracle `vm-instance.ts:270`; state-wide
    // so the CA and its leaf cache survive VM re-creation). Only resolved
    // when `enableMitm` — like the oracle, the CA is never touched otherwise.
    let mitm_ca_dir = if egress.enable_mitm {
        Some(
            host_cfg
                .get("mitmCaDir")
                .and_then(Value::as_str)
                .map(expand_home)
                .unwrap_or_else(|| PathBuf::from(&args.state_dir).join("mitm-ca")),
        )
    } else {
        None
    };
    // `egress.caCertFile` (tilde-expanded): extra upstream-TLS trust anchors
    // for the MITM re-encryption, beyond the system bundle (verification
    // stays on; read errors fail at proxy start, like `buildProxyConfig`).
    let upstream_ca_file = egress_json
        .get("caCertFile")
        .and_then(Value::as_str)
        .map(expand_home);

    // Port forwards (socket inversion): `spec.portForwards` is
    // authoritative (oracle `vm-instance.ts:334` — `startForwardSockets(…,
    // spec.portForwards, …)`; resolveVmSpec bakes the default ssh forward at
    // create), hostCfg is the defensive fallback. Validated fail-closed
    // (UDP refuses).
    let mut forwards = Vec::new();
    let forwards_src = spec
        .get("portForwards")
        .or_else(|| host_cfg.get("portForwards"));
    if let Some(Value::Arr(items)) = forwards_src {
        for item in items {
            let candidate = ForwardCandidate {
                name: item.get("name").and_then(Value::as_str).map(str::to_string),
                guest_port: item
                    .get("guestPort")
                    .and_then(Value::as_f64)
                    .ok_or("portForwards: guestPort must be a number")? as u32,
                host_port: item.get("hostPort").and_then(Value::as_f64).map(|v| v as u32),
                protocol: forward_protocol(item.get("protocol")),
                host_ip: item.get("hostIp").and_then(Value::as_str).map(str::to_string),
                label: item.get("label").and_then(Value::as_str).map(str::to_string),
            };
            forwards.push(validate_forward(&candidate).map_err(|e| e.to_string())?);
        }
    }

    // Stop grace: spec is authoritative (resolveVmSpec bakes the host knob);
    // hostCfg is the defensive fallback (oracle `vm-instance.ts:165`).
    let stop_grace_ms = spec
        .get("stopGraceMs")
        .and_then(Value::as_f64)
        .map(|v| v as u64)
        .or_else(|| resolve_stop_grace_ms(&host_cfg).ok())
        .unwrap_or(120_000);

    // win32 chardev transports: allocate the loopback TCP ports BEFORE the
    // plan/launcher are built, in the oracle's allocation order (serial,
    // qmp, pty, mux — `qemu.ts:110-113` calls `allocSerialTransport`/
    // `allocQmpTransport`/`allocPtyTransport`/`allocMuxTransport` in exactly
    // that order, so the ephemeral ports are drawn in that order). QEMU binds
    // each with `server,nowait`/`server=on,wait=off`; the worker dials
    // qmp/serial/mux after spawn and the pty port via
    // [`spawn_pty_keepalive`] (oracle `PtyChannel`). The ephemeral-bind-then-drop allocation
    // carries the oracle's inherent "port may be retaken before QEMU binds"
    // race (documented in `transports.ts:80-88`; no rebind protection).
    #[cfg(not(unix))]
    let (serial_port, qmp_port, pty_port, mux_port) = (
        alloc_loopback_port("serial")?,
        alloc_loopback_port("qmp")?,
        alloc_loopback_port("pty")?,
        alloc_loopback_port("mux")?,
    );
    // POSIX pty chardev path: `<runtimeDir>/pty.sock` (oracle
    // `allocPtyTransport(tmpDir)`). Nothing binds it here — QEMU is the server
    // (`server=on,wait=off`), so there is no stale file to unlink: a leftover
    // file from a previous boot is unlinked by QEMU itself when it binds, the
    // same as the qmp/serial/mux chardev sockets (no worker-side cleanup for
    // any of them).
    #[cfg(unix)]
    let pty = Transport::Unix {
        path: runtime_dir.join("pty.sock").display().to_string(),
    };
    #[cfg(not(unix))]
    let pty = Transport::Tcp {
        port: pty_port.to_string(),
    };

    // Guest profile + argv inputs (oracle worker-main §3 tail).
    let (guest_arch, qemu_arch) = match meta.guest {
        MetaArch::X86_64 => (GuestArch::X86_64, Arch::X86_64),
        MetaArch::Aarch64 => (GuestArch::Aarch64, Arch::Aarch64),
    };
    let binary = paths.qemu_binary_path(Some(guest_arch)).map_err(|e| e.to_string())?;
    let firmware_dir = paths.firmware_dir().map_err(|e| e.to_string())?;
    let kernel = paths.kernel_path(Some(guest_arch)).display().to_string();
    let initrd = paths.initrd_path(Some(guest_arch)).display().to_string();
    let profile = match meta.guest {
        MetaArch::X86_64 => GuestProfile::x86_64(
            vm_dir.join("overlay.qcow2").display().to_string(),
            vm_dir.join("workspace.qcow2").display().to_string(),
            Some(kernel),
            Some(initrd),
        ),
        MetaArch::Aarch64 => GuestProfile::aarch64(
            vm_dir.join("overlay.qcow2").display().to_string(),
            vm_dir.join("workspace.qcow2").display().to_string(),
            Some(kernel),
            Some(initrd),
        ),
    };
    let accel_cfg = spec
        .get("accel")
        .and_then(Value::as_str)
        .or_else(|| host_cfg.get("accel").and_then(Value::as_str));
    // R2-H09: an explicit `accel: "tcg"` skips the hardware probe entirely —
    // on win32 that probe is a 1.5 s QEMU subprocess that can never win
    // against a forced TCG choice (and the `-nic none`/TCG boot path never
    // consults the result); `resolved_accels` keeps its TCG-fallback
    // contract for every other path.
    let hw_accel = match accel_cfg {
        Some("tcg") => None,
        _ => detect_hw_accel(qemu_arch, &binary, &firmware_dir),
    };
    let accels = ProcessEnv::resolved_accels(accel_cfg, hw_accel);
    let machine = machine_for_resolved(qemu_arch, &accels);
    let seed_image = vm_dir.join("seed.img").exists().then(|| vm_dir.join("seed.img").display().to_string());
    let base_image = paths.bases_dir().join(&meta.base_hash).join("root.qcow2").display().to_string();

    Ok(Prepared {
        plan: WorkerPlan {
            vm_dir: vm_dir.to_path_buf(),
            runtime_dir: runtime_dir.to_path_buf(),
            workspace_dir: PathBuf::from(&meta.workspace_dir),
            egress: egress.clone(),
            guest_ca_file,
            mitm_ca_dir,
            upstream_ca_file,
            forwards,
            boot_timeout: BOOT_TIMEOUT,
            stop_grace: Duration::from_millis(stop_grace_ms),
            qmp_path: runtime_dir.join("qmp.sock"),
            mux_path: runtime_dir.join("mux.sock"),
            serial_path: runtime_dir.join("serial.sock"),
            // win32: the chardev endpoints are loopback TCP — QEMU binds
            // `server,nowait`, the worker dials. `mux_path`/`qmp_path`/
            // `serial_path` are unused on win32 (kept for the unix shape).
            #[cfg(not(unix))]
            mux_tcp_addr: std::net::SocketAddr::from(([127, 0, 0, 1], mux_port)),
            #[cfg(not(unix))]
            qmp_tcp_port: qmp_port,
            #[cfg(not(unix))]
            serial_tcp_port: serial_port,
            // Option B: the resolved `balloon` block + the spec's memory
            // bounds (memMb full size, balloonFloorMb floor, default 512).
            balloon: BalloonPlan {
                config: balloon_cfg,
                mem_mb: spec_i64(&spec, "memMb").max(1) as u64,
                floor_mb: spec
                    .get("balloonFloorMb")
                    .and_then(Value::as_f64)
                    .map(|v| v as u64)
                    .unwrap_or(DEFAULT_BALLOON_FLOOR_MB),
            },
        },
        launcher: LauncherSetup {
            binary,
            firmware_dir: firmware_dir.display().to_string(),
            profile,
            machine,
            accels,
            memory_mb: spec_i64(&spec, "memMb").max(1) as u32,
            smp: spec_i64(&spec, "smp").max(1) as u32,
            base_image,
            seed_image,
            pty,
            #[cfg(not(unix))]
            qmp_port,
            #[cfg(not(unix))]
            mux_port,
            #[cfg(not(unix))]
            serial_port,
        },
        egress: EgressSummary::from_input(&egress),
        gate_warnings,
    })
}

// ---- §3 child launcher -------------------------------------------------------

/// win32: TS `getRandomFreePort()` (`transports.ts:80-88`) — bind an
/// ephemeral loopback port, read the number, drop the listener. QEMU binds
/// the chardev with `server,nowait` afterwards; there is an inherent
/// "another process retakes the port before QEMU binds" race that the
/// oracle accepts (no rebind protection, no reservation).
#[cfg(not(unix))]
fn alloc_loopback_port(what: &str) -> Result<u16, String> {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0))
        .map_err(|e| format!("alloc {what} loopback port: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("alloc {what} loopback port: {e}"))?
        .port();
    drop(listener);
    Ok(port)
}

/// Retry budget of the oracle's `PtyChannel.connect(retries = 60, delayMs =
/// 1000)` (`pty-channel.ts:20`): QEMU binds the chardev at startup, so the
/// first attempt normally wins; the budget only covers a slow bind.
const PTY_CONNECT_RETRIES: u32 = 60;
const PTY_CONNECT_DELAY: Duration = Duration::from_millis(1000);

/// The host side of the pty chardev: a boxed reader over the AF_UNIX socket
/// (POSIX) or loopback TCP socket (win32) QEMU bound for it.
type PtyStream = Box<dyn tokio::io::AsyncRead + Unpin + Send>;

/// Dial the pty chardev using the same two shapes `Transport` renders into
/// `-chardev` (unix path / `127.0.0.1:<port>`).
async fn dial_pty(pty: &Transport) -> std::io::Result<PtyStream> {
    match pty {
        #[cfg(unix)]
        Transport::Unix { path } => Ok(Box::new(tokio::net::UnixStream::connect(path).await?)),
        #[cfg(not(unix))]
        Transport::Unix { .. } => Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "unix pty transport on a non-POSIX host",
        )),
        Transport::Tcp { port } => {
            let port: u16 = port.parse().map_err(|e| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("pty port {port}: {e}"),
                )
            })?;
            Ok(Box::new(
                tokio::net::TcpStream::connect(std::net::SocketAddr::from(([127, 0, 0, 1], port)))
                    .await?,
            ))
        }
    }
}

/// Hold the pty chardev's host connection open for the VM's lifetime — the
/// oracle's `PtyChannel`, dialed by `VmManager.start()` → `connectPty()`
/// (`vm-manager.ts:65`) right after spawn.
///
/// The connection is load-bearing, not cosmetic: with no host client the
/// virtio-serial port reads as closed to the guest, `pty-daemon.py`'s first
/// `os.read` returns EOF, it exits 0, `Restart=always` burns the start limit
/// and the unit lands in `failed (start-limit-hit)` → `is-system-running:
/// degraded`. Verified in a real native boot: emitting the args alone leaves
/// it `failed`; a host client that connects and drains flips `pty-daemon` to
/// `active` and the system to `running` (the live TS worker holds the same
/// connection — `ss -xp` shows `pty.sock` ESTAB).
///
/// The Rust worker has no consumer for the pty stream yet (the oracle's
/// `pty:data` UI fan-out is a separate unported surface), so frames are read
/// and discarded; draining also keeps the guest's write side unblocked. The
/// task ends when QEMU closes the socket (child exit) or the retry budget is
/// exhausted.
/// Oracle parity (`qemu.ts:190-196` + `chmodSocket` at 327-338): retry-chmod
/// each QEMU chardev unix socket to 0600 for up to 5 s (50 ms steps) after
/// spawn — QEMU creates them asynchronously with the worker's umask, so they
/// can be group/world-accessible until tightened. Non-fatal on timeout (the
/// oracle stays silent; the socket keeps working), logged here for
/// observability. unix-only: win32 chardevs are loopback TCP.
fn spawn_socket_hardening(paths: Vec<PathBuf>) {
    #[cfg(unix)]
    tokio::spawn(async move {
        use std::os::unix::fs::PermissionsExt as _;
        for path in paths {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                if std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).is_ok()
                {
                    break;
                }
                if std::time::Instant::now() >= deadline {
                    log_line(&format!(
                        "socket hardening: could not chmod {} within 5 s (left as created)",
                        path.display()
                    ));
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        }
    });
    #[cfg(not(unix))]
    let _ = paths;
}

fn spawn_pty_keepalive(pty: Transport) {    tokio::spawn(async move {
        use tokio::io::AsyncReadExt as _;
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt as _;
        for attempt in 1..=PTY_CONNECT_RETRIES {
            #[cfg(unix)]
            if let Transport::Unix { path } = &pty {
                // Oracle parity (`qemu.ts:193` chmods the pty socket after
                // spawn): QEMU creates the chardev socket with the worker's
                // umask, so it can be group/world-accessible — and the pty
                // port is a root shell once the guest daemon is up. Tighten
                // it to 0600 as soon as the file exists. (serial/qmp/mux are
                // hardened by [`spawn_socket_hardening`] right after spawn.)
                let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
            }
            match dial_pty(&pty).await {
                Ok(mut stream) => {
                    log_line(&format!("pty: host side connected ({})", pty.connect_path()));
                    let mut buf = [0u8; 8192];
                    loop {
                        match stream.read(&mut buf).await {
                            Ok(0) => {
                                log_line("pty: chardev closed (child exited)");
                                return;
                            }
                            Ok(_) => {}
                            Err(e) => {
                                log_line(&format!("pty: read failed: {e}"));
                                return;
                            }
                        }
                    }
                }
                Err(e) => {
                    if attempt == PTY_CONNECT_RETRIES {
                        log_line(&format!(
                            "pty: no host connection after {PTY_CONNECT_RETRIES} tries: {e}"
                        ));
                    }
                    tokio::time::sleep(PTY_CONNECT_DELAY).await;
                }
            }
        }
    });
}

/// The QEMU spawn closure the assembly runs inside `start()`, after the
/// share/proxy/fw_cfg setup produced the [`LaunchFacts`] embedded here
/// (oracle ordering: tokens and fw_cfg files exist before boot).
fn build_launcher(setup: LauncherSetup) -> ChildLauncher {
    Box::new(move |facts: &LaunchFacts| {
        // Chardev transports: POSIX unix-socket paths under the runtime dir;
        // win32 loopback TCP ports allocated in `prepare()` (QEMU binds
        // `server,nowait`/`server=on,wait=off` and the worker dials —
        // `transports.ts`, `docs/mux-protocol.md`). `Transport::Tcp`
        // renders the exact oracle win32 arg shapes (`qemu.ts`: `-qmp
        // tcp:127.0.0.1:<port>,server,nowait`, `-serial
        // tcp:127.0.0.1:<port>,server,nowait`, mux/pty `-chardev socket,id=mux,
        // host=127.0.0.1,port=<port>,server=on,wait=off`).
        #[cfg(unix)]
        let qmp = Transport::Unix { path: facts.qmp_path.display().to_string() };
        #[cfg(not(unix))]
        let qmp = Transport::Tcp { port: setup.qmp_port.to_string() };
        #[cfg(unix)]
        let serial = Transport::Unix { path: facts.serial_path.display().to_string() };
        #[cfg(not(unix))]
        let serial = Transport::Tcp { port: setup.serial_port.to_string() };
        #[cfg(unix)]
        let mux = Transport::Unix { path: facts.mux_path.display().to_string() };
        #[cfg(not(unix))]
        let mux = Transport::Tcp { port: setup.mux_port.to_string() };
        let env = ProcessEnv {
            freeze: false,
            accels: setup.accels.clone(),
            qmp,
            serial,
            serial_logfile: std::env::var("VALENCEBOX_SERIAL_LOGFILE").ok(),
            firmware_dir: setup.firmware_dir.clone(),
        };
        let opts = QemuOptions {
            memory_mb: setup.memory_mb,
            smp: setup.smp,
            kernel: None,
            initrd: None,
            kernel_cmdline: Some(setup.profile.kernel_cmdline.to_string()),
            root_image: None,
            workspace_image: None,
            base_image: Some(setup.base_image.clone()),
            seed_image: setup.seed_image.clone(),
            share_port: Some(u32::from(facts.guest_share_relay_port)),
            proxy_port: Some(u32::from(facts.guest_proxy_relay_port)),
            proxy_token: Some(facts.proxy_token.clone()),
            // `valencebox.secrets=ENV=ph,ENV2=ph` (placeholders only — the
            // real values never leave the host; None renders no entry, same
            // as the oracle's empty-string check).
            proxy_secrets: facts.proxy_secrets.clone(),
            share_config_file: Some(facts.share_config_file.display().to_string()),
            mitm_ca_file: facts.mitm_ca_file.as_ref().map(|p| p.display().to_string()),
            tunnel_loss: None,
        };
        let argv = env.build(
            &setup.profile,
            &opts,
            setup.machine,
            // The pty chardev is always emitted (oracle parity: the transport
            // is always allocated) and dialed right after spawn by
            // [`spawn_pty_keepalive`] — without a host client the guest's
            // pty-daemon EOF-exits into start-limit failure.
            Some(&setup.pty),
            Some(&mux),
        );
        let spec = vb_qemu_proc::SpawnSpec::new(setup.binary.clone(), argv);
        let child = vb_qemu_proc::QemuChild::spawn(spec).map_err(|e| e.to_string())?;
        // Oracle parity (`qemu.ts:190-196`): QEMU creates its chardev unix
        // sockets under the worker's umask (0777-capable); the oracle
        // chmods serial/qmp/pty/mux to 0600 right after spawn. `qmp.sock`
        // controls the VM and `mux.sock` is the guest↔host tunnel, so the
        // native worker must not leave them world-readable. The pty socket
        // is hardened by its own keepalive dialer below.
        spawn_socket_hardening(vec![
            facts.qmp_path.clone(),
            facts.serial_path.clone(),
            facts.mux_path.clone(),
        ]);
        // Oracle parity: the host side of the pty chardev is dialed right
        // after spawn (`vm-manager.ts:65` → `PtyChannel.connect`) and held
        // open for the VM's lifetime — without a host client the guest's
        // pty-daemon reads EOF and the unit fails (see
        // `spawn_pty_keepalive`).
        spawn_pty_keepalive(setup.pty.clone());
        Ok(Box::new(ProcChild(child)) as Box<dyn vb_workerd::child::QemuProcess>)
    })
}

#[cfg(test)]
mod tests {
    use super::{forward_protocol, validate_forward};
    use vb_forwards::ForwardCandidate;
    use vb_model::json::Value;

    #[test]
    fn m3_rejects_every_protocol_except_exact_tcp() {
        // Missing/null protocol → None → TCP by validation default.
        assert_eq!(forward_protocol(None), None);
        assert_eq!(forward_protocol(Some(&Value::Null)), None);
        assert_eq!(
            forward_protocol(Some(&Value::Str("tcp".to_string()))),
            Some(vb_forwards::Protocol::Tcp)
        );
        // Everything else maps to UDP so validation rejects it with the
        // oracle's exact message instead of coercing to TCP (M3/F4).
        for bad in ["udp", "sctp", "TCP", "Tcp", "tcp ", "1", ""] {
            assert_eq!(
                forward_protocol(Some(&Value::Str(bad.to_string()))),
                Some(vb_forwards::Protocol::Udp),
                "{bad:?} must map to UDP so validation rejects it"
            );
        }
        assert_eq!(
            forward_protocol(Some(&Value::Number(1.0))),
            Some(vb_forwards::Protocol::Udp)
        );

        // And the rejection text is the oracle's, guestPort included.
        let err = validate_forward(&ForwardCandidate {
            name: Some("x".to_string()),
            guest_port: 22,
            host_port: None,
            protocol: Some(vb_forwards::Protocol::Udp),
            host_ip: None,
            label: None,
        })
        .expect_err("Udp must be rejected");
        assert_eq!(
            err.to_string(),
            "protocol: \"udp\" port forwards are not supported: strict network \
             containment has no UDP path (guestPort 22). Remove the rule."
        );
    }

    // C-18 regression (windows-gated): the WHPX probe fails closed — an
    // unspawnable staged binary yields None and every accel path degrades to
    // the TCG fallback; with Whpx detected (a real probe on a WHPX host),
    // the forced "whpx" config commits and "auto" leads with it. Pre-fix
    // detect_hw_accel() always returned None on Windows, so every Windows VM
    // was silently forced to TCG even with "accel": "whpx".
    #[cfg(windows)]
    #[test]
    fn c18_whpx_probe_and_resolution_contract() {
        use vb_qemu::profile::{resolve_accels, Accel, Arch};
        let missing = std::path::Path::new(r"C:\vb-c18-probe-missing\qemu-system-x86_64.exe");
        let fw = std::path::Path::new(r"C:\vb-c18-probe-missing");
        // Probe fail-closed: spawn failure → None (both guest arches — the
        // aarch64 branch never even reaches the probe: WHPX is x86-64-only).
        assert_eq!(super::detect_hw_accel(Arch::X86_64, missing, fw), None);
        assert_eq!(super::detect_hw_accel(Arch::Aarch64, missing, fw), None);
        // Consumer contract with Whpx detected (what a real probe returns on
        // a WHPX host): forced "whpx" commits, "auto" leads with it, TCG last.
        let detected = Some(Accel::Whpx);
        assert_eq!(
            resolve_accels(Some("whpx"), detected),
            vec![Accel::Whpx, Accel::TcgThreaded]
        );
        assert_eq!(
            resolve_accels(None, detected),
            vec![Accel::Whpx, Accel::TcgThreaded]
        );
        // Without detection (probe None): every path degrades to the fallback.
        assert_eq!(resolve_accels(Some("whpx"), None), vec![Accel::TcgThreaded]);
        assert_eq!(resolve_accels(None, None), vec![Accel::TcgThreaded]);
    }

    // ---- H-11: tilde expansion — only `~`, `~/`, `~\` expand ----

    #[test]
    fn expand_home_only_bare_tilde_forms_expand() {
        let home = std::path::PathBuf::from("/home/alice");
        // Bare ~ and the ~/…/~\… forms expand onto the home dir.
        assert_eq!(super::expand_home_in("~", &home), home);
        assert_eq!(super::expand_home_in("~/", &home), home);
        assert_eq!(
            super::expand_home_in("~/certs/ca.pem", &home),
            std::path::PathBuf::from("/home/alice/certs/ca.pem")
        );
        // The ~\ remainder is trimmed of leading separators, so it joins
        // onto the home dir instead of replacing its root (H-11).
        assert_eq!(
            super::expand_home_in("~\\certs\\ca.pem", &home),
            home.join("certs\\ca.pem")
        );
        // ~foo does NOT expand (the oracle's startsWith("~") mis-expands it).
        assert_eq!(
            super::expand_home_in("~foo", &home),
            std::path::PathBuf::from("~foo")
        );
        // Non-tilde paths pass through untouched.
        assert_eq!(
            super::expand_home_in("/abs/path", &home),
            std::path::PathBuf::from("/abs/path")
        );
        assert_eq!(
            super::expand_home_in("rel/path", &home),
            std::path::PathBuf::from("rel/path")
        );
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
        let home = std::path::Path::new("/home/alice");
        let out = super::expand_home_in("~\\certs\\ca.pem", home);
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
        let home = std::path::PathBuf::from("C:\\Users\\alice");
        let out = super::expand_home_in("~\\certs\\ca.pem", &home);
        assert_eq!(
            out,
            std::path::PathBuf::from("C:\\Users\\alice\\certs\\ca.pem")
        );
        assert_ne!(out, std::path::PathBuf::from("C:\\certs\\ca.pem"));
    }

    // ---- M-15: tmp dir resolution (TMPDIR → TEMP → TMP → existing fallback) ----

    fn env_with<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |key| {
            vars.iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| (*v).to_string())
        }
    }

    fn exists_with<'a>(existing: &'a [&'a str]) -> impl Fn(&std::path::Path) -> bool + 'a {
        move |p| existing.iter().any(|e| std::path::Path::new(e) == p)
    }

    #[test]
    fn tmp_dir_posix_is_tmpdir_else_tmp() {
        // TMPDIR wins when set (POSIX convention — Node getTempDir()).
        assert_eq!(
            super::resolve_tmp_dir_with(
                false,
                env_with(&[("TMPDIR", "/var/tmp"), ("TEMP", "C:\\x")]),
                exists_with(&[])
            ),
            std::path::PathBuf::from("/var/tmp")
        );
        // TEMP/TMP are NOT POSIX conventions: ignored, /tmp fallback.
        assert_eq!(
            super::resolve_tmp_dir_with(
                false,
                env_with(&[("TEMP", "C:\\x"), ("TMP", "D:\\y")]),
                exists_with(&[])
            ),
            std::path::PathBuf::from("/tmp")
        );
        // An empty TMPDIR is treated as unset.
        assert_eq!(
            super::resolve_tmp_dir_with(false, env_with(&[("TMPDIR", "")]), exists_with(&[])),
            std::path::PathBuf::from("/tmp")
        );
    }

    #[test]
    fn tmp_dir_windows_prefers_temp_then_tmp() {
        // M-15: TEMP then TMP (the Node os.tmpdir() order).
        assert_eq!(
            super::resolve_tmp_dir_with(
                true,
                env_with(&[("TEMP", "C:\\U\\t"), ("TMP", "C:\\U\\t2")]),
                exists_with(&[])
            ),
            std::path::PathBuf::from("C:\\U\\t")
        );
        assert_eq!(
            super::resolve_tmp_dir_with(true, env_with(&[("TMP", "C:\\U\\t2")]), exists_with(&[])),
            std::path::PathBuf::from("C:\\U\\t2")
        );
        // TMPDIR still wins when set (kept from the pre-M-15 behavior).
        assert_eq!(
            super::resolve_tmp_dir_with(
                true,
                env_with(&[("TMPDIR", "D:\\td"), ("TEMP", "C:\\U\\t")]),
                exists_with(&[])
            ),
            std::path::PathBuf::from("D:\\td")
        );
        // Empty TEMP falls through to TMP.
        assert_eq!(
            super::resolve_tmp_dir_with(
                true,
                env_with(&[("TEMP", ""), ("TMP", "C:\\U\\t2")]),
                exists_with(&[])
            ),
            std::path::PathBuf::from("C:\\U\\t2")
        );
    }

    #[test]
    fn tmp_dir_windows_fallback_prefers_an_existing_dir() {
        // M-15: no temp var configured — the old code returned the
        // hardcoded `C:\Temp` whether or not it existed. Now the first
        // existing candidate wins. (The probe literals use `/` so the
        // comparison holds on every host: Windows parses both separators,
        // and the expected values below are built with the same native
        // `join` the resolver uses.)
        assert_eq!(
            super::resolve_tmp_dir_with(
                true,
                env_with(&[("SYSTEMROOT", "C:\\Windows")]),
                exists_with(&["C:\\Windows/Temp"])
            ),
            std::path::PathBuf::from("C:\\Windows").join("Temp")
        );
        // Nothing exists → deterministic last resort (the old shape).
        assert_eq!(
            super::resolve_tmp_dir_with(
                true,
                env_with(&[("SYSTEMROOT", "C:\\Windows")]),
                exists_with(&[])
            ),
            std::path::PathBuf::from("C:\\Temp")
        );
    }

    #[cfg(windows)]
    #[test]
    fn m15_env_context_tmp_dir_honors_temp_on_windows() {
        // Real-env smoke (Windows CI): a configured variable must win in
        // TMPDIR→TEMP→TMP order, and an unconfigured fallback must be a
        // dir that actually exists — the pre-fix code returned the
        // hardcoded C:\Temp blindly.
        let dir = super::resolve_tmp_dir();
        let first_set = ["TMPDIR", "TEMP", "TMP"]
            .iter()
            .filter_map(|k| std::env::var(k).ok())
            .find(|v| !v.is_empty());
        match first_set {
            Some(v) => assert_eq!(dir, std::path::PathBuf::from(v)),
            None => assert!(dir.exists(), "fallback tmp dir {dir:?} must exist"),
        }
    }
}
