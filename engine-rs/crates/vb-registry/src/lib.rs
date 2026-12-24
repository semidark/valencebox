// ValenceBox registry + derived-state library (M1, design items 22/23).
//
// Oracle: `sandbox/src/core/registry.ts` (directory-as-truth registry:
// list/status/create/destroy/reconcile/doctor, base-hash gate, dirty-overlay
// start gate) and `sandbox/src/core/state.ts` (derived state machine,
// last-exit codec). This crate is the PURE DECISION LAYER of the rewrite:
//
//   - state derivation (`derive_state`, `state_line`, worker/terminal state
//     membership) with the oracle's precedence table;
//   - `meta.json` wire DTO parsing (versioned, type-checked, unknown fields
//     tolerated — corpus C-STATE `meta-identity`) and the last-exit DTO
//     (re-used from `vb-model::dto::last_exit`, corpus C-STATE + CD-06);
//   - registry operations as decisions over an injected [`RegistryStore`]
//     trait: enumeration, create validation, destroy refusal, reconcile
//     classification (adopt / refuse-ambiguous / refuse-foreign / cleanup)
//     and doctor hygiene — plus `unclean_start_block` (CLI-02);
//   - a deterministic in-memory test store ([`MemoryStore`]).
//
// Hard constraints (mirroring vb-model/vb-egress):
//   - `#![no_std]` + alloc-only: no `std`, therefore no fs/env/net/process/
//     time. Non-determinism (timestamps, generations, pids, randomness) is
//     INJECTED by callers; this crate never generates it.
//   - `#![forbid(unsafe_code)]` (RS-07).
//   - Zero third-party dependencies; only `vb-model`.
//
// Known gaps (deliberately out of scope; see the crate report):
//   - No production [`RegistryStore`] adapter: real fs reads/writes (atomic
//     tmp+rename publish), `process.kill` liveness, socket probing,
//     `enumerateQemuProcesses` (/proc, ps, CIM), `qemu-img check`
//     invocation, and worker SIGTERM/SIGKILL grace sequences. The trait
//     defines the exact seam; adapters land with the worker/CLI crates.
//   - Create artifact building (qemu-img overlay/workspace, cloud-init seed,
//     atomic directory publish) stays with the adapter; `Registry::create`
//     owns validation + the `VmMeta` decision only.
//   - `rebuild`'s meta decision (`Registry::rebuild_meta`: generation bump
//     + adopted base hash) lives here; the file choreography (base
//     re-import, qemu-img overlay/workspace, seed regen, atomic replace)
//     stays with the CLI adapter over the same decisions.
//   - QEMU process discovery itself (the `QemuProcess` producer) is a gap:
//     reconcile classifies whatever the store reports.
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod meta;
pub mod registry;
pub mod state;
pub mod store;

pub use meta::{GuestArch, MetaError, VmMeta, META_SCHEMA_VERSION};
pub use registry::{
    unclean_start_block, rebuild_meta, Registry, RegistryEntry, RegistryError,
    ReconcileClassification, BOOT_NEVER, DEFAULT_WORKSPACE_MB,
};
pub use state::{
    derive_state, format_last_exit, is_terminal_state, is_worker_state, parse_last_exit,
    LastExit, StateInputs, VmStatus,
};
pub use store::{MemoryStore, QemuProcess, RegistryStore, StoreError, TmpRoot};