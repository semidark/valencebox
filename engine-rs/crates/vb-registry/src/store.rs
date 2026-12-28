// The injected abstract store (design item 22 "directory-as-truth" made
// testable) + a deterministic in-memory test store.
//
// The TS oracle (`sandbox/src/core/registry.ts`) talks to the filesystem,
// `process.kill`, `net.connect`, and `execFile(qemu-img)` directly. This port
// keeps the registry a PURE DECISION LAYER: every observation (enumeration,
// reads, liveness probes, process enumeration) and every mutation (kill,
// remove, write) is a [`RegistryStore`] method. Production adapters (real fs
// + process discovery) are a deliberate gap of this crate; the
// [`MemoryStore`] below is deterministic and dependency-free.
//
// Error handling mirrors the TS fail-open/fail-closed mix at each site:
// enumeration errors propagate (`StoreError`), while per-VM read probes that
// the oracle wraps in `try { } catch { /* no hint */ }` are `None`-returning.

use alloc::string::{String, ToString};
use alloc::vec::Vec;

/// A live QEMU process observation (TS `QemuProcess`, `registry.ts:212-219`).
/// Produced by the store's process-discovery adapter (a gap here).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QemuProcess {
    pub pid: i64,
    /// Same-uid check input; `None` where the platform probe can't tell.
    pub uid: Option<u32>,
    /// Full command line (space-joined args).
    pub cmdline: String,
    pub args: Vec<String>,
}

/// Which directory root a tmp sweep scans (TS doctor sweeps `vms/` and
/// `bases/` for crashed-create leftovers).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum TmpRoot {
    Vms,
    Bases,
}

/// Store failures. Per-VM reads that the TS oracle treats as "absent" (no
/// meta, no pidfile, no last-exit, no boot marker) are `None`, not errors;
/// only genuine enumeration/mutation failures are [`StoreError`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StoreError {
    Io(String),
    Unsupported(String),
}

impl core::fmt::Display for StoreError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            StoreError::Io(m) => write!(f, "{m}"),
            StoreError::Unsupported(m) => write!(f, "{m}"),
        }
    }
}

/// The abstract store the registry decision layer runs over.
///
/// Method shape follows the oracle's call sites one-for-one; names differ
/// because Rust. Implementations must be side-effecting for the `_*` write
/// methods; the read/probe methods are pure observations.
pub trait RegistryStore {
    // ---- enumeration ----

    /// VM directory ids under `vms/` (the store applies the TS
    /// `withFileTypes` directory filter; the pure layer additionally drops
    /// dot-prefixed names in `Registry::list`).
    fn list_vm_ids(&self) -> Result<Vec<String>, StoreError>;

    /// The VM directory path for `id` (adapter decides separators).
    fn vm_dir(&self, id: &str) -> String;

    /// `vm_dir(id)` + the platform's NATIVE path separator (the oracle's
    /// `path.sep`): the prefix a QEMU cmdline must contain to match this VM
    /// (TS: `p.cmdline.includes(vmDir + sep)`). A hardcoded `/` never appears
    /// in a canonical Windows `\` path, so the separator must be native
    /// (H-30).
    fn vm_dir_prefix(&self, id: &str) -> String {
        let dir = self.vm_dir(id);
        if dir.ends_with(['/', '\\']) {
            dir
        } else {
            let sep = if cfg!(windows) { '\\' } else { '/' };
            alloc::format!("{dir}{sep}")
        }
    }

    fn vm_dir_exists(&self, id: &str) -> bool;

    // ---- reads (raw text; parsing happens in the pure layer) ----

    /// `meta.json` contents; `None` when missing/unreadable.
    fn read_meta(&self, id: &str) -> Option<String>;

    /// `state/last-exit` contents; `None` when missing/unreadable.
    fn read_last_exit_text(&self, id: &str) -> Option<String>;

    /// `boot-generation` marker contents (untrimmed); `None` when the marker
    /// is missing/unreadable. The pure layer trims and compares to `never`.
    fn read_boot_generation(&self, id: &str) -> Option<String>;

    /// `worker.pid` pidfile pid; `None` when no pidfile/unreadable.
    fn read_pidfile_pid(&self, id: &str) -> Option<i64>;

    // ---- base-image gate (create-time; TS verifyBaseImage) ----

    /// `Ok(())` when the content-addressed base dir exists with all three
    /// staged files (`root.qcow2`, `vmlinuz.bin`, `initramfs.bin`) and its
    /// `base-manifest.json` self-attests `hash`; `Err(reason)` otherwise
    /// (TS `BaseCheck.reason`).
    fn base_image_ok(&self, hash: &str) -> Result<(), String>;

    // ---- probes ----

    /// `process.kill(pid, 0)` liveness (EPERM counts as alive).
    fn pid_alive(&self, pid: i64) -> bool;

    /// `worker.sock` accepted a connection (TS `probeSocket`, 1s budget).
    fn socket_reachable(&self, id: &str) -> bool;

    /// A socket file exists at the worker control socket path (doctor's
    /// stale-socket gate; TS `fs.existsSync(sock)`).
    fn socket_file_exists(&self, id: &str) -> bool;

    /// Live QEMU process enumeration (TS `enumerateQemuProcesses`).
    fn qemu_processes(&self) -> Result<Vec<QemuProcess>, StoreError>;

    /// Realpath of the staged QEMU platform dir; `None` when no staged build
    /// (the staged-path guard then rejects every kill).
    fn staged_qemu_dir(&self) -> Option<String>;

    /// The reconciler's own uid; `None` where the platform has no uid
    /// (Windows: the TS guard is then skipped).
    fn current_uid(&self) -> Option<u32>;

    /// True when `arg` is an absolute path that resolves into `staged_dir`
    /// (TS: `realpathSync(a) === path.join(stagedDir, basename(a))`).
    fn arg_is_staged_qemu(&self, arg: &str, staged_dir: &str) -> bool;

    // ---- mutations ----

    /// Gracefully stop a VM's worker (TS `killWorker`: SIGTERM, wait the stop
    /// grace, SIGKILL). `pid` is the pidfile pid when known.
    fn kill_worker(&self, id: &str, pid: Option<i64>) -> Result<(), StoreError>;

    /// SIGKILL a specific QEMU pid (reconcile's v1 action column).
    fn kill_qemu(&self, pid: i64) -> Result<(), StoreError>;

    /// Delete a VM directory recursively (TS `fs.rmSync(vmDir)`).
    fn remove_vm(&self, id: &str) -> Result<(), StoreError>;

    /// Delete a VM's runtime directory recursively.
    fn remove_runtime(&self, id: &str) -> Result<(), StoreError>;

    /// Remove one file from a VM's runtime dir (stale `worker.sock` /
    /// `worker.pid`); missing file is success (TS unlink-in-catch).
    fn remove_runtime_file(&self, id: &str, name: &str) -> Result<(), StoreError>;

    /// Atomically write `state/last-exit` (TS `writeFileAtomic`).
    fn write_last_exit(&self, id: &str, json: &str) -> Result<(), StoreError>;

    /// `qemu-img check` on the VM's overlay: `Ok(raw stdout)` when clean,
    /// `Err(raw stderr/message)` when not. Repair adds `-r all` (TS
    /// `checkOverlay`).
    fn check_overlay(&self, id: &str, repair: bool) -> Result<String, String>;

    // ---- tmp sweep (doctor hygiene) ----

    /// Names under a tmp-sweep root (`vms/` or `bases/`).
    fn tmp_entries(&self, root: TmpRoot) -> Vec<String>;

    /// Delete one tmp-sweep entry by name.
    fn remove_tmp_entry(&self, root: TmpRoot, name: &str) -> Result<(), StoreError>;
}

// ---- deterministic in-memory test store -------------------------------------

use core::cell::RefCell;
use alloc::collections::{BTreeMap, BTreeSet};

/// One VM's raw fixture contents in the [`MemoryStore`].
#[derive(Clone, Debug, Default)]
pub struct MemVm {
    pub meta: Option<String>,
    pub last_exit: Option<String>,
    pub boot_generation: Option<String>,
    pub pidfile_pid: Option<i64>,
}

/// A deterministic, side-effect-recording in-memory store for tests.
///
/// Every decision in this crate is exercised against this store; production
/// adapters replace it. "Liveness" is the `live_pids` set; socket
/// reachability is the `live_sockets` set; base validity is the `valid_bases`
/// set. Mutations are recorded through `RefCell` (the trait takes `&self`)
/// so tests can assert on them.
#[derive(Clone, Debug, Default)]
pub struct MemoryStore {
    /// VM id → fixture contents. Iteration is deterministic via `BTreeMap`
    /// (the pure layer sorts ids anyway).
    pub vms: BTreeMap<String, MemVm>,
    /// Pids considered alive by [`MemoryStore::pid_alive`].
    pub live_pids: BTreeSet<i64>,
    /// Vm ids whose `worker.sock` answers a probe.
    pub live_sockets: BTreeSet<String>,
    /// Vm ids whose socket *file* exists (may be stale).
    pub socket_files: BTreeSet<String>,
    /// Base hashes that pass `base_image_ok`.
    pub valid_bases: BTreeSet<String>,
    /// QEMU process observations returned by `qemu_processes`.
    pub qemu_procs: Vec<QemuProcess>,
    /// Staged QEMU dir for the staged-path guard.
    pub staged_dir: Option<String>,
    /// Reconciler uid.
    pub uid: Option<u32>,
    /// Overlay check results per vm id: `Ok(stdout)` / `Err(text)`.
    pub overlay_results: BTreeMap<String, Result<String, String>>,
    /// Tmp entries per root (swept by doctor).
    pub tmp: BTreeMap<TmpRoot, Vec<String>>,
    /// When set, `kill_worker` fails with this error instead of recording
    /// success — simulates a worker that survives SIGKILL so tests can pin
    /// the "destroy --force must not delete the VM dir" gate.
    pub kill_worker_err: Option<StoreError>,
    // ---- recorded mutations (assertion targets) ----
    /// `(id, pid)` of every `kill_worker` call.
    pub killed_workers: RefCell<Vec<(String, Option<i64>)>>,
    /// Every `kill_qemu` call pid.
    pub killed_qemu: RefCell<Vec<i64>>,
    /// Every `remove_vm` call id.
    pub removed_vms: RefCell<Vec<String>>,
    /// Every `remove_runtime` call id.
    pub removed_runtimes: RefCell<Vec<String>>,
    /// Every `remove_runtime_file` call `(id, name)`.
    pub removed_runtime_files: RefCell<Vec<(String, String)>>,
    /// Every `write_last_exit` call `(id, json)`.
    pub last_exit_writes: RefCell<Vec<(String, String)>>,
    /// `(root, name)` of every removed tmp entry.
    pub removed_tmp: RefCell<Vec<(TmpRoot, String)>>,
}

impl MemoryStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert a VM with only meta contents (the common create-path fixture).
    pub fn with_meta(&mut self, id: &str, meta: &str) -> &mut Self {
        self.vms
            .entry(id.to_string())
            .or_default()
            .meta
            .replace(meta.to_string());
        self
    }
}

impl RegistryStore for MemoryStore {
    fn list_vm_ids(&self) -> Result<Vec<String>, StoreError> {
        Ok(self.vms.keys().cloned().collect())
    }

    fn vm_dir(&self, id: &str) -> String {
        alloc::format!("/memstate/vms/{id}")
    }

    fn vm_dir_exists(&self, id: &str) -> bool {
        self.vms.contains_key(id)
    }

    fn read_meta(&self, id: &str) -> Option<String> {
        self.vms.get(id)?.meta.clone()
    }

    fn read_last_exit_text(&self, id: &str) -> Option<String> {
        self.vms.get(id)?.last_exit.clone()
    }

    fn read_boot_generation(&self, id: &str) -> Option<String> {
        self.vms.get(id)?.boot_generation.clone()
    }

    fn read_pidfile_pid(&self, id: &str) -> Option<i64> {
        self.vms.get(id)?.pidfile_pid
    }

    fn base_image_ok(&self, hash: &str) -> Result<(), String> {
        if self.valid_bases.contains(hash) {
            Ok(())
        } else {
            Err(alloc::format!("base image {hash} missing or inconsistent"))
        }
    }

    fn pid_alive(&self, pid: i64) -> bool {
        self.live_pids.contains(&pid)
    }

    fn socket_reachable(&self, id: &str) -> bool {
        self.live_sockets.contains(id)
    }

    fn socket_file_exists(&self, id: &str) -> bool {
        self.socket_files.contains(id)
    }

    fn qemu_processes(&self) -> Result<Vec<QemuProcess>, StoreError> {
        Ok(self.qemu_procs.clone())
    }

    fn staged_qemu_dir(&self) -> Option<String> {
        self.staged_dir.clone()
    }

    fn current_uid(&self) -> Option<u32> {
        self.uid
    }

    fn arg_is_staged_qemu(&self, arg: &str, staged_dir: &str) -> bool {
        // Mirror the TS guard: absolute path whose realpath is
        // `staged_dir/<basename>`. In-memory approximation: the arg must be
        // absolute and exactly `staged_dir/<basename>`.
        let absolute = arg.starts_with('/');
        let name = arg.rsplit(['/', '\\']).next().unwrap_or("");
        absolute && !name.is_empty() && alloc::format!("{staged_dir}/{name}") == arg
    }

    fn kill_worker(&self, id: &str, pid: Option<i64>) -> Result<(), StoreError> {
        if let Some(err) = &self.kill_worker_err {
            return Err(err.clone());
        }
        self.killed_workers
            .borrow_mut()
            .push((id.to_string(), pid));
        Ok(())
    }

    fn kill_qemu(&self, pid: i64) -> Result<(), StoreError> {
        self.killed_qemu.borrow_mut().push(pid);
        Ok(())
    }

    fn remove_vm(&self, id: &str) -> Result<(), StoreError> {
        self.removed_vms.borrow_mut().push(id.to_string());
        Ok(())
    }

    fn remove_runtime(&self, id: &str) -> Result<(), StoreError> {
        self.removed_runtimes.borrow_mut().push(id.to_string());
        Ok(())
    }

    fn remove_runtime_file(&self, id: &str, name: &str) -> Result<(), StoreError> {
        self.removed_runtime_files
            .borrow_mut()
            .push((id.to_string(), name.to_string()));
        Ok(())
    }

    fn write_last_exit(&self, id: &str, json: &str) -> Result<(), StoreError> {
        self.last_exit_writes
            .borrow_mut()
            .push((id.to_string(), json.to_string()));
        Ok(())
    }

    fn check_overlay(&self, id: &str, _repair: bool) -> Result<String, String> {
        self.overlay_results
            .get(id)
            .cloned()
            .unwrap_or_else(|| Err("overlay.qcow2 missing".to_string()))
    }

    fn tmp_entries(&self, root: TmpRoot) -> Vec<String> {
        self.tmp.get(&root).cloned().unwrap_or_default()
    }

    fn remove_tmp_entry(&self, root: TmpRoot, name: &str) -> Result<(), StoreError> {
        self.removed_tmp
            .borrow_mut()
            .push((root, name.to_string()));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vm_dir_prefix_appends_the_native_separator() {
        // H-30 regression: the reconcile identity match
        // (`proc.cmdline.contains(vm_dir_prefix(id))`) compares against the
        // platform's native paths — a hardcoded `/` never appears in a
        // canonical Windows `\` path, so the separator must be native.
        let store = MemoryStore::new();
        let prefix = store.vm_dir_prefix("vm-1");
        let sep = if cfg!(windows) { '\\' } else { '/' };
        assert_eq!(prefix, alloc::format!("/memstate/vms/vm-1{sep}"));
    }
}
