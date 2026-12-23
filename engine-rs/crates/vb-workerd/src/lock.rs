//! §1 per-VM lock: pidfile guard → bind-first → stale reaping → pidfile
//! publish. All decisions delegate to `vb_worker::ownership` (the tested
//! typestate); this module only performs the real filesystem/socket effects.
//!
//! The bind of `worker.sock` IS the lock (bind-before-publication, OWN-02):
//! nothing is announced before the bind succeeds. POSIX path only for now;
//! win32 named pipes (FILE_FLAG_FIRST_PIPE_INSTANCE) are a documented gap
//! pending the win32 spike.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use tokio::net::UnixListener;
use vb_worker::ownership::{
    check_pidfile, control_socket, decide_bind, BindOutcome, BindDecision, PidFile, PidfileCheck,
    Probe,
};

/// Platform probe for pid liveness: `/proc/<pid>` on Linux. Other platforms
/// cannot tell without libc `kill(pid, 0)` (documented gap) and report
/// `false` — the bind itself remains the authoritative lock, the pidfile
/// guard is only an early refusal.
fn pid_alive(pid: u32) -> bool {
    if std::env::consts::OS == "linux" {
        Path::new(&format!("/proc/{pid}")).exists()
    } else {
        false
    }
}

/// Lock acquisition failures (each maps to a worker exit-1 path in the
/// oracle: "already running" or a hard bind error).
#[derive(Debug)]
pub enum LockError {
    /// A different live process owns this VM (pidfile guard or live probe).
    AlreadyRunning { pid: u32 },
    /// The bind failed for a non-EADDRINUSE reason, or the retry budget was
    /// exhausted — never steal an uncertain lock (OWN-02).
    Bind(String),
    /// Filesystem/permission failure on the runtime dir, pidfile or socket.
    Io(std::io::Error),
    /// win32 named-pipe locking is not implemented yet (spike pending).
    UnsupportedPlatform,
}

impl std::fmt::Display for LockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LockError::AlreadyRunning { pid } => write!(f, "worker already running (pid {pid})"),
            LockError::Bind(m) => write!(f, "control bind failed: {m}"),
            LockError::Io(e) => write!(f, "lock io error: {e}"),
            LockError::UnsupportedPlatform => write!(f, "win32 pipe lock not implemented"),
        }
    }
}

impl std::error::Error for LockError {}
impl From<std::io::Error> for LockError {
    fn from(e: std::io::Error) -> Self {
        LockError::Io(e)
    }
}

/// A successfully bound worker lock: the listener is live, the pidfile is
/// written, and cleanup is available via [`LockedWorker::release`].
#[derive(Debug)]
pub struct LockedWorker {
    pub listener: UnixListener,
    pub sock_path: PathBuf,
    pub pidfile_path: PathBuf,
    pub pidfile: PidFile,
}

impl LockedWorker {
    /// §1 exit cleanup: unlink pidfile + socket, idempotent, best-effort.
    pub fn release(&self) {
        let _ = std::fs::remove_file(&self.pidfile_path);
        let _ = std::fs::remove_file(&self.sock_path);
    }
}

/// Probe whether something live answers on `sock_path` (oracle
/// `probeSocket`: a connect that succeeds within the timeout).
async fn probe_socket(sock_path: &Path) -> bool {
    // The oracle's probe has a short timeout; a stale socket file refuses
    // immediately, a live listener accepts from the backlog.
    tokio::time::timeout(
        std::time::Duration::from_millis(250),
        tokio::net::UnixStream::connect(sock_path),
    )
    .await
    .map(|r| r.is_ok())
    .unwrap_or(false)
}

/// Acquire the per-VM lock under `runtime_dir`, then publish the
/// pidfile with `nonce`. Order (oracle `worker-main.ts:220-296`):
/// mkdir 0700 → pidfile guard → bind (EADDRINUSE: probe/unlink/rebind) →
/// chmod 0600 → pidfile write (tmp+rename).
pub async fn acquire_lock(
    runtime_dir: &Path,
    nonce: &str,
    protocol_version: i64,
) -> Result<LockedWorker, LockError> {
    if std::env::consts::OS == "windows" {
        return Err(LockError::UnsupportedPlatform);
    }
    // 1. runtime dir, mode 0700 (create + chmod even if it existed).
    std::fs::create_dir_all(runtime_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(runtime_dir, std::fs::Permissions::from_mode(0o700))?;
    }

    let pidfile_path = runtime_dir.join("worker.pid");
    // vb-worker::ownership composes the control address (`<dir>/worker.sock`,
    // `sock.ts` oracle); the composed path is authoritative.
    let sock_path = control_socket(
        &runtime_dir.display().to_string(),
        "worker",
        vb_worker::qemu::Platform::Posix,
        None,
    )
    .map(|a| PathBuf::from(a.as_str()))
    .map_err(|_| LockError::Bind("bad control address".into()))?;

    // 2. pidfile guard BEFORE the bind.
    let existing = std::fs::read_to_string(&pidfile_path)
        .ok()
        .and_then(|t| PidFile::parse(&t));
    let existing_alive = existing.as_ref().is_some_and(|p| pid_alive(p.pid));
    match check_pidfile(existing.as_ref(), std::process::id(), existing_alive) {
        PidfileCheck::AlreadyRunning { pid } => return Err(LockError::AlreadyRunning { pid }),
        PidfileCheck::Stale { pid } => {
            let _ = pid; // logged by the caller; stale file is replaced below
        }
        PidfileCheck::Absent => {}
    }

    // 3. bind-first with the EADDRINUSE probe/rebind loop.
    let mut rounds_left = if std::env::consts::OS == "windows" { 10 } else { 1 };
    let listener = loop {
        match UnixListener::bind(&sock_path) {
            Ok(l) => break l,
            Err(e) => {
                let outcome = if e.kind() == std::io::ErrorKind::AddrInUse {
                    BindOutcome::AddrInUse
                } else {
                    BindOutcome::Other
                };
                let probe = if outcome == BindOutcome::AddrInUse {
                    if probe_socket(&sock_path).await {
                        Probe::Live
                    } else {
                        Probe::Stale
                    }
                } else {
                    Probe::Stale
                };
                match decide_bind(outcome, probe, rounds_left) {
                    BindDecision::Bound => unreachable!("bind failed but decided Bound"),
                    BindDecision::RefuseLive => {
                        return Err(LockError::AlreadyRunning { pid: 0 })
                    }
                    BindDecision::RetryRebind { win32_rounds_left } => {
                        rounds_left = win32_rounds_left;
                        let _ = std::fs::remove_file(&sock_path);
                        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    }
                    BindDecision::RefuseUncertain => {
                        return Err(LockError::Bind(e.to_string()))
                    }
                }
            }
        }
    };

    // 4. socket mode 0600 (POSIX only; win32 DACL is the boundary).
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600));
    }

    // 5. publish the pidfile (tmp+rename, like the TS writePidFile).
    let pidfile = PidFile {
        pid: std::process::id(),
        nonce: nonce.to_string(),
        started_at: now_iso8601(),
        protocol_version,
    };
    let tmp = runtime_dir.join("worker.pid.tmp");
    {
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&tmp)?;
        f.write_all(pidfile.format().as_bytes())?;
        f.flush()?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, &pidfile_path)?;

    Ok(LockedWorker {
        listener,
        sock_path,
        pidfile_path,
        pidfile,
    })
}

/// ISO-8601 UTC timestamp (`new Date().toISOString()` shape, ms precision).
/// Hand-rolled civil-date math (no chrono; RS-11 minimal deps).
pub(crate) fn now_iso8601() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_millis())
        .unwrap_or(0);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60,
        millis
    )
}

/// Howard Hinnant's civil_from_days (public domain).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}
