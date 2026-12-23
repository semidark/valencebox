//! Typed failure modes of the [`QemuImg`](crate::QemuImg) adapter.
//!
//! Every variant names the failing `action` (`"info"` / `"create"` / `"check"`)
//! so a caller collapsing several calls can still attribute the failure. No
//! variant carries secret material (RS-08); `Failed` carries the child's
//! stderr, which `qemu-img` fills with human-readable diagnostics only.

use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

/// Why a `qemu-img` call could not produce its typed result.
///
/// Note: a non-zero exit of `qemu-img check` is NOT an error here — check
/// maps exit codes onto [`CheckOutcome`](crate::CheckOutcome) instead (that is
/// the dirty-overlay gating contract). [`QemuImgError::Failed`] covers the
/// `info`/`create` calls, where any non-zero exit is a hard failure.
#[derive(Debug)]
pub enum QemuImgError {
    /// The spawn hit ENOENT: the staged binary is not where it was injected.
    /// Callers normally obtain the path from `vb_paths::Paths::qemuImgPath`,
    /// which fails closed before this adapter is ever constructed; reaching
    /// this variant means the path was removed between resolve and spawn (or
    /// a caller injected a bogus path). Never a `$PATH` fallback.
    MissingBinary {
        /// The injected binary path that could not be spawned.
        path: PathBuf,
        /// The underlying OS error.
        source: std::io::Error,
    },
    /// The spawn failed for another OS reason (permissions, E2BIG, …).
    Spawn {
        /// The call action (`"info"` / `"create"` / `"check"`).
        action: &'static str,
        /// The underlying OS error.
        source: std::io::Error,
    },
    /// The per-call timeout expired. The child was killed (tokio
    /// `kill_on_drop`) and reaped by the runtime; no result is produced.
    Timeout {
        /// The call action (`"info"` / `"create"` / `"check"`).
        action: &'static str,
        /// The timeout that expired.
        timeout: Duration,
    },
    /// The child ran but its stdout/stderr pipes could not be read.
    Io {
        /// The call action (`"info"` / `"create"` / `"check"`).
        action: &'static str,
        /// The underlying OS error.
        source: std::io::Error,
    },
    /// The child exited non-zero (`info`/`create` only; `check` maps its
    /// exit codes onto [`CheckOutcome`](crate::CheckOutcome) instead).
    Failed {
        /// The call action (`"info"` / `"create"` / `"check"`).
        action: &'static str,
        /// Exit code, or `None` when the child died from a signal.
        code: Option<i32>,
        /// The child's stderr (diagnostics; trimmed at render time).
        stderr: String,
    },
    /// The child succeeded but its stdout was not parseable, or a required
    /// field was missing / of the wrong type (fail-closed; mirrors the TS
    /// `JSON.parse` throw inside `imageInfo`).
    Malformed {
        /// The call action (`"info"` / `"create"` / `"check"`).
        action: &'static str,
        /// Human-readable detail (which field / why parsing failed).
        detail: String,
    },
}

impl fmt::Display for QemuImgError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingBinary { path, .. } => {
                write!(f, "qemu-img binary not found at {}", path.display())
            }
            Self::Spawn { action, source } => {
                write!(f, "failed to spawn qemu-img ({action}): {source}")
            }
            Self::Timeout { action, timeout } => write!(
                f,
                "qemu-img {action} timed out after {} ms; child killed",
                timeout.as_millis()
            ),
            Self::Io { action, source } => {
                write!(f, "qemu-img {action} I/O failure: {source}")
            }
            Self::Failed { action, code, stderr } => write!(
                f,
                "qemu-img {action} exited with {:?}: {}",
                code,
                stderr.trim()
            ),
            Self::Malformed { action, detail } => {
                write!(f, "qemu-img {action} produced malformed output: {detail}")
            }
        }
    }
}

impl std::error::Error for QemuImgError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::MissingBinary { source, .. }
            | Self::Spawn { source, .. }
            | Self::Io { source, .. } => Some(source),
            Self::Timeout { .. } | Self::Failed { .. } | Self::Malformed { .. } => None,
        }
    }
}