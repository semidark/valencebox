//! Env-isolation proof for [`QemuChild::spawn`]: the child environment is
//! cleared (`.env_clear()`) — poisoned proxy variables never reach the
//! child — and `HOME` is passed through when (and only when) the parent
//! has it.
//!
//! This test binary mutates process env (`set_var`/`remove_var`), so it
//! lives alone (same pattern as vb-qemu-img's `tests/env_hygiene.rs`):
//! the other test binaries never touch env, and this binary runs a
//! single `#[tokio::test]`, so `set_var` is uncontended.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use vb_qemu_proc::{QemuChild, SpawnSpec};

/// Marker value poisoned into every proxy variable; if `.env_clear()`
/// ever regresses, the marker shows up in the child's env dump.
const MARKER: &str = "vb-qemu-proc-env-isolation-marker";

const PROXY_VARS: [&str; 5] = [
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "http_proxy",
    "https_proxy",
];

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

/// argv for spawning `script` through the stable `/bin/sh` interpreter
/// (read as data, never execve'd directly). Dodges the ext4 ETXTBSY race
/// on freshly written scripts under parallel load (reproduced: ~5–10% of
/// direct spawns; 0% via this path). Test-harness detail only.
fn sh_argv(script: &Path) -> Vec<String> {
    vec![script.to_str().expect("utf8 temp path").to_string()]
}

#[tokio::test]
async fn child_env_is_cleared_with_home_passthrough() {
    // Poison the proxy variables in the PARENT env, then set HOME.
    for var in PROXY_VARS {
        std::env::set_var(var, MARKER);
    }
    std::env::set_var("HOME", "/tmp/vb-qemu-proc-env-home");

    // Phase 1: parent has HOME -> child sees HOME, sees no marker.
    let dir = temp_dir("env-parent-home");
    let guard = Guard(dir.clone());
    let dump = dir.join("env.dump");
    let script = write_script(&dir, "dump.sh", &format!("set > {}", dump.display()));
    let mut child = QemuChild::spawn(SpawnSpec::new("/bin/sh", sh_argv(&script)))
        .expect("spawn env dump script");
    child.exited().await;
    let dumped = std::fs::read_to_string(&dump).expect("read env dump");
    assert!(
        !dumped.contains(MARKER),
        "a proxy variable leaked into the child env (marker found):\n{dumped}"
    );
    assert!(dumped.contains("HOME="), "HOME not passed through:\n{dumped}");
    // dash always sets/exports PWD; its presence proves the dump came
    // from a real shell run (PATH is synthesized by dash and deliberately
    // NOT asserted absent).
    assert!(dumped.contains("PWD="), "shell did not run:\n{dumped}");
    drop(guard);

    // Phase 2: parent without HOME -> child sees no HOME, still no
    // marker (the poisoned vars are still set from phase 1).
    std::env::remove_var("HOME");
    let dir2 = temp_dir("env-no-home");
    let guard2 = Guard(dir2.clone());
    let dump2 = dir2.join("env.dump");
    let script2 = write_script(&dir2, "dump.sh", &format!("set > {}", dump2.display()));
    let mut child2 = QemuChild::spawn(SpawnSpec::new("/bin/sh", sh_argv(&script2)))
        .expect("spawn env dump script");
    child2.exited().await;
    let dumped2 = std::fs::read_to_string(&dump2).expect("read env dump");
    assert!(
        !dumped2.contains(MARKER),
        "a proxy variable leaked into the child env (marker found):\n{dumped2}"
    );
    assert!(
        !dumped2.contains("HOME="),
        "HOME present despite the parent having none:\n{dumped2}"
    );
    drop(guard2);
}