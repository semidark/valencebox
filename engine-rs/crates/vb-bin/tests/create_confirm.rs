//! `vb create` confirmation-gate parity (review surprise #2 / D-10): the TS
//! oracle prompts ONLY when the workspace falls outside the default allowlist
//! `<state-dir>/workspaces` (`core/arbitration.ts:173-191`, wired through
//! `runArbitration`'s `allowlist ??` fallback `:226` and `vb.ts:339-351`);
//! the Rust gate is `vb_arbitrate::gate_workspace_dir` wired in `cli.rs`.
//!
//! Contract under test:
//! * scripted create without `--yes` proceeds for the default workspace and
//!   for workspaces nested under `<state-dir>/workspaces` (no prompt at all,
//!   TTY or not);
//! * a user dir OUTSIDE the allowlist fails closed when stdin is not a TTY
//!   (exit 1, the oracle's two-line message);
//! * `--yes` bypasses the gate.
//!
//! The oracle's interactive TTY leg (`askYesNo`, prompt on stdout, `y`/`yes`
//! affirms) cannot be driven in-process — it needs a real TTY; the non-TTY
//! legs below are the fail-closed half of the same gate.

#![cfg(unix)]

use std::path::{Path, PathBuf};

use vb_bin::cli::Effects;
use vb_bin::envio::{MapEnv, SystemClock};
use vb_bin::mux_transport::MuxConnector;
use vb_bin::{run, RunOutput};
use vb_client::spawn::{Spawn, SpawnRequest, SpawnedWorker};
use vb_model::json::{parse, Value};
use vb_registry::GuestArch;

/// The synthetic base trio's digests, captured from the TS `computeBaseHash`
/// (same bytes as `tests/create.rs`; duplicated here so this file stays
/// self-contained).
const SYNTH_VMLINUZ: &[u8] = b"vmlinuz-bytes";
const SYNTH_INITRAMFS: &[u8] = b"initramfs-bytes";

/// Scratch dir under the system temp dir, unique per test (same convention as
/// `tests/create.rs`).
fn scratch(tag: &str) -> PathBuf {
    static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "vb-bin-create-confirm-{}-{}-{}",
        tag,
        std::process::id(),
        n
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// The staged `qemu-img` (built by `scripts/build-qemu.sh`); e2e tests skip
/// themselves when the staged tree is absent.
fn staged_qemu_img() -> Option<PathBuf> {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../stage/resources/qemu/linux/qemu-img");
    p.exists().then(|| std::fs::canonicalize(&p).unwrap())
}

struct Fix {
    root: PathBuf,
}

impl Fix {
    fn new(tag: &str) -> Fix {
        let root = scratch(tag);
        for dir in ["state", "runtime", "images", "resources"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        Fix { root }
    }

    /// A fixture that can complete a create end to end (real qcow2 base via
    /// the staged `qemu-img`).
    fn staged(tag: &str, qemu_img: &Path) -> Fix {
        let fx = Fix::new(tag);
        std::fs::create_dir_all(fx.root.join("resources/qemu/linux")).unwrap();
        std::os::unix::fs::symlink(qemu_img, fx.root.join("resources/qemu/linux/qemu-img"))
            .unwrap();
        std::fs::write(fx.root.join("images/vmlinuz.bin"), SYNTH_VMLINUZ).unwrap();
        std::fs::write(fx.root.join("images/initramfs.bin"), SYNTH_INITRAMFS).unwrap();
        let qcow = std::process::Command::new(qemu_img)
            .args(["create", "-f", "qcow2", "root.qcow2", "1M"])
            .current_dir(fx.root.join("images"))
            .output()
            .expect("staged qemu-img runs");
        assert!(qcow.status.success());
        fx
    }

    fn state_dir(&self) -> PathBuf {
        self.root.join("state")
    }

    fn vm_dir(&self, id: &str) -> PathBuf {
        self.state_dir().join("vms").join(id)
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
                    self.root.join("images").display().to_string(),
                ),
                (
                    "VALENCEBOX_RESOURCES_ROOT".to_string(),
                    self.root.join("resources").display().to_string(),
                ),
            ],
            // Every case below is scripted: stdin is never a TTY.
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

struct NoopSpawn;

impl Spawn for NoopSpawn {
    fn spawn(&self, _: &SpawnRequest<'_>) -> Result<SpawnedWorker, String> {
        Err("create never spawns a worker".to_string())
    }
    fn read_pidfile(&self, _: &str) -> Option<String> {
        None
    }
    fn log_tail(&self, _: &str, _: usize) -> String {
        String::new()
    }
}

fn run_create(env: &MapEnv, argv: &[&str]) -> RunOutput {
    static CONNECTOR: MuxConnector = MuxConnector;
    static CLOCK: SystemClock = SystemClock;
    let effects = Effects {
        connector: &CONNECTOR,
        spawn: &NoopSpawn,
        clock: &CLOCK,
        probe: &vb_arbitrate::DEFAULT_HOST_PROBE,
    };
    let owned: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
    run(&owned, env, &effects)
}

/// The oracle's gate refusal, byte-for-byte (TS `arbitration.ts:178-183` +
/// the `error: ` prefix `vb.ts:795` adds and `RunOutput::fail` mirrors).
fn expected_gate_refusal(ws: &str, state_ws: &str) -> String {
    format!(
        "error: vm workspace '{ws}' is outside the allowed roots [{state_ws}] \
         — the host dir is the canonical copy and guest edits land in it. Proceed?\n\
         refusing: stdin is not a TTY (pass --yes to confirm non-interactively)\n"
    )
}

// ---- the gate passes silently for allowlisted workspaces --------------------

#[test]
fn default_workspace_without_yes_proceeds_past_the_gate() {
    // No `--workspace`, no `--yes`, non-TTY: the per-VM default
    // `<state>/workspaces/<id>` nests inside the allowlist, so the oracle
    // never prompts (arbitration.ts:175-177). The create must reach the base
    // import — with this fixture's empty images dir it fails there, which is
    // exactly the proof that the gate let it through.
    let fx = Fix::new("default-no-yes");
    let out = run_create(&fx.env(), &["create", "vmdef"]);
    assert_eq!(out.code, 1, "stderr: {}", out.stderr);
    assert!(
        out.stderr.contains("base source missing"),
        "gate must not refuse; import should fail instead: {}",
        out.stderr
    );
    assert!(
        !out.stderr.contains("stdin is not a TTY")
            && !out.stderr.contains("outside the allowed roots"),
        "default workspace must not hit the gate: {}",
        out.stderr
    );
    // A gate/import refusal leaves nothing behind.
    assert!(!fx.vm_dir("vmdef").exists());
    assert!(!fx.state_dir().join("workspaces").join("vmdef").exists());
}

#[test]
fn workspace_under_state_workspaces_without_yes_proceeds() {
    // A user-supplied dir INSIDE the allowlist also needs no confirmation —
    // the gate is the `<state-dir>/workspaces` root, not "user-supplied".
    let fx = Fix::new("under-workspaces");
    let ws = fx.state_dir().join("workspaces").join("custom");
    let out = run_create(&fx.env(), &["create", "vmws", "--workspace", &ws.display().to_string()]);
    assert_eq!(out.code, 1, "stderr: {}", out.stderr);
    assert!(
        out.stderr.contains("base source missing"),
        "gate must pass: {}",
        out.stderr
    );
    assert!(
        !out.stderr.contains("stdin is not a TTY")
            && !out.stderr.contains("outside the allowed roots"),
        "allowlisted workspace must not hit the gate: {}",
        out.stderr
    );
}

#[test]
fn default_workspace_creates_without_yes_end_to_end() {
    // The full parity case: a scripted create without `--yes` on the default
    // workspace succeeds (skipped without the staged qemu-img).
    let Some(qemu_img) = staged_qemu_img() else {
        eprintln!("skip: staged qemu-img not built (scripts/build-qemu.sh)");
        return;
    };
    let fx = Fix::staged("default-e2e", &qemu_img);
    let out = run_create(&fx.env(), &["create", "vmdef"]);
    assert_eq!(out.code, 0, "stderr: {}", out.stderr);
    let ws = fx.state_dir().join("workspaces").join("vmdef");
    assert!(
        out.stdout.starts_with("created vm 'vmdef' (base ")
            && out.stdout.contains(&format!("workspace {}", ws.display())),
        "stdout: {}",
        out.stdout
    );
    // meta.json records the default workspace; nothing was prompted.
    let meta = parse(&std::fs::read_to_string(fx.vm_dir("vmdef").join("meta.json")).unwrap())
        .unwrap();
    assert_eq!(
        meta.get("workspaceDir").and_then(Value::as_str),
        Some(ws.display().to_string().as_str())
    );
    // The arch is not this test's point; it must merely be a valid one.
    let guest = meta.get("guest").and_then(Value::as_str).unwrap();
    assert!(GuestArch::parse(guest).is_some(), "guest: {guest}");
}

// ---- the gate fires (and fails closed off-TTY) outside the allowlist --------

#[test]
fn outside_workspace_fails_closed_off_tty_with_oracle_message() {
    let fx = Fix::new("outside-nontty");
    let ws = fx.root.join("ws");
    let ws_str = ws.display().to_string();
    let out = run_create(&fx.env(), &["create", "vmx", "--workspace", &ws_str]);
    assert_eq!(out.code, 1, "stderr: {}", out.stderr);
    let state_ws = fx.state_dir().join("workspaces").display().to_string();
    assert_eq!(
        out.stderr,
        expected_gate_refusal(&ws_str, &state_ws),
        "the oracle's gate message must be byte-exact"
    );
    // The gate runs before the workspace dir and the VM are created.
    assert!(!ws.exists(), "refused create must not create the workspace");
    assert!(!fx.vm_dir("vmx").exists());
}

#[test]
fn inside_state_dir_but_outside_workspaces_still_gates() {
    // The allowlist is `<state-dir>/workspaces`, NOT the state dir: a dir
    // inside the state tree but outside `workspaces/` still prompts (and
    // fails closed here).
    let fx = Fix::new("state-dir-not-allowlist");
    let ws = fx.state_dir().join("foo");
    let out = run_create(&fx.env(), &["create", "vmfoo", "--workspace", &ws.display().to_string()]);
    assert_eq!(out.code, 1, "stderr: {}", out.stderr);
    assert!(
        out.stderr.contains("stdin is not a TTY")
            && out.stderr.contains("outside the allowed roots"),
        "stderr: {}",
        out.stderr
    );
}

#[test]
fn yes_skips_the_gate_for_outside_workspace() {
    // `--yes` is the gate's only bypass (arbitration.ts:181): the outside dir
    // proceeds to the base import (which this fixture fails, proving the gate
    // was skipped rather than refused).
    let fx = Fix::new("outside-yes");
    let ws = fx.root.join("ws");
    let out = run_create(
        &fx.env(),
        &["create", "vmx", "--workspace", &ws.display().to_string(), "--yes"],
    );
    assert_eq!(out.code, 1, "stderr: {}", out.stderr);
    assert!(
        out.stderr.contains("base source missing"),
        "gate must be skipped: {}",
        out.stderr
    );
    assert!(
        !out.stderr.contains("stdin is not a TTY"),
        "stderr: {}",
        out.stderr
    );
}

#[test]
fn yes_still_creates_end_to_end_outside_allowlist() {
    // The bypass path end to end (skipped without the staged qemu-img).
    let Some(qemu_img) = staged_qemu_img() else {
        eprintln!("skip: staged qemu-img not built (scripts/build-qemu.sh)");
        return;
    };
    let fx = Fix::staged("outside-yes-e2e", &qemu_img);
    let ws = fx.root.join("ws");
    let out = run_create(
        &fx.env(),
        &["create", "vmx", "--workspace", &ws.display().to_string(), "--yes"],
    );
    assert_eq!(out.code, 0, "stderr: {}", out.stderr);
    assert!(out
        .stdout
        .contains(&format!("workspace {}", ws.display())));
    assert!(ws.is_dir());
}