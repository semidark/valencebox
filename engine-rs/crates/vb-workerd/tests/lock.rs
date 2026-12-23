//! §1 lock tests: real Unix sockets + pidfiles in disposable temp dirs.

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
