//! Typed resolution errors for the host-location layer.
//!
//! The [`PathsError`] variants mirror the `throw new Error(...)` call sites of
//! the TS oracle (`sandbox/src/core/paths.ts`). [`std::fmt::Display`] renders
//! the exact message text the TS version would produce, so CLI/worker layers
//! can print byte-compatible refusals.

use std::fmt;
use std::path::PathBuf;

/// Fail-closed staged-resource resolution error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathsError {
    /// `Paths` constructor: `resourceRoot` was empty/absent (TS: "must be
    /// passed explicitly (never inferred from process.resourcesPath)").
    MissingResourceRoot,
    /// `Paths` constructor: `imagesRoot` was empty/absent.
    MissingImagesRoot,
    /// `qemuBinaryPath`: the staged `qemu-system-*` binary is missing. Never
    /// a `$PATH` fallback — a hard error with build instructions.
    QemuBinaryNotFound { expected: PathBuf },
    /// `qemuImgPath`: the staged `qemu-img` binary is missing.
    QemuImgNotFound { expected: PathBuf },
    /// `firmwareDir`: `qemu/<platform>/pc-bios` is missing.
    FirmwareDirMissing { dir: PathBuf },
}

/// TS `qemuBinaryPath` failure text: staged path + "never system QEMU" +
/// build instructions for all three platforms.
const QEMU_BINARY_HINT: &str = "ValenceBox does not use a system-installed QEMU. Build it for this platform first:";
/// TS `qemuImgPath` failure text.
const QEMU_IMG_HINT: &str = "ValenceBox does not use a system-installed qemu-img. Build QEMU for this platform first:";

impl fmt::Display for PathsError {
    /// Renders the TS `throw` message byte-for-byte (same line breaks and
    /// two-space build-script indentation). Single-line literals with explicit
    /// `\n` are deliberate: backslash continuations would strip the indent.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PathsError::MissingResourceRoot => write!(
                f,
                "Paths: resourceRoot must be passed explicitly (never inferred from process.resourcesPath)"
            ),
            PathsError::MissingImagesRoot => {
                write!(f, "Paths: imagesRoot must be passed explicitly")
            }
            PathsError::QemuBinaryNotFound { expected } => write!(
                f,
                "QEMU binary not found at {}.\n{hint}\n  Linux / macOS:  ./scripts/build-qemu.sh\n  Windows:        scripts\\build-qemu.ps1",
                expected.display(),
                hint = QEMU_BINARY_HINT
            ),
            PathsError::QemuImgNotFound { expected } => write!(
                f,
                "qemu-img not found at {}.\n{hint}\n  Linux / macOS:  ./scripts/build-qemu.sh\n  Windows:        scripts\\build-qemu.ps1",
                expected.display(),
                hint = QEMU_IMG_HINT
            ),
            PathsError::FirmwareDirMissing { dir } => write!(
                f,
                "QEMU firmware directory not found at {}.\nRun the QEMU build for this platform first (scripts/build-qemu.sh or scripts/build-qemu.ps1).",
                dir.display()
            ),
        }
    }
}

impl std::error::Error for PathsError {}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{PathsError, QEMU_BINARY_HINT, QEMU_IMG_HINT};

    #[test]
    fn constructor_errors_match_ts_text() {
        assert_eq!(
            PathsError::MissingResourceRoot.to_string(),
            "Paths: resourceRoot must be passed explicitly (never inferred from process.resourcesPath)"
        );
        assert_eq!(
            PathsError::MissingImagesRoot.to_string(),
            "Paths: imagesRoot must be passed explicitly"
        );
    }

    #[test]
    fn qemu_binary_error_message_matches_ts() {
        let err = PathsError::QemuBinaryNotFound {
            expected: PathBuf::from("/opt/vb/resources/qemu/linux/qemu-system-x86_64"),
        };
        let msg = err.to_string();
        // Exact full shape: TS builds this from the same four string literals
        // ("QEMU binary not found at ${expected}.\n" + hint + the two build
        // script lines, two-space indent, no trailing newline).
        assert_eq!(
            msg,
            "QEMU binary not found at /opt/vb/resources/qemu/linux/qemu-system-x86_64.\n\
             ValenceBox does not use a system-installed QEMU. Build it for this platform first:\n  Linux / macOS:  ./scripts/build-qemu.sh\n  Windows:        scripts\\build-qemu.ps1"
        );
        assert!(msg.contains(QEMU_BINARY_HINT));
        assert!(msg.ends_with("Windows:        scripts\\build-qemu.ps1"));
    }

    #[test]
    fn qemu_img_error_message_matches_ts() {
        let msg = PathsError::QemuImgNotFound {
            expected: PathBuf::from("/opt/vb/resources/qemu/win32/qemu-img.exe"),
        }
        .to_string();
        assert!(msg.starts_with("qemu-img not found at /opt/vb/resources/qemu/win32/qemu-img.exe.\n"));
        assert!(msg.contains(QEMU_IMG_HINT));
        assert!(msg.contains("  Linux / macOS:  ./scripts/build-qemu.sh\n  Windows:        scripts\\build-qemu.ps1"));
    }

    #[test]
    fn firmware_error_message_matches_ts() {
        let msg = PathsError::FirmwareDirMissing {
            dir: PathBuf::from("/opt/vb/resources/qemu/darwin/pc-bios"),
        }
        .to_string();
        assert_eq!(
            msg,
            "QEMU firmware directory not found at /opt/vb/resources/qemu/darwin/pc-bios.\nRun the QEMU build for this platform first (scripts/build-qemu.sh or scripts/build-qemu.ps1)."
        );
    }
}
