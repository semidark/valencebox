//! A `vb start` REFUSED by a pre-boot gate must not leave the VM refusing
//! destructive verbs. The gate refusal (base-hash check, egress config error,
//! …) makes the worker exit during its §2 config-load phase with a
//! `failed/config-error` last-exit BEFORE QEMU ever spawns — the guest never
//! booted, so it cannot hold edits the host lacks. The previous clean stop's
//! sync certainty therefore stands: `vb rebuild` and `vb rm` proceed WITHOUT
//! `--force-after-uncertain-sync`.
//!
//! Regression: the M6-R1 sync gate (`uncertain::status_uncertainty`) treated
//! every `failed` state as uncertain, so a gate-refused `vb start` after a
//! clean `vb stop` stranded the VM behind the override flag with "the last
//! worker run failed" — wrong UX: the last run that could have touched the
//! guest ended cleanly.
//!
//! Fixture choreography mirrors the live sequence: clean user-stop (last-exit
//! `stopped(user-stop)`, marker cleared) → gate-refused start — simulated
//! with the WORKER'S OWN `record_config_error` (the exact file the native
//! workerd writes before `exit 1`) → destructive verb. A genuine post-boot
//! failure (`failed/qemu-exit`) must still refuse.
//!
//! The fixtures drive the real CLI against a shell-script fake `qemu-img`
//! (needs `/bin/sh`, same convention as `tests/rebuild.rs`).
#![cfg(unix)]

use std::path::PathBuf;

use vb_bin::base::import_base;
use vb_bin::cli::Effects;
use vb_bin::envio::{MapEnv, SystemClock};
use vb_bin::mux_transport::MuxConnector;
use vb_bin::{run, RunOutput};
use vb_client::spawn::{Spawn, SpawnRequest, SpawnedWorker};
use vb_paths::Platform;

/// Synthetic base trio (same convention as `tests/rebuild.rs`).
const BASE_BYTES_V1: &[u8] = b"rebuild-root-v1";
const VMLINUZ_BYTES: &[u8] = b"rebuild-vmlinuz";
const INITRD_BYTES: &[u8] = b"rebuild-initramfs";

/// Fake `qemu-img`: supports the `create` subcommand only (overlay +
/// workspace), writes its argv INTO the created image (identical to
/// `tests/rebuild.rs`).
const FAKE_QEMU_IMG_SH: &str = r#"#!/bin/sh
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
    -f|-F|-b) ;;
    *)
      case "$a" in
        -f|-F|-b) ;;
        *M) ;;
        *) target="$a" ;;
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
        static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("vb-bin-refused-{tag}-{}-{n}", std::process::id()));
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

    /// The synthetic base trio (current images dir).
    fn synth_base(&self) {
        std::fs::write(self.images_dir().join("root.qcow2"), BASE_BYTES_V1).unwrap();
        std::fs::write(self.images_dir().join("vmlinuz.bin"), VMLINUZ_BYTES).unwrap();
        std::fs::write(self.images_dir().join("initramfs.bin"), INITRD_BYTES).unwrap();
    }

    /// Content-addressed import of the current images (oracle `importBase`).
    fn import(&self) -> String {
        import_base(
            &self.bases_dir(),
            &self.images_dir(),
            vb_hash::Arch::X86_64,
            "0.0.0",
        )
        .unwrap()
        .hash
    }

    /// A registered VM: meta.json + `never` boot marker + old dummy disks so
    /// a rebuild's replacement is observable (like `tests/rebuild.rs`).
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
        for (name, bytes) in [
            ("overlay.qcow2", b"old-overlay-bytes".as_slice()),
            ("workspace.qcow2", b"old-workspace-bytes"),
            ("seed.img", b"old-seed-bytes"),
        ] {
            std::fs::write(dir.join(name), bytes).unwrap();
        }
    }

    /// Install the fake `qemu-img` at the staged path the CLI resolves
    /// (`resources/qemu/<platform>/`; the win32 name is unreachable — this
    /// suite is `#![cfg(unix)]`).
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

/// The VM is not running in these tests, so no worker must ever be spawned.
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

// ---- fixtures for the recorded last-exit sequence -------------------------

/// `state/last-exit` written by a clean `vb stop` (`stopped(user-stop)`).
fn write_clean_stop_last_exit(fx: &Fix, id: &str) {
    let dir = fx.vm_dir(id).join("state");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("last-exit"),
        r#"{"kind":"stopped","reason":"user-stop","at":"2026-12-24T00:00:00Z"}"#,
    )
    .unwrap();
}

/// A genuine post-boot failure: QEMU ran and exited (crash / stop-timeout
/// tail). Must stay uncertain.
fn write_qemu_exit_last_exit(fx: &Fix, id: &str) {
    let dir = fx.vm_dir(id).join("state");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("last-exit"),
        r#"{"kind":"failed","failure":"qemu-exit","exitCode":1,"at":"2026-12-24T00:00:00Z"}"#,
    )
    .unwrap();
}

/// Simulate the gate-refused `vb start`: the worker's OWN config-error
/// recorder writes the byte-faithful `failed/config-error` last-exit before
/// `exit 1` (the guest never booted — QEMU was never spawned).
fn record_gate_refused_start(fx: &Fix, id: &str) {
    vb_workerd::gates::record_config_error(
        &fx.vm_dir(id),
        "base image check failed: registered base is no longer attested",
        "2026-12-24T00:00:00Z",
    )
    .expect("record_config_error");
}

// ---- the regression under test -------------------------------------------

#[test]
fn rm_proceeds_after_gate_refused_start_following_clean_stop() {
    let fx = Fix::new("rm");
    fx.synth_base();
    let hash = fx.import();
    let ws = fx.root.join("ws").display().to_string();
    fx.vm("demo", &hash, &ws);
    // Clean user-stop, then a start refused by the base gate (config error).
    write_clean_stop_last_exit(&fx, "demo");
    record_gate_refused_start(&fx, "demo");

    let out = run_with(&fx.env(), &NoopSpawn, &["rm", "demo", "--yes"]);
    assert_eq!(out.code, 0, "stdout: {out:?}");
    assert!(
        out.stdout.starts_with("deleted vm 'demo'"),
        "stdout: {out:?}"
    );
    assert!(!fx.vm_dir("demo").exists(), "VM dir must be removed");
}

#[test]
fn rebuild_proceeds_after_gate_refused_start_following_clean_stop() {
    let fx = Fix::new("rebuild");
    fx.install_fake_qemu_img();
    fx.synth_base();
    let hash = fx.import();
    let ws = fx.root.join("ws").display().to_string();
    fx.vm("demo", &hash, &ws);
    // Clean user-stop, then a start refused by the base gate (config error).
    write_clean_stop_last_exit(&fx, "demo");
    record_gate_refused_start(&fx, "demo");

    let out = run_with(&fx.env(), &NoopSpawn, &["rebuild", "demo", "--yes"]);
    assert_eq!(out.code, 0, "stderr: {out:?}");
    assert!(
        out.stdout.starts_with("rebuilt vm 'demo' (generation gen-"),
        "stdout: {out:?}"
    );
    // The rebuild re-materialized the disks.
    let overlay = std::fs::read_to_string(fx.vm_dir("demo").join("overlay.qcow2")).unwrap();
    assert!(overlay.starts_with("args -f qcow2 "), "rebuilt: {overlay:?}");
}

#[test]
fn rebuild_and_rm_still_refuse_after_post_boot_failure() {
    // A real post-boot failure (QemuExit) — the workspace qcow2 may hold
    // guest edits, so the certainty change must NOT weaken this path.
    let fx = Fix::new("postboot");
    fx.install_fake_qemu_img();
    fx.synth_base();
    let hash = fx.import();
    let ws = fx.root.join("ws").display().to_string();
    fx.vm("demo", &hash, &ws);
    write_qemu_exit_last_exit(&fx, "demo");

    let rm = run_with(&fx.env(), &NoopSpawn, &["rm", "demo", "--yes"]);
    assert_eq!(rm.code, 1, "stdout: {rm:?}");
    assert!(rm.stderr.contains("the last worker run failed"), "stderr: {rm:?}");
    assert!(fx.vm_dir("demo").exists(), "VM dir must be preserved");

    let rebuild = run_with(&fx.env(), &NoopSpawn, &["rebuild", "demo", "--yes"]);
    assert_eq!(rebuild.code, 1, "stdout: {rebuild:?}");
    assert!(
        rebuild.stderr.contains("the last worker run failed"),
        "stderr: {rebuild:?}"
    );
    let overlay = std::fs::read_to_string(fx.vm_dir("demo").join("overlay.qcow2")).unwrap();
    assert_eq!(overlay, "old-overlay-bytes", "VM tree must be preserved");

    // The explicit override still proceeds (unchanged escape hatch).
    let forced = run_with(
        &fx.env(),
        &NoopSpawn,
        &["rebuild", "demo", "--yes", "--force-after-uncertain-sync"],
    );
    assert_eq!(forced.code, 0, "stderr: {}", forced.stderr);
}

#[test]
fn gate_refused_start_does_not_clear_a_recorded_uncertainty_marker() {
    // A prior UNCERTAIN stop recorded the durable marker; the refused start
    // must not silently launder it — the marker still refuses.
    let fx = Fix::new("marker");
    fx.install_fake_qemu_img();
    fx.synth_base();
    let hash = fx.import();
    let ws = fx.root.join("ws").display().to_string();
    fx.vm("demo", &hash, &ws);
    vb_bin::uncertain::record(
        &fx.vm_dir("demo"),
        "stop grace window expired",
        "2026-12-24T00:00:00Z",
    )
    .unwrap();
    record_gate_refused_start(&fx, "demo");

    let out = run_with(&fx.env(), &NoopSpawn, &["rebuild", "demo", "--yes"]);
    assert_eq!(out.code, 1, "stdout: {out:?}");
    assert!(
        out.stderr.contains("a previous stop attempt recorded unconfirmed sync"),
        "stderr: {out:?}"
    );
    assert!(fx.vm_dir("demo").exists(), "VM dir must be preserved");
}
