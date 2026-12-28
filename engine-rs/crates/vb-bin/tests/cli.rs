//! End-to-end CLI tests: the whole `run()` pipeline against temp-dir
//! registry fixtures and a fake worker serving the real mux-framed control
//! protocol over `worker.sock` (the same `vb-rpc-io` `ControlServer` the
//! native workerd runs, so the tests exercise the production transport).
//! No QEMU, no workerd, no guest — the fake `Spawn` records the launch
//! intent and serves the RPC contract in-process.

#![cfg(unix)]

use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use vb_bin::cli::Effects;
use vb_bin::envio::{MapEnv, SystemClock};
use vb_bin::mux_transport::MuxConnector;
use vb_bin::transport::bridge_socket_with;
use vb_bin::{run, RunOutput};
use vb_arbitrate::HostProbe;
use vb_client::client::read_worker_nonce;
use vb_client::spawn::{Spawn, SpawnRequest, SpawnedWorker};
use vb_client::transport::{ConnectRequest, Connector};
use vb_client::{ConnectOptions, VmClient};
use vb_rpc::json::{parse, Value};
use vb_rpc::session::MethodHandler;
use vb_rpc::ServerConfig;
use vb_rpc_io::{ControlServer, ControlServerOptions, FnRegistry};

const NONCE: &str = "test-nonce";
/// A sha256-hex-shaped base hash (the registry's hash-shape gate).
const BASE_HASH: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

// ---- fixtures ----

struct Fix {
    root: PathBuf,
}

impl Fix {
    fn new(tag: &str) -> Fix {
        // Unique per Fix: tests in one binary share a pid and run on parallel
        // threads, so tag+pid alone lets same-tag fixtures delete each other's
        // tree mid-run (flaky base-gate failures).
        static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("vb-bin-{}-{}-{}", tag, std::process::id(), n));
        let _ = std::fs::remove_dir_all(&root);
        for dir in ["state/vms", "state/bases", "runtime", "images", "resources"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        Fix { root }
    }

    fn state_dir(&self) -> PathBuf {
        self.root.join("state")
    }

    fn runtime_dir(&self) -> PathBuf {
        self.root.join("runtime")
    }

    fn images_dir(&self) -> PathBuf {
        self.root.join("images")
    }

    fn vm_dir(&self, id: &str) -> PathBuf {
        self.state_dir().join("vms").join(id)
    }

    fn vm_runtime_dir(&self, id: &str) -> PathBuf {
        self.runtime_dir().join(id)
    }

    /// A registered VM: meta.json, boot marker "never" (plain `stopped`),
    /// and a complete, attestable content-addressed base so the start
    /// base-gate passes (H-30: the gate requires all three staged files
    /// plus a self-attesting `base-manifest.json`).
    fn vm(&self, id: &str, workspace: &str, spec: &str) {
        let dir = self.vm_dir(id);
        std::fs::create_dir_all(&dir).unwrap();
        // JSON-escape the workspace path (Windows `C:\…` — a raw `\` is an
        // invalid JSON escape → `parse_meta` fails closed); the fixture
        // value is byte-identical after parsing on every platform.
        let workspace = workspace.replace('\\', "\\\\").replace('"', "\\\"");
        std::fs::write(
            dir.join("meta.json"),
            format!(
                "{{\"schemaVersion\":1,\"id\":\"{id}\",\"name\":\"{id}\",\
                 \"created\":\"2026-01-01T00:00:00Z\",\"baseHash\":\"{BASE_HASH}\",\
                 \"guest\":\"x86_64\",\"workspaceDir\":\"{workspace}\",\
                 \"generation\":\"gen-1\",\"workspaceMb\":1024,\"spec\":{spec}}}"
            ),
        )
        .unwrap();
        std::fs::write(dir.join("boot-generation"), "never").unwrap();
        let base = self.state_dir().join("bases").join(BASE_HASH);
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(base.join("root.qcow2"), "fake-base").unwrap();
        std::fs::write(base.join("vmlinuz.bin"), "fake-kernel").unwrap();
        std::fs::write(base.join("initramfs.bin"), "fake-initramfs").unwrap();
        std::fs::write(
            base.join("base-manifest.json"),
            format!("{{\"hash\":\"{BASE_HASH}\"}}"),
        )
        .unwrap();
    }

    /// Like [`Fix::vm`] but without the base image on disk (exit-2 fixture).
    fn vm_without_base(&self, id: &str, workspace: &str) {
        self.vm(id, workspace, "null");
        std::fs::remove_dir_all(self.state_dir().join("bases").join(BASE_HASH)).unwrap();
    }

    /// A live worker pidfile (this test process' pid is alive by definition).
    fn mark_running(&self, id: &str) {
        let dir = self.vm_runtime_dir(id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("worker.pid"),
            format!("{{\"pid\":{},\"nonce\":\"{NONCE}\"}}", std::process::id()),
        )
        .unwrap();
    }

    fn write(&self, rel: &str, text: &str) -> PathBuf {
        let path = self.root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        path
    }

    fn env(&self) -> MapEnv {
        MapEnv {
            vars: vec![
                ("HOME".to_string(), self.root.display().to_string()),
                (
                    "VALENCEBOX_STATE_DIR".to_string(),
                    self.state_dir().display().to_string(),
                ),
                (
                    "VALENCEBOX_RUNTIME_DIR".to_string(),
                    self.runtime_dir().display().to_string(),
                ),
                (
                    "VALENCEBOX_IMAGES_ROOT".to_string(),
                    self.images_dir().display().to_string(),
                ),
                (
                    "VALENCEBOX_RESOURCES_ROOT".to_string(),
                    self.root.join("resources").display().to_string(),
                ),
                ("VALENCEBOX_WORKERD".to_string(), "/bin/true".to_string()),
            ],
            stdin_tty: false,
            exec_path: "/usr/local/bin/vb".to_string(),
        }
    }
}

impl Drop for Fix {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

// ---- fake worker ----

/// Spawn recorder + in-process RPC server. `spawn` records the workerd
/// binary and its argv, writes a pidfile (nonce `test-nonce`, this process'
/// pid) and binds `worker.sock` in the runtime dir the argv names, serving
/// the frozen `vm.hello/get/start/stop` contract through the production
/// `vb-rpc-io` control server (mux-framed, nonce-authenticated).
#[derive(Clone)]
struct FakeSpawn {
    inner: Arc<Inner>,
}

struct Inner {
    /// (worker_binary, argv) per recorded spawn.
    calls: Mutex<Vec<(String, Vec<String>)>>,
    /// State string the fake wraps into its `vm.get` VmStatus object.
    get_state: String,
    /// When set, a raw VmStatus JSON object served on `vm.get` verbatim
    /// (overrides `get_state`) — for reason/failure/exitCode fixtures.
    get_status: Option<String>,
    /// `vm.hello` answers `protocol-mismatch` instead of accepting.
    mismatch: AtomicBool,
    /// `vm.stop` answers but the worker stays up (stop-timeout fixture).
    stop_sticks: bool,
    worker_up: Arc<AtomicBool>,
}

impl FakeSpawn {
    fn new(get_state: &str) -> FakeSpawn {
        FakeSpawn {
            inner: Arc::new(Inner {
                calls: Mutex::new(Vec::new()),
                get_state: get_state.to_string(),
                get_status: None,
                mismatch: AtomicBool::new(false),
                stop_sticks: false,
                worker_up: Arc::new(AtomicBool::new(true)),
            }),
        }
    }

    /// Serve a full VmStatus object (verbatim JSON) on `vm.get`.
    fn with_vm_status(status_json: &str) -> FakeSpawn {
        FakeSpawn {
            inner: Arc::new(Inner {
                calls: Mutex::new(Vec::new()),
                get_state: "running".to_string(),
                get_status: Some(status_json.to_string()),
                mismatch: AtomicBool::new(false),
                stop_sticks: false,
                worker_up: Arc::new(AtomicBool::new(true)),
            }),
        }
    }

    /// `vm.stop` is accepted but the worker never exits: the CLI must exhaust
    /// its grace window and record stop uncertainty (M6-R1 fixture).
    fn sticky_stop() -> FakeSpawn {
        FakeSpawn {
            inner: Arc::new(Inner {
                calls: Mutex::new(Vec::new()),
                get_state: "running".to_string(),
                get_status: None,
                mismatch: AtomicBool::new(false),
                stop_sticks: true,
                worker_up: Arc::new(AtomicBool::new(true)),
            }),
        }
    }

    fn with_mismatch(self) -> FakeSpawn {
        self.inner.mismatch.store(true, Ordering::SeqCst);
        self
    }

    fn calls(&self) -> Vec<Vec<String>> {
        self.inner
            .calls
            .lock()
            .unwrap()
            .iter()
            .map(|(_, argv)| argv.clone())
            .collect()
    }

    fn worker_binaries(&self) -> Vec<String> {
        self.inner
            .calls
            .lock()
            .unwrap()
            .iter()
            .map(|(binary, _)| binary.clone())
            .collect()
    }
}

impl Spawn for FakeSpawn {
    fn spawn(&self, req: &SpawnRequest<'_>) -> Result<SpawnedWorker, String> {
        self.inner
            .calls
            .lock()
            .unwrap()
            .push((req.worker_binary.to_string(), req.argv.to_vec()));
        let runtime_dir = req
            .argv
            .iter()
            .position(|a| a == "--runtime-dir")
            .and_then(|i| req.argv.get(i + 1))
            .cloned()
            .ok_or("fake spawn: argv has no --runtime-dir")?;
        std::fs::create_dir_all(&runtime_dir).map_err(|e| e.to_string())?;
        std::fs::write(
            format!("{runtime_dir}/worker.pid"),
            format!("{{\"pid\":{},\"nonce\":\"{NONCE}\"}}", std::process::id()),
        )
        .map_err(|e| e.to_string())?;
        let inner = self.inner.clone();
        let thread_dir = runtime_dir.clone();
        std::thread::spawn(move || serve_worker(&thread_dir, &inner));
        Ok(SpawnedWorker {
            pid: std::process::id(),
            log_file: format!("{runtime_dir}/worker.log"),
        })
    }

    fn read_pidfile(&self, runtime_dir: &str) -> Option<String> {
        std::fs::read_to_string(format!("{runtime_dir}/worker.pid")).ok()
    }

    fn log_tail(&self, _log_file: &str, _lines: usize) -> String {
        "(fake log)".to_string()
    }
}

fn serve_worker(runtime_dir: &str, inner: &Inner) {
    let sock = Path::new(runtime_dir).join("worker.sock");
    let _ = std::fs::remove_file(&sock);
    // Binding a tokio listener needs a runtime; the ControlServer moves the
    // fd onto its own accept thread's runtime internally.
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return;
    };
    runtime.block_on(async {
        let Ok(listener) = tokio::net::UnixListener::bind(&sock) else {
            return;
        };
        // Protocol 0 makes the server answer `vm.hello` with the frozen
        // protocol-mismatch refusal (the mismatch fixture).
        let protocol = if inner.mismatch.load(Ordering::SeqCst) {
            0
        } else {
            vb_rpc::PROTOCOL_VERSION
        };
        let config = ServerConfig::new(protocol, "fake", 4242).with_auth_nonce(NONCE);
        let registry = FnRegistry::new()
            .with("vm.get", get_handler(inner))
            .with("vm.start", start_handler())
            .with("vm.stop", stop_handler(inner, runtime_dir.to_string()));
        let Ok(handle) = ControlServer::spawn(
            listener,
            ControlServerOptions::new(config, Arc::new(registry)),
        ) else {
            return;
        };
        while inner.worker_up.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = handle.shutdown(Duration::from_secs(2));
    });
    let _ = std::fs::remove_file(&sock);
}

fn obj(fields: Vec<(&str, Value)>) -> Value {
    Value::Obj(
        fields
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
    )
}

fn get_handler(inner: &Inner) -> MethodHandler {
    let get_state = inner.get_state.clone();
    let get_status = inner.get_status.clone();
    Arc::new(move |_params, _session| {
        // Oracle shape: `state` is the deriveState VmStatus object.
        let status_obj = match &get_status {
            Some(raw) => parse(raw).unwrap_or(Value::Null),
            None => obj(vec![("state", Value::Str(get_state.clone()))]),
        };
        Ok(obj(vec![("state", status_obj), ("status", obj(vec![]))]))
    })
}

fn start_handler() -> MethodHandler {
    Arc::new(|_params, _session| Ok(Value::Str("starting".to_string())))
}

fn stop_handler(inner: &Inner, runtime_dir: String) -> MethodHandler {
    let worker_up = Arc::clone(&inner.worker_up);
    let stop_sticks = inner.stop_sticks;
    Arc::new(move |_params, _session| {
        if stop_sticks {
            // M6-R1 stop-timeout fixture: the worker accepts the stop but
            // never goes away, so the CLI must exhaust its grace window.
            return Ok(Value::Str("stopping".to_string()));
        }
        // The worker shutting down: pidfile gone, listener drains.
        let _ = std::fs::remove_file(format!("{runtime_dir}/worker.pid"));
        worker_up.store(false, Ordering::SeqCst);
        Ok(Value::Str("stopping".to_string()))
    })
}

// ---- harness ----

fn run_with(env: &MapEnv, spawn: &FakeSpawn, argv: &[&str]) -> RunOutput {
    static CONNECTOR: MuxConnector = MuxConnector;
    static CLOCK: SystemClock = SystemClock;
    let effects = Effects {
        connector: &CONNECTOR,
        spawn,
        clock: &CLOCK,
        probe: &vb_arbitrate::DEFAULT_HOST_PROBE,
    };
    let owned: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
    run(&owned, env, &effects)
}

/// Clock whose `now_ms` jumps 20 s per call and whose sleeps are instant:
/// drives the stop-grace timeout path without real waiting.
struct FastClock(AtomicUsize);

impl FastClock {
    fn new() -> FastClock {
        FastClock(AtomicUsize::new(1_000_000))
    }
}

impl vb_client::Clock for FastClock {
    fn now_ms(&self) -> u64 {
        self.0.fetch_add(20_000, Ordering::SeqCst) as u64
    }
    fn sleep_ms(&self, _ms: u64) {}
}

fn run_with_clock(env: &MapEnv, spawn: &FakeSpawn, clock: &FastClock, argv: &[&str]) -> RunOutput {
    static CONNECTOR: MuxConnector = MuxConnector;
    let effects = Effects {
        connector: &CONNECTOR,
        spawn,
        clock,
        probe: &vb_arbitrate::DEFAULT_HOST_PROBE,
    };
    let owned: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
    run(&owned, env, &effects)
}

/// `run_with` with an injected host probe (M4: pins the free-disk exit 3 and
/// the memory-overcommit warning deterministically).
fn run_with_probe(env: &MapEnv, spawn: &FakeSpawn, probe: &dyn HostProbe, argv: &[&str]) -> RunOutput {
    static CONNECTOR: MuxConnector = MuxConnector;
    static CLOCK: SystemClock = SystemClock;
    let effects = Effects {
        connector: &CONNECTOR,
        spawn,
        clock: &CLOCK,
        probe,
    };
    let owned: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
    run(&owned, env, &effects)
}

/// Fixed-number host probe for the M4 arbitration legs.
#[derive(Clone, Copy)]
struct FixedProbe {
    free_bytes: u64,
    total_mem_mb: i64,
}

impl HostProbe for FixedProbe {
    fn free_bytes(&self, _at_path: &std::path::Path) -> u64 {
        self.free_bytes
    }
    fn total_mem_mb(&self) -> i64 {
        self.total_mem_mb
    }
}

fn simple(argv: &[&str]) -> (Fix, RunOutput) {
    let fx = Fix::new(argv.first().copied().unwrap_or("cmd"));
    let spawn = FakeSpawn::new("running");
    let out = run_with(&fx.env(), &spawn, argv);
    (fx, out)
}

// ---- ls ----

#[test]
fn ls_empty_prints_hint() {
    let (_fx, out) = simple(&["ls"]);
    assert_eq!(out.code, 0);
    assert_eq!(out.stdout, "no vms — create one: vb create <id> --workspace <dir>\n");
}

#[test]
fn ls_lists_columns_from_meta_and_derived_state() {
    let fx = Fix::new("ls");
    let ws = fx.root.join("ws").display().to_string();
    fx.vm(
        "demo",
        &ws,
        "{\"egress\":{\"policy\":\"allowlist\",\"allowHosts\":[\"pypi.org\"]},\"memMb\":2048,\"smp\":2}",
    );
    fx.mark_running("demo");
    let spawn = FakeSpawn::new("running");
    let out = run_with(&fx.env(), &spawn, &["ls"]);
    assert_eq!(out.code, 0, "stderr: {}", out.stderr);
    assert!(
        out.stdout.contains("demo\tstarting\tallowlist(1)\t2048MiB/2cpu\t"),
        "stdout: {out:?}",
    );
    assert!(out.stdout.contains(&ws));
}

#[test]
fn ls_upgrades_state_from_live_worker() {
    let fx = Fix::new("ls-live");
    let ws = fx.root.join("ws").display().to_string();
    fx.vm("demo", &ws, "null");
    let spawn = FakeSpawn::new("running");
    // Start the fake worker (writes pidfile + binds the socket), then ls.
    let started = run_with(&fx.env(), &spawn, &["start", "demo"]);
    assert_eq!(started.code, 0, "stderr: {}", started.stderr);
    let out = run_with(&fx.env(), &spawn, &["ls"]);
    assert_eq!(out.code, 0);
    assert!(out.stdout.contains("demo\trunning\t"), "stdout: {out:?}");
}

// ---- exit-code matrix ----

#[test]
fn unknown_verb_exits_1_via_parse() {
    let (_fx, out) = simple(&["frobnicate"]);
    // vb-cli maps unknown verbs to the generic error code (usage hint).
    assert_eq!(out.code, 1);
    assert!(out.stderr.starts_with("error: "));
}

#[test]
fn start_missing_vm_exits_1() {
    let (_fx, out) = simple(&["start", "ghost"]);
    assert_eq!(out.code, 1);
    assert!(out.stderr.contains("cannot start 'ghost'"), "stderr: {out:?}");
}

#[test]
fn start_base_mismatch_exits_2() {
    let fx = Fix::new("exit2");
    let ws = fx.root.join("ws").display().to_string();
    fx.vm_without_base("demo", &ws);
    let spawn = FakeSpawn::new("running");
    let out = run_with(&fx.env(), &spawn, &["start", "demo"]);
    assert_eq!(out.code, 2);
    assert!(out.stderr.contains("base image check failed"), "stderr: {out:?}");
    assert!(spawn.calls().is_empty(), "must not spawn on refusal");
}

#[test]
fn create_workspace_conflict_exits_4() {
    let fx = Fix::new("exit4");
    let ws = fx.root.join("ws").display().to_string();
    fx.vm("demo", &ws, "null");
    let spawn = FakeSpawn::new("running");
    let out = run_with(&fx.env(), &spawn, &["create", "other", "--workspace", &ws, "--yes"]);
    assert_eq!(out.code, 4);
    assert!(out.stderr.contains("workspace"), "stderr: {out:?}");
}

#[cfg(unix)]
#[test]
fn create_workspace_conflict_through_symlink_exits_4() {
    // H-24: uniqueness must canonicalize like the oracle (realpath of the
    // deepest existing ancestor + re-append the missing tail). A symlinked
    // workspace root with a nested subdir is an equal/nested conflict even
    // though the raw strings share no prefix.
    let fx = Fix::new("exit4-symlink");
    let real = fx.root.join("real-ws");
    std::fs::create_dir_all(&real).unwrap();
    let link = fx.root.join("link-ws");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let ws = real.display().to_string();
    fx.vm("demo", &ws, "null");
    let nested = link.join("sub").display().to_string();
    let spawn = FakeSpawn::new("running");
    let out = run_with(
        &fx.env(),
        &spawn,
        &["create", "other", "--workspace", &nested, "--yes"],
    );
    assert_eq!(out.code, 4, "stderr: {}", out.stderr);
    assert!(out.stderr.contains("workspace"), "stderr: {out:?}");
}

#[test]
fn start_already_running_exits_5() {
    let fx = Fix::new("exit5");
    let ws = fx.root.join("ws").display().to_string();
    fx.vm("demo", &ws, "null");
    fx.mark_running("demo");
    let spawn = FakeSpawn::new("running");
    let out = run_with(&fx.env(), &spawn, &["start", "demo"]);
    assert_eq!(out.code, 5);
    assert!(out.stderr.contains("is already"), "stderr: {out:?}");
}

#[test]
fn start_refuses_below_disk_floor_exit_3() {
    // H-25: the disk-floor refusal must happen pre-spawn (oracle `verbStart`
    // `runArbitration`), not as a slow `WorkerDidNotComeUp` exit-1 timeout
    // after the worker was already launched.
    let fx = Fix::new("start-diskfloor");
    let ws = fx.root.join("ws").display().to_string();
    fx.vm("demo", &ws, "null");
    let spawn = FakeSpawn::new("running");
    let probe = FixedProbe {
        free_bytes: 0,
        total_mem_mb: 64 * 1024,
    };
    let out = run_with_probe(&fx.env(), &spawn, &probe, &["start", "demo"]);
    assert_eq!(out.code, 3, "stderr: {}", out.stderr);
    assert!(out.stderr.contains("insufficient free disk"), "stderr: {out:?}");
    assert!(spawn.calls().is_empty(), "must not spawn the worker on refusal");
}

#[test]
fn start_refuses_workspace_conflict_exit_4() {
    // H-25: a workspace conflict that exists at start time (registry mutated
    // outside `vb create`) must refuse with exit 4 pre-spawn.
    let fx = Fix::new("start-wsconflict");
    let ws = fx.root.join("ws").display().to_string();
    let nested = fx.root.join("ws").join("nested").display().to_string();
    fx.vm("demo", &ws, "null");
    fx.vm("other", &nested, "null");
    let spawn = FakeSpawn::new("running");
    let out = run_with(&fx.env(), &spawn, &["start", "demo"]);
    assert_eq!(out.code, 4, "stderr: {}", out.stderr);
    assert!(out.stderr.contains("workspace"), "stderr: {out:?}");
    assert!(spawn.calls().is_empty(), "must not spawn the worker on refusal");
}

#[test]
fn start_memory_overcommit_never_refuses() {
    // H-25: the memory-overcommit leg of the pre-spawn arbitration is a
    // warning, never a refusal — the start still spawns. (The `warning: …`
    // line itself rides the process stderr via `eprintln!`, which
    // `RunOutput` does not capture; `tests/start_arbitration.rs` pins it
    // end-to-end against the compiled binary.)
    let fx = Fix::new("start-memwarn");
    let ws = fx.root.join("ws").display().to_string();
    fx.vm("demo", &ws, r#"{"memMb":4096}"#);
    let spawn = FakeSpawn::new("starting");
    let probe = FixedProbe {
        // Disk: 2 TiB free (≫ 10 GiB floor) — the disk leg must PASS.
        free_bytes: 2 * 1024 * 1024 * 1024 * 1024,
        // RAM: 64 MiB vs the 4096 MiB spec → overcommit warning.
        total_mem_mb: 64,
    };
    let out = run_with_probe(&fx.env(), &spawn, &probe, &["start", "demo"]);
    assert_eq!(out.code, 0, "overcommit must not refuse: {out:?}");
    assert_eq!(spawn.calls().len(), 1, "the start still spawns");
}

#[test]
fn protocol_mismatch_exits_6() {
    let fx = Fix::new("exit6");
    let ws = fx.root.join("ws").display().to_string();
    fx.vm("demo", &ws, "null");
    let spawn = FakeSpawn::new("running").with_mismatch();
    let out = run_with(&fx.env(), &spawn, &["start", "demo"]);
    assert_eq!(out.code, 6);
    assert!(out.stderr.contains("protocol"), "stderr: {out:?}");
}

#[test]
fn stop_noop_is_exit_0() {
    let fx = Fix::new("stop-noop");
    let ws = fx.root.join("ws").display().to_string();
    fx.vm("demo", &ws, "null");
    let spawn = FakeSpawn::new("running");
    let out = run_with(&fx.env(), &spawn, &["stop", "demo"]);
    assert_eq!(out.code, 0);
    assert_eq!(out.stdout, "vm 'demo' not running (no-op)\n");
    // Unknown ids keep the no-op contract (the oracle never consults the
    // registry before the connect attempt). Invalid ids are rejected earlier,
    // at parse time (pinned `invalid vm id` contract).
    let out = run_with(&fx.env(), &spawn, &["stop", "ghost"]);
    assert_eq!(out.code, 0, "stderr: {}", out.stderr);
    assert_eq!(out.stdout, "vm 'ghost' not running (no-op)\n");
}

// ---- start / stop lifecycle ----

#[test]
fn start_prints_launch_intent_and_spawns_worker() {
    let fx = Fix::new("start");
    let ws = fx.root.join("ws").display().to_string();
    fx.vm("demo", &ws, "null");
    let spawn = FakeSpawn::new("starting");
    let out = run_with(&fx.env(), &spawn, &["start", "demo"]);
    assert_eq!(out.code, 0, "stderr: {}", out.stderr);
    assert!(
        out.stdout
            .starts_with("vm 'demo' starting — worker started (op="),
        "stdout: {out:?}"
    );
    assert!(out.stdout.contains("poll with 'vb ls')"));
    let calls = spawn.calls();
    assert_eq!(calls.len(), 1);
    let argv = &calls[0];
    assert_eq!(argv[0], "--vm-id", "native workerd takes flags, no script path");
    assert!(argv.contains(&"demo".to_string()));
    assert_eq!(
        spawn.worker_binaries(),
        vec!["/bin/true".to_string()],
        "workerd binary from the VALENCEBOX_WORKERD override"
    );
    // host-config.json was written for the worker.
    assert!(fx.vm_runtime_dir("demo").join("host-config.json").exists());
}

#[test]
fn start_renders_failed_status_detail() {
    // The worker's VmStatus detail must reach the one-liner (oracle
    // `verbStart` prints `stateLine(g.state)`): failure kind + exit code
    // render as `failed(qemu-exit code=1)`, not the bare state.
    let fx = Fix::new("start-failed");
    let ws = fx.root.join("ws").display().to_string();
    fx.vm("demo", &ws, "null");
    let spawn = FakeSpawn::with_vm_status(
        r#"{"state":"failed","failure":"qemu-exit","exitCode":1}"#,
    );
    let out = run_with(&fx.env(), &spawn, &["start", "demo"]);
    assert_eq!(out.code, 0, "stderr: {}", out.stderr);
    assert!(
        out.stdout.starts_with("vm 'demo' failed(qemu-exit code=1) — worker started"),
        "stdout: {out:?}"
    );
}

#[test]
fn ls_renders_stopped_status_with_reason() {
    // Oracle `verbLs` renders `stateLine(g.state)`: a stopped VmStatus with
    // a recorded reason prints `stopped(user-stop)`.
    let fx = Fix::new("ls-reason");
    let ws = fx.root.join("ws").display().to_string();
    fx.vm("demo", &ws, "null");
    let spawn =
        FakeSpawn::with_vm_status(r#"{"state":"stopped","reason":"user-stop"}"#);
    // Start first so the fake worker's socket exists for the ls probe.
    let started = run_with(&fx.env(), &spawn, &["start", "demo"]);
    assert_eq!(started.code, 0, "stderr: {}", started.stderr);
    let out = run_with(&fx.env(), &spawn, &["ls"]);
    assert_eq!(out.code, 0, "stderr: {}", out.stderr);
    assert!(
        out.stdout.contains("demo\tstopped(user-stop)\t"),
        "stdout: {out:?}"
    );
}

#[test]
fn stop_lifecycle_through_fake_worker() {
    let fx = Fix::new("stop");
    let ws = fx.root.join("ws").display().to_string();
    fx.vm("demo", &ws, "null");
    let spawn = FakeSpawn::new("running");
    let started = run_with(&fx.env(), &spawn, &["start", "demo"]);
    assert_eq!(started.code, 0, "stderr: {}", started.stderr);
    let out = run_with(&fx.env(), &spawn, &["stop", "demo"]);
    assert_eq!(out.code, 0, "stderr: {}", out.stderr);
    assert!(out.stdout.starts_with("vm 'demo' stopped"), "stdout: {out:?}");
    assert!(!fx.vm_runtime_dir("demo").join("worker.pid").exists());
}

// ---- M6-R1: destructive-op sync gate ----

fn write_last_exit(fx: &Fix, id: &str, json: &str) {
    let dir = fx.vm_dir(id).join("state");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("last-exit"), json).unwrap();
}

#[test]
fn rm_refuses_when_stop_uncertainty_recorded() {
    let fx = Fix::new("rm-uncertain");
    let ws = fx.root.join("ws").display().to_string();
    fx.vm("demo", &ws, "null");
    vb_bin::uncertain::record(
        &fx.vm_dir("demo"),
        "stop grace window expired",
        "2026-12-24T00:00:00Z",
    )
    .unwrap();
    let spawn = FakeSpawn::new("running");
    let out = run_with(&fx.env(), &spawn, &["rm", "demo", "--yes"]);
    assert_eq!(out.code, 1, "stdout: {out:?}");
    assert!(
        out.stderr.contains("final guest-edit sync is unconfirmed"),
        "stderr: {out:?}"
    );
    assert!(fx.vm_dir("demo").exists(), "VM dir must be preserved");
}

#[test]
fn rm_force_after_uncertain_sync_deletes() {
    let fx = Fix::new("rm-uncertain-force");
    let ws = fx.root.join("ws").display().to_string();
    fx.vm("demo", &ws, "null");
    vb_bin::uncertain::record(
        &fx.vm_dir("demo"),
        "the worker died without a clean stop",
        "2026-12-24T00:00:00Z",
    )
    .unwrap();
    let spawn = FakeSpawn::new("running");
    let out = run_with(&fx.env(), &spawn, &["rm", "demo", "--yes", "--force-after-uncertain-sync"]);
    assert_eq!(out.code, 0, "stderr: {}", out.stderr);
    assert!(!fx.vm_dir("demo").exists());
}

#[test]
fn rm_refuses_after_failed_last_exit() {
    let fx = Fix::new("rm-failed");
    let ws = fx.root.join("ws").display().to_string();
    fx.vm("demo", &ws, "null");
    write_last_exit(
        &fx,
        "demo",
        r#"{"kind":"failed","failure":"qemu-exit","exitCode":1,"at":"2026-12-24T00:00:00Z"}"#,
    );
    let spawn = FakeSpawn::new("running");
    let out = run_with(&fx.env(), &spawn, &["rm", "demo", "--yes"]);
    assert_eq!(out.code, 1, "stdout: {out:?}");
    assert!(
        out.stderr.contains("the last worker run failed"),
        "stderr: {out:?}"
    );
    assert!(fx.vm_dir("demo").exists(), "VM dir must be preserved");
}

#[test]
fn rm_refuses_after_unclean_stopped_last_exit() {
    let fx = Fix::new("rm-crash");
    let ws = fx.root.join("ws").display().to_string();
    fx.vm("demo", &ws, "null");
    write_last_exit(
        &fx,
        "demo",
        r#"{"kind":"stopped","reason":"worker-crash","at":"2026-12-24T00:00:00Z"}"#,
    );
    let spawn = FakeSpawn::new("running");
    let out = run_with(&fx.env(), &spawn, &["rm", "demo", "--yes"]);
    assert_eq!(out.code, 1, "stdout: {out:?}");
    assert!(
        out.stderr.contains("the worker died without a clean stop"),
        "stderr: {out:?}"
    );
}

#[test]
fn stop_timeout_records_uncertainty() {
    let fx = Fix::new("stop-timeout");
    let ws = fx.root.join("ws").display().to_string();
    fx.vm("demo", &ws, "null");
    let spawn = FakeSpawn::sticky_stop();
    let started = run_with(&fx.env(), &spawn, &["start", "demo"]);
    assert_eq!(started.code, 0, "stderr: {}", started.stderr);
    let clock = FastClock::new();
    let out = run_with_clock(&fx.env(), &spawn, &clock, &["stop", "demo"]);
    assert_eq!(out.code, 1, "stdout: {out:?}");
    assert!(
        // The fake worker has no live QEMU process, so the derived state is
        // `starting`; the point is that any non-terminal state times out.
        out.stderr.contains("still starting after stop grace window"),
        "stderr: {out:?}"
    );
    assert!(
        vb_bin::uncertain::read(&fx.vm_dir("demo")).is_some(),
        "stop timeout must record stop uncertainty"
    );
}

#[test]
fn clean_stop_clears_uncertainty_marker() {
    let fx = Fix::new("stop-clear");
    let ws = fx.root.join("ws").display().to_string();
    fx.vm("demo", &ws, "null");
    let spawn = FakeSpawn::new("running");
    let started = run_with(&fx.env(), &spawn, &["start", "demo"]);
    assert_eq!(started.code, 0, "stderr: {}", started.stderr);
    vb_bin::uncertain::record(
        &fx.vm_dir("demo"),
        "stop grace window expired",
        "2026-12-24T00:00:00Z",
    )
    .unwrap();
    let out = run_with(&fx.env(), &spawn, &["stop", "demo"]);
    assert_eq!(out.code, 0, "stderr: {}", out.stderr);
    assert!(
        vb_bin::uncertain::read(&fx.vm_dir("demo")).is_none(),
        "a clean stop must clear the marker"
    );
}

// ---- attach ----

#[test]
fn attach_refuses_when_not_running() {
    // Oracle `verbAttach`: `connectVm` fails on a dead worker socket →
    // the transport's "no worker … (not running)" message, exit 1.
    let fx = Fix::new("attach-gate");
    let ws = fx.root.join("ws").display().to_string();
    fx.vm("demo", &ws, "null");
    let out = run_with(&fx.env(), &FakeSpawn::new("running"), &["attach", "demo"]);
    assert_eq!(out.code, 1);
    assert!(out.stderr.contains("not running"), "stderr: {out:?}");
}

// ---- ssh ----

#[test]
fn ssh_refuses_when_not_running() {
    let fx = Fix::new("ssh-gate");
    let ws = fx.root.join("ws").display().to_string();
    fx.vm("demo", &ws, "null");
    let spawn = FakeSpawn::new("running");
    let out = run_with(&fx.env(), &spawn, &["ssh", "demo"]);
    assert_eq!(out.code, 1);
    assert!(out.stderr.contains("start it first"), "stderr: {out:?}");
}

#[test]
fn ssh_requires_debug_key() {
    let fx = Fix::new("ssh-key");
    let ws = fx.root.join("ws").display().to_string();
    fx.vm("demo", &ws, "null");
    fx.mark_running("demo");
    let spawn = FakeSpawn::new("running");
    let out = run_with(&fx.env(), &spawn, &["ssh", "demo"]);
    assert_eq!(out.code, 1);
    assert!(out.stderr.contains("debug key not found"), "stderr: {out:?}");
}

#[test]
fn ssh_spawns_ssh_with_oracle_args_and_propagates_child_code() {
    // Oracle `verbSsh`: spawn system `ssh` (stdio inherited) with the
    // ProxyCommand/known-hosts/key args and `--` passthrough last, then
    // exit with the child's raw code (`resolve(code ?? EXIT.GENERIC)`).
    // The fake `ssh` records its argv and exits 255 (ssh's own-error code).
    let fx = Fix::new("ssh-spawn");
    let ws = fx.root.join("ws").display().to_string();
    fx.vm("demo", &ws, "null");
    fx.mark_running("demo");
    std::fs::write(fx.images_dir().join("vm-debug"), "fake-key").unwrap();
    let bin = fx.root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let log = fx.root.join("ssh-argv.log");
    std::fs::write(
        bin.join("ssh"),
        format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nexit 255\n", log.display()),
    )
    .unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(
        bin.join("ssh"),
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    let mut env = fx.env();
    env.vars
        .push(("PATH".to_string(), bin.display().to_string()));
    let spawn = FakeSpawn::new("running");
    let out = run_with(&env, &spawn, &["ssh", "demo", "--", "-t"]);
    assert_eq!(out.code, 255, "child code must propagate: {out:?}");
    let logged = std::fs::read_to_string(&log).expect("fake ssh ran");
    let args: Vec<&str> = logged.lines().collect();
    assert!(
        args.windows(2)
            .any(|w| w[0] == "-o" && w[1].starts_with("ProxyCommand=")
                && w[1].contains("__sshbridge demo ssh")),
        "ProxyCommand arg missing: {logged:?}"
    );
    assert!(args.contains(&"StrictHostKeyChecking=accept-new"));
    assert!(
        args.windows(2)
            .any(|w| w[0] == "-o" && w[1].starts_with("UserKnownHostsFile=")),
        "known-hosts arg missing: {logged:?}"
    );
    assert!(
        args.windows(2).any(|w| w[0] == "-i" && w[1].ends_with("vm-debug")),
        "debug key arg missing: {logged:?}"
    );
    assert!(args.contains(&"IdentitiesOnly=yes"));
    assert!(args.contains(&"root@demo"));
    assert_eq!(args.last().copied(), Some("-t"), "passthrough goes last");
}

#[test]
fn ssh_quotes_known_hosts_and_proxy_for_spaced_state_dir() {
    // H-29: a state dir containing a space (macOS "Application Support",
    // Windows user profiles) must not truncate the `UserKnownHostsFile`
    // value at the first space when ssh re-parses the `-o` value, and the
    // ProxyCommand must carry the spaced dirs shell-quoted.
    let fx = Fix::new("ssh-spaced-state");
    let ws = fx.root.join("ws").display().to_string();
    fx.vm("demo", &ws, "null");
    fx.mark_running("demo");
    std::fs::write(fx.images_dir().join("vm-debug"), "fake-key").unwrap();
    let spaced = fx.root.join("state dir");
    std::fs::rename(fx.state_dir(), &spaced).unwrap();
    let bin = fx.root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let log = fx.root.join("ssh-argv.log");
    std::fs::write(
        bin.join("ssh"),
        format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nexit 0\n", log.display()),
    )
    .unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(
        bin.join("ssh"),
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    let mut env = fx.env();
    for (k, v) in env.vars.iter_mut() {
        if k == "VALENCEBOX_STATE_DIR" {
            *v = spaced.display().to_string();
        }
    }
    env.vars.push(("PATH".to_string(), bin.display().to_string()));
    let out = run_with(&env, &FakeSpawn::new("running"), &["ssh", "demo"]);
    assert_eq!(out.code, 0, "stderr: {}", out.stderr);
    let logged = std::fs::read_to_string(&log).expect("fake ssh ran");
    let args: Vec<&str> = logged.lines().collect();
    let expected_kh = format!(
        "UserKnownHostsFile=\"{}\"",
        spaced.join("known_hosts").display()
    );
    assert!(
        args.windows(2)
            .any(|w| w[0] == "-o" && w[1] == expected_kh),
        "known-hosts value must be quoted as one ssh_config token: {logged:?}"
    );
    let pc = args
        .windows(2)
        .find(|w| w[0] == "-o" && w[1].starts_with("ProxyCommand="))
        .map(|w| w[1])
        .expect("ProxyCommand arg missing");
    assert!(
        pc.contains(&format!("--state-dir '{}'", spaced.display())),
        "spaced state dir must be single-quoted in the ProxyCommand: {pc}"
    );
}

#[test]
fn ssh_spawn_success_exits_zero() {
    let fx = Fix::new("ssh-ok");
    let ws = fx.root.join("ws").display().to_string();
    fx.vm("demo", &ws, "null");
    fx.mark_running("demo");
    std::fs::write(fx.images_dir().join("vm-debug"), "fake-key").unwrap();
    let bin = fx.root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(bin.join("ssh"), "#!/bin/sh\nexit 0\n").unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(
        bin.join("ssh"),
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    let mut env = fx.env();
    env.vars
        .push(("PATH".to_string(), bin.display().to_string()));
    let out = run_with(&env, &FakeSpawn::new("running"), &["ssh", "demo"]);
    assert_eq!(out.code, 0, "stderr: {}", out.stderr);
}

#[test]
fn ssh_spawn_failure_is_generic() {
    // No `ssh` on the injected PATH: the oracle's `child.on("error")` path
    // — `error: ssh: <message>` on stderr, exit 1.
    let fx = Fix::new("ssh-nossh");
    let ws = fx.root.join("ws").display().to_string();
    fx.vm("demo", &ws, "null");
    fx.mark_running("demo");
    std::fs::write(fx.images_dir().join("vm-debug"), "fake-key").unwrap();
    let empty = fx.root.join("empty-bin");
    std::fs::create_dir_all(&empty).unwrap();
    let mut env = fx.env();
    env.vars
        .push(("PATH".to_string(), empty.display().to_string()));
    let out = run_with(&env, &FakeSpawn::new("running"), &["ssh", "demo"]);
    assert_eq!(out.code, 1);
    assert!(out.stderr.starts_with("error: ssh: "), "stderr: {out:?}");
}

#[test]
fn sshbridge_fails_closed_without_socket() {
    let (_fx, out) = simple(&["__sshbridge", "demo", "ssh"]);
    assert_eq!(out.code, 1);
    assert!(out.stderr.starts_with("error: ssh bridge: "), "stderr: {out:?}");
}

// ---- create / rm / logs / doctor ----

#[test]
fn create_requires_confirmation_off_tty() {
    let fx = Fix::new("create-gate");
    let ws = fx.root.join("ws").display().to_string();
    let spawn = FakeSpawn::new("running");
    let out = run_with(&fx.env(), &spawn, &["create", "fresh", "--workspace", &ws]);
    assert_eq!(out.code, 1);
    assert!(out.stderr.contains("stdin is not a TTY"), "stderr: {out:?}");
}

#[test]
fn create_fails_closed_when_base_sources_are_missing() {
    // The base import is real now: with an empty images dir the create fails
    // with the oracle's `base source missing` message (no gap stub).
    let fx = Fix::new("create-gap");
    let ws = fx.root.join("ws").display().to_string();
    let spawn = FakeSpawn::new("running");
    let out = run_with(&fx.env(), &spawn, &["create", "fresh", "--workspace", &ws, "--yes"]);
    assert_eq!(out.code, 1);
    assert!(
        out.stderr.contains(&format!(
            "base source missing: {}/root.qcow2",
            fx.images_dir().display()
        )),
        "stderr: {out:?}"
    );
    assert!(!fx.vm_dir("fresh").exists());
}

#[test]
fn create_refuses_below_disk_floor_exit_3() {
    // M4 acceptance: the oracle `checkFreeDisk` floor (10 GiB) refuses the
    // create with exit 3 — `ExitCode::DiskFloor` was previously unreachable.
    // The injected probe reports zero free bytes, so the refusal fires
    // deterministically before the base import.
    let fx = Fix::new("create-diskfloor");
    let ws = fx.root.join("ws").display().to_string();
    let spawn = FakeSpawn::new("running");
    let probe = FixedProbe {
        free_bytes: 0,
        total_mem_mb: 64 * 1024,
    };
    let out = run_with_probe(&fx.env(), &spawn, &probe, &["create", "fresh", "--workspace", &ws, "--yes"]);
    assert_eq!(out.code, 3, "exit 3: {out:?}");
    assert!(
        out.stderr.contains("insufficient free disk"),
        "stderr: {out:?}"
    );
    // The refusal happens before import/create: no VM dir may be left behind.
    assert!(!fx.vm_dir("fresh").exists());
}

#[test]
fn create_memory_overcommit_warns_but_never_refuses() {
    // M4: `checkMemoryCommitment` is a warning, never a refusal (the oracle
    // computes it in `runArbitration`; `verbStart` prints `warning: …` to
    // stderr). With a tiny-RAM probe the create must still pass the disk
    // floor (no exit 3) and proceed to the base import — the memory leg only
    // emits a warning on fd 2. The import then fails for the fixture's
    // missing image, which is exactly the observable contract: the memory
    // check never stopped the create.
    let fx = Fix::new("create-memwarn");
    let ws = fx.root.join("ws").display().to_string();
    let spawn = FakeSpawn::new("running");
    let probe = FixedProbe {
        // Disk: 2 TiB free (≫ 10 GiB floor) — the disk leg must PASS.
        free_bytes: 2 * 1024 * 1024 * 1024 * 1024,
        // RAM: 64 MiB — the default 4096 MiB spec overcommits → warning.
        total_mem_mb: 64,
    };
    let out = run_with_probe(
        &fx.env(),
        &spawn,
        &probe,
        &["create", "fresh", "--workspace", &ws, "--yes"],
    );
    assert_eq!(
        out.code, 1,
        "memory overcommit must not refuse (oracle: warning only): {out:?}"
    );
    assert!(
        !out.stderr.contains("insufficient free disk"),
        "disk floor must pass: {out:?}"
    );
    assert!(
        out.stderr.contains("base source missing"),
        "the create reaches the import step (memory leg is last arbitration step): {out:?}"
    );
    assert!(!fx.vm_dir("fresh").exists());
}

// ---- L1 regression tests (review W3 F1/F2) ----

/// Writer double for `bridge_socket_with` that mirrors Rust's `LineWriter`
/// (which is what `std::io::stdout()` gives the bridge): bytes only become
/// visible when the pump flushes, so a missing per-chunk flush leaves them
/// stuck in the line buffer — the SSH KEX bug. `committed` is everything
/// flushed so far; `flushes` counts flushes.
struct LineSink {
    committed: Arc<Mutex<Vec<u8>>>,
    flushes: Arc<AtomicUsize>,
    pending: Vec<u8>,
}

impl Write for LineSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.pending.extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.committed.lock().unwrap().extend_from_slice(&self.pending);
        self.pending.clear();
        self.flushes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[test]
fn sshbridge_round_trips_newline_free_binary_bytes() {
    // L1a (review W3 F2): the `vb __sshbridge` flush-per-chunk data path
    // must round-trip newline-free binary (the SSH KEX payloads that broke
    // on the unchanged `LineWriter` stdout) byte-for-byte *before* the peer
    // closes. The real stdin/stdout are process-global and uncapturable
    // in-process, so the bridge runs against in-memory endpoints via
    // `bridge_socket_with` (honest deviation); the writer double is
    // LineWriter-shaped and the test asserts the reply is flushed *while
    // the peer connection is still open* — with the per-chunk flush missing
    // it would only ever surface at the final EOF flush, after this check.
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "vb-sshbridge-l1a-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let sock_path = dir.join("ssh.sock");
    let listener = std::os::unix::net::UnixListener::bind(&sock_path).unwrap();

    // Newline-free on both legs, byte-distinct per leg so a direction swap
    // is caught. The payload exceeds the pump's 64 KiB read buffer
    // (multi-chunk inbound); the reply is a single small chunk so the
    // mid-flight flush check is about flushing, not chunking.
    let mut payload: Vec<u8> = (0u8..=255).cycle().take(80 * 1024).collect();
    for b in &mut payload {
        if *b == b'\n' {
            *b = 0xE5;
        }
    }
    let mut reply: Vec<u8> = (0x33u8..=0xEF).cycle().take(4096).collect();
    for b in &mut reply {
        if *b == b'\n' {
            *b = 0x4C;
        }
    }
    assert!(!payload.contains(&b'\n') && !reply.contains(&b'\n'));

    let committed = Arc::new(Mutex::new(Vec::new()));
    let flushes = Arc::new(AtomicUsize::new(0));
    let received = Arc::new(Mutex::new(Vec::new()));

    // The bridge: connect, copy the (newline-free) payload into the socket,
    // then pump the reply back out into the LineWriter-shaped sink.
    let payload_for_bridge = payload.clone();
    let out = {
        let committed = Arc::clone(&committed);
        let flushes = Arc::clone(&flushes);
        let writer = LineSink {
            committed,
            flushes,
            pending: Vec::new(),
        };
        std::thread::spawn(move || {
            bridge_socket_with(
                &sock_path,
                Cursor::new(payload_for_bridge),
                writer,
            )
        })
    };

    // The SSH end of the ProxyCommand: reads the payload to EOF, writes the
    // reply, then holds the connection open until the mid-flight flush has
    // been observed — only dropping it (→ EOF) after the assertion.
    let (mut conn, _) = listener.accept().expect("bridge connects");
    let mut got = Vec::new();
    conn.read_to_end(&mut got).expect("payload arrives before EOF");
    *received.lock().unwrap() = got;
    conn.write_all(&reply).unwrap();

    // Bounded wait for the per-chunk flush while the peer is still open.
    // Without the flush-per-chunk fix the reply would sit in `pending`
    // until the EOF flush below and this loop would time out.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let flushed_mid_flight = loop {
        if *committed.lock().unwrap() == reply {
            break true;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "reply not flushed while the peer connection is still open — \
             the per-chunk flush is missing"
        );
        std::thread::sleep(Duration::from_millis(5));
    };
    assert!(flushed_mid_flight);
    assert!(
        flushes.load(Ordering::SeqCst) >= 1,
        "the writer must have seen a flush before EOF"
    );

    drop(conn); // EOF → the socket→writer pump exits → the bridge returns
    let res = out.join().expect("bridge thread joins");
    assert!(res.is_ok(), "bridge_socket_with: {res:?}");
    assert_eq!(
        &*received.lock().unwrap(),
        &payload,
        "the newline-free payload must arrive byte-for-byte"
    );
    drop(listener);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn clock_seeded_stream_survives_first_epoch_tick() {
    // L1b (review W3 F1): the transport-level regression for the clock-seed
    // fix — a control stream opened for `vm.get` must survive the first
    // epoch-scale pump tick. Pre-fix the channel clock started at 0, so the
    // first command-loop tick at epoch ms would expire any pending open
    // (epoch − 0 > OPEN_TIMEOUT_MS) and drop a fresh session. The sharp
    // kill-switch is the vb-mux channel test
    // (`seeded_clock_open_survives_first_epoch_tick`); with the fast
    // in-process fake worker a pending open never straddles the first tick
    // (the RPC replies in microseconds), so this pins the transport wiring
    // the reviewer asked for: MuxConnector → fake worker, an open spanning
    // one real 500 ms pump tick, still answers.
    let fx = Fix::new("l1b");
    let runtime = fx.runtime_dir().join("l1b");
    let runtime_dir = runtime.display().to_string();
    std::fs::create_dir_all(&runtime).unwrap();

    let spawn = FakeSpawn::new("running");
    // Provision the runtime dir + in-process control server (writes
    // worker.pid with the `test-nonce`, binds `worker.sock`).
    let argv = vec![String::from("--runtime-dir"), runtime_dir.clone()];
    spawn
        .spawn(&SpawnRequest {
            worker_binary: "fake",
            argv: &argv,
            env: &[],
        })
        .expect("fake spawn provisions the runtime dir");
    // The fake control server binds `worker.sock` from its own thread; the
    // CLI path hides this window with spawn_and_connect's retry loop, so
    // this direct test waits for the file before connecting.
    let sock_path = runtime.join("worker.sock");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !sock_path.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "fake worker.sock never appeared"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    let conn = MuxConnector
        .connect(&ConnectRequest {
            runtime_dir: runtime_dir.clone(),
            connect_timeout_ms: 2_000,
        })
        .expect("MuxConnector reaches the fake worker");
    let nonce = spawn
        .read_pidfile(&runtime_dir)
        .as_deref()
        .and_then(read_worker_nonce);
    assert_eq!(nonce.as_deref(), Some(NONCE));
    let mut client = VmClient::connect(
        conn,
        ConnectOptions {
            build_version: None,
            nonce,
            op: Some("l1b".to_string()),
        },
    )
    .expect("vm.hello handshake");

    // Sleep past the pump's 500 ms tick: the real machine's epoch-scale
    // clock must not expire the session the pre-fix zeroed clock would have
    // killed.
    let first = client.get().expect("vm.get before the first tick");
    std::thread::sleep(Duration::from_millis(700));
    let second = client.get().expect("vm.get must survive the first epoch tick");
    for (label, s) in [("first", &first), ("second", &second)] {
        assert_eq!(
            s.state.state.as_str(),
            "running",
            "{label} get returned the fake worker's state"
        );
    }

    client.close();
    spawn.inner.worker_up.store(false, Ordering::SeqCst);
}

#[test]
fn rm_requires_yes_and_deletes_with_it() {
    let fx = Fix::new("rm");
    let ws = fx.root.join("ws").display().to_string();
    std::fs::create_dir_all(&ws).unwrap();
    fx.vm("demo", &ws, "null");
    let spawn = FakeSpawn::new("running");
    let out = run_with(&fx.env(), &spawn, &["rm", "demo"]);
    assert_eq!(out.code, 1);
    assert!(out.stderr.contains("stdin is not a TTY"), "stderr: {out:?}");
    let out = run_with(&fx.env(), &spawn, &["rm", "demo", "--yes"]);
    assert_eq!(out.code, 0, "stderr: {}", out.stderr);
    assert_eq!(
        out.stdout,
        format!("deleted vm 'demo' (host workspace '{ws}' untouched)\n")
    );
    assert!(!fx.vm_dir("demo").exists());
    assert!(Path::new(&ws).exists(), "host workspace must survive");
}

#[test]
fn rm_refuses_running_without_force() {
    let fx = Fix::new("rm-running");
    let ws = fx.root.join("ws").display().to_string();
    fx.vm("demo", &ws, "null");
    fx.mark_running("demo");
    let spawn = FakeSpawn::new("running");
    let out = run_with(&fx.env(), &spawn, &["rm", "demo", "--yes"]);
    assert_eq!(out.code, 5);
    assert!(out.stderr.contains("refusing to delete a running VM"), "stderr: {out:?}");
}

#[test]
fn logs_lists_and_reads_files() {
    let fx = Fix::new("logs");
    let ws = fx.root.join("ws").display().to_string();
    fx.vm("demo", &ws, "null");
    let out = run_with(&fx.env(), &FakeSpawn::new("running"), &["logs", "demo"]);
    assert_eq!(out.code, 1, "missing logs dir must fail: {out:?}");
    fx.write("state/vms/demo/logs/boot.log", "hello boot\n");
    let out = run_with(&fx.env(), &FakeSpawn::new("running"), &["logs", "demo"]);
    assert_eq!(out.code, 0);
    assert_eq!(out.stdout, "boot.log\n");
    let out = run_with(&fx.env(), &FakeSpawn::new("running"), &["logs", "demo", "boot"]);
    assert_eq!(out.stdout, "hello boot\n");
}

#[test]
fn logs_refuses_path_traversal_and_absolute_names() {
    // M-21: `vb logs <id> <file>` must never read outside the VM's `logs/`
    // dir. A sibling file that WOULD leak via `../` proves the refusal.
    let fx = Fix::new("logs-traversal");
    let ws = fx.root.join("ws").display().to_string();
    fx.vm("demo", &ws, "null");
    fx.write("state/vms/demo/logs/boot.log", "hello boot\n");
    fx.write("state/vms/demo/escape.log", "SECRET\n");
    fx.write("state/secret.log", "SECRET\n");
    for bad in [
        "../escape",        // parent dir, suffix appended
        "../escape.log",    // parent dir, explicit suffix
        "../../secret.log", // two levels up
        "/etc/passwd",      // absolute
        "sub/boot.log",     // subdir (not a plain name)
    ] {
        let out = run_with(&fx.env(), &FakeSpawn::new("running"), &["logs", "demo", bad]);
        assert_eq!(out.code, 1, "`{bad}` must be refused: {out:?}");
        assert!(
            out.stderr.contains("invalid log name"),
            "`{bad}`: stderr: {out:?}"
        );
        assert!(
            !out.stdout.contains("SECRET"),
            "`{bad}` leaked content: {out:?}"
        );
    }
    // The legitimate read still works.
    let out = run_with(&fx.env(), &FakeSpawn::new("running"), &["logs", "demo", "boot"]);
    assert_eq!(out.stdout, "hello boot\n");
}

#[test]
fn logs_follow_drain_tracks_appends_and_truncation() {
    // The `-f` poll loop re-invokes `drain_log` every 500 ms (until the
    // default SIGINT disposition ends it); the position-tracking contract
    // is tested directly against the oracle's `drain()` semantics.
    let fx = Fix::new("logs-drain");
    let file = fx.write("state/vms/demo/logs/boot.log", "alpha\n");
    let mut pos = 0u64;
    let mut out: Vec<u8> = Vec::new();
    vb_bin::cli::drain_log(&file, &mut pos, &mut out).unwrap();
    assert_eq!(out, b"alpha\n");
    assert_eq!(pos, 6);
    // Append: only the new bytes come out.
    use std::io::Write as _;
    std::fs::OpenOptions::new()
        .append(true)
        .open(&file)
        .and_then(|mut f| f.write_all(b"beta\n"))
        .unwrap();
    vb_bin::cli::drain_log(&file, &mut pos, &mut out).unwrap();
    assert_eq!(out, b"alpha\nbeta\n");
    assert_eq!(pos, 11);
    // No growth: nothing emitted, position stable.
    vb_bin::cli::drain_log(&file, &mut pos, &mut out).unwrap();
    assert_eq!(out, b"alpha\nbeta\n");
    assert_eq!(pos, 11);
    // Truncation (rotation): the oracle rewinds `pos` to the new size and
    // emits nothing on the shrink itself.
    std::fs::File::options()
        .write(true)
        .open(&file)
        .and_then(|f| f.set_len(3))
        .unwrap();
    vb_bin::cli::drain_log(&file, &mut pos, &mut out).unwrap();
    assert_eq!(out, b"alpha\nbeta\n");
    assert_eq!(pos, 3);
    // Growth after rotation resumes from the rewound position.
    std::fs::OpenOptions::new()
        .append(true)
        .open(&file)
        .and_then(|mut f| f.write_all(b"ter"))
        .unwrap();
    vb_bin::cli::drain_log(&file, &mut pos, &mut out).unwrap();
    assert_eq!(out, b"alpha\nbeta\nter");
    assert_eq!(pos, 6);
}

#[test]
fn doctor_reports_reconcile_and_overlays() {
    let fx = Fix::new("doctor");
    let ws = fx.root.join("ws").display().to_string();
    fx.vm("demo", &ws, "null");
    let spawn = FakeSpawn::new("running");
    let out = run_with(&fx.env(), &spawn, &["doctor"]);
    assert_eq!(out.code, 0, "stderr: {}", out.stderr);
    assert!(out.stdout.starts_with("reconcile:"), "stdout: {out:?}");
    assert!(out.stdout.contains("overlay demo: DIRTY"), "stdout: {out:?}");
}

// ---- config precedence ----

#[test]
fn config_precedence_flag_beats_env_beats_state_dir() {
    let fx = Fix::new("config");
    // state-dir config: invalid → would fail the run.
    fx.write("state/sandbox.config.json", "{ not json");
    let spawn = FakeSpawn::new("running");
    let out = run_with(&fx.env(), &spawn, &["ls"]);
    assert_eq!(out.code, 1, "state-dir config must be loaded: {out:?}");

    // VALENCEBOX_CONFIG overrides the state dir.
    let good = fx.write("good.json", "{}");
    let mut env = fx.env();
    env.vars
        .push(("VALENCEBOX_CONFIG".to_string(), good.display().to_string()));
    let out = run_with(&env, &spawn, &["ls"]);
    assert_eq!(out.code, 0, "env config must win: {}", out.stderr);

    // --config overrides the env var.
    let bad = fx.write("bad.json", "also not json");
    let out = run_with(&env, &spawn, &["ls", "--config", &bad.display().to_string()]);
    assert_eq!(out.code, 1, "flag config must win: {out:?}");
}

#[test]
fn help_exits_zero() {
    let (_fx, out) = simple(&["help"]);
    assert_eq!(out.code, 0);
    assert!(out.stdout.contains("vb"));
}

// ---- workerd argv cross-check ----

#[test]
fn built_worker_argv_parses_with_the_native_workerd_parser() {
    // The argv `vb-client`'s spawn module builds must be exactly what the
    // native workerd's own parser accepts (`vb_workerd::args::
    // parse_worker_argv`, the `worker-main.ts` `parseWorkerArgv` mirror).
    // Cross-crate check is cycle-free: vb-workerd does not depend on
    // vb-client or vb-bin (dev-dependency only).
    use vb_client::spawn::{build_worker_argv, WorkerArgs};
    let args = WorkerArgs {
        vm_id: "demo",
        state_dir: "/state",
        runtime_dir: "/state/runtime/demo",
        resource_root: "/res",
        images_root: "/img",
        host_config_path: "/state/runtime/demo/host-config.json",
        op: Some("op-42"),
        extra_args: vec!["--allow-base-mismatch".to_string()],
    };
    let argv = build_worker_argv(&args);
    let parsed = vb_workerd::args::parse_worker_argv(&argv)
        .expect("the workerd must accept the client-built argv");
    assert_eq!(parsed.vm_id, "demo");
    assert_eq!(parsed.state_dir, "/state");
    assert_eq!(parsed.runtime_dir, "/state/runtime/demo");
    assert_eq!(parsed.resource_root, "/res");
    assert_eq!(parsed.images_root, "/img");
    assert_eq!(
        parsed.host_config_path,
        "/state/runtime/demo/host-config.json"
    );
    assert_eq!(parsed.client_protocol_version, vb_rpc::PROTOCOL_VERSION);
    assert_eq!(parsed.op.as_deref(), Some("op-42"));
    assert!(parsed.allow_base_mismatch);

    // Without op/extra args the workerd still parses (flags all present).
    let args = WorkerArgs {
        op: None,
        extra_args: vec![],
        ..args
    };
    let parsed = vb_workerd::args::parse_worker_argv(&build_worker_argv(&args))
        .expect("minimal argv parses");
    assert_eq!(parsed.op, None);
    assert!(!parsed.allow_base_mismatch);
}
