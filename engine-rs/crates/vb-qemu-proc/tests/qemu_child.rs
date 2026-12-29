//! Integration tests for [`QemuChild`]: exit-code/signal capture, the
//! force-stop ladder (SIGTERM → grace → SIGKILL), idempotency,
//! `running()` transitions, pid reporting, argv passthrough (via the
//! `vb_qemu` profile fns), missing-binary typing, and `Stdio::from(File)`
//! plumbing.
//!
//! No QEMU involved: the fakes are `/bin/sh` (exit-code contract + force-stop
//! scripts) and `/bin/sleep` (the running-before-stop probes) — POSIX-standard
//! on every target platform (the GH macOS runner has no `/bin/true`/`/bin/false`).
//!
//! Env hygiene: NO test in this file mutates process env, so the
//! env-isolation proof lives in its own test binary
//! (`tests/env_isolation.rs`, same pattern as vb-qemu-img).

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use vb_qemu_proc::{ExitInfo, QemuChild, SpawnError, SpawnSpec};

/// Hard-coded `/tmp` base (same convention as vb-qemu-img's tests).
/// Uniquified per test: pid + nanos + a per-process counter + tag.
static DIR_SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock")
        .as_nanos();
    let seq = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = PathBuf::from("/tmp").join(format!(
        "vb-qemu-proc-{tag}-{}-{nanos}-{seq}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

/// Removes the temp dir on drop (including on test failure).
struct Guard(PathBuf);

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Write an executable `#!/bin/sh` fake script into `dir`.
fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write fake script");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
        .expect("chmod fake script");
    path
}

/// argv for spawning `script` through the stable `/bin/sh` interpreter:
/// `["<script>"]`. The script is read as *data* by sh, never execve'd
/// directly. This dodges the ext4 **ETXTBSY** ("Text file busy") race that
/// `execve`-ing a freshly written script hits under parallel test load
/// (reproduced: ~5–10% of direct spawns; 0% via this path — the execve
/// target is the stable `/bin/sh` binary, which is never written to).
/// Production spawns the staged QEMU binary directly; this wrapper is a
/// test-harness detail only.
fn sh_argv(script: &Path) -> Vec<String> {
    vec![script.to_str().expect("utf8 temp path").to_string()]
}

// 1. Natural exit: exit code capture. The GH macOS runner has no
// `/bin/true`, so the contract runs through the stable `/bin/sh` interpreter
// (`exit 0`), the same fixture shape as the shell tests below.
#[tokio::test]
async fn true_exits_with_code_zero() {
    let mut child = QemuChild::spawn(SpawnSpec::new(
        "/bin/sh",
        vec!["-c".into(), "exit 0".into()],
    ))
    .expect("spawn sh -c exit 0");
    let info = child.exited().await;
    assert_eq!(info, ExitInfo { code: Some(0), signal: None });
    assert_eq!(info.to_string(), "exit code 0");
}

// 2. Natural exit: non-zero code capture (ditto: `/bin/false` is present
// nowhere it needs to be on the hosted runners).
#[tokio::test]
async fn false_exits_with_code_one() {
    let mut child = QemuChild::spawn(SpawnSpec::new(
        "/bin/sh",
        vec!["-c".into(), "exit 1".into()],
    ))
    .expect("spawn sh -c exit 1");
    let info = child.exited().await;
    assert_eq!(info, ExitInfo { code: Some(1), signal: None });
}

// 3. Natural exit: explicit shell exit code.
#[tokio::test]
async fn shell_exit_code_is_captured() {
    let mut child = QemuChild::spawn(SpawnSpec::new(
        "/bin/sh",
        vec!["-c".into(), "exit 7".into()],
    ))
    .expect("spawn sh");
    let info = child.exited().await;
    assert_eq!(info, ExitInfo { code: Some(7), signal: None });
}

// 4. Force-stop mid-run: the child dies from the group SIGTERM.
#[tokio::test]
async fn force_stop_sends_sigterm_to_the_group() {
    let mut child = QemuChild::spawn(SpawnSpec::new("/bin/sleep", vec!["30".into()]))
        .expect("spawn sleep");
    assert!(child.running(), "sleep 30 must still be running");
    let info = child.force_stop().await;
    assert_eq!(info, ExitInfo { code: None, signal: Some(15) });
    assert!(!child.running());
}

// 5. Force-stop escalation: a TERM-ignoring child survives the SIGTERM;
//    the grace must expire and SIGKILL must land.
#[tokio::test]
async fn sigterm_ignorer_escalates_to_sigkill_after_grace() {
    let dir = temp_dir("sigkill");
    let guard = Guard(dir.clone());
    // The shell traps (ignores) TERM; the loop keeps respawning `sleep`
    // so the group never becomes quiet. SIGTERM cannot kill it, so the
    // grace must expire and SIGKILL must terminate the group.
    //
    // Readyfile handshake: the script installs the trap and *then*
    // writes the readyfile, so by the time the test observes the
    // readyfile the trap is guaranteed to be in effect. Without this,
    // force_stop's group SIGTERM could arrive before dash executes
    // `trap '' TERM` and the child would die from SIGTERM (signal 15)
    // instead of escalating to SIGKILL (signal 9) — a real race seen in
    // the first suite run.
    let readyfile = dir.join("ready");
    let script = write_script(
        &dir,
        "stubborn.sh",
        &format!(
            "trap '' TERM\necho ok > {}\nwhile :; do sleep 1; done",
            readyfile.display()
        ),
    );
    // Spawn via the stable /bin/sh interpreter (sh_argv): the script is
    // read as data, never execve'd directly, which avoids the ext4
    // ETXTBSY race on a freshly written script.
    let mut spec = SpawnSpec::new("/bin/sh", sh_argv(&script));
    spec.kill_grace = Duration::from_millis(150);
    let mut child = QemuChild::spawn(spec).expect("spawn stubborn script");
    // Wait until the trap is installed (readyfile written by the script).
    let deadline = Instant::now() + Duration::from_secs(5);
    while !readyfile.exists() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        readyfile.exists(),
        "readyfile never appeared (trap not installed)"
    );
    let start = Instant::now();
    let info = child.force_stop().await;
    let elapsed = start.elapsed();
    assert_eq!(info.signal, Some(9), "SIGKILL must follow the expired grace");
    assert!(
        elapsed >= Duration::from_millis(150),
        "grace not honoured: {elapsed:?}"
    );
    drop(guard);
}

// 6. Force-stop idempotency: repeat calls return the cached disposition
//    without re-signalling.
#[tokio::test]
async fn force_stop_is_idempotent() {
    let mut child = QemuChild::spawn(SpawnSpec::new("/bin/sleep", vec!["30".into()]))
        .expect("spawn sleep");
    let first = child.force_stop().await;
    let second = child.force_stop().await;
    let third = child.force_stop().await;
    assert_eq!(first, second);
    assert_eq!(second, third);
    assert_eq!(first, ExitInfo { code: None, signal: Some(15) });
}

// 7. exited() after natural exit is repeatable (cached, no ECHILD).
#[tokio::test]
async fn exited_after_natural_exit_is_repeatable() {
    let mut child = QemuChild::spawn(SpawnSpec::new(
        "/bin/sh",
        vec!["-c".into(), "exit 5".into()],
    ))
    .expect("spawn sh");
    let first = child.exited().await;
    let second = child.exited().await;
    assert_eq!(first, ExitInfo { code: Some(5), signal: None });
    assert_eq!(first, second);
}

// 8. running() transitions: force-stop flips it, and a *natural* exit
//    flips it even when nobody collected the status yet.
#[tokio::test]
async fn running_tracks_lifecycle() {
    // Phase 1: force-stop transition.
    let mut child = QemuChild::spawn(SpawnSpec::new("/bin/sleep", vec!["30".into()]))
        .expect("spawn sleep");
    assert!(child.running());
    child.force_stop().await;
    assert!(!child.running());

    // Phase 2: natural exit, status uncollected.
    let mut child = QemuChild::spawn(SpawnSpec::new(
        "/bin/sh",
        vec!["-c".into(), "exit 0".into()],
    ))
    .expect("spawn sh");
    let deadline = Instant::now() + Duration::from_secs(5);
    while child.running() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!child.running(), "running() never observed the natural exit");
    let info = child.exited().await;
    assert_eq!(info.code, Some(0));
}

// 9. pid(): the handle's pid is the child's own pid ($$ of the script).
#[tokio::test]
async fn pid_matches_the_script_pid() {
    let dir = temp_dir("pid");
    let guard = Guard(dir.clone());
    let pidfile = dir.join("pid");
    let script = write_script(
        &dir,
        "pid.sh",
        &format!("echo $$ > {}\nsleep 30", pidfile.display()),
    );
    let mut child = QemuChild::spawn(SpawnSpec::new("/bin/sh", sh_argv(&script)))
        .expect("spawn pid script");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !pidfile.exists() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(pidfile.exists(), "pidfile never appeared");
    let reported: u32 = std::fs::read_to_string(&pidfile)
        .expect("read pidfile")
        .trim()
        .parse()
        .expect("parse pid");
    assert_eq!(child.pid(), reported);
    child.force_stop().await;
    drop(guard);
}

// 10. argv passthrough: the SpawnSpec argv reaches the child verbatim,
//     driven by real vb-qemu builder fns (not a hand-picked literal).
#[tokio::test]
async fn argv_passthrough_from_vb_qemu_builder() {
    let dir = temp_dir("argv");
    let guard = Guard(dir.clone());
    let dump = dir.join("argv.dump");
    // x86-64 under the TCG fallback selects the pc (i440fx) machine,
    // which uses the PCI bus suffix (vb_qemu::profile semantics).
    let machine = vb_qemu::machine_for(vb_qemu::Arch::X86_64, "tcg,thread=multi");
    assert_eq!(machine, vb_qemu::Machine::Pc);
    let argv = vec![
        "-machine".to_string(),
        vb_qemu::machine_arg(machine, vb_qemu::Arch::X86_64).to_string(),
        vb_qemu::virtio_suffix(machine).to_string(),
    ];
    let script = write_script(
        &dir,
        "dump.sh",
        &format!("printf '%s\\n' \"$@\" > {}", dump.display()),
    );
    // `sh dump.sh <argv…>`: the builder argv lands in the script's `$@`.
    let mut sh_args = sh_argv(&script);
    sh_args.extend(argv);
    let mut child = QemuChild::spawn(SpawnSpec::new("/bin/sh", sh_args))
        .expect("spawn dump script");
    child.exited().await;
    let dumped = std::fs::read_to_string(&dump).expect("read argv dump");
    assert_eq!(dumped.lines().collect::<Vec<_>>(), ["-machine", "pc", "-pci"]);
    drop(guard);
}

// 11. Missing binary is typed (ENOENT -> SpawnError::MissingBinary).
#[tokio::test]
async fn missing_binary_is_typed() {
    let dir = temp_dir("missing");
    let guard = Guard(dir.clone());
    let bogus = dir.join("qemu-system-x86_64-not-there");
    let err = QemuChild::spawn(SpawnSpec::new(bogus.clone(), vec![]))
        .expect_err("spawn of a missing binary must fail");
    match &err {
        SpawnError::MissingBinary { path, source } => {
            assert_eq!(path, &bogus);
            assert_eq!(source.kind(), std::io::ErrorKind::NotFound);
        }
        other => panic!("expected MissingBinary, got {other:?}"),
    }
    drop(guard);
}

// 12. Stdio::from(File) targets are honored (stdout/stderr plumbing).
#[tokio::test]
async fn file_stdio_targets_are_honored() {
    let dir = temp_dir("stdio");
    let guard = Guard(dir.clone());
    let out = dir.join("out.txt");
    let err_file = dir.join("err.txt");
    let mut spec = SpawnSpec::new(
        "/bin/sh",
        vec!["-c".into(), "echo out; echo err >&2".into()],
    );
    spec.stdout = std::process::Stdio::from(std::fs::File::create(&out).expect("create out file"));
    spec.stderr = std::process::Stdio::from(
        std::fs::File::create(&err_file).expect("create err file"),
    );
    let mut child = QemuChild::spawn(spec).expect("spawn sh");
    child.exited().await;
    assert_eq!(std::fs::read_to_string(&out).expect("read out"), "out\n");
    assert_eq!(std::fs::read_to_string(&err_file).expect("read err"), "err\n");
    drop(guard);
}