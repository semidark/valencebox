//! Injected host facts and platform enums — the only place platform shape
//! (staged-resource directory names, control-socket transport, uid semantics)
//! is decided.

use std::path::{Path, PathBuf};

/// Host OS. Mirrors `process.platform` for the `qemu/<platform>/` staged
/// resource directory (TS `paths.ts` `qemuPlatformDir`) and for
/// `defaultStateRoot`/`defaultRuntimeRoot` switching.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Linux,
    Macos,
    Windows,
}

/// Control-socket transport for the platform (`Paths::socket_type`, design
/// "Host Layout" table): AF_UNIX on Linux/macOS; Windows still uses loopback
/// TCP with token auth until the P2 AF_UNIX verification gate passes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SocketType {
    Unix,
    Tcp,
}

impl Platform {
    /// The directory name under `resources/qemu/<name>/` (TS uses
    /// `process.platform`: `"linux"`, `"darwin"`, `"win32"`).
    pub fn qemu_dir_name(self) -> &'static str {
        match self {
            Platform::Linux => "linux",
            Platform::Macos => "darwin",
            Platform::Windows => "win32",
        }
    }

    pub fn socket_type(self) -> SocketType {
        match self {
            Platform::Windows => SocketType::Tcp,
            Platform::Linux | Platform::Macos => SocketType::Unix,
        }
    }
}

/// Injected "does this path exist" fact (TS `fs.existsSync` call sites).
///
/// The caller owns the real adapter (`std::fs::Path::exists`); receiving the
/// probe this way keeps the crate a pure decision layer with zero fs access.
pub trait Exists {
    fn exists(&self, path: &Path) -> bool;
}

/// Injected host environment facts needed to derive the default state/runtime
/// roots. TS `defaultStateRoot`/`defaultRuntimeRoot` read these from
/// `process.platform`, `os.homedir()`, `os.tmpdir()`, `process.getuid()` and
/// the `XDG_DATA_HOME` / `XDG_RUNTIME_DIR` / `LOCALAPPDATA` env vars; this
/// crate never reads the real environment itself.
#[derive(Debug, Clone)]
pub struct EnvContext {
    pub platform: Platform,
    /// `os.homedir()`.
    pub home_dir: PathBuf,
    /// `process.getuid()`; `None` where the platform has no uid notion
    /// (macOS/Windows) or the value is unavailable.
    pub uid: Option<u32>,
    /// `os.tmpdir()`.
    pub tmp_dir: PathBuf,
    /// `$LOCALAPPDATA` (Windows); `None` falls back to `~\\AppData\\Local`.
    pub local_app_data: Option<PathBuf>,
    /// `$XDG_DATA_HOME` (Linux); `None` falls back to `~/.local/share`.
    pub xdg_data_home: Option<PathBuf>,
    /// `$XDG_RUNTIME_DIR` (Linux); `None` falls back to
    /// `/run/user/<uid>` (injected existence check) then tmp.
    pub xdg_runtime_dir: Option<PathBuf>,
}
