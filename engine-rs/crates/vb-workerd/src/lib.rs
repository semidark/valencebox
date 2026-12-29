//! vb-workerd — the native per-VM detached worker (`worker-main.ts`
//! equivalent). Blueprint: `docs/rewrite/worker-entry-design.md`; the `§n`
//! references in module docs are that document's sections.
//!
//! The worker is one process per VM, spawned detached by the client. This
//! crate is pure assembly: policy lives in the pure crates, I/O in the
//! adapter crates. Modules mirror the oracle's numbered steps:
//!
//! - [`args`] — §0 argv contract (`parseWorkerArgv`).
//! - [`nonce`] — §2 identity nonce material (host-side only, never in argv).
//! - [`lock`] — §1 per-VM lock: pidfile guard, bind-first, stale reaping,
//!   early-socket queueing. Decisions delegate to `vb_worker::ownership`.

pub mod args;
pub mod assembly;
pub mod balloon;
pub mod child;
pub mod conditions;
pub mod gates;
pub mod lifecycle;
pub mod lock;
#[cfg(windows)]
pub mod lock_win32;
pub mod nonce;
pub mod rpc;

/// win32 `CREATE_NO_WINDOW` (process creation flag). The worker is spawned
/// `DETACHED_PROCESS` (`vb-bin/src/spawn.rs`), i.e. it owns no console — so
/// every console-subsystem child it spawns allocates a NEW visible console
/// window unless this flag is set (the balloon's 15 s PowerShell CIM probe
/// flashed a terminal window on every poll). Harmless for GUI-subsystem
/// children; the std-only twin of the oracle's `windowsHide: true`.
#[cfg(windows)]
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub use args::{parse_worker_argv, WorkerArgs};
pub use assembly::{
    BalloonPlan, BootFailure, ChildLauncher, LaunchFacts, Milestones, VmAssembly, WorkerPlan,
};
pub use child::{ChildExit, ChildHandle, ProcChild, QemuProcess};
pub use conditions::{ConditionSink, VmCondition};
pub use lifecycle::{race_start_with_stop, StartRace, StopSignal};
pub use lock::{LockError, LockedWorker};
pub use nonce::new_nonce;
pub use rpc::{EgressSummary, WorkerCmd, WorkerCore, WorkerPhase};
