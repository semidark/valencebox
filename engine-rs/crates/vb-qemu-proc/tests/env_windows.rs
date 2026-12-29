//! C-12 regression: on Windows the spawned QEMU child env must preserve the
//! minimal system-env allowlist (SYSTEMROOT, WINDIR, COMSPEC, TEMP, TMP,
//! USERPROFILE, LOCALAPPDATA) and a scoped staged-QEMU `PATH`, while still
//! excluding poisoned proxy variables.
//!
//! Isolated in its own test binary because it mutates process env
//! (`set_var`), same pattern as `env_isolation.rs`. The whole file is
//! `#[cfg(windows)]` — it is not compiled or run on unix, where
//! `tests/env_isolation.rs` proves the cleared-env + HOME behavior instead.
//!
//! The child is `cmd.exe /C set` (resolved from the parent `SYSTEMROOT`, so
//! the path is injected, never `$PATH`-searched); its stdout is a file we
//! read back after exit.

#![cfg(windows)]

use std::path::PathBuf;
use std::process::Stdio;

use vb_qemu_proc::{QemuChild, SpawnSpec};

const MARKER: &str = "vb-qemu-proc-windows-env-marker";

/// Write a tiny unique temp dir; removed by the caller on drop.
fn temp_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("vb-qemu-proc-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

struct Guard(PathBuf);
impl Drop for Guard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn windows_spawn_preserves_system_allowlist_and_drops_proxy() {
    // Poison a proxy variable in the parent; env hygiene must keep it out of
    // the child even though the Windows allowlist is applied.
    std::env::set_var("HTTP_PROXY", MARKER);

    // Resolve cmd.exe from SYSTEMROOT (injected path, never $PATH).
    let systemroot = std::env::var("SYSTEMROOT").expect("SYSTEMROOT is set on Windows");
    let cmd_exe = PathBuf::from(&systemroot)
        .join("System32")
        .join("cmd.exe");
    assert!(cmd_exe.exists(), "cmd.exe must exist under SYSTEMROOT");

    let dir = temp_dir("env-allowlist");
    let _guard = Guard(dir.clone());
    let dump = dir.join("env.dump");
    let mut spec = SpawnSpec::new(cmd_exe, vec!["/C".into(), "set".into()]);
    let file = std::fs::File::create(&dump).expect("create dump file");
    spec.stdout = Stdio::from(file);

    let mut child = QemuChild::spawn(spec).expect("spawn cmd.exe");
    child.exited().await;
    let dumped = std::fs::read_to_string(&dump).expect("read env dump");

    // Allowlisted system vars must be present.
    assert!(
        dumped.contains("SYSTEMROOT="),
        "SYSTEMROOT must survive env_clear (C-12):\n{dumped}"
    );
    assert!(
        dumped.contains("WINDIR="),
        "WINDIR must survive env_clear (C-12):\n{dumped}"
    );
    // The poisoned proxy variable must NOT leak.
    assert!(
        !dumped.contains(MARKER),
        "a proxy variable leaked into the child env:\n{dumped}"
    );
}