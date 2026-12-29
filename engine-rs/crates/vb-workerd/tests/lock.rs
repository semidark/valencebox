//! §1 lock tests: real Unix sockets + pidfiles in disposable temp dirs.
//!
//! Unix-socket control-plane lock (worker.sock + flock); skipped on Windows
//! (the win32 lock is a named-pipe instance, covered in vb-workerd main.rs).
#![cfg(unix)]

use std::path::{Path, PathBuf};

use vb_worker::ownership::{is_valid_nonce, PidFile};
use vb_workerd::lock::acquire_lock;
use vb_workerd::lock::LockError;
use vb_workerd::nonce::new_nonce;

fn temp_dir(tag: &str) -> PathBuf {
    static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let p = std::env::temp_dir().join(format!("vb-workerd-{tag}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    p
}

fn write_pidfile(dir: &Path, pid: u32) {
    let pf = PidFile {
        pid,
        nonce: "0".repeat(32),
        started_at: "2026-01-01T00:00:00.000Z".into(),
        protocol_version: 1,
    };
    std::fs::write(dir.join("worker.pid"), pf.format()).unwrap();
}

#[tokio::test]
async fn fresh_acquire_binds_writes_pidfile_and_cleans_up() {
    let dir = temp_dir("fresh");
    let nonce = new_nonce().unwrap();
    assert!(is_valid_nonce(&nonce));
    let locked = acquire_lock(&dir, &nonce, 1).await.unwrap();
    assert_eq!(locked.pidfile.pid, std::process::id());
    assert_eq!(locked.pidfile.nonce, nonce);
    assert_eq!(locked.pidfile.protocol_version, 1);
    assert!(locked.sock_path.exists());
    let on_disk = PidFile::parse(&std::fs::read_to_string(&locked.pidfile_path).unwrap()).unwrap();
    assert_eq!(on_disk.nonce, nonce);
    // The socket answers: it is live, not just a file.
    tokio::net::UnixStream::connect(&locked.sock_path).await.unwrap();
    locked.release();
    assert!(!locked.sock_path.exists());
    assert!(!locked.pidfile_path.exists());
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn second_acquire_refuses_while_first_holds_the_lock() {
    let dir = temp_dir("double");
    let n = new_nonce().unwrap();
    let a = acquire_lock(&dir, &n, 1).await.unwrap();
    // pidfile guard catches the live owner (our own pid is excluded, so this
    // exercises the socket-probe path below instead — the pidfile here is
    // ours; the bind must fail with a live probe).
    let b = acquire_lock(&dir, &n, 1).await.unwrap_err();
    assert!(
        matches!(b, LockError::AlreadyRunning { .. }),
        "expected AlreadyRunning, got {b:?}"
    );
    a.release();
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn stale_socket_file_is_unlinked_and_rebound() {
    let dir = temp_dir("stale-sock");
    std::fs::create_dir_all(&dir).unwrap();
    // A dead worker's leftover socket file (nothing listening).
    std::fs::write(dir.join("worker.sock"), "").unwrap();
    let n = new_nonce().unwrap();
    let locked = acquire_lock(&dir, &n, 1).await.unwrap();
    tokio::net::UnixStream::connect(&locked.sock_path).await.unwrap();
    locked.release();
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn live_pidfile_from_another_process_refuses() {
    if std::env::consts::OS != "linux" {
        return; // pid probe is /proc-based (documented gap elsewhere)
    }
    let dir = temp_dir("live-pid");
    std::fs::create_dir_all(&dir).unwrap();
    // A child process stands in for the live rival worker.
    let mut child = std::process::Command::new("/bin/sleep")
        .arg("30")
        .spawn()
        .unwrap();
    write_pidfile(&dir, child.id());
    let n = new_nonce().unwrap();
    let err = acquire_lock(&dir, &n, 1).await.unwrap_err();
    child.kill().ok();
    child.wait().ok();
    assert!(
        matches!(err, LockError::AlreadyRunning { pid } if pid == child.id()),
        "got {err:?}"
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn stale_pidfile_is_replaced() {
    if std::env::consts::OS != "linux" {
        return;
    }
    let dir = temp_dir("stale-pid");
    std::fs::create_dir_all(&dir).unwrap();
    write_pidfile(&dir, u32::MAX); // certainly dead
    let n = new_nonce().unwrap();
    let locked = acquire_lock(&dir, &n, 1).await.unwrap();
    assert_eq!(locked.pidfile.pid, std::process::id());
    locked.release();
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn runtime_dir_is_created_0700() {
    let dir = temp_dir("mode");
    let n = new_nonce().unwrap();
    let locked = acquire_lock(&dir.join("nested"), &n, 1).await.unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let m = std::fs::metadata(dir.join("nested")).unwrap().permissions().mode();
        assert_eq!(m & 0o777, 0o700);
        let sm = std::fs::metadata(&locked.sock_path).unwrap().permissions().mode();
        assert_eq!(sm & 0o777, 0o600);
    }
    locked.release();
    std::fs::remove_dir_all(&dir).ok();
}

// ---- H-18: the exclusive flock serialises the stale-socket reap (POSIX) ----
//
// A bare bind-first + probe + unlink lets two workers that both observe a
// stale `worker.sock` race: the loser can unlink the socket the winner just
// bound and bind its own, giving two live workers / two QEMU on one disk.
// The `worker.lock` flock (see `src/lock.rs`) serialises probe→unlink→bind so
// exactly one worker binds and the loser refuses without touching the socket.

/// A stale `worker.sock`: bind a Unix socket then close it, leaving the file
/// with nothing listening (connect → ECONNREFUSED) — the leftover a crashed
/// worker leaves behind.
#[cfg(unix)]
fn make_stale_socket(dir: &Path) {
    let l = std::os::unix::net::UnixListener::bind(dir.join("worker.sock")).expect("bind stale");
    drop(l); // closes the fd; the socket file remains → stale
}

#[cfg(unix)]
fn socket_is_live(path: &Path) -> bool {
    std::os::unix::net::UnixStream::connect(path).is_ok()
}

/// Deterministic single-process proof of the H-18 guarantee: a rival that
/// cannot take the flock refuses AND leaves the winner's live socket in place.
/// (flock is per-open-file-description, so a second `open` of `worker.lock` in
/// this process conflicts with the held lock — a stand-in for a second process.)
#[cfg(unix)]
#[tokio::test]
async fn h18_second_acquire_refuses_and_does_not_unlink_socket() {
    let dir = temp_dir("h18-steal");
    let n = new_nonce().unwrap();
    let winner = acquire_lock(&dir, &n, 1).await.unwrap();
    let loser = acquire_lock(&dir, &n, 1).await.unwrap_err();
    assert!(
        matches!(loser, LockError::AlreadyRunning { .. }),
        "expected AlreadyRunning, got {loser:?}"
    );
    // The loser must not have unlinked the winner's freshly bound socket.
    assert!(winner.sock_path.exists(), "loser unlinked the winner's socket");
    assert!(socket_is_live(&winner.sock_path), "winner's socket is not live");
    winner.release();
    std::fs::remove_dir_all(&dir).ok();
}

/// The required two-process race: two workers start against the same stale
/// socket at the same instant. Exactly one binds; the loser observes the flock
/// held and never unlinks the winner's socket.
#[cfg(unix)]
#[test]
fn h18_two_process_stale_socket_race() {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    let dir = temp_dir("h18-race");
    std::fs::create_dir_all(&dir).unwrap();
    make_stale_socket(&dir);
    let go = dir.join("go");
    let release = dir.join("release");
    let results: Vec<PathBuf> = (0..2).map(|i| dir.join(format!("child-{i}.result"))).collect();

    let exe = std::env::current_exe().unwrap();
    let mut children = Vec::new();
    for (i, _) in results.iter().enumerate() {
        children.push(
            Command::new(&exe)
                .arg("h18_race_child")
                .arg("--exact")
                .arg("--nocapture")
                .env("VB_H18_DIR", &dir)
                .env("VB_H18_ID", i.to_string())
                .env("VB_H18_GO", &go)
                .env("VB_H18_RELEASE", &release)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn race child"),
        );
    }

    // Let both children reach the go-barrier, then release them together so
    // they race the stale socket.
    std::thread::sleep(Duration::from_millis(150));
    std::fs::write(&go, b"").unwrap();

    // Wait (bounded) for both verdicts.
    let deadline = Instant::now() + Duration::from_secs(25);
    while !(results[0].exists() && results[1].exists()) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    let verdicts: Vec<String> = results
        .iter()
        .map(|r| std::fs::read_to_string(r).unwrap_or_else(|_| "<missing>".into()))
        .collect();
    let bound = verdicts.iter().filter(|v| v.starts_with("BOUND")).count();
    let refused = verdicts.iter().filter(|v| v.starts_with("REFUSED")).count();

    // While the winner still holds the lock, its socket must be present and
    // live — proof the loser never unlinked it.
    let sock_live = socket_is_live(&dir.join("worker.sock"));

    // Let the winner release and both children exit before asserting/cleanup.
    std::fs::write(&release, b"").unwrap();
    for mut c in children {
        let _ = c.wait();
    }
    std::fs::remove_dir_all(&dir).ok();

    assert_eq!(bound, 1, "expected exactly one binder, verdicts={verdicts:?}");
    assert_eq!(refused, 1, "expected exactly one refuser, verdicts={verdicts:?}");
    assert!(sock_live, "winner's worker.sock was not live after the race (stolen?)");
}

/// Child half of [`h18_two_process_stale_socket_race`]. A no-op in a normal
/// run (no `VB_H18_DIR`); performs exactly one lock acquisition when the
/// parent spawns it via `--exact`.
#[cfg(unix)]
#[tokio::test]
async fn h18_race_child() {
    use std::time::Duration;

    async fn wait_exists(p: &Path, secs: u64) -> bool {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
        loop {
            if p.exists() {
                return true;
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    let Some(dir) = std::env::var_os("VB_H18_DIR") else { return };
    let dir = PathBuf::from(dir);
    let id = std::env::var("VB_H18_ID").unwrap_or_default();
    let go = PathBuf::from(std::env::var("VB_H18_GO").unwrap());
    let release = PathBuf::from(std::env::var("VB_H18_RELEASE").unwrap());
    let result = dir.join(format!("child-{id}.result"));

    if !wait_exists(&go, 20).await {
        let _ = std::fs::write(&result, "NO-GO");
        return;
    }
    let nonce = new_nonce().unwrap();
    match acquire_lock(&dir, &nonce, 1).await {
        Ok(locked) => {
            let _ = std::fs::write(&result, format!("BOUND {}", std::process::id()));
            // Hold the flock + live socket until the parent says release.
            wait_exists(&release, 30).await;
            locked.release();
        }
        Err(LockError::AlreadyRunning { .. }) => {
            let _ = std::fs::write(&result, "REFUSED");
        }
        Err(e) => {
            let _ = std::fs::write(&result, format!("ERR {e}"));
        }
    }
}

/// Deterministic isolation of the flock as the load-bearing gate (the exact
/// H-18 mechanism). A holder keeps the `worker.lock` flock but strips its
/// pidfile and unlinks its socket, so a fresh acquirer sees neither a live
/// pidfile nor a live socket — the ONLY thing that can refuse it is the flock,
/// and it must refuse WITHOUT touching the socket. This test fails if the flock
/// is removed (the acquirer would then bind the free path), so it is a true
/// regression guard, not just a behavioural check.
#[cfg(unix)]
#[tokio::test]
async fn h18_flock_is_the_gate_when_socket_is_stale() {
    use std::time::Duration;
    let dir = temp_dir("h18-gate");
    std::fs::create_dir_all(&dir).unwrap();
    let release = dir.join("release");
    let held = dir.join("holder.result");

    let exe = std::env::current_exe().unwrap();
    let mut child = std::process::Command::new(&exe)
        .arg("h18_holder_child")
        .arg("--exact")
        .arg("--nocapture")
        .env("VB_H18_DIR", &dir)
        .env("VB_H18_RELEASE", &release)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn holder");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while !held.exists() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        std::fs::read_to_string(&held).unwrap_or_default().trim(),
        "HELD",
        "holder did not report holding the flock"
    );

    // Only the flock remains as a gate (no pidfile, no socket at the path).
    let n = new_nonce().unwrap();
    let err = acquire_lock(&dir, &n, 1).await;
    let refused = matches!(err, Err(LockError::AlreadyRunning { .. }));
    let sock_created = dir.join("worker.sock").exists();

    std::fs::write(&release, b"").unwrap();
    let _ = child.wait();
    std::fs::remove_dir_all(&dir).ok();

    assert!(refused, "flock did not refuse a rival with a stale socket: {err:?}");
    assert!(!sock_created, "the refusing rival bound/unlinked the socket anyway");
}

/// Holder half of [`h18_flock_is_the_gate_when_socket_is_stale`]: takes the
/// flock, then removes the pidfile and unlinks the socket so only the flock
/// remains, and holds it until released.
#[cfg(unix)]
#[tokio::test]
async fn h18_holder_child() {
    use std::time::Duration;
    let Some(dir) = std::env::var_os("VB_H18_DIR") else { return };
    let dir = PathBuf::from(dir);
    let release = PathBuf::from(std::env::var("VB_H18_RELEASE").unwrap());
    let nonce = new_nonce().unwrap();
    let locked = match acquire_lock(&dir, &nonce, 1).await {
        Ok(l) => l,
        Err(_) => {
            let _ = std::fs::write(dir.join("holder.result"), "ERR");
            return;
        }
    };
    // Strip every gate except the flock: remove the pidfile and unlink the
    // socket file (the listener stays open on the unlinked inode).
    let _ = std::fs::remove_file(&locked.pidfile_path);
    let _ = std::fs::remove_file(&locked.sock_path);
    let _ = std::fs::write(dir.join("holder.result"), "HELD");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while !release.exists() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    locked.release();
}
