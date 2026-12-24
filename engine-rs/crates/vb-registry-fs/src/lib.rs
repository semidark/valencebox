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

use vb_registry::store::{QemuProcess, RegistryStore, StoreError, TmpRoot};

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

/// Best-effort SIGTERM of a worker pid via the platform `kill` tool (no libc
/// dependency). Missing pid = nothing to do.
fn terminate(pid: Option<i64>) -> Result<(), StoreError> {
    let Some(pid) = pid else {
        return Ok(());
    };
    let status = if cfg!(windows) {
        Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/F"])
            .status()
    } else {
        Command::new("kill").arg(pid.to_string()).status()
    };
    match status {
        Ok(s) if s.success() => Ok(()),
        Ok(s) => Err(StoreError::Io(format!("kill {pid} failed: exit {s}"))),
        Err(e) => Err(StoreError::Io(format!("kill {pid}: {e}"))),
    }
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
        let root = self.state_dir.join("bases").join(hash).join("root.qcow2");
        if root.exists() {
            Ok(())
        } else {
            Err(format!("base image {} missing", root.display()))
        }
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
        let name = match arg_abs.file_name() {
            Some(n) => n.to_string_lossy().to_string(),
            None => return false,
        };
        arg_abs == Path::new(staged_dir).join(name)
    }

    fn kill_worker(&self, id: &str, pid: Option<i64>) -> Result<(), StoreError> {
        let _ = id;
        terminate(pid)
    }

    fn kill_qemu(&self, pid: i64) -> Result<(), StoreError> {
        terminate(Some(pid))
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
        // Atomic publish: tmp file + rename (oracle `writeFileAtomic`).
        let tmp = state.join(format!("last-exit.tmp-{}", std::process::id()));
        let mut file = std::fs::File::create(&tmp).map_err(|e| StoreError::Io(format!("{tmp:?}: {e}")))?;
        file.write_all(json.as_bytes())
            .map_err(|e| StoreError::Io(format!("{tmp:?}: {e}")))?;
        drop(file);
        std::fs::rename(&tmp, &final_path).map_err(|e| StoreError::Io(format!("{final_path:?}: {e}")))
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
        let mut child = std::process::Command::new(&fake)
            .arg("30")
            .spawn()
            .expect("spawn fake qemu");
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
