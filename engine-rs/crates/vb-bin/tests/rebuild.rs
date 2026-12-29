//! `vb rebuild` coverage (oracle: `vb.ts` `verbRebuild` +
//! `sandbox/src/core/registry.ts` `rebuild`): running-VM refusal (exit 5),
//! confirmation gate, overlay/workspace re-materialization against a FAKE
//! `qemu-img` script (no staged build required), base-upgrade adoption
//! clearing the base-mismatch gate, boot-generation bump (cloud-init
//! instance-id reseed), M6-R1 sync gates, and the `--force` stop-first path
//! through a live fake worker (the same `worker.sock` control protocol the
//! production worker serves).

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use vb_bin::base::{compute_base_hash, import_base};
use vb_bin::cli::Effects;
use vb_bin::envio::{MapEnv, SystemClock};
use vb_bin::mux_transport::MuxConnector;
use vb_bin::{run, RunOutput};
use vb_client::spawn::{Spawn, SpawnRequest, SpawnedWorker};
use vb_model::json::{parse, Value};
use vb_paths::Platform;

/// Synthetic base trio, versioned: swapping `root.qcow2` bytes between the
/// two versions changes the content hash, simulating a shipped base upgrade.
const BASE_BYTES_V1: &[u8] = b"rebuild-root-v1";
const BASE_BYTES_V2: &[u8] = b"rebuild-root-v2-upgraded";
const VMLINUZ_BYTES: &[u8] = b"rebuild-vmlinuz";
const INITRD_BYTES: &[u8] = b"rebuild-initramfs";

/// Fake `qemu-img`: supports the `create` subcommand only (overlay +
/// workspace). Every invocation's argv is written INTO the created image
/// file (so tests can assert the relative backing path + workspace size
/// from the published files) — the "image" is a text record, which is all
/// the CLI choreography needs. Env is cleared by the vb-qemu-img adapter,
/// so the script is argv-only.
const FAKE_QEMU_IMG_SH: &str = r#"#!/bin/sh
# fake qemu-img (rebuild tests): `create` only.
if [ "$1" != "create" ]; then
  echo "fake qemu-img: only create is supported (got: $*)" >&2
  exit 1
fi
shift
backing=
target=
prev=
for a in "$@"; do
  case "$prev" in
    -b) backing="$a" ;;
    *) ;;
  esac
  case "$prev" in
    -f|-F|-b) ;;              # option VALUE
    *)
      case "$a" in
        -f|-F|-b) ;;          # option FLAG
        *M) ;;                # workspace size suffix
        *) target="$a" ;;     # last positional = image path
      esac
      ;;
  esac
  prev="$a"
done
if [ -z "$target" ]; then
  echo "fake qemu-img: no target found in: $*" >&2
  exit 1
fi
{
  echo "args $*"
  echo "target $target"
  echo "backing $backing"
} > "$target"
exit 0
"#;

// ---- fixtures ----

struct Fix {
    root: PathBuf,
}

impl Fix {
    fn new(tag: &str) -> Fix {
        // Unique per Fix: tests in one binary share a pid and run on parallel
        // threads, so tag+pid alone lets same-tag fixtures delete each other's
        // tree mid-run. The component stays SHORT on purpose (mirrors the
        // attach fixture budget): hosted macOS runners report a ~49-char temp
        // root while a unix socket bind rejects paths that reach SUN_LEN
        // (104 on macOS). The longest fixture tag ("rematerialize", 13 chars)
        // still keeps `…/rb-<tag>-<pid>-<n>/runtime/<vm>/worker.sock` ≤ ~99
        // bytes on those runners — the pre-fix `vb-bin-rebuild-<tag>-…`
        // prefix pushed it to 107 and `start` failed with "path must be
        // shorter than SUN_LEN" (hosted CI).
        static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("rb-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for dir in ["state/vms", "state/bases", "runtime", "images", "resources"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        Fix { root }
    }

    fn state_dir(&self) -> PathBuf {
        self.root.join("state")
    }

    fn bases_dir(&self) -> PathBuf {
        self.state_dir().join("bases")
    }

    fn images_dir(&self) -> PathBuf {
        self.root.join("images")
    }

    fn vm_dir(&self, id: &str) -> PathBuf {
        self.state_dir().join("vms").join(id)
    }

    fn vm_runtime_dir(&self, id: &str) -> PathBuf {
        self.root.join("runtime").join(id)
    }

    /// The synthetic base trio (version picks the root bytes).
    fn synth_base(&self, root_bytes: &[u8]) {
        std::fs::write(self.images_dir().join("root.qcow2"), root_bytes).unwrap();
        std::fs::write(self.images_dir().join("vmlinuz.bin"), VMLINUZ_BYTES).unwrap();
        std::fs::write(self.images_dir().join("initramfs.bin"), INITRD_BYTES).unwrap();
    }

    /// Current base hash of the images dir (`computeBaseHash`).
    fn images_hash(&self) -> String {
        compute_base_hash(&self.images_dir(), vb_hash::Arch::X86_64).unwrap().0
    }

    /// Content-addressed import of the current images (oracle `importBase`).
    fn import(&self) -> String {
        import_base(&self.bases_dir(), &self.images_dir(), vb_hash::Arch::X86_64, "0.0.0")
            .unwrap()
            .hash
    }

    /// A registered VM: meta.json (over `base_hash`), `never` boot marker
    /// (plain `stopped`, M6-R1-clean) and OLD dummy disks so the
    /// replacement is observable.
    fn vm(&self, id: &str, base_hash: &str, workspace: &str) {
        let dir = self.vm_dir(id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("meta.json"),
            format!(
                "{{\"schemaVersion\":1,\"id\":\"{id}\",\"name\":\"{id}\",\
                 \"created\":\"2026-01-01T00:00:00Z\",\"baseHash\":\"{base_hash}\",\
                 \"guest\":\"x86_64\",\"workspaceDir\":\"{workspace}\",\
                 \"generation\":\"gen-old-1\",\"workspaceMb\":1024,\"spec\":null}}"
            ),
        )
        .unwrap();
        std::fs::write(dir.join("boot-generation"), "never\n").unwrap();
        std::fs::create_dir_all(dir.join("state")).unwrap();
        // Old guest-side stores — replaced wholesale by the rebuild.
        for (name, bytes) in [
            ("overlay.qcow2", b"old-overlay-bytes".as_slice()),
            ("workspace.qcow2", b"old-workspace-bytes"),
            ("seed.img", b"old-seed-bytes"),
        ] {
            std::fs::write(dir.join(name), bytes).unwrap();
        }
    }

    /// A live worker pidfile (this test process' pid is alive by definition).
    fn mark_running(&self, id: &str) {
        let dir = self.vm_runtime_dir(id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("worker.pid"),
            format!("{{\"pid\":{},\"nonce\":\"test-nonce\"}}", std::process::id()),
        )
        .unwrap();
    }

    /// Stale runtime lock files a rebuild must clear.
    fn mark_stale_runtime(&self, id: &str) {
        let dir = self.vm_runtime_dir(id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("worker.sock"), "stale").unwrap();
        std::fs::write(dir.join("worker.pid"), "stale").unwrap();
    }

    /// Install the fake qemu-img at the staged path the CLI resolves
    /// (`<resources>/qemu/<platform>/qemu-img`, vb-paths `Platform`
    /// `qemu_dir_name`: `linux`/`darwin` — the `win32` name is unreachable
    /// here because this suite is `#![cfg(unix)]`). Hard-coding `linux`
    /// made the suite fail on macOS, where the CLI resolves the `darwin`
    /// tree ("qemu-img not found at …/resources/qemu/darwin/qemu-img",
    /// hosted CI).
    fn install_fake_qemu_img(&self) {
        let platform = if cfg!(target_os = "macos") {
            Platform::Macos
        } else {
            Platform::Linux
        };
        let dir = self
            .root
            .join("resources/qemu/")
            .join(platform.qemu_dir_name());
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("qemu-img");
        std::fs::write(&bin, FAKE_QEMU_IMG_SH).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&bin).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&bin, perms).unwrap();
        }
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
                    self.root.join("runtime").display().to_string(),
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

fn run_with(env: &MapEnv, spawn: &dyn Spawn, argv: &[&str]) -> RunOutput {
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

fn meta_of(fx: &Fix, id: &str) -> Value {
    parse(&std::fs::read_to_string(fx.vm_dir(id).join("meta.json")).unwrap()).unwrap()
}

// ---- fake worker (the production mux-framed control protocol) ----

const NONCE: &str = "test-nonce";

struct NoopSpawn;

impl Spawn for NoopSpawn {
    fn spawn(&self, _: &SpawnRequest<'_>) -> Result<SpawnedWorker, String> {
        Err("no spawn expected".to_string())
    }
    fn read_pidfile(&self, _: &str) -> Option<String> {
        None
    }
    fn log_tail(&self, _: &str, _: usize) -> String {
        String::new()
    }
}

/// Spawn recorder + in-process RPC server (`vm.hello/get/start/stop`),
/// bound to the exact `worker.sock` protocol the CLI expects.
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
        let config = vb_rpc::ServerConfig::new(vb_rpc::PROTOCOL_VERSION, "fake", 4242)
            .with_auth_nonce(NONCE);
        let registry = vb_rpc_io::FnRegistry::new()
            .with("vm.get", Arc::new(|_params, _session| {
                use vb_rpc::json::Value;
                Ok(Value::Obj(vec![
                    ("state".to_string(), Value::Obj(vec![("state".to_string(), Value::Str("running".to_string()))])),
                    ("status".to_string(), Value::Obj(vec![])),
                ]))
            }))
            .with("vm.start", Arc::new(|_params, _session| {
                use vb_rpc::json::Value;
                Ok(Value::Str("starting".to_string()))
            }))
            .with("vm.stop", {
                let worker_up = Arc::clone(&inner.worker_up);
                let runtime_dir = runtime_dir.to_string();
                Arc::new(move |_params, _session| {
                    use vb_rpc::json::Value;
                    // Worker shuts down: pidfile gone, listener drains.
                    let _ = std::fs::remove_file(format!("{runtime_dir}/worker.pid"));
                    worker_up.store(false, Ordering::SeqCst);
                    Ok(Value::Str("stopping".to_string()))
                })
            });
        let Ok(handle) = vb_rpc_io::ControlServer::spawn(
            listener,
            vb_rpc_io::ControlServerOptions::new(config, Arc::new(registry)),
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

// ---- gates: running refusal, confirmation, missing meta ----

#[test]
fn rebuild_refuses_running_vm_without_force_exit_5() {
    let fx = Fix::new("running-refuse");
    fx.synth_base(BASE_BYTES_V1);
    let hash = fx.import();
    let ws = fx.root.join("ws").display().to_string();
    fx.vm("demo", &hash, &ws);
    fx.mark_running("demo");
    let out = run_with(&fx.env(), &NoopSpawn, &["rebuild", "demo", "--yes"]);
    assert_eq!(out.code, 5, "exit 5: {out:?}");
    assert!(
        out.stderr.contains("refusing to rebuild a running VM (use --force"),
        "stderr: {out:?}"
    );
    // Nothing may be touched by the refusal.
    assert_eq!(
        std::fs::read(fx.vm_dir("demo").join("overlay.qcow2")).unwrap(),
        b"old-overlay-bytes"
    );
}

#[test]
fn rebuild_requires_confirmation_off_tty() {
    let fx = Fix::new("confirm");
    fx.synth_base(BASE_BYTES_V1);
    let hash = fx.import();
    let ws = fx.root.join("ws").display().to_string();
    fx.vm("demo", &hash, &ws);
    let out = run_with(&fx.env(), &NoopSpawn, &["rebuild", "demo"]);
    assert_eq!(out.code, 1, "gate refusal: {out:?}");
    assert!(out.stderr.contains("stdin is not a TTY"), "stderr: {out:?}");
    // The oracle's prompt wording is the gate's question.
    assert!(
        out.stderr.contains("discards the overlay and workspace disk"),
        "stderr: {out:?}"
    );
}

#[test]
fn rebuild_missing_meta_exits_1() {
    let fx = Fix::new("missing");
    let out = run_with(&fx.env(), &NoopSpawn, &["rebuild", "ghost", "--yes"]);
    assert_eq!(out.code, 1);
    assert!(
        out.stderr.contains("cannot rebuild 'ghost'"),
        "stderr: {out:?}"
    );
}

// ---- materialization against the fake qemu-img ----

#[test]
fn rebuild_rematerializes_disks_and_bumps_generation() {
    let fx = Fix::new("rematerialize");
    fx.install_fake_qemu_img();
    fx.synth_base(BASE_BYTES_V1);
    let hash = fx.import();
    let ws = fx.root.join("ws").display().to_string();
    fx.vm("demo", &hash, &ws);
    fx.mark_stale_runtime("demo");
    std::fs::write(fx.vm_dir("demo").join("state/last-exit"), "stale-hint\n").unwrap();

    let out = run_with(&fx.env(), &NoopSpawn, &["rebuild", "demo", "--yes"]);
    assert_eq!(out.code, 0, "stderr: {}", out.stderr);
    // Oracle `verbRebuild` message: generation printed raw, no base change.
    assert!(
        out.stdout.starts_with("rebuilt vm 'demo' (generation gen-"),
        "stdout: {out:?}"
    );
    assert!(!out.stdout.contains(", base "), "stdout: {out:?}");

    let vm = fx.vm_dir("demo");
    // Overlay + workspace re-created through the fake qemu-img: the record
    // the fake writes INTO the created files replaces the old dummy bytes.
    let overlay = std::fs::read_to_string(vm.join("overlay.qcow2")).unwrap();
    assert!(
        overlay.starts_with("args -f qcow2 -F qcow2 -b "),
        "overlay re-created: {overlay:?}"
    );
    // The relative backing path is computed against the FINAL dir, exactly
    // like create (oracle `registry.ts:717-721`).
    assert!(
        overlay.contains(&format!("backing ../../bases/{hash}/root.qcow2\n")),
        "overlay create argv: {overlay:?}"
    );
    // Workspace sized at meta.workspaceMb (oracle `registry.ts:722`).
    let ws = std::fs::read_to_string(vm.join("workspace.qcow2")).unwrap();
    assert!(
        ws.starts_with("args -f qcow2 ") && ws.contains(" 1024M"),
        "workspace create argv: {ws:?}"
    );

    // Regenerated seed in place of the dummy bytes (CIDATA NoCloud volume).
    let seed = std::fs::read(vm.join("seed.img")).unwrap();
    assert_eq!(seed.len(), 2_125_312, "default seed geometry");
    assert_eq!(&seed[0x2b..0x31], b"CIDATA");

    // Boot marker reset to never (fresh instance).
    assert_eq!(
        std::fs::read_to_string(vm.join("boot-generation")).unwrap(),
        "never\n"
    );

    // meta.json: generation bumped, base unchanged, identity carried over.
    let meta = meta_of(&fx, "demo");
    assert_eq!(meta.get("baseHash").and_then(Value::as_str), Some(hash.as_str()));
    assert_eq!(meta.get("id").and_then(Value::as_str), Some("demo"));
    let gen = meta.get("generation").and_then(Value::as_str).unwrap();
    assert!(gen.starts_with("gen-") && gen != "gen-old-1", "generation: {gen}");

    // Fresh-instance tail: last-exit rewritten as a clean user stop, the
    // stale runtime lock files cleared, no tmp leftover.
    let last_exit = std::fs::read_to_string(vm.join("state/last-exit")).unwrap();
    assert!(last_exit.contains(r#""kind":"stopped""#), "last-exit: {last_exit:?}");
    assert!(last_exit.contains(r#""reason":"user-stop""#), "last-exit: {last_exit:?}");
    assert!(!fx.vm_runtime_dir("demo").join("worker.sock").exists());
    assert!(!fx.vm_runtime_dir("demo").join("worker.pid").exists());
    let vms_leftovers: Vec<String> = std::fs::read_dir(fx.state_dir().join("vms"))
        .unwrap()
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.starts_with(".tmp-"))
        .collect();
    assert!(vms_leftovers.is_empty(), "tmp dir must be removed: {vms_leftovers:?}");
}

#[test]
fn rebuild_consecutive_runs_bump_generation_again() {
    let fx = Fix::new("rebump");
    fx.install_fake_qemu_img();
    fx.synth_base(BASE_BYTES_V1);
    let hash = fx.import();
    let ws = fx.root.join("ws").display().to_string();
    fx.vm("demo", &hash, &ws);
    let first = run_with(&fx.env(), &NoopSpawn, &["rebuild", "demo", "--yes"]);
    assert_eq!(first.code, 0, "stderr: {}", first.stderr);
    let gen1 = meta_of(&fx, "demo").get("generation").and_then(Value::as_str).unwrap().to_string();
    let second = run_with(&fx.env(), &NoopSpawn, &["rebuild", "demo", "--yes"]);
    assert_eq!(second.code, 0, "stderr: {}", second.stderr);
    let gen2 = meta_of(&fx, "demo").get("generation").and_then(Value::as_str).unwrap().to_string();
    assert_ne!(gen1, gen2, "each rebuild must reseed cloud-init");
}

// ---- base upgrade adoption (CUJ 4) ----

#[test]
fn rebuild_adopts_current_base_and_clears_base_mismatch() {
    let fx = Fix::new("adopt");
    fx.install_fake_qemu_img();
    fx.synth_base(BASE_BYTES_V1);
    let hash_a = fx.import();
    let ws = fx.root.join("ws").display().to_string();
    fx.vm("demo", &hash_a, &ws);

    // A shipped upgrade: the images change → new base hash. With the old
    // content-addressed base gone, `start` refuses with exit 2 and names
    // `vb rebuild` as the adoption path.
    fx.synth_base(BASE_BYTES_V2);
    let hash_b = fx.images_hash();
    assert_ne!(hash_a, hash_b, "the fixture upgrade must change the hash");
    std::fs::remove_dir_all(fx.bases_dir().join(&hash_a)).unwrap();
    let refuse = run_with(&fx.env(), &NoopSpawn, &["start", "demo"]);
    assert_eq!(refuse.code, 2, "start: {refuse:?}");
    assert!(refuse.stderr.contains("vb rebuild"), "stderr: {refuse:?}");
    assert!(refuse.stderr.contains("--allow-base-mismatch"), "stderr: {refuse:?}");

    // Rebuild adopts the CURRENT base: re-imports it and updates meta.
    let out = run_with(&fx.env(), &NoopSpawn, &["rebuild", "demo", "--yes"]);
    assert_eq!(out.code, 0, "stderr: {}", out.stderr);
    // Oracle `verbRebuild`: the message names the base change.
    assert!(
        out.stdout
            .contains(&format!(", base {} → {}", &hash_a[..12], &hash_b[..12])),
        "stdout: {out:?}"
    );
    let meta = meta_of(&fx, "demo");
    assert_eq!(meta.get("baseHash").and_then(Value::as_str), Some(hash_b.as_str()));
    let gen = meta.get("generation").and_then(Value::as_str).unwrap();
    assert_ne!(gen, "gen-old-1", "generation must be bumped: {gen}");

    // The mismatch gate now passes: start succeeds against the adopted base.
    let start = run_with(&fx.env(), &FakeSpawn::new(), &["start", "demo"]);
    assert_eq!(start.code, 0, "stderr: {}", start.stderr);
    assert!(fx.bases_dir().join(&hash_b).join("root.qcow2").is_file());
}

#[test]
fn rebuild_base_verify_failure_leaves_tree_intact() {
    let fx = Fix::new("verify-fail");
    fx.install_fake_qemu_img();
    fx.synth_base(BASE_BYTES_V1);
    let hash = fx.import();
    let ws = fx.root.join("ws").display().to_string();
    fx.vm("demo", &hash, &ws);
    // Tamper the imported base's manifest: verifyBaseImage must refuse before
    // anything is rebuilt (fail-closed).
    let manifest = fx.bases_dir().join(&hash).join("base-manifest.json");
    std::fs::write(
        &manifest,
        format!(
            "{{\"schemaVersion\":1,\"version\":\"0.0.0\",\"arch\":\"x86_64\",\"hash\":\"{}\",\"files\":{{}}}}",
            "0".repeat(64)
        ),
    )
    .unwrap();
    let out = run_with(&fx.env(), &NoopSpawn, &["rebuild", "demo", "--yes"]);
    assert_eq!(out.code, 1, "{out:?}");
    assert!(out.stderr.contains("cannot rebuild: "), "stderr: {out:?}");
    // Overlay untouched: the refusal happened before materialization.
    assert_eq!(
        std::fs::read(fx.vm_dir("demo").join("overlay.qcow2")).unwrap(),
        b"old-overlay-bytes"
    );
}

#[test]
fn rebuild_refuses_base_missing_a_staged_file() {
    // R2-M12 regression: the old rebuild gate (`verify_base_image`) only
    // probed root.qcow2 + the manifest — a base missing vmlinuz.bin or
    // initramfs.bin passed and the rebuild destroyed the disks against a
    // broken base. Rebuild must use the store's full H-30 attestation
    // (every staged file present + manifest self-attestation).
    let fx = Fix::new("verify-partial");
    fx.install_fake_qemu_img();
    fx.synth_base(BASE_BYTES_V1);
    let hash = fx.import();
    let ws = fx.root.join("ws").display().to_string();
    fx.vm("demo", &hash, &ws);
    // Manifest and root.qcow2 intact; kernel gone (the partial-import shape
    // the weak gate waved through).
    std::fs::remove_file(fx.bases_dir().join(&hash).join("vmlinuz.bin")).unwrap();
    let out = run_with(&fx.env(), &NoopSpawn, &["rebuild", "demo", "--yes"]);
    assert_eq!(out.code, 1, "{out:?}");
    assert!(out.stderr.contains("cannot rebuild: "), "stderr: {out:?}");
    assert_eq!(
        std::fs::read(fx.vm_dir("demo").join("overlay.qcow2")).unwrap(),
        b"old-overlay-bytes",
        "refusal must precede any destruction"
    );
}

// ---- M6-R1 sync gate (the workspace disk is discarded) ----

#[test]
fn rebuild_refuses_uncertain_sync_without_override() {
    let fx = Fix::new("uncertain");
    fx.install_fake_qemu_img();
    fx.synth_base(BASE_BYTES_V1);
    let hash = fx.import();
    let ws = fx.root.join("ws").display().to_string();
    fx.vm("demo", &hash, &ws);
    vb_bin::uncertain::record(
        &fx.vm_dir("demo"),
        "the worker died without a clean stop",
        "2026-12-24T00:00:00Z",
    )
    .unwrap();
    let out = run_with(&fx.env(), &NoopSpawn, &["rebuild", "demo", "--yes"]);
    assert_eq!(out.code, 1, "stdout: {out:?}");
    assert!(
        out.stderr.contains("final guest-edit sync is unconfirmed"),
        "stderr: {out:?}"
    );
    assert_eq!(
        std::fs::read(fx.vm_dir("demo").join("overlay.qcow2")).unwrap(),
        b"old-overlay-bytes",
        "VM tree must be preserved"
    );

    // The explicit override proceeds.
    let out = run_with(
        &fx.env(),
        &NoopSpawn,
        &["rebuild", "demo", "--yes", "--force-after-uncertain-sync"],
    );
    assert_eq!(out.code, 0, "stderr: {}", out.stderr);

    // M-19: the forced rebuild discarded the disks the marker referred to —
    // the marker must be cleared, or the next destructive verb is poisoned
    // by uncertainty about state that no longer exists.
    assert!(
        vb_bin::uncertain::read(&fx.vm_dir("demo")).is_none(),
        "marker must be cleared after a successful rebuild"
    );
    // A second rebuild proceeds WITHOUT the override (no stale marker).
    let out = run_with(&fx.env(), &NoopSpawn, &["rebuild", "demo", "--yes"]);
    assert_eq!(out.code, 0, "stderr: {}", out.stderr);
}

// ---- --force on a live VM: the stop-first path ----

#[test]
fn rebuild_force_stops_live_vm_first() {
    let fx = Fix::new("force-live");
    fx.install_fake_qemu_img();
    fx.synth_base(BASE_BYTES_V1);
    let hash = fx.import();
    let ws = fx.root.join("ws").display().to_string();
    fx.vm("demo", &hash, &ws);
    let spawn = FakeSpawn::new();
    // Bring the VM up with a live worker (pidfile + worker.sock served by
    // the fake).
    let started = run_with(&fx.env(), &spawn, &["start", "demo"]);
    assert_eq!(started.code, 0, "stderr: {}", started.stderr);

    // No --force → exit 5 even though the worker is live.
    let refuse = run_with(&fx.env(), &spawn, &["rebuild", "demo", "--yes"]);
    assert_eq!(refuse.code, 5, "{refuse:?}");
    // The oracle's running prompt suffix names the stop.
    assert!(
        refuse.stderr.contains("(use --force to stop it first)"),
        "stderr: {refuse:?}"
    );

    // --force runs the graceful stop (vm.stop RPC), then rebuilds.
    let out = run_with(&fx.env(), &spawn, &["rebuild", "demo", "--yes", "--force"]);
    assert_eq!(out.code, 0, "stderr: {}", out.stderr);
    assert!(out.stdout.starts_with("rebuilt vm 'demo' (generation gen-"), "stdout: {out:?}");
    // The worker was stopped (pidfile gone) and the overlay re-created.
    assert!(!fx.vm_runtime_dir("demo").join("worker.pid").exists());
    let overlay = std::fs::read_to_string(fx.vm_dir("demo").join("overlay.qcow2")).unwrap();
    assert!(overlay.starts_with("args -f qcow2 "), "overlay re-created: {overlay:?}");
    // Derived state is now terminal: `ls` shows a clean stopped VM again.
    let ls = run_with(&fx.env(), &NoopSpawn, &["ls"]);
    assert_eq!(ls.code, 0, "stderr: {}", ls.stderr);
    assert!(ls.stdout.contains("demo\tstopped"), "stdout: {ls:?}");
}
