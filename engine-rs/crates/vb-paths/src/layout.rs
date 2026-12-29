//! Platform state/runtime directory derivation — pure port of TS
//! `defaultStateRoot` / `defaultRuntimeRoot` (`sandbox/src/core/paths.ts`),
//! driven entirely by the injected [`EnvContext`] facts plus the injected
//! `/run/user/<uid>` existence probe.

use std::path::PathBuf;

use crate::platform::{EnvContext, Exists, Platform};

/// `$LOCALAPPDATA` or `~\\AppData\\Local` (TS `localAppData()`).
fn local_app_data(ctx: &EnvContext) -> PathBuf {
    ctx.local_app_data
        .clone()
        .unwrap_or_else(|| ctx.home_dir.join("AppData").join("Local"))
}

/// `$XDG_DATA_HOME` or `~/.local/share` (Linux).
fn xdg_data_home(ctx: &EnvContext) -> PathBuf {
    ctx.xdg_data_home
        .clone()
        .unwrap_or_else(|| ctx.home_dir.join(".local").join("share"))
}

/// Platform state dir root (design "Host Layout" table; durable data:
/// `bases/`, `vms/`).
///
/// - Windows: `%LOCALAPPDATA%\valencebox`
/// - macOS: `~/.local/share/valencebox`
/// - Linux: `$XDG_DATA_HOME/valencebox`, else `~/.local/share/valencebox`
pub fn default_state_root(ctx: &EnvContext) -> PathBuf {
    match ctx.platform {
        Platform::Windows => local_app_data(ctx).join("valencebox"),
        Platform::Macos => ctx.home_dir.join(".local").join("share").join("valencebox"),
        Platform::Linux => xdg_data_home(ctx).join("valencebox"),
    }
}

/// Platform runtime dir root (design "Host Layout" table): short paths, 0700,
/// where per-VM sockets live (`sun_path` budget — macOS `$TMPDIR` alone eats
/// ~44 of the 104 bytes, spike F-M1).
///
/// - Windows: `%LOCALAPPDATA%\valencebox\run`
/// - macOS: `/tmp/valencebox-<uid>`, else `$TMPDIR/valencebox`
/// - Linux: `$XDG_RUNTIME_DIR/valencebox`, else `/run/user/<uid>/valencebox`
///   when that dir exists, else `$TMPDIR/valencebox-<uid>` (`0` for missing
///   uid — TS `uid ?? 0`).
pub fn default_runtime_root(ctx: &EnvContext, exists: &dyn Exists) -> PathBuf {
    match ctx.platform {
        Platform::Windows => local_app_data(ctx).join("valencebox").join("run"),
        Platform::Macos => match ctx.uid {
            Some(uid) => PathBuf::from(format!("/tmp/valencebox-{uid}")),
            None => ctx.tmp_dir.join("valencebox"),
        },
        Platform::Linux => match &ctx.xdg_runtime_dir {
            Some(xdg) => xdg.join("valencebox"),
            None => {
                let uid = ctx.uid.unwrap_or(0);
                let run_user = PathBuf::from(format!("/run/user/{uid}"));
                if exists.exists(&run_user) {
                    run_user.join("valencebox")
                } else {
                    ctx.tmp_dir.join(format!("valencebox-{uid}"))
                }
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{default_runtime_root, default_state_root};
    use crate::platform::{EnvContext, Platform};
    use crate::testutil::FakeFs;

    fn ctx(platform: Platform) -> EnvContext {
        EnvContext {
            platform,
            home_dir: PathBuf::from("/homes/val"),
            uid: Some(1000),
            tmp_dir: PathBuf::from("/tmp"),
            local_app_data: None,
            xdg_data_home: None,
            xdg_runtime_dir: None,
        }
    }

    #[test]
    fn linux_state_root_defaults() {
        let e = ctx(Platform::Linux);
        assert_eq!(
            default_state_root(&e),
            PathBuf::from("/homes/val/.local/share/valencebox"),
            "Linux: no XDG_DATA_HOME → ~/.local/share/valencebox"
        );
        let mut e = e;
        e.xdg_data_home = Some(PathBuf::from("/var/lib/app"));
        assert_eq!(
            default_state_root(&e),
            PathBuf::from("/var/lib/app/valencebox"),
            "Linux: XDG_DATA_HOME wins"
        );
    }

    #[test]
    fn macos_and_windows_state_root_defaults() {
        let mac = ctx(Platform::Macos);
        assert_eq!(
            default_state_root(&mac),
            PathBuf::from("/homes/val/.local/share/valencebox"),
            "macOS: ~/.local/share/valencebox"
        );

        let base = PathBuf::from("C:\\Users\\val\\AppData\\Local");
        let win = EnvContext {
            local_app_data: Some(base.clone()),
            ..ctx(Platform::Windows)
        };
        // Expected values built the same way (PathBuf::join) so vectors assert
        // on the component sequence, not the host's separator rendering
        // (backslashes are only literal on a win32 host — README gap).
        assert_eq!(
            default_state_root(&win),
            base.join("valencebox"),
            "Windows: %LOCALAPPDATA%\\valencebox"
        );
        let home = PathBuf::from("C:\\homes\\val");
        let win_no_lapp = EnvContext {
            home_dir: home.clone(),
            ..ctx(Platform::Windows)
        };
        assert_eq!(
            default_state_root(&win_no_lapp),
            home.join("AppData").join("Local").join("valencebox"),
            "Windows: no LOCALAPPDATA → ~\\AppData\\Local\\valencebox"
        );
    }

    #[test]
    fn linux_runtime_root_vectors() {
        // XDG_RUNTIME_DIR set → wins, no existence probe.
        {
            let mut e = ctx(Platform::Linux);
            e.xdg_runtime_dir = Some(PathBuf::from("/run/user/1000"));
            let fs = FakeFs::default();
            assert_eq!(
                default_runtime_root(&e, &fs),
                PathBuf::from("/run/user/1000/valencebox"),
                "Linux: XDG_RUNTIME_DIR wins"
            );
        }
        // /run/user/<uid> exists → used.
        {
            let e = ctx(Platform::Linux);
            let fs = FakeFs::default().with(PathBuf::from("/run/user/1000"));
            assert_eq!(
                default_runtime_root(&e, &fs),
                PathBuf::from("/run/user/1000/valencebox"),
                "Linux: /run/user/<uid> exists → used"
            );
        }
        // /run/user/<uid> missing → tmp fallback with uid suffix.
        {
            let e = ctx(Platform::Linux);
            let fs = FakeFs::default();
            assert_eq!(
                default_runtime_root(&e, &fs),
                PathBuf::from("/tmp/valencebox-1000"),
                "Linux: no XDG, /run/user missing → $TMPDIR/valencebox-<uid>"
            );
        }
        // uid None → TS `uid ?? 0` probes /run/user/0.
        {
            let mut e = ctx(Platform::Linux);
            e.uid = None;
            let fs = FakeFs::default();
            assert_eq!(
                default_runtime_root(&e, &fs),
                PathBuf::from("/tmp/valencebox-0"),
                "Linux: uid None → valencebox-0"
            );
            let fs = FakeFs::default().with(PathBuf::from("/run/user/0"));
            assert_eq!(
                default_runtime_root(&e, &fs),
                PathBuf::from("/run/user/0/valencebox"),
                "Linux: uid None + /run/user/0 exists → used"
            );
        }
    }

    #[test]
    fn macos_runtime_root_prefers_short_uid_dir() {
        // uid present → /tmp/valencebox-<uid> (sun_path budget, spike F-M1).
        let mac = ctx(Platform::Macos);
        assert_eq!(
            default_runtime_root(&mac, &FakeFs::default()),
            PathBuf::from("/tmp/valencebox-1000")
        );
        // uid absent → $TMPDIR/valencebox.
        let mut mac_no_uid = mac.clone();
        mac_no_uid.uid = None;
        assert_eq!(
            default_runtime_root(&mac_no_uid, &FakeFs::default()),
            PathBuf::from("/tmp/valencebox"),
            "macOS: no uid → $TMPDIR/valencebox"
        );
    }

    #[test]
    fn windows_runtime_root_vectors() {
        let base = PathBuf::from("C:\\Users\\val\\AppData\\Local");
        let win = EnvContext {
            local_app_data: Some(base.clone()),
            ..ctx(Platform::Windows)
        };
        // Join-built expected values (host-native separators, see README gap).
        assert_eq!(
            default_runtime_root(&win, &FakeFs::default()),
            base.join("valencebox").join("run"),
            "Windows: %LOCALAPPDATA%\\valencebox\\run"
        );
        let home = PathBuf::from("C:\\homes\\val");
        let win_no_lapp = EnvContext {
            home_dir: home.clone(),
            ..ctx(Platform::Windows)
        };
        assert_eq!(
            default_runtime_root(&win_no_lapp, &FakeFs::default()),
            home.join("AppData").join("Local").join("valencebox").join("run"),
            "Windows: no LOCALAPPDATA → ~\\AppData\\Local\\valencebox\\run"
        );
    }

    #[test]
    fn runtime_probe_is_an_injected_fact_not_fs() {
        // Proof the /run/user probe path is decided by the injected Exists
        // trait only — same context, different injected answers.
        let e = ctx(Platform::Linux);
        let yes = FakeFs::default().with(PathBuf::from("/run/user/1000"));
        let no = FakeFs::default();
        assert_eq!(
            default_runtime_root(&e, &yes),
            PathBuf::from("/run/user/1000/valencebox")
        );
        assert_eq!(
            default_runtime_root(&e, &no),
            PathBuf::from("/tmp/valencebox-1000")
        );
    }
}
