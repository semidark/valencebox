//! The [`QemuChild`] handle: spawn, exit watching, force-stop.

use std::fmt;
use std::process::ExitStatus;
use std::time::Duration;

use tokio::process::{Child, Command};

use crate::spec::{SpawnError, SpawnSpec};
#[cfg(unix)]
use crate::signal::{kill_group, SIGKILL, SIGTERM};

/// Minimal Windows system-env allowlist preserved across `.env_clear()`
/// (C-12). On Windows a bare `env_clear()` drops the variables Winsock
/// (`WSAStartup`, needed by the loopback-TCP chardevs) and the MSYS2/QEMU
/// runtime rely on; clearing them breaks QEMU launch. Mirrored in
/// `vb-qemu-img` — keep both lists identical.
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
/// allowlisted system variables through, and set a **scoped staged-QEMU
/// `PATH`** — the staged binary's own directory, so its runtime DLLs resolve
/// without re-exposing the parent's full `PATH` (DLL-hijack surface).
/// System DLLs resolve via `%SYSTEMROOT%` regardless of `PATH`. No-op on
/// non-Windows (this item is `#[cfg(windows)]`).
#[cfg(windows)]
fn apply_windows_env(cmd: &mut Command, binary: &std::path::Path) {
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

/// How a QEMU child process ended — the Rust shape of the oracle's exit
/// event `{code, signal}` (`sandbox/src/core/qemu.ts`: `exit` carries
/// `code` and `signal`, exactly one of which is set for a normally
/// terminated child).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExitInfo {
    /// Exit code, or `None` when the child died from a signal (unix) or
    /// the status was unavailable at the OS level.
    pub code: Option<i32>,
    /// Terminating signal number (unix only; `None` elsewhere or when the
    /// child exited normally).
    pub signal: Option<i32>,
}

impl ExitInfo {
    /// Defensive placeholder: the child's `wait()` failed at the OS level
    /// (e.g. an ECHILD race). Both fields `None` — callers must treat this
    /// as "terminated, status unknown" (the oracle's exit event likewise
    /// tolerates missing fields).
    pub(crate) const UNKNOWN: ExitInfo = ExitInfo {
        code: None,
        signal: None,
    };

    pub(crate) fn from_status(status: &ExitStatus) -> Self {
        Self {
            code: status.code(),
            signal: signal_of(status),
        }
    }
}

/// Signal extraction is unix-only in std (`ExitStatusExt::signal`); win32
/// has no signal notion for child termination (TerminateProcess carries
/// an exit code).
#[cfg(unix)]
fn signal_of(status: &ExitStatus) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt;
    status.signal()
}

#[cfg(not(unix))]
fn signal_of(_status: &ExitStatus) -> Option<i32> {
    None
}

impl fmt::Display for ExitInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (self.code, self.signal) {
            (Some(code), _) => write!(f, "exit code {code}"),
            (None, Some(signal)) => write!(f, "signal {signal}"),
            (None, None) => write!(f, "unknown termination"),
        }
    }
}

/// Handle to one spawned QEMU child process.
///
/// # Single-owner handle
///
/// Every method takes `&mut self`. There is deliberately no
/// `tokio::sync`-based sharing (no channels, no reaper task): the `sync`
/// feature is not in the allowed dependency set (tokio 1.55.0 gates
/// `pub mod sync` behind `feature = "sync"`, `src/macros/cfg.rs:481`), and
/// the worker orchestration crate owns one handle per VM and coordinates
/// stop/watch from a single task.
///
/// # Drop semantics
///
/// The child is spawned with `kill_on_drop(true)`: dropping this handle
/// without [`force_stop`](Self::force_stop) kills the child (SIGKILL on
/// unix; tokio reaps it). That is a safety net, not the stop path — the
/// orchestration should run the graceful ladder (`force_stop`) and watch
/// the exit (`exited`) before dropping.
///
/// # Runtime context
///
/// [`spawn`](Self::spawn) must run inside a tokio runtime context: on
/// Linux with the `rt` feature, tokio's process reaper is a pidfd-based
/// `PollEvented` that needs the io driver.
#[derive(Debug)]
pub struct QemuChild {
    /// The live child. Kept as `Option` so a future "detach the child
    /// handle" API can take it without changing the struct; current code
    /// only ever *borrows* it (`as_mut`) — taking would fire
    /// `kill_on_drop` if a wait future were dropped mid-await.
    child: Option<Child>,
    /// Cached terminal disposition; makes `exited`/`force_stop`
    /// idempotent and keeps `running()` honest after collection.
    info: Option<ExitInfo>,
    /// The child's pid, captured at spawn (`Child::id()` returns `None`
    /// once the child has been reaped, and the group-kill FFI needs the
    /// pid for the lifetime of the handle).
    pid: u32,
    /// Grace between the group SIGTERM and the SIGKILL escalation.
    kill_grace: Duration,
}

impl QemuChild {
    /// Spawn the staged QEMU binary described by `spec`.
    ///
    /// The environment is cleared (`.env_clear()`). On unix, `HOME` is passed
    /// through when the parent has it — the documented env policy: QEMU is
    /// self-contained via argv (images, firmware, serial are explicit paths),
    /// `HOME` is conventional and harmless, and proxy variables (HTTP_PROXY/…)
    /// can never leak (proven by `tests/env_isolation.rs`). On Windows a bare
    /// clear would break Winsock and MSYS2/QEMU DLL resolution, so a minimal
    /// system-env allowlist + a scoped staged-QEMU `PATH` are preserved
    /// instead (C-12; see [`apply_windows_env`]).
    ///
    /// On unix the child is placed in its own process group
    /// (`process_group(0)`, pgid == child pid) so
    /// [`force_stop`](Self::force_stop) can signal the whole group.
    ///
    /// # Errors
    ///
    /// [`SpawnError::MissingBinary`] on ENOENT (the injected path is not a
    /// binary), [`SpawnError::Spawn`] for any other OS failure. Must be
    /// called inside a tokio runtime context (see struct docs).
    pub fn spawn(spec: SpawnSpec) -> Result<Self, SpawnError> {
        let mut cmd = Command::new(&spec.binary);
        cmd.args(&spec.argv);
        // Env hygiene: cleared env + the platform-specific passthrough.
        cmd.env_clear();
        #[cfg(unix)]
        {
            // HOME is conventional and harmless; proxy variables can never
            // leak (proven by tests/env_isolation.rs).
            if let Ok(home) = std::env::var("HOME") {
                cmd.env("HOME", home);
            }
        }
        #[cfg(windows)]
        {
            // C-12: preserve the minimal Windows system-env allowlist so
            // Winsock + MSYS2/QEMU DLL resolution keep working.
            apply_windows_env(&mut cmd, &spec.binary);
            // The worker is spawned DETACHED_PROCESS (no console): a
            // console-subsystem QEMU would otherwise flash a console window
            // per VM (std-only twin of the oracle's `windowsHide: true`).
            // tokio::process::Command carries `creation_flags` inherently
            // on Windows — no std CommandExt import needed.
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        cmd.stdin(spec.stdin);
        cmd.stdout(spec.stdout);
        cmd.stderr(spec.stderr);
        // Safety net: dropping this handle kills the child.
        cmd.kill_on_drop(true);
        #[cfg(unix)]
        {
            // Own process group (pgid == child pid) so force-stop can
            // signal the whole group via kill(2).
            cmd.process_group(0);
        }
        let child = match cmd.spawn() {
            Ok(child) => child,
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
                return Err(SpawnError::MissingBinary {
                    path: spec.binary,
                    source,
                });
            }
            Err(source) => return Err(SpawnError::Spawn { source }),
        };
        let pid = match child.id() {
            Some(pid) => pid,
            // Unreachable in practice: a freshly spawned child always has
            // a pid (`id()` only returns None after reaping). Fail closed
            // instead of panicking in library code.
            None => {
                return Err(SpawnError::Spawn {
                    source: std::io::Error::other("spawned child reported no pid"),
                });
            }
        };
        Ok(Self {
            child: Some(child),
            info: None,
            pid,
            kill_grace: spec.kill_grace,
        })
    }

    /// The child's OS pid (captured at spawn; stable for the handle's
    /// lifetime even after the child is reaped).
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Whether the child is still running — non-blocking.
    ///
    /// Uses `Child::try_wait` (fuses into the cached status once the child
    /// has exited, so a later [`exited`](Self::exited) still reports the
    /// exit correctly — no ECHILD). Returns `false` once the child has
    /// exited even if nobody has collected the status yet.
    pub fn running(&mut self) -> bool {
        if self.info.is_some() {
            return false;
        }
        match self.child.as_mut() {
            Some(child) => matches!(child.try_wait(), Ok(None)),
            None => false,
        }
    }

    /// Wait for the child to exit and return its terminal disposition.
    ///
    /// Idempotent: the first call waits (and caches); later calls return
    /// the cached [`ExitInfo`]. A `wait()` I/O failure yields
    /// `ExitInfo::UNKNOWN` (`{None, None}`) — the child is gone either
    /// way, mirroring the oracle's tolerance for missing exit fields.
    pub async fn exited(&mut self) -> ExitInfo {
        if let Some(info) = self.info {
            return info;
        }
        let child = match self.child.as_mut() {
            Some(child) => child,
            None => return ExitInfo::UNKNOWN,
        };
        let info = match child.wait().await {
            Ok(status) => ExitInfo::from_status(&status),
            Err(_) => ExitInfo::UNKNOWN,
        };
        self.info = Some(info);
        info
    }

    /// Force-stop the child: **SIGTERM to the process group** → wait up
    /// to `kill_grace` → **SIGKILL to the group** → reap.
    ///
    /// Unix mirrors the oracle's `stopProcess`/`forceStop` escalation
    /// (`sandbox/src/core/qemu.ts`: SIGTERM → wait → SIGKILL), but
    /// signals the *process group* (the child was spawned with
    /// `process_group(0)`), so helper processes QEMU started die with it.
    /// Signal errors (e.g. ESRCH — the group already exited) are ignored:
    /// the final `wait()` is the source of truth. `kill_grace ==
    /// Duration::ZERO` escalates to SIGKILL immediately.
    ///
    /// Windows: [`Child::start_kill`] (TerminateProcess) + wait, matching
    /// the oracle's Node `proc.kill()` on win32. Job objects (deterministic
    /// whole-tree kill) are a documented gap — see README.md.
    ///
    /// Idempotent: repeated calls return the cached [`ExitInfo`] without
    /// re-signalling.
    pub async fn force_stop(&mut self) -> ExitInfo {
        if let Some(info) = self.info {
            return info;
        }
        let child = match self.child.as_mut() {
            Some(child) => child,
            None => return ExitInfo::UNKNOWN,
        };
        #[cfg(unix)]
        {
            // Group SIGTERM; errors ignored (the group may already be
            // gone — wait() decides the outcome).
            let _ = kill_group(self.pid, SIGTERM);
        }
        #[cfg(not(unix))]
        {
            // win32 has no SIGTERM; TerminateProcess is immediate.
            let _ = child.start_kill();
        }
        let waited = match tokio::time::timeout(self.kill_grace, child.wait()).await {
            Ok(result) => result,
            Err(_elapsed) => {
                // Grace expired without exit: escalate.
                #[cfg(unix)]
                {
                    let _ = kill_group(self.pid, SIGKILL);
                }
                child.wait().await
            }
        };
        let info = match waited {
            Ok(status) => ExitInfo::from_status(&status),
            Err(_) => ExitInfo::UNKNOWN,
        };
        self.info = Some(info);
        info
    }
}