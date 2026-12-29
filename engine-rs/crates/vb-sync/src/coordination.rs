//! The coordination decision layer: per-VM sync state, guest-edit
//! durability, and the gate that refuses destructive cleanup while sync is
//! uncertain.
//!
//! Oracles:
//! - `sandbox/src/core/workspace.ts` — [`resolve_workspace_dir`] (config
//!   precedence, no `WORKSPACE_DIR` env fallback: "an inherited spawn
//!   environment must never silently point a VM at a different host dir —
//!   meta.json's VmSpec is authoritative") and [`plan_runtime_cleanup`]
//!   (the runtime-file allowlist; workspace dirs are never recursed into or
//!   removed — a nonempty runtime dir is *retained*, per
//!   `cleanupRuntimeDir`'s ENOTEMPTY branch and `shutdown.test.ts`'s
//!   "persistent and legacy workspaces retained").
//! - `docs/rewrite/ARCHITECTURE.md` §6 — "Host workspace is canonical, but
//!   guest edits are not durable there until sync succeeds. ... No existing
//!   host-side unsynced-file detector is available. Retain recoverable guest
//!   disks; rebuild/removal is not harmless cleanup."
//!
//! The design invariant, stated once: **the host directory is canonical by
//! design**; the guest qcow2 working tree is a rebuildable cache. What
//! varies is *guest-edit durability* — a guest edit only becomes canonical
//! when a sync pass completes cleanly ([`crate::outcome::SyncOutcome::Success`]).
//! So the layer answers two questions:
//!
//! 1. [`guest_edit_durability`] — is anything on the guest side at risk of
//!    being lost right now?
//! 2. [`guest_workspace_rebuild_decision`] — may a destructive action
//!    (rebuild of the guest working tree, removal of workspace dirs) proceed?
//!
//! Both are pure over [`SyncState`]; no fs, no probes at decision time. The
//! store seam ([`crate::store`]) feeds [`refresh_mount_state`] ahead of the
//! decision, never inside it.

use vb_model::domain::{VmId, VmIdError};

use crate::heartbeat::{HeartbeatState, Staleness};
use crate::outcome::SyncOutcome;
use crate::path::RelPath;
use crate::store::{probe_host_mount, HostMountHealth, WorkspaceProbe};

// ---------------------------------------------------------------------------
// resolveWorkspaceDir (workspace.ts)
// ---------------------------------------------------------------------------

/// Why [`resolve_workspace_dir`] failed. The VM id is validated with the
/// same charset rules the engine uses for VM ids (`spec.ts` `VM_ID_RE` via
/// `vb_model::VmId`), because the id becomes a path component here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResolveWorkspaceError {
    InvalidVmId(VmIdError),
}

impl core::fmt::Display for ResolveWorkspaceError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            ResolveWorkspaceError::InvalidVmId(err) => write!(f, "invalid vm id: {err}"),
        }
    }
}

impl std::error::Error for ResolveWorkspaceError {}

/// Resolve the host workspace dir (design item 25, mirroring
/// `resolveWorkspaceDir`):
///
/// - `configured` (meta.json's `VmSpec.workspaceDir`) wins when present and
///   **non-empty** — the TS oracle tests `if (cfg.workspaceDir)`, and an
///   empty string is falsy in JS, so it falls through to the default;
/// - otherwise `<default_root>/workspaces/<vm_id>` (a per-VM dir, not the
///   old shared `userData/workspace`);
/// - there is deliberately **no env fallback**: an inherited spawn
///   environment must never silently point a VM at a different host dir.
///
/// The TS oracle `mkdirSync(..., { recursive: true })`s the result; this
/// pure layer only resolves the path — creation is the adapter's job.
/// Empty segments of `default_root` are dropped, matching `path.join`
/// semantics.
pub fn resolve_workspace_dir(
    configured: Option<&str>,
    default_root: &str,
    vm_id: &str,
) -> Result<String, ResolveWorkspaceError> {
    let id = VmId::new(vm_id).map_err(ResolveWorkspaceError::InvalidVmId)?;
    if let Some(dir) = configured.filter(|dir| !dir.is_empty()) {
        return Ok(dir.to_string());
    }
    // `path.join(defaultRoot, "workspaces", vmId)`: drop empty segments
    // (so a trailing slash on the root does not duplicate), but keep an
    // absolute root absolute.
    let absolute = default_root.starts_with('/');
    let mut parts: Vec<&str> = default_root.split('/').filter(|segment| !segment.is_empty()).collect();
    parts.push("workspaces");
    parts.push(id.as_str());
    let joined = parts.join("/");
    Ok(if absolute { format!("/{joined}") } else { joined })
}

// ---------------------------------------------------------------------------
// cleanupRuntimeDir retention (workspace.ts + shutdown.test.ts)
// ---------------------------------------------------------------------------

/// The exact runtime-file allowlist `cleanupRuntimeDir` unlinks. Anything
/// else in a runtime dir is *retained*: the oracle never recurses, and a
/// leftover (legacy) `workspace/` dir makes `rmdir` fail with ENOTEMPTY,
/// which the oracle logs and keeps ("retained nonempty runtime directory").
pub const RUNTIME_FILE_ALLOWLIST: [&str; 6] = [
    "serial.sock",
    "qmp.sock",
    "pty.sock",
    "mux.sock",
    "share-config.json",
    "mitm-ca.pem",
];

/// The pure plan for one runtime-dir cleanup: which entries the adapter may
/// unlink (allowlist only, in allowlist order) and which it must retain
/// (everything else, in input order). Whether the dir itself can be removed
/// afterwards (`rmdir` succeeds only when empty) is the adapter's verdict;
/// a non-empty `retain` means it cannot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CleanupPlan {
    pub remove: Vec<String>,
    pub retain: Vec<String>,
}

impl CleanupPlan {
    /// True when nothing but allowlisted runtime files remain, i.e. the
    /// adapter's `rmdir` would succeed (the oracle's non-ENOTEMPTY path).
    pub fn fully_removable(&self) -> bool {
        self.retain.is_empty()
    }
}

pub fn plan_runtime_cleanup(entries: &[String]) -> CleanupPlan {
    let mut remove = Vec::new();
    let mut retain = Vec::new();
    for name in RUNTIME_FILE_ALLOWLIST {
        if entries.iter().any(|entry| entry == name) {
            remove.push((*name).to_string());
        }
    }
    for entry in entries {
        if !RUNTIME_FILE_ALLOWLIST.contains(&entry.as_str()) {
            retain.push(entry.clone());
        }
    }
    CleanupPlan { remove, retain }
}

// ---------------------------------------------------------------------------
// Sync state + guest-edit durability (ARCHITECTURE.md §6)
// ---------------------------------------------------------------------------

/// The state of the guest's `/host-workspace` mount, as observed by the
/// probe seam. Mirrors the oracle's `host_ws_ok()` verdicts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MountState {
    /// `mountpoint -q` and `ls` both pass.
    Healthy { verified_at_ms: u64 },
    /// Stale davfs2 FUSE endpoint: the mount point passes `mountpoint -q`
    /// but every I/O returns ENOTCONN.
    StaleMount { detected_at_ms: u64 },
    /// The mount point does not exist.
    Absent,
    /// Some other probe failure.
    Unusable,
    /// Never probed (fresh state).
    Unprobed,
}

impl MountState {
    pub fn from_health(health: HostMountHealth, now_ms: u64) -> Self {
        match health {
            HostMountHealth::Healthy => MountState::Healthy { verified_at_ms: now_ms },
            HostMountHealth::StaleMount => MountState::StaleMount { detected_at_ms: now_ms },
            HostMountHealth::Absent => MountState::Absent,
            HostMountHealth::Unusable => MountState::Unusable,
        }
    }

    /// True only for a healthy mount.
    pub fn is_live(self) -> bool {
        matches!(self, MountState::Healthy { .. })
    }
}

/// Probe the host share root and fold the verdict into a [`MountState`].
/// This is the only place the store seam touches coordination; decisions
/// themselves are pure over [`SyncState`].
pub fn refresh_mount_state(probe: &dyn WorkspaceProbe, root: &RelPath, now_ms: u64) -> MountState {
    MountState::from_health(probe_host_mount(probe, root), now_ms)
}

/// Per-VM workspace-sync coordination state. One instance per VM; the
/// worker (a future adapter) owns it and feeds it from probe results,
/// heartbeat ticks and injected unison reports.
#[derive(Clone, Debug)]
pub struct SyncState {
    /// The host share mount verdict.
    pub mount: MountState,
    /// The opendir heartbeat (2 s cadence; see [`crate::heartbeat`]).
    pub heartbeat: HeartbeatState,
    /// The last classified sync run, if any.
    pub last_outcome: Option<SyncOutcome>,
    /// A guest write to `/workspace` was observed since the last clean
    /// pass. The state machine must CLEAR this on
    /// [`SyncOutcome::Success`]; if both are set the state is inconsistent
    /// and durability degrades to uncertain (fail-closed).
    pub guest_dirty_since_sync: bool,
    /// The guest saw `.valence-sync-marker` on the share (the script's
    /// handshake gate before unison starts).
    pub sync_marker_seen: bool,
}

impl SyncState {
    /// A fresh state: nothing probed, no heartbeat, no run, no edits.
    pub fn new() -> Self {
        Self {
            mount: MountState::Unprobed,
            heartbeat: HeartbeatState::new(),
            last_outcome: None,
            guest_dirty_since_sync: false,
            sync_marker_seen: false,
        }
    }

    /// Record a guest write observation (dirty until the next clean pass).
    pub fn note_guest_write(&mut self) {
        self.guest_dirty_since_sync = true;
    }

    /// Record a completed clean pass: the dirty flag is cleared here — this
    /// is the moment guest edits become durable on the canonical host side.
    pub fn note_clean_pass(&mut self) {
        self.guest_dirty_since_sync = false;
        self.last_outcome = Some(SyncOutcome::Success { passes_completed: 1 });
    }
}

impl Default for SyncState {
    fn default() -> Self {
        Self::new()
    }
}

/// Is anything guest-side at risk of being lost right now?
///
/// - No guest writes since the last clean pass → nothing to lose: the host
///   tree is complete and the guest tree is a rebuildable cache.
/// - Guest writes + an in-flight/interrupted pass → [`InFlight`]: §6 says
///   "allow final sync" before any adoption/recovery step.
/// - Guest writes + anything else (failed pass, conflict, lost mount, no
///   run yet) → [`Uncertain`]: there is **no host-side unsynced-file
///   detector** (§6), so unsynced guest edits cannot be ruled out and the
///   guest tree must be treated as potentially unique data.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GuestEditDurability {
    /// No guest edits pending: destructive action loses nothing guest-side.
    Durable,
    /// A pass is in flight or was interrupted: wait for the final sync.
    InFlight,
    /// Guest edits may exist on the guest side only; cause in the detail.
    Uncertain { reason: UncertaintyReason },
}

/// Why durability is uncertain.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UncertaintyReason {
    /// The last run failed or never started.
    Unsynced,
    /// The last run ended in conflicts.
    Conflict,
    /// The host share mount died.
    MountLost,
    /// No run has been recorded yet.
    NeverSynced,
    /// Dirty flag set together with a recorded success — the state machine
    /// should have cleared the flag; treat as inconsistent (fail-closed).
    InconsistentState,
}

pub fn guest_edit_durability(state: &SyncState) -> GuestEditDurability {
    if !state.guest_dirty_since_sync {
        return GuestEditDurability::Durable;
    }
    match state.last_outcome {
        None => GuestEditDurability::Uncertain { reason: UncertaintyReason::NeverSynced },
        Some(SyncOutcome::Success { .. }) => {
            GuestEditDurability::Uncertain { reason: UncertaintyReason::InconsistentState }
        }
        Some(SyncOutcome::Pending { .. }) => GuestEditDurability::InFlight,
        Some(SyncOutcome::Unsynced { .. }) => {
            GuestEditDurability::Uncertain { reason: UncertaintyReason::Unsynced }
        }
        Some(SyncOutcome::Conflict { .. }) => {
            GuestEditDurability::Uncertain { reason: UncertaintyReason::Conflict }
        }
        Some(SyncOutcome::MountLost) => {
            GuestEditDurability::Uncertain { reason: UncertaintyReason::MountLost }
        }
    }
}

// ---------------------------------------------------------------------------
// The destructive-action gate (§6: rebuild/removal is not harmless cleanup)
// ---------------------------------------------------------------------------

/// Why a destructive action was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RefusalReason {
    /// Guest edits are mid-flight; let the final sync finish first.
    GuestEditsInFlight,
    /// Guest edits may be unsynced (failed or never-started run).
    GuestEditsUnsynced,
    /// The last run conflicted; diverged sides need resolution.
    GuestEditsConflict,
    /// The host share mount is lost/stale.
    GuestEditsMountLost,
    /// No sync run has ever been recorded for these guest edits.
    GuestEditsNeverSynced,
    /// Dirty flag and recorded success contradict each other.
    InconsistentSyncState,
}

/// The §6-mandated next step before a refused destructive action may be
/// retried.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Remedy {
    /// Let the in-flight pass complete, record its outcome, re-evaluate.
    WaitForFinalSync,
    /// "allow final sync, back up metadata/disks/workspace and protected CA
    /// material, and record uncertainty" (§6).
    AllowFinalSyncAndBackUp,
    /// Resolve the unison conflict and complete a clean pass first.
    ResolveConflictsFirst,
    /// Restore the `/host-workspace` mount (clear the stale ENOTCONN
    /// endpoint), verify with a fresh probe, then re-evaluate.
    RestoreHostMount,
    /// Inspect the inconsistent state before anything destructive.
    InvestigateBeforeDestruction,
}

impl Remedy {
    pub fn guidance(self) -> &'static str {
        match self {
            Remedy::WaitForFinalSync => {
                "let the in-flight pass finish and record its outcome, then re-evaluate"
            }
            Remedy::AllowFinalSyncAndBackUp => {
                "allow a final sync, back up metadata/disks/workspace and protected CA material, \
                 and record the uncertainty before any destructive action (ARCHITECTURE.md §6)"
            }
            Remedy::ResolveConflictsFirst => {
                "resolve the unison conflict and complete a clean pass before retrying"
            }
            Remedy::RestoreHostMount => {
                "restore the /host-workspace davfs mount (stale ENOTCONN endpoint) and verify \
                 it with a fresh probe"
            }
            Remedy::InvestigateBeforeDestruction => {
                "the sync state is inconsistent (guest writes recorded with a completed clean \
                 pass); inspect before any destructive action"
            }
        }
    }
}

/// The outcome of the destructive-action gate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RebuildDecision {
    /// The guest working tree is a rebuildable cache with no guest-side
    /// data at risk: rebuilding/removal may proceed.
    Allowed,
    /// Refused while sync is uncertain; the remedy is what §6 requires
    /// before a retry.
    Refused { reason: RefusalReason, remedy: Remedy },
}

impl RebuildDecision {
    pub fn is_allowed(self) -> bool {
        matches!(self, RebuildDecision::Allowed)
    }
}

/// The §6 gate for rebuilding/removing the guest working tree (or any
/// workspace dir): allowed only when guest-edit durability says nothing
/// guest-side is at risk. Uncertainty is never resolved by guessing — §6:
/// "No existing host-side unsynced-file detector is available. Retain
/// recoverable guest disks; rebuild/removal is not harmless cleanup."
pub fn guest_workspace_rebuild_decision(state: &SyncState) -> RebuildDecision {
    match guest_edit_durability(state) {
        GuestEditDurability::Durable => RebuildDecision::Allowed,
        GuestEditDurability::InFlight => RebuildDecision::Refused {
            reason: RefusalReason::GuestEditsInFlight,
            remedy: Remedy::WaitForFinalSync,
        },
        GuestEditDurability::Uncertain { reason } => {
            let (refusal, remedy) = match reason {
                UncertaintyReason::Unsynced => (
                    RefusalReason::GuestEditsUnsynced,
                    Remedy::AllowFinalSyncAndBackUp,
                ),
                UncertaintyReason::NeverSynced => (
                    RefusalReason::GuestEditsNeverSynced,
                    Remedy::AllowFinalSyncAndBackUp,
                ),
                UncertaintyReason::Conflict => (
                    RefusalReason::GuestEditsConflict,
                    Remedy::ResolveConflictsFirst,
                ),
                UncertaintyReason::MountLost => (
                    RefusalReason::GuestEditsMountLost,
                    Remedy::RestoreHostMount,
                ),
                UncertaintyReason::InconsistentState => (
                    RefusalReason::InconsistentSyncState,
                    Remedy::InvestigateBeforeDestruction,
                ),
            };
            RebuildDecision::Refused { reason: refusal, remedy }
        }
    }
}

// ---------------------------------------------------------------------------
// Summary (integration point for adapters/reports)
// ---------------------------------------------------------------------------

/// A point-in-time view of a VM's sync coordination, for logs/reports.
#[derive(Clone, Debug)]
pub struct SyncSummary {
    pub mount: MountState,
    pub heartbeat: Staleness,
    pub last_outcome: Option<SyncOutcome>,
    pub durability: GuestEditDurability,
    pub rebuild: RebuildDecision,
}

pub fn summarize(state: &SyncState, now_ms: u64) -> SyncSummary {
    SyncSummary {
        mount: state.mount,
        heartbeat: state.heartbeat.staleness(now_ms),
        last_outcome: state.last_outcome.clone(),
        durability: guest_edit_durability(state),
        rebuild: guest_workspace_rebuild_decision(state),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::outcome::{UnsyncedReason, UnisonReport};

    // -- resolve_workspace_dir (workspace.ts oracle) ------------------------

    #[test]
    fn configured_workspace_dir_wins() {
        let resolved = resolve_workspace_dir(Some("/srv/data"), "/state", "vm-1").unwrap();
        assert_eq!(resolved, "/srv/data");
        // Idempotent, like the oracle's repeated call in shutdown.test.ts.
        let again = resolve_workspace_dir(Some("/srv/data"), "/state", "vm-1").unwrap();
        assert_eq!(again, resolved);
    }

    #[test]
    fn empty_configured_string_is_falsy_like_javascript() {
        // TS: `if (cfg.workspaceDir)` — an empty string falls through.
        let resolved = resolve_workspace_dir(Some(""), "/state", "vm-1").unwrap();
        assert_eq!(resolved, "/state/workspaces/vm-1");
    }

    #[test]
    fn default_is_per_vm_dir_under_root() {
        let resolved = resolve_workspace_dir(None, "/state", "vm-1").unwrap();
        assert_eq!(resolved, "/state/workspaces/vm-1");
        // Empty root segments are dropped (path.join semantics).
        assert_eq!(
            resolve_workspace_dir(None, "", "vm-1").unwrap(),
            "workspaces/vm-1"
        );
        // Trailing slashes on the root do not duplicate.
        assert_eq!(
            resolve_workspace_dir(None, "/state/", "vm-1").unwrap(),
            "/state/workspaces/vm-1"
        );
    }

    #[test]
    fn vm_id_is_validated_as_a_path_component() {
        for bad in ["", ".", "..", "a/b", "A", "x".repeat(33).as_str()] {
            assert!(
                resolve_workspace_dir(None, "/state", bad).is_err(),
                "expected rejection: {bad:?}"
            );
        }
        assert!(resolve_workspace_dir(None, "/state", "first_vm.2").is_ok());
    }

    #[test]
    fn no_env_fallback_is_modeled_by_absence_of_a_channel() {
        // The oracle removed the WORKSPACE_DIR env fallback; this pure API
        // has no env parameter at all — the only channels are `configured`
        // and the per-VM default. (Documented, not testable at runtime.)
        assert!(resolve_workspace_dir(None, "/state", "vm-1").is_ok());
    }

    // -- runtime cleanup retention (cleanupRuntimeDir oracle) ---------------

    #[test]
    fn cleanup_removes_allowlisted_runtime_files_only() {
        let entries: Vec<String> = ["serial.sock", "qmp.sock", "share-config.json", "mitm-ca.pem"]
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        let plan = plan_runtime_cleanup(&entries);
        assert_eq!(
            plan.remove,
            ["serial.sock", "qmp.sock", "share-config.json", "mitm-ca.pem"]
        );
        assert!(plan.retain.is_empty());
        assert!(plan.fully_removable());
    }

    #[test]
    fn cleanup_retains_legacy_workspace_dir_like_shutdown_test() {
        // shutdown.test.ts: a legacy runtime dir with a workspace/ subdir —
        // mitm-ca.pem is removed, workspace/ (with its files) survives.
        let entries: Vec<String> = ["workspace", "mitm-ca.pem"]
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        let plan = plan_runtime_cleanup(&entries);
        assert_eq!(plan.remove, ["mitm-ca.pem"]);
        assert_eq!(plan.retain, ["workspace"]);
        assert!(!plan.fully_removable());
    }

    #[test]
    fn cleanup_retains_unknown_entries_never_deletes_them() {
        let entries: Vec<String> = ["qmp.sock", "user-data", "nested"].iter().map(|s| (*s).to_string()).collect();
        let plan = plan_runtime_cleanup(&entries);
        assert_eq!(plan.remove, ["qmp.sock"]);
        assert_eq!(plan.retain, ["user-data", "nested"]);
    }

    #[test]
    fn cleanup_of_empty_dir_is_fully_removable() {
        let plan = plan_runtime_cleanup(&[]);
        assert!(plan.remove.is_empty());
        assert!(plan.fully_removable());
    }

    // -- guest-edit durability ----------------------------------------------

    fn dirty_state(outcome: Option<SyncOutcome>) -> SyncState {
        let mut state = SyncState::new();
        state.last_outcome = outcome;
        state.note_guest_write();
        state
    }

    #[test]
    fn no_guest_writes_is_durable_regardless_of_mount_or_outcome() {
        for outcome in [
            None,
            Some(SyncOutcome::Success { passes_completed: 1 }),
            Some(SyncOutcome::Pending { passes_completed: 0 }),
            Some(SyncOutcome::Unsynced { reason: UnsyncedReason::NeverStarted }),
            Some(SyncOutcome::Conflict { path: None }),
            Some(SyncOutcome::MountLost),
        ] {
            let mut state = SyncState::new();
            state.last_outcome = outcome;
            assert_eq!(
                guest_edit_durability(&state),
                GuestEditDurability::Durable,
                "outcome {:?} with no guest writes must be durable",
                state.last_outcome
            );
            assert!(guest_workspace_rebuild_decision(&state).is_allowed());
        }
    }

    #[test]
    fn clean_pass_clears_dirty_flag() {
        let mut state = dirty_state(None);
        assert!(state.guest_dirty_since_sync);
        state.note_clean_pass();
        assert!(!state.guest_dirty_since_sync);
        assert_eq!(guest_edit_durability(&state), GuestEditDurability::Durable);
        assert_eq!(
            state.last_outcome,
            Some(SyncOutcome::Success { passes_completed: 1 })
        );
    }

    #[test]
    fn dirty_with_pending_is_in_flight() {
        let state = dirty_state(Some(SyncOutcome::Pending { passes_completed: 0 }));
        assert_eq!(guest_edit_durability(&state), GuestEditDurability::InFlight);
        let decision = guest_workspace_rebuild_decision(&state);
        assert_eq!(
            decision,
            RebuildDecision::Refused {
                reason: RefusalReason::GuestEditsInFlight,
                remedy: Remedy::WaitForFinalSync,
            }
        );
    }

    #[test]
    fn dirty_with_unsynced_conflict_mountlost_or_nothing_is_uncertain() {
        let cases = [
            (
                Some(SyncOutcome::Unsynced { reason: UnsyncedReason::PassFailed { exit_code: 1 } }),
                UncertaintyReason::Unsynced,
                RefusalReason::GuestEditsUnsynced,
                Remedy::AllowFinalSyncAndBackUp,
            ),
            (
                Some(SyncOutcome::Unsynced { reason: UnsyncedReason::NeverStarted }),
                UncertaintyReason::Unsynced,
                RefusalReason::GuestEditsUnsynced,
                Remedy::AllowFinalSyncAndBackUp,
            ),
            (
                Some(SyncOutcome::Conflict { path: Some("a.txt".into()) }),
                UncertaintyReason::Conflict,
                RefusalReason::GuestEditsConflict,
                Remedy::ResolveConflictsFirst,
            ),
            (
                Some(SyncOutcome::MountLost),
                UncertaintyReason::MountLost,
                RefusalReason::GuestEditsMountLost,
                Remedy::RestoreHostMount,
            ),
            (
                None,
                UncertaintyReason::NeverSynced,
                RefusalReason::GuestEditsNeverSynced,
                Remedy::AllowFinalSyncAndBackUp,
            ),
        ];
        for (outcome, reason, refusal, remedy) in cases {
            let state = dirty_state(outcome);
            assert_eq!(
                guest_edit_durability(&state),
                GuestEditDurability::Uncertain { reason },
                "outcome {:?}",
                state.last_outcome
            );
            assert_eq!(
                guest_workspace_rebuild_decision(&state),
                RebuildDecision::Refused { reason: refusal, remedy },
                "outcome {:?}",
                state.last_outcome
            );
        }
    }

    #[test]
    fn dirty_with_recorded_success_is_fail_closed_inconsistent() {
        // note_clean_pass clears the flag, so this combination means the
        // state machine was fed wrong; refuse rather than assume.
        let mut state = SyncState::new();
        state.last_outcome = Some(SyncOutcome::Success { passes_completed: 5 });
        state.guest_dirty_since_sync = true;
        assert_eq!(
            guest_edit_durability(&state),
            GuestEditDurability::Uncertain { reason: UncertaintyReason::InconsistentState }
        );
        assert_eq!(
            guest_workspace_rebuild_decision(&state),
            RebuildDecision::Refused {
                reason: RefusalReason::InconsistentSyncState,
                remedy: Remedy::InvestigateBeforeDestruction,
            }
        );
    }

    // -- the cleanup-refusal-when-unsynced matrix ---------------------------

    #[test]
    fn cleanup_refusal_matrix() {
        // Full cross product: 5 mount states × 6 last outcomes × dirty flag.
        let mounts = [
            MountState::Healthy { verified_at_ms: 10 },
            MountState::StaleMount { detected_at_ms: 10 },
            MountState::Absent,
            MountState::Unusable,
            MountState::Unprobed,
        ];
        let outcomes = [
            None,
            Some(SyncOutcome::Success { passes_completed: 1 }),
            Some(SyncOutcome::Pending { passes_completed: 0 }),
            Some(SyncOutcome::Unsynced { reason: UnsyncedReason::NeverStarted }),
            Some(SyncOutcome::Conflict { path: None }),
            Some(SyncOutcome::MountLost),
        ];
        let mut allowed = 0usize;
        let mut refused = 0usize;
        for mount in mounts {
            for outcome in &outcomes {
                for dirty in [false, true] {
                    let mut state = SyncState::new();
                    state.mount = mount;
                    state.last_outcome = outcome.clone();
                    state.guest_dirty_since_sync = dirty;
                    let decision = guest_workspace_rebuild_decision(&state);
                    // No guest writes: always allowed — the host tree is
                    // canonical and nothing guest-side is at risk.
                    // Guest writes with any outcome: refused, because no
                    // host-side unsynced detector exists (§6). A recorded
                    // Success while dirty is refused too (inconsistent).
                    if dirty {
                        assert!(
                            !decision.is_allowed(),
                            "mount {mount:?} outcome {outcome:?} dirty=true must refuse"
                        );
                        refused += 1;
                    } else {
                        assert!(
                            decision.is_allowed(),
                            "mount {mount:?} outcome {outcome:?} dirty=false must allow"
                        );
                        allowed += 1;
                    }
                }
            }
        }
        // 5 mounts × 6 outcomes = 30 cells allowed (dirty=false) and 30
        // refused (dirty=true).
        assert_eq!(allowed, 30);
        assert_eq!(refused, 30);
    }

    #[test]
    fn dirty_mount_lost_refuses_even_with_healthy_probe_afterwards() {
        // Mount healed (Healthy) but the last recorded outcome is MountLost
        // and the guest is dirty: still refused — the outcome is what the
        // gate reads; the adapter must run a new pass to record Success.
        let mut state = dirty_state(Some(SyncOutcome::MountLost));
        state.mount = MountState::Healthy { verified_at_ms: 99 };
        assert!(!guest_workspace_rebuild_decision(&state).is_allowed());
        // A clean pass recorded afterwards un-blocks it.
        state.note_clean_pass();
        assert!(guest_workspace_rebuild_decision(&state).is_allowed());
    }

    // -- store seam integration ----------------------------------------------

    #[test]
    fn refresh_mount_state_folds_probe_verdicts() {
        use crate::store::InMemoryWorkspace;
        let root = RelPath::root();
        let mut ws = InMemoryWorkspace::new();
        assert_eq!(
            refresh_mount_state(&ws, &root, 5),
            MountState::Healthy { verified_at_ms: 5 }
        );
        ws.set_mount_lost(true);
        assert_eq!(
            refresh_mount_state(&ws, &root, 6),
            MountState::StaleMount { detected_at_ms: 6 }
        );
        let empty = InMemoryWorkspace::default();
        assert_eq!(refresh_mount_state(&empty, &root, 7), MountState::Absent);
    }

    // -- summary ---------------------------------------------------------------

    #[test]
    fn summarize_gathers_every_view() {
        let mut state = dirty_state(Some(SyncOutcome::Pending { passes_completed: 2 }));
        state.mount = MountState::Healthy { verified_at_ms: 1 };
        state.heartbeat.record_opendir(100);
        state.sync_marker_seen = true;
        let summary = summarize(&state, 10_000);
        assert_eq!(summary.mount, MountState::Healthy { verified_at_ms: 1 });
        assert!(matches!(summary.heartbeat, Staleness::Stale { .. }));
        assert_eq!(summary.last_outcome, Some(SyncOutcome::Pending { passes_completed: 2 }));
        assert_eq!(summary.durability, GuestEditDurability::InFlight);
        assert!(!summary.rebuild.is_allowed());
    }

    #[test]
    fn unison_report_feeds_the_state_machine() {
        // End-to-end shape: a report classifies, a clean pass clears dirty.
        let mut state = SyncState::new();
        state.note_guest_write();
        let failed = UnisonReport {
            exit_code: 1,
            conflicts: Vec::new(),
            io_error: false,
            pass_completed: true,
            passes_completed: 0,
        };
        state.last_outcome = Some(SyncOutcome::classify_unison(&failed));
        assert!(!guest_workspace_rebuild_decision(&state).is_allowed());
        let clean = UnisonReport {
            exit_code: 0,
            conflicts: Vec::new(),
            io_error: false,
            pass_completed: true,
            passes_completed: 1,
        };
        assert_eq!(
            SyncOutcome::classify_unison(&clean),
            SyncOutcome::Success { passes_completed: 1 }
        );
        state.note_clean_pass();
        assert!(guest_workspace_rebuild_decision(&state).is_allowed());
    }
}