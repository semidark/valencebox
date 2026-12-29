//! §4 RPC surface — the `worker-main.ts` method table and stream handlers.
//!
//! [`WorkerCore`] carries the live facts the main task publishes (phase,
//! stop-in-progress, milestones) plus shared handles the assembly exposes
//! through its slots (child, mux bridge, serial hub). The method registry
//! is synchronous by contract (`vb-rpc` handles one line per request), so
//! `vm.stop` mirrors the oracle exactly: mark `stopInProgress`, request the
//! shared stop latch synchronously (R2-M06/C-07 — never via the `cmd_rx`
//! forwarder alone: a QEMU exit racing its delivery classified an
//! intentional stop as `Failed/qemu-exit`), queue the [`WorkerCmd::Stop`]
//! for the main task as well, and answer `"stopping"` at once.
//!
//! Stream targets mirror the oracle's `onStream`:
//! - `attach`: single-attach serial bridge (second concurrent client is
//!   refused with the oracle message via the stream gate → OPEN_FAIL);
//!   client bytes → guest serial input, serial output → client.
//! - `fwd:<port>`: bridge client ↔ `fwd:<port>` mux stream (30 s open
//!   deadline, oracle `mux.openStream(target, 30_000)`).
//! - anything else: refused with `unsupported target '<t>'`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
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
use vb_rpc_io::{
    MethodRegistry, StreamClaimFn, StreamDoneFn, StreamGateFn, StreamHandle, StreamHandlerFn,
};
use vb_transform::state::{derive_state, StateInputs};

use crate::assembly::{Milestones, StreamCountGuard};
use crate::child::ChildHandle;
use crate::conditions::ConditionSink;
use crate::lifecycle::StopSignal;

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
    /// Single-attach ownership token (R2-H05): `0` = free; otherwise the
    /// monotonic token of the stream holding the attach reservation. A
    /// stream id can never serve as the token (ids repeat across
    /// connections); releases must go through
    /// `compare_exchange(my_token, 0)` so a stale release from an old
    /// stream can never clear a newer reservation.
    attach_token: AtomicU64,
    /// In-flight claim between [`WorkerCore::stream_gate`] (which runs
    /// before the stream id exists) and the pump's accept-time
    /// [`WorkerCore::stream_claim`] (which binds the claim to the stream
    /// id). `0` = none; exactly one attach claim can be in flight at a
    /// time because the gate's compare_exchange is the single arbiter.
    attach_pending: AtomicU64,
    /// Bound attach claims: stream id → token, inserted by
    /// [`WorkerCore::stream_claim`] on the pump thread before the handler
    /// spawns. Both release paths ([`AttachGuard`] drop and
    /// [`WorkerCore::stream_done`]) remove this stream's own claim and
    /// release via `compare_exchange(token, 0)`; a release whose claim was
    /// already consumed is a no-op.
    attach_claims: Mutex<HashMap<u32, u64>>,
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
    /// Shared stop latch (R2-M06/C-07): `vm.stop` requests it synchronously
    /// inside the RPC handler, right after `mark_stopping()`, so an
    /// intentional stop can never be misclassified as a runtime QEMU exit
    /// (the stop-over-`WorkerCmd` path depended on the main task's
    /// forwarder running before the child-exit watch).
    stop: Arc<StopSignal>,
    egress: EgressSummary,
}

/// Monotonic attach token source (R2-H05): never reused, never `0`, so an
/// old release can never match a newer reservation.
static NEXT_ATTACH_TOKEN: AtomicU64 = AtomicU64::new(0);

/// Guard releasing the single-attach slot when a bridge ends. Holds the
/// stream id and releases ONLY this stream's own claim via
/// `compare_exchange(my_token, 0)` (R2-H05): a guard whose claim was
/// already consumed (e.g. the teardown trail fired for a transport death
/// before the bridge task ran) releases nothing.
struct AttachGuard {
    core: Arc<WorkerCore>,
    id: u32,
}

impl AttachGuard {
    fn new(core: Arc<WorkerCore>, id: u32) -> Self {
        Self { core, id }
    }
}

impl Drop for AttachGuard {
    fn drop(&mut self) {
        release_attach(&self.core, self.id);
    }
}

/// Release the attach reservation held by stream `id`, if any. Each
/// release path removes the stream's own bound claim and releases its
/// token via compare_exchange — a stale release for a stream that no
/// longer owns the slot (or never did) is a no-op.
fn release_attach(core: &WorkerCore, id: u32) {
    let mine = core
        .attach_claims
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&id);
    if let Some(token) = mine {
        let _ = core
            .attach_token
            .compare_exchange(token, 0, Ordering::SeqCst, Ordering::SeqCst);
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
        stop: Arc<StopSignal>,
        egress: EgressSummary,
        conditions: Arc<ConditionSink>,
        mux_streams: Arc<AtomicUsize>,
        proxy_slot: Arc<Mutex<Option<Arc<ProxyServer>>>>,
    ) -> Self {
        WorkerCore {
            vm_dir,
            phase: Mutex::new(WorkerPhase::New),
            stop_in_progress: AtomicBool::new(false),
            attach_token: AtomicU64::new(0),
            attach_pending: AtomicU64::new(0),
            attach_claims: Mutex::new(HashMap::new()),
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
            stop,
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

    /// Hand the stop to the main task. The shared latch is requested
    /// synchronously first (R2-M06/C-07): `vm.stop` must not depend on the
    /// forwarder — a QEMU exit racing its `cmd_rx` delivery classified an
    /// intentional stop as `Failed/qemu-exit`. The command is still queued
    /// so the main task's forwarder observes the request too (idempotent).
    pub fn request_stop(&self) {
        self.stop.request();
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
    /// The attach reservation is a monotonic token (R2-H05): the gate
    /// claims it with a compare_exchange (the single arbiter — a racing
    /// second attach is refused with the oracle message), parks it in
    /// `attach_pending`, and the pump's [`WorkerCore::stream_claim`] binds
    /// it to the accepted stream id.
    #[must_use]
    pub fn stream_gate(core: &Arc<WorkerCore>) -> StreamGateFn {
        let core = Arc::clone(core);
        Arc::new(move |target: &str| -> Option<String> {
            if target == ATTACH_TARGET {
                let token = NEXT_ATTACH_TOKEN.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
                if core
                    .attach_token
                    .compare_exchange(0, token, Ordering::SeqCst, Ordering::SeqCst)
                    .is_err()
                {
                    return Some(
                        "already attached (single-attach v1; detach the other client first)"
                            .to_string(),
                    );
                }
                core.attach_pending.store(token, Ordering::SeqCst);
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

    /// The accept-time claim trail (R2-H05, mirror of
    /// [`WorkerCore::stream_done`]): called by the pump once per accepted
    /// bridged stream, synchronously between OPEN_OK and the handler spawn.
    /// Binds the in-flight attach claim to the stream id (the gate has no
    /// id), so both release paths can release only their own token.
    #[must_use]
    pub fn stream_claim(core: &Arc<WorkerCore>) -> StreamClaimFn {
        let core = Arc::clone(core);
        Arc::new(move |id: u32, target: &str| {
            if target == ATTACH_TARGET {
                let token = core.attach_pending.swap(0, Ordering::SeqCst);
                if token != 0 {
                    core.attach_claims
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(id, token);
                }
            }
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
                    let _guard = AttachGuard::new(Arc::clone(&core), stream.id());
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
    /// never ran. It releases the token-level single-attach reservation
    /// made synchronously in [`WorkerCore::stream_gate`] and bound to the
    /// stream id by [`WorkerCore::stream_claim`], so a connection that
    /// dies between the gate passing and the attach bridge task being
    /// polled cannot wedge the slot for the worker's lifetime.
    ///
    /// Releasing is token-scoped (R2-H05): only the stream's own bound
    /// claim is removed, and the release happens via
    /// `compare_exchange(my_token, 0)` — a delayed `stream_done` from an
    /// old connection can never clear a newer attach reservation.
    /// `fwd:<port>` targets make no gate reservation and are ignored.
    #[must_use]
    pub fn stream_done(core: &Arc<WorkerCore>) -> StreamDoneFn {
        let core = Arc::clone(core);
        Arc::new(move |id: u32, target: &str| {
            if target == ATTACH_TARGET {
                release_attach(&core, id);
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

/// H-22 consumer-half regression suite: the single-attach slot reserved by
/// [`WorkerCore::stream_gate`] must be released by the
/// [`WorkerCore::stream_done`] teardown trail when the transport ends a
/// bridged stream — even when the attach bridge task never moved a byte —
/// and the normal path (bridge task runs, guard clears on clean end) must
/// keep working. Drives the REAL ControlServer over a Unix socket with the
/// same options `vb-workerd/src/main.rs` assembles (§4 wiring), mirroring
/// the `vb-rpc-io` end-to-end harness (hand-rolled blocking mux client,
/// fakes only — no QEMU, no live state).
#[cfg(all(test, unix))]
mod tests {
    use std::collections::VecDeque;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream as StdUnixStream;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use tokio::sync::{broadcast, mpsc, watch};
    use vb_mux::{Frame, FrameDecoder, FrameType};
    use vb_rpc::json::{self, Value};
    use vb_rpc::{RpcRequest, ServerConfig, PROTOCOL_VERSION};
    use vb_rpc_io::{ControlServer, ControlServerOptions, MethodRegistry};

    use super::{EgressSummary, WorkerCmd, WorkerCore};
    use crate::child::ChildHandle;
    use crate::conditions::ConditionSink;
    use crate::lifecycle::StopSignal;

    const ATTACH: &str = "attach";
    const CALL_TIMEOUT: Duration = Duration::from_secs(5);
    /// Effectively disables liveness pings for the (fast) test connections
    /// (mirrors `vb-rpc-io`'s NO_TICK).
    const NO_TICK: Duration = Duration::from_secs(3600);

    static SOCK_SEQ: AtomicUsize = AtomicUsize::new(0);

    fn test_dir(tag: &str) -> PathBuf {
        let n = SOCK_SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("vb-workerd-rpc-{tag}-{}-{n}", std::process::id()))
    }

    /// A [`WorkerCore`] with dummy slots: no child, no bridge, live but
    /// silent serial channels (the tests only observe the attach slot and
    /// optionally one forwarded byte), and an unheld `serial_in` receiver
    /// the caller may use to drain bridge output.
    fn test_core() -> (Arc<WorkerCore>, mpsc::Receiver<Vec<u8>>) {
        test_core_with_stop(Arc::new(StopSignal::default()))
    }

    /// [`test_core`] with an externally visible stop latch (R2-M06
    /// regression: `vm.stop` must set it synchronously).
    fn test_core_with_stop(
        stop: Arc<StopSignal>,
    ) -> (Arc<WorkerCore>, mpsc::Receiver<Vec<u8>>) {
        let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel::<WorkerCmd>();
        let (_hello_tx, hello_rx) = watch::channel(false);
        let (serial_tx, _serial_fanout) = broadcast::channel(64);
        let (serial_in, serial_out) = mpsc::channel(64);
        let core = Arc::new(WorkerCore::new(
            PathBuf::from("."),
            Arc::new(Mutex::new(None::<ChildHandle>)),
            Arc::new(Mutex::new(None)),
            hello_rx,
            serial_tx,
            serial_in,
            cmd_tx,
            stop,
            EgressSummary {
                policy: vb_model::domain::EgressPolicy::None,
                allow_count: 0,
                deny_count: 0,
                allow_all: false,
            },
            Arc::new(ConditionSink::new()),
            Arc::new(AtomicUsize::new(0)),
            Arc::new(Mutex::new(None)),
        ));
        (core, serial_out)
    }

    /// R2-M06 (C-07) regression: `vm.stop` must request the shared stop
    /// latch synchronously inside the RPC handler, right after marking
    /// the stopping phase. The pre-fix path only queued a
    /// `WorkerCmd::Stop` for the main task's forwarder — a QEMU exit
    /// racing that delivery classified an intentional stop as
    /// `Failed/qemu-exit`. Here the reply frame dropping from the server
    /// is all the interleaving there is: by the time the client sees the
    /// response, the latch must be set and a parked waiter (the main
    /// task's `stop.wait()` in the child-exit select) must resolve
    /// immediately.
    #[tokio::test]
    async fn vm_stop_requests_the_stop_signal_synchronously() {
        let stop = Arc::new(StopSignal::default());
        let (core, _serial_out) = test_core_with_stop(Arc::clone(&stop));
        let (path, _handle) = spawn_server(&core);

        let mut client = TestClient::connect(&path);
        assert!(matches!(client.hello().get("ok"), Some(Value::Bool(true))));
        let response = client.rpc_call("vm.stop", None);
        assert!(matches!(response.get("ok"), Some(Value::Bool(true))));
        assert_eq!(
            response.get("result"),
            Some(&Value::Str("stopping".to_string()))
        );
        assert!(
            stop.requested(),
            "vm.stop must set the stop latch by the time the RPC replies (C-07) — \
             pre-fix it only queued a worker command for the forwarder"
        );
        // The main task's stop wait resolves at once — no forwarder
        // hand-off stands between the RPC and the running-exit select.
        tokio::time::timeout(Duration::from_millis(200), stop.wait())
            .await
            .expect("stop.wait() must resolve immediately after vm.stop");
        let get = core.vm_get();
        assert!(
            get.get("status").unwrap().get("stopInProgress").unwrap().as_bool().unwrap(),
            "a racing vm.get must observe stopInProgress right after vm.stop"
        );
    }

    /// The §4 RPC-surface wiring mirroring `vb-workerd/src/main.rs`:
    /// [`WorkerCore::stream_gate`] + [`WorkerCore::stream_handler`] + the
    /// H-22 [`WorkerCore::stream_done`] rollback trail. The suite drives
    /// exactly these options so the regression pins the production wiring.
    fn server_opts(core: &Arc<WorkerCore>) -> ControlServerOptions {
        let config =
            ServerConfig::new(PROTOCOL_VERSION, "vb-workerd-test", std::process::id() as i64);
        let mut opts =
            ControlServerOptions::new(config, Arc::clone(core) as Arc<dyn MethodRegistry>);
        opts.stream_gate = Some(WorkerCore::stream_gate(core));
        opts.on_stream = Some(WorkerCore::stream_handler(core));
        opts.accept_claim = Some(WorkerCore::stream_claim(core));
        opts.stream_done = Some(WorkerCore::stream_done(core));
        opts.tick_interval = NO_TICK;
        opts
    }

    /// Bind `worker.sock` and start the control server; returns the socket
    /// path and the running handle.
    fn spawn_server(core: &Arc<WorkerCore>) -> (PathBuf, vb_rpc_io::ControlServerHandle) {
        let dir = test_dir("attach-slot");
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("worker.sock");
        let listener =
            tokio::net::UnixListener::bind(&path).expect("bind worker.sock");
        let handle = ControlServer::spawn(listener, server_opts(core)).expect("spawn control server");
        (path, handle)
    }

    /// Blocking guest-role mux client (the `vb-rpc-io` harness shape):
    /// HELLO on connect, even stream ids, one `attach` stream at a time.
    struct TestClient {
        sock: StdUnixStream,
        decoder: FrameDecoder,
        next_id: u32,
        pending: VecDeque<Frame>,
    }

    impl TestClient {
        fn connect(path: &Path) -> TestClient {
            let sock = StdUnixStream::connect(path).expect("client connect");
            sock.set_read_timeout(Some(CALL_TIMEOUT)).expect("read timeout");
            let mut client = TestClient {
                sock,
                decoder: FrameDecoder::new(),
                next_id: 2,
                pending: VecDeque::new(),
            };
            client.send(Frame::new(FrameType::Hello.value(), 0, b"1".to_vec()));
            client
        }

        fn send(&mut self, frame: Frame) {
            self.sock.write_all(&frame.to_bytes()).expect("write frame");
        }

        fn alloc_id(&mut self) -> u32 {
            let id = self.next_id;
            self.next_id += 2;
            id
        }

        /// One blocking socket read, decoded into frames (panics on timeout
        /// or EOF).
        fn read_frames(&mut self) -> Vec<Frame> {
            let mut buf = [0u8; 8192];
            match self.sock.read(&mut buf) {
                Ok(0) => panic!("server closed the connection"),
                Ok(n) => self.decoder.push(&buf[..n]).expect("frame decode"),
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    panic!("timed out waiting for frames");
                }
                Err(err) => panic!("client read error: {err}"),
            }
        }

        fn wait_for(&mut self, pred: impl Fn(&Frame) -> bool) -> Frame {
            loop {
                if let Some(i) = self.pending.iter().position(&pred) {
                    return self.pending.remove(i).unwrap();
                }
                let fresh = self.read_frames();
                self.pending.extend(fresh);
            }
        }

        fn open_target(&mut self, target: &str) -> u32 {
            let id = self.alloc_id();
            self.send(Frame::new(
                FrameType::Open.value(),
                id,
                target.as_bytes().to_vec(),
            ));
            id
        }

        /// `vm.hello` on a fresh `rpc` stream (the guest-role handshake;
        /// without it the server refuses every other target). No auth nonce
        /// is configured on the test server.
        fn hello(&mut self) -> Value {
            let id = self.alloc_id();
            self.send(Frame::new(FrameType::Open.value(), id, b"rpc".to_vec()));
            let mut line = RpcRequest::encode(f64::from(id), "vm.hello", Some(&Value::Obj(vec![(
                "protocolVersion".to_string(),
                Value::Number(PROTOCOL_VERSION as f64),
            )])), None);
            line.push('\n');
            self.send(Frame::new(FrameType::Data.value(), id, line.into_bytes()));
            self.send(Frame::control(FrameType::Fin.value(), id));
            let frame =
                self.wait_for(|f| f.frame_type == FrameType::Data.value() && f.stream_id == id);
            let payload = String::from_utf8_lossy(&frame.payload).into_owned();
            let response = json::parse(payload.trim()).expect("response json");
            self.send(Frame::control(FrameType::Reset.value(), id));
            response
        }

        fn expect_open_ok(&mut self, id: u32) {
            self.wait_for(|f| f.frame_type == FrameType::OpenOk.value() && f.stream_id == id);
        }

        /// One synchronous method call over a fresh `rpc` stream (response
        /// decoded from the first `Data` frame before the stream is reset).
        fn rpc_call(&mut self, method: &str, params: Option<&Value>) -> Value {
            let id = self.alloc_id();
            self.send(Frame::new(FrameType::Open.value(), id, b"rpc".to_vec()));
            let mut line = RpcRequest::encode(f64::from(id), method, params, None);
            line.push('\n');
            self.send(Frame::new(FrameType::Data.value(), id, line.into_bytes()));
            self.send(Frame::control(FrameType::Fin.value(), id));
            let frame =
                self.wait_for(|f| f.frame_type == FrameType::Data.value() && f.stream_id == id);
            let payload = String::from_utf8_lossy(&frame.payload).into_owned();
            let response = json::parse(payload.trim()).expect("response json");
            self.send(Frame::control(FrameType::Reset.value(), id));
            response
        }

        fn expect_open_fail(&mut self, id: u32) -> String {
            let frame = self
                .wait_for(|f| f.frame_type == FrameType::OpenFail.value() && f.stream_id == id);
            String::from_utf8_lossy(&frame.payload).into_owned()
        }
    }

    /// Blocking wait (server runs on its own threads, so sleeping the test
    /// thread cannot starve it) for a condition that the server sets.
    fn wait_until(cond: impl Fn() -> bool, what: &str) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !cond() {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for {what}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Whether the single-attach slot is currently reserved (R2-H05 token
    /// view: any nonzero token means a live reservation).
    fn slot_taken(core: &Arc<WorkerCore>) -> bool {
        core.attach_token.load(Ordering::SeqCst) != 0
    }

    /// (a) The H-22 consumer-side regression: an attach stream is accepted
    /// through the real ControlServer (gate passes, slot reserved), then the
    /// transport dies WITHOUT the bridge task ever moving a byte. The
    /// stream_done trail must roll the slot back, and a second attach OPEN
    /// on a fresh connection must be accepted.
    #[tokio::test]
    async fn attach_slot_released_when_transport_dies_before_bridge_runs() {
        let (core, _serial_out) = test_core();
        let (path, handle) = spawn_server(&core);

        // Client 1: handshake, then open the attach stream; the gate
        // reserves the slot.
        let mut client1 = TestClient::connect(&path);
        assert!(matches!(client1.hello().get("ok"), Some(Value::Bool(true))));
        let id1 = client1.open_target(ATTACH);
        client1.expect_open_ok(id1);
        assert!(
            slot_taken(&core),
            "gate must reserve the attach slot synchronously"
        );

        // While the first bridge holds the slot, a concurrent attach OPEN
        // is refused with the oracle's single-attach message (the gate).
        let mut probe = TestClient::connect(&path);
        assert!(matches!(probe.hello().get("ok"), Some(Value::Bool(true))));
        let probe_id = probe.open_target(ATTACH);
        let message = probe.expect_open_fail(probe_id);
        assert!(
            message.contains("already attached"),
            "single-attach refusal message: {message:?}"
        );
        drop(probe);

        // The transport side ends immediately: no DATA, no FIN, no RESET —
        // the peer just disappears. The bridge task never moves a byte.
        drop(client1);
        wait_until(
            || !slot_taken(&core),
            "attach slot release after transport death",
        );

        // Client 2: a second attach OPEN must be accepted (not refused with
        // "already attached (single-attach v1…)").
        let mut client2 = TestClient::connect(&path);
        assert!(matches!(client2.hello().get("ok"), Some(Value::Bool(true))));
        let id2 = client2.open_target(ATTACH);
        client2.expect_open_ok(id2);
        assert!(
            slot_taken(&core),
            "second attach must re-reserve the slot"
        );

        // Tear down cleanly: drop client 2, wait for the slot to drain, stop.
        drop(client2);
        wait_until(
            || !slot_taken(&core),
            "attach slot release after client 2 disconnect",
        );
        handle.shutdown(Duration::from_secs(5)).expect("clean shutdown");
    }

    /// (b) The normal path pinned: the attach bridge task runs to
    /// completion on a clean end (data flows, both sides FIN) and its
    /// [`AttachGuard`] frees the slot; the stream_done trail's idempotent
    /// second clear must not disturb anything.
    #[tokio::test]
    async fn attach_slot_guard_releases_on_clean_bridge_end() {
        let (core, mut serial_out) = test_core();
        let (path, handle) = spawn_server(&core);

        let mut client = TestClient::connect(&path);
        assert!(matches!(client.hello().get("ok"), Some(Value::Bool(true))));
        let id = client.open_target(ATTACH);
        client.expect_open_ok(id);

        // The bridge moves a byte: client -> guest serial input.
        client.send(Frame::new(FrameType::Data.value(), id, b"x".to_vec()));
        let forwarded = tokio::time::timeout(Duration::from_secs(5), serial_out.recv())
            .await
            .expect("bridge must forward the byte")
            .expect("serial_in sender must stay alive");
        assert_eq!(forwarded, b"x");

        // Clean end: the client FINs; the pump drains and reports EOF, the
        // bridge half-closes and its guard releases the slot.
        client.send(Frame::control(FrameType::Fin.value(), id));
        client.wait_for(|f| f.frame_type == FrameType::Fin.value() && f.stream_id == id);
        wait_until(
            || !slot_taken(&core),
            "attach slot release after clean bridge end",
        );

        // A second attach OPEN is accepted afterwards.
        let mut client2 = TestClient::connect(&path);
        assert!(matches!(client2.hello().get("ok"), Some(Value::Bool(true))));
        let id2 = client2.open_target(ATTACH);
        client2.expect_open_ok(id2);
        drop(client2);
        wait_until(
            || !slot_taken(&core),
            "attach slot release after client 2 disconnect",
        );
        handle.shutdown(Duration::from_secs(5)).expect("clean shutdown");
    }

    /// The factory contract: `stream_done` rolls back ONLY the attach
    /// target (the target that reserved the slot); `fwd:<port>` targets
    /// (no gate reservation) are ignored, and the clear is idempotent.
    #[test]
    fn stream_done_factory_clears_attach_slot_only_for_attach_target() {
        let (core, _serial_out) = test_core();
        let gate = WorkerCore::stream_gate(&core);
        let claim = WorkerCore::stream_claim(&core);
        let done = WorkerCore::stream_done(&core);

        // A fwd target must not touch the attach slot: reserve for a real
        // attach (gate → claim, mimicking the pump wiring), then tear down
        // a fwd stream.
        assert_eq!(gate(ATTACH), None, "attach gate must pass");
        claim(1, ATTACH);
        assert!(slot_taken(&core), "claim must bind the reservation");
        done(1, "fwd:2222");
        assert!(slot_taken(&core), "fwd teardown must not clear the attach slot");

        // …the attach target must, and clearing twice is harmless.
        done(1, ATTACH);
        assert!(!slot_taken(&core));
        done(3, ATTACH);
        assert!(!slot_taken(&core));
    }

    /// R2-H05 regression: releasing is token-scoped — a stale `stream_done`
    /// from an old attach stream must never clear a newer reservation (the
    /// old `store(false)` let Client 1's delayed teardown strip Client 2's
    /// live lock, admitting a third concurrent attach).
    #[test]
    fn stale_stream_done_never_clears_newer_attach_reservation() {
        let (core, _serial_out) = test_core();
        let gate = WorkerCore::stream_gate(&core);
        let claim = WorkerCore::stream_claim(&core);
        let done = WorkerCore::stream_done(&core);

        // Client 1 attaches: the gate claims a token, the accept path binds
        // it to stream id 1.
        assert_eq!(gate(ATTACH), None, "client 1 attach gate must pass");
        claim(1, ATTACH);
        assert!(slot_taken(&core));

        // Client 1's stream ends cleanly: the teardown trail releases its
        // claim and the slot frees.
        done(1, ATTACH);
        assert!(!slot_taken(&core));

        // Client 2 attaches: a NEW monotonic token bound to stream id 2.
        assert_eq!(gate(ATTACH), None, "client 2 attach gate must pass");
        claim(2, ATTACH);
        assert!(slot_taken(&core));
        let client2_token = core.attach_token.load(Ordering::SeqCst);

        // Client 1's stale releases — a delayed stream_done for its old id,
        // plus a replayed id that never had a claim — must NOT clear
        // client 2's reservation: they hold a different token.
        done(1, ATTACH);
        done(99, ATTACH);
        assert!(slot_taken(&core), "stale release must not clear client 2");
        assert_eq!(
            core.attach_token.load(Ordering::SeqCst),
            client2_token,
            "client 2's token must be untouched"
        );

        // Even a second identical stream_done for client 2's own stream is
        // a no-op once the claim was consumed, and the next attach is free.
        done(2, ATTACH);
        done(2, ATTACH);
        assert!(!slot_taken(&core));
        assert_eq!(gate(ATTACH), None, "slot must be re-claimable");
        claim(3, ATTACH); // drain the in-flight claim for hygiene
        done(3, ATTACH);
    }
}
