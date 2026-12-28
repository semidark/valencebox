//! Path + config resolution: the `vb.ts` `makePaths`/`loadHost` adapters.
//!
//! Precedence is the oracle's, unchanged: CLI flag > `VALENCEBOX_*` env >
//! platform default (`vb-paths` derives the state/runtime defaults from the
//! injected [`vb_paths::EnvContext`]). The resource/images roots have no
//! packaged-layout marker to consult here (that is the TS `RuntimeLayout`),
//! so the default is `<exe dir>/resources` / `<exe dir>/images` — the
//! staged-bundle convention of this binary, documented in the crate README.
//!
//! Config source precedence (`--config` > `VALENCEBOX_CONFIG` >
//! `<state-dir>/sandbox.config.json`) is delegated verbatim to
//! [`vb_config::load::resolve_app_config`] with a real-fs `read_file`.

use std::path::{Path, PathBuf};

use vb_cli::command::GlobalArgs;
use vb_config::defaults::resolve_stop_grace_ms;
use vb_config::load::resolve_app_config;
use vb_model::json::Value;
use vb_paths::{EnvContext, Paths, PathsError, Platform};

use crate::envio::{current_uid, home_dir, Env, REAL_FS};

/// Env var names (oracle: `vb.ts` `makePaths`).
pub const ENV_RESOURCES_ROOT: &str = "VALENCEBOX_RESOURCES_ROOT";
pub const ENV_IMAGES_ROOT: &str = "VALENCEBOX_IMAGES_ROOT";
pub const ENV_STATE_DIR: &str = "VALENCEBOX_STATE_DIR";
pub const ENV_RUNTIME_DIR: &str = "VALENCEBOX_RUNTIME_DIR";
pub const ENV_CONFIG: &str = "VALENCEBOX_CONFIG";
/// Override for the native workerd binary path (the TS oracle derived the
/// worker entry JS from `__dirname`; the native worker is a real binary with
/// a real resolution order, see [`workerd_path`]).
pub const ENV_WORKERD: &str = "VALENCEBOX_WORKERD";

/// The `EnvContext` facts `vb-paths` derives platform defaults from.
pub fn env_context(env: &dyn Env) -> EnvContext {
    let home = home_dir(env);
    EnvContext {
        platform: if cfg!(target_os = "windows") {
            Platform::Windows
        } else if cfg!(target_os = "macos") {
            Platform::Macos
        } else {
            Platform::Linux
        },
        home_dir: home.clone(),
        uid: current_uid(&home),
        tmp_dir: resolve_tmp_dir(env),
        local_app_data: env.var("LOCALAPPDATA").map(PathBuf::from),
        xdg_data_home: env.var("XDG_DATA_HOME").map(PathBuf::from),
        xdg_runtime_dir: env.var("XDG_RUNTIME_DIR").map(PathBuf::from),
    }
}

/// Resolve [`EnvContext`]'s `tmp_dir` — the `os.tmpdir()` fact (M-15).
///
/// Order: `TMPDIR` (POSIX convention, honored on every platform) →
/// Windows-only `TEMP` → `TMP` → the first candidate that actually exists
/// among `%SYSTEMROOT%\Temp`, `%WINDIR%\Temp`, `C:\Temp`. Node's
/// `os.tmpdir()` returns `%SystemRoot%\temp` unconditionally, which often
/// does not exist — the existence scan is the M-15 fix, so a configured
/// variable (or an existing system dir) always wins over the old
/// hardcoded nonexistent `C:\Temp`. POSIX: `/tmp` (always present;
/// `TEMP`/`TMP` are not POSIX conventions and stay ignored).
fn resolve_tmp_dir(env: &dyn Env) -> PathBuf {
    resolve_tmp_dir_with(
        cfg!(target_os = "windows"),
        |key| env.var(key),
        |path| path.exists(),
    )
}

/// [`resolve_tmp_dir`] with the env reader, the existence probe and the
/// platform injected — the test seam (the M-15 regression tests drive
/// every branch, Windows included, from any host).
fn resolve_tmp_dir_with(
    windows: bool,
    mut get: impl FnMut(&str) -> Option<String>,
    mut exists: impl FnMut(&Path) -> bool,
) -> PathBuf {
    let configured = |v: Option<String>| v.filter(|v| !v.is_empty()).map(PathBuf::from);
    if let Some(dir) = configured(get("TMPDIR")) {
        return dir;
    }
    if !windows {
        return PathBuf::from("/tmp");
    }
    if let Some(dir) = configured(get("TEMP")) {
        return dir;
    }
    if let Some(dir) = configured(get("TMP")) {
        return dir;
    }
    // No temp variable configured: prefer a candidate that actually exists
    // (Node returns `%SystemRoot%\temp` whether or not it exists).
    let mut candidates: Vec<PathBuf> = Vec::new();
    for root in ["SYSTEMROOT", "WINDIR"] {
        if let Some(root_dir) = configured(get(root)) {
            candidates.push(root_dir.join("Temp"));
        }
    }
    candidates.push(PathBuf::from("C:\\Temp"));
    candidates
        .into_iter()
        .find(|candidate| exists(candidate))
        .unwrap_or_else(|| PathBuf::from("C:\\Temp"))
}

/// Resolve [`Paths`] from global flags + env (oracle `makePaths`: flag, then
/// env, then default). `resource_root`/`images_root` default to the
/// staged-bundle siblings of this executable.
pub fn make_paths(env: &dyn Env, globals: &GlobalArgs) -> Result<Paths<'static>, PathsError> {
    let exe_dir = Path::new(&env.exec_path())
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    let resource_root = globals
        .resources_root
        .as_deref()
        .map(PathBuf::from)
        .or_else(|| env.var(ENV_RESOURCES_ROOT).map(PathBuf::from))
        .unwrap_or_else(|| exe_dir.join("resources"));
    let images_root = globals
        .images_root
        .as_deref()
        .map(PathBuf::from)
        .or_else(|| env.var(ENV_IMAGES_ROOT).map(PathBuf::from))
        .unwrap_or_else(|| exe_dir.join("images"));
    let state_root = globals
        .state_dir
        .as_deref()
        .map(PathBuf::from)
        .or_else(|| env.var(ENV_STATE_DIR).map(PathBuf::from));
    let runtime_root = globals
        .runtime_dir
        .as_deref()
        .map(PathBuf::from)
        .or_else(|| env.var(ENV_RUNTIME_DIR).map(PathBuf::from));

    let ctx = env_context(env);
    Paths::new(
        vb_paths::PathsOptions {
            resource_root,
            images_root,
            state_root,
            runtime_root,
        },
        &ctx,
        &REAL_FS,
    )
}

/// The file name of the native workerd binary (`vb-workerd`, the
/// `worker-main.ts` replacement).
pub const WORKERD_BIN: &str = if cfg!(windows) {
    "vb-workerd.exe"
} else {
    "vb-workerd"
};

/// Resolve the native workerd binary the launcher execs. Order:
/// 1. non-empty `VALENCEBOX_WORKERD` override (dev/testing escape hatch);
/// 2. `vb-workerd` sibling of the current executable (dev builds and flat
///    install layouts), when it exists;
/// 3. the packaged staged convention `<resource root>/bin/vb-workerd`
///    (the `resources` sibling layout [`make_paths`] defaults to).
///
/// When nothing exists on disk the executable-sibling candidate is returned
/// so the spawn error names the most plausible location.
pub fn workerd_path(env: &dyn Env, paths: &Paths) -> PathBuf {
    if let Some(p) = env.var(ENV_WORKERD) {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    let sibling = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(WORKERD_BIN)));
    if let Some(path) = &sibling {
        if path.exists() {
            return path.clone();
        }
    }
    let packaged = paths.resource_root().join("bin").join(WORKERD_BIN);
    if packaged.exists() {
        return packaged;
    }
    sibling.unwrap_or_else(|| PathBuf::from(WORKERD_BIN))
}

/// A resolved host config: the loaded JSON object, its source path, and the
/// stop-grace window (fail-closed via `vb-config`).
pub struct ResolvedConfig {
    pub cfg: Value,
    pub source: String,
    pub stop_grace_ms: u64,
}

/// Load the host config with the oracle's source precedence, reading through
/// the real fs. Invalid JSON / bad `stopGraceMs` is returned as the typed
/// error (the top level renders `error: <message>` and exits 1).
pub fn load_config(
    env: &dyn Env,
    globals: &GlobalArgs,
    state_dir: &Path,
) -> Result<ResolvedConfig, String> {
    let state_str = state_dir.display().to_string();
    let resolved = resolve_app_config(
        globals.config.as_deref(),
        env.var(ENV_CONFIG).as_deref(),
        &state_str,
        &|p| match std::fs::read_to_string(p) {
            Ok(text) => Ok(Some(text)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err.to_string()),
        },
    )
    .map_err(|e| e.message().to_string())?;
    let stop_grace_ms = resolve_stop_grace_ms(&resolved.cfg).map_err(|e| e.message().to_string())?;
    Ok(ResolvedConfig {
        cfg: resolved.cfg,
        source: resolved.source,
        stop_grace_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::resolve_tmp_dir_with;
    use std::path::{Path, PathBuf};

    fn env_with<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |key| {
            vars.iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| (*v).to_string())
        }
    }

    fn exists_with<'a>(existing: &'a [&'a str]) -> impl Fn(&Path) -> bool + 'a {
        move |p| existing.iter().any(|e| Path::new(e) == p)
    }

    #[test]
    fn posix_tmp_dir_is_tmpdir_else_tmp() {
        // TMPDIR wins when set (POSIX convention — Node getTempDir()).
        assert_eq!(
            resolve_tmp_dir_with(
                false,
                env_with(&[("TMPDIR", "/var/tmp"), ("TEMP", "C:\\x")]),
                exists_with(&[])
            ),
            PathBuf::from("/var/tmp")
        );
        // TEMP/TMP are NOT POSIX conventions: ignored, /tmp fallback.
        assert_eq!(
            resolve_tmp_dir_with(
                false,
                env_with(&[("TEMP", "C:\\x"), ("TMP", "D:\\y")]),
                exists_with(&[])
            ),
            PathBuf::from("/tmp")
        );
        // An empty TMPDIR is treated as unset.
        assert_eq!(
            resolve_tmp_dir_with(false, env_with(&[("TMPDIR", "")]), exists_with(&[])),
            PathBuf::from("/tmp")
        );
    }

    #[test]
    fn windows_tmp_dir_prefers_temp_then_tmp() {
        // M-15: TEMP then TMP (the Node os.tmpdir() order).
        assert_eq!(
            resolve_tmp_dir_with(
                true,
                env_with(&[("TEMP", "C:\\U\\t"), ("TMP", "C:\\U\\t2")]),
                exists_with(&[])
            ),
            PathBuf::from("C:\\U\\t")
        );
        assert_eq!(
            resolve_tmp_dir_with(true, env_with(&[("TMP", "C:\\U\\t2")]), exists_with(&[])),
            PathBuf::from("C:\\U\\t2")
        );
        // TMPDIR still wins when set (kept from the pre-M-15 behavior).
        assert_eq!(
            resolve_tmp_dir_with(
                true,
                env_with(&[("TMPDIR", "D:\\td"), ("TEMP", "C:\\U\\t")]),
                exists_with(&[])
            ),
            PathBuf::from("D:\\td")
        );
        // Empty TEMP falls through to TMP.
        assert_eq!(
            resolve_tmp_dir_with(
                true,
                env_with(&[("TEMP", ""), ("TMP", "C:\\U\\t2")]),
                exists_with(&[])
            ),
            PathBuf::from("C:\\U\\t2")
        );
    }

    #[test]
    fn windows_tmp_dir_fallback_prefers_an_existing_dir() {
        // M-15: no temp var configured — the old code returned the
        // hardcoded `C:\Temp` whether or not it existed. Now the first
        // existing candidate wins. (The probe literals use `/` so the
        // comparison holds on every host: Windows parses both separators,
        // and the expected values below are built with the same native
        // `join` the resolver uses.)
        assert_eq!(
            resolve_tmp_dir_with(
                true,
                env_with(&[("SYSTEMROOT", "C:\\Windows")]),
                exists_with(&["C:\\Windows/Temp"])
            ),
            PathBuf::from("C:\\Windows").join("Temp")
        );
        // SYSTEMROOT\Temp missing → WINDIR\Temp when it exists.
        assert_eq!(
            resolve_tmp_dir_with(
                true,
                env_with(&[("SYSTEMROOT", "C:\\Windows"), ("WINDIR", "C:\\Win")]),
                exists_with(&["C:\\Win/Temp"])
            ),
            PathBuf::from("C:\\Win").join("Temp")
        );
        // Nothing exists → deterministic last resort (the old shape).
        assert_eq!(
            resolve_tmp_dir_with(
                true,
                env_with(&[("SYSTEMROOT", "C:\\Windows")]),
                exists_with(&[])
            ),
            PathBuf::from("C:\\Temp")
        );
    }

    #[test]
    fn windows_configured_temp_wins_even_when_absent() {
        // A configured variable is honored as-is (the app creates dirs
        // under it); the existence scan only applies to the fallback.
        assert_eq!(
            resolve_tmp_dir_with(
                true,
                env_with(&[("TEMP", "C:\\missing\\t")]),
                exists_with(&[])
            ),
            PathBuf::from("C:\\missing\\t")
        );
    }

    #[cfg(windows)]
    #[test]
    fn m15_env_context_tmp_dir_honors_temp_on_windows() {
        // Real-env smoke (Windows CI): a configured variable must win in
        // TMPDIR→TEMP→TMP order, and an unconfigured fallback must be a
        // dir that actually exists — the pre-fix code returned the
        // hardcoded C:\Temp blindly.
        use crate::envio::RealEnv;
        let dir = super::resolve_tmp_dir(&RealEnv);
        let first_set = ["TMPDIR", "TEMP", "TMP"]
            .iter()
            .filter_map(|k| std::env::var(k).ok())
            .find(|v| !v.is_empty());
        match first_set {
            Some(v) => assert_eq!(dir, PathBuf::from(v)),
            None => assert!(dir.exists(), "fallback tmp dir {dir:?} must exist"),
        }
    }
}
