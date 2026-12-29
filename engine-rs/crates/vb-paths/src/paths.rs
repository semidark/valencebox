//! [`Paths`] — the pure host-location decision layer (port of TS class
//! `Paths`, `sandbox/src/core/paths.ts`).
//!
//! [`Paths`] is the core's only handle on host locations. The resource root is
//! always explicit (constructor arg — the `vb` CLI passes `--resources-root`,
//! the Electron shell passes `app.getAppPath()`/`process.resourcesPath`),
//! never inferred from `$PATH`, `__dirname` or `process.resourcesPath` inside
//! engine code. Staged-binary resolvers fail CLOSED with the typed
//! [`PathsError`] when the resource tree lacks the expected layout.

use std::path::{Path, PathBuf};

use crate::error::PathsError;
use crate::layout::{default_runtime_root, default_state_root};
use crate::platform::{EnvContext, Exists, Platform, SocketType};

/// Guest architecture (TS `GuestArch` in `sandbox/src/core/guest-profile.ts`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuestArch {
    X86_64,
    Aarch64,
}

impl GuestArch {
    /// File-name suffix used in `images/` (TS `archSuffix`): empty for
    /// x86-64, `-arm64` for aarch64.
    fn arch_suffix(self) -> &'static str {
        match self {
            GuestArch::X86_64 => "",
            GuestArch::Aarch64 => "-arm64",
        }
    }

    /// Staged binary base name (TS `qemuBinaryCandidates`).
    fn qemu_binary_name(self) -> &'static str {
        match self {
            GuestArch::X86_64 => "qemu-system-x86_64",
            GuestArch::Aarch64 => "qemu-system-aarch64",
        }
    }
}

/// Explicit constructor inputs for [`Paths`] (TS `PathsOptions`). `resourceRoot`
/// and `imagesRoot` are required; `stateRoot`/`runtimeRoot` fall back to the
/// platform defaults derived from the injected [`EnvContext`].
#[derive(Debug, Clone)]
pub struct PathsOptions {
    /// Directory containing `qemu/<platform>/` (QEMU binaries, pc-bios,
    /// MANIFEST.json). Required, explicit.
    pub resource_root: PathBuf,
    /// Directory containing guest images (root.qcow2, workspace.qcow2, kernel,
    /// initrd). Required, explicit.
    pub images_root: PathBuf,
    /// State dir root; `None` → platform default state dir.
    pub state_root: Option<PathBuf>,
    /// Runtime dir root; `None` → platform default runtime dir.
    pub runtime_root: Option<PathBuf>,
}

impl PathsOptions {
    /// Explicit roots only; state/runtime dirs take the platform defaults.
    pub fn new(resource_root: impl Into<PathBuf>, images_root: impl Into<PathBuf>) -> Self {
        Self {
            resource_root: resource_root.into(),
            images_root: images_root.into(),
            state_root: None,
            runtime_root: None,
        }
    }
}

/// Resolved host locations: explicit resource/images roots plus resolved
/// state/runtime roots, and the injected platform/existence facts needed by
/// the staged-resource resolvers.
pub struct Paths<'e> {
    resource_root: PathBuf,
    images_root: PathBuf,
    state_root: PathBuf,
    runtime_root: PathBuf,
    platform: Platform,
    exists: &'e dyn Exists,
}

impl std::fmt::Debug for Paths<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Paths")
            .field("resource_root", &self.resource_root)
            .field("images_root", &self.images_root)
            .field("state_root", &self.state_root)
            .field("runtime_root", &self.runtime_root)
            .field("platform", &self.platform)
            .field("exists", &"<dyn Exists>")
            .finish()
    }
}

impl<'e> Paths<'e> {
    /// Construct from explicit roots, resolving `state_root`/`runtime_root`
    /// defaults from the injected [`EnvContext`] when not supplied.
    ///
    /// Mirrors the TS constructor's fail-closed checks: an empty
    /// `resource_root`/`images_root` is a hard error ("must be passed
    /// explicitly. never inferred from process.resourcesPath"). The caller
    /// must hold the injected existence probe for the resolvers below.
    pub fn new(
        opts: PathsOptions,
        ctx: &EnvContext,
        exists: &'e dyn Exists,
    ) -> Result<Self, PathsError> {
        if opts.resource_root.as_os_str().is_empty() {
            return Err(PathsError::MissingResourceRoot);
        }
        if opts.images_root.as_os_str().is_empty() {
            return Err(PathsError::MissingImagesRoot);
        }
        let state_root = match opts.state_root {
            Some(dir) => dir,
            None => default_state_root(ctx),
        };
        let runtime_root = match opts.runtime_root {
            Some(dir) => dir,
            None => default_runtime_root(ctx, exists),
        };
        Ok(Self {
            resource_root: opts.resource_root,
            images_root: opts.images_root,
            state_root,
            runtime_root,
            platform: ctx.platform,
            exists,
        })
    }

    // ---- accessors ----

    pub fn resource_root(&self) -> &Path {
        &self.resource_root
    }

    pub fn images_root(&self) -> &Path {
        &self.images_root
    }

    pub fn state_root(&self) -> &Path {
        &self.state_root
    }

    pub fn runtime_root(&self) -> &Path {
        &self.runtime_root
    }

    pub fn platform(&self) -> Platform {
        self.platform
    }

    // ---- state layout (resolved here so all clients agree) ----

    pub fn state_dir(&self) -> &Path {
        &self.state_root
    }

    pub fn bases_dir(&self) -> PathBuf {
        self.state_root.join("bases")
    }

    pub fn vms_dir(&self) -> PathBuf {
        self.state_root.join("vms")
    }

    pub fn vm_dir(&self, vm_id: &str) -> PathBuf {
        self.state_root.join("vms").join(vm_id)
    }

    /// Per-VM runtime dir: short path under the platform runtime root (0700).
    pub fn vm_runtime_dir(&self, vm_id: &str) -> PathBuf {
        self.runtime_root.join(vm_id)
    }

    /// Where `HostConfig` lives (`<state-dir>/sandbox.config.json` precedence
    /// chain).
    pub fn config_dir(&self) -> &Path {
        &self.state_root
    }

    pub fn images_dir(&self) -> &Path {
        &self.images_root
    }

    // ---- staged resources (bundle, don't assume) ----

    pub fn qemu_platform_dir(&self) -> PathBuf {
        self.resource_root.join("qemu").join(self.platform.qemu_dir_name())
    }

    fn qemu_binary_candidates(&self, arch: Option<GuestArch>) -> Vec<String> {
        let binary = arch.unwrap_or(GuestArch::X86_64).qemu_binary_name();
        match self.platform {
            Platform::Windows => vec![format!("{binary}.exe"), binary.to_owned()],
            Platform::Linux | Platform::Macos => vec![binary.to_owned()],
        }
    }

    /// Non-throwing existence probe (asset selection); use
    /// [`Paths::qemu_binary_path`] to resolve.
    pub fn qemu_binary_exists(&self, arch: Option<GuestArch>) -> bool {
        let dir = self.qemu_platform_dir();
        self.qemu_binary_candidates(arch)
            .iter()
            .any(|name| self.exists.exists(&dir.join(name)))
    }

    /// Resolve the staged QEMU binary for `arch` (default x86-64). Never
    /// `$PATH` or a system QEMU: a missing staged binary is the fail-closed
    /// [`PathsError::QemuBinaryNotFound`] carrying the expected staged path
    /// and build instructions — never silent degradation.
    pub fn qemu_binary_path(&self, arch: Option<GuestArch>) -> Result<PathBuf, PathsError> {
        let dir = self.qemu_platform_dir();
        let binary = arch.unwrap_or(GuestArch::X86_64).qemu_binary_name();
        for name in self.qemu_binary_candidates(arch) {
            let p = dir.join(&name);
            if self.exists.exists(&p) {
                return Ok(p);
            }
        }
        let expected = match self.platform {
            Platform::Windows => dir.join(format!("{binary}.exe")),
            Platform::Linux | Platform::Macos => dir.join(binary),
        };
        Err(PathsError::QemuBinaryNotFound { expected })
    }

    /// Resolve the staged `qemu-img` (design item 9: staged on all platforms
    /// by the QEMU build scripts, hashed into MANIFEST.json). Never `$PATH` —
    /// same rule as the QEMU binary (overlay create/info/check, doctor).
    pub fn qemu_img_path(&self) -> Result<PathBuf, PathsError> {
        let dir = self.qemu_platform_dir();
        let candidates: Vec<&str> = match self.platform {
            Platform::Windows => vec!["qemu-img.exe", "qemu-img"],
            Platform::Linux | Platform::Macos => vec!["qemu-img"],
        };
        for name in candidates {
            let p = dir.join(name);
            if self.exists.exists(&p) {
                return Ok(p);
            }
        }
        let expected = match self.platform {
            Platform::Windows => dir.join("qemu-img.exe"),
            Platform::Linux | Platform::Macos => dir.join("qemu-img"),
        };
        Err(PathsError::QemuImgNotFound { expected })
    }

    /// Resolve the staged `pc-bios` firmware directory; fail-closed with the
    /// staged path when it is absent.
    pub fn firmware_dir(&self) -> Result<PathBuf, PathsError> {
        let dir = self.qemu_platform_dir().join("pc-bios");
        if self.exists.exists(&dir) {
            Ok(dir)
        } else {
            Err(PathsError::FirmwareDirMissing { dir })
        }
    }

    // ---- guest images ----

    /// `images/root[.qcow2|.qcow2 with -arm64]` — TS `rootQcow2Path`.
    pub fn root_qcow2_path(&self, arch: Option<GuestArch>) -> PathBuf {
        guest_image_path(&self.images_root, "root", arch, "qcow2")
    }

    pub fn workspace_qcow2_path(&self, arch: Option<GuestArch>) -> PathBuf {
        guest_image_path(&self.images_root, "workspace", arch, "qcow2")
    }

    pub fn kernel_path(&self, arch: Option<GuestArch>) -> PathBuf {
        guest_image_path(&self.images_root, "vmlinuz", arch, "bin")
    }

    pub fn initrd_path(&self, arch: Option<GuestArch>) -> PathBuf {
        guest_image_path(&self.images_root, "initramfs", arch, "bin")
    }

    // ---- platform socket capability ----

    /// Control-socket transport for the platform (AF_UNIX on Linux/macOS;
    /// Windows uses loopback TCP with token auth until the P2 AF_UNIX gate).
    pub fn socket_type(&self) -> SocketType {
        self.platform.socket_type()
    }
}

/// `<imagesDir>/<base><suffix>.<ext>` (TS `archSuffix` on the base name:
/// `root.qcow2`, `vmlinuz-arm64.bin`, ...).
fn guest_image_path(
    images_root: &Path,
    base: &str,
    arch: Option<GuestArch>,
    ext: &str,
) -> PathBuf {
    let suffix = arch.unwrap_or(GuestArch::X86_64).arch_suffix();
    images_root.join(format!("{base}{suffix}.{ext}"))
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::{GuestArch, Paths, PathsOptions};
    use crate::error::PathsError;
    use crate::platform::{EnvContext, Platform, SocketType};
    use crate::testutil::FakeFs;

    fn linux_ctx() -> EnvContext {
        EnvContext {
            platform: Platform::Linux,
            home_dir: PathBuf::from("/homes/val"),
            uid: Some(1000),
            tmp_dir: PathBuf::from("/tmp"),
            local_app_data: None,
            xdg_data_home: None,
            xdg_runtime_dir: None,
        }
    }

    fn windows_ctx() -> EnvContext {
        EnvContext {
            platform: Platform::Windows,
            home_dir: PathBuf::from("C:\\homes\\val"),
            uid: None,
            tmp_dir: PathBuf::from("C:\\Temp"),
            local_app_data: Some(PathBuf::from("C:\\Users\\val\\AppData\\Local")),
            xdg_data_home: None,
            xdg_runtime_dir: None,
        }
    }

    fn qemu_dir(platform: Platform) -> PathBuf {
        PathBuf::from("/opt/vb/resources").join("qemu").join(platform.qemu_dir_name())
    }

    fn make_paths<'e>(
        ctx: &EnvContext,
        fs: &'e FakeFs,
    ) -> Paths<'e> {
        Paths::new(PathsOptions::new("/opt/vb/resources", "/opt/vb/images"), ctx, fs).unwrap()
    }

    // ---- explicit vs default roots ----

    #[test]
    fn explicit_state_and_runtime_roots_win_over_defaults() {
        let ctx = linux_ctx();
        let fs = FakeFs::default();
        let opts = PathsOptions {
            resource_root: PathBuf::from("/opt/vb/resources"),
            images_root: PathBuf::from("/opt/vb/images"),
            state_root: Some(PathBuf::from("/custom/state")),
            runtime_root: Some(PathBuf::from("/custom/run")),
        };
        let p = Paths::new(opts, &ctx, &fs).unwrap();
        assert_eq!(p.state_root(), Path::new("/custom/state"));
        assert_eq!(p.runtime_root(), Path::new("/custom/run"));
    }

    #[test]
    fn omitted_roots_resolve_to_platform_defaults() {
        let ctx = linux_ctx();
        let fs = FakeFs::default();
        let p = make_paths(&ctx, &fs);
        assert_eq!(p.state_root(), Path::new("/homes/val/.local/share/valencebox"));
        // /run/user/1000 missing in fake fs → tmp fallback.
        assert_eq!(p.runtime_root(), Path::new("/tmp/valencebox-1000"));
    }

    #[test]
    fn empty_required_roots_fail_closed() {
        let ctx = linux_ctx();
        let fs = FakeFs::default();
        let err = Paths::new(
            PathsOptions::new("", "/opt/vb/images"),
            &ctx,
            &fs,
        )
        .unwrap_err();
        assert_eq!(err, PathsError::MissingResourceRoot);
        assert_eq!(
            err.to_string(),
            "Paths: resourceRoot must be passed explicitly (never inferred from process.resourcesPath)"
        );

        let err = Paths::new(
            PathsOptions::new("/opt/vb/resources", ""),
            &ctx,
            &fs,
        )
        .unwrap_err();
        assert_eq!(err, PathsError::MissingImagesRoot);
        assert_eq!(err.to_string(), "Paths: imagesRoot must be passed explicitly");
    }

    // ---- state layout ----

    #[test]
    fn state_layout_is_resolved_here() {
        let ctx = linux_ctx();
        let fs = FakeFs::default();
        let p = make_paths(&ctx, &fs);
        assert_eq!(p.state_dir(), Path::new("/homes/val/.local/share/valencebox"));
        assert_eq!(p.bases_dir(), PathBuf::from("/homes/val/.local/share/valencebox/bases"));
        assert_eq!(p.vms_dir(), PathBuf::from("/homes/val/.local/share/valencebox/vms"));
        assert_eq!(
            p.vm_dir("vm-1"),
            PathBuf::from("/homes/val/.local/share/valencebox/vms/vm-1")
        );
        assert_eq!(p.vm_runtime_dir("vm-1"), PathBuf::from("/tmp/valencebox-1000/vm-1"));
        assert_eq!(p.config_dir(), p.state_dir());
        assert_eq!(p.images_dir(), Path::new("/opt/vb/images"));
    }

    // ---- staged binaries: missing builds fail CLOSED ----

    #[test]
    fn qemu_binary_path_empty_tree_errors_with_expected_staged_path() {
        let ctx = linux_ctx();
        let fs = FakeFs::default(); // nothing staged
        let p = make_paths(&ctx, &fs);

        let err = p.qemu_binary_path(None).unwrap_err();
        let expected = qemu_dir(Platform::Linux).join("qemu-system-x86_64");
        assert_eq!(err, PathsError::QemuBinaryNotFound { expected: expected.clone() });
        // Message names the staged dir — never a $PATH fallback. Assert
        // against the same constructed path (rendered host-natively: the
        // hardcoded POSIX literal `/opt/vb/...` broke on win32 where
        // `display()` uses `\`).
        assert!(err
            .to_string()
            .starts_with(&format!("QEMU binary not found at {}.", expected.display())));

        let err = p.qemu_binary_path(Some(GuestArch::Aarch64)).unwrap_err();
        assert_eq!(
            err,
            PathsError::QemuBinaryNotFound {
                expected: qemu_dir(Platform::Linux).join("qemu-system-aarch64")
            }
        );
    }

    #[test]
    fn qemu_binary_path_resolves_staged_binary_only() {
        let ctx = linux_ctx();
        let bin = qemu_dir(Platform::Linux).join("qemu-system-x86_64");
        let fs = FakeFs::default().with(bin.clone());
        let p = make_paths(&ctx, &fs);
        assert!(p.qemu_binary_exists(None));
        assert_eq!(p.qemu_binary_path(None).unwrap(), bin);
        // Requesting aarch64 when only x86-64 is staged still fails closed.
        assert_eq!(
            p.qemu_binary_path(Some(GuestArch::Aarch64)).unwrap_err(),
            PathsError::QemuBinaryNotFound {
                expected: qemu_dir(Platform::Linux).join("qemu-system-aarch64")
            }
        );
    }

    #[test]
    fn windows_binary_candidates_probe_exe_first() {
        let ctx = windows_ctx();
        let dir = qemu_dir(Platform::Windows);
        // Only the bare name staged → still resolved via the .exe probe order.
        let fs = FakeFs::default().with(dir.join("qemu-system-x86_64.exe"));
        let p = make_paths(&ctx, &fs);
        assert!(p.qemu_binary_exists(None));
        assert_eq!(
            p.qemu_binary_path(None).unwrap(),
            dir.join("qemu-system-x86_64.exe")
        );

        // Neither .exe nor bare → fail closed naming the .exe path.
        let fs = FakeFs::default();
        let p = make_paths(&ctx, &fs);
        assert!(!p.qemu_binary_exists(None));
        assert_eq!(
            p.qemu_binary_path(None).unwrap_err(),
            PathsError::QemuBinaryNotFound {
                expected: dir.join("qemu-system-x86_64.exe")
            }
        );
        assert_eq!(
            p.qemu_img_path().unwrap_err(),
            PathsError::QemuImgNotFound {
                expected: dir.join("qemu-img.exe")
            }
        );
    }

    #[test]
    fn qemu_img_path_fails_closed_without_staged_build() {
        let ctx = linux_ctx();
        let fs = FakeFs::default();
        let p = make_paths(&ctx, &fs);
        let err = p.qemu_img_path().unwrap_err();
        let expected = qemu_dir(Platform::Linux).join("qemu-img");
        assert_eq!(err, PathsError::QemuImgNotFound { expected: expected.clone() });
        assert!(err.to_string().starts_with(&format!(
            "qemu-img not found at {}.\nValenceBox does not use a system-installed qemu-img.",
            expected.display()
        )));

        let bin = qemu_dir(Platform::Linux).join("qemu-img");
        let fs = FakeFs::default().with(bin.clone());
        let p = make_paths(&ctx, &fs);
        assert_eq!(p.qemu_img_path().unwrap(), bin);
    }

    #[test]
    fn firmware_dir_fails_closed_when_pc_bios_missing() {
        let ctx = linux_ctx();
        let fs = FakeFs::default();
        let p = make_paths(&ctx, &fs);
        let err = p.firmware_dir().unwrap_err();
        let expected = qemu_dir(Platform::Linux).join("pc-bios");
        assert_eq!(err, PathsError::FirmwareDirMissing { dir: expected.clone() });
        assert!(err.to_string().starts_with(&format!(
            "QEMU firmware directory not found at {}.\n",
            expected.display()
        )));

        let dir = qemu_dir(Platform::Linux).join("pc-bios");
        let fs = FakeFs::default().with(dir.clone());
        let p = make_paths(&ctx, &fs);
        assert_eq!(p.firmware_dir().unwrap(), dir);
    }

    // ---- guest images + socket transport ----

    #[test]
    fn guest_image_paths_carry_arch_suffix() {
        let ctx = linux_ctx();
        let fs = FakeFs::default();
        let p = make_paths(&ctx, &fs);
        assert_eq!(p.root_qcow2_path(None), PathBuf::from("/opt/vb/images/root.qcow2"));
        assert_eq!(
            p.root_qcow2_path(Some(GuestArch::Aarch64)),
            PathBuf::from("/opt/vb/images/root-arm64.qcow2")
        );
        assert_eq!(
            p.workspace_qcow2_path(Some(GuestArch::Aarch64)),
            PathBuf::from("/opt/vb/images/workspace-arm64.qcow2")
        );
        assert_eq!(p.kernel_path(None), PathBuf::from("/opt/vb/images/vmlinuz.bin"));
        assert_eq!(
            p.kernel_path(Some(GuestArch::Aarch64)),
            PathBuf::from("/opt/vb/images/vmlinuz-arm64.bin")
        );
        assert_eq!(
            p.initrd_path(Some(GuestArch::Aarch64)),
            PathBuf::from("/opt/vb/images/initramfs-arm64.bin")
        );
    }

    #[test]
    fn platform_dir_and_socket_type_per_platform() {
        let ctx = linux_ctx();
        let fs = FakeFs::default();
        let p = make_paths(&ctx, &fs);
        assert_eq!(p.qemu_platform_dir(), PathBuf::from("/opt/vb/resources/qemu/linux"));
        assert_eq!(p.socket_type(), SocketType::Unix);

        let ctx = windows_ctx();
        let p = make_paths(&ctx, &fs);
        assert_eq!(p.qemu_platform_dir(), PathBuf::from("/opt/vb/resources/qemu/win32"));
        assert_eq!(p.socket_type(), SocketType::Tcp);

        let mut mac = linux_ctx();
        mac.platform = Platform::Macos;
        let p = make_paths(&mac, &fs);
        assert_eq!(p.qemu_platform_dir(), PathBuf::from("/opt/vb/resources/qemu/darwin"));
        assert_eq!(p.socket_type(), SocketType::Unix);
    }
}
