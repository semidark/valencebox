//! End-to-end CLI tests: the whole `run()` pipeline against temp-dir
//! registry fixtures and a fake worker speaking the real NDJSON RPC codec
//! over `worker.sock`. No QEMU, no workerd, no guest — the fake `Spawn`
//! records the launch intent and serves the RPC contract in-process.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use vb_bin::cli::Effects;
use vb_bin::envio::{MapEnv, SystemClock};
use vb_bin::transport::UnixConnector;
use vb_bin::{run, RunOutput};
use vb_client::spawn::{Spawn, SpawnRequest, SpawnedWorker};
use vb_rpc::codec::{RpcErrorCode, RpcRequest, RpcResponse};
use vb_rpc::json::{parse, Value};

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

    /// A registered VM: meta.json + boot marker "never" (plain `stopped`)
    /// + the content-addressed base image so the start base-gate passes.
    fn vm(&self, id: &str, workspace: &str, spec: &str) {
        let dir = self.vm_dir(id);
        std::fs::create_dir_all(&dir).unwrap();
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
/// the frozen `vm.hello/get/start/stop` contract as bare NDJSON lines.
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
    worker_up: AtomicBool,
}

impl FakeSpawn {
    fn new(get_state: &str) -> FakeSpawn {
        FakeSpawn {
            inner: Arc::new(Inner {
                calls: Mutex::new(Vec::new()),
                get_state: get_state.to_string(),
                get_status: None,
                mismatch: AtomicBool::new(false),
                worker_up: AtomicBool::new(true),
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
                worker_up: AtomicBool::new(true),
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
    let Ok(listener) = UnixListener::bind(&sock) else {
        return;
    };
    listener.set_nonblocking(true).ok();
    while inner.worker_up.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).ok();
                handle_conn(stream, inner, runtime_dir);
            }
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(_) => break,
        }
    }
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

fn handle_conn(stream: UnixStream, inner: &Inner, runtime_dir: &str) {
    let mut line = String::new();
    let mut reader = BufReader::new(&stream);
    if reader.read_line(&mut line).unwrap_or(0) == 0 {
        return;
    }
    let Ok(req) = RpcRequest::parse(line.trim_end()) else {
        return;
    };
    let response = match req.method.as_str() {
        "vm.hello" => {
            if inner.mismatch.load(Ordering::SeqCst) {
                RpcResponse::err(
                    req.id,
                    RpcErrorCode::ProtocolMismatch,
                    "worker protocol version 0 != 1 (pid 4242)",
                )
            } else {
                let nonce = req
                    .params
                    .as_ref()
                    .and_then(|p| p.get("nonce"))
                    .and_then(Value::as_str);
                if nonce != Some(NONCE) {
                    RpcResponse::err(req.id, RpcErrorCode::AuthRequired, "worker nonce mismatch")
                } else {
                    RpcResponse::ok(
                        req.id,
                        Some(obj(vec![
                            ("protocolVersion", Value::Number(1.0)),
                            ("buildVersion", Value::Str("fake".to_string())),
                            ("pid", Value::Number(4242.0)),
                        ])),
                    )
                }
            }
        }
        "vm.get" => {
            // Oracle shape: `state` is the deriveState VmStatus object.
            let status_obj = match &inner.get_status {
                Some(raw) => parse(raw).unwrap_or(Value::Null),
                None => obj(vec![("state", Value::Str(inner.get_state.clone()))]),
            };
            RpcResponse::ok(
                req.id,
                Some(obj(vec![("state", status_obj), ("status", obj(vec![]))])),
            )
        }
        "vm.start" => RpcResponse::ok(req.id, Some(Value::Str("starting".to_string()))),
        "vm.stop" => {
            // The worker shutting down: pidfile gone, listener stops.
            let _ = std::fs::remove_file(format!("{runtime_dir}/worker.pid"));
            inner.worker_up.store(false, Ordering::SeqCst);
            RpcResponse::ok(req.id, Some(Value::Str("stopping".to_string())))
        }
        other => RpcResponse::err(
            req.id,
            RpcErrorCode::UnknownMethod,
            format!("unknown method '{other}'"),
        ),
    };
    let mut out = response.encode();
    out.push('\n');
    let mut stream = stream;
    let _ = stream.write_all(out.as_bytes());
    let _ = stream.flush();
}

// ---- harness ----

fn run_with(env: &MapEnv, spawn: &FakeSpawn, argv: &[&str]) -> RunOutput {
    static CONNECTOR: UnixConnector = UnixConnector;
    static CLOCK: SystemClock = SystemClock;
    let effects = Effects {
        connector: &CONNECTOR,
        spawn,
        clock: &CLOCK,
    };
    let owned: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
    run(&owned, env, &effects)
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
fn ssh_prints_proxy_command() {
    let fx = Fix::new("ssh");
    let ws = fx.root.join("ws").display().to_string();
    fx.vm("demo", &ws, "null");
    fx.mark_running("demo");
    std::fs::write(fx.images_dir().join("vm-debug"), "fake-key").unwrap();
    let spawn = FakeSpawn::new("running");
    let out = run_with(&fx.env(), &spawn, &["ssh", "demo"]);
    assert_eq!(out.code, 0, "stderr: {}", out.stderr);
    assert!(out.stdout.contains("ProxyCommand="), "stdout: {out:?}");
    assert!(out.stdout.contains("__sshbridge demo ssh"), "stdout: {out:?}");
    assert!(out.stdout.contains("root@demo"));
    assert!(out.stdout.contains("vm-debug"));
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
