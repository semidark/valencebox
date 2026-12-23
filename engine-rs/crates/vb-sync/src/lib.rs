//! vb-sync — the ValenceBox workspace-sync coordination state model.
//!
//! A **pure decision layer** for the host↔guest `/workspace` ↔
//! `/host-workspace` unison synchronization (ARCHITECTURE.md §6: "Host
//! workspace is canonical, but guest edits are not durable there until sync
//! succeeds"). It owns no filesystem, no unison process, no davfs2, no
//! sockets and no timers — everything observable is either injected
//! ([`store::WorkspaceProbe`], [`outcome::UnisonReport`]) or passed in as
//! monotonic milliseconds (`now_ms: u64`).
//!
//! # What it models
//!
//! - [`policy::SyncPolicy`] — the never-synced depth exclusions the guest
//!   sync script hands unison (`node_modules`, `.git`, `.DS_Store`,
//!   `lost+found` — never synced at any depth) plus the sync-control names
//!   (`.valence-sync-marker`, `.nephelemeta`, `*.nephelemeta`);
//! - [`heartbeat::HeartbeatState`] — the 2 s opendir heartbeat cadence and
//!   its staleness, including the davfs2/unison `dirFastCheck`
//!   cache-coherence invariant the heartbeat exists to preserve (a host
//!   change is invisible to the guest until an opendir follows it, while
//!   unison's archive stat matches the cached stat);
//! - [`outcome::SyncOutcome`] — success / pending / unsynced / conflict /
//!   mount-lost, classified from an injected unison report;
//! - [`coordination`] — per-VM [`coordination::SyncState`],
//!   [`coordination::guest_edit_durability`], and the
//!   [`coordination::guest_workspace_rebuild_decision`] gate that REFUSES
//!   destructive cleanup while sync is uncertain: §6 states there is no
//!   host-side unsynced-file detector, so uncertain guest edits are treated
//!   as potentially unique data ("Retain recoverable guest disks;
//!   rebuild/removal is not harmless cleanup").
//!
//! The host directory is canonical **by design**; the guest qcow2 working
//! tree is a rebuildable cache. Durability is one-directional: a guest edit
//! becomes canonical only when a sync pass completes cleanly.
//!
//! # Oracles
//!
//! - `sandbox/src/core/workspace.ts` — `resolveWorkspaceDir` precedence
//!   (config wins, no env fallback) and `cleanupRuntimeDir` retention of
//!   workspace dirs;
//! - `sandbox/guest/usr/local/libexec/workspace-sync.sh` — the heartbeat,
//!   the unison invocation and its `-ignore` list, stale-mount detection;
//! - `docs/rewrite/ARCHITECTURE.md` §6 — canonicality, durability, and the
//!   data-preservation gate;
//! - `sandbox/test/shutdown.test.ts` — persistent vs legacy workspace
//!   retention across runtime cleanup.
//!
//! # Known gaps (deliberate)
//!
//! - No real unison/davfs2 interaction: reports and probes are injected;
//!   guest mount supervision (the script's retry/umount loop) is adapter
//!   scope.
//! - Glob matching is the single-`*` subset the oracle uses, not full
//!   unison globs.
//! - `resolve_workspace_dir` resolves only; directory creation is the
//!   adapter's job (the TS oracle `mkdirSync`s).

#![forbid(unsafe_code)]

pub mod coordination;
pub mod heartbeat;
pub mod outcome;
pub mod path;
pub mod policy;
pub mod store;

pub use coordination::{
    guest_edit_durability, guest_workspace_rebuild_decision, plan_runtime_cleanup,
    refresh_mount_state, resolve_workspace_dir, summarize, CleanupPlan, GuestEditDurability,
    MountState, RefusalReason, Remedy, RebuildDecision, ResolveWorkspaceError, RUNTIME_FILE_ALLOWLIST,
    SyncState, SyncSummary, UncertaintyReason,
};
pub use heartbeat::{
    dir_contents_clearly_unchanged, host_change_visibility, HeartbeatCadence, HeartbeatState,
    HostChangeVisibility, Staleness, ORACLE_HEARTBEAT_INTERVAL_MS,
};
pub use outcome::{SyncOutcome, UnisonReport, UnsyncedReason};
pub use path::{RelPath, RelPathError};
pub use policy::{Exclusion, ExclusionGroup, ExclusionRule, SyncPolicy};
pub use store::{
    probe_host_mount, DirEntry, DirStat, EntryKind, HostMountHealth, InMemoryWorkspace, ProbeError,
    WorkspaceProbe,
};