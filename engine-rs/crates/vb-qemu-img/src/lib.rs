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
//!   variables reach the child. On Windows a bare clear would break the
//!   MSYS2/QEMU runtime, so a minimal system-env allowlist + a scoped
//!   staged-qemu-img `PATH` are preserved instead (C-12).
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

/// Minimal Windows system-env allowlist preserved across `.env_clear()`
/// (C-12). A bare `env_clear()` on Windows drops the variables the MSYS2/
/// QEMU runtime and Winsock rely on, breaking `qemu-img` launch. Mirrored in
/// `vb-qemu-proc` — keep both lists identical.
#[cfg(windows)]
const WINDOWS_ENV_ALLOWLIST: &[&str] = &[
    "SYSTEMROOT",
    "WINDIR",
    "COMSPEC",
    "TEMP",
    "TMP",
    "USERPROFILE",
    "LOCALAPPDATA",
];

/// Apply the Windows env policy after `.env_clear()` (C-12): copy the
/// allowlisted system variables through, and set a **scoped staged-qemu-img
/// `PATH`** — the staged binary's own directory, so its runtime DLLs resolve
/// without re-exposing the parent's full `PATH` (DLL-hijack surface). System
/// DLLs resolve via `%SYSTEMROOT%` regardless of `PATH`. No-op on non-Windows.
#[cfg(windows)]
fn apply_windows_env(cmd: &mut tokio::process::Command, binary: &Path) {
    for &key in WINDOWS_ENV_ALLOWLIST {
        if let Ok(value) = std::env::var(key) {
            cmd.env(key, value);
        }
    }
    if let Some(dir) = binary.parent() {
        if !dir.as_os_str().is_empty() {
            cmd.env("PATH", dir.as_os_str());
        }
    }
}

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
            // Env hygiene: no inherited proxy variables reach the child
            // (Windows additionally preserves the minimal system-env
            // allowlist below — C-12).
            .env_clear();
        #[cfg(windows)]
        {
            // C-12: preserve the minimal Windows system-env allowlist + a scoped
            // staged-qemu-img PATH so the MSYS2/QEMU runtime DLLs resolve.
            apply_windows_env(&mut cmd, &self.binary);
            // CREATE_NO_WINDOW: qemu-img.exe is console-subsystem; the
            // detached, console-less worker would otherwise flash a console
            // window per call during boot (std-only windowsHide twin).
            cmd.creation_flags(0x0800_0000);
        }
        cmd.stdin(std::process::Stdio::null())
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

// C-12 regression (Windows-only): the public `info`/`create`/`check` API runs
// fixed qemu-img argv, so the child env cannot be observed through it. These
// unit tests exercise `apply_windows_env` directly (private, hence in-crate)
// by spawning `cmd.exe /C set` and reading back its environment. The whole
// module is gated to `cfg(test, windows)`; on unix it compiles to nothing and
// `tests/env_hygiene.rs` proves the cleared-env behavior instead.
#[cfg(all(test, windows))]
mod windows_env_tests {
    use super::{apply_windows_env, WINDOWS_ENV_ALLOWLIST};
    use std::path::PathBuf;
    use std::process::Stdio;

    #[test]
    fn allowlist_has_required_system_keys() {
        for key in [
            "SYSTEMROOT",
            "WINDIR",
            "COMSPEC",
            "TEMP",
            "TMP",
            "USERPROFILE",
            "LOCALAPPDATA",
        ] {
            assert!(
                WINDOWS_ENV_ALLOWLIST.contains(&key),
                "allowlist missing {key}"
            );
        }
    }

    #[tokio::test]
    async fn apply_windows_env_preserves_systemroot_and_drops_proxy() {
        // Poison a proxy variable; env hygiene must keep it out of the child
        // even though the Windows allowlist is applied.
        std::env::set_var("HTTP_PROXY", "vb-qemu-img-win-marker");

        let systemroot = std::env::var("SYSTEMROOT").expect("SYSTEMROOT is set on Windows");
        let cmd_exe = PathBuf::from(systemroot)
            .join("System32")
            .join("cmd.exe");
        assert!(cmd_exe.exists(), "cmd.exe must exist under SYSTEMROOT");

        let dir = std::env::temp_dir().join(format!(
            "vb-qemu-img-win-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let dump = dir.join("env.dump");

        let mut cmd = tokio::process::Command::new(&cmd_exe);
        cmd.arg("/C").arg("set");
        // Mirror the production spawn contract (C-12): env_clear first, then
        // the allowlist — without the clear, the child inherits the FULL
        // runner env (mixed-case SystemRoot, the poison marker, everything),
        // breaking all three assertions below (hosted windows run
        // 52428427873 observed exactly that).
        cmd.env_clear();
        apply_windows_env(&mut cmd, &cmd_exe);
        cmd.stdout(Stdio::from(std::fs::File::create(&dump).expect("create dump")));
        let status = cmd.status().await.expect("run cmd.exe");
        assert!(status.success(), "cmd.exe must succeed");

        let dumped = std::fs::read_to_string(&dump).expect("read env dump");
        assert!(
            dumped.contains("SYSTEMROOT="),
            "SYSTEMROOT must survive env_clear (C-12):\n{dumped}"
        );
        assert!(
            dumped.contains("WINDIR="),
            "WINDIR must survive env_clear (C-12):\n{dumped}"
        );
        assert!(
            !dumped.contains("vb-qemu-img-win-marker"),
            "a proxy variable leaked into the child env:\n{dumped}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
