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
pub mod gates;
pub mod lock;
pub mod nonce;

pub use args::{parse_worker_argv, WorkerArgs};
pub use lock::{LockError, LockedWorker};
pub use nonce::new_nonce;
