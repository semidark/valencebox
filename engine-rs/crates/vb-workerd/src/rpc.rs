//! §4 RPC surface — the `worker-main.ts` method table and stream handlers.
//!
//! [`WorkerCore`] carries the live facts the main task publishes (phase,
//! stop-in-progress, milestones) plus shared handles the assembly exposes
//! through its slots (child, mux bridge, serial hub). The method registry
//! is synchronous by contract (`vb-rpc` handles one line per request), so
//! `vm.stop` mirrors the oracle exactly: mark `stopInProgress`, hand the
//! stop to the main task over [`WorkerCmd`], answer `"stopping"` at once.
//!
//! Stream targets mirror the oracle's `onStream`:
//! - `attach`: single-attach serial bridge (second concurrent client is
//!   refused with the oracle message via the stream gate → OPEN_FAIL);
//!   client bytes → guest serial input, serial output → client.
//! - `fwd:<port>`: bridge client ↔ `fwd:<port>` mux stream (30 s open
//!   deadline, oracle `mux.openStream(target, 30_000)`).
//! - anything else: refused with `unsupported target '<t>'`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{broadcast, mpsc, watch};
use vb_egress_io::ProxyServer;
use vb_forwards::registry::MUX_OPEN_FAILED;
use vb_model::domain::EgressPolicy;
use vb_model::dto::last_exit::parse_last_exit;
use vb_mux_svc::MuxBridge;
use vb_rpc::json::Value;
use vb_rpc::{fwd_port, fwd_target, is_fwd_target, ATTACH_TARGET};
use vb_rpc_io::{MethodRegistry, StreamDoneFn, StreamGateFn, StreamHandle, StreamHandlerFn};
use vb_transform::state::{derive_state, StateInputs};

use crate::assembly::{Milestones, StreamCountGuard};
use crate::child::ChildHandle;
use crate::conditions::ConditionSink;

/// Commands from the RPC surface to the main task (which owns the
/// assembly's `&mut`). `vm.stop` never blocks the connection: the main
/// task drives the ladder and the worker exits when it completes.
#[derive(Debug)]
pub enum WorkerCmd {
    Stop,
}

/// Worker lifecycle mirror for the RPC facts (the assembly keeps its own
/// private phase; the main task publishes each transition here).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WorkerPhase {
    New,
    Starting,
    Running,
    Stopping,
    Stopped,
    Failed,
}

impl WorkerPhase {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            WorkerPhase::New => "new",
            WorkerPhase::Starting => "starting",
            WorkerPhase::Running => "running",
            WorkerPhase::Stopping => "stopping",
            WorkerPhase::Stopped => "stopped",
            WorkerPhase::Failed => "failed",
        }
    }
}

/// Egress policy summary for the `vm.get` status detail (oracle
/// `status().egressPolicy`).
#[derive(Clone, Debug)]
pub struct EgressSummary {
    pub policy: EgressPolicy,
    pub allow_count: usize,
    pub deny_count: usize,
    pub allow_all: bool,
}

impl EgressSummary {
    #[must_use]
    pub fn from_input(egress: &vb_egress::config::EgressConfigInput) -> Self {
        EgressSummary {
            policy: egress.policy,
            allow_count: egress.allow_hosts.len(),
            deny_count: egress.deny_hosts.len(),
            allow_all: egress.allow_all,
        }
    }
}

fn policy_str(p: EgressPolicy) -> &'static str {
    match p {
        EgressPolicy::Allowlist => "allowlist",
        EgressPolicy::Denylist => "denylist",
        EgressPolicy::None => "none",
    }
}

/// Shared worker facts behind the RPC surface. All fields are interior
/// mutable so the registry (shared across connections/threads) can read
/// and update them.
pub struct WorkerCore {
    vm_dir: PathBuf,
    phase: Mutex<WorkerPhase>,
    stop_in_progress: AtomicBool,
    attach_active: AtomicBool,
    milestones: Mutex<Milestones>,
    child_slot: Arc<Mutex<Option<ChildHandle>>>,
    bridge_slot: Arc<Mutex<Option<MuxBridge>>>,
    /// Shared bounded condition list (M7 `vm.get` conditions).
    conditions: Arc<ConditionSink>,
    /// Worker-opened mux stream counter (`selfStats.muxStreams`).
    mux_streams: Arc<AtomicUsize>,
    /// The running proxy handle (`egressStats`/`proxyConnections`).
    proxy_slot: Arc<Mutex<Option<Arc<ProxyServer>>>>,
    hello: watch::Receiver<bool>,
    serial_tx: broadcast::Sender<Vec<u8>>,
    serial_in: mpsc::Sender<Vec<u8>>,
    cmd_tx: mpsc::UnboundedSender<WorkerCmd>,
    egress: EgressSummary,
}

/// Guard releasing the single-attach slot when a bridge ends.
struct AttachGuard<'a>(&'a AtomicBool);
impl Drop for AttachGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

impl WorkerCore {
    /// Assemble the core from the assembly's shared slots plus the main
    /// task's command channel.
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        vm_dir: PathBuf,
        child_slot: Arc<Mutex<Option<ChildHandle>>>,
        bridge_slot: Arc<Mutex<Option<MuxBridge>>>,
        hello: watch::Receiver<bool>,
        serial_tx: broadcast::Sender<Vec<u8>>,
        serial_in: mpsc::Sender<Vec<u8>>,
        cmd_tx: mpsc::UnboundedSender<WorkerCmd>,
        egress: EgressSummary,
        conditions: Arc<ConditionSink>,
        mux_streams: Arc<AtomicUsize>,
        proxy_slot: Arc<Mutex<Option<Arc<ProxyServer>>>>,
    ) -> Self {
        WorkerCore {
            vm_dir,
            phase: Mutex::new(WorkerPhase::New),
            stop_in_progress: AtomicBool::new(false),
            attach_active: AtomicBool::new(false),
            milestones: Mutex::new(Milestones::default()),
            child_slot,
            bridge_slot,
            conditions,
            mux_streams,
            proxy_slot,
            hello,
            serial_tx,
            serial_in,
            cmd_tx,
            egress,
        }
    }

    /// Record a structured VM condition (M7: surfaced via `vm.get` and
    /// rendered by `vb ls`; capped at 32 inside the sink).
    pub fn record_condition(&self, name: &str, code: &str, message: &str) {
        self.conditions.record(name, code, message);
    }

    /// Publish a lifecycle transition (main task → facts).
    pub fn set_phase(&self, phase: WorkerPhase) {
        *self.phase.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = phase;
    }

    /// Publish the latest milestone snapshot.
    pub fn set_milestones(&self, milestones: Milestones) {
        *self.milestones.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = milestones;
    }

    /// Mark the stop sequence started (also set by `vm.stop` before the
    /// main task picks the command up, so a fast `vm.get` sees it).
    pub fn mark_stopping(&self) {
        self.stop_in_progress.store(true, Ordering::SeqCst);
    }

    /// Hand the stop to the main task.
    pub fn request_stop(&self) {
        let _ = self.cmd_tx.send(WorkerCmd::Stop);
    }

    fn phase(&self) -> WorkerPhase {
        *self.phase.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn qemu_running(&self) -> bool {
        self.child_slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(|c| c.running())
    }

    fn bridge(&self) -> Option<MuxBridge> {
        self.bridge_slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn hello_observed(&self) -> bool {
        *self.hello.borrow()
    }

    /// `vmGet()`: derive state over the live facts (oracle precedence:
    /// stopped/failed phases re-derive from the recorded last-exit with
    /// the worker treated as gone, exactly like the TS).
    pub fn vm_get(&self) -> Value {
        let phase = self.phase();
        let qemu_running = self.qemu_running();
        let hello = self.hello_observed();
        let stopping = self.stop_in_progress.load(Ordering::SeqCst);
        let derived = if phase == WorkerPhase::Stopped || phase == WorkerPhase::Failed {
            let last_exit = read_last_exit(&self.vm_dir);
            derive_state(StateInputs {
                worker_alive: false,
                qemu_alive: false,
                socket_reachable: false,
                hello_observed: false,
                stop_in_progress: false,
                last_exit: last_exit.as_ref(),
                never_started: false,
            })
        } else {
            derive_state(StateInputs {
                worker_alive: true,
                qemu_alive: qemu_running,
                socket_reachable: true,
                hello_observed: hello,
                stop_in_progress: stopping,
                last_exit: None,
                never_started: false,
            })
        };
        let milestones = *self
            .milestones
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let proxy = self
            .proxy_slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let proxy_connections = proxy.as_ref().map_or(0, |p| p.active_connections());
        // M7 `conditions`: the bounded structured-condition list (oracle
        // `recordCondition` sink, cap 32; `vb ls` renders `name/code:
        // message`). `at` is epoch ms like `Date.now()`.
        let conditions = Value::Arr(
            self.conditions
                .snapshot()
                .iter()
                .map(condition_value)
                .collect(),
        );
        let mut status = vec![
            ("helloObserved".to_string(), Value::Bool(hello)),
            ("stopInProgress".to_string(), Value::Bool(stopping)),
            ("qemuRunning".to_string(), Value::Bool(qemu_running)),
            ("bootComplete".to_string(), Value::Bool(phase == WorkerPhase::Running)),
            ("milestones".to_string(), Value::Obj(vec![
                ("spawn".to_string(), opt_ms(milestones.spawn)),
                ("qmp".to_string(), opt_ms(milestones.qmp)),
                ("muxHello".to_string(), opt_ms(milestones.mux_hello)),
                ("login".to_string(), opt_ms(milestones.login)),
            ])),
            (
                "bootMs".to_string(),
                match (milestones.spawn, milestones.login) {
                    (Some(s), Some(l)) if l >= s => Value::Number(f64::from((l - s) as u32)),
                    _ => Value::Null,
                },
            ),
            ("egressPolicy".to_string(), Value::Obj(vec![
                ("policy".to_string(), Value::Str(policy_str(self.egress.policy).into())),
                ("allowCount".to_string(), Value::Number(self.egress.allow_count as f64)),
                ("denyCount".to_string(), Value::Number(self.egress.deny_count as f64)),
                ("allowAll".to_string(), Value::Bool(self.egress.allow_all)),
            ])),
            ("conditions".to_string(), conditions),
        ];
        // M7 `egressStats`: mirrors the oracle's optional
        // `this.proxy?.getStats()` — omitted entirely while no proxy runs.
        if let Some(proxy) = &proxy {
            status.push((
                "egressStats".to_string(),
                Value::Obj(vec![
                    (
                        "activeConnections".to_string(),
                        Value::Number(proxy.active_connections() as f64),
                    ),
                    // The Rust proxy does not track per-host byte counters;
                    // the object stays additive/backward-compatible.
                    ("hosts".to_string(), Value::Obj(vec![])),
                ]),
            ));
        }
        status.push((
            "selfStats".to_string(),
            self_stats_value(&self.mux_streams, proxy_connections),
        ));
        Value::Obj(vec![
            ("state".to_string(), status_to_value(&derived)),
            ("status".to_string(), Value::Obj(status)),
        ])
    }

    /// The pre-accept gate (oracle `onStream` throw → OPEN_FAIL): reserves
    /// the single-attach slot and refuses `fwd` before the tunnel is up.
    #[must_use]
    pub fn stream_gate(core: &Arc<WorkerCore>) -> StreamGateFn {
        let core = Arc::clone(core);
        Arc::new(move |target: &str| -> Option<String> {
            if target == ATTACH_TARGET {
                if core.attach_active.swap(true, Ordering::SeqCst) {
                    return Some(
                        "already attached (single-attach v1; detach the other client first)"
                            .to_string(),
                    );
                }
                return None;
            }
            if is_fwd_target(target) {
                if core.bridge().is_none() {
                    return Some("guest tunnel not up".to_string());
                }
                return None;
            }
            Some(format!("unsupported target '{target}'"))
        })
    }

    /// The stream bridges (`attach` serial console, `fwd:<port>` tunnel).
    #[must_use]
    pub fn stream_handler(core: &Arc<WorkerCore>) -> StreamHandlerFn {
        let core = Arc::clone(core);
        Arc::new(move |target: String, stream: StreamHandle| {
            let core = Arc::clone(&core);
            Box::pin(async move {
                if target == ATTACH_TARGET {
                    let _guard = AttachGuard(&core.attach_active);
                    attach_bridge(&core, stream).await;
                } else if let Some(port) = fwd_port(&target) {
                    fwd_bridge(&core, stream, port).await;
                }
            })
        })
    }

    /// The stream teardown trail (H-22, consumer side): called by the
    /// transport exactly once per accepted bridged stream — on `StreamDone`
    /// or at connection teardown — even for a stream whose handler task
    /// never ran. It rolls back the single-attach reservation made
    /// synchronously in [`WorkerCore::stream_gate`], so a connection that
    /// dies between the gate passing and the attach bridge task being
    /// polled cannot wedge the slot for the worker's lifetime.
    ///
    /// Clearing is idempotent: when the attach bridge task did run and
    /// already ended (its [`AttachGuard`] released the slot), the second
    /// `store(false)` is a harmless no-op. `fwd:<port>` targets make no
    /// gate reservation and are ignored.
    #[must_use]
    pub fn stream_done(core: &Arc<WorkerCore>) -> StreamDoneFn {
        let core = Arc::clone(core);
        Arc::new(move |_id: u32, target: &str| {
            if target == ATTACH_TARGET {
                core.attach_active.store(false, Ordering::SeqCst);
            }
        })
    }
}

impl MethodRegistry for WorkerCore {
    fn names(&self) -> Vec<String> {
        ["vm.get", "vm.start", "vm.stop"].map(str::to_string).to_vec()
    }

    fn call(
        &self,
        method: &str,
        _params: Option<&Value>,
        _session: &vb_rpc::RpcSession,
    ) -> Result<Value, String> {
        match method {
            "vm.get" => Ok(self.vm_get()),
            "vm.start" => {
                // The main task auto-starts boot right after the RPC server
                // comes up; `vm.start` only answers inside that race window
                // (oracle: throws unless the instance is still `new`).
                if self.phase() == WorkerPhase::New {
                    Ok(Value::Str("starting".to_string()))
                } else {
                    Err("already running".to_string())
                }
            }
            "vm.stop" => {
                self.mark_stopping();
                self.request_stop();
                Ok(Value::Str("stopping".to_string()))
            }
            other => Err(format!("unknown method '{other}'")),
        }
    }
}

/// `attach`: client bytes → guest serial input, serial output → client.
async fn attach_bridge(core: &WorkerCore, stream: StreamHandle) {
    let (mut rd, wr) = stream.split();
    let mut serial_rx = core.serial_tx.subscribe();
    let serial_in = core.serial_in.clone();
    loop {
        tokio::select! {
            data = rd.read() => match data {
                Some(bytes) => {
                    if serial_in.send(bytes).await.is_err() {
                        break;
                    }
                }
                None => break,
            },
            event = serial_rx.recv() => match event {
                Ok(bytes) => {
                    if wr.write_all(&bytes).await.is_err() {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => break,
            },
        }
    }
    let _ = wr.half_close().await;
}

/// `fwd:<port>`: client ↔ guest mux stream. The ~30 s open deadline covers
/// the tunnel wait AND the OPEN confirmation (W2-F6); a refused or
/// timed-out open closes the client and records the oracle's
/// `MUX_OPEN_FAILED` condition (M7). A successful open counts on
/// `selfStats.muxStreams` for the stream's lifetime.
async fn fwd_bridge(core: &WorkerCore, stream: StreamHandle, guest_port: u16) {
    let Some(bridge) = core.bridge() else {
        let _ = stream.close().await;
        return;
    };
    let target = fwd_target(guest_port);
    let opened =
        tokio::time::timeout(std::time::Duration::from_secs(30), bridge.open(&target)).await;
    let mut mux = match opened {
        Ok(Ok(mux)) => mux,
        Ok(Err(e)) => {
            core.record_condition(
                "port-forward",
                MUX_OPEN_FAILED,
                &format!("{target}: stream open failed: {e}"),
            );
            let _ = stream.close().await;
            return;
        }
        Err(_) => {
            core.record_condition(
                "port-forward",
                MUX_OPEN_FAILED,
                &format!("{target}: stream open failed: open deadline exceeded"),
            );
            let _ = stream.close().await;
            return;
        }
    };
    let _guard = StreamCountGuard::acquire(&core.mux_streams);
    let (mut rd, wr) = stream.split();
    let (mut mr, mut mw) = tokio::io::split(&mut mux);
    let mut gbuf = vec![0u8; 8192];
    loop {
        tokio::select! {
            data = rd.read() => match data {
                Some(bytes) => {
                    if mw.write_all(&bytes).await.is_err() {
                        break;
                    }
                }
                None => break,
            },
            n = mr.read(&mut gbuf) => match n {
                Ok(0) | Err(_) => break,
                Ok(k) => {
                    if wr.write_all(&gbuf[..k]).await.is_err() {
                        break;
                    }
                }
            },
        }
    }
    let _ = wr.half_close().await;
}

fn read_last_exit(vm_dir: &Path) -> Option<vb_model::dto::last_exit::LastExit> {
    let text = std::fs::read_to_string(vm_dir.join("state").join("last-exit")).ok()?;
    parse_last_exit(text.trim())
}

fn opt_ms(v: Option<u64>) -> Value {
    v.map_or(Value::Null, |ms| Value::Number(ms as f64))
}

fn status_to_value(s: &vb_transform::state::VmStatus) -> Value {
    let mut fields = vec![("state".to_string(), Value::Str(s.state.as_str().to_string()))];
    if let Some(r) = s.reason {
        fields.push(("reason".to_string(), Value::Str(r.as_str().to_string())));
    }
    if let Some(f) = s.failure {
        fields.push(("failure".to_string(), Value::Str(f.as_str().to_string())));
    }
    if let Some(code) = s.exit_code {
        fields.push(("exitCode".to_string(), Value::Number(code)));
    }
    Value::Obj(fields)
}

/// Serialize one `VmCondition` (oracle `VmCondition` order: name, code,
/// message, `at` epoch ms).
fn condition_value(c: &crate::conditions::VmCondition) -> Value {
    Value::Obj(vec![
        ("name".to_string(), Value::Str(c.name.clone())),
        ("code".to_string(), Value::Str(c.code.clone())),
        ("message".to_string(), Value::Str(c.message.clone())),
        ("at".to_string(), Value::Number(c.at as f64)),
    ])
}

/// Best-effort self stats (oracle `selfStats`): RSS + fd count on Linux,
/// `null` elsewhere, plus M7 live counters — worker-opened mux streams
/// (`muxStreams`) and proxy connections (`proxyConnections`; 0 while no
/// proxy runs, like the TS `?.act ?? 0`). Counters are best-effort, not
/// complete resource accounting (source caveat).
fn self_stats_value(mux_streams: &AtomicUsize, proxy_connections: usize) -> Value {
    let (rss_mb, fds) = read_self_stats();
    Value::Obj(vec![
        (
            "rssMb".to_string(),
            rss_mb.map_or(Value::Null, |v| Value::Number(v as f64)),
        ),
        (
            "fdCount".to_string(),
            fds.map_or(Value::Null, |v| Value::Number(v as f64)),
        ),
        (
            "muxStreams".to_string(),
            Value::Number(mux_streams.load(Ordering::SeqCst) as f64),
        ),
        (
            "proxyConnections".to_string(),
            Value::Number(proxy_connections as f64),
        ),
    ])
}

#[cfg(target_os = "linux")]
fn read_self_stats() -> (Option<u64>, Option<u64>) {
    let rss_mb = std::fs::read_to_string("/proc/self/statm")
        .ok()
        .and_then(|s| s.split_whitespace().nth(1).and_then(|p| p.parse::<u64>().ok()))
        .map(|pages| pages * 4096 / (1024 * 1024));
    let fds = std::fs::read_dir("/proc/self/fd").map(|d| d.count() as u64).ok();
    (rss_mb, fds)
}

#[cfg(not(target_os = "linux"))]
fn read_self_stats() -> (Option<u64>, Option<u64>) {
    (None, None)
}

