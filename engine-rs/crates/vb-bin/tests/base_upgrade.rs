//! CLI-side base-upgrade-available gate (CUJ 4, exit 2): `vb start` refuses
//! when the per-arch `<images-dir>/base-manifest[-arm64].json` names a
//! different base hash than the VM's registered one, mirroring the worker
//! gate's manifest reads (no image re-hash). Harness pattern copied from
//! `tests/cli.rs` (Fix + fake worker serving the frozen control protocol
//! in-process).

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use vb_bin::cli::Effects;
use vb_bin::envio::{MapEnv, SystemClock};
use vb_bin::mux_transport::MuxConnector;
use vb_bin::{run, RunOutput};
use vb_client::spawn::{Spawn, SpawnRequest, SpawnedWorker};
use vb_rpc::json::Value;
use vb_rpc::session::MethodHandler;
use vb_rpc::ServerConfig;
use vb_rpc_io::{ControlServer, ControlServerOptions, FnRegistry};

const NONCE: &str = "test-nonce";
/// A sha256-hex-shaped base hash (the registry's hash-shape gate).
const BASE_HASH: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
/// A different sha256-hex-shaped hash: the "upgraded" images manifest.
const NEW_HASH: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

// ---- fixtures ----

struct Fix {
    root: PathBuf,
}

impl Fix {
    fn new(tag: &str) -> Fix {
        // Unique per Fix: tests in one binary share a pid and run on parallel
        // threads, so tag+pid alone lets same-tag fixtures delete each other's
        // tree mid-run (flaky base-gate failures).
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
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

    fn bases_dir(&self) -> PathBuf {
        self.state_dir().join("bases")
    }

    fn vm_dir(&self, id: &str) -> PathBuf {
        self.state_dir().join("vms").join(id)
    }

    /// A registered VM on `BASE_HASH` with a complete, attestable base (the
    /// attestation half of the start gate passes; only the upgrade hint can
    /// refuse). H-30: the store gate now requires ALL three staged files plus
    /// a `base-manifest.json` that self-attests the hash — an incomplete base
    /// would refuse before the hint is ever reached.
    fn vm(&self, id: &str, workspace: &str) {
        self.vm_guest(id, workspace, "x86_64");
    }

    /// [`Self::vm`] with an explicit `guest` arch (drives which images-dir
    /// manifest name the start gate reads).
    fn vm_guest(&self, id: &str, workspace: &str, guest: &str) {
        let dir = self.vm_dir(id);
        std::fs::create_dir_all(&dir).unwrap();
        // JSON-escape the workspace path (Windows `C:\…` — a raw `\` is an
        // invalid JSON escape → `parse_meta` fails closed).
        let workspace = workspace.replace('\\', "\\\\").replace('"', "\\\"");
        std::fs::write(
            dir.join("meta.json"),
            format!(
                "{{\"schemaVersion\":1,\"id\":\"{id}\",\"name\":\"{id}\",\
                 \"created\":\"2026-01-01T00:00:00Z\",\"baseHash\":\"{BASE_HASH}\",\
                 \"guest\":\"{guest}\",\"workspaceDir\":\"{workspace}\",\
                 \"generation\":\"gen-1\",\"workspaceMb\":1024,\"spec\":null}}"
            ),
        )
        .unwrap();
        std::fs::write(dir.join("boot-generation"), "never").unwrap();
        let base = self.bases_dir().join(BASE_HASH);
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

    /// Write `<dir>/base-manifest.json` with the given raw JSON body.
    fn manifest(&self, dir: &Path, body: &str) {
        self.manifest_named(dir, "base-manifest.json", body);
    }

    /// [`Self::manifest`] with an explicit file name (per-arch manifests).
    fn manifest_named(&self, dir: &Path, name: &str, body: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join(name), body).unwrap();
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

/// Spawn recorder + in-process RPC server (same contract as `tests/cli.rs`):
/// records the launch argv, writes a live pidfile and serves the frozen
/// `vm.hello/get/start` contract so a proceeding `start` reaches exit 0.
#[derive(Clone)]
struct FakeSpawn {
    inner: Arc<Inner>,
}

struct Inner {
    calls: Mutex<Vec<(String, Vec<String>)>>,
    worker_up: Arc<AtomicBool>,
}

impl FakeSpawn {
    fn new() -> FakeSpawn {
        FakeSpawn {
            inner: Arc::new(Inner {
                calls: Mutex::new(Vec::new()),
                worker_up: Arc::new(AtomicBool::new(true)),
            }),
        }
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
        let config = ServerConfig::new(vb_rpc::PROTOCOL_VERSION, "fake", 4242)
            .with_auth_nonce(NONCE);
        let registry = FnRegistry::new()
            .with("vm.get", get_handler())
            .with("vm.start", start_handler());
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

fn get_handler() -> MethodHandler {
    Arc::new(|_params, _session| {
        Ok(obj(vec![
            ("state", obj(vec![("state", Value::Str("running".to_string()))])),
            ("status", obj(vec![])),
        ]))
    })
}

fn start_handler() -> MethodHandler {
    Arc::new(|_params, _session| Ok(Value::Str("starting".to_string())))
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

// ---- tests ----

#[test]
fn start_base_upgrade_available_exits_2() {
    let fx = Fix::new("upgrade2");
    let ws = fx.root.join("ws").display().to_string();
    fx.vm("demo", &ws);
    fx.manifest(
        &fx.bases_dir().join(BASE_HASH),
        &format!("{{\"hash\":\"{BASE_HASH}\",\"version\":\"ubuntu24.04-2026.12.25\"}}"),
    );
    fx.manifest(
        &fx.images_dir(),
        &format!("{{\"hash\":\"{NEW_HASH}\",\"version\":\"ubuntu24.04-2026.12.26\"}}"),
    );
    let spawn = FakeSpawn::new();
    let out = run_with(&fx.env(), &spawn, &["start", "demo"]);
    assert_eq!(out.code, 2, "stderr: {out:?}");
    assert!(
        out.stderr.contains(
            "base upgrade available (ubuntu24.04-2026.12.25 → ubuntu24.04-2026.12.26)"
        ),
        "stderr: {out:?}",
    );
    assert!(out.stderr.contains(&BASE_HASH[..12]), "stderr: {out:?}");
    assert!(out.stderr.contains("vb rebuild demo"), "stderr: {out:?}");
    assert!(
        out.stderr.contains("--allow-base-mismatch"),
        "stderr: {out:?}",
    );
    assert!(spawn.calls().is_empty(), "must not spawn on refusal");
}

#[test]
fn start_base_upgrade_available_arm64_suffixed_manifest_exits_2() {
    // build-guest.sh stages `base-manifest-arm64.json` for arm64 images;
    // the gate must read the per-arch name (it was silently dead on arm64
    // staging when only the suffix-free name was read).
    let fx = Fix::new("upgradearm");
    let ws = fx.root.join("ws").display().to_string();
    fx.vm_guest("demo", &ws, "aarch64");
    fx.manifest(
        &fx.bases_dir().join(BASE_HASH),
        &format!("{{\"hash\":\"{BASE_HASH}\",\"version\":\"ubuntu24.04-2026.12.25\"}}"),
    );
    fx.manifest_named(
        &fx.images_dir(),
        "base-manifest-arm64.json",
        &format!("{{\"hash\":\"{NEW_HASH}\",\"version\":\"ubuntu24.04-2026.12.26\"}}"),
    );
    let spawn = FakeSpawn::new();
    let out = run_with(&fx.env(), &spawn, &["start", "demo"]);
    assert_eq!(out.code, 2, "stderr: {out:?}");
    assert!(
        out.stderr.contains(
            "base upgrade available (ubuntu24.04-2026.12.25 → ubuntu24.04-2026.12.26)"
        ),
        "stderr: {out:?}",
    );
    assert!(spawn.calls().is_empty(), "must not spawn on refusal");
}

#[test]
fn start_arm64_suffix_free_manifest_still_refuses() {
    // The suffix-free name stays as fallback for hand-assembled images dirs.
    let fx = Fix::new("upgradearmfallback");
    let ws = fx.root.join("ws").display().to_string();
    fx.vm_guest("demo", &ws, "aarch64");
    fx.manifest(
        &fx.images_dir(),
        &format!("{{\"hash\":\"{NEW_HASH}\"}}"),
    );
    let spawn = FakeSpawn::new();
    let out = run_with(&fx.env(), &spawn, &["start", "demo"]);
    assert_eq!(out.code, 2, "stderr: {out:?}");
    assert!(spawn.calls().is_empty(), "must not spawn on refusal");
}

#[test]
fn start_base_upgrade_hint_falls_back_to_hash12_labels() {
    // Neither manifest carries a `version`: both sides render as hash12. The
    // prev side falls back to the registered hash (the H-30 store gate refuses
    // an unattested base first, so an *unreadable* base manifest is no longer
    // reachable here without --allow-base-mismatch; the versionless-manifest
    // fallback renders the same hash12 label).
    let fx = Fix::new("upgrade12");
    let ws = fx.root.join("ws").display().to_string();
    fx.vm("demo", &ws);
    fx.manifest(&fx.images_dir(), &format!("{{\"hash\":\"{NEW_HASH}\"}}"));
    let spawn = FakeSpawn::new();
    let out = run_with(&fx.env(), &spawn, &["start", "demo"]);
    assert_eq!(out.code, 2, "stderr: {out:?}");
    assert!(
        out.stderr.contains(&format!(
            "base upgrade available ({} → {})",
            &BASE_HASH[..12],
            &NEW_HASH[..12]
        )),
        "stderr: {out:?}",
    );
}

#[test]
fn start_base_upgrade_allow_mismatch_proceeds() {
    let fx = Fix::new("upgradeallow");
    let ws = fx.root.join("ws").display().to_string();
    fx.vm("demo", &ws);
    fx.manifest(
        &fx.images_dir(),
        &format!("{{\"hash\":\"{NEW_HASH}\",\"version\":\"v2\"}}"),
    );
    let spawn = FakeSpawn::new();
    let out = run_with(
        &fx.env(),
        &spawn,
        &["start", "demo", "--allow-base-mismatch"],
    );
    assert_eq!(out.code, 0, "stderr: {out:?}");
    // The refusal is gone; the override warning goes to the process stderr
    // (eprintln!, like the --allow-unclean warning), not RunOutput.stderr.
    assert!(
        !out.stderr.contains("base upgrade available"),
        "stderr: {out:?}",
    );
    // The worker gate must receive the override too, or it would die with
    // "worker did not come up".
    let calls = spawn.calls();
    assert_eq!(calls.len(), 1);
    assert!(
        calls[0].iter().any(|a| a == "--allow-base-mismatch"),
        "worker argv: {calls:?}",
    );
}

#[test]
fn start_images_manifest_without_hash_member_does_not_refuse() {
    let fx = Fix::new("upgradenohash");
    let ws = fx.root.join("ws").display().to_string();
    fx.vm("demo", &ws);
    fx.manifest(&fx.images_dir(), "{\"version\":\"unhashed\"}");
    let spawn = FakeSpawn::new();
    let out = run_with(&fx.env(), &spawn, &["start", "demo"]);
    assert_eq!(out.code, 0, "stderr: {out:?}");
    assert_eq!(spawn.calls().len(), 1);
}

#[test]
fn start_matching_manifest_hash_does_not_refuse() {
    let fx = Fix::new("upgradematch");
    let ws = fx.root.join("ws").display().to_string();
    fx.vm("demo", &ws);
    fx.manifest(
        &fx.images_dir(),
        &format!("{{\"hash\":\"{BASE_HASH}\",\"version\":\"same\"}}"),
    );
    let spawn = FakeSpawn::new();
    let out = run_with(&fx.env(), &spawn, &["start", "demo"]);
    assert_eq!(out.code, 0, "stderr: {out:?}");
    assert_eq!(spawn.calls().len(), 1);
}

#[test]
fn start_without_images_manifest_does_not_refuse() {
    // No manifest at all (hand-staged images dir): behavior unchanged — the
    // hint is manifest-based only.
    let fx = Fix::new("upgradenone");
    let ws = fx.root.join("ws").display().to_string();
    fx.vm("demo", &ws);
    let spawn = FakeSpawn::new();
    let out = run_with(&fx.env(), &spawn, &["start", "demo"]);
    assert_eq!(out.code, 0, "stderr: {out:?}");
    assert_eq!(spawn.calls().len(), 1);
}
