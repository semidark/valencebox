//! # vb-paths — ValenceBox host-location decision layer
//!
//! Pure port of `sandbox/src/core/paths.ts` (`Paths`, `PathsOptions`,
//! `defaultStateRoot`, `defaultRuntimeRoot`, staged-binary resolvers) plus the
//! design "Host Layout" table. Contracts and fixtures: the TS oracle above,
//! the explicit-root construction pattern of `sandbox/test/qmp.test.ts` /
//! `sandbox/test/ui-smoke.js` / the `vb` CLI (`--resources-root` /
//! `--images-root`, `makePathsFromArgv`), and ARCHITECTURE.md §7
//! ("bundle, don't assume").
//!
//! Two hard boundaries keep this a pure decision layer:
//!
//! 1. **Explicit roots.** `resource_root`/`images_root` are required
//!    constructor arguments. They are never inferred from `$PATH`,
//!    `__dirname` or `process.resourcesPath` here; the caller (CLI flag,
//!    Electron `resourcesPath`, dev-layout default) supplies them
//!    ([`Paths::new`] fails closed on empties, mirroring the TS constructor).
//! 2. **No fs/env access.** Platform state/runtime defaults are derived from
//!    the injected [`EnvContext`] facts (home dir, tmp dir, uid, XDG/
//!    LOCALAPPDATA values — the TS function reads these from `process`/`os`),
//!    and "does this file exist" is the injected [`Exists`] trait (TS
//!    `fs.existsSync` call sites). The real fs adapter and the
//!    `process.resourcesPath`/layout-marker question belong to the CLI/worker
//!    I/O layer (see gaps in [`crate`] docs / `README.md`).
//!
//! Staged-resource resolvers fail CLOSED: a missing staged QEMU binary,
//! `qemu-img` or `pc-bios` is the typed [`PathsError`] with the exact TS
//! message shape (build instructions, never a system-QEMU `$PATH` fallback).
//!
//! ## Ported api (`README.md` for the full table)
//!
//! ```text
//! TS paths.ts                          Rust
//! PathsOptions{resourceRoot,imagesRoot} PathsOptions{resource_root,images_root}
//! stateRoot/runtimeRoot (optional)      PathsOptions{state_root,runtime_root: Option}
//! defaultStateRoot()                    layout::default_state_root(&EnvContext)
//! defaultRuntimeRoot()                  layout::default_runtime_root(&EnvContext,&dyn Exists)
//! stateDir/basesDir/vmsDir/vmDir        state_dir/bases_dir/vms_dir/vm_dir
//! vmRuntimeDir/configDir/imagesDir      vm_runtime_dir/config_dir/images_dir
//! qemuPlatformDir                       qemu_platform_dir
//! qemuBinaryExists/qemuBinaryPath       qemu_binary_exists/qemu_binary_path (Result)
//! qemuImgPath                           qemu_img_path (Result)
//! firmwareDir                           firmware_dir (Result)
//! rootQcow2Path/…/initrdPath            root_qcow2_path/…/initrd_path
//! socketType()                          socket_type()
//! qemuBuildManifest                     (I/O layer — MANIFEST.json parse)
//! ```
//!
//! ## Layout vectors tested
//!
//! state: Linux `$XDG_DATA_HOME|~/.local/share` + `/valencebox`; macOS
//! `~/.local/share/valencebox`; win `%LOCALAPPDATA%\valencebox`.
//! runtime: Linux `$XDG_RUNTIME_DIR` → `/run/user/<uid>` (injected existence)
//! → `$TMPDIR/valencebox-<uid>`; macOS `/tmp/valencebox-<uid>` else
//! `$TMPDIR/valencebox` (sun_path budget, spike F-M1); win
//! `%LOCALAPPDATA%\valencebox\run`. All three are covered by layout vectors
//! with injected facts (no real fs/env).

#![forbid(unsafe_code)]

pub mod error;
pub mod layout;
pub mod paths;
pub mod platform;

pub use error::PathsError;
pub use layout::{default_runtime_root, default_state_root};
pub use paths::{GuestArch, Paths, PathsOptions};
pub use platform::{EnvContext, Exists, Platform, SocketType};

/// In-memory existence probe shared by the unit tests (see the caller-side
/// real-fs gap in `README.md`).
#[cfg(test)]
pub(crate) mod testutil;
