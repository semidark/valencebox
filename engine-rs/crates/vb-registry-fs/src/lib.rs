//! The real-filesystem [`RegistryStore`] adapter (the production seam
//! `vb-registry` documents as a gap).
//!
//! Layout (oracle `sandbox/src/core/registry.ts`):
//!   - `<state>/vms/<id>/meta.json`, `state/last-exit`, `boot-generation`,
//!     `logs/`, `overlay.qcow2`
//!   - `<runtime>/<id>/worker.pid` (JSON `{pid, nonce}`), `worker.sock`
//!   - `<state>/bases/<hash>/root.qcow2` (content-addressed bases)
//!
//! Deliberate adapter limits (README "Gaps"): QEMU process enumeration is
//! the Linux `/proc` walker only (macOS `ps` / Windows enumeration remain
//! gaps), and pid liveness uses `/proc` on Linux; elsewhere the
//! `worker.sock` probe carries liveness (the derivation ORs the two).

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use vb_registry::store::{QemuProcess, RegistryStore, StoreError, TmpRoot};

/// Oracle `killWorker` deadlines (`registry.ts:1007-1014`): SIGTERM budget,
/// poll cadence and the post-SIGKILL grace.
const KILL_TERM_BUDGET: Duration = Duration::from_secs(15);
const KILL_POLL: Duration = Duration::from_millis(100);
const KILL_GRACE: Duration = Duration::from_millis(500);

/// The three normalized base files (oracle `baseFiles`, mirrored by
/// `vb-hash::base::BASE_FILES` / `vb-bin`'s `base_files`): a content-addressed
/// base dir is only attestable with all three plus `base-manifest.json`.
const BASE_FILES: [&str; 3] = ["root.qcow2", "vmlinuz.bin", "initramfs.bin"];

/// Per-process monotonic counter for `last-exit.tmp-*` names (M-23): a bare
/// PID collides when the same process writes twice, so the temp name is
/// `<final>.tmp-<pid>-<seq>` — unique within the process and across the pid
/// space. The doctor tmp sweep only scans top-level `vms/`/`bases/` entries,
/// so this nested name is never swept.
static LAST_EXIT_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// `worker.sock` connect probe (fail-closed: any error means unreachable).
fn socket_connects(path: &Path) -> bool {
    #[cfg(unix)]
    {
        std::os::unix::net::UnixStream::connect(path).is_ok()
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
    }
}

/// Mirror of the TS `QEMU_ARG_RE` = `/(^|[\\/])qemu-system-[a-z0-9_]+(\.exe)?$/`.
/// The match must end at the string's end (optionally after `.exe`), so the
/// last `qemu-system-` occurrence is the only candidate (an earlier one's
/// tail would contain the later one's `-`, which is not in the class).
fn is_qemu_arg(arg: &str) -> bool {
    let s = arg.strip_suffix(".exe").unwrap_or(arg);
    let Some(idx) = s.rfind("qemu-system-") else {
        return false;
    };
    if idx != 0 {
        let prev = s.as_bytes()[idx - 1];
        if prev != b'/' && prev != b'\\' {
            return false;
        }
    }
    let rest = &s[idx + "qemu-system-".len()..];
    !rest.is_empty()
        && rest
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// Oracle `enumerateQemuLinux`: one `/proc/<pid>` pass — numeric dirs,
/// NUL-split cmdline, staged-or-not qemu-system argv, owner uid from the
/// proc dir's stat. A process that vanishes mid-walk is skipped (the TS
/// `catch` does the same).
#[cfg(target_os = "linux")]
fn enumerate_qemu() -> Vec<QemuProcess> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return out;
    };
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(pid) = name.parse::<i64>() else {
            continue;
        };
        let Ok(raw) = std::fs::read(format!("/proc/{name}/cmdline")) else {
            continue;
        };
        let args: Vec<String> = raw
            .split(|b| *b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect();
        if !args.iter().any(|a| is_qemu_arg(a)) {
            continue;
        }
        let Ok(meta) = std::fs::metadata(format!("/proc/{name}")) else {
            continue;
        };
        #[cfg(unix)]
        let uid = {
            use std::os::unix::fs::MetadataExt;
            meta.uid()
        };
        #[cfg(not(unix))]
        let uid = 0u32;
        out.push(QemuProcess {
            pid,
            uid: Some(uid),
            cmdline: args.join(" "),
            args,
        });
    }
    out
}

/// darwin/win32: the `ps`/Toolhelp enumeration is not ported (gap).
#[cfg(not(target_os = "linux"))]
fn enumerate_qemu() -> Vec<QemuProcess> {
    Vec::new()
}

/// Home directory (HOME on unix, USERPROFILE on Windows; `/` fallback so
/// the uid probe never panics on a bare environment).
fn home_dir() -> PathBuf {
    #[cfg(windows)]
    let key = "USERPROFILE";
    #[cfg(not(windows))]
    let key = "HOME";
    std::env::var_os(key)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// Real store over a state dir + per-VM runtime root.
#[derive(Clone)]
pub struct FsRegistryStore {
    state_dir: PathBuf,
    runtime_root: PathBuf,
    /// Staged `qemu-img` (from `vb-paths`); `None` → overlay checks fail
    /// closed with "not staged" instead of a `$PATH` fallback.
    qemu_img: Option<PathBuf>,
    /// Staged QEMU platform dir for the reconcile staged-path guard.
    staged_qemu_dir: Option<PathBuf>,
}

impl FsRegistryStore {
    pub fn new(
        state_dir: impl Into<PathBuf>,
        runtime_root: impl Into<PathBuf>,
        qemu_img: Option<PathBuf>,
        staged_qemu_dir: Option<PathBuf>,
    ) -> Self {
        Self {
            state_dir: state_dir.into(),
            runtime_root: runtime_root.into(),
            qemu_img,
            staged_qemu_dir,
        }
    }

    pub fn vm_dir(&self, id: &str) -> PathBuf {
        self.state_dir.join("vms").join(id)
    }

    pub fn vm_runtime_dir(&self, id: &str) -> PathBuf {
        self.runtime_root.join(id)
    }

    fn worker_sock(&self, id: &str) -> PathBuf {
        self.vm_runtime_dir(id).join("worker.sock")
    }

    fn pidfile(&self, id: &str) -> PathBuf {
        self.vm_runtime_dir(id).join("worker.pid")
    }

    fn remove_path(path: &Path) -> Result<(), StoreError> {
        match std::fs::remove_dir_all(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(StoreError::Io(format!("{path:?}: {e}"))),
        }
    }
}

/// `process.kill(pid, 0)` without libc: on Linux a pid is alive iff
/// `/proc/<pid>` exists. Other platforms report `false` and rely on the
/// socket probe half of the derivation (documented gap).
fn pid_alive(pid: i64) -> bool {
    if pid <= 0 {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        Path::new(&format!("/proc/{pid}")).exists()
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// PID liveness with an "unknown" state: `Some(false)` = definitely dead,
/// `Some(true)` = alive, `None` = no probe on this platform (non-Linux —
/// documented gap: liveness there relies on the `worker.sock` probe half of
/// the state derivation). `kill_worker` treats `None` as alive-so-signal
/// without attempting the wait/escalation it cannot observe.
fn pid_liveness(pid: i64) -> Option<bool> {
    if pid <= 0 {
        return Some(false);
    }
    #[cfg(target_os = "linux")]
    {
        Some(Path::new(&format!("/proc/{pid}")).exists())
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Best-effort delivery of one signal to a worker/qemu pid via the platform
/// `kill` tool (no libc dependency): `sig` is `TERM` or `KILL`. win32 has no
/// SIGTERM equivalent — both spell `taskkill /F` (the only portable stop).
///
/// M-20: a pid that exited between the caller's liveness probe and this
/// signal is success, not an error — `vb rm --force` must not abort on a
/// worker that died one tick earlier. The proof of "already gone" is
/// platform-specific: Linux `/proc` liveness, win32 `taskkill`'s
/// process-not-found exit code, and the `kill` tool's ESRCH text elsewhere.
fn signal(pid: i64, sig: &str) -> Result<(), StoreError> {
    #[cfg(windows)]
    let out = {
        // `/T` kills the whole process tree (M-20): a worker's QEMU child
        // must not survive the worker as an orphaned process.
        Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .output()
    };
    #[cfg(not(windows))]
    let out = {
        // util-linux/procps `kill` need the signal spelled with a leading
        // dash (`kill -TERM <pid>`); the bare name is rejected.
        Command::new("kill")
            .args([format!("-{sig}"), pid.to_string()])
            .output()
    };
    let out = out.map_err(|e| StoreError::Io(format!("kill {pid} (SIG{sig}): {e}")))?;
    if out.status.success() {
        return Ok(());
    }
    // Already-exited race (M-20): when the target can be PROVEN gone
    // (`pid_liveness == Some(false)`, Linux `/proc`), the ESRCH is success.
    if pid_liveness(pid) == Some(false) {
        return Ok(());
    }
    #[cfg(windows)]
    if out.status.code() == Some(128) {
        // taskkill's process-not-found exit code; no liveness probe exists on
        // win32, so the tool's own verdict is the proof.
        return Ok(());
    }
    #[cfg(not(windows))]
    if is_esrch_text(&out.stderr) {
        return Ok(());
    }
    let detail = String::from_utf8_lossy(&out.stderr);
    let detail = detail.trim();
    Err(StoreError::Io(if detail.is_empty() {
        format!("kill {pid} (SIG{sig}) failed: exit {}", out.status)
    } else {
        format!("kill {pid} (SIG{sig}) failed: exit {}: {detail}", out.status)
    }))
}

/// True when the platform `kill` tool's stderr is the ESRCH errno text
/// ("No such process" — the fixed errno(3) message of the Linux and macOS
/// `kill` tools; this crate has no libc, so the text is the portable ESRCH
/// probe). Only consulted after a failed signal.
#[cfg(not(windows))]
fn is_esrch_text(stderr: &[u8]) -> bool {
    String::from_utf8_lossy(stderr).contains("No such process")
}

/// Write `json` to `tmp`, fsync it, then atomically rename onto `final_path`
/// (oracle `writeFileAtomic`). M-23: the fsync before the publish means a
/// crash cannot leave a zero-length or partial `last-exit`; the parent-dir
/// fsync is best-effort (unix only — Windows cannot open a directory for
/// fsync, hence "where feasible").
fn write_tmp_and_publish(state: &Path, final_path: &Path, tmp: &Path, json: &str) -> Result<(), StoreError> {
    let mut file = std::fs::File::create(tmp).map_err(|e| StoreError::Io(format!("{tmp:?}: {e}")))?;
    file.write_all(json.as_bytes())
        .map_err(|e| StoreError::Io(format!("{tmp:?}: {e}")))?;
    file.sync_all().map_err(|e| StoreError::Io(format!("{tmp:?} sync: {e}")))?;
    drop(file);
    std::fs::rename(tmp, final_path).map_err(|e| StoreError::Io(format!("{final_path:?}: {e}")))?;
    #[cfg(unix)]
    if let Ok(dir) = std::fs::File::open(state) {
        let _ = dir.sync_all();
    }
    Ok(())
}

/// Poll `alive` every [`KILL_POLL`] until it reports false or `budget`
/// elapses (the oracle's `killWorker` wait loop). `sleep` is injected so the
/// unit tests exercise the ladder without wall-clock.
fn wait_for_death(
    alive: &mut dyn FnMut() -> bool,
    sleep: &mut dyn FnMut(Duration),
    budget: Duration,
) -> bool {
    let deadline = std::time::Instant::now() + budget;
    loop {
        if !alive() {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return !alive();
        }
        sleep(KILL_POLL);
    }
}

/// Oracle `killWorker` escalation (`registry.ts:996-1016`): SIGTERM, wait up
/// to `term_budget`, SIGKILL, wait `kill_grace`. `signal`/`alive`/`sleep` are
/// injected so tests exercise the full ladder with fake closures.
///
/// - `Ok(true)` — the pid died on SIGTERM (no escalation).
/// - `Ok(false)` — it needed the SIGKILL escalation and then died.
/// - `Err` — it was still alive after SIGKILL (fail-closed: the caller must
///   NOT proceed to delete the VM dir while the worker is still running).
fn escalate_worker(
    pid: i64,
    signal: &dyn Fn(&str) -> Result<(), StoreError>,
    alive: &mut dyn FnMut() -> bool,
    sleep: &mut dyn FnMut(Duration),
    term_budget: Duration,
    kill_grace: Duration,
) -> Result<bool, StoreError> {
    signal("TERM")?;
    if wait_for_death(alive, sleep, term_budget) {
        return Ok(true);
    }
    signal("KILL")?;
    if wait_for_death(alive, sleep, kill_grace) {
        return Ok(false);
    }
    Err(StoreError::Io(format!("worker pid {pid} survived SIGKILL")))
}

impl RegistryStore for FsRegistryStore {
    fn list_vm_ids(&self) -> Result<Vec<String>, StoreError> {
        let dir = self.state_dir.join("vms");
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(StoreError::Io(format!("{dir:?}: {e}"))),
        };
        let mut ids = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|e| StoreError::Io(format!("{dir:?}: {e}")))?;
            if entry.path().is_dir() {
                if let Some(name) = entry.file_name().to_str() {
                    ids.push(name.to_string());
                }
            }
        }
        Ok(ids)
    }

    fn vm_dir(&self, id: &str) -> String {
        self.vm_dir(id).display().to_string()
    }

    fn vm_dir_exists(&self, id: &str) -> bool {
        self.vm_dir(id).is_dir()
    }

    fn read_meta(&self, id: &str) -> Option<String> {
        std::fs::read_to_string(self.vm_dir(id).join("meta.json")).ok()
    }

    fn read_last_exit_text(&self, id: &str) -> Option<String> {
        std::fs::read_to_string(self.vm_dir(id).join("state").join("last-exit")).ok()
    }

    fn read_boot_generation(&self, id: &str) -> Option<String> {
        std::fs::read_to_string(self.vm_dir(id).join("boot-generation")).ok()
    }

    fn read_pidfile_pid(&self, id: &str) -> Option<i64> {
        let raw = std::fs::read_to_string(self.pidfile(id)).ok()?;
        let value = vb_model::json::parse(&raw).ok()?;
        value.get("pid").and_then(vb_model::json::Value::as_f64).map(|p| p as i64)
    }

    fn base_image_ok(&self, hash: &str) -> Result<(), String> {
        let dir = self.state_dir.join("bases").join(hash);
        // H-30: the old gate only probed `root.qcow2.exists()` — a partial or
        // tampered base (missing kernel/initramfs, no manifest) passed. Verify
        // every staged file exists as a regular file AND is readable, then
        // require the manifest to self-attest the requested hash (oracle
        // `verifyBaseImage`: `manifest.hash !== hash` refuses).
        for name in BASE_FILES {
            let path = dir.join(name);
            let meta = std::fs::metadata(&path)
                .map_err(|e| format!("base image {} missing ({name}): {e}", dir.display()))?;
            if !meta.is_file() {
                return Err(format!("base image {} is not a regular file ({name})", dir.display()));
            }
            std::fs::File::open(&path)
                .map_err(|e| format!("base image {} unreadable ({name}): {e}", dir.display()))?;
        }
        let manifest = dir.join("base-manifest.json");
        let text = std::fs::read_to_string(&manifest)
            .map_err(|e| format!("base manifest unreadable in {}: {e}", dir.display()))?;
        let attested = vb_model::json::parse(&text)
            .ok()
            .and_then(|v| {
                v.get("hash")
                    .and_then(vb_model::json::Value::as_str)
                    .map(str::to_string)
            });
        if attested.as_deref() != Some(hash) {
            return Err(format!("base manifest hash mismatch in {}", dir.display()));
        }
        Ok(())
    }

    fn pid_alive(&self, pid: i64) -> bool {
        pid_alive(pid)
    }

    fn socket_reachable(&self, id: &str) -> bool {
        socket_connects(&self.worker_sock(id))
    }

    fn socket_file_exists(&self, id: &str) -> bool {
        self.worker_sock(id).exists()
    }

    /// Linux: the `/proc` walker (oracle `enumerateQemuLinux`). macOS
    /// (`ps -axo`) and Windows enumeration remain documented gaps —
    /// reconcile then classifies liveness from the `worker.sock` probe only.
    fn qemu_processes(&self) -> Result<Vec<QemuProcess>, StoreError> {
        Ok(enumerate_qemu())
    }

    fn staged_qemu_dir(&self) -> Option<String> {
        self.staged_qemu_dir
            .as_ref()
            .map(|p| p.display().to_string())
    }

    /// Without libc there is no `getuid()`: the owner uid of the home
    /// directory is the same user for every realistic layout; `None` when
    /// even that is unavailable (Windows).
    fn current_uid(&self) -> Option<u32> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            std::fs::metadata(home_dir()).ok().map(|m| m.uid())
        }
        #[cfg(not(unix))]
        {
            None
        }
    }

    fn arg_is_staged_qemu(&self, arg: &str, staged_dir: &str) -> bool {
        let Ok(arg_abs) = std::fs::canonicalize(arg) else {
            return false;
        };
        let Some(name) = arg_abs.file_name().map(|n| n.to_string_lossy().to_string()) else {
            return false;
        };
        // H-30: canonicalize the staged dir too. The arg arrives from a live
        // process's argv and is canonicalized here, so a staged dir given
        // through a symlink (`/var` → `/private/var` on macOS) or a verbatim
        // Windows path (`\\?\`) would never equal the canonicalized arg. Both
        // sides must be canonical before the join (oracle compares
        // realpath(argv[0]) to the realpath'd staged dir).
        let Ok(staged_abs) = std::fs::canonicalize(staged_dir) else {
            return false;
        };
        arg_abs == staged_abs.join(name)
    }

    /// Oracle `killWorker` (`registry.ts:996-1016`): SIGTERM → bounded wait
    /// (≤ 15 s, 100 ms polls) → SIGKILL, then succeed or fail. The caller
    /// (`Registry::destroy --force`) deletes the VM dir only when this
    /// returns `Ok`, so a worker that survives escalation is never unlinked
    /// under. A `None` pid falls back to re-reading the pidfile (oracle:
    /// `killWorker` re-reads `worker.pid` when the snapshot carried no pid);
    /// no pid anywhere → nothing to do (success).
    fn kill_worker(&self, id: &str, pid: Option<i64>) -> Result<(), StoreError> {
        let mut pid = pid;
        if pid.is_none() {
            pid = self.read_pidfile_pid(id);
        }
        let Some(pid) = pid else {
            return Ok(());
        };
        // Oracle early-return: an already-dead pid is success
        // (`if (!pidAlive(target)) return`, registry.ts:1005).
        if pid_liveness(pid) == Some(false) {
            return Ok(());
        }
        if cfg!(target_os = "linux") {
            let mut alive = || pid_alive(pid);
            let mut sleep = std::thread::sleep;
            let _ = escalate_worker(
                pid,
                &|sig| signal(pid, sig),
                &mut alive,
                &mut sleep,
                KILL_TERM_BUDGET,
                KILL_GRACE,
            )?;
            Ok(())
        } else {
            // No liveness probe on this platform (documented gap): deliver
            // SIGTERM (`taskkill /F` on win32 — the only portable stop) and
            // return; the wait/escalation leg needs an observable pid.
            signal(pid, "TERM")
        }
    }

    /// Orphan reap: SIGKILL directly, like the oracle (`registry.ts:842`
    /// `process.kill(p.pid, "SIGKILL")`) — no escalation leg. The normal-stop
    /// path (which wants the guest flush to run first) lives in
    /// [`Self::kill_worker`].
    fn kill_qemu(&self, pid: i64) -> Result<(), StoreError> {
        signal(pid, "KILL")
    }

    fn remove_vm(&self, id: &str) -> Result<(), StoreError> {
        Self::remove_path(&self.vm_dir(id))
    }

    fn remove_runtime(&self, id: &str) -> Result<(), StoreError> {
        Self::remove_path(&self.vm_runtime_dir(id))
    }

    fn remove_runtime_file(&self, id: &str, name: &str) -> Result<(), StoreError> {
        match std::fs::remove_file(self.vm_runtime_dir(id).join(name)) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(StoreError::Io(e.to_string())),
        }
    }

    fn write_last_exit(&self, id: &str, json: &str) -> Result<(), StoreError> {
        let state = self.vm_dir(id).join("state");
        std::fs::create_dir_all(&state).map_err(|e| StoreError::Io(format!("{state:?}: {e}")))?;
        let final_path = state.join("last-exit");
        // Unique temp name (M-23): pid + per-process counter, so two racing
        // writers can never share a temp name.
        let tmp = state.join(format!(
            "last-exit.tmp-{}-{}",
            std::process::id(),
            LAST_EXIT_TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let result = write_tmp_and_publish(&state, &final_path, &tmp, json);
        if result.is_err() {
            // M-23: a failed publish must never leak the temp file.
            let _ = std::fs::remove_file(&tmp);
        }
        result
    }

    fn check_overlay(&self, id: &str, repair: bool) -> Result<String, String> {
        let img = self
            .qemu_img
            .as_ref()
            .ok_or_else(|| "qemu-img not staged — overlay check unavailable".to_string())?;
        let overlay = self.vm_dir(id).join("overlay.qcow2");
        let mut cmd = Command::new(img);
        cmd.arg("check");
        if repair {
            cmd.args(["-r", "all"]);
        }
        cmd.arg(&overlay);
        let output = cmd.output().map_err(|e| format!("qemu-img check: {e}"))?;
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        } else {
            Err(String::from_utf8_lossy(&output.stderr).into_owned())
        }
    }

    fn tmp_entries(&self, root: TmpRoot) -> Vec<String> {
        let dir = match root {
            TmpRoot::Vms => self.state_dir.join("vms"),
            TmpRoot::Bases => self.state_dir.join("bases"),
        };
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        entries
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().into_string().ok())
            .collect()
    }

    fn remove_tmp_entry(&self, root: TmpRoot, name: &str) -> Result<(), StoreError> {
        let dir = match root {
            TmpRoot::Vms => self.state_dir.join("vms"),
            TmpRoot::Bases => self.state_dir.join("bases"),
        };
        Self::remove_path(&dir.join(name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escalation_dead_on_term_never_sends_kill() {
        // The fake pid is already dead when the ladder starts: the first TERM
        // probe reports false and no KILL is ever sent (oracle early-return:
        // `if (!pidAlive(target)) return`).
        let (sent, result) = run_fake_escalation(Some(Duration::ZERO));
        assert_eq!(result, Ok(true), "died on TERM");
        assert_eq!(sent, vec!["TERM"]);
    }

    #[test]
    fn escalation_ignores_term_then_kills() {
        // The fake pid ignores TERM (outlives term_budget) and dies shortly
        // after SIGKILL lands (before kill_grace elapses): escalated → Ok(false).
        let (sent, result) = run_fake_escalation(Some(FAKE_TERM_BUDGET + Duration::from_millis(10)));
        assert_eq!(result, Ok(false), "escalated then died");
        assert_eq!(sent, vec!["TERM", "KILL"]);
    }

    #[test]
    fn escalation_refuses_when_pid_survives_sigkill() {
        // Still alive after the KILL grace → Err (fail-closed): the caller
        // must NOT delete the VM dir under a live worker.
        let (sent, result) = run_fake_escalation(None);
        assert!(
            matches!(result, Err(StoreError::Io(ref m)) if m.contains("survived SIGKILL")),
            "must refuse to delete under a live worker: {result:?}"
        );
        assert_eq!(sent, vec!["TERM", "KILL"]);
    }

    /// Real budgets (tens of ms) so the escalation ladder is exercised against
    /// wall-clock without a 15 s test. Must stay well below the 100 ms
    /// [`KILL_POLL`] so a single injected-sleep-free poll passes the deadline
    /// check deterministically.
    const FAKE_TERM_BUDGET: Duration = Duration::from_millis(40);
    const FAKE_KILL_GRACE: Duration = Duration::from_millis(200);

    /// Drive [`escalate_worker`] with an injected signal record and a fake pid
    /// that "dies" `death_after` after the ladder starts — `None` = never
    /// dies. The injected sleep is a no-op, so liveness is wall-clock-bounded
    /// by the budgets and every test finishes in well under a second. Returns
    /// (signals sent, outcome).
    fn run_fake_escalation(death_after: Option<Duration>) -> (Vec<String>, Result<bool, StoreError>) {
        let start = std::time::Instant::now();
        let sent: std::cell::RefCell<Vec<String>> = std::cell::RefCell::new(Vec::new());
        let result = escalate_worker(
            42,
            &|sig| {
                sent.borrow_mut().push(sig.to_string());
                Ok(())
            },
            &mut move || death_after.is_none_or(|d| start.elapsed() < d),
            &mut |_d: Duration| {},
            FAKE_TERM_BUDGET,
            FAKE_KILL_GRACE,
        );
        (sent.into_inner(), result)
    }

    /// Spawn a real detached sleeper that is reparented to init (shell
    /// double-fork), so when it dies there is no unreaped zombie left in this
    /// process — exactly how a detached worker behaves in production. Returns
    /// the sleeper's pid.
    fn spawn_detached_sleeper() -> i64 {
        let script = "nohup /bin/sleep 30 >/dev/null 2>&1 </dev/null & echo $!";
        let output = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(script)
            .output()
            .expect("sh -c");
        let pid = String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse::<i64>()
            .expect("child pid on stdout");
        // Give the parent shell time to exit so init owns the sleeper before
        // the liveness assertions below start probing /proc.
        std::thread::sleep(Duration::from_millis(50));
        pid
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn kill_worker_terms_a_real_child_within_budget() {
        // Real-path TERM: a cooperative detached child dies fast; the
        // fake-signal tests above cover the escalation ordering and the
        // fail-closed refusal.
        let pid = spawn_detached_sleeper();
        assert!(pid_alive(pid), "precondition: sleeper alive");
        let store = FsRegistryStore::new("/tmp", "/tmp", None, None);
        store.kill_worker("vm", Some(pid)).expect("kill_worker ok");
        assert!(!pid_alive(pid), "TERM must reap the child");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn kill_qemu_sigkills_a_real_child() {
        // Reap path (W4-3): SIGKILL directly, no escalation (oracle
        // `registry.ts:842`).
        let pid = spawn_detached_sleeper();
        assert!(pid_alive(pid), "precondition: sleeper alive");
        let store = FsRegistryStore::new("/tmp", "/tmp", None, None);
        store.kill_qemu(pid).expect("kill_qemu ok");
        // `signal` returns when the `kill` tool exits — the dying task may not
        // have been torn down from /proc yet. Poll briefly (the production
        // kill_qemu is oracle-faithful fire-and-forget; the poll is test-side).
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while std::time::Instant::now() < deadline && pid_alive(pid) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!pid_alive(pid), "SIGKILL must reap the child");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn kill_worker_none_pid_falls_back_to_pidfile() {
        // No pid in the snapshot → the adapter re-reads worker.pid (oracle
        // `killWorker`). A real child whose pid lives in the pidfile is
        // reaped even though `pid: None` was passed.
        let runtime_root = std::env::temp_dir().join(format!(
            "vb-registry-fs-pidfile-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&runtime_root);
        std::fs::create_dir_all(runtime_root.join("vm")).unwrap();
        let pid = spawn_detached_sleeper();
        std::fs::write(
            runtime_root.join("vm").join("worker.pid"),
            format!("{{\"pid\":{pid},\"nonce\":\"x\"}}"),
        )
        .unwrap();
        let store = FsRegistryStore::new("/tmp", &runtime_root, None, None);
        store
            .kill_worker("vm", None)
            .expect("kill_worker via pidfile fallback");
        assert!(
            !pid_alive(pid),
            "pidfile fallback must reap the child"
        );
        let _ = std::fs::remove_dir_all(&runtime_root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn signal_already_exited_pid_is_success_not_abort() {
        // M-20 regression: the worker/qemu died between the caller's liveness
        // probe and the signal. `signal` must report Ok (the pid is provably
        // gone), not the ESRCH error that aborts `vb rm --force`.
        let pid = spawn_detached_sleeper();
        assert!(pid_alive(pid), "precondition: sleeper alive");
        signal(pid, "KILL").expect("first kill ok");
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline && pid_alive(pid) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!pid_alive(pid), "sleeper must be reaped");
        // Already gone: this is the ESRCH race — success, not abort.
        signal(pid, "KILL").expect("already-exited pid must be Ok");
    }

    #[test]
    fn base_image_ok_requires_all_files_and_manifest() {
        // H-30 regression: the attestation gate must reject a base that is
        // missing ANY of the three staged files, the manifest, or whose
        // manifest does not self-attest the requested hash.
        let root = std::env::temp_dir().join(format!("vb-fs-base-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let hash = "a".repeat(64);
        let dir = root.join("bases").join(&hash);
        std::fs::create_dir_all(&dir).unwrap();
        for name in BASE_FILES {
            std::fs::write(dir.join(name), b"x").unwrap();
        }
        std::fs::write(dir.join("base-manifest.json"), format!(r#"{{"hash":"{hash}"}}"#)).unwrap();
        let store = FsRegistryStore::new(&root, &root, None, None);
        assert!(
            store.base_image_ok(&hash).is_ok(),
            "complete base must attest: {:?}",
            store.base_image_ok(&hash)
        );

        // Manifest missing (the regression): must fail attestation.
        std::fs::remove_file(dir.join("base-manifest.json")).unwrap();
        assert!(
            store.base_image_ok(&hash).is_err(),
            "manifest-missing base must fail attestation"
        );
        std::fs::write(dir.join("base-manifest.json"), format!(r#"{{"hash":"{hash}"}}"#)).unwrap();

        // One of the three base files missing: must fail.
        std::fs::remove_file(dir.join("vmlinuz.bin")).unwrap();
        assert!(
            store.base_image_ok(&hash).is_err(),
            "file-missing base must fail attestation"
        );
        std::fs::write(dir.join("vmlinuz.bin"), b"x").unwrap();

        // Manifest that does not self-attest the requested hash: must fail.
        std::fs::write(dir.join("base-manifest.json"), r#"{"hash":"deadbeef"}"#).unwrap();
        assert!(
            store.base_image_ok(&hash).is_err(),
            "hash-mismatch manifest must fail attestation"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn staged_qemu_arg_matches_through_symlink() {
        // H-30 regression: the arg (a live process's argv) is canonicalized
        // here; the staged dir given through a symlink must canonicalize to
        // the same real path (the macOS `/var` → `/private/var` shape).
        let root = std::env::temp_dir().join(format!("vb-fs-staged-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let real = root.join("real-staged");
        let sym = root.join("sym-staged");
        std::fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&real, &sym).unwrap();
        std::fs::write(real.join("qemu-system-x86_64"), b"x").unwrap();
        let store = FsRegistryStore::new(&root, &root, None, None);
        let arg = format!("{}/qemu-system-x86_64", sym.display());
        let staged = sym.display().to_string();
        assert!(
            store.arg_is_staged_qemu(&arg, &staged),
            "canonicalized staged dir must match the canonicalized arg"
        );
        // A foreign absolute path is still refused.
        let foreign = std::env::temp_dir().join("vb-fs-staged-foreign");
        std::fs::create_dir_all(&foreign).unwrap();
        assert!(!store.arg_is_staged_qemu("/bin/ls", &staged));
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&foreign);
    }

    #[test]
    fn write_last_exit_publishes_and_leaves_no_tmp() {
        // M-23 regression: write → read back, no `.tmp` leak.
        let root = std::env::temp_dir().join(format!("vb-fs-lastexit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = FsRegistryStore::new(&root, &root, None, None);
        let json = "{\"status\":\"stopped\",\"reason\":\"stop-requested\"}";
        store.write_last_exit("vm", json).expect("write_last_exit ok");
        let state = root.join("vms").join("vm").join("state");
        assert_eq!(std::fs::read_to_string(state.join("last-exit")).unwrap(), json);
        let tmps = tmp_names(&state);
        assert!(tmps.is_empty(), "no .tmp file may survive the publish: {tmps:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn write_last_exit_failed_rename_leaves_no_tmp() {
        // M-23 regression: a failed publish must not leak the temp file.
        // Poison: `last-exit` exists as a DIRECTORY, so the atomic rename
        // (regular file → existing dir) fails with EISDIR on every platform.
        let root = std::env::temp_dir().join(format!("vb-fs-lastexit-fail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let state = root.join("vms").join("vm").join("state");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir(state.join("last-exit")).unwrap();
        let store = FsRegistryStore::new(&root, &root, None, None);
        let result = store.write_last_exit("vm", "{}");
        assert!(result.is_err(), "rename onto a directory must fail");
        let tmps = tmp_names(&state);
        assert!(tmps.is_empty(), "failed rename leaked temps: {tmps:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// File names under `dir` (test helper for the tmp-leak assertions).
    fn tmp_names(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .expect("state dir readable")
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".tmp-"))
            .collect()
    }

    #[test]
    fn qemu_arg_matches_the_ts_regex() {
        // Golden cases for /(^|[\\/])qemu-system-[a-z0-9_]+(\.exe)?$/.
        assert!(is_qemu_arg("qemu-system-x86_64"));
        assert!(is_qemu_arg("/usr/bin/qemu-system-x86_64"));
        assert!(is_qemu_arg("/opt/vb/resources/qemu/linux/qemu-system-aarch64"));
        assert!(is_qemu_arg("C:\\tools\\qemu-system-x86_64.exe"));
        assert!(is_qemu_arg("qemu-system-x86_64.exe"));
        assert!(!is_qemu_arg("xqemu-system-x86_64"));
        assert!(!is_qemu_arg("qemu-img"));
        assert!(!is_qemu_arg("qemu-system-"));
        assert!(!is_qemu_arg("qemu-system-X86"));
        assert!(!is_qemu_arg("qemu-system-x86_64 --foo"));
        assert!(!is_qemu_arg("/bin/qemu-system-x86_64.log"));
        assert!(!is_qemu_arg("node"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn walker_finds_a_live_qemu_named_process() {
        // A copy of /bin/sleep named like QEMU: the walker keys on argv,
        // exactly like the oracle.
        let dir = std::env::temp_dir().join(format!("vb-proc-walk-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let fake = dir.join("qemu-system-fake");
        std::fs::copy("/bin/sleep", &fake).unwrap();
        // Freshly written binaries can transiently exec with ETXTBSY: close()
        // defers the final fput, and the inode keeps a write reference until
        // the writeback worker drops it (visible under parallel-test load).
        // Bounded: a persistent ETXTBSY is a real failure, not a wait.
        let mut child = None;
        for attempt in 0..50 {
            match std::process::Command::new(&fake).arg("30").spawn() {
                Ok(c) => {
                    child = Some(c);
                    break;
                }
                Err(e) if e.raw_os_error() == Some(26) /* ETXTBSY */ && attempt < 49 => {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Err(e) => panic!("spawn fake qemu: {e}"),
            }
        }
        let mut child = child.expect("spawn retried within budget");
        let procs = enumerate_qemu();
        let found = procs.iter().find(|p| p.pid == i64::from(child.id()));
        assert!(found.is_some(), "walker missed pid {}", child.id());
        let p = found.unwrap();
        assert_eq!(p.args[0], fake.display().to_string());
        assert!(p.cmdline.contains("qemu-system-fake"));
        assert!(p.uid.is_some());
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
