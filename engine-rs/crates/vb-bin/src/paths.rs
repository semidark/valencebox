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
        tmp_dir: env
            .var("TMPDIR")
            .map(PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| PathBuf::from(if cfg!(windows) { "C:\\Temp" } else { "/tmp" })),
        local_app_data: env.var("LOCALAPPDATA").map(PathBuf::from),
        xdg_data_home: env.var("XDG_DATA_HOME").map(PathBuf::from),
        xdg_runtime_dir: env.var("XDG_RUNTIME_DIR").map(PathBuf::from),
    }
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
