//! vb-qemu-img — adapter for the staged `qemu-img` binary.
//!
//! Ports the TS oracle's `Registry` subprocess surface
//! (`sandbox/src/core/registry.ts`): structured `info`, overlay create with
//! a backing file, and `check` for the dirty-overlay gate consumed by the
//! boot arbitration / `vb start` refusal (docs/rewrite/worker-entry-design.md
//! §2; the oracle's `uncleanStartBlock` contract).
//!
//! # Boundaries
//!
//! - **Injected binary, never `$PATH`.** [`QemuImg::new`] takes the path of
//!   the *staged* binary. Callers resolve it with
//!   `vb_paths::Paths::qemuImgPath` (staged-only, typed throw when the build
//!   is missing — ARCHITECTURE.md §7 "bundle, don't assume"); this crate
//!   never resolves binaries itself and never falls back to a system
//!   `qemu-img`.
//! - **Env hygiene.** Every spawn calls `.env_clear()`: no inherited proxy
//!   variables (or anything else) reach the child.
//! - **Deadlines (RS-04).** Every call is bounded by a per-call timeout
//!   (default 30 s, [`QemuImg::with_timeout`]); on expiry the child is
//!   killed (tokio `kill_on_drop`) and [`QemuImgError::Timeout`] is
//!   returned.
//! - **Typed errors.** Missing binary, spawn/IO failures, non-zero exits
//!   (`info`/`create`) and malformed JSON are
//!   [`QemuImgError`]; `check` instead maps exit codes onto
//!   [`CheckOutcome`] (the gating contract — see `check` module docs).
//!
//! # Dependencies
//!
//! tokio is pinned `=1.55.0` (docs/rewrite/spike-dependencies.md §3.1
//! ADOPT, §8.1 `tokio::process` ADOPT, §9 advisory pins) with the minimal
//! feature set `rt, process, io-util, time, macros`. JSON parsing reuses the
//! workspace's hand-rolled `vb_model::json` (spike §4 — no serde_json).
//!
//! # Example
//!
//! ```no_run
//! use std::path::Path;
//! use vb_qemu_img::QemuImg;
//!
//! # async fn example(binary: impl AsRef<std::path::Path>, overlay: &Path, backing: &Path) -> Result<(), vb_qemu_img::QemuImgError> {
//! // `binary` comes from vb_paths::Paths::qemuImgPath (staged only).
//! let qemu = QemuImg::new(binary);
//! qemu.create_overlay(overlay, backing).await?;
//! let info = qemu.info(overlay).await?;
//! // Arbitration reads actual_size and treats any failure as 0
//! // (worker-entry-design.md §2 item 6).
//! let _allocated = info.actual_size;
//! match qemu.check(overlay).await? {
//!     vb_qemu_img::CheckOutcome::Clean => {}
//!     not_clean => {
//!         // NET-R1: refuse start after an unclean shutdown; the report's
//!         // stdout/stderr feed the refusal message (oracle
//!         // `uncleanStartBlock`).
//!         let _ = not_clean;
//!     }
//! }
//! # Ok(())
//! # }
//! ```

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::Duration;

mod check;
mod error;
mod image;

pub use check::{CheckOutcome, CheckReport};
pub use error::QemuImgError;
pub use image::ImageInfo;

/// Adapter for one staged `qemu-img` binary.
///
/// Cheap to clone (two `PathBuf`/`Duration`-free fields); construct per call
/// site or share one instance — the struct holds no child state.
#[derive(Clone, Debug)]
pub struct QemuImg {
    binary: PathBuf,
    timeout: Duration,
}

impl QemuImg {
    /// Per-call timeout used by [`QemuImg::new`]: generous for the tiny
    /// `info`/`create` calls, and bounded for `check` (metadata scan of a
    /// large overlay is the slowest call). Override with
    /// [`QemuImg::with_timeout`].
    pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

    /// Build an adapter for an injected staged-binary path with the default
    /// [`DEFAULT_TIMEOUT`](Self::DEFAULT_TIMEOUT).
    ///
    /// The path is used as given: existence is NOT probed here (a missing
    /// binary surfaces as [`QemuImgError::MissingBinary`] at spawn). The
    /// canonical caller resolves it via `vb_paths::Paths::qemuImgPath`,
    /// which fails closed before construction.
    pub fn new(binary: impl AsRef<Path>) -> Self {
        Self::with_timeout(binary, Self::DEFAULT_TIMEOUT)
    }

    /// Build an adapter with an explicit per-call timeout.
    pub fn with_timeout(binary: impl AsRef<Path>, timeout: Duration) -> Self {
        Self {
            binary: binary.as_ref().to_path_buf(),
            timeout,
        }
    }

    /// The injected binary path (as given; never `$PATH`-resolved).
    pub fn binary(&self) -> &Path {
        &self.binary
    }

    /// The per-call timeout in effect.
    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// `qemu-img info --output=json --force-share <path>` — structured
    /// image info (oracle `Registry.imageInfo`).
    ///
    /// `--force-share` mirrors the oracle: metadata inspection must work
    /// while a live QEMU holds the image's write lock (asserting the
    /// overlay chain of a running VM).
    pub async fn info(&self, path: impl AsRef<Path>) -> Result<ImageInfo, QemuImgError> {
        let path = path.as_ref().as_os_str();
        let out = self
            .run(
                "info",
                &[
                    OsStr::new("info"),
                    OsStr::new("--output=json"),
                    OsStr::new("--force-share"),
                    path,
                ],
            )
            .await?;
        if !out.status.success() {
            return Err(QemuImgError::Failed {
                action: "info",
                code: out.status.code(),
                stderr: out.stderr,
            });
        }
        ImageInfo::parse("info", &out.stdout)
    }

    /// `qemu-img create -f qcow2 -F qcow2 -b <backing> <overlay>` — create
    /// a qcow2 overlay backed by `backing` (oracle: registry.ts create
    /// calls; the backing path is passed through exactly as given — the
    /// caller decides relative-vs-absolute, the oracle stores it relative
    /// to the VM dir).
    ///
    /// Fails (typed [`QemuImgError::Failed`]) when the backing file cannot
    /// be opened or the overlay path is unwritable. Note the pinned build
    /// silently REPLACES an existing overlay file; callers that must not
    /// clobber check existence first (the oracle creates into a tmp dir).
    pub async fn create_overlay(
        &self,
        overlay: impl AsRef<Path>,
        backing: impl AsRef<Path>,
    ) -> Result<(), QemuImgError> {
        let overlay = overlay.as_ref().as_os_str();
        let backing = backing.as_ref().as_os_str();
        let out = self
            .run(
                "create",
                &[
                    OsStr::new("create"),
                    OsStr::new("-f"),
                    OsStr::new("qcow2"),
                    OsStr::new("-F"),
                    OsStr::new("qcow2"),
                    OsStr::new("-b"),
                    backing,
                    overlay,
                ],
            )
            .await?;
        if !out.status.success() {
            return Err(QemuImgError::Failed {
                action: "create",
                code: out.status.code(),
                stderr: out.stderr,
            });
        }
        Ok(())
    }

    /// `qemu-img create -f qcow2 <path> <size_mb>M` — a fresh workspace disk
    /// (port of `Registry.createWorkspaceDisk`, `registry.ts:270-276`; the
    /// oracle passes the size with an explicit `M` suffix).
    pub async fn create_workspace(
        &self,
        path: impl AsRef<Path>,
        size_mb: u64,
    ) -> Result<(), QemuImgError> {
        let path = path.as_ref().as_os_str();
        let size = format!("{size_mb}M");
        let out = self
            .run(
                "create",
                &[
                    OsStr::new("create"),
                    OsStr::new("-f"),
                    OsStr::new("qcow2"),
                    path,
                    OsStr::new(&size),
                ],
            )
            .await?;
        if !out.status.success() {
            return Err(QemuImgError::Failed {
                action: "create",
                code: out.status.code(),
                stderr: out.stderr,
            });
        }
        Ok(())
    }

    /// `qemu-img check <path>` — the dirty-overlay gate decision
    /// (NET-R1). Exit codes map onto [`CheckOutcome`] (0 → `Clean`,
    /// 1 → `Unclean`, 2 → `Unfixable`, other → `Error`); only `Clean`
    /// passes the gate. Use [`QemuImg::check_report`] when the refusal
    /// message needs the child's output (oracle `uncleanStartBlock`
    /// quotes it).
    pub async fn check(&self, path: impl AsRef<Path>) -> Result<CheckOutcome, QemuImgError> {
        Ok(self.check_report(path).await?.outcome)
    }

    /// [`QemuImg::check`] plus the raw child stdout/stderr and exit code.
    pub async fn check_report(
        &self,
        path: impl AsRef<Path>,
    ) -> Result<CheckReport, QemuImgError> {
        let path = path.as_ref().as_os_str();
        let out = self.run("check", &[OsStr::new("check"), path]).await?;
        Ok(CheckReport {
            outcome: check::classify(out.status.code(), &out.stdout),
            exit_code: out.status.code(),
            stdout: out.stdout,
            stderr: out.stderr,
        })
    }

    /// Spawn the binary with cleared env + piped stdio under the per-call
    /// timeout; on expiry the future (and the `Child` inside it) is
    /// dropped, and `kill_on_drop(true)` guarantees the child is killed
    /// (tokio reaps it).
    async fn run(
        &self,
        action: &'static str,
        args: &[&OsStr],
    ) -> Result<RunOutput, QemuImgError> {
        let mut cmd = tokio::process::Command::new(&self.binary);
        cmd.args(args)
            // Env hygiene: no inherited proxy variables (or anything else)
            // reach the child.
            .env_clear()
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let child = match cmd.spawn() {
            Ok(child) => child,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(QemuImgError::MissingBinary {
                    path: self.binary.clone(),
                    source: e,
                });
            }
            Err(e) => return Err(QemuImgError::Spawn { action, source: e }),
        };
        let output = match tokio::time::timeout(self.timeout, child.wait_with_output()).await {
            Ok(Ok(output)) => output,
            Ok(Err(e)) => return Err(QemuImgError::Io { action, source: e }),
            Err(_elapsed) => {
                // The timeout future owned `child`; dropping it here fires
                // `kill_on_drop` (child killed, then reaped by tokio).
                return Err(QemuImgError::Timeout {
                    action,
                    timeout: self.timeout,
                });
            }
        };
        Ok(RunOutput {
            status: output.status,
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

struct RunOutput {
    status: std::process::ExitStatus,
    stdout: String,
    stderr: String,
}