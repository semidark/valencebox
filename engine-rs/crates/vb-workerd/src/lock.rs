//! §1 per-VM lock: pidfile guard → **exclusive flock** → bind-first → stale
//! reaping → pidfile publish. All decisions delegate to `vb_worker::ownership`
//! (the tested typestate); this module only performs the real filesystem/socket
//! effects.
//!
//! The bind of the control address IS the lock (bind-before-publication,
//! OWN-02): nothing is announced before the bind succeeds.
//!
//! ## The exclusive lock file (H-18)
//!
//! A bare bind-first + probe + unlink is NOT race-free: after a crash two
//! workers can both observe `Probe::Stale` on the leftover `worker.sock`, and
//! the slower one can `unlink` the socket the faster one has just bound, then
//! bind its own — two live workers, two QEMU processes against one
//! `overlay.qcow2`. The probe→unlink→bind sequence must therefore be
//! serialised by a lock that is held across the whole sequence, not re-derived
//! from the socket each time.
//!
//! That serialising lock is an advisory `flock(LOCK_EX | LOCK_NB)` on
//! `<runtimeDir>/worker.lock`, taken via the safe `fs2` wrapper (no `unsafe`,
//! RS-07 intact):
//!
//! - **Who holds it:** the worker process that wins `try_lock_exclusive`. The
//!   `File` is parked in a process-global registry ([`HELD_LOCKS`]) so the
//!   flock is held for the **worker's whole lifetime** — vb-workerd is one
//!   process per VM, and `main.rs` destructures [`LockedWorker`] with `..`,
//!   which would otherwise drop a `File` field and release the flock early.
//! - **What it protects:** the pidfile guard, the liveness probe, any `unlink`
//!   of a stale socket, and the bind all run under it. A rival worker that
//!   cannot take the flock refuses immediately with
//!   [`LockError::AlreadyRunning`] and never touches the socket — so the loser
//!   can never steal the winner's freshly bound socket.
//! - **On crash:** the kernel drops the flock when the holder's last fd closes
//!   (process exit/kill), so a crashed worker leaves `worker.lock` behind but
//!   *unlocked*; the next worker takes the now-free flock and the probe reaps
//!   the stale socket under it. The lock file itself is never unlinked (a
//!   create-then-unlink lock file would reintroduce a race between an opener
//!   and a remover); only the flock matters.
//! - **Windows:** no lock file is needed. `CreateNamedPipeW` with
//!   `FILE_FLAG_FIRST_PIPE_INSTANCE` is itself an atomic, process-lifetime
//!   exclusive claim on the pipe name (the handle closes on crash → the name is
//!   released), and there is no stale-file `unlink` step to race — which is why
//!   the review scopes H-18 to Linux/macOS. See `lock_win32.rs`.
//!
//! - POSIX: take the flock, then bind `<runtimeDir>/worker.sock` with a
//!   `UnixListener`; EADDRINUSE probes liveness, unlinks a stale socket file
//!   and rebinds once — all under the flock.
//! - win32: bind `\\.\pipe\valencebox-<scope16>-worker` with
//!   `FILE_FLAG_FIRST_PIPE_INSTANCE` — the first instance wins the name, so
//!   a second bind fails the way EADDRINUSE does. There is **no stale file**
//!   (a crashed server's pipe vanishes with its process), so the loop
//!   retries up to 10 × 200 ms, re-probing liveness each round (oracle
//!   `worker-main.ts:250-281`). The pipe effects themselves live in
//!   `vb-rpc-io` (the pipe thread) and `lock_win32.rs` (the glue); the
//!   round loop here is pure over the [`PipeLockOps`] seam and unit-tested
//!   on Linux with a scripted fake.

use std::io::Write as _;
use std::path::{Path, PathBuf};

#[cfg(unix)]
use tokio::net::UnixListener;
use vb_worker::ownership::{
    check_pidfile, control_socket, decide_bind, BindOutcome, BindDecision, PidFile, PidfileCheck,
    Probe,
};
use vb_worker::qemu::Platform;

/// Process-global registry of held `worker.lock` files (POSIX). The flock is
/// taken in [`acquire_lock`] and lives here — not in a [`LockedWorker`] field —
/// so it is held for the worker's whole lifetime even though `main.rs`
/// destructures [`LockedWorker`] with `..` (which would drop a `File` field and
/// release the flock). vb-workerd is one process per VM, so a small keyed list
/// is enough (and lets tests hold several VM locks in one process). Removing an
/// entry drops its `File`, closing the fd and releasing the flock.
#[cfg(unix)]
static HELD_LOCKS: std::sync::Mutex<Vec<(PathBuf, std::fs::File)>> =
    std::sync::Mutex::new(Vec::new());

/// Lock the `<runtimeDir>/worker.lock` file exclusively and non-blockingly
/// (H-18). Returns the lock-file path on success; the flock is then held for
/// the process lifetime via [`HELD_LOCKS`]. A rival that already holds it is
/// reported as [`LockError::AlreadyRunning`] (pid unknown to the flock layer —
/// the pidfile guard above supplies the pid when it can). Any other flock
/// error is uncertain and refuses (OWN-02: never steal an uncertain lock).
#[cfg(unix)]
fn acquire_flock(runtime_dir: &Path) -> Result<PathBuf, LockError> {
    use fs2::FileExt as _;
    let lock_path = runtime_dir.join("worker.lock");
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)?;
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&lock_path, std::fs::Permissions::from_mode(0o600));
    }
    match file.try_lock_exclusive() {
        Ok(()) => {
            let mut held = HELD_LOCKS.lock().unwrap_or_else(|e| e.into_inner());
            held.push((lock_path.clone(), file));
            Ok(lock_path)
        }
        // EWOULDBLOCK: another live worker holds the flock. Refuse; do not
        // touch the socket (that is exactly the H-18 steal this lock prevents).
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
            Err(LockError::AlreadyRunning { pid: 0 })
        }
        Err(e) => Err(LockError::Io(e)),
    }
}

/// Release the process-lifetime flock for `lock_path` (POSIX), if held.
/// Idempotent and best-effort: dropping the registered `File` closes the fd and
/// the kernel releases the flock.
#[cfg(unix)]
fn release_flock(lock_path: &Path) {
    let mut held = HELD_LOCKS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(pos) = held.iter().position(|(p, _)| p == lock_path) {
        held.remove(pos);
    }
}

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
}

impl std::fmt::Display for LockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LockError::AlreadyRunning { pid } => write!(f, "worker already running (pid {pid})"),
            LockError::Bind(m) => write!(f, "control bind failed: {m}"),
            LockError::Io(e) => write!(f, "lock io error: {e}"),
        }
    }
}

impl std::error::Error for LockError {}
impl From<std::io::Error> for LockError {
    fn from(e: std::io::Error) -> Self {
        LockError::Io(e)
    }
}

/// A successfully bound worker lock: the control address is live, the
/// pidfile is written, and cleanup is available via [`LockedWorker::release`].
#[derive(Debug)]
pub struct LockedWorker {
    /// POSIX: the bound `worker.sock` listener (the lock itself). win32 has
    /// no listener object at this stage — the bound first pipe instance
    /// lives on the pipe thread behind `pipe`.
    #[cfg(unix)]
    pub listener: UnixListener,
    /// POSIX: the `worker.lock` file whose exclusive flock is held for this
    /// worker's lifetime (H-18). The flock itself lives in [`HELD_LOCKS`]; this
    /// path is what [`LockedWorker::release`] uses to drop it.
    #[cfg(unix)]
    pub lock_path: PathBuf,
    /// The control address the worker bound: `<runtimeDir>/worker.sock` on
    /// POSIX, `\\.\pipe\valencebox-<scope16>-worker` on win32.
    pub sock_path: PathBuf,
    pub pidfile_path: PathBuf,
    pub pidfile: PidFile,
    /// win32: handle to the dedicated pipe thread owning the bound FIRST
    /// instance (the lock); `serve` later starts the accept phase on it.
    #[cfg(windows)]
    pub pipe: vb_rpc_io::PipeServerThread,
}

impl LockedWorker {
    /// §1 exit cleanup, idempotent and best-effort: unlink pidfile +
    /// socket, then release the `worker.lock` flock. The lock file itself is
    /// left on disk (only the flock matters; unlinking it would race a rival's
    /// open). On win32 there is no socket file (named pipes vanish when the
    /// instance handle closes) so the pipe thread is just stopped.
    pub fn release(&self) {
        let _ = std::fs::remove_file(&self.pidfile_path);
        #[cfg(unix)]
        let _ = std::fs::remove_file(&self.sock_path);
        // Release the flock LAST: a rival can only take it once our socket is
        // already gone, so it never binds while our listener still exists.
        #[cfg(unix)]
        release_flock(&self.lock_path);
        #[cfg(windows)]
        self.pipe.stop();
    }
}

/// Probe whether something live answers on `sock_path` (oracle
/// `probeSocket`: a connect that succeeds within the timeout). POSIX-only
/// (the win32 twin runs on the pipe thread, `PipeServerThread::probe`).
#[cfg(unix)]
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
    // 1. runtime dir, mode 0700 (create + chmod even if it existed).
    std::fs::create_dir_all(runtime_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(runtime_dir, std::fs::Permissions::from_mode(0o700))?;
    }

    let pidfile_path = runtime_dir.join("worker.pid");
    let dir_text = runtime_dir.display().to_string();
    // vb-worker::ownership composes the control address (`sock.ts` oracle):
    // POSIX `<dir>/worker.sock`; win32 `\\.\pipe\valencebox-<scope16>-worker`
    // with `<scope16>` = first 16 hex chars of SHA-256 of the lowercased
    // runtime dir (ADDR-01). The composed path is authoritative.
    #[cfg(unix)]
    let sock_path = control_socket(&dir_text, "worker", Platform::Posix, None)
        .map(|a| PathBuf::from(a.as_str()))
        .map_err(|_| LockError::Bind("bad control address".into()))?;
    #[cfg(windows)]
    let pipe_name = control_socket(
        &dir_text,
        "worker",
        Platform::Win32,
        Some(&pipe_scope_hex16(&dir_text)),
    )
    .map(|a| a.as_str())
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

    // 2b. exclusive flock on worker.lock (H-18). This serialises the whole
    // probe → unlink → bind sequence below across racing workers, so a loser
    // can never unlink the winner's freshly bound socket. Held for the process
    // lifetime (HELD_LOCKS); released in LockedWorker::release or on exit.
    // POSIX-only: win32's FILE_FLAG_FIRST_PIPE_INSTANCE bind is already an
    // atomic process-lifetime claim with no stale-file unlink to race.
    #[cfg(unix)]
    let lock_path = acquire_flock(runtime_dir)?;

    // 3-5. bind, chmod, publish the pidfile. If any step after the flock
    // fails, release the flock so a failed acquire never strands the lock in
    // this process (in production the caller exits and the kernel frees it,
    // but tests reuse the process). `cleanup_path` is a clone so the flock can
    // still be released after `lock_path` is moved into the `LockedWorker`.
    #[cfg(unix)]
    let cleanup_path = lock_path.clone();

    let result = async {
        // 3. bind-first with the EADDRINUSE probe/rebind loop (the lock).
        #[cfg(unix)]
        let listener = bind_unix(&sock_path).await?;
        #[cfg(windows)]
        let pipe = crate::lock_win32::acquire_pipe_lock(&pipe_name).await?;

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
        let tmp = write_pidfile_tmp(runtime_dir, &pidfile)?;
        std::fs::rename(&tmp, &pidfile_path)?;

        Ok::<LockedWorker, LockError>(LockedWorker {
            #[cfg(unix)]
            listener,
            #[cfg(unix)]
            lock_path,
            #[cfg(unix)]
            sock_path,
            #[cfg(windows)]
            sock_path: PathBuf::from(pipe_name),
            pidfile_path,
            pidfile,
            #[cfg(windows)]
            pipe,
        })
    }
    .await;

    #[cfg(unix)]
    if result.is_err() {
        release_flock(&cleanup_path);
    }
    result
}

/// Write the pidfile to `<runtimeDir>/worker.pid.tmp` (tmp+rename, like
/// the TS writePidFile). R2-M08: on unix the file is created mode `0o600`
/// AT CREATION (`OpenOptionsExt::mode`) so the pid/nonce never sit in a
/// world-readable file — the pre-fix code opened with the umask default
/// and chmod'ed only after writing. The post-write `set_permissions`
/// belt remains (defense in depth; harmless once the creation mode is
/// right).
fn write_pidfile_tmp(runtime_dir: &Path, pidfile: &PidFile) -> std::io::Result<PathBuf> {
    let tmp = runtime_dir.join("worker.pid.tmp");
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).truncate(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(&tmp)?;
    f.write_all(pidfile.format().as_bytes())?;
    f.flush()?;
    drop(f);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    Ok(tmp)
}

/// POSIX bind loop (oracle `worker-main.ts:250-281` with the win32 retry
/// budget collapsed to a single round): bind `worker.sock`; on EADDRINUSE
/// probe liveness, unlink the stale socket and rebind once, else refuse.
#[cfg(unix)]
async fn bind_unix(sock_path: &Path) -> Result<UnixListener, LockError> {
    let mut rounds_left = 1usize; // POSIX: exactly one unlink+rebind round
    loop {
        match UnixListener::bind(sock_path) {
            Ok(l) => return Ok(l),
            Err(e) => {
                let outcome = if e.kind() == std::io::ErrorKind::AddrInUse {
                    BindOutcome::AddrInUse
                } else {
                    BindOutcome::Other
                };
                let probe = if outcome == BindOutcome::AddrInUse {
                    if probe_socket(sock_path).await {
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
                        let _ = std::fs::remove_file(sock_path);
                        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    }
                    BindDecision::RefuseUncertain => {
                        return Err(LockError::Bind(e.to_string()))
                    }
                }
            }
        }
    }
}

/// ADDR-01 scope digest: the first 16 hex chars of SHA-256 of the
/// **lowercased** runtime dir (`crypto.createHash("sha256")`, Node emits
/// lowercase hex). Pure — the vectors are pinned in the tests below.
/// (win32-only; the unit tests below exercise it on every platform.)
#[cfg(any(test, windows))]
fn pipe_scope_hex16(runtime_dir: &str) -> String {
    let digest = vb_hash::sha256_hex(runtime_dir.to_lowercase().as_bytes());
    digest[..16].to_string()
}

/// Map a win32 pipe-create error to the bind outcome. `CreateNamedPipeW`
/// with `FILE_FLAG_FIRST_PIPE_INSTANCE` fails with ERROR_ACCESS_DENIED (5)
/// when the name is already held (tokio surfaces it as
/// `PermissionDenied`), and with ERROR_PIPE_BUSY (231) when every instance
/// is busy — both mean "the address is taken", the pipe analogy of
/// EADDRINUSE. Any other error is uncertain and must refuse (OWN-02).
#[cfg(any(test, windows))]
fn classify_pipe_error(e: &std::io::Error) -> BindOutcome {
    match e.raw_os_error() {
        Some(5) | Some(231) => BindOutcome::AddrInUse,
        _ => BindOutcome::Other,
    }
}

/// win32 pipe-lock effects, abstracted so the rebind round loop is
/// unit-testable on Linux (scripted fakes below). The real implementation
/// (`lock_win32::ThreadOps`) forwards to `vb_rpc_io::PipeServerThread`.
#[cfg(any(test, windows))]
pub(crate) trait PipeLockOps {
    /// Try to bind the FIRST pipe instance (the lock). `Err` carries the
    /// raw OS error for [`classify_pipe_error`].
    async fn try_create_first_instance(&self) -> std::io::Result<()>;
    /// Liveness probe: does something live answer on the pipe name right
    /// now? (oracle `probeSocket`.)
    async fn probe(&self) -> bool;
}

/// The win32 rebind loop (oracle `worker-main.ts:250-281`): up to 10
/// rounds; each EADDRINUSE re-probes liveness and retries after 200 ms; a
/// live probe refuses immediately (OWN-02) and so does an exhausted budget
/// — never steal an uncertain lock. Pure over the [`PipeLockOps`] seam.
#[cfg(any(test, windows))]
pub(crate) async fn bind_loop<O: PipeLockOps>(ops: &O) -> Result<(), LockError> {
    let mut rounds_left = 10usize;
    loop {
        match ops.try_create_first_instance().await {
            Ok(()) => return Ok(()),
            Err(e) => {
                let outcome = classify_pipe_error(&e);
                let probe = if outcome == BindOutcome::AddrInUse {
                    if ops.probe().await {
                        Probe::Live
                    } else {
                        Probe::Stale
                    }
                } else {
                    Probe::Stale
                };
                match decide_bind(outcome, probe, rounds_left) {
                    BindDecision::Bound => unreachable!("create failed but decided Bound"),
                    BindDecision::RefuseLive => {
                        return Err(LockError::AlreadyRunning { pid: 0 })
                    }
                    BindDecision::RetryRebind { win32_rounds_left } => {
                        rounds_left = win32_rounds_left;
                        // No unlink on win32: a pipe name has no stale file
                        // (it vanishes with its server process). Just wait
                        // for the rival to release/for the slot to free.
                        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    }
                    BindDecision::RefuseUncertain => {
                        return Err(LockError::Bind(e.to_string()))
                    }
                }
            }
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    // --- ADDR-01: the win32 scope digest ---

    #[test]
    fn addr01_pipe_scope_digest_vectors() {
        // Pinned against `python3 -c 'import hashlib;
        // print(hashlib.sha256(s.lower().encode()).hexdigest()[:16])'`.
        assert_eq!(pipe_scope_hex16(r"c:\state\runtime\vm-1"), "81a601f9fea1bd72");
        // Lowercasing happens BEFORE the hash (win32 dirs are
        // case-insensitive; the oracle lowercases the whole runtime dir).
        assert_eq!(pipe_scope_hex16(r"C:\State\Runtime\Vm-1"), "81a601f9fea1bd72");
        assert_eq!(
            pipe_scope_hex16(r"c:\users\tester\appdata\roaming\valencebox\runtime\vm-42"),
            "52b0fe132a8e1a83"
        );
        // The digest always satisfies the ownership model's shape rule.
        assert!(vb_worker::ownership::is_hex16(&pipe_scope_hex16("/tmp/x")));
    }

    #[test]
    fn addr01_pipe_address_composition() {
        // The full `\\.\pipe\...` address is composed by the ownership
        // model from the digest (sock.ts:21-25).
        let scope = pipe_scope_hex16(r"c:\state\runtime\vm-1");
        let address = control_socket(r"c:\state\runtime\vm-1", "worker", Platform::Win32, Some(&scope))
            .unwrap();
        assert_eq!(
            address.as_str(),
            r"\\.\pipe\valencebox-81a601f9fea1bd72-worker"
        );
    }

    // --- win32 pipe-error classification ---

    #[test]
    fn win32_pipe_error_classification_table() {
        // ERROR_ACCESS_DENIED (5): CreateNamedPipeW with
        // FILE_FLAG_FIRST_PIPE_INSTANCE on an already-held name.
        let access_denied = std::io::Error::from_raw_os_error(5);
        // ERROR_PIPE_BUSY (231): all instances busy.
        let pipe_busy = std::io::Error::from_raw_os_error(231);
        // ERROR_FILE_NOT_FOUND (2) / EACCES (13): genuinely other.
        let not_found = std::io::Error::from_raw_os_error(2);
        let eacces = std::io::Error::from_raw_os_error(13);
        assert_eq!(classify_pipe_error(&access_denied), BindOutcome::AddrInUse);
        assert_eq!(classify_pipe_error(&pipe_busy), BindOutcome::AddrInUse);
        assert_eq!(classify_pipe_error(&not_found), BindOutcome::Other);
        assert_eq!(classify_pipe_error(&eacces), BindOutcome::Other);
    }

    // --- the win32 rebind loop, scripted over the PipeLockOps seam ---

    /// Scripted fake of the pipe effects (Linux-runnable stand-in for
    /// `lock_win32::ThreadOps`): pops one canned outcome per call.
    struct FakeOps {
        creates: std::cell::RefCell<std::collections::VecDeque<std::io::Result<()>>>,
        probes: std::cell::RefCell<std::collections::VecDeque<bool>>,
        create_calls: std::cell::Cell<usize>,
        probe_calls: std::cell::Cell<usize>,
    }

    impl FakeOps {
        fn new(creates: Vec<std::io::Result<()>>, probes: Vec<bool>) -> Self {
            Self {
                creates: std::cell::RefCell::new(creates.into_iter().collect()),
                probes: std::cell::RefCell::new(probes.into_iter().collect()),
                create_calls: std::cell::Cell::new(0),
                probe_calls: std::cell::Cell::new(0),
            }
        }
    }

    impl PipeLockOps for FakeOps {
        async fn try_create_first_instance(&self) -> std::io::Result<()> {
            self.create_calls.set(self.create_calls.get() + 1);
            self.creates.borrow_mut().pop_front().unwrap_or(Ok(()))
        }
        async fn probe(&self) -> bool {
            self.probe_calls.set(self.probe_calls.get() + 1);
            self.probes.borrow_mut().pop_front().unwrap_or(false)
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn win32_loop_budget_exhaustion_refuses_uncertain() {
        // Every round EADDRINUSE + stale probe: the 10-retry budget runs
        // out and the lock is refused (never steal an uncertain lock).
        let ops = FakeOps::new(
            (0..11).map(|_| Err(std::io::Error::from_raw_os_error(5))).collect(),
            vec![false; 11],
        );
        let err = bind_loop(&ops).await.unwrap_err();
        assert!(matches!(err, LockError::Bind(_)), "got {err:?}");
        // 1 initial attempt + 10 retries = 11 creates, one probe per round.
        assert_eq!(ops.create_calls.get(), 11);
        assert_eq!(ops.probe_calls.get(), 11);
    }

    /// R2-M08 regression: `worker.pid.tmp` must be created mode `0o600` on
    /// unix — the pre-fix code opened with the umask default and chmod'ed
    /// only after writing, leaving the pid/nonce briefly world-readable.
    #[cfg(unix)]
    #[test]
    fn pidfile_tmp_is_created_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "vb-lock-pidfile-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let pidfile = PidFile {
            pid: 4242,
            nonce: "test-nonce".to_string(),
            started_at: "2026-01-01T00:00:00Z".to_string(),
            protocol_version: 1,
        };
        let tmp = write_pidfile_tmp(&dir, &pidfile).expect("tmp write");
        let mode = std::fs::metadata(&tmp).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "worker.pid.tmp must be 0600, got {mode:o}");
        assert_eq!(
            std::fs::read_to_string(&tmp).unwrap(),
            pidfile.format(),
            "pidfile content must round-trip"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn win32_loop_live_probe_refuses_immediately() {
        // EADDRINUSE + a live answer is a refusal, no matter how many
        // rounds remain (OWN-02: do not steal a live owner's lock).
        let ops = FakeOps::new(
            vec![Err(std::io::Error::from_raw_os_error(231))],
            vec![true],
        );
        let err = bind_loop(&ops).await.unwrap_err();
        assert!(
            matches!(err, LockError::AlreadyRunning { pid: 0 }),
            "got {err:?}"
        );
        assert_eq!(ops.create_calls.get(), 1);
        assert_eq!(ops.probe_calls.get(), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn win32_loop_failures_then_success_binds() {
        // Stale-owner races resolve: after a few 200 ms rounds a fresh
        // create wins the first instance.
        let ops = FakeOps::new(
            vec![
                Err(std::io::Error::from_raw_os_error(5)),
                Err(std::io::Error::from_raw_os_error(5)),
                Err(std::io::Error::from_raw_os_error(5)),
                Ok(()),
            ],
            vec![false, false, false],
        );
        bind_loop(&ops).await.unwrap();
        assert_eq!(ops.create_calls.get(), 4);
        assert_eq!(ops.probe_calls.get(), 3);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn win32_loop_non_addr_in_use_is_a_hard_refusal() {
        // Anything that is not "address taken" refuses without a probe
        // (OWN-02: an uncertain error never steals a lock).
        let ops = FakeOps::new(
            vec![Err(std::io::Error::from_raw_os_error(2))],
            vec![],
        );
        let err = bind_loop(&ops).await.unwrap_err();
        assert!(matches!(err, LockError::Bind(_)), "got {err:?}");
        assert_eq!(ops.create_calls.get(), 1);
        assert_eq!(ops.probe_calls.get(), 0);
    }
}
