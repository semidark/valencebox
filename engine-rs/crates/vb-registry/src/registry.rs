// Directory-as-truth VM registry operations as pure decisions over an
// injected [`RegistryStore`] — the port of `sandbox/src/core/registry.ts`
// (list/status/create/destroy/reconcile/doctor) minus every direct
// fs/process/net call (those live behind the store trait; production
// adapters are a deliberate gap of this crate).
//
// Observable semantics mirrored from the oracle:
//   - `Registry.status` derives state at read time and never writes
//     authoritative state; it supplies `qemuAlive: false` (STATE-03:
//     "Registry.status() currently supplies qemuAlive: false" — the
//     `orphaned` distinction needs reconcile).
//   - `list` enumerates, drops dot-prefixed names, sorts by id, and derives
//     each entry.
//   - `create` validates (id charset, absolute workspaceDir, base-hash
//     shape + store base gate, not-exists, workspaceMb range) and builds the
//     `VmMeta`; timestamp/generation/randomness are INJECTED (the oracle uses
//     `Date.now()` + `crypto.randomBytes`, which a pure layer cannot own).
//     Artifact building (qemu-img overlay/workspace, seed image, atomic
//     publish) stays with the store adapter.
//   - `destroy` refuses on a live VM unless `force` (force SIGTERMs the
//     worker through the store); the host workspaceDir is never touched
//     (hard invariant — nothing in this crate can touch it anyway).
//   - `reconcile` matches live QEMU processes to VM dirs by the VM-dir path
//     in argv, applies the guard ladder (worker live → boot marker → uid →
//     staged binary → reap flag), reaps (v1) / adopts (v2) matched orphans,
//     NEVER kills foreign QEMU, and records unclean-host-shutdown reasons
//     (`host-shutdown` / `unknown`) idempotently.
//   - `doctor` = reconcile + stale socket/pidfile cleanup + crashed-tmp sweep
//     + overlay check (the qemu-img invocation itself is a store method).
//   - `uncleanStartBlock` is the `vb start` dirty-overlay gate (CLI-02).

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use vb_model::domain::{StopReason, VmId, VmIdError, VmState};

use crate::meta::{parse_meta, GuestArch, MetaError, VmMeta, META_SCHEMA_VERSION};
use crate::state::{
    derive_state, is_terminal_state, is_worker_state, parse_last_exit, format_last_exit,
    LastExit, StateInputs, VmStatus,
};
use crate::store::{QemuProcess, RegistryStore, StoreError, TmpRoot};

/// Matches the images build default (build-guest.sh WORKSPACE_MB;
/// `registry.ts:27`).
pub const DEFAULT_WORKSPACE_MB: i64 = 10240;

/// Create-time boot-generation marker value: proves no boot has happened yet
/// (`registry.ts:32`). Reconcile must not infer host-shutdown from it.
pub const BOOT_NEVER: &str = "never";

/// workspaceMb bounds enforced at create (`registry.ts:498-500`).
pub const WORKSPACE_MB_MIN: i64 = 512;
pub const WORKSPACE_MB_MAX: i64 = 1_048_576;

/// One listed VM: identity, optional meta (with error detail), derived
/// status, and the pidfile pid when one was readable (TS `RegistryEntry`).
#[derive(Clone, Debug, PartialEq)]
pub struct RegistryEntry {
    pub id: String,
    pub meta: Option<VmMeta>,
    /// Set when meta.json is missing/unparseable/version-unsupported (entry
    /// still listed — TS `metaError`).
    pub meta_error: Option<String>,
    pub status: VmStatus,
    pub worker_pid: Option<i64>,
}

impl RegistryEntry {
    fn default_status(id: &str) -> Self {
        RegistryEntry {
            id: id.to_string(),
            meta: None,
            meta_error: None,
            status: VmStatus {
                state: VmState::Stopped,
                reason: Some(StopReason::WorkerCrash),
                ..VmStatus::default()
            },
            worker_pid: None,
        }
    }
}

/// Errors of the registry decision layer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RegistryError {
    /// Invalid VM id at the entry point (`assertVmId`).
    VmId(VmIdError),
    /// Store enumeration/mutation failure.
    Store(StoreError),
    /// A verb refusal with the oracle's message (destroy without force,
    /// create validation failures).
    Refused(String),
}

impl core::fmt::Display for RegistryError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            RegistryError::VmId(e) => write!(f, "{e}"),
            RegistryError::Store(e) => write!(f, "{e}"),
            RegistryError::Refused(m) => write!(f, "{m}"),
        }
    }
}

impl From<VmIdError> for RegistryError {
    fn from(e: VmIdError) -> Self {
        RegistryError::VmId(e)
    }
}

impl From<StoreError> for RegistryError {
    fn from(e: StoreError) -> Self {
        RegistryError::Store(e)
    }
}

/// Inputs to [`Registry::create`]. `generation` and `created` are injected by
/// the caller (the oracle derives them from `Date.now()` + randomness); the
/// decision layer stays deterministic.
#[derive(Clone, Debug)]
pub struct CreateInput<'a> {
    pub id: &'a str,
    pub name: Option<&'a str>,
    pub guest: GuestArch,
    /// Content-addressed base the overlay backs onto.
    pub base_hash: &'a str,
    /// Host workspace dir — referenced only, never written or deleted.
    pub workspace_dir: &'a str,
    /// Resolved per-VM spec payload (opaque to the registry).
    pub spec: vb_model::json::Value,
    pub workspace_mb: Option<i64>,
    /// Boot generation string for the new instance (e.g.
    /// `gen-<base36 time>-<random hex>`); injected.
    pub generation: &'a str,
    /// `created` timestamp (ISO string); injected.
    pub created: &'a str,
}

/// The pure registry over an injected store.
#[derive(Clone, Debug)]
pub struct Registry<S: RegistryStore> {
    store: S,
}

impl<S: RegistryStore> Registry<S> {
    pub fn new(store: S) -> Self {
        Registry { store }
    }

    pub fn store(&self) -> &S {
        &self.store
    }

    // ---- list / status ----

    /// Enumerate VMs and derive state at read time (never writes
    /// authoritative state). Dot-prefixed names are dropped and ids sorted,
    /// matching `registry.ts:585-598`.
    pub fn list(&self) -> Result<Vec<RegistryEntry>, RegistryError> {
        let mut names: Vec<String> = self
            .store
            .list_vm_ids()?
            .into_iter()
            .filter(|n| !n.starts_with('.'))
            .collect();
        names.sort();
        let mut entries = Vec::with_capacity(names.len());
        for id in names {
            entries.push(self.status(&id)?);
        }
        Ok(entries)
    }

    /// Derive one VM's entry (TS `Registry.status`, `registry.ts:600-645`).
    ///
    /// Probes: meta.json, `worker.pid` pidfile liveness, `worker.sock`
    /// reachability (either proves the worker alive), the `state/last-exit`
    /// hint, and the `boot-generation` marker. `qemuAlive` is `false` here by
    /// design (STATE-03): the `orphaned` distinction belongs to reconcile.
    pub fn status(&self, id: &str) -> Result<RegistryEntry, RegistryError> {
        let vm_id = VmId::new(id)?;
        let mut entry = RegistryEntry::default_status(vm_id.as_str());

        match self.store.read_meta(vm_id.as_str()) {
            Some(text) => match parse_meta(&text) {
                Ok(meta) => {
                    if meta.schema_version != META_SCHEMA_VERSION as f64 {
                        // TS still lists the meta but flags the mismatch.
                        entry.meta_error = Some(
                            MetaError::UnsupportedSchemaVersion {
                                got: meta.schema_version,
                            }
                            .to_string(),
                        );
                    }
                    entry.meta = Some(meta);
                }
                Err(err) => entry.meta_error = Some(err.to_string()),
            },
            None => {
                entry.meta_error = Some(
                    MetaError::Unreadable {
                        detail: "missing".to_string(),
                    }
                    .to_string(),
                )
            }
        }

        let mut worker_alive = false;
        if let Some(pid) = self.store.read_pidfile_pid(vm_id.as_str()) {
            entry.worker_pid = Some(pid);
            worker_alive = self.store.pid_alive(pid);
        }
        let socket_reachable = self.store.socket_reachable(vm_id.as_str());
        worker_alive = worker_alive || socket_reachable;

        let last_exit = self
            .store
            .read_last_exit_text(vm_id.as_str())
            .and_then(|text| parse_last_exit(&text));
        // Missing boot marker fails closed to worker-crash (not neverStarted).
        let never_started = self
            .store
            .read_boot_generation(vm_id.as_str())
            .is_some_and(|m| m.trim() == BOOT_NEVER);

        entry.status = derive_state(&StateInputs {
            worker_alive,
            qemu_alive: false,
            socket_reachable,
            hello_observed: false,
            stop_in_progress: false,
            last_exit,
            never_started,
        });
        Ok(entry)
    }

    // ---- create ----

    /// Validate a create request and build the `VmMeta` it would publish
    /// (TS `Registry.create` validation, `registry.ts:488-500` +
    /// `verifyBaseImage`'s pure hash-shape check). Refusals carry the
    /// oracle's messages.
    pub fn create(&self, input: CreateInput<'_>) -> Result<VmMeta, RegistryError> {
        let vm_id = VmId::new(input.id)?;
        if !is_absolute_path(input.workspace_dir) {
            return Err(RegistryError::Refused(format!(
                "workspaceDir must be an absolute path, got '{}'",
                input.workspace_dir
            )));
        }
        // verifyBaseImage's pure gate: the hash must be sha256 hex before the
        // store is asked about content-addressed existence.
        if !is_sha256_hex(input.base_hash) {
            return Err(RegistryError::Refused(format!(
                "cannot create VM: base hash '{}' is not sha256 hex",
                input.base_hash
            )));
        }
        self.store
            .base_image_ok(input.base_hash)
            .map_err(|reason| {
                RegistryError::Refused(format!("cannot create VM: {reason}"))
            })?;
        let vm_dir = self.store.vm_dir(vm_id.as_str());
        if self.store.vm_dir_exists(vm_id.as_str()) {
            return Err(RegistryError::Refused(format!(
                "vm '{}' already exists ({vm_dir})",
                vm_id.as_str()
            )));
        }
        let workspace_mb = input.workspace_mb.unwrap_or(DEFAULT_WORKSPACE_MB);
        if !(WORKSPACE_MB_MIN..=WORKSPACE_MB_MAX).contains(&workspace_mb) {
            return Err(RegistryError::Refused(format!(
                "workspaceMb must be an integer in 512..1048576 MiB, got {workspace_mb}"
            )));
        }

        Ok(VmMeta {
            schema_version: META_SCHEMA_VERSION as f64,
            id: vm_id.as_str().to_string(),
            name: input.name.unwrap_or(vm_id.as_str()).to_string(),
            created: input.created.to_string(),
            base_hash: input.base_hash.to_string(),
            guest: input.guest,
            spec: input.spec.clone(),
            workspace_dir: input.workspace_dir.to_string(),
            generation: input.generation.to_string(),
            workspace_mb: workspace_mb as f64,
        })
    }

    // ---- rebuild ----

    // ---- destroy ----

    /// Refuse-or-destroy decision (TS `Registry.destroy`,
    /// `registry.ts:655-671`). A live VM (non-terminal state) refuses
    /// without `force`; with `force` the worker is stopped through the store
    /// first — the store's `kill_worker` owns the full oracle escalation
    /// (SIGTERM → bounded wait ≤ 15 s → SIGKILL) and only returns `Ok` once
    /// the worker is dead or force-killed, so `remove_vm` here never runs
    /// under a live worker. The host workspaceDir is NEVER touched — nothing
    /// in this crate can reach it.
    pub fn destroy(&self, id: &str, force: bool) -> Result<(), RegistryError> {
        let entry = self.status(id)?;
        let live = !is_terminal_state(entry.status.state);
        if live {
            if !force {
                return Err(RegistryError::Refused(format!(
                    "vm '{}' is {}; refusing to destroy (use force)",
                    entry.id,
                    entry.status.state.as_str()
                )));
            }
            self.store.kill_worker(&entry.id, entry.worker_pid)?;
        }
        self.store.remove_vm(&entry.id)?;
        self.store.remove_runtime(&entry.id)?;
        Ok(())
    }

    // ---- reconcile ----

    /// Reconcile decisions + effects (TS `Registry.reconcile`,
    /// `registry.ts:784-884`). `recorded_at` is the ISO timestamp stamped on
    /// reasons this pass writes (the oracle uses `new Date().toISOString()`;
    /// injected here for determinism).
    pub fn reconcile(&self, reap: bool, recorded_at: &str) -> Result<ReconcileReport, RegistryError> {
        let mut report = ReconcileReport::default();
        let entries = self.list()?;
        let procs = self.store.qemu_processes()?;
        let staged_dir = self.store.staged_qemu_dir();
        let uid = self.store.current_uid();

        let mut matched: Vec<String> = Vec::new();
        for proc in &procs {
            let owner = find_owner(proc, &entries, |id| self.store.vm_dir_prefix(id));
            let Some(owner) = owner else {
                // NEVER silently kill a QEMU that matches no VM dir.
                report.foreign.push(ForeignQemu {
                    pid: proc.pid,
                    cmdline: truncate_chars(&proc.cmdline, 200),
                });
                continue;
            };
            matched.push(owner.id.clone());
            let marker = self
                .store
                .read_boot_generation(&owner.id)
                .map(|m| m.trim().to_string());
            let has_last_exit = self.store.read_last_exit_text(&owner.id).is_some();
            let staged_check = |arg: &str| -> bool {
                staged_dir.as_deref().is_some_and(|dir| {
                    is_qemu_arg(arg) && is_absolute_path(arg) && self.store.arg_is_staged_qemu(arg, dir)
                })
            };
            let classification = classify_orphan(
                &owner.id,
                owner.status.state,
                proc,
                &ReconcileGuardContext {
                    staged_dir: staged_dir.as_deref(),
                    uid,
                    boot_marker: marker.as_deref(),
                    staged_check: &staged_check,
                },
                reap,
            );
            match classification {
                ReconcileClassification::Adopt { pid } => {
                    // v1 action column: kill (TS ignores "already gone").
                    let _ = self.store.kill_qemu(pid);
                    report.reaped.push(ReapedQemu { id: owner.id.clone(), pid });
                    // Mark the reason unless a more specific hint exists.
                    if !has_last_exit {
                        let exit = LastExit::Stopped {
                            reason: StopReason::Reaped,
                            at: recorded_at.to_string(),
                        };
                        self.store.write_last_exit(&owner.id, &format_last_exit(&exit))?;
                        report
                            .recorded
                            .push(RecordedReason { id: owner.id.clone(), reason: StopReason::Reaped });
                    }
                }
                ReconcileClassification::RefuseAmbiguous { id, why, .. } => {
                    report.skipped.push(Skipped { id, why });
                }
                ReconcileClassification::RefuseForeign { pid, cmdline } => {
                    report.foreign.push(ForeignQemu { pid, cmdline });
                }
                ReconcileClassification::Cleanup { .. } => {
                    // Not produced by classify_orphan; reserved for callers
                    // that pre-classify (see classify_unclean).
                }
            }
        }

        // Unclean host shutdown detection: dead worker, no QEMU, no exit
        // hint. Idempotent: recorded reasons stop matching worker-crash.
        for entry in &entries {
            if matched.contains(&entry.id) {
                continue;
            }
            let Some(reason) = classify_unclean(&entry.status, self.store.read_boot_generation(&entry.id).as_deref().map(|m| m.trim())) else {
                continue;
            };
            let exit = LastExit::Stopped {
                reason,
                at: recorded_at.to_string(),
            };
            self.store.write_last_exit(&entry.id, &format_last_exit(&exit))?;
            report.recorded.push(RecordedReason { id: entry.id.clone(), reason });
        }
        Ok(report)
    }

    // ---- doctor ----

    /// reconcile + hygiene (TS `Registry.doctor`, `registry.ts:895-960`):
    /// stale sockets/pidfiles of dead workers, crashed-create tmp sweep, and
    /// overlay checks. The qemu-img invocation itself is a store method.
    pub fn doctor(
        &self,
        repair: bool,
        recorded_at: &str,
    ) -> Result<DoctorReport, RegistryError> {
        let mut report = DoctorReport {
            reconcile: self.reconcile(true, recorded_at)?,
            cleaned: Vec::new(),
            overlays: Vec::new(),
            errors: Vec::new(),
        };
        let entries = self.list()?;
        for entry in &entries {
            if is_worker_state(entry.status.state) {
                continue;
            }
            // Stale socket: only remove when nothing answers on it.
            if self.store.socket_file_exists(&entry.id)
                && !self.store.socket_reachable(&entry.id)
                && self
                    .store
                    .remove_runtime_file(&entry.id, "worker.sock")
                    .is_ok()
            {
                report
                    .cleaned
                    .push(Cleaned::Socket { id: entry.id.clone() });
            }
            // Stale pidfile of a dead worker.
            if let Some(pid) = self.store.read_pidfile_pid(&entry.id) {
                if !self.store.pid_alive(pid)
                    && self
                        .store
                        .remove_runtime_file(&entry.id, "worker.pid")
                        .is_ok()
                {
                    report
                        .cleaned
                        .push(Cleaned::PidFile { id: entry.id.clone() });
                }
            }
            // Overlay integrity (dirty after unclean shutdown).
            match self.store.check_overlay(&entry.id, repair) {
                Ok(output) => report.overlays.push(DoctorOverlay {
                    id: entry.id.clone(),
                    clean: true,
                    output: tail_lines(&output, 3),
                }),
                Err(text) => report.overlays.push(DoctorOverlay {
                    id: entry.id.clone(),
                    clean: false,
                    output: tail_lines(&text, 3),
                }),
            }
        }
        // Sweep crashed-create/import tmp dirs whose creating pid is dead.
        for root in [TmpRoot::Vms, TmpRoot::Bases] {
            for name in self.store.tmp_entries(root) {
                let is_tmp = name.starts_with(".tmp-") || name.contains(".tmp-");
                let Some(owner_pid) = trailing_pid(&name) else {
                    continue;
                };
                if !is_tmp || self.store.pid_alive(owner_pid) {
                    continue;
                }
                if self.store.remove_tmp_entry(root, &name).is_ok() {
                    report.cleaned.push(Cleaned::TmpDir { root, name });
                }
            }
        }
        Ok(report)
    }
}

// ---- pure classification (reconcile decisions) -------------------------------

/// Why a matched orphan QEMU was refused action (TS `report.skipped[].why`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GuardRefusal {
    /// A worker is live for this VM — never touch it.
    WorkerLive,
    /// No `boot-generation` marker — refuse to reap.
    NoBootMarker,
    /// The process runs under a different uid.
    ForeignUid,
    /// The process is not the staged QEMU binary.
    NotStagedQemu,
    /// A guarded orphan, but reap is disabled.
    ReapDisabled,
}

impl GuardRefusal {
    /// The TS report string (`registry.ts:807-838`).
    pub fn as_str(self) -> &'static str {
        match self {
            GuardRefusal::WorkerLive => "worker live",
            GuardRefusal::NoBootMarker => "no boot-generation marker",
            GuardRefusal::ForeignUid => "foreign uid",
            GuardRefusal::NotStagedQemu => "not the staged QEMU binary",
            GuardRefusal::ReapDisabled => "orphaned (reap disabled)",
        }
    }
}

/// Reconcile classification for one observed QEMU process (design item 22;
/// the v2 design flips the `Adopt` action column from kill to adopt).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReconcileClassification {
    /// Matched a VM dir, every guard passed: the v1 executor kills the pid
    /// (report.reaped); v2 flips this to adopt.
    Adopt { pid: i64 },
    /// Matched a VM dir but a guard refuses action.
    RefuseAmbiguous {
        id: String,
        pid: i64,
        why: GuardRefusal,
    },
    /// Matches no VM dir — reported, NEVER acted on.
    RefuseForeign { pid: i64, cmdline: String },
    /// Unclean-shutdown reason recording (see [`classify_unclean`]).
    Cleanup { id: String, reason: StopReason },
}

/// Guard facts for [`classify_orphan`], gathered once per reconcile pass.
pub struct ReconcileGuardContext<'a> {
    /// Realpath of the staged QEMU platform dir (`None` = no staged build;
    /// the staged-path guard then rejects every kill).
    pub staged_dir: Option<&'a str>,
    /// The reconciler's uid (`None` = platform has none; guard skipped).
    pub uid: Option<u32>,
    /// The owner VM's trimmed `boot-generation` marker (`None` = missing).
    pub boot_marker: Option<&'a str>,
    /// True when a process arg is an absolute path resolving into the staged
    /// dir (the store's realpath check).
    pub staged_check: &'a dyn Fn(&str) -> bool,
}

/// Classify one QEMU process against its (optional) owner VM entry — the
/// pure guard ladder of `registry.ts:798-857`, in oracle order:
/// worker-live → boot marker → uid → staged binary → reap flag.
pub fn classify_orphan(
    owner_id: &str,
    owner_state: VmState,
    proc: &QemuProcess,
    ctx: &ReconcileGuardContext<'_>,
    reap: bool,
) -> ReconcileClassification {
    if is_worker_state(owner_state) {
        return ReconcileClassification::RefuseAmbiguous {
            id: owner_id.to_string(),
            pid: proc.pid,
            why: GuardRefusal::WorkerLive,
        };
    }
    if ctx.boot_marker.is_none() {
        return ReconcileClassification::RefuseAmbiguous {
            id: owner_id.to_string(),
            pid: proc.pid,
            why: GuardRefusal::NoBootMarker,
        };
    }
    if let (Some(mine), Some(theirs)) = (ctx.uid, proc.uid) {
        if mine != theirs {
            return ReconcileClassification::RefuseAmbiguous {
                id: owner_id.to_string(),
                pid: proc.pid,
                why: GuardRefusal::ForeignUid,
            };
        }
    }
    let staged = ctx.staged_dir.is_some() && proc.args.iter().any(|a| (ctx.staged_check)(a));
    if !staged {
        return ReconcileClassification::RefuseAmbiguous {
            id: owner_id.to_string(),
            pid: proc.pid,
            why: GuardRefusal::NotStagedQemu,
        };
    }
    if !reap {
        return ReconcileClassification::RefuseAmbiguous {
            id: owner_id.to_string(),
            pid: proc.pid,
            why: GuardRefusal::ReapDisabled,
        };
    }
    ReconcileClassification::Adopt { pid: proc.pid }
}

/// Classify an unmatched VM for unclean-host-shutdown recording
/// (`registry.ts:859-882`): a `stopped(worker-crash)` derivation with no
/// recorded exit means the host died mid-run. Missing marker → `unknown`
/// (marker itself lost); a real boot marker → `host-shutdown`; the
/// `BOOT_NEVER` marker → nothing ever ran, no reason.
pub fn classify_unclean(state: &VmStatus, boot_marker: Option<&str>) -> Option<StopReason> {
    if state.state != VmState::Stopped || state.reason != Some(StopReason::WorkerCrash) {
        return None;
    }
    match boot_marker {
        None => Some(StopReason::Unknown),
        Some(m) if m != BOOT_NEVER => Some(StopReason::HostShutdown),
        Some(_) => None,
    }
}

/// Find the VM whose dir path appears in the process cmdline (the identity
/// matcher: argv is world-readable, so the nonce stays host-side in the
/// pidfile — the identity is the content-addressed dir path).
pub fn find_owner<'a>(
    proc: &QemuProcess,
    entries: &'a [RegistryEntry],
    vm_dir_prefix: impl Fn(&str) -> String,
) -> Option<&'a RegistryEntry> {
    entries
        .iter()
        .find(|e| proc.cmdline.contains(vm_dir_prefix(&e.id).as_str()))
}

// ---- doctor report types ----

/// A QEMU process matched to a VM and reaped (v1) — or adopted (v2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReapedQemu {
    pub id: String,
    pub pid: i64,
}

/// A QEMU matching no VM dir — reported, NEVER killed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForeignQemu {
    pub pid: i64,
    pub cmdline: String,
}

/// A last-exit reason written by this pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedReason {
    pub id: String,
    pub reason: StopReason,
}

/// A VM refused reconcile action, with the oracle's reason string.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skipped {
    pub id: String,
    pub why: GuardRefusal,
}

/// The TS `ReconcileReport`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReconcileReport {
    /// Orphaned QEMUs killed (v1 action; v2 flips to adopt).
    pub reaped: Vec<ReapedQemu>,
    /// QEMUs matching no VM dir — reported, NEVER killed.
    pub foreign: Vec<ForeignQemu>,
    /// last-exit reasons written by this pass.
    pub recorded: Vec<RecordedReason>,
    pub skipped: Vec<Skipped>,
}

/// A hygiene action taken by doctor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Cleaned {
    Socket { id: String },
    PidFile { id: String },
    TmpDir { root: TmpRoot, name: String },
}

/// One `qemu-img check` verdict with the TS 3-line-tail rendering applied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DoctorOverlay {
    pub id: String,
    pub clean: bool,
    pub output: String,
}

/// The TS `DoctorReport`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DoctorReport {
    pub reconcile: ReconcileReport,
    pub cleaned: Vec<Cleaned>,
    pub overlays: Vec<DoctorOverlay>,
    pub errors: Vec<String>,
}

// ---- dirty-overlay start gate (CLI-02, `registry.ts:398-409`) ----

/// Overlay verdict for [`unclean_start_block`]: `clean` plus the raw check
/// output (the gate appends it when non-empty).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OverlayVerdict {
    pub clean: bool,
    pub output: String,
}

/// Pure decision for the `vb start` dirty-overlay gate (design crash-cleanup
/// item 3; CLI-02): after an unclean host shutdown (derived reason
/// `host-shutdown` or `unknown`), start refuses until `vb doctor --repair`
/// has made the overlay pass `qemu-img check` again, or the user passes the
/// override flag. Any other reason (or none) never blocks; a clean overlay
/// never blocks either. Returns the refusal message, or `None` to allow.
pub fn unclean_start_block(reason: Option<StopReason>, overlay: &OverlayVerdict) -> Option<String> {
    let reason = reason?;
    if reason != StopReason::HostShutdown && reason != StopReason::Unknown {
        return None;
    }
    if overlay.clean {
        return None;
    }
    let detail = if overlay.output.is_empty() {
        String::new()
    } else {
        format!(": {}", overlay.output)
    };
    Some(format!(
        "last shutdown was unclean ({}) and the overlay fails 'qemu-img check'{detail} — run 'vb doctor --repair' or pass --allow-unclean to start anyway",
        reason.as_str()
    ))
}

// ---- rebuild meta decision ----

/// The meta update a `rebuild` commits LAST (oracle `registry.ts:735`,
/// `const next: VmMeta = { ...meta, generation, baseHash: targetBaseHash }`):
/// the current meta with a NEW boot generation (the cloud-init instance-id
/// reseed — `meta.rs` `generation`) and the adopted base hash. The file
/// choreography around this decision (current-base re-import with fallback,
/// `verifyBaseImage`, qemu-img overlay/workspace re-materialization, seed
/// regen, file-by-file atomic replace) stays with the CLI adapter, as
/// documented in the crate docs.
pub fn rebuild_meta(meta: &VmMeta, base_hash: &str, generation: &str) -> Result<VmMeta, RegistryError> {
    // The same hash-shape gate create applies (the adopted base comes from
    // the re-import, but a corrupt/foreign meta must not leak a non-hex hash
    // into the next meta).
    if !is_sha256_hex(base_hash) {
        return Err(RegistryError::Refused(format!(
            "cannot rebuild: base hash '{base_hash}' is not sha256 hex"
        )));
    }
    if generation.is_empty() {
        return Err(RegistryError::Refused(
            "cannot rebuild: empty generation".to_string(),
        ));
    }
    Ok(VmMeta {
        base_hash: base_hash.to_string(),
        generation: generation.to_string(),
        ..meta.clone()
    })
}

// ---- pure path/string helpers (no fs) ----------------------------------------

/// `path.isAbsolute` approximation for the create gate: POSIX leading `/`,
/// Windows UNC `\\`, or a drive root like `C:\` / `C:/`.
pub fn is_absolute_path(p: &str) -> bool {
    if p.starts_with('/') {
        return true;
    }
    let b = p.as_bytes();
    if b.len() >= 2 && b[0] == b'\\' && b[1] == b'\\' {
        return true;
    }
    b.len() >= 3
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && (b[2] == b'\\' || b[2] == b'/')
}

/// The TS `QEMU_ARG_RE` (`registry.ts:221`):
/// `/(^|[\\/])qemu-system-[a-z0-9_]+(\.exe)?$/` — the last path segment must
/// be exactly `qemu-system-<chars>[.exe]`.
pub fn is_qemu_arg(arg: &str) -> bool {
    let seg = arg.rsplit(['/', '\\']).next().unwrap_or("");
    let Some(rest) = seg.strip_prefix("qemu-system-") else {
        return false;
    };
    let core = rest.strip_suffix(".exe").unwrap_or(rest);
    !core.is_empty()
        && core
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// 64-char lowercase-hex check (the pure half of `verifyBaseImage`).
pub fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The doctor tmp-sweep pid parse (`registry.ts:949`): `/-(\d+)$/` — the
/// trailing dash group must be all digits.
pub fn trailing_pid(name: &str) -> Option<i64> {
    let (_, digits) = name.rsplit_once('-')?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// `text.trim().split("\n").slice(-3).join(" | ")` (TS `checkOverlay`).
fn tail_lines(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.trim().lines().collect();
    let start = lines.len().saturating_sub(n);
    lines[start..].join(" | ")
}

/// JS `String.prototype.slice(0, n)` over code points (UTF-16 units are
/// indistinguishable from code points for BMP text; surrogate pairs count as
/// one here — a documented approximation).
fn truncate_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use crate::store::{MemVm, MemoryStore, StoreError};
    use vb_model::domain::FailureKind;
    use vb_model::json::Value;

    fn base_store() -> MemoryStore {
        let mut store = MemoryStore::new();
        store.valid_bases.insert("a".repeat(64));
        store
    }

    fn meta_json(id: &str) -> String {
        format!(
            r#"{{"schemaVersion":1,"id":"{id}","name":"{id}","created":"2026-12-16T00:00:00Z","baseHash":"{}","guest":"x86_64","spec":null,"workspaceDir":"/ws","generation":"gen-x","workspaceMb":1024}}"#,
            "a".repeat(64)
        )
    }

    fn add_vm(store: &mut MemoryStore, id: &str) {
        store
            .vms
            .insert(id.to_string(), MemVm { meta: Some(meta_json(id)), ..MemVm::default() });
    }

    // ---- status / list ----

    #[test]
    fn status_fresh_vm_is_plain_stopped() {
        let mut store = base_store();
        add_vm(&mut store, "vm1");
        store
            .vms
            .get_mut("vm1")
            .unwrap()
            .boot_generation = Some("never\n".to_string());
        let reg = Registry::new(store);
        let entry = reg.status("vm1").unwrap();
        assert_eq!(entry.status.state, VmState::Stopped);
        assert_eq!(entry.status.reason, None);
        assert!(entry.meta.is_some());
        assert_eq!(entry.meta_error, None);
    }

    #[test]
    fn status_missing_meta_is_listed_with_error() {
        let store = base_store();
        let reg = Registry::new(store);
        // No VM at all: status still derives (TS lists with metaError).
        let entry = reg.status("ghost").unwrap();
        assert!(entry.meta.is_none());
        assert!(entry
            .meta_error
            .unwrap()
            .starts_with("meta.json unreadable:"));
        assert_eq!(entry.status.reason, Some(StopReason::WorkerCrash));
    }

    #[test]
    fn status_corrupt_meta_is_listed_with_error() {
        let mut store = base_store();
        store.vms.insert(
            "bad".to_string(),
            MemVm { meta: Some("{not json".to_string()), ..MemVm::default() },
        );
        let reg = Registry::new(store);
        let entry = reg.status("bad").unwrap();
        assert!(entry.meta.is_none());
        assert_eq!(
            entry.meta_error.unwrap(),
            "meta.json unreadable: invalid json"
        );
    }

    #[test]
    fn status_unsupported_schema_version_flagged() {
        let mut store = base_store();
        let text = meta_json("v2").replace("\"schemaVersion\":1", "\"schemaVersion\":2");
        store
            .vms
            .insert("v2".to_string(), MemVm { meta: Some(text), ..MemVm::default() });
        let reg = Registry::new(store);
        let entry = reg.status("v2").unwrap();
        // Deliberate divergence from the TS oracle: TS keeps the unchecked
        // `as VmMeta` cast and only sets metaError; this strict port rejects
        // the corrupt DTO (meta stays None) but preserves the error contract.
        assert!(entry.meta.is_none());
        assert_eq!(
            entry.meta_error.unwrap(),
            "meta.json schemaVersion 2 unsupported"
        );
    }

    #[test]
    fn status_live_worker_via_pidfile() {
        let mut store = base_store();
        add_vm(&mut store, "w1");
        store.vms.get_mut("w1").unwrap().pidfile_pid = Some(4242);
        store.live_pids.insert(4242);
        let reg = Registry::new(store);
        let entry = reg.status("w1").unwrap();
        assert_eq!(entry.status.state, VmState::Starting);
        assert_eq!(entry.worker_pid, Some(4242));
    }

    #[test]
    fn status_dead_pidfile_with_no_hint_is_worker_crash() {
        let mut store = base_store();
        add_vm(&mut store, "w2");
        store.vms.get_mut("w2").unwrap().pidfile_pid = Some(9999);
        let reg = Registry::new(store);
        let entry = reg.status("w2").unwrap();
        assert_eq!(entry.worker_pid, Some(9999));
        assert_eq!(entry.status.state, VmState::Stopped);
        assert_eq!(entry.status.reason, Some(StopReason::WorkerCrash));
    }

    #[test]
    fn status_socket_reachability_counts_as_worker_alive() {
        let mut store = base_store();
        add_vm(&mut store, "w3");
        store.live_sockets.insert("w3".to_string());
        let reg = Registry::new(store);
        assert_eq!(reg.status("w3").unwrap().status.state, VmState::Starting);
    }

    #[test]
    fn status_last_exit_hint_flavors() {
        let mut store = base_store();
        add_vm(&mut store, "s1");
        store.vms.get_mut("s1").unwrap().last_exit =
            Some(r#"{"kind":"stopped","reason":"user-stop","at":"x"}"#.to_string());
        store.vms.insert(
            "s2".to_string(),
            MemVm {
                meta: Some(meta_json("s2")),
                last_exit: Some(
                    r#"{"kind":"failed","failure":"qemu-exit","exitCode":7,"at":"x"}"#.to_string(),
                ),
                ..MemVm::default()
            },
        );
        let reg = Registry::new(store);
        let s1 = reg.status("s1").unwrap();
        assert_eq!(s1.status.state, VmState::Stopped);
        assert_eq!(s1.status.reason, Some(StopReason::UserStop));
        let s2 = reg.status("s2").unwrap();
        assert_eq!(s2.status.state, VmState::Failed);
        assert_eq!(s2.status.failure, Some(FailureKind::QemuExit));
        assert_eq!(s2.status.exit_code, Some(7.0));
    }

    #[test]
    fn list_sorts_and_drops_dot_names() {
        let mut store = base_store();
        add_vm(&mut store, "zeta");
        add_vm(&mut store, "alpha");
        add_vm(&mut store, ".tmp-zeta-123");
        let reg = Registry::new(store);
        let entries = reg.list().unwrap();
        let ids: Vec<&str> = entries.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, vec!["alpha", "zeta"]);
    }

    // ---- create ----

    #[test]
    fn create_valid_builds_meta() {
        let reg = Registry::new(base_store());
        let meta = reg
            .create(CreateInput {
                id: "new1",
                name: None,
                guest: GuestArch::X86_64,
                base_hash: &"a".repeat(64),
                workspace_dir: "/home/u/ws",
                spec: Value::Null,
                workspace_mb: None,
                generation: "gen-abc",
                created: "2026-12-16T00:00:00Z",
            })
            .unwrap();
        assert_eq!(meta.id, "new1");
        assert_eq!(meta.name, "new1");
        assert_eq!(meta.workspace_mb, 10240.0);
        assert_eq!(meta.generation, "gen-abc");
        assert_eq!(meta.schema_version, 1.0);
    }

    #[test]
    fn create_refusals_match_oracle_messages() {
        let reg = Registry::new(base_store());
        let hash_a = "a".repeat(64);
        let input = || CreateInput {
            id: "new1",
            name: None,
            guest: GuestArch::X86_64,
            base_hash: &hash_a,
            workspace_dir: "/ws",
            spec: Value::Null,
            workspace_mb: None,
            generation: "gen-abc",
            created: "2026-12-16T00:00:00Z",
        };
        // relative workspaceDir
        let mut bad = input();
        bad.workspace_dir = "ws";
        assert_eq!(
            reg.create(bad).unwrap_err().to_string(),
            "workspaceDir must be an absolute path, got 'ws'"
        );
        // non-hex base hash
        let mut bad = input();
        bad.base_hash = "xyz";
        assert!(reg.create(bad).unwrap_err().to_string().contains("is not sha256 hex"));
        // unknown base
        let mut bad = input();
        let hash_b = "b".repeat(64);
        bad.base_hash = &hash_b;
        assert!(reg
            .create(bad)
            .unwrap_err()
            .to_string()
            .starts_with("cannot create VM:"));
        // workspaceMb out of range
        let mut bad = input();
        bad.workspace_mb = Some(100);
        assert_eq!(
            reg.create(bad).unwrap_err().to_string(),
            "workspaceMb must be an integer in 512..1048576 MiB, got 100"
        );
        // invalid id
        let mut bad = input();
        bad.id = "../evil";
        assert!(matches!(reg.create(bad), Err(RegistryError::VmId(_))));
    }

    #[test]
    fn create_existing_vm_refused() {
        let mut store = base_store();
        add_vm(&mut store, "taken");
        let reg = Registry::new(store);
        let err = reg
            .create(CreateInput {
                id: "taken",
                name: None,
                guest: GuestArch::X86_64,
                base_hash: &"a".repeat(64),
                workspace_dir: "/ws",
                spec: Value::Null,
                workspace_mb: None,
                generation: "gen-abc",
                created: "2026-12-16T00:00:00Z",
            })
            .unwrap_err()
            .to_string();
        assert_eq!(err, "vm 'taken' already exists (/memstate/vms/taken)");
    }

    // ---- rebuild ----

    #[test]
    fn rebuild_meta_spreads_and_replaces_generation_and_base() {
        let meta = VmMeta {
            schema_version: 1.0,
            id: "r1".to_string(),
            name: "r1".to_string(),
            created: "2026-12-16T00:00:00Z".to_string(),
            base_hash: "a".repeat(64),
            guest: GuestArch::X86_64,
            spec: Value::Null,
            workspace_dir: "/ws".to_string(),
            generation: "gen-old".to_string(),
            workspace_mb: 2048.0,
        };
        let next =
            rebuild_meta(&meta, &"b".repeat(64), "gen-new").unwrap();
        // Everything else is carried over untouched (oracle spread).
        assert_eq!(next.id, "r1");
        assert_eq!(next.name, "r1");
        assert_eq!(next.created, "2026-12-16T00:00:00Z");
        assert_eq!(next.guest, GuestArch::X86_64);
        assert_eq!(next.workspace_dir, "/ws");
        assert_eq!(next.workspace_mb, 2048.0);
        assert_eq!(next.schema_version, 1.0);
        // The two replaced fields.
        assert_eq!(next.base_hash, "b".repeat(64));
        assert_eq!(next.generation, "gen-new");
    }

    #[test]
    fn rebuild_meta_rejects_bad_base_and_empty_generation() {
        let meta = VmMeta {
            schema_version: 1.0,
            id: "r2".to_string(),
            name: "r2".to_string(),
            created: "c".to_string(),
            base_hash: "a".repeat(64),
            guest: GuestArch::X86_64,
            spec: Value::Null,
            workspace_dir: "/ws".to_string(),
            generation: "gen-x".to_string(),
            workspace_mb: 1024.0,
        };
        assert!(rebuild_meta(&meta, "not-hex", "gen-y")
            .unwrap_err()
            .to_string()
            .contains("is not sha256 hex"));
        assert!(
            rebuild_meta(&meta, &"b".repeat(64), "")
                .unwrap_err()
                .to_string()
                .contains("empty generation")
        );
    }

    // ---- destroy ----

    #[test]
    fn destroy_terminal_vm_ok() {
        let mut store = base_store();
        add_vm(&mut store, "d1");
        store
            .vms
            .get_mut("d1")
            .unwrap()
            .boot_generation = Some("never\n".to_string());
        let reg = Registry::new(store);
        reg.destroy("d1", false).unwrap();
        assert_eq!(*reg.store().removed_vms.borrow(), vec!["d1".to_string()]);
        assert_eq!(*reg.store().removed_runtimes.borrow(), vec!["d1".to_string()]);
    }

    #[test]
    fn destroy_live_vm_refuses_without_force() {
        let mut store = base_store();
        add_vm(&mut store, "d2");
        store.live_sockets.insert("d2".to_string());
        let reg = Registry::new(store);
        let err = reg.destroy("d2", false).unwrap_err().to_string();
        assert_eq!(err, "vm 'd2' is starting; refusing to destroy (use force)");
    }

    #[test]
    fn destroy_live_vm_with_force_kills_worker_first() {
        let mut store = base_store();
        add_vm(&mut store, "d3");
        store.vms.get_mut("d3").unwrap().pidfile_pid = Some(555);
        store.live_pids.insert(555);
        let reg = Registry::new(store);
        reg.destroy("d3", true).unwrap();
        assert_eq!(
            *reg.store().killed_workers.borrow(),
            vec![("d3".to_string(), Some(555))]
        );
        assert!(!reg.store().removed_vms.borrow().is_empty());
    }

    #[test]
    fn destroy_force_does_not_delete_when_worker_survives_sigkill() {
        // H5 fail-closed gate (review W4-2): the store's `kill_worker` owns
        // TERM→wait→KILL and reports `Err` when the worker survives SIGKILL.
        // `destroy --force` must then NOT delete the VM dir (the adapter can
        // unlink the overlay under a live QEMU and strand the process).
        let mut store = base_store();
        add_vm(&mut store, "d4");
        store.vms.get_mut("d4").unwrap().pidfile_pid = Some(666);
        store.live_pids.insert(666);
        store.kill_worker_err = Some(StoreError::Io(
            "worker pid 666 survived SIGKILL".to_string(),
        ));
        let reg = Registry::new(store);
        let err = reg.destroy("d4", true).unwrap_err().to_string();
        assert!(err.contains("survived SIGKILL"), "err: {err}");
        assert!(
            reg.store().removed_vms.borrow().is_empty(),
            "the VM dir must survive a kill failure"
        );
        assert!(
            reg.store().removed_runtimes.borrow().is_empty(),
            "the runtime dir must survive a kill failure"
        );
    }

    // ---- reconcile ----

    fn staged_proc(pid: i64, vm_dir: &str, staged_dir: &str) -> QemuProcess {
        let arg = format!("{staged_dir}/qemu-system-x86_64");
        // `find_owner` matches `proc.cmdline.contains(vm_dir_prefix(id))` and
        // the prefix uses the platform's NATIVE separator (H-30 — a POSIX `/`
        // never appears in a canonical Windows path). The injected cmdline
        // must therefore join with the native separator too, or the owner
        // lookup fails on win32 (hosted run 52431899564) and every process
        // tallies as foreign.
        let sep = if cfg!(windows) { '\\' } else { '/' };
        QemuProcess {
            pid,
            uid: Some(1000),
            cmdline: format!("{arg} -drive file={vm_dir}{sep}overlay.qcow2"),
            args: vec![arg, "-drive".to_string(), format!("file={vm_dir}{sep}overlay.qcow2")],
        }
    }

    #[test]
    fn reconcile_orphan_reaped_and_reason_recorded() {
        let mut store = base_store();
        add_vm(&mut store, "orph1");
        store.vms.get_mut("orph1").unwrap().boot_generation =
            Some("gen-x:boot-1\n".to_string());
        store.staged_dir = Some("/res/qemu/linux".to_string());
        store.uid = Some(1000);
        store.qemu_procs = vec![staged_proc(777, "/memstate/vms/orph1", "/res/qemu/linux")];
        let reg = Registry::new(store);
        let report = reg.reconcile(true, "2026-12-16T00:00:00Z").unwrap();
        assert_eq!(report.reaped, vec![ReapedQemu { id: "orph1".into(), pid: 777 }]);
        assert_eq!(*reg.store().killed_qemu.borrow(), vec![777]);
        assert_eq!(
            report.recorded,
            vec![RecordedReason { id: "orph1".into(), reason: StopReason::Reaped }]
        );
        let writes = reg.store().last_exit_writes.borrow();
        assert_eq!(writes.len(), 1);
        assert!(writes[0].1.contains(r#""reason":"reaped""#));
        assert!(report.foreign.is_empty() && report.skipped.is_empty());
    }

    #[test]
    fn reconcile_existing_hint_not_overwritten() {
        let mut store = base_store();
        add_vm(&mut store, "orph2");
        store.vms.get_mut("orph2").unwrap().boot_generation =
            Some("gen-x:boot-1\n".to_string());
        store.vms.get_mut("orph2").unwrap().last_exit =
            Some(r#"{"kind":"stopped","reason":"user-stop","at":"x"}"#.to_string());
        store.staged_dir = Some("/res/qemu/linux".to_string());
        store.uid = Some(1000);
        store.qemu_procs = vec![staged_proc(778, "/memstate/vms/orph2", "/res/qemu/linux")];
        let reg = Registry::new(store);
        let report = reg.reconcile(true, "2026-12-16T00:00:00Z").unwrap();
        assert_eq!(report.reaped.len(), 1);
        assert!(report.recorded.is_empty());
        assert!(reg.store().last_exit_writes.borrow().is_empty());
    }

    #[test]
    fn reconcile_worker_live_skipped_never_killed() {
        let mut store = base_store();
        add_vm(&mut store, "live1");
        store.vms.get_mut("live1").unwrap().boot_generation =
            Some("gen-x:boot-1\n".to_string());
        store.live_sockets.insert("live1".to_string());
        store.staged_dir = Some("/res/qemu/linux".to_string());
        store.uid = Some(1000);
        store.qemu_procs = vec![staged_proc(779, "/memstate/vms/live1", "/res/qemu/linux")];
        let reg = Registry::new(store);
        let report = reg.reconcile(true, "2026-12-16T00:00:00Z").unwrap();
        assert_eq!(
            report.skipped,
            vec![Skipped { id: "live1".into(), why: GuardRefusal::WorkerLive }]
        );
        assert!(report.reaped.is_empty());
        assert!(reg.store().killed_qemu.borrow().is_empty());
    }

    #[test]
    fn reconcile_foreign_never_killed() {
        let mut store = base_store();
        add_vm(&mut store, "vm1");
        store.staged_dir = Some("/res/qemu/linux".to_string());
        store.qemu_procs = vec![QemuProcess {
            pid: 888,
            uid: Some(1000),
            cmdline: "/res/qemu/linux/qemu-system-x86_64 -drive file=/deleted/vm/overlay.qcow2"
                .to_string(),
            args: vec!["/res/qemu/linux/qemu-system-x86_64".to_string()],
        }];
        let reg = Registry::new(store);
        let report = reg.reconcile(true, "2026-12-16T00:00:00Z").unwrap();
        assert_eq!(report.foreign.len(), 1);
        assert_eq!(report.foreign[0].pid, 888);
        assert!(report.reaped.is_empty());
        assert!(reg.store().killed_qemu.borrow().is_empty());
    }

    #[test]
    fn reconcile_guard_ladder() {
        // no boot marker
        let mut store = base_store();
        add_vm(&mut store, "g1");
        store.staged_dir = Some("/res/qemu/linux".to_string());
        store.uid = Some(1000);
        store.qemu_procs = vec![staged_proc(1, "/memstate/vms/g1", "/res/qemu/linux")];
        let reg = Registry::new(store);
        let report = reg.reconcile(true, "t").unwrap();
        assert_eq!(report.skipped[0].why, GuardRefusal::NoBootMarker);

        // foreign uid
        let mut store = base_store();
        add_vm(&mut store, "g2");
        store.vms.get_mut("g2").unwrap().boot_generation = Some("gen\n".to_string());
        store.staged_dir = Some("/res/qemu/linux".to_string());
        store.uid = Some(1000);
        let mut proc = staged_proc(2, "/memstate/vms/g2", "/res/qemu/linux");
        proc.uid = Some(2000);
        store.qemu_procs = vec![proc];
        let reg = Registry::new(store);
        assert_eq!(
            reg.reconcile(true, "t").unwrap().skipped[0].why,
            GuardRefusal::ForeignUid
        );

        // not the staged binary
        let mut store = base_store();
        add_vm(&mut store, "g3");
        store.vms.get_mut("g3").unwrap().boot_generation = Some("gen\n".to_string());
        store.staged_dir = Some("/res/qemu/linux".to_string());
        store.uid = Some(1000);
        store.qemu_procs = vec![QemuProcess {
            pid: 3,
            uid: Some(1000),
            cmdline: format!(
                "/usr/bin/qemu-system-x86_64 -drive file=/memstate/vms/g3{sep}overlay.qcow2",
                sep = if cfg!(windows) { '\\' } else { '/' }
            ),
            args: vec!["/usr/bin/qemu-system-x86_64".to_string()],
        }];
        let reg = Registry::new(store);
        assert_eq!(
            reg.reconcile(true, "t").unwrap().skipped[0].why,
            GuardRefusal::NotStagedQemu
        );

        // reap disabled
        let mut store = base_store();
        add_vm(&mut store, "g4");
        store.vms.get_mut("g4").unwrap().boot_generation = Some("gen\n".to_string());
        store.staged_dir = Some("/res/qemu/linux".to_string());
        store.uid = Some(1000);
        store.qemu_procs = vec![staged_proc(4, "/memstate/vms/g4", "/res/qemu/linux")];
        let reg = Registry::new(store);
        let report = reg.reconcile(false, "t").unwrap();
        assert_eq!(report.skipped[0].why, GuardRefusal::ReapDisabled);
        assert!(report.reaped.is_empty());
    }

    #[test]
    fn reconcile_records_host_shutdown_and_unknown() {
        let mut store = base_store();
        // booted marker, dead worker, no hint → host-shutdown
        add_vm(&mut store, "hs1");
        store.vms.get_mut("hs1").unwrap().boot_generation = Some("gen-a:boot-9\n".to_string());
        // missing marker → unknown
        add_vm(&mut store, "uk1");
        // never-booted marker → no reason
        add_vm(&mut store, "fresh1");
        store
            .vms
            .get_mut("fresh1")
            .unwrap()
            .boot_generation = Some("never\n".to_string());
        // The registry owns a clone; the original keeps the simulated hints
        // below (MemoryStore's write_last_exit only records, it does not
        // mutate the fixture map).
        let reg = Registry::new(store.clone());
        let report = reg.reconcile(true, "2026-12-16T00:00:00Z").unwrap();
        let mut recorded = report.recorded.clone();
        recorded.sort_by(|a, b| a.id.cmp(&b.id));
        assert_eq!(
            recorded,
            vec![
                RecordedReason { id: "hs1".into(), reason: StopReason::HostShutdown },
                RecordedReason { id: "uk1".into(), reason: StopReason::Unknown },
            ]
        );
        // Idempotency: a second pass records nothing (reasons now exist).
        // Simulate the written hints:
        for (id, reason) in [("hs1", "host-shutdown"), ("uk1", "unknown")] {
            store.vms.get_mut(id).unwrap().last_exit = Some(format!(
                r#"{{"kind":"stopped","reason":"{reason}","at":"t"}}"#
            ));
        }
        let reg2 = Registry::new(store);
        let report2 = reg2.reconcile(true, "t").unwrap();
        assert!(report2.recorded.is_empty());
    }

    // ---- doctor ----

    #[test]
    fn doctor_cleans_stale_socket_and_pidfile() {
        let mut store = base_store();
        add_vm(&mut store, "doc1");
        store.vms.get_mut("doc1").unwrap().boot_generation = Some("never\n".to_string());
        store.vms.get_mut("doc1").unwrap().pidfile_pid = Some(999999);
        store.socket_files.insert("doc1".to_string());
        let reg = Registry::new(store);
        let report = reg.doctor(false, "t").unwrap();
        let cleaned = &report.cleaned;
        assert!(cleaned.contains(&Cleaned::Socket { id: "doc1".into() }));
        assert!(cleaned.contains(&Cleaned::PidFile { id: "doc1".into() }));
        // Live worker's socket is NOT cleaned.
        let mut store2 = base_store();
        add_vm(&mut store2, "doc2");
        store2.live_sockets.insert("doc2".to_string());
        let reg2 = Registry::new(store2);
        let report2 = reg2.doctor(false, "t").unwrap();
        assert!(!report2
            .cleaned
            .contains(&Cleaned::Socket { id: "doc2".into() }));
    }

    #[test]
    fn doctor_sweeps_dead_tmp_dirs_only() {
        let mut store = base_store();
        store.tmp.insert(
            TmpRoot::Vms,
            vec![
                ".tmp-zeta-999998".to_string(), // dead pid → sweep
                ".tmp-live-999997".to_string(), // live pid → keep
                "meta.json".to_string(),        // not tmp → keep
            ],
        );
        store.live_pids.insert(999997);
        let reg = Registry::new(store);
        let report = reg.doctor(false, "t").unwrap();
        assert!(report
            .cleaned
            .contains(&Cleaned::TmpDir { root: TmpRoot::Vms, name: ".tmp-zeta-999998".into() }));
        assert!(!report
            .cleaned
            .iter()
            .any(|c| matches!(c, Cleaned::TmpDir { name, .. } if name.contains("999997") || name == "meta.json")));
    }

    #[test]
    fn doctor_overlay_verdicts_rendered() {
        let mut store = base_store();
        add_vm(&mut store, "ov1");
        store.vms.get_mut("ov1").unwrap().boot_generation = Some("never\n".to_string());
        store.overlay_results.insert(
            "ov1".to_string(),
            Ok("No errors were found on the image.\nimage: overlay.qcow2\nfile format: qcow2\n".to_string()),
        );
        let reg = Registry::new(store);
        let report = reg.doctor(false, "t").unwrap();
        assert_eq!(report.overlays.len(), 1);
        assert!(report.overlays[0].clean);
        // 3-line tail joined with " | " (TS checkOverlay rendering).
        assert_eq!(
            report.overlays[0].output,
            "No errors were found on the image. | image: overlay.qcow2 | file format: qcow2"
        );
    }

    // ---- unclean start gate ----

    #[test]
    fn unclean_start_block_table() {
        let clean = OverlayVerdict { clean: true, output: String::new() };
        let dirty = OverlayVerdict {
            clean: false,
            output: "qemu-img: corrupt".to_string(),
        };
        // Other reasons never block.
        assert!(unclean_start_block(None, &dirty).is_none());
        assert!(unclean_start_block(Some(StopReason::UserStop), &dirty).is_none());
        // Unclean reasons block only on dirty overlays.
        assert!(unclean_start_block(Some(StopReason::HostShutdown), &clean).is_none());
        let msg = unclean_start_block(Some(StopReason::Unknown), &dirty).unwrap();
        assert_eq!(
            msg,
            "last shutdown was unclean (unknown) and the overlay fails 'qemu-img check': qemu-img: corrupt — run 'vb doctor --repair' or pass --allow-unclean to start anyway"
        );
        // Empty output omits the detail segment.
        let dirty_no_output = OverlayVerdict { clean: false, output: String::new() };
        let msg = unclean_start_block(Some(StopReason::HostShutdown), &dirty_no_output).unwrap();
        assert!(msg.contains("check' — run"));
    }

    // ---- pure helpers ----

    #[test]
    fn qemu_arg_matching() {
        assert!(is_qemu_arg("/opt/qemu-system-x86_64"));
        assert!(is_qemu_arg("qemu-system-x86_64"));
        assert!(is_qemu_arg("C:\\Program Files\\qemu-system-x86_64.exe"));
        assert!(is_qemu_arg("/x/y/qemu-system-aarch64"));
        assert!(!is_qemu_arg("/opt/notqemu-system-x86_64"));
        assert!(!is_qemu_arg("/opt/qemu-system-"));
        assert!(!is_qemu_arg("/opt/qemu-system-x86_64.exe.bak"));
        assert!(!is_qemu_arg("qemu-system-X86_64"));
    }

    #[test]
    fn absolute_path_and_hex_and_pid() {
        assert!(is_absolute_path("/ws"));
        assert!(is_absolute_path("C:\\ws"));
        assert!(is_absolute_path("\\\\server\\share"));
        assert!(!is_absolute_path("ws"));
        assert!(!is_absolute_path("./ws"));
        assert!(is_sha256_hex(&"0f".repeat(32)));
        assert!(!is_sha256_hex(&"0".repeat(63)));
        assert!(!is_sha256_hex(&"g".repeat(64)));
        assert_eq!(trailing_pid(".tmp-vm-123"), Some(123));
        assert_eq!(trailing_pid("abc.tmp-9"), Some(9));
        assert_eq!(trailing_pid(".tmp-vm-abc"), None);
        assert_eq!(trailing_pid("meta.json"), None);
    }

    #[test]
    fn classify_unclean_table() {
        let crash = VmStatus {
            state: VmState::Stopped,
            reason: Some(StopReason::WorkerCrash),
            ..VmStatus::default()
        };
        let stopped_hint = VmStatus {
            state: VmState::Stopped,
            reason: Some(StopReason::UserStop),
            ..VmStatus::default()
        };
        assert_eq!(classify_unclean(&crash, None), Some(StopReason::Unknown));
        assert_eq!(classify_unclean(&crash, Some("gen-a:boot-9")), Some(StopReason::HostShutdown));
        assert_eq!(classify_unclean(&crash, Some(BOOT_NEVER)), None);
        assert_eq!(classify_unclean(&stopped_hint, Some("gen")), None);
    }

    #[test]
    fn find_owner_matches_by_dir_prefix() {
        let entries = vec![RegistryEntry::default_status("a"), RegistryEntry::default_status("b")];
        let proc = QemuProcess {
            pid: 1,
            uid: None,
            cmdline: "qemu -drive /vms/b/overlay.qcow2".to_string(),
            args: vec![],
        };
        let owner = find_owner(&proc, &entries, |id| format!("/vms/{id}/"));
        assert_eq!(owner.map(|e| e.id.as_str()), Some("b"));
    }
}