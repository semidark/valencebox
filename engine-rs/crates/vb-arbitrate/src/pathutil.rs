//! Canonical-path helpers (port of `canonicalWorkspace`, `workspaceConflict`
//! and `defaultWorkspaceDir`, `sandbox/src/core/arbitration.ts:56-90`).

use std::path::{Path, PathBuf};

use vb_paths::{Paths, Platform};

/// Canonical comparison key (TS `canonicalWorkspace`, lines 56-77): resolve
/// symlinks via the deepest existing ancestor and re-append the missing tail,
/// then (on case-insensitive filesystems) lowercase.
///
/// Deviations from the TS (both forced by the port's injection posture):
/// * The TS reads `process.platform` to decide case-insensitivity; here the
///   [`Platform`] is passed in (this crate never reads the ambient platform).
///   The lowercase rule matches the TS condition exactly: macOS + Windows.
/// * `path.resolve` maps to [`std::path::absolute`] (lexical absolutization +
///   normalization, no filesystem access); `fs.realpathSync` maps to
///   [`std::fs::canonicalize`].
pub fn canonical_workspace(p: &Path, platform: Platform) -> PathBuf {
    // `path.resolve(p)`: make absolute + normalize lexically.
    let mut canonical = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());

    // The dir may not exist yet (create-time default): resolve the deepest
    // existing ancestor and re-append the missing tail, so a not-yet-created
    // dir under a symlinked parent (macOS /var -> /private/var) still compares
    // equal/nested against already-resolved registry entries.
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    loop {
        match std::fs::canonicalize(&canonical) {
            Ok(real) => {
                let mut joined = real;
                for seg in tail.iter().rev() {
                    joined.push(seg);
                }
                canonical = joined;
                break;
            }
            Err(_) => {
                match canonical.parent() {
                    Some(parent) if !parent.as_os_str().is_empty() => {
                        if let Some(base) = canonical.file_name() {
                            tail.push(base.to_os_string());
                        }
                        canonical = parent.to_path_buf();
                    }
                    // Reached the root without finding an existing ancestor.
                    _ => break,
                }
            }
        }
    }

    if matches!(platform, Platform::Macos | Platform::Windows) {
        canonical = PathBuf::from(canonical.to_string_lossy().to_lowercase());
    }
    // Final `path.resolve(canonical)` (normalizes the re-appended tail).
    std::path::absolute(&canonical).unwrap_or(canonical)
}

/// How two workspace paths relate (TS `workspaceConflict`'s `"equal" | "nested"`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictKind {
    /// The two paths name the same directory.
    Equal,
    /// One path nests strictly inside the other.
    Nested,
}

/// True when `a` and `b` name the same dir, or one nests inside the other
/// (TS `workspaceConflict`, lines 79-85).
///
/// The TS compares strings with `a === b` and `a.startsWith(b + path.sep)`;
/// this compares path components, which is the separator-independent equivalent
/// for already-canonical (normalized, no trailing separator) paths and correctly
/// rejects a shared string prefix that is not a real nesting (`/tmp/projx` vs
/// `/tmp/proj`).
pub fn workspace_conflict(a: &Path, b: &Path) -> Option<ConflictKind> {
    if a == b {
        return Some(ConflictKind::Equal);
    }
    if is_strict_prefix(b, a) || is_strict_prefix(a, b) {
        return Some(ConflictKind::Nested);
    }
    None
}

/// True when every component of `prefix` matches the leading components of
/// `path` AND `path` has at least one more component (strict nesting).
fn is_strict_prefix(prefix: &Path, path: &Path) -> bool {
    let mut path_components = path.components();
    for expected in prefix.components() {
        match path_components.next() {
            Some(actual) if actual == expected => {}
            _ => return false,
        }
    }
    // `path` must be strictly longer than `prefix`.
    path_components.next().is_some()
}

/// Per-VM default workspace root (TS `defaultWorkspaceDir`, lines 87-90):
/// `<state-dir>/workspaces/<vm-id>` — survives `destroy`, never shared.
pub fn default_workspace_dir(paths: &Paths<'_>, vm_id: &str) -> PathBuf {
    paths.state_dir().join("workspaces").join(vm_id)
}
