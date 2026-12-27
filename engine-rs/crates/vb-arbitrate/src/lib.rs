//! # vb-arbitrate — ValenceBox host arbitration (design item 25)
//!
//! Byte-faithful Rust port of the TS oracle `sandbox/src/core/arbitration.ts`.
//! The hazards of running N VMs are host-global and the naive defaults are
//! hostile, so these checks run before create/start — in the starting worker
//! (under the per-VM lock, after `worker.sock` is bound, so there is no TOCTOU
//! between check and spawn) and in `vb create`/`vb start` before spawn:
//!
//! 1. **Workspace uniqueness** on CANONICAL paths (symlinks resolved;
//!    case-insensitive comparison on APFS/NTFS): equal and NESTED workspaces
//!    across VMs are rejected (exit 4).
//! 2. **Free-disk floor**: refuse below 10 GiB free + a per-VM growth reserve
//!    derived from the overlay's ACTUAL size (`qemu-img info`). Refusal carries
//!    exit code 3.
//! 3. **Memory overcommit** is ACCEPTED with a warning: `committed = Σ memMb −
//!    balloon floor` per VM, vs host RAM.
//! 4. **workspaceDir allowlist/confirmation gate**: a user-named dir outside the
//!    allowlist needs confirmation; the gate FAILS CLOSED when stdin is not a
//!    TTY unless `--yes`.
//!
//! ## Port map (TS `arbitration.ts` → Rust)
//!
//! ```text
//! FREE_DISK_FLOOR_BYTES            FREE_DISK_FLOOR_BYTES (this crate root)
//! ArbitrationError                 error::ArbitrationError (exit code via vb-cli ExitCode)
//! HostProbe / defaultHostProbe     probe::HostProbe / probe::SystemProbe (statvfs stand-in)
//! canonicalWorkspace               pathutil::canonical_workspace (+ Platform arg)
//! workspaceConflict                pathutil::workspace_conflict -> Option<ConflictKind>
//! defaultWorkspaceDir              pathutil::default_workspace_dir
//! checkWorkspaceUniqueness         checks::check_workspace_uniqueness
//! checkFreeDisk                    checks::check_free_disk
//! (Registry.imageInfo actual-size) checks::overlay_actual_bytes (async, vb-qemu-img)
//! checkMemoryCommitment            checks::check_memory_commitment
//! gateWorkspaceDir                 checks::gate_workspace_dir (sync confirm)
//! runArbitration                   checks::run_arbitration (sync; paths passed positionally)
//! ```
//!
//! ## Deviations from the TS (all deliberate, documented at each site)
//!
//! * **`statvfs` stand-in.** `std` has no `statvfs`/`statfs` and `unsafe` is
//!   forbidden, so [`probe::SystemProbe`] parses `df -kP` (free bytes) and
//!   `/proc/meminfo`/`sysctl` (RAM). It is POSIX-only and shells out; production
//!   injects a native [`probe::HostProbe`] through the same seam.
//! * **Platform is injected.** `canonical_workspace`/`gate_workspace_dir` take a
//!   [`vb_paths::Platform`] instead of reading `process.platform`.
//! * **Synchronous.** The TS is `async` only for `registry.list()` (async in TS,
//!   sync in `vb-registry`) and the `confirm` callback; both are sync here, so
//!   [`run_arbitration`] is sync. The only `async` item is
//!   [`checks::overlay_actual_bytes`] (awaits `vb-qemu-img`'s `info`).
//! * **`paths` positional.** `run_arbitration` takes `&Paths` as its first
//!   argument (the TS keeps it in the input struct; only `stateDir()`/platform
//!   are read).
//! * **Overcommit warning tail revised.** The TS tail "ballooning is cooperative
//!   and unenforced — expect swap/thrash" predates the Option B balloon
//!   controller, which now enforces host-side reclamation down to the floors by
//!   default; the Rust text says so and keeps the guest-cooperation caveat
//!   (`docs/designs/host-memory-overcommit-ballooning.md`, "the arbitration
//!   warning is revised once the controller lands").
//!
//! ## What the worker (`vb-workerd`) must inject when calling [`run_arbitration`]
//!
//! * `paths` — the VM's [`vb_paths::Paths`] (state dir + platform).
//! * `registry` — a `Registry<S>` over the real fs [`vb_registry::RegistryStore`]
//!   adapter (the crate ships only the in-memory `MemoryStore`).
//! * `vm_id`, `workspace_dir`, `mem_mb`, `balloon_floor_mb` — from the VM's
//!   `meta.json` `VmSpec` (authoritative; the `WORKSPACE_DIR` env fallback is
//!   gone).
//! * `overlay_actual_bytes` — computed by the worker via
//!   [`checks::overlay_actual_bytes`] (0 on failure) before the call.
//! * `skip_gate: true` — the confirmation gate ran at create/start (CLI); the
//!   worker re-checks uniqueness/disk/memory only.
//! * optionally a native `probe` (else the `df`/`/proc/meminfo` stand-in runs).
//!
//! The returned [`ArbitrationResult::warnings`] are non-fatal (log them); a
//! returned [`error::ArbitrationError`] is fatal and carries the `vb` exit code.

#![forbid(unsafe_code)]

pub mod checks;
pub mod error;
pub mod pathutil;
pub mod probe;

pub use checks::{
    check_free_disk, check_memory_commitment, check_workspace_uniqueness, default_allowlist,
    gate_workspace_dir, overlay_actual_bytes, run_arbitration, ArbitrationInput,
    ArbitrationResult, DiskCheckInput, GateInput, MemSpec,
};
pub use error::ArbitrationError;
pub use pathutil::{canonical_workspace, default_workspace_dir, workspace_conflict, ConflictKind};
pub use probe::{HostProbe, SystemProbe, DEFAULT_HOST_PROBE};

/// Refusal floor: free host disk must stay above this after the reserve (TS
/// `FREE_DISK_FLOOR_BYTES`, `arbitration.ts:31`): 10 GiB.
pub const FREE_DISK_FLOOR_BYTES: u64 = 10 * 1024 * 1024 * 1024;
