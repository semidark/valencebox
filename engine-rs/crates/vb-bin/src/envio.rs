//! Environment / platform effects: the real-fs side of the injected seams.
//!
//! `vb-cli`/`vb-paths`/`vb-client` are pure decision layers that take env
//! facts, existence probes, clocks and executability checks as inputs. This
//! module provides the real implementations (and test doubles used by
//! `tests/cli.rs`): [`RealEnv`]/[`MapEnv`] for the environment, [`RealFs`]
//! for `vb_paths::Exists`, [`SystemClock`] for `vb_client::Clock`, and
//! [`is_executable`].

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use vb_client::Clock;
use vb_paths::Exists;

/// Environment observations the CLI needs. The real binary uses [`RealEnv`];
/// tests inject [`MapEnv`] so precedence tests never touch the process env.
pub trait Env {
    /// One variable (`std::env::var` semantics: unset or non-UTF8 → `None`).
    fn var(&self, key: &str) -> Option<String>;
    /// The full environment as pairs (worker-env sanitization / Node lookup).
    fn vars(&self) -> Vec<(String, String)>;
    /// Whether stdin is an interactive terminal (the `--yes` gate).
    fn stdin_is_tty(&self) -> bool;
    /// This executable's path (`current_exe`, fallback `"vb"`): the ssh
    /// ProxyCommand entry and the staged resources/images default root.
    fn exec_path(&self) -> String;
}

/// Real process environment.
pub struct RealEnv;

impl Env for RealEnv {
    fn var(&self, key: &str) -> Option<String> {
        std::env::var(key).ok()
    }

    fn vars(&self) -> Vec<(String, String)> {
        std::env::vars().collect()
    }

    fn stdin_is_tty(&self) -> bool {
        use std::io::IsTerminal;
        std::io::stdin().is_terminal()
    }

    fn exec_path(&self) -> String {
        std::env::current_exe()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| "vb".to_string())
    }
}

/// In-memory environment for tests (deterministic precedence checks).
#[derive(Default, Clone)]
pub struct MapEnv {
    pub vars: Vec<(String, String)>,
    pub stdin_tty: bool,
    pub exec_path: String,
}

impl MapEnv {
    pub fn with(mut self, key: &str, value: &str) -> Self {
        self.vars.push((key.to_string(), value.to_string()));
        self
    }
}

impl Env for MapEnv {
    fn var(&self, key: &str) -> Option<String> {
        self.vars
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
    }

    fn vars(&self) -> Vec<(String, String)> {
        self.vars.clone()
    }

    fn stdin_is_tty(&self) -> bool {
        self.stdin_tty
    }

    fn exec_path(&self) -> String {
        if self.exec_path.is_empty() {
            "vb".to_string()
        } else {
            self.exec_path.clone()
        }
    }
}

/// Real filesystem existence probe (`vb_paths::Exists`).
pub struct RealFs;

/// Static instance so `Paths<'static>` can borrow it without self-reference.
pub static REAL_FS: RealFs = RealFs;

impl Exists for RealFs {
    fn exists(&self, path: &Path) -> bool {
        path.exists()
    }
}

/// Wall clock for the spawn-retry / stop-grace loops.
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    fn sleep_ms(&self, ms: u64) {
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }
}

/// POSIX executability check for Node-binary resolution (the injected
/// `Fn(&str) -> bool` of `vb_client::resolve_node_binary`).
pub fn is_executable(path: &str) -> bool {
    let p = Path::new(path);
    let Ok(md) = std::fs::metadata(p) else {
        return false;
    };
    if md.is_dir() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        md.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// The current uid as an `EnvContext` fact. Without libc there is no
/// `getuid()`: the owner uid of the home directory is the same user for every
/// realistic layout; `None` when even that is unavailable (Windows).
pub fn current_uid(home_dir: &Path) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(home_dir).ok().map(|m| m.uid())
    }
    #[cfg(not(unix))]
    {
        let _ = home_dir;
        None
    }
}

/// ISO-8601-ish UTC stamp for injected `recorded_at`/`created` fields.
/// Deliberately coarse (second resolution, no calendar math without a date
/// crate): the registry treats this string as opaque metadata.
pub fn now_iso() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("epoch:{secs}")
}

/// Home directory for the `EnvContext` (HOME on unix, USERPROFILE on
/// Windows; `/` fallback so path defaults never panic).
pub fn home_dir(env: &dyn Env) -> PathBuf {
    #[cfg(windows)]
    let key = "USERPROFILE";
    #[cfg(not(windows))]
    let key = "HOME";
    env.var(key)
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| PathBuf::from("/"))
}
