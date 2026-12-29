//! Process-group evidence for the force-stop ladder (Linux only): the
//! child is spawned into its own process group (`process_group(0)`,
//! pgid == child pid), so force-stop's group SIGTERM reaches background
//! processes the child started — proven here with a fake script that
//! backgrounds `sleep 60` and records its pid. A non-interactive shell
//! has no job control, so the background job stays in the shell's
//! process group; after `force_stop`, the recorded pid must be gone
//! (reaped by init once its parent shell died) or a zombie, within 5 s.
//!
//! Gated to Linux because the check reads `/proc/<pid>/stat`. (The macOS
//! group-kill path is the same POSIX `kill(2)` code; it is not tested
//! here — recorded as a gap in README.md.)

#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use vb_qemu_proc::{QemuChild, SpawnSpec};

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

/// The process state character from `/proc/<pid>/stat`; `None` when the
/// process no longer exists. The comm field (2nd) can contain spaces and
/// parens, so parse from the LAST `)`.
fn proc_state(pid: u32) -> Option<char> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let close = stat.rfind(')')?;
    stat[close + 1..].trim_start().chars().next()
}

#[tokio::test]
async fn force_stop_reaches_background_group_members() {
    let dir = temp_dir("group");
    let guard = Guard(dir.clone());
    let pidfile = dir.join("bgpid");
    // Background `sleep 60`, record its pid, then wait.
    let script = write_script(
        &dir,
        "group.sh",
        &format!("sleep 60 & echo $! > {}\nwait", pidfile.display()),
    );
    let mut child = QemuChild::spawn(SpawnSpec::new("/bin/sh", sh_argv(&script)))
        .expect("spawn group script");

    // Wait for the background pid to be recorded.
    let deadline = Instant::now() + Duration::from_secs(5);
    while !pidfile.exists() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(pidfile.exists(), "background pid never recorded");
    let bg_pid: u32 = std::fs::read_to_string(&pidfile)
        .expect("read pidfile")
        .trim()
        .parse()
        .expect("parse bg pid");
    assert_ne!(bg_pid, child.pid(), "background pid must differ from the shell");

    // Force-stop: the group SIGTERM must kill both the shell (its default
    // TERM action) and the backgrounded sleep.
    let info = child.force_stop().await;
    assert_eq!(info.signal, Some(15), "the shell should die from the group SIGTERM");

    // The background sleep must be gone (reaped by init once its parent
    // shell died) or a zombie awaiting reaping, within 5 s.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match proc_state(bg_pid) {
            None => break,  // reaped
            Some('Z') => break, // zombie (awaiting reaping)
            Some(state) => {
                assert!(
                    Instant::now() < deadline,
                    "background pid {bg_pid} (state {state}) survived force_stop"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    }
    drop(guard);
}