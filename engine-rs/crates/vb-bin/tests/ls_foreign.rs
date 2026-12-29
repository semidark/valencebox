//! `vb ls` foreign-qemu contract, pinned to the TS oracle
//! (`sandbox/src/cli/vb.ts:267-318` `verbLs` +
//! `sandbox/src/core/registry.ts:784-857` `reconcile`).
//!
//! Oracle semantics both ports share:
//!   1. `ls` always reconciles first — the foreign-qemu scan (the `/proc`
//!      walk on Linux) runs unconditionally, with no cached state and no
//!      dependency on the registry's contents (`vb.ts:271`,
//!      `registry.ts:788`; `cli.rs:455-457`, `registry.rs:334-339`).
//!      A QEMU process matching no VM dir is reported, NEVER killed
//!      (`registry.ts:800-802`, `registry.rs:344-351`).
//!   2. An EMPTY registry short-circuits `ls` BEFORE the reconcile side
//!      lines print: `vb ls` emits only the "no vms" hint, so the
//!      foreign/reaped/recorded lines are suppressed (`vb.ts:273-276`
//!      before `vb.ts:315-317`; `cli.rs:459-461` before `cli.rs:483-491`).
//!
//! Consequence (the observed "regression" report): after `vb rm` removes
//! the LAST registry entry, `vb ls` stops listing foreign QEMU processes —
//! the TS oracle behaves identically (verified end-to-end against
//! `sandbox/dist/cli/vb.js`), so this is intended behavior, not a bug.
//! The tests below pin both halves: foreign qemus ARE listed while the
//! registry is non-empty, and are suppressed once it is empty.

// `Path` is only used by the linux-cfg'd helpers below (`vb`, 
// `add_never_booted_vm`); a macos/win32 clippy build must not see it as an
// unused import (hosted macos run 52443156718, `-D warnings`).
#[cfg(target_os = "linux")]
use std::path::Path;
use std::path::PathBuf;

use vb_bin::envio::MapEnv;

#[cfg(target_os = "linux")]
use std::process::{Command, Stdio};
#[cfg(target_os = "linux")]
use std::time::{Duration, Instant};

/// Unique scratch root per fixture (parallel test threads share this pid;
/// the tag + counter keeps same-tag fixtures from deleting each other's
/// tree — same rationale as `tests/cli.rs`'s `Fix`).
fn scratch(tag: &str) -> PathBuf {
    static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!("vb-bin-ls-foreign-{tag}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    for dir in ["state", "state/vms", "state/bases", "runtime", "images", "resources"] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
    }
    root
}

// ---- empty-registry hint (all platforms, in-process) --------------------------

/// The oracle's `verbLs` early return (`vb.ts:273-276`): an empty registry
/// prints exactly the no-vms hint, exit 0. This is the stdout half of the
/// observed post-`rm` behavior — the foreign lines were never going to
/// print on an empty registry in either implementation.
#[test]
fn empty_registry_ls_prints_no_vms_hint() {
    let root = scratch("empty");
    let env = MapEnv {
        vars: vec![("HOME".to_string(), root.display().to_string())],
        stdin_tty: false,
        exec_path: "/usr/local/bin/vb".to_string(),
    };
    let argv: Vec<String> = [
        "ls",
        "--state-dir",
        root.join("state").to_str().unwrap(),
        "--runtime-dir",
        root.join("runtime").to_str().unwrap(),
    ]
    .iter()
    .map(|s| (*s).to_string())
    .collect();
    let out = vb_bin::run(&argv, &env, &vb_bin::real_effects());
    assert_eq!(out.code, 0);
    assert_eq!(out.stdout, format!("{}\n", vb_cli::messages::no_vms_hint()));
    let _ = std::fs::remove_dir_all(&root);
}

// ---- foreign-qemu listing before/after the last rm (Linux: real /proc scan) ---

/// A sha256-hex-shaped base hash (meta.json shape only — the fixture never
/// boots, so the base gate is irrelevant).
#[cfg(target_os = "linux")]
const BASE_HASH: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

/// Run the real `vb-bin` binary against the scratch root; returns
/// (stdout, stderr, exit code).
#[cfg(target_os = "linux")]
fn vb(root: &Path, args: &[&str]) -> (String, String, i32) {
    let out = Command::new(env!("CARGO_BIN_EXE_vb-bin"))
        .args(args)
        .arg("--state-dir")
        .arg(root.join("state"))
        .arg("--runtime-dir")
        .arg(root.join("runtime"))
        .output()
        .expect("run vb-bin");
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code().unwrap_or(-1),
    )
}

/// A registered VM that was never booted: meta.json + `boot-generation`
/// "never" (plain `stopped`, so `rm` needs no force). Directory-as-truth —
/// no QEMU, no worker, no base image involved.
#[cfg(target_os = "linux")]
fn add_never_booted_vm(root: &Path, id: &str) {
    let dir = root.join("state").join("vms").join(id);
    std::fs::create_dir_all(&dir).unwrap();
    let ws = root
        .join("ws")
        .display()
        .to_string()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    std::fs::write(
        dir.join("meta.json"),
        format!(
            "{{\"schemaVersion\":1,\"id\":\"{id}\",\"name\":\"{id}\",\
             \"created\":\"2026-01-01T00:00:00Z\",\"baseHash\":\"{BASE_HASH}\",\
             \"guest\":\"x86_64\",\"workspaceDir\":\"{ws}\",\
             \"generation\":\"gen-1\",\"workspaceMb\":1024,\
             \"spec\":{{\"memMb\":1024,\"smp\":2}}}}",
        ),
    )
    .unwrap();
    std::fs::write(dir.join("boot-generation"), "never").unwrap();
}

/// A decoy process whose argv[0] looks like a foreign QEMU binary
/// (`bash -c 'exec -a qemu-system-x86_64 sleep 120'`): the reconcile scan
/// matches any argv element against the oracle's `QEMU_ARG_RE`
/// (`registry.ts:221,243`), not the executable itself. The decoy matches no
/// VM dir, so reconcile must report it as foreign and NEVER kill it.
#[cfg(target_os = "linux")]
struct Decoy {
    child: std::process::Child,
    pid: u32,
}

#[cfg(target_os = "linux")]
impl Decoy {
    fn spawn() -> Self {
        let child = Command::new("bash")
            .args(["-c", "exec -a qemu-system-x86_64 sleep 120"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn decoy");
        let pid = child.id();
        // The bash → sleep exec rename is visible in /proc a moment later;
        // poll until the scan would see the foreign-looking cmdline.
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let cmdline = std::fs::read_to_string(format!("/proc/{pid}/cmdline")).unwrap_or_default();
            if cmdline.contains("qemu-system-x86_64") {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "decoy pid {pid} never showed the foreign-looking cmdline"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        Self { child, pid }
    }

    fn alive(&self) -> bool {
        std::fs::metadata(format!("/proc/{}", self.pid)).is_ok()
    }
}

#[cfg(target_os = "linux")]
impl Drop for Decoy {
    fn drop(&mut self) {
        // Kill ONLY the decoy this test started (never a host qemu).
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The full observed sequence, end to end against the real binary:
/// `ls` lists the foreign decoy while a VM is registered, `rm` removes the
/// last VM, and `ls` then prints only the no-vms hint — the oracle's
/// empty-registry short-circuit (`vb.ts:273-276`), which TS exhibits
/// identically. The decoy is never killed in between (foreign = report-only).
#[cfg(target_os = "linux")]
#[test]
fn ls_lists_foreign_qemu_and_suppresses_it_after_last_vm_removed() {
    let root = scratch("seq");
    let decoy = Decoy::spawn();
    let pid = decoy.pid;
    let foreign_line = format!("foreign qemu (no vm dir): pid {pid}");

    // 1. Registry non-empty → the VM is listed AND the foreign qemu is
    //    reported on stderr (oracle `verbLs`, vb.ts:285-317).
    add_never_booted_vm(&root, "foreignvm");
    let (stdout, stderr, code) = vb(&root, &["ls"]);
    assert_eq!(code, 0, "ls failed: {stderr}");
    assert!(stdout.contains("foreignvm\t"), "vm row missing: {stdout}");
    assert!(stderr.contains(&foreign_line), "foreign qemu not reported: {stderr}");

    // 2. Remove the LAST registry entry.
    let (stdout, stderr, code) = vb(&root, &["rm", "foreignvm", "--yes"]);
    assert_eq!(code, 0, "rm failed: {stderr}");
    assert!(stdout.contains("deleted vm 'foreignvm'"), "rm output: {stdout}");

    // 3. Registry empty → the oracle's short-circuit: exactly the no-vms
    //    hint, and NO foreign line (the suppressed listing is intended —
    //    TS `vb.ts:273-276` returns before `vb.ts:317`).
    let (stdout, stderr, code) = vb(&root, &["ls"]);
    assert_eq!(code, 0, "ls failed: {stderr}");
    assert_eq!(
        stdout,
        format!("{}\n", vb_cli::messages::no_vms_hint()),
        "empty-registry ls must print only the hint: {stdout}"
    );
    assert!(
        !stderr.contains("foreign qemu"),
        "foreign line must be suppressed on an empty registry: {stderr}"
    );

    // 4. The foreign process was only ever REPORTED — never killed
    //    (`registry.ts:800-802`: foreign entries skip every guard and the
    //    kill path).
    assert!(decoy.alive(), "the foreign decoy must survive reconcile");

    let _ = std::fs::remove_dir_all(&root);
}
