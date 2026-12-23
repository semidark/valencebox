//! vb-qemu-proc — adapter for the staged QEMU binary as a child process.
//!
//! Rust port of the TS oracle's QEMU child lifecycle
//! (`sandbox/src/core/qemu.ts` `QemuProcess` + worker stop semantics;
//! `docs/rewrite/worker-entry-design.md` §3 "QEMU child" row: spawn,
//! kill-group on stop, exit-watch → stopped/failed).
//!
//! # Boundaries
//!
//! - **Injected binary, never `$PATH`.** [`QemuChild::spawn`] takes the
//!   path of the *staged* binary. Callers resolve it with
//!   `vb_paths::Paths::qemuBinaryPath` (staged-only, typed throw when the
//!   build is missing — ARCHITECTURE.md §7 "bundle, don't assume"); this
//!   crate never resolves binaries itself and never falls back to a system
//!   QEMU.
//! - **Env hygiene.** Every spawn calls `.env_clear()`; `HOME` is passed
//!   through when set (documented choice in [`QemuChild::spawn`]). No
//!   proxy variable can leak (proven by `tests/env_isolation.rs`). The
//!   oracle's darwin `DYLD_LIBRARY_PATH` injection is NOT expressible
//!   through this fixed policy — documented gap (README.md).
//! - **Process-group force-stop (unix).** The child is spawned with
//!   `process_group(0)` (pgid == child pid); [`QemuChild::force_stop`]
//!   signals the whole group: SIGTERM → `kill_grace` → SIGKILL → reap
//!   (oracle escalation parity). win32: `start_kill` (TerminateProcess),
//!   matching the oracle's Node `proc.kill()`; job objects are a
//!   documented gap.
//! - **Single-owner handle.** Every method takes `&mut self`; no
//!   `tokio::sync` (the `sync` feature is not in the allowed dependency
//!   set). The worker orchestration crate owns one handle per VM and
//!   coordinates stop/watch.
//! - **Drop is a safety net.** `kill_on_drop(true)`: dropping the handle
//!   kills the child. The stop path is `force_stop()` + `exited()`.
//! - **Runtime context.** `spawn()` must run inside a tokio runtime
//!   (Linux `rt` uses a pidfd reaper + PollEvented).
//! - **RS-07 deviation.** The workspace forbids `unsafe_code`, but group
//!   signalling needs raw `kill(2)` FFI (libc/nix not allowed). This
//!   standalone manifest re-declares the lint as `warn` and confines the
//!   single unsafe item to `src/signal.rs` (`#[allow(unsafe_code)]`,
//!   documented). Everything else is safe.
//!
//! # Dependencies
//!
//! tokio pinned `=1.55.0` (docs/rewrite/spike-dependencies.md §3.1 ADOPT,
//! §8.1 `tokio::process` ADOPT, §9 advisory pins), `default-features =
//! false`, features `rt, process, io-util, time, macros`. Argv construction
//! stays in [`vb_qemu`] (the builder); this crate only spawns and
//! supervises.
//!
//! # Example
//!
//! ```no_run
//! use std::path::PathBuf;
//! use vb_qemu_proc::{ExitInfo, QemuChild, SpawnSpec};
//!
//! # async fn example(binary: PathBuf, argv: Vec<String>) -> Result<(), vb_qemu_proc::SpawnError> {
//! // `binary` comes from vb_paths::Paths::qemuBinaryPath (staged only);
//! // `argv` is `vb_qemu::ProcessEnv::build` output (argv[0] excluded).
//! let spec = SpawnSpec::new(binary, argv);
//! let mut child = QemuChild::spawn(spec)?;
//! // ... orchestration drives QMP powerdown / guest shutdown here ...
//! let info: ExitInfo = child.force_stop().await;
//! println!("qemu terminated: {info}");
//! # Ok(())
//! # }
//! ```

mod child;
mod signal;
mod spec;

pub use child::{ExitInfo, QemuChild};
pub use spec::{SpawnError, SpawnSpec, DEFAULT_KILL_GRACE};