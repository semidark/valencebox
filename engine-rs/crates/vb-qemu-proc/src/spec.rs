//! Spawn specification and typed spawn failures for [`QemuChild`](crate::QemuChild).

use std::fmt;
use std::io;
use std::path::PathBuf;
use std::time::Duration;

/// Default grace period between the group SIGTERM and the SIGKILL
/// escalation in [`QemuChild::force_stop`](crate::QemuChild::force_stop).
/// Mirrors the oracle's `stop(timeoutMs = 10_000)` grace (the TS
/// `QemuProcess.stop` budget before it force-stops the child).
pub const DEFAULT_KILL_GRACE: Duration = Duration::from_secs(10);

/// Everything [`QemuChild::spawn`](crate::QemuChild::spawn) needs.
///
/// Plain data bag: build it with [`SpawnSpec::new`] (null stdio, default
/// grace) and adjust fields, or construct the struct directly.
#[derive(Debug)]
pub struct SpawnSpec {
    /// The staged QEMU binary. Used exactly as given — existence is NOT
    /// probed here; a missing binary surfaces as
    /// [`SpawnError::MissingBinary`] at spawn. Callers resolve it via
    /// `vb_paths::Paths::qemuBinaryPath` (staged-only, fails closed).
    pub binary: PathBuf,
    /// Arguments passed to the binary, **excluding argv[0]** (mirrors the
    /// oracle's `spawn(spawnBin, spawnArgs)` and the `vb_qemu` builder
    /// output, which carries no program name).
    pub argv: Vec<String>,
    /// Child stdin target (default: null).
    pub stdin: std::process::Stdio,
    /// Child stdout target (default: null).
    pub stdout: std::process::Stdio,
    /// Child stderr target (default: null).
    pub stderr: std::process::Stdio,
    /// Grace between the group SIGTERM and the SIGKILL escalation.
    /// `Duration::ZERO` escalates immediately (no grace).
    pub kill_grace: Duration,
}

impl SpawnSpec {
    /// Spec with null stdio and [`DEFAULT_KILL_GRACE`].
    pub fn new(binary: impl Into<PathBuf>, argv: Vec<String>) -> Self {
        Self {
            binary: binary.into(),
            argv,
            stdin: std::process::Stdio::null(),
            stdout: std::process::Stdio::null(),
            stderr: std::process::Stdio::null(),
            kill_grace: DEFAULT_KILL_GRACE,
        }
    }
}

/// Why a QEMU child could not be spawned.
///
/// Mirrors the `vb-qemu-img` error style: the ENOENT case is split out so
/// callers can tell "the staged binary is not where it was injected" from
/// any other OS failure. No variant carries secret material (RS-08).
#[derive(Debug)]
pub enum SpawnError {
    /// The spawn hit ENOENT: the staged binary is not where it was
    /// injected. Callers normally obtain the path from
    /// `vb_paths::Paths::qemuBinaryPath`, which fails closed before this
    /// adapter is ever constructed; reaching this variant means the path
    /// was removed between resolve and spawn (or a caller injected a bogus
    /// path). Never a `$PATH` fallback.
    MissingBinary {
        /// The injected binary path that could not be spawned.
        path: PathBuf,
        /// The underlying OS error.
        source: io::Error,
    },
    /// The spawn failed for another OS reason (permissions, E2BIG, …).
    Spawn {
        /// The underlying OS error.
        source: io::Error,
    },
}

impl fmt::Display for SpawnError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingBinary { path, .. } => {
                write!(f, "qemu binary not found at {}", path.display())
            }
            Self::Spawn { source } => write!(f, "failed to spawn qemu child: {source}"),
        }
    }
}

impl std::error::Error for SpawnError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::MissingBinary { source, .. } | Self::Spawn { source } => Some(source),
        }
    }
}