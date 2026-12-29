//! [`DiskStore`] — the real-filesystem [`ShareStore`] over a host workspace
//! directory (`std::fs`, no tokio; the share server drives it under its own
//! mutex).
//!
//! Oracle: `sandbox/src/core/http-share.ts` (the `@nephele/adapter-file-system`
//! wiring) + `sandbox/test/share.test.ts` (the exact status codes and the
//! "nothing is written outside the root" property). Structural outcomes map
//! exactly onto the `StoreError` taxonomy `MemStore` already produces, so
//! `ShareFs`'s status mapping is unchanged.
//!
//! # Path model
//!
//! Each [`StorePath`] segment becomes exactly one host path component.
//! Segments are re-validated at this boundary (empty, `.`, `..`, or any
//! `/`/`\`/NUL in a segment → [`StoreError::Forbidden`]): `StorePath`'s
//! segment contract is documented as caller-contract for manually seeded
//! paths, and a real fs adapter must not trust it. After validation the
//! lexical `starts_with` containment check guards the root anchor.
//!
//! # Symlinks (fail-closed, deliberate deviation)
//!
//! Every component — target and ancestors alike — is inspected with
//! [`std::fs::symlink_metadata`] (never [`std::fs::metadata`], which
//! follows). The first symlink in the chain refuses the operation with
//! [`StoreError::Symlink`] (or surfaces as `EntryKind::Symlink` through
//! `stat`, which is how `ShareFs::symlink_blocked` detects it). This is the
//! documented deviation from the source adapter's `followLinks: true`
//! default, which follows in-tree links and can reach outside the workspace
//! root. Recursive delete unlinks descendant symlinks as links (never
//! follows them).
//!
//! Known limits (see crate docs): the legacy buffered `ShareStore::read`
//! materializes whole files (the streaming `open_read` is the wire layer's
//! GET path), metadata-level symlink checks leave a TOCTOU window against
//! concurrent host-side mutation, unexpected I/O errors map to `Forbidden`
//! (the taxonomy has no I/O variant), and Windows path semantics are only
//! covered by `#[cfg(windows)]` tests (a native Windows runner must run
//! them).
//!
//! # MOVE identity and replace semantics (C-03 / M-26)
//!
//! [`ShareStore::same_entry`] is the identity seam the service layer uses to
//! refuse aliased-ancestor MOVEs and to skip the `Overwrite: F` refusal for
//! same-entry destinations. [`DiskStore`] overrides it with real filesystem
//! identity:
//!
//! - **Unix:** `(dev, ino)` from [`std::os::unix::fs::MetadataExt`] over
//!   `symlink_metadata` — hardlink aliases and (on a case-insensitive
//!   volume) case-only spellings of a name resolve to the same entry.
//! - **Windows:** canonical-path identity (H15/C-03) — both host paths are
//!   resolved with [`std::fs::canonicalize`] (Win32
//!   `GetFinalPathNameByHandle`), which reports the STORED on-disk name, so
//!   case-only spellings of one name on default case-INsensitive NTFS
//!   canonicalize to the same path (same entry), while a case-SENSITIVE
//!   directory (WSL / `fsutil`) keeps distinct files distinct. The previous
//!   existence-blind case-fold comparison wrongly folded distinct files
//!   together on case-sensitive volumes, bypassed `Overwrite: F` (412) and
//!   let `MOVEFILE_REPLACE_EXISTING` silently destroy the destination.
//!   `GetFileInformationByHandle` (volume serial + file index) would be the
//!   other option, but its std accessors
//!   (`MetadataExt::volume_serial_number`/`file_index`) are nightly-only and
//!   `windows-sys` calls are `unsafe` — impossible under this crate's
//!   `#![forbid(unsafe_code)]` (RS-07).
//!
//! `move_path` never **pre-deletes** the destination (the old
//! delete-then-rename opened a data-loss window and destroyed the source of
//! a case-only rename on APFS/NTFS):
//!
//! - **Same-entry destination** (case-only rename, hardlink alias): direct
//!   `rename` — no delete, no replace (POSIX no-op for same-inode).
//! - **Distinct existing file:** file→file replace WITHOUT delete-first —
//!   POSIX `rename(2)` (resp. Windows `MoveFileExW` with
//!   `MOVEFILE_REPLACE_EXISTING`, which std's `rename` uses) replaces the
//!   target atomically. Windows first clears the target's read-only
//!   attribute (`set_permissions`), which otherwise fails the rename with
//!   `PermissionDenied` (M-26; deviation from the oracle's
//!   `fsp.rename`, which fails instead).
//! - **Distinct existing collection:** two-phase exchange (Windows cannot
//!   rename over a non-empty directory at all; POSIX `rename` refuses a
//!   non-empty target with `ENOTEMPTY`): (1) `rename(to → tmp)` parks the
//!   old tree, (2) `rename(from → to)` lands the source, (3) the old tree is
//!   deleted. If step 2 fails, step 1 is rolled back (`rename(tmp → to)`)
//!   and the error is reported with both trees intact. The temp name lives
//!   in the reserved [`TMP_PREFIX`] namespace, so a crash mid-exchange
//!   leaves only invisible, boundary-refused litter (the old destination
//!   tree at a `TMP_PREFIX` name), never a half-replaced resource.
//!
//! # Windows share-path hardening (M-26)
//!
//! On `#[cfg(windows)]` the [`DiskStore::host_path`] boundary additionally
//! refuses segments containing `:` (NTFS alternate data streams), segments
//! ending in `.` or ` ` (stripped by Win32 on creation, so the on-disk name
//! would silently differ from the segment), and Windows reserved device
//! names (`CON`/`PRN`/`AUX`/`NUL`/`COM1-9`/`LPT1-9`, with any extension).
//! The reserved [`TMP_PREFIX`] atomic-write namespace is untouched.

use std::ffi::OsStr;
use std::fs::{Metadata, OpenOptions};
use std::io::{ErrorKind, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

// Trait-only imports (safe method calls, no `unsafe` blocks): unix
// `(dev, ino)` identity for `same_entry`, Windows `file_attributes()` for
// reparse-point classification.
#[cfg(unix)]
use std::os::unix::fs::MetadataExt as _;
#[cfg(windows)]
use std::os::windows::fs::MetadataExt as _;

use vb_sharefs::{EntryKind, EntryStat, ShareStore, StoreError, StorePath};

/// Prefix of the temporary files [`DiskStore::atomic_write`] creates for
/// same-directory temp-file + rename publishes. Listings filter entries with
/// this prefix out (interrupted writes can leave litter; it is never a
/// resource). Exported so transport/listing layers can apply the same filter.
pub const TMP_PREFIX: &str = ".vb-sharefs-tmp-";

/// Bounded I/O chunk for file reads/writes (≥64 KiB): the wire layer GETs in
/// chunks via [`ShareStore::open_read`], PUT temp-file writes drain their
/// body in chunks, and the legacy buffered [`ShareStore::read`] never issues
/// one unbounded slurp (H3/W5-F2: the worker must not pin multi-GB buffers
/// for a large workspace file).
pub const DISK_IO_CHUNK_BYTES: usize = 64 * 1024;

/// A [`ShareStore`] over a host workspace directory.
///
/// The root is the anchor: `root` must be an existing directory for the
/// share to serve anything. A missing/irregular root reports every path
/// absent (`None`/`NotFound`); a *symlinked* root reports `Symlink` (the
/// service then 403s everything — fail-closed).
pub struct DiskStore {
    root: PathBuf,
    /// Uniquifies temp-file names within this process (with the pid and a
    /// nanos timestamp across processes).
    tmp_counter: AtomicU64,
}

impl DiskStore {
    /// A store over the host directory `root` (the workspace anchor; see
    /// the type docs for the root contract).
    #[must_use]
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            tmp_counter: AtomicU64::new(0),
        }
    }

    /// The workspace root this store is anchored at.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Map a [`StorePath`] to its host path: validate every segment at the
    /// boundary (traversal/separator/NUL segments and the reserved temp
    /// namespace are refused), join one component per segment, then assert
    /// the containment invariant.
    fn host_path(&self, path: &StorePath) -> Result<PathBuf, StoreError> {
        let mut host = self.root.clone();
        for segment in path.segments() {
            // `\` is a legal filename character on unix (M6/W5-F4: refusing
            // it made such host files invisible/unsyncable — list showed
            // them, stat/append skipped); on Windows it is the path
            // separator and stays refused.
            let backslash_forbidden = cfg!(windows) && segment.contains('\\');
            // M-26 (Windows): the Win32 layer quietly accepts names that
            // change identity on disk — NTFS alternate data streams (`:`),
            // trailing `.`/` ` (stripped on creation, so the on-disk name
            // would silently differ from the segment), and reserved device
            // names (`CON`/`PRN`/`AUX`/`NUL`/`COM1-9`/`LPT1-9`, with any
            // extension). Refusing them keeps the segment contract
            // truthful. The reserved TMP_PREFIX namespace does not collide
            // (`is_windows_reserved_name` keys on the pre-dot base name,
            // which is empty for `.vb-sharefs-tmp-…`).
            let windows_hardening = cfg!(windows)
                && (segment.contains(':')
                    || segment.ends_with('.')
                    || segment.ends_with(' ')
                    || is_windows_reserved_name(segment));
            // TMP_PREFIX is a reserved namespace (W5-F6): atomic-write
            // publish works inside it, and anything there is never a
            // resource. The boundary refuses it for every operation, so
            // hide-or-show is consistent (list already filtered; pointer
            // reads/stat would have disagreed with listing, and unison
            // would delete the invisible files).
            let tmp_reserved = segment.starts_with(TMP_PREFIX);
            if segment.is_empty()
                || segment == "."
                || segment == ".."
                || segment.contains('/')
                || backslash_forbidden
                || windows_hardening
                || tmp_reserved
                || segment.contains('\0')
            {
                return Err(StoreError::Forbidden);
            }
            host = host.join(segment);
        }
        // Defense in depth: validated single-component segments can never
        // escape the root anchor, but assert the invariant anyway.
        if !host.starts_with(&self.root) {
            return Err(StoreError::Forbidden);
        }
        Ok(host)
    }

    /// The entry kind of the root itself. The root is the anchor, not a
    /// resource: only a real directory counts as a collection; a symlinked
    /// root is reported as a symlink (so the service refuses everything);
    /// anything else (missing, regular file, special) is reported absent.
    /// The root is a collection, so it carries no live-property data — but
    /// like any other collection it reports its mtime (H2/W5-F1: the oracle
    /// serves `stats.mtime` for every resource, and the heartbeat/
    /// `dirFastCheck` coherence contract refreshes directory mtimes through
    /// PROPFIND `getlastmodified`).
    fn root_kind(&self) -> Option<EntryStat> {
        match std::fs::symlink_metadata(&self.root) {
            Ok(meta) if meta.is_symlink() || is_reparse_point(&meta) => {
                Some(EntryStat::kind_only(EntryKind::Symlink))
            }
            Ok(meta) if meta.is_dir() => Some(EntryStat {
                kind: EntryKind::Collection,
                size: None,
                mtime: mtime_secs(&meta),
            }),
            _ => None,
        }
    }

    /// Resolve `path` component by component with `symlink_metadata` (never
    /// following links) and classify the target:
    ///
    /// - first symlink in the chain → `Some(Symlink)` (the walk stops there,
    ///   so anything *under* a link is unreachable);
    /// - missing component, or a non-collection ancestor → `None` (exactly
    ///   the source's `stat` ENOTDIR → non-existent);
    /// - final component: directory → `Collection`, regular file → `File`
    ///   (with `size`/`mtime` from the metadata just read), special file →
    ///   `None` (no `EntryKind` representation — fail-closed).
    ///
    /// Live-property data: files carry `size` and `mtime`; collections carry
    /// `mtime` (H2/W5-F1 — the oracle serves `stats.mtime` for every
    /// resource; the `dirFastCheck` coherence contract depends on it) but
    /// never `len`. A mtime before the Unix epoch (or unavailable) reports
    /// `None` — the wire layer then answers `getlastmodified` as a 404
    /// propstat.
    ///
    /// Segment validation errors surface as `Err(Forbidden)`; `stat` maps
    /// them to `None`.
    fn stat_walk(&self, path: &StorePath) -> Result<Option<EntryStat>, StoreError> {
        if path.is_root() {
            return Ok(self.root_kind());
        }
        // Boundary validation (return value unused: the walk below re-joins
        // the same validated components).
        self.host_path(path)?;
        let segments = path.segments();
        let mut current = self.root.clone();
        for (index, segment) in segments.iter().enumerate() {
            current = current.join(segment);
            let meta: Metadata = match std::fs::symlink_metadata(&current) {
                Ok(meta) => meta,
                Err(err)
                    if matches!(
                        err.kind(),
                        ErrorKind::NotFound | ErrorKind::NotADirectory
                    ) =>
                {
                    return Ok(None)
                }
                Err(_) => return Err(StoreError::Forbidden),
            };
            if meta.is_symlink() || is_reparse_point(&meta) {
                // C-04: Windows directory junctions are dir-kind reparse
                // points (not file-type symlinks) — classified as symlinks
                // so the walk stops here, fail-closed like any other link.
                return Ok(Some(EntryStat::kind_only(EntryKind::Symlink)));
            }
            if index + 1 == segments.len() {
                return Ok(if meta.is_dir() {
                    Some(EntryStat {
                        kind: EntryKind::Collection,
                        size: None,
                        mtime: mtime_secs(&meta),
                    })
                } else if meta.is_file() {
                    Some(EntryStat {
                        kind: EntryKind::File,
                        size: Some(meta.len()),
                        mtime: mtime_secs(&meta),
                    })
                } else {
                    None
                });
            }
            if !meta.is_dir() {
                // Non-collection ancestors make descendants non-existent.
                return Ok(None);
            }
        }
        Ok(None) // unreachable: segments is non-empty here
    }

    /// Same-directory temp file + rename publish (the oracle's
    /// `writeFileAtomic` guarantee level: atomic visibility, no `fsync`).
    /// The body is drained into the temp file in bounded
    /// [`DISK_IO_CHUNK_BYTES`] chunks (never one unbounded write); the file
    /// handle is dropped before the rename so Windows can replace the
    /// target. On failure the temp file is removed.
    fn atomic_write(&mut self, host: &Path, contents: &[u8]) -> Result<(), StoreError> {
        let parent = host.parent().expect("non-root host paths have a parent");
        let name = host.file_name().and_then(OsStr::to_str).unwrap_or("file");
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|since| since.as_nanos())
            .unwrap_or(0);
        let seq = self.tmp_counter.fetch_add(1, Ordering::SeqCst);
        let tmp = parent.join(format!("{TMP_PREFIX}{name}-{nanos}-{seq}"));
        let result = (|| -> Result<(), StoreError> {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)
                .map_err(|_| StoreError::Forbidden)?;
            for chunk in contents.chunks(DISK_IO_CHUNK_BYTES) {
                file.write_all(chunk).map_err(|_| StoreError::Forbidden)?;
            }
            drop(file);
            #[cfg(windows)]
            clear_readonly_if_present(host)?;
            std::fs::rename(&tmp, host).map_err(|_| StoreError::Forbidden)
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
    }

    /// Remove `host` and every descendant. Symlink descendants are unlinked
    /// as links (never followed); directories are removed only once empty.
    ///
    /// Iterative by explicit stack (M5/W5-F3): recursive DELETE over a deep
    /// MKCOL tree would overflow the stack; the walk keeps pending paths in
    /// a heap stack and removes directories post-order (children before
    /// parents), so `remove_dir` only ever sees empty directories.
    fn remove_tree(&self, host: &Path) -> Result<(), StoreError> {
        let mut stack: Vec<PathBuf> = vec![host.to_path_buf()];
        let mut dirs: Vec<PathBuf> = Vec::new();
        while let Some(path) = stack.pop() {
            match std::fs::symlink_metadata(&path) {
                Err(err) if err.kind() == ErrorKind::NotFound => return Err(StoreError::NotFound),
                Err(_) => return Err(StoreError::Forbidden),
                Ok(meta) if meta.is_symlink() || is_reparse_point(&meta) => {
                    // Unlink the link itself, never follow it (C-04):
                    // `read_dir` on a dir-kind link would have walked INTO the
                    // target and deleted its contents.
                    remove_link(&meta, &path)?;
                }
                Ok(meta) if meta.is_dir() => {
                    let entries = std::fs::read_dir(&path).map_err(|_| StoreError::Forbidden)?;
                    dirs.push(path);
                    for entry in entries {
                        let entry = entry.map_err(|_| StoreError::Forbidden)?;
                        stack.push(entry.path());
                    }
                }
                Ok(_) => remove_file_lenient(&path)?,
            }
        }
        // Post-order: children were discovered after their parent, so the
        // reversed push order removes innermost directories first.
        for dir in dirs.iter().rev() {
            std::fs::remove_dir(dir).map_err(|_| StoreError::Forbidden)?;
        }
        Ok(())
    }

    /// Two-phase replace of a distinct existing destination (C-03/M-26):
    ///
    /// 1. `rename(to → tmp)` parks the old destination at a `TMP_PREFIX`
    ///    name in the same directory;
    /// 2. `rename(from → to)` lands the source — on failure step 1 is
    ///    rolled back (`rename(tmp → to)`) and the error reported with both
    ///    trees intact;
    /// 3. the parked tree is deleted. A failure here still returns `Ok`:
    ///    the replace is complete and the leftover is invisible
    ///    `TMP_PREFIX` litter (never a resource, filtered from listings,
    ///    refused at the boundary).
    ///
    /// Windows cannot rename over a non-empty directory at all; POSIX
    /// `rename` refuses a non-empty target with `ENOTEMPTY` — hence the
    /// exchange instead of a plain rename. A crash mid-exchange leaves the
    /// source at `from` and the old destination parked (steps 1-2) or the
    /// replace complete with parked litter (step 3): never a
    /// half-replaced resource, never data loss.
    fn exchange_dirs(&self, host_from: &Path, host_to: &Path) -> Result<(), StoreError> {
        let parent = host_to.parent().expect("non-root host paths have a parent");
        let name = host_to.file_name().and_then(OsStr::to_str).unwrap_or("dir");
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|since| since.as_nanos())
            .unwrap_or(0);
        let seq = self.tmp_counter.fetch_add(1, Ordering::SeqCst);
        let tmp = parent.join(format!("{TMP_PREFIX}{name}-{nanos}-{seq}"));
        std::fs::rename(host_to, &tmp).map_err(rename_error)?;
        if let Err(err) = std::fs::rename(host_from, host_to) {
            // The source could not land: restore the parked destination.
            let _ = std::fs::rename(&tmp, host_to);
            return Err(rename_error(err));
        }
        match self.remove_tree(&tmp) {
            Ok(()) => Ok(()),
            // Invisible litter: the replace is done; nothing is surfaced.
            Err(_) => Ok(()),
        }
    }
}

/// The entry's modification time as whole seconds since the Unix epoch;
/// `None` when the platform does not expose it or the time predates the epoch
/// (the wire layer then answers `getlastmodified` as a 404 propstat).
fn mtime_secs(meta: &Metadata) -> Option<u64> {
    meta.modified()
        .ok()
        .and_then(|mtime| mtime.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|since| since.as_secs())
}

/// `remove_file` tolerating an already-gone target (races during recursion).
/// Windows additionally clears a read-only attribute first (H14/M-26):
/// `DeleteFileW` refuses a read-only file with `AccessDenied`, so a WebDAV
/// DELETE of a read-only file (or a tree containing one) would otherwise
/// 403. The clear is best-effort here — a link-kind entry is refused by the
/// (now link-safe) clear and `remove_file` below still unlinks the link
/// itself; any real failure surfaces through `remove_file`.
fn remove_file_lenient(host: &Path) -> Result<(), StoreError> {
    #[cfg(windows)]
    {
        let _ = clear_readonly_if_present(host);
    }
    match std::fs::remove_file(host) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(_) => Err(StoreError::Forbidden),
    }
}

/// Unlink a symlink/reparse-point entry as a LINK, never following it
/// (C-04). Kind is decided on the link's OWN metadata, not the followed
/// target — and that is the trap: `symlink_metadata().is_dir()` is always
/// `false` for a symlink (std reports the link's type, mutually exclusive
/// with `is_symlink`), so a DIRECTORY symlink would be misrouted to
/// `remove_file`, whose `DeleteFileW` cannot remove a directory link. The
/// Windows primitives:
///
/// - directory symlink (`FileTypeExt::is_symlink_dir`): `remove_dir` —
///   RemoveDirectoryW unlinks the link itself, target contents irrelevant;
/// - directory junction / mount point and every other dir-kind reparse point
///   (`is_dir()` true, not a symlink tag): `remove_dir` — RemoveDirectoryW
///   unlinks the reparse point directly regardless of the target's
///   contents, and fails closed on a real NON-EMPTY directory (H13/C-04).
///   The previous `remove_dir_all` here was a misdiagnosis predating
///   `1f3b5bd` (dir links misrouted to `remove_file`): `remove_dir_all` is
///   a RECURSIVE delete, so any dir-kind reparse point that is not a plain
///   link — OneDrive Cloud Files placeholder, ProjFS root, WSL dir — would
///   have its TARGET contents deleted;
/// - file-kind links: `remove_file` (DeleteFileW / unlink).
///
/// Off Windows a symlink's `is_dir()` is likewise false, so every link goes
/// through `remove_file_lenient` (unix `unlink(2)` removes directory
/// symlinks too) — unchanged behaviour.
fn remove_link(meta: &Metadata, host: &Path) -> Result<(), StoreError> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileTypeExt;
        // Directory symlink: RemoveDirectoryW unlinks the link itself,
        // target contents irrelevant — never `remove_file` (DeleteFileW
        // cannot remove a directory link; `symlink_metadata().is_dir()` is
        // `false` here because std reports the LINK's own type).
        if meta.file_type().is_symlink_dir() {
            return std::fs::remove_dir(host).map_err(|_| StoreError::Forbidden);
        }
    }
    if meta.is_dir() {
        // Directory junction / mount point or any other dir-kind reparse
        // point (not a symlink tag): `remove_dir` — RemoveDirectoryW
        // unlinks the reparse point itself without ever enumerating the
        // target, so a NON-EMPTY target is no obstacle (H13). Never
        // `remove_dir_all`: it recurses, and a non-link reparse dir (cloud
        // placeholder / ProjFS) would lose its real contents (C-04).
        std::fs::remove_dir(host).map_err(|_| StoreError::Forbidden)
    } else {
        remove_file_lenient(host)
    }
}

/// Windows reparse-point classification (C-04): `FILE_ATTRIBUTE_REPARSE_POINT`
/// (0x0400) marks every link kind NTFS exposes — symlinks, directory
/// junctions and mount points. Rust's `Metadata::is_symlink` only sees the
/// symlink tag, so directory junctions would otherwise be walked as real
/// directories (`read_dir` follows them!). Always `false` off Windows
/// (symlinks there are caught by `is_symlink`).
#[inline]
fn is_reparse_point(meta: &Metadata) -> bool {
    #[cfg(windows)]
    {
        meta.file_attributes() & 0x0400 != 0
    }
    #[cfg(not(windows))]
    {
        let _ = meta;
        false
    }
}

/// Windows reserved device names (M-26): `CON`, `PRN`, `AUX`, `NUL`,
/// `COM1`-`COM9`, `LPT1`-`LPT9` — with **any** extension (Win32 resolves the
/// device behind the extension too). Case-insensitive. Never true on the
/// `TMP_PREFIX` namespace (its pre-dot base name is empty). Off Windows it
/// is only ever consulted behind the `cfg!(windows)` short-circuit in
/// [`DiskStore::host_path`], so it never refuses a legal unix name.
fn is_windows_reserved_name(segment: &str) -> bool {
    // H14: Win32 strips trailing spaces from the base name before matching
    // device names, so "CON .txt" resolves to CON — trim them here too
    // (a segment ending in ' ' is already refused separately by host_path).
    let base = segment
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end_matches(' ');
    let upper = base.to_ascii_uppercase();
    matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (upper.len() == 4
            && (upper.starts_with("COM") || upper.starts_with("LPT"))
            && upper.as_bytes()[3].is_ascii_digit()
            && upper.as_bytes()[3] != b'0')
}

/// Windows: clear a file's read-only attribute so a delete or rename
/// (atomic replace) can land (M-26/H14; deviation from the oracle's
/// `fsp.rename`, which fails over a read-only target). Off Windows a
/// file's read-only mode does not block rename-over or unlink — no-op.
/// Clippy's `permissions_set_readonly_false` is allowed: its rationale is
/// unix-only (mode rewritten world-writable), while here — `cfg(windows)`
/// — clearing FILE_ATTRIBUTE_READONLY is exactly the desired Windows
/// primitive (hosted windows clippy run `52464963419`).
///
/// H14: the attribute probe uses [`std::fs::symlink_metadata`], never
/// [`std::fs::metadata`] — the latter FOLLOWS symlinks and reparse points,
/// so a link inside the root could have its (outside) target's read-only
/// attribute flipped, violating the module's never-follow contract. A
/// link-kind target is refused with [`StoreError::Symlink`] (callers that
/// legitimately unlink links ignore the error; the delete paths have
/// already classified the entry via `stat_walk`).
#[cfg(windows)]
#[allow(clippy::permissions_set_readonly_false)]
fn clear_readonly_if_present(host: &Path) -> Result<(), StoreError> {
    let meta = match std::fs::symlink_metadata(host) {
        Ok(meta) => meta,
        // Vanished between the caller's stat and here (concurrent host-side
        // mutation): nothing to clear, the caller's delete/rename reports it.
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err(StoreError::Forbidden),
    };
    if meta.is_symlink() || is_reparse_point(&meta) {
        return Err(StoreError::Symlink);
    }
    if meta.permissions().readonly() {
        let mut permissions = meta.permissions();
        permissions.set_readonly(false);
        std::fs::set_permissions(host, permissions).map_err(|_| StoreError::Forbidden)?;
    }
    Ok(())
}

/// Map a `rename(2)` failure onto the `StoreError` taxonomy (shared by the
/// plain-move and exchange paths).
fn rename_error(err: std::io::Error) -> StoreError {
    match err.kind() {
        ErrorKind::NotFound => StoreError::NotFound,
        ErrorKind::NotADirectory => StoreError::ParentNotCollection,
        _ => StoreError::Forbidden,
    }
}

impl ShareStore for DiskStore {
    fn stat(&self, path: &StorePath) -> Option<EntryStat> {
        // Total: validation failures (Err) surface as "absent" (None).
        self.stat_walk(path).ok().flatten()
    }

    fn read(&self, path: &StorePath) -> Result<Vec<u8>, StoreError> {
        match self.stat_walk(path)?.map(|stat| stat.kind) {
            None => Err(StoreError::NotFound),
            Some(EntryKind::Collection) => Err(StoreError::WrongKind),
            Some(EntryKind::Symlink) => Err(StoreError::Symlink),
            Some(EntryKind::File) => {
                let host = self.host_path(path)?;
                // Buffered by trait contract (Vec<u8>); reads happen in
                // bounded chunks so no single slurp pins one huge buffer.
                // The wire layer's GET path never calls this — it streams
                // via open_read (H3).
                let mut file = std::fs::File::open(&host).map_err(|_| StoreError::Forbidden)?;
                let mut out = Vec::new();
                let mut chunk = [0u8; DISK_IO_CHUNK_BYTES];
                loop {
                    let n = file.read(&mut chunk).map_err(|_| StoreError::Forbidden)?;
                    if n == 0 {
                        break;
                    }
                    out.extend_from_slice(&chunk[..n]);
                }
                Ok(out)
            }
        }
    }

    /// Streaming reads (H3): the wire layer's GET path drains the open file
    /// in bounded chunks instead of materializing it whole. The stat-walk
    /// (symlink containment) runs before the file is opened, exactly as in
    /// [`Self::read`].
    fn open_read(&self, path: &StorePath) -> Result<Box<dyn std::io::Read + Send>, StoreError> {
        match self.stat_walk(path)?.map(|stat| stat.kind) {
            None => Err(StoreError::NotFound),
            Some(EntryKind::Collection) => Err(StoreError::WrongKind),
            Some(EntryKind::Symlink) => Err(StoreError::Symlink),
            Some(EntryKind::File) => {
                let host = self.host_path(path)?;
                let file = std::fs::File::open(&host).map_err(|_| StoreError::Forbidden)?;
                Ok(Box::new(file))
            }
        }
    }

    fn write_file(&mut self, path: &StorePath, contents: &[u8]) -> Result<(), StoreError> {
        if path.is_root() {
            return Err(StoreError::Forbidden);
        }
        let host = self.host_path(path)?;
        match self.stat_walk(&path.parent().expect("non-root has a parent"))?.map(|stat| stat.kind) {
            None => return Err(StoreError::ParentMissing),
            Some(EntryKind::Collection) => {}
            // File or Symlink parent is never a collection (MemStore parity).
            Some(_) => return Err(StoreError::ParentNotCollection),
        }
        match self.stat_walk(path)?.map(|stat| stat.kind) {
            Some(EntryKind::Collection) => return Err(StoreError::WrongKind),
            Some(EntryKind::Symlink) => return Err(StoreError::Symlink),
            Some(EntryKind::File) | None => {}
        }
        self.atomic_write(&host, contents)
    }

    fn mkcol(&mut self, path: &StorePath) -> Result<(), StoreError> {
        if path.is_root() {
            // The root already exists (MemStore parity: defensive "occupied";
            // the service answers 403 for MKCOL `/` before this).
            return Err(StoreError::Exists);
        }
        let host = self.host_path(path)?;
        match self.stat_walk(&path.parent().expect("non-root has a parent"))?.map(|stat| stat.kind) {
            None => return Err(StoreError::ParentMissing),
            Some(EntryKind::Collection) => {}
            Some(_) => return Err(StoreError::ParentNotCollection),
        }
        if self.stat_walk(path)?.is_some() {
            return Err(StoreError::Exists);
        }
        match std::fs::create_dir(&host) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == ErrorKind::AlreadyExists => Err(StoreError::Exists),
            Err(err) if err.kind() == ErrorKind::NotFound => Err(StoreError::ParentMissing),
            Err(err) if err.kind() == ErrorKind::NotADirectory => {
                Err(StoreError::ParentNotCollection)
            }
            Err(_) => Err(StoreError::Forbidden),
        }
    }

    fn delete(&mut self, path: &StorePath) -> Result<(), StoreError> {
        if path.is_root() {
            return Err(StoreError::Forbidden);
        }
        let host = self.host_path(path)?;
        match self.stat_walk(path)?.map(|stat| stat.kind) {
            None => Err(StoreError::NotFound),
            // The link itself is refused (the service 403s earlier — belt and
            // braces); ancestor symlinks already stopped the walk at the link.
            Some(EntryKind::Symlink) => Err(StoreError::Symlink),
            Some(EntryKind::Collection) => self.remove_tree(&host),
            Some(EntryKind::File) => {
                // H14/M-26: Windows `DeleteFileW` refuses a read-only file
                // (AccessDenied → 403); clear the attribute first. The
                // entry is already classified as a real file by stat_walk.
                #[cfg(windows)]
                clear_readonly_if_present(&host)?;
                match std::fs::remove_file(&host) {
                    Ok(()) => Ok(()),
                    Err(err) if err.kind() == ErrorKind::NotFound => Err(StoreError::NotFound),
                    Err(_) => Err(StoreError::Forbidden),
                }
            }
        }
    }

    /// Real rename(2) over the workspace: `std::fs::rename` moves files and
    /// whole directory trees in one operation (same-filesystem by
    /// construction — everything lives under `root`).
    ///
    /// MOVE never **pre-deletes** the destination (the old
    /// delete-then-rename order destroyed the source of a case-only rename
    /// on APFS/NTFS and opened a data-loss window between delete and
    /// rename; see the module docs):
    ///
    /// - same-entry destination (case-only spelling on a case-insensitive
    ///   volume, hardlink alias — [`Self::same_entry`] identity): direct
    ///   rename, no delete, no replace;
    /// - distinct existing file: file→file replace without delete-first —
    ///   POSIX `rename(2)` (resp. Windows `MoveFileExW` with
    ///   `MOVEFILE_REPLACE_EXISTING`, which std's `rename` uses) replaces
    ///   the target atomically; Windows first clears the target's read-only
    ///   attribute;
    /// - distinct existing collection (or a file destination of a tree
    ///   source): two-phase exchange (see [`Self::exchange_dirs`]).
    fn move_path(&mut self, from: &StorePath, to: &StorePath) -> Result<(), StoreError> {
        if from.is_root() || to.is_root() {
            return Err(StoreError::Forbidden);
        }
        let host_from = self.host_path(from)?;
        let host_to = self.host_path(to)?;
        let from_kind = match self.stat_walk(from)?.map(|stat| stat.kind) {
            None => return Err(StoreError::NotFound),
            Some(EntryKind::Symlink) => return Err(StoreError::Symlink),
            Some(kind) => kind,
        };
        match self.stat_walk(&to.parent().expect("non-root has parent"))?.map(|stat| stat.kind) {
            None => return Err(StoreError::ParentMissing),
            Some(EntryKind::Collection) => {}
            Some(EntryKind::File | EntryKind::Symlink) => {
                return Err(StoreError::ParentNotCollection);
            }
        }
        // A subtree can never be moved onto itself or into its own ancestor
        // or descendant (the service 400s/403s these first; belt and braces —
        // and it keeps the destination-replace below from ever eating the
        // source).
        if to.segments().starts_with(from.segments())
            || from.segments().starts_with(to.segments())
        {
            return Err(StoreError::Forbidden);
        }
        // C-03 identity: same-entry destinations rename directly. The old
        // pre-delete would have destroyed the source (on APFS/NTFS the two
        // spellings ARE the same entry); a plain rename is a no-op for
        // identical paths and a pure name change for aliases.
        if self.same_entry(from, to)? {
            return std::fs::rename(&host_from, &host_to).map_err(rename_error);
        }
        match self.stat_walk(to)?.map(|stat| stat.kind) {
            Some(EntryKind::Symlink) => Err(StoreError::Symlink),
            // file→file: atomic replace with no delete-first; Windows
            // clears a read-only target (M-26).
            Some(EntryKind::File) if from_kind == EntryKind::File => {
                #[cfg(windows)]
                clear_readonly_if_present(&host_to)?;
                std::fs::rename(&host_from, &host_to).map_err(rename_error)
            }
            // Collection destination (or a tree source over a file): the
            // exchange never pre-deletes — the old destination is parked,
            // the source lands, the park is deleted.
            Some(EntryKind::File | EntryKind::Collection) => {
                self.exchange_dirs(&host_from, &host_to)
            }
            None => std::fs::rename(&host_from, &host_to).map_err(rename_error),
        }
    }

    /// C-03 identity seam: `true` when `from` and `to` resolve to the same
    /// filesystem entry.
    ///
    /// - **Unix:** `(dev, ino)` over `symlink_metadata` — hardlink aliases
    ///   and (on a case-insensitive volume) case-only spellings of a name
    ///   resolve together. A missing path can never be the same entry as
    ///   anything (the service asks about not-yet-existing destinations).
    /// - **Windows:** canonical-path identity via [`std::fs::canonicalize`]
    ///   (see the module docs, H15/C-03): stored-name casing resolves
    ///   case-only spellings on case-INsensitive NTFS and keeps distinct
    ///   files distinct on case-sensitive directories. A link on either side
    ///   reports `false` (the caller's stat-walk surfaces the refusal).
    fn same_entry(&self, from: &StorePath, to: &StorePath) -> Result<bool, StoreError> {
        #[cfg(unix)]
        {
            let host_from = self.host_path(from)?;
            let host_to = self.host_path(to)?;
            match (
                std::fs::symlink_metadata(&host_from),
                std::fs::symlink_metadata(&host_to),
            ) {
                (Ok(meta_from), Ok(meta_to)) => {
                    Ok(meta_from.dev() == meta_to.dev() && meta_from.ino() == meta_to.ino())
                }
                // Either side absent → distinct entries (a missing path has
                // no identity to collide with).
                _ => Ok(false),
            }
        }
        #[cfg(windows)]
        {
            let host_from = self.host_path(from)?;
            let host_to = self.host_path(to)?;
            // Fail closed on link kinds on either side: report "distinct"
            // and let the caller's stat-walk surface StoreError::Symlink
            // (canonicalize would resolve THROUGH the link).
            for host in [&host_from, &host_to] {
                if std::fs::symlink_metadata(host)
                    .is_ok_and(|meta| meta.is_symlink() || is_reparse_point(&meta))
                {
                    return Ok(false);
                }
            }
            // H15/C-03: real NTFS identity without unsafe FFI — the
            // canonical path (GetFinalPathNameByHandle) reports the STORED
            // on-disk name, so case-only spellings of one name on default
            // case-INsensitive NTFS canonicalize identically (same entry),
            // while a case-SENSITIVE directory (WSL / fsutil) keeps two
            // distinct files distinct. The old existence-blind fold
            // comparison folded them together, bypassed `Overwrite: F`
            // (412) and let MOVEFILE_REPLACE_EXISTING silently destroy the
            // distinct destination file.
            match (
                std::fs::canonicalize(&host_from),
                std::fs::canonicalize(&host_to),
            ) {
                (Ok(a), Ok(b)) => Ok(a == b),
                // Either side absent → distinct entries (a missing path has
                // no identity to collide with).
                _ => Ok(false),
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            Ok(from == to)
        }
    }

    fn list(&self, path: &StorePath) -> Result<Vec<StorePath>, StoreError> {
        match self.stat_walk(path)?.map(|stat| stat.kind) {
            None => return Err(StoreError::NotFound),
            Some(EntryKind::File | EntryKind::Symlink) => return Err(StoreError::WrongKind),
            Some(EntryKind::Collection) => {}
        }
        let host = self.host_path(path)?;
        let entries = std::fs::read_dir(&host).map_err(|_| StoreError::Forbidden)?;
        let mut names: Vec<String> = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|_| StoreError::Forbidden)?;
            let name = match entry.file_name().into_string() {
                Ok(name) => name,
                // Non-UTF-8 names cannot be represented as StorePath
                // segments (String) — skipped fail-closed (crate-docs gap).
                Err(_) => continue,
            };
            if name.starts_with(TMP_PREFIX) {
                // Interrupted atomic-write litter, never a resource.
                continue;
            }
            names.push(name);
        }
        // Deterministic order: byte-wise name order (StorePath's Ord is
        // segment-wise; all children share the same parent).
        names.sort();
        Ok(names.into_iter().map(|name| path.child(&name)).collect())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicU64;

    use super::*;
    use vb_sharefs::BodyClass;

    fn sp(parts: &[&str]) -> StorePath {
        StorePath::from_segments(parts.iter().map(|s| (*s).to_string()).collect())
    }

    /// A unique temp dir removed on drop (test hygiene: the suite never
    /// litters `/tmp`, even on failure).
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "vb-share-fs-{tag}-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::SeqCst)
            ));
            std::fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn crud_round_trip() {
        let tmp = TempDir::new("crud");
        let mut store = DiskStore::new(tmp.path().to_path_buf());
        let root = StorePath::root();
        assert_eq!(store.kind(&root), Some(EntryKind::Collection));

        assert!(store.mkcol(&sp(&["docs"])).is_ok());
        assert_eq!(store.kind(&sp(&["docs"])), Some(EntryKind::Collection));
        assert!(store.write_file(&sp(&["docs", "a.txt"]), b"hello").is_ok());
        assert_eq!(store.kind(&sp(&["docs", "a.txt"])), Some(EntryKind::File));
        assert_eq!(store.read(&sp(&["docs", "a.txt"])).unwrap(), b"hello");
        assert_eq!(store.list(&root), Ok(vec![sp(&["docs"])]));
        assert_eq!(
            store.list(&sp(&["docs"])),
            Ok(vec![sp(&["docs", "a.txt"])])
        );

        // Overwrite replaces in place (201-vs-204 status selection is the
        // service's stat-first job; the store just overwrites).
        assert!(store.write_file(&sp(&["docs", "a.txt"]), b"v2").is_ok());
        assert_eq!(store.read(&sp(&["docs", "a.txt"])).unwrap(), b"v2");

        // Atomic writes leave no temp litter behind.
        let dir_entries: Vec<String> = std::fs::read_dir(tmp.path().join("docs"))
            .expect("read_dir")
            .map(|e| e.expect("entry").file_name().into_string().expect("utf8"))
            .collect();
        assert_eq!(dir_entries, vec!["a.txt".to_string()]);

        assert!(store.delete(&sp(&["docs", "a.txt"])).is_ok());
        assert_eq!(store.kind(&sp(&["docs", "a.txt"])), None);
        assert!(store.delete(&sp(&["docs"])).is_ok());
        assert_eq!(store.kind(&sp(&["docs"])), None);
        assert_eq!(store.delete(&sp(&["docs"])), Err(StoreError::NotFound));

        // The root persists untouched.
        assert_eq!(store.kind(&root), Some(EntryKind::Collection));
        assert_eq!(store.list(&root), Ok(vec![]));
    }

    #[test]
    fn stat_reports_size_and_mtime_for_files() {
        use std::fs::File;
        use std::time::{Duration, UNIX_EPOCH};

        let tmp = TempDir::new("stat");
        let mut store = DiskStore::new(tmp.path().to_path_buf());
        let path = sp(&["timed.txt"]);
        store.write_file(&path, b"hello world").expect("write");

        // Pin the mtime to a known value (std's FileTimes, no external crate).
        let known_mtime: u64 = 1_769_430_000;
        let file = File::options()
            .write(true)
            .open(tmp.path().join("timed.txt"))
            .expect("open");
        file.set_times(
            std::fs::FileTimes::new()
                .set_modified(UNIX_EPOCH + Duration::from_secs(known_mtime)),
        )
        .expect("set_times");
        drop(file);

        assert_eq!(
            store.stat(&path),
            Some(EntryStat {
                kind: EntryKind::File,
                size: Some(11),
                mtime: Some(known_mtime),
            })
        );

        // Collections carry their mtime (H2/W5-F1: the oracle serves
        // `stats.mtime` for every resource — the heartbeat/dirFastCheck
        // coherence contract refreshes directory mtimes through PROPFIND)
        // but never a size.
        store.mkcol(&sp(&["dir"])).expect("mkcol");
        let dir_stat = store.stat(&sp(&["dir"])).expect("dir stat");
        assert_eq!(dir_stat.kind, EntryKind::Collection);
        assert_eq!(dir_stat.size, None);
        assert!(
            dir_stat.mtime.is_some(),
            "collections report their mtime (H2), got {dir_stat:?}"
        );
        let root_stat = store.stat(&StorePath::root()).expect("root stat");
        assert_eq!(root_stat.kind, EntryKind::Collection);
        assert!(
            root_stat.mtime.is_some(),
            "the root collection reports its mtime (H2), got {root_stat:?}"
        );
    }

    #[test]
    fn delete_deep_tree_is_iterative_and_completes() {
        // M5/W5-F3: recursive DELETE walked one stack frame per directory
        // level (deep MKCOL trees → stack overflow → worker abort). The
        // explicit-stack walk removes ~1900 levels (single-char names; Linux
        // PATH_MAX bounds deeper on-disk trees) in bounded stack, post-order.
        //
        // macOS PATH_MAX (1024) bounds the CREATED tree: 1900 levels of 2
        // bytes each (`d/`) exceeds it (ENAMETOOLONG at mkdir), so macOS
        // keeps the deepest tree its filesystem permits — ~440 levels is
        // still far beyond any recursion budget that could overflow pre-fix.
        const DEPTH: usize = if cfg!(target_os = "macos") { 440 } else { 1900 };
        let tmp = TempDir::new("deep-tree");
        let mut path = tmp.path().to_path_buf();
        for _ in 0..DEPTH {
            path = path.join("d");
        }
        std::fs::create_dir_all(&path).expect("create deep tree");
        std::fs::write(path.join("deepest.txt"), b"bottom").expect("deepest file");

        let mut store = DiskStore::new(tmp.path().to_path_buf());
        let top = StorePath::from_segments(vec!["d".to_string()]);
        assert!(store.delete(&top).is_ok(), "1900-level DELETE completes");
        assert_eq!(store.kind(&top), None);
        assert_eq!(store.list(&StorePath::root()), Ok(vec![]));
    }

    #[test]
    fn root_operations_are_protected() {
        let tmp = TempDir::new("root");
        let mut store = DiskStore::new(tmp.path().to_path_buf());
        let root = StorePath::root();
        assert_eq!(store.kind(&root), Some(EntryKind::Collection));
        assert_eq!(store.list(&root), Ok(vec![]));
        assert_eq!(store.write_file(&root, b"x"), Err(StoreError::Forbidden));
        assert_eq!(store.mkcol(&root), Err(StoreError::Exists));
        assert_eq!(store.delete(&root), Err(StoreError::Forbidden));
    }

    #[test]
    fn missing_parent_is_parent_missing_and_file_parent_is_not_collection() {
        let tmp = TempDir::new("parents");
        let mut store = DiskStore::new(tmp.path().to_path_buf());
        assert_eq!(
            store.write_file(&sp(&["no", "such.txt"]), b"x"),
            Err(StoreError::ParentMissing)
        );
        assert_eq!(
            store.mkcol(&sp(&["no", "such"])),
            Err(StoreError::ParentMissing)
        );
        store.write_file(&sp(&["f"]), b"x").expect("seed file");
        assert_eq!(
            store.write_file(&sp(&["f", "x"]), b"x"),
            Err(StoreError::ParentNotCollection)
        );
        assert_eq!(
            store.mkcol(&sp(&["f", "x"])),
            Err(StoreError::ParentNotCollection)
        );
        // Non-collection ancestors make descendants non-existent (ENOTDIR parity).
        assert_eq!(store.kind(&sp(&["f", "x"])), None);
        assert_eq!(store.read(&sp(&["f", "x"])), Err(StoreError::NotFound));
    }

    #[test]
    fn wrong_kind_operations_are_typed() {
        let tmp = TempDir::new("wrong-kind");
        let mut store = DiskStore::new(tmp.path().to_path_buf());
        store.mkcol(&sp(&["dir"])).expect("mkcol");
        store.write_file(&sp(&["file.txt"]), b"x").expect("write");
        assert_eq!(store.read(&sp(&["dir"])), Err(StoreError::WrongKind));
        assert_eq!(store.write_file(&sp(&["dir"]), b"x"), Err(StoreError::WrongKind));
        assert_eq!(store.list(&sp(&["file.txt"])), Err(StoreError::WrongKind));
        assert_eq!(store.read(&sp(&["missing.txt"])), Err(StoreError::NotFound));
        assert_eq!(store.kind(&sp(&["missing.txt"])), None);
        assert_eq!(store.list(&sp(&["missing"])), Err(StoreError::NotFound));
    }

    #[cfg(unix)]
    #[test]
    fn symlink_escape_is_refused_and_nothing_leaves_the_root() {
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new("symlink");
        let outside = TempDir::new("symlink-target");
        std::fs::write(outside.path().join("secret.txt"), b"crown jewels")
            .expect("seed outside");
        symlink(outside.path(), tmp.path().join("link")).expect("symlink");
        symlink(tmp.path().join("nowhere"), tmp.path().join("dangling"))
            .expect("dangling symlink");

        let mut store = DiskStore::new(tmp.path().to_path_buf());
        // The link (and anything under it) reports as a symlink; the walk
        // stops at the link, so it is never followed.
        assert_eq!(store.kind(&sp(&["link"])), Some(EntryKind::Symlink));
        assert_eq!(
            store.kind(&sp(&["link", "secret.txt"])),
            Some(EntryKind::Symlink)
        );
        assert_eq!(store.kind(&sp(&["dangling"])), Some(EntryKind::Symlink));

        // Every operation on or through the link is refused.
        assert_eq!(
            store.read(&sp(&["link", "secret.txt"])),
            Err(StoreError::Symlink)
        );
        assert_eq!(store.read(&sp(&["dangling"])), Err(StoreError::Symlink));
        assert_eq!(
            store.write_file(&sp(&["link", "new.txt"]), b"x"),
            Err(StoreError::ParentNotCollection)
        );
        assert_eq!(
            store.mkcol(&sp(&["link", "newdir"])),
            Err(StoreError::ParentNotCollection)
        );
        assert_eq!(store.delete(&sp(&["link"])), Err(StoreError::Symlink));
        assert_eq!(
            store.delete(&sp(&["link", "secret.txt"])),
            Err(StoreError::Symlink)
        );
        assert_eq!(store.list(&sp(&["link"])), Err(StoreError::WrongKind));

        // Confinement: the outside target is untouched and the link itself
        // still exists as a link (never resolved, never deleted).
        assert_eq!(
            std::fs::read(outside.path().join("secret.txt")).expect("read"),
            b"crown jewels"
        );
        assert_eq!(std::fs::read_dir(outside.path()).expect("read_dir").count(), 1);
        assert!(tmp.path().join("link").symlink_metadata().expect("meta").is_symlink());
    }

    #[test]
    fn delete_collection_is_recursive() {
        let tmp = TempDir::new("recursive");
        let mut store = DiskStore::new(tmp.path().to_path_buf());
        store.mkcol(&sp(&["a"])).expect("mkcol a");
        store.mkcol(&sp(&["a", "b"])).expect("mkcol b");
        store.write_file(&sp(&["a", "b", "c.txt"]), b"c").expect("c");
        store.write_file(&sp(&["a", "b", "d.txt"]), b"d").expect("d");
        store.write_file(&sp(&["a", "e.txt"]), b"e").expect("e");
        store.write_file(&sp(&["top.txt"]), b"t").expect("top");

        assert!(store.delete(&sp(&["a"])).is_ok());
        assert_eq!(store.kind(&sp(&["a"])), None);
        assert_eq!(store.kind(&sp(&["a", "b", "c.txt"])), None);
        assert_eq!(store.kind(&sp(&["a", "b", "d.txt"])), None);
        assert_eq!(store.kind(&sp(&["a", "e.txt"])), None);
        assert_eq!(store.kind(&sp(&["top.txt"])), Some(EntryKind::File));
        assert_eq!(store.read(&sp(&["top.txt"])).unwrap(), b"t");
        assert_eq!(store.delete(&sp(&["a"])), Err(StoreError::NotFound));
    }

    #[test]
    fn move_path_replaces_existing_file_and_moves_subtree() {
        let tmp = TempDir::new("move");
        let mut store = DiskStore::new(tmp.path().to_path_buf());
        // Publish-temp-then-rename shape (the unison flow): a file move.
        store.write_file(&sp(&["file.txt.unison.tmp"]), b"new").expect("seed tmp");
        store.write_file(&sp(&["file.txt"]), b"old").expect("seed target");
        assert!(store
            .move_path(&sp(&["file.txt.unison.tmp"]), &sp(&["file.txt"]))
            .is_ok());
        assert_eq!(store.read(&sp(&["file.txt"])).unwrap(), b"new");
        assert_eq!(store.kind(&sp(&["file.txt.unison.tmp"])), None);

        // A whole subtree moves in one operation (children included).
        store.mkcol(&sp(&["dir"])).expect("mkcol");
        store.mkcol(&sp(&["dir", "inner"])).expect("mkcol inner");
        store.write_file(&sp(&["dir", "inner", "deep.txt"]), b"deep").expect("deep");
        store.mkcol(&sp(&["moved"])).expect("mkcol moved");
        assert!(store.move_path(&sp(&["dir"]), &sp(&["moved"])).is_ok());
        assert_eq!(store.kind(&sp(&["dir"])), None);
        assert_eq!(store.kind(&sp(&["moved"])), Some(EntryKind::Collection));
        assert_eq!(store.kind(&sp(&["moved", "inner"])), Some(EntryKind::Collection));
        assert_eq!(store.read(&sp(&["moved", "inner", "deep.txt"])).unwrap(), b"deep");
        // Replace-on-existing collection: the destination tree is gone, the
        // source tree stands in its place.
        assert_eq!(store.list(&sp(&["moved"])), Ok(vec![sp(&["moved", "inner"])]));
    }

    #[test]
    fn move_path_refuses_root_missing_source_and_bad_destination_parents() {
        let tmp = TempDir::new("move-refuse");
        let mut store = DiskStore::new(tmp.path().to_path_buf());
        store.write_file(&sp(&["f.txt"]), b"x").expect("seed file");
        store.mkcol(&sp(&["dir"])).expect("mkcol dir");
        // Root on either side is refused (the workspace anchor is untouchable).
        assert_eq!(store.move_path(&StorePath::root(), &sp(&["x"])), Err(StoreError::Forbidden));
        assert_eq!(store.move_path(&sp(&["f.txt"]), &StorePath::root()), Err(StoreError::Forbidden));
        // Missing source.
        assert_eq!(store.move_path(&sp(&["missing"]), &sp(&["x"])), Err(StoreError::NotFound));
        // Destination parent missing / not a collection.
        assert_eq!(
            store.move_path(&sp(&["f.txt"]), &sp(&["no", "such.txt"])),
            Err(StoreError::ParentMissing)
        );
        assert_eq!(
            store.move_path(&sp(&["f.txt"]), &sp(&["f.txt", "x"])),
            Err(StoreError::ParentNotCollection)
        );
        // Self-move and move-into-own-descendant are refused structurally.
        assert_eq!(store.move_path(&sp(&["dir"]), &sp(&["dir"])), Err(StoreError::Forbidden));
        assert_eq!(
            store.move_path(&sp(&["dir"]), &sp(&["dir", "sub"])),
            Err(StoreError::Forbidden)
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(tmp.path().join("outside"), tmp.path().join("link")).expect("symlink");
            assert_eq!(store.move_path(&sp(&["link"]), &sp(&["x"])), Err(StoreError::Symlink));
            assert_eq!(store.move_path(&sp(&["f.txt"]), &sp(&["link"])), Err(StoreError::Symlink));
        }
        // Nothing was disturbed by the refusals.
        assert_eq!(store.kind(&sp(&["f.txt"])), Some(EntryKind::File));
        assert_eq!(store.kind(&sp(&["dir"])), Some(EntryKind::Collection));
        assert_eq!(store.kind(&sp(&["x"])), None);
    }

    #[test]
    fn list_is_sorted_and_filters_tmp_litter() {
        let tmp = TempDir::new("list");
        let mut store = DiskStore::new(tmp.path().to_path_buf());
        for name in ["z.txt", "a.txt", "m.txt"] {
            store.write_file(&sp(&[name]), b"x").expect("write");
        }
        store.mkcol(&sp(&["nested"])).expect("mkcol");
        // Simulated interrupted-atomic-write litter: filtered from listings.
        std::fs::write(
            tmp.path().join(format!("{TMP_PREFIX}junk-1-2")),
            b"litter",
        )
        .expect("litter");

        assert_eq!(
            store.list(&StorePath::root()),
            Ok(vec![
                sp(&["a.txt"]),
                sp(&["m.txt"]),
                sp(&["nested"]),
                sp(&["z.txt"])
            ])
        );
        assert_eq!(store.list(&sp(&["nested"])), Ok(vec![]));
        assert_eq!(store.list(&sp(&["a.txt"])), Err(StoreError::WrongKind));
        assert_eq!(store.list(&sp(&["nope"])), Err(StoreError::NotFound));
    }

    /// Fail-closed skip of names the store cannot represent. macOS APFS
    /// enforces UTF-8 file names — a non-UTF-8 name cannot even be created
    /// there (EILSEQ at write), so this scenario is only exercisable on
    /// filesystems that permit such names (ext4 & friends).
    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn non_utf8_names_are_skipped_in_list() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let tmp = TempDir::new("non-utf8");
        let bad = OsString::from_vec(b"bad\xff.txt".to_vec());
        std::fs::write(tmp.path().join(PathBuf::from(bad)), b"x").expect("bad name");
        std::fs::write(tmp.path().join("good.txt"), b"g").expect("good name");

        let store = DiskStore::new(tmp.path().to_path_buf());
        // The non-UTF-8 name exists on disk but is unrepresentable as a
        // StorePath segment — skipped fail-closed, listing stays total.
        assert_eq!(store.list(&StorePath::root()), Ok(vec![sp(&["good.txt"])]));
    }

    #[test]
    fn traversal_shaped_segments_are_refused_at_the_boundary() {
        let tmp = TempDir::new("boundary");
        let mut store = DiskStore::new(tmp.path().to_path_buf());
        // `\` is a path separator on Windows only (M6/W5-F4): refused there,
        // legal on unix (see backslash_segments_are_legal_on_unix).
        #[cfg(windows)]
        let bad_paths = [
            vec!["..".to_string(), "escape.txt".to_string()],
            vec!["/etc/passwd".to_string()],
            vec![String::new()],
            vec![".".to_string()],
            vec!["a\\b".to_string()],
            vec!["nul\0segment".to_string()],
        ];
        #[cfg(not(windows))]
        let bad_paths = [
            vec!["..".to_string(), "escape.txt".to_string()],
            vec!["/etc/passwd".to_string()],
            vec![String::new()],
            vec![".".to_string()],
            vec!["nul\0segment".to_string()],
        ];
        for bad in bad_paths {
            let path = StorePath::from_segments(bad.clone());
            assert_eq!(store.kind(&path), None, "stat: {bad:?}");
            assert_eq!(store.write_file(&path, b"x"), Err(StoreError::Forbidden), "write: {bad:?}");
            assert_eq!(store.mkcol(&path), Err(StoreError::Forbidden), "mkcol: {bad:?}");
            assert_eq!(store.delete(&path), Err(StoreError::Forbidden), "delete: {bad:?}");
            assert_eq!(store.list(&path), Err(StoreError::Forbidden), "list: {bad:?}");
        }
        // Nothing was created anywhere.
        assert_eq!(store.list(&StorePath::root()), Ok(vec![]));
    }

    #[cfg(unix)]
    #[test]
    fn backslash_segments_are_legal_on_unix() {
        // M6/W5-F4: `\` is an ordinary filename character on unix; refusing
        // it made such host files invisible/unsyncable (list showed them,
        // stat/append skipped). The boundary now accepts them end to end:
        // write, stat, list, overwrite and delete all work on the real name.
        let tmp = TempDir::new("backslash");
        let mut store = DiskStore::new(tmp.path().to_path_buf());
        let path = sp(&["a\\b"]);
        store.write_file(&path, b"ok").expect("write");
        assert_eq!(store.kind(&path), Some(EntryKind::File));
        assert_eq!(store.read(&path).expect("read").as_slice(), b"ok");
        assert_eq!(store.list(&StorePath::root()), Ok(vec![sp(&["a\\b"])]));
        store.write_file(&path, b"ok2").expect("overwrite");
        assert_eq!(store.read(&path).expect("re-read"), b"ok2");
        store.delete(&path).expect("delete");
        assert_eq!(store.kind(&path), None);
        assert!(!tmp.path().join("a\\b").exists(), "host file removed");
    }

    #[test]
    fn tmp_prefixed_names_are_hidden_and_refused_uniformly() {
        // W5-F6: the TMP_PREFIX namespace is reserved for atomic-write
        // publish; entries there are never resources. list() filters them
        // and every other operation — pointer reads, stat, write, mkcol,
        // delete — is refused at the boundary, so hide-or-show can never
        // disagree (the old code hid them from list while pointer ops still
        // reached them, and unison would delete the invisible files).
        let tmp = TempDir::new("tmp-prefix");
        let mut store = DiskStore::new(tmp.path().to_path_buf());
        let litter = format!("{TMP_PREFIX}junk-1-2");
        std::fs::write(tmp.path().join(&litter), b"litter").expect("host litter");
        let litter = litter.as_str();

        let path = sp(&[litter]);
        // Never a resource: invisible…
        assert_eq!(store.list(&StorePath::root()), Ok(vec![]));
        assert_eq!(store.kind(&path), None);
        // …and unreachable by any pointer operation.
        assert_eq!(store.read(&path), Err(StoreError::Forbidden));
        assert_eq!(store.write_file(&path, b"x"), Err(StoreError::Forbidden));
        assert_eq!(store.mkcol(&path), Err(StoreError::Forbidden));
        assert_eq!(store.delete(&path), Err(StoreError::Forbidden));
        assert_eq!(store.list(&path), Err(StoreError::Forbidden));
        // Deeper segments under the namespace are equally refused.
        let deeper = sp(&[litter, "nested.txt"]);
        assert_eq!(store.kind(&deeper), None);
        assert_eq!(store.read(&deeper), Err(StoreError::Forbidden));
        assert_eq!(store.delete(&deeper), Err(StoreError::Forbidden));
        // The litter file survives (nothing was published over it).
        assert!(tmp.path().join(litter).exists());
    }

    #[test]
    fn write_read_stream_h3_bounded_chunks_round_trip() {
        use std::io::Read as _;

        let tmp = TempDir::new("h3-chunks");
        let mut store = DiskStore::new(tmp.path().to_path_buf());
        let path = sp(&["big.bin"]);
        // 1 MiB body: spans 16 atomic-write chunks of DISK_IO_CHUNK_BYTES.
        let body: Vec<u8> = (0..1024 * 1024).map(|i| (i % 251) as u8).collect();
        assert!(store.write_file(&path, &body).is_ok());
        assert_eq!(store.read(&path).expect("buffered read"), body);
        // The streaming reader (the wire layer's GET path) drains the same
        // bytes through odd-sized bounded chunks.
        let mut reader = store.open_read(&path).expect("open_read");
        let mut got = Vec::new();
        let mut chunk = [0u8; 7_777]; // misaligned with the 64 KiB store chunk
        loop {
            let n = reader.read(&mut chunk).expect("read");
            if n == 0 {
                break;
            }
            got.extend_from_slice(&chunk[..n]);
        }
        assert_eq!(got, body);
        // Chunked writes still publish atomically: no temp litter.
        let dir_entries: Vec<String> = std::fs::read_dir(tmp.path())
            .expect("read_dir")
            .map(|e| e.expect("entry").file_name().into_string().expect("utf8"))
            .collect();
        assert_eq!(dir_entries, vec!["big.bin".to_string()]);
    }

    #[test]
    fn missing_root_reports_absent() {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|since| since.as_nanos())
            .unwrap_or(0);
        let ghost = std::env::temp_dir().join(format!(
            "vb-share-fs-ghost-{nanos}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        assert!(!ghost.exists());
        let mut store = DiskStore::new(ghost);
        assert_eq!(store.kind(&StorePath::root()), None);
        assert_eq!(store.list(&StorePath::root()), Err(StoreError::NotFound));
        assert_eq!(
            store.write_file(&sp(&["x.txt"]), b"x"),
            Err(StoreError::ParentMissing)
        );
        assert_eq!(store.delete(&sp(&["x.txt"])), Err(StoreError::NotFound));
    }

    // ---- end-to-end: DiskStore behind ShareFs (dev-dependency vb-share) ----

    #[test]
    fn end_to_end_status_codes_match_the_oracle() {
        use vb_share::method::WebDavMethod;
        use vb_share::path::normalize_target;
        use vb_sharefs::{PropfindDepth, RequestHeaders, ShareFs};

        let tmp = TempDir::new("e2e");
        let mut fs = ShareFs::new(DiskStore::new(tmp.path().to_path_buf()));
        let np = |s: &str| normalize_target(s).expect("valid target");

        // PUT new file → 201; PUT overwrite → 204; GET → 200 + body.
        assert_eq!(
            fs.handle(&WebDavMethod::Put, &np("/a.txt"), PropfindDepth::Zero, Some(b"hello"), RequestHeaders::default())
                .status,
            201
        );
        assert_eq!(
            fs.handle(&WebDavMethod::Put, &np("/a.txt"), PropfindDepth::Zero, Some(b"v2"), RequestHeaders::default())
                .status,
            204
        );
        let get = fs.handle(&WebDavMethod::Get, &np("/a.txt"), PropfindDepth::Zero, None, RequestHeaders::default());
        assert_eq!(get.status, 200);
        // GET is streamed (H3): the outcome carries the size; the bytes
        // themselves are drained by the wire layer via open_read.
        assert_eq!(get.body, BodyClass::StreamFile { size: 2 });
        assert_eq!(fs.store().read(&sp(&["a.txt"])).unwrap(), b"v2");

        // MKCOL → 201; nested PUT → 201; DELETE subtree → 204.
        assert_eq!(
            fs.handle(&WebDavMethod::Mkcol, &np("/sub"), PropfindDepth::Zero, None, RequestHeaders::default()).status,
            201
        );
        assert_eq!(
            fs.handle(&WebDavMethod::Put, &np("/sub/inner.txt"), PropfindDepth::Zero, Some(b"i"), RequestHeaders::default())
                .status,
            201
        );
        assert_eq!(
            fs.handle(&WebDavMethod::Delete, &np("/sub"), PropfindDepth::Zero, None, RequestHeaders::default()).status,
            204
        );
        assert_eq!(
            fs.handle(&WebDavMethod::Get, &np("/sub/inner.txt"), PropfindDepth::Zero, None, RequestHeaders::default())
                .status,
            404
        );

        // Integrity refusals: missing parent 409, file parent 403, root PUT
        // 403, GET missing 404, MKCOL over existing 405.
        assert_eq!(
            fs.handle(&WebDavMethod::Put, &np("/no/where.txt"), PropfindDepth::Zero, Some(b"x"), RequestHeaders::default())
                .status,
            409
        );
        assert_eq!(
            fs.handle(&WebDavMethod::Put, &np("/a.txt/x"), PropfindDepth::Zero, Some(b"x"), RequestHeaders::default())
                .status,
            403
        );
        assert_eq!(
            fs.handle(&WebDavMethod::Put, &np("/"), PropfindDepth::Zero, Some(b"x"), RequestHeaders::default()).status,
            403
        );
        assert_eq!(
            fs.handle(&WebDavMethod::Get, &np("/missing"), PropfindDepth::Zero, None, RequestHeaders::default()).status,
            404
        );
        assert_eq!(
            fs.handle(&WebDavMethod::Mkcol, &np("/a.txt"), PropfindDepth::Zero, None, RequestHeaders::default()).status,
            405
        );

        // PROPFIND / Depth 1 lists root + a.txt (sorted by URL).
        let prop = fs.handle(&WebDavMethod::Propfind, &np("/"), PropfindDepth::One, None, RequestHeaders::default());
        assert_eq!(prop.status, 207);
        match &prop.body {
            BodyClass::Multistatus { entries } => {
                let urls: Vec<&str> = entries.iter().map(|e| e.url.as_str()).collect();
                assert_eq!(urls, vec!["/", "/a.txt"]);
            }
            other => panic!("expected multistatus, got {other:?}"),
        }

        // A real symlink planted in the tree is refused end to end (403) and
        // nothing is written behind it.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let outside = TempDir::new("e2e-outside");
            std::fs::write(outside.path().join("secret.txt"), b"keep").expect("seed");
            symlink(outside.path(), tmp.path().join("link")).expect("symlink");
            assert_eq!(
                fs.handle(
                    &WebDavMethod::Put,
                    &np("/link/escape.txt"),
                    PropfindDepth::Zero,
                    Some(b"x"),
                    RequestHeaders::default(),
                )
                .status,
                403
            );
            assert_eq!(
                fs.handle(&WebDavMethod::Get, &np("/link"), PropfindDepth::Zero, None, RequestHeaders::default()).status,
                403
            );
            assert_eq!(
                fs.handle(&WebDavMethod::Delete, &np("/link"), PropfindDepth::Zero, None, RequestHeaders::default())
                    .status,
                403
            );
            assert_eq!(
                std::fs::read(outside.path().join("secret.txt")).expect("read"),
                b"keep"
            );
        }
    }

    // ---- C-03 / M-26: MOVE identity + replace semantics ----

    #[cfg(unix)]
    #[test]
    fn same_entry_uses_device_and_inode_identity() {
        let tmp = TempDir::new("identity");
        std::fs::write(tmp.path().join("orig.txt"), b"x").expect("seed");
        std::fs::hard_link(tmp.path().join("orig.txt"), tmp.path().join("alias.txt"))
            .expect("hardlink");
        std::fs::write(tmp.path().join("other.txt"), b"y").expect("seed");

        let store = DiskStore::new(tmp.path().to_path_buf());
        // Hardlink alias → the same entry.
        assert_eq!(store.same_entry(&sp(&["orig.txt"]), &sp(&["alias.txt"])), Ok(true));
        assert_eq!(store.same_entry(&sp(&["orig.txt"]), &sp(&["orig.txt"])), Ok(true));
        // Distinct files → distinct entries.
        assert_eq!(store.same_entry(&sp(&["orig.txt"]), &sp(&["other.txt"])), Ok(false));
        // A missing path has no identity: never "same entry" (the service
        // asks the seam about destinations that do not exist yet and must
        // get `false`, not an error).
        assert_eq!(store.same_entry(&sp(&["orig.txt"]), &sp(&["missing.txt"])), Ok(false));
        assert_eq!(store.same_entry(&sp(&["missing.txt"]), &sp(&["missing.txt"])), Ok(false));
    }

    #[cfg(unix)]
    #[test]
    fn move_path_renames_hardlink_alias_without_deleting() {
        // C-03: /orig.txt and /alias.txt are hardlinks to the same inode —
        // `same_entry` is true and MOVE must be a rename, never a
        // delete-then-rename. POSIX rename(2) over two names of one inode
        // is a no-op (both names stay, the content is untouched); the old
        // delete-first logic deleted the alias, which (same inode) left the
        // source a dangling nothing.
        let tmp = TempDir::new("hardlink-move");
        std::fs::write(tmp.path().join("orig.txt"), b"content").expect("seed");
        std::fs::hard_link(tmp.path().join("orig.txt"), tmp.path().join("alias.txt"))
            .expect("hardlink");

        let mut store = DiskStore::new(tmp.path().to_path_buf());
        assert_eq!(store.same_entry(&sp(&["orig.txt"]), &sp(&["alias.txt"])), Ok(true));
        assert!(store.move_path(&sp(&["orig.txt"]), &sp(&["alias.txt"])).is_ok());
        // The content survives under the alias (the addressable name).
        assert_eq!(store.read(&sp(&["alias.txt"])).unwrap(), b"content");
        assert_eq!(store.read(&sp(&["orig.txt"])).unwrap(), b"content");
    }

    #[test]
    fn move_path_replaces_distinct_file_without_delete_first() {
        // M-26: the old implementation pre-deleted the destination, opening
        // a window where a failed rename lost both files. POSIX rename(2)
        // (std's MoveFileExW+MOVEFILE_REPLACE_EXISTING on Windows) replaces
        // the target atomically — no delete-first.
        let tmp = TempDir::new("replace-file");
        let mut store = DiskStore::new(tmp.path().to_path_buf());
        store.write_file(&sp(&["new.txt"]), b"new").expect("seed");
        store.write_file(&sp(&["old.txt"]), b"old").expect("seed");

        assert!(store.move_path(&sp(&["new.txt"]), &sp(&["old.txt"])).is_ok());
        assert_eq!(store.read(&sp(&["old.txt"])).unwrap(), b"new");
        assert_eq!(store.kind(&sp(&["new.txt"])), None);
        // No temp litter left behind.
        let dir_entries: Vec<String> = std::fs::read_dir(tmp.path())
            .expect("read_dir")
            .map(|e| e.expect("entry").file_name().into_string().expect("utf8"))
            .collect();
        assert_eq!(dir_entries, vec!["old.txt".to_string()]);
    }

    #[test]
    fn move_path_exchange_replaces_an_existing_collection() {
        // Distinct collection destination: two-phase exchange — the old
        // tree is parked, the source lands, the park is deleted. Never
        // delete-first (a crash between delete and rename would have lost
        // everything; the exchange only ever leaves invisible litter).
        let tmp = TempDir::new("exchange");
        let mut store = DiskStore::new(tmp.path().to_path_buf());
        store.mkcol(&sp(&["src"])).expect("mkcol");
        store.write_file(&sp(&["src", "inner.txt"]), b"inner").expect("seed");
        store.mkcol(&sp(&["dst"])).expect("mkcol");
        store.write_file(&sp(&["dst", "stale.txt"]), b"stale").expect("seed");

        assert!(store.move_path(&sp(&["src"]), &sp(&["dst"])).is_ok());
        assert_eq!(store.kind(&sp(&["src"])), None);
        assert_eq!(store.kind(&sp(&["dst"])), Some(EntryKind::Collection));
        assert_eq!(store.read(&sp(&["dst", "inner.txt"])).unwrap(), b"inner");
        // The old destination tree is gone, not merged.
        assert_eq!(store.kind(&sp(&["dst", "stale.txt"])), None);
        assert_eq!(store.list(&sp(&["dst"])), Ok(vec![sp(&["dst", "inner.txt"])]));
        // No temp litter at the root (the parked tree was deleted).
        assert_eq!(store.list(&StorePath::root()), Ok(vec![sp(&["dst"])]));
    }

    #[test]
    fn move_path_replaces_a_file_destination_with_a_tree() {
        // A tree source over a distinct file destination: the exchange
        // parks the file, lands the tree, deletes the file (the oracle
        // deletes the destination first — same visible outcome, no crash
        // window).
        let tmp = TempDir::new("tree-over-file");
        let mut store = DiskStore::new(tmp.path().to_path_buf());
        store.mkcol(&sp(&["src"])).expect("mkcol");
        store.write_file(&sp(&["src", "a.txt"]), b"a").expect("seed");
        store.write_file(&sp(&["file.txt"]), b"old").expect("seed");

        assert!(store.move_path(&sp(&["src"]), &sp(&["file.txt"])).is_ok());
        assert_eq!(store.kind(&sp(&["src"])), None);
        assert_eq!(store.kind(&sp(&["file.txt"])), Some(EntryKind::Collection));
        assert_eq!(store.read(&sp(&["file.txt", "a.txt"])).unwrap(), b"a");
    }

    #[test]
    fn exchange_dirs_rolls_back_when_the_landing_rename_fails() {
        // Step 2 of the two-phase exchange fails (the source vanished): the
        // parked destination is restored and no temp litter remains — a
        // crash-equivalent injected mid-exchange must not lose the
        // destination tree.
        let tmp = TempDir::new("exchange-rollback");
        let mut store = DiskStore::new(tmp.path().to_path_buf());
        store.mkcol(&sp(&["dest"])).expect("mkcol");
        store.write_file(&sp(&["dest", "marker.txt"]), b"keep").expect("seed");

        let err = store
            .exchange_dirs(&tmp.path().join("missing-src"), &tmp.path().join("dest"))
            .expect_err("missing source must fail the exchange");
        assert!(matches!(err, StoreError::NotFound), "got {err:?}");
        // The destination came back intact.
        assert_eq!(store.kind(&sp(&["dest"])), Some(EntryKind::Collection));
        assert_eq!(store.read(&sp(&["dest", "marker.txt"])).unwrap(), b"keep");
        // No temp litter in the root directory.
        let dir_entries: Vec<String> = std::fs::read_dir(tmp.path())
            .expect("read_dir")
            .map(|e| e.expect("entry").file_name().into_string().expect("utf8"))
            .collect();
        assert_eq!(dir_entries, vec!["dest".to_string()]);
    }

    #[cfg(unix)]
    #[test]
    fn e2e_move_overwrite_f_is_not_412_for_hardlink_alias_destination() {
        use vb_share::method::WebDavMethod;
        use vb_share::path::normalize_target;
        use vb_sharefs::{PropfindDepth, RequestHeaders, ShareFs};

        let tmp = TempDir::new("e2e-hardlink");
        let mut fs = ShareFs::new(DiskStore::new(tmp.path().to_path_buf()));
        let np = |s: &str| normalize_target(s).expect("valid target");
        let _ = fs.handle(
            &WebDavMethod::Put,
            &np("/orig.txt"),
            PropfindDepth::Zero,
            Some(b"data"),
            RequestHeaders::default(),
        );
        std::fs::hard_link(tmp.path().join("orig.txt"), tmp.path().join("alias.txt"))
            .expect("hardlink");
        // `Overwrite: F` refuses a DISTINCT existing destination; a
        // same-inode alias is not a distinct resource (C-03) → 204, never
        // 412, and the content survives (a delete-first would have eaten
        // the shared inode).
        let outcome = fs.handle(
            &WebDavMethod::Move,
            &np("/orig.txt"),
            PropfindDepth::Zero,
            None,
            RequestHeaders {
                destination: Some("/alias.txt"),
                overwrite: Some("F"),
            },
        );
        assert_eq!(outcome.status, 204, "same-entry destination is not a 412");
        assert_eq!(fs.store().read(&sp(&["alias.txt"])).unwrap(), b"data");
    }

    #[cfg(windows)]
    #[test]
    fn windows_junction_reparse_points_are_refused_like_symlinks() {
        use std::os::windows::fs::symlink_dir;

        let tmp = TempDir::new("reparse");
        let outside = TempDir::new("reparse-target");
        std::fs::write(outside.path().join("secret.txt"), b"keep").expect("seed");
        if symlink_dir(outside.path(), tmp.path().join("jlink")).is_err() {
            // Dir symlink/junction creation needs privileges or Developer
            // Mode; skip gracefully instead of failing CI without them.
            return;
        }

        let mut store = DiskStore::new(tmp.path().to_path_buf());
        // The junction is classified as a symlink (C-04) — the walk stops
        // at it, never following into the target…
        assert_eq!(store.kind(&sp(&["jlink"])), Some(EntryKind::Symlink));
        assert_eq!(
            store.kind(&sp(&["jlink", "secret.txt"])),
            Some(EntryKind::Symlink)
        );
        // …every operation through it is refused…
        assert_eq!(
            store.read(&sp(&["jlink", "secret.txt"])),
            Err(StoreError::Symlink)
        );
        assert_eq!(store.delete(&sp(&["jlink"])), Err(StoreError::Symlink));
        // …and the target stays untouched.
        assert_eq!(
            std::fs::read(outside.path().join("secret.txt")).expect("read"),
            b"keep"
        );

        // remove_tree unlinks a junction litter entry as a LINK (remove_dir
        // removes the junction), never read_dir'ing through it — the old
        // walk would have deleted the TARGET's contents (C-04).
        std::fs::create_dir(tmp.path().join("dir")).expect("mkdir");
        symlink_dir(outside.path(), tmp.path().join("dir").join("j")).expect("junction inside");
        store
            .delete(&sp(&["dir"]))
            .unwrap_or_else(|e| {
                // Report the leftover fs state so a wrong removal theory is
                // identifiable from the panic alone: which of link/target
                // survived tells whether remove_dir_all unlinked the link.
                let state = format!(
                    "dir_exists={} j_exists={} target_has_secret={}",
                    tmp.path().join("dir").exists(),
                    tmp.path().join("dir").join("j").exists(),
                    outside.path().join("secret.txt").exists(),
                );
                panic!("delete dir with junction litter failed: {e:?} ({state})");
            });
        assert_eq!(store.kind(&sp(&["dir"])), None);
        assert_eq!(
            std::fs::read(outside.path().join("secret.txt")).expect("read"),
            b"keep",
            "the delete must not follow the junction"
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_real_ntfs_junction_is_unlinked_not_recursed() {
        // H13 (C-04): a REAL NTFS junction (`IO_REPARSE_TAG_MOUNT_POINT`,
        // created via `cmd /C mklink /J` — no admin / Developer Mode
        // needed) pointing at a NON-EMPTY target outside the root. The old
        // remove_link ran `remove_dir_all` on it (recursive delete — the
        // target's files were the next thing to go); the store must instead
        // unlink the junction itself and never touch the target.
        let tmp = TempDir::new("junction-real");
        let outside = TempDir::new("junction-target");
        std::fs::write(outside.path().join("secret.txt"), b"keep").expect("seed");
        std::fs::create_dir(outside.path().join("sub")).expect("seed sub");
        std::fs::write(outside.path().join("sub").join("deep.txt"), b"deep")
            .expect("seed deep");

        let mkjunction = |link: &Path| -> bool {
            std::process::Command::new("cmd")
                .args([
                    "/C",
                    "mklink",
                    "/J",
                    &link.to_string_lossy(),
                    &outside.path().to_string_lossy(),
                ])
                .output()
                .map(|out| out.status.success())
                .unwrap_or(false)
        };
        if !mkjunction(&tmp.path().join("jlink")) {
            // No cmd/mklink on this runner — skip cleanly (the hosted
            // Windows CI executes this test for real).
            return;
        }

        let mut store = DiskStore::new(tmp.path().to_path_buf());
        // The junction is classified as a link (C-04): stat reports it,
        // reads through it are refused, and DELETE refuses the link itself.
        assert_eq!(store.kind(&sp(&["jlink"])), Some(EntryKind::Symlink));
        assert_eq!(
            store.kind(&sp(&["jlink", "secret.txt"])),
            Some(EntryKind::Symlink)
        );
        assert_eq!(
            store.read(&sp(&["jlink", "secret.txt"])),
            Err(StoreError::Symlink)
        );
        assert_eq!(store.delete(&sp(&["jlink"])), Err(StoreError::Symlink));
        assert!(outside.path().join("secret.txt").exists());

        // A DELETE of a parent collection unlinks the junction as a LINK
        // (remove_dir on the reparse point), never walking into the target.
        store.mkcol(&sp(&["holder"])).expect("mkcol");
        assert!(mkjunction(&tmp.path().join("holder").join("j")));
        store
            .delete(&sp(&["holder"]))
            .unwrap_or_else(|e| panic!("delete holder with junction failed: {e:?}"));
        assert_eq!(store.kind(&sp(&["holder"])), None);
        assert!(!tmp.path().join("holder").join("j").exists());
        assert!(
            outside.path().join("secret.txt").exists()
                && outside.path().join("sub").join("deep.txt").exists(),
            "the junction target tree must be untouched"
        );

        // remove_tree on the junction path itself: the link is unlinked
        // even though the target is non-empty (RemoveDirectoryW never
        // enumerates the target), and the target survives.
        store.remove_tree(&tmp.path().join("jlink")).expect("unlink bare junction");
        assert!(!tmp.path().join("jlink").exists());
        assert!(outside.path().join("secret.txt").exists());
        assert!(outside.path().join("sub").join("deep.txt").exists());
    }

    #[cfg(unix)]
    #[test]
    fn remove_tree_unlinks_dir_symlink_without_touching_target() {
        // H13 POSIX twin: a symlink to a NON-EMPTY directory outside the
        // root is unlinked as a LINK by remove_tree (unlink(2) on the
        // symlink itself); the target tree must survive untouched.
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new("junction-unix-twin");
        let outside = TempDir::new("junction-target-unix");
        std::fs::write(outside.path().join("secret.txt"), b"keep").expect("seed");
        std::fs::create_dir(outside.path().join("sub")).expect("seed sub");
        std::fs::write(outside.path().join("sub").join("deep.txt"), b"deep")
            .expect("seed deep");

        let mut store = DiskStore::new(tmp.path().to_path_buf());
        store.mkcol(&sp(&["holder"])).expect("mkcol");
        symlink(
            outside.path(),
            tmp.path().join("holder").join("j"),
        )
        .expect("symlink");

        store
            .delete(&sp(&["holder"]))
            .unwrap_or_else(|e| panic!("delete holder with dir-symlink failed: {e:?}"));
        assert_eq!(store.kind(&sp(&["holder"])), None);
        assert!(!tmp.path().join("holder").join("j").exists());
        assert!(
            outside.path().join("secret.txt").exists()
                && outside.path().join("sub").join("deep.txt").exists(),
            "the symlink target tree must be untouched"
        );
    }

    #[cfg(unix)]
    #[test]
    fn same_entry_case_variant_is_distinct_and_overwrite_f_refuses() {
        // H15 POSIX twin: on a case-sensitive fs "/foo.txt" and "/Foo.txt"
        // are distinct files — same_entry must say false (never fold), and
        // a MOVE with `Overwrite: F` onto the existing case variant is a
        // 412 with BOTH files intact (the old Windows fold logic would have
        // called them "same entry" and silently replaced the destination).
        use vb_share::method::WebDavMethod;
        use vb_share::path::normalize_target;
        use vb_sharefs::{PropfindDepth, RequestHeaders, ShareFs};

        let tmp = TempDir::new("case-distinct");
        std::fs::write(tmp.path().join("foo.txt"), b"lower").expect("seed");
        std::fs::write(tmp.path().join("Foo.txt"), b"UPPER").expect("seed");
        // macOS skip-probe (mirrors the Windows `fsutil` best-effort twin):
        // default APFS on GH macOS runners is case-INsensitive, so the two
        // spellings are ONE file — the "distinct case variants" premise
        // cannot be constructed there and the identity check below would
        // correctly return true. Probe with the same (dev, ino) identity
        // `same_entry` uses and skip when the volume aliases the names.
        let (Ok(alpha), Ok(beta)) = (
            std::fs::symlink_metadata(tmp.path().join("foo.txt")),
            std::fs::symlink_metadata(tmp.path().join("Foo.txt")),
        ) else {
            panic!("probe metadata missing");
        };
        if alpha.dev() == beta.dev() && alpha.ino() == beta.ino() {
            return; // case-insensitive volume — skip cleanly
        }
        let store = DiskStore::new(tmp.path().to_path_buf());
        assert_eq!(
            store.same_entry(&sp(&["foo.txt"]), &sp(&["Foo.txt"])),
            Ok(false)
        );

        let mut fs = ShareFs::new(DiskStore::new(tmp.path().to_path_buf()));
        let np = |s: &str| normalize_target(s).expect("valid target");
        let outcome = fs.handle(
            &WebDavMethod::Move,
            &np("/foo.txt"),
            PropfindDepth::Zero,
            None,
            RequestHeaders {
                destination: Some("/Foo.txt"),
                overwrite: Some("F"),
            },
        );
        assert_eq!(outcome.status, 412, "distinct destination must 412");
        assert_eq!(fs.store().read(&sp(&["foo.txt"])).unwrap(), b"lower");
        assert_eq!(fs.store().read(&sp(&["Foo.txt"])).unwrap(), b"UPPER");
    }

    #[cfg(windows)]
    #[test]
    fn windows_same_entry_uses_canonical_path_identity() {
        // H15/C-03: on default (case-INsensitive) NTFS the two spellings
        // are ONE file — canonical paths match, so same_entry is true and a
        // case-only MOVE is a plain rename (never a replace of a "distinct"
        // file). Distinct files and missing paths are false.
        let tmp = TempDir::new("identity-win");
        std::fs::write(tmp.path().join("foo.txt"), b"x").expect("seed");
        std::fs::write(tmp.path().join("other.txt"), b"y").expect("seed");
        let store = DiskStore::new(tmp.path().to_path_buf());
        assert_eq!(
            store.same_entry(&sp(&["foo.txt"]), &sp(&["Foo.txt"])),
            Ok(true),
            "case-only spelling on case-insensitive NTFS is the same entry"
        );
        assert_eq!(
            store.same_entry(&sp(&["foo.txt"]), &sp(&["other.txt"])),
            Ok(false)
        );
        assert_eq!(
            store.same_entry(&sp(&["foo.txt"]), &sp(&["missing.txt"])),
            Ok(false)
        );
        // Case-only rename lands as a rename (204 path, no data loss).
        let mut store = DiskStore::new(tmp.path().to_path_buf());
        store
            .move_path(&sp(&["foo.txt"]), &sp(&["FOO.TXT"]))
            .expect("case-only rename");
        assert_eq!(store.read(&sp(&["Foo.txt"])).unwrap(), b"x");
    }

    #[cfg(windows)]
    #[test]
    fn windows_same_entry_on_case_sensitive_directory() {
        // H15 regression (best-effort on CI): on a directory with the NTFS
        // per-directory case-sensitive flag set (`fsutil`, needs
        // privilege — skip when unavailable, e.g. WSL mounts), "/foo.txt"
        // and "/Foo.txt" are DISTINCT files. The old existence-blind fold
        // said "same entry", skipped the Overwrite:F refusal and let
        // MOVEFILE_REPLACE_EXISTING destroy /Foo.txt. The canonical-path
        // identity must say false and the MOVE must 412 with both files.
        let tmp = TempDir::new("identity-win-cs");
        let enable = std::process::Command::new("cmd")
            .args([
                "/C",
                "fsutil",
                "file",
                "setCaseSensitiveInfo",
                &tmp.path().to_string_lossy(),
                "enable",
            ])
            .output()
            .map(|out| out.status.success())
            .unwrap_or(false);
        if !enable {
            return; // no privilege / unsupported fs — skip cleanly
        }
        std::fs::write(tmp.path().join("foo.txt"), b"lower").expect("seed");
        std::fs::write(tmp.path().join("Foo.txt"), b"UPPER").expect("seed");
        if std::fs::read(tmp.path().join("foo.txt")).unwrap_or_default() != b"lower" {
            return; // flag did not take effect on this volume — skip
        }

        let store = DiskStore::new(tmp.path().to_path_buf());
        assert_eq!(
            store.same_entry(&sp(&["foo.txt"]), &sp(&["Foo.txt"])),
            Ok(false),
            "distinct files in a case-sensitive directory are NOT the same entry"
        );

        use vb_share::method::WebDavMethod;
        use vb_share::path::normalize_target;
        use vb_sharefs::{PropfindDepth, RequestHeaders, ShareFs};
        let mut fs = ShareFs::new(DiskStore::new(tmp.path().to_path_buf()));
        let np = |s: &str| normalize_target(s).expect("valid target");
        let outcome = fs.handle(
            &WebDavMethod::Move,
            &np("/foo.txt"),
            PropfindDepth::Zero,
            None,
            RequestHeaders {
                destination: Some("/Foo.txt"),
                overwrite: Some("F"),
            },
        );
        assert_eq!(outcome.status, 412, "distinct destination must 412");
        assert_eq!(fs.store().read(&sp(&["foo.txt"])).unwrap(), b"lower");
        assert_eq!(fs.store().read(&sp(&["Foo.txt"])).unwrap(), b"UPPER");
    }

    #[cfg(windows)]
    #[test]
    fn windows_host_path_refuses_ads_reserved_names_and_trailing_traps() {
        // M-26: names the Win32 layer would quietly mutate or alias —
        // ADS colons, trailing dot/space (stripped on creation), reserved
        // device names with any extension — are refused at the boundary so
        // the on-disk name always equals the segment.
        let tmp = TempDir::new("win-boundary");
        let mut store = DiskStore::new(tmp.path().to_path_buf());
        let bad = [
            "file:ads.txt", // NTFS alternate data stream
            "trailing.",    // Win32 strips the dot
            "trailing ",    // Win32 strips the space
            "CON",
            "CON.txt",
            "CON .txt", // H14: Win32 strips the space before device matching
            "con.log",
            "PRN",
            "prn.x",
            "AUX",
            "aux.1",
            "NUL",
            "nul",
            "NUL.pipe",
            "COM1",
            "com4.txt",
            "LPT1",
            "lpt9.archive",
        ];
        for name in bad {
            let path = StorePath::from_segments(vec![name.to_string()]);
            assert_eq!(store.write_file(&path, b"x"), Err(StoreError::Forbidden), "write {name}");
            assert_eq!(store.mkcol(&path), Err(StoreError::Forbidden), "mkcol {name}");
            assert_eq!(store.list(&path), Err(StoreError::Forbidden), "list {name}");
        }
        // Legal names still work — names that merely resemble the devices
        // (different pre-dot base) are untouched, and so is the reserved
        // TMP_PREFIX atomic-write workspace.
        assert!(store.write_file(&sp(&["normal.txt"]), b"ok").is_ok());
        assert_eq!(store.read(&sp(&["normal.txt"])).unwrap(), b"ok");
        assert!(store.write_file(&sp(&["conman.txt"]), b"ok").is_ok());
        assert!(store.write_file(&sp(&[".meta"]), b"ok").is_ok());
        // list() is byte-ordered (names.sort(); dot sorts before letters) —
        // hosted windows run 52443156718 caught this fixture expecting
        // CREATION order; the product's deterministic order is the contract.
        assert_eq!(
            store.list(&StorePath::root()),
            Ok(vec![sp(&[".meta"]), sp(&["conman.txt"]), sp(&["normal.txt"])])
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_readonly_files_are_deletable_directly_and_in_a_tree() {
        // H14/M-26: DELETE of a read-only FILE returned 403 because neither
        // `DiskStore::delete` nor `remove_tree`'s file removal cleared
        // FILE_ATTRIBUTE_READONLY (DeleteFileW refuses read-only files).
        // Both paths must now clear it first.
        let tmp = TempDir::new("readonly-delete");
        let mut store = DiskStore::new(tmp.path().to_path_buf());
        let set_readonly = |path: &Path| {
            let mut permissions = std::fs::metadata(path).expect("meta").permissions();
            permissions.set_readonly(true);
            std::fs::set_permissions(path, permissions).expect("set readonly");
        };

        store.write_file(&sp(&["locked.txt"]), b"x").expect("seed");
        set_readonly(&tmp.path().join("locked.txt"));
        assert_eq!(store.delete(&sp(&["locked.txt"])), Ok(()));
        assert_eq!(store.kind(&sp(&["locked.txt"])), None);

        store.mkcol(&sp(&["tree"])).expect("mkcol");
        store.write_file(&sp(&["tree", "a.txt"]), b"a").expect("seed");
        store.mkcol(&sp(&["tree", "sub"])).expect("mkcol");
        store.write_file(&sp(&["tree", "sub", "b.txt"]), b"b").expect("seed");
        set_readonly(&tmp.path().join("tree").join("a.txt"));
        set_readonly(&tmp.path().join("tree").join("sub").join("b.txt"));
        assert_eq!(store.delete(&sp(&["tree"])), Ok(()));
        assert_eq!(store.kind(&sp(&["tree"])), None);
    }

    #[cfg(windows)]
    #[test]
    fn windows_clear_readonly_never_follows_links() {
        // H14: the old clear probed with `std::fs::metadata` (FOLLOWS links),
        // so a link inside the root could have its outside target's
        // read-only attribute flipped. The link-safe clear refuses link
        // kinds with StoreError::Symlink and leaves the target untouched.
        use std::os::windows::fs::symlink_file;

        let tmp = TempDir::new("readonly-link");
        let outside = TempDir::new("readonly-link-target");
        let target = outside.path().join("secret.txt");
        std::fs::write(&target, b"keep").expect("seed");
        let mut permissions = std::fs::metadata(&target).expect("meta").permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&target, permissions).expect("set readonly");
        if symlink_file(&target, tmp.path().join("link.txt")).is_err() {
            return; // needs privileges / Developer Mode — skip cleanly
        }

        assert_eq!(
            clear_readonly_if_present(&tmp.path().join("link.txt")),
            Err(StoreError::Symlink)
        );
        assert!(
            std::fs::metadata(&target).expect("meta").permissions().readonly(),
            "the target's read-only attribute must be untouched"
        );
    }

    #[cfg(unix)]
    #[test]
    fn unix_readonly_files_are_deletable_directly_and_in_a_tree() {
        // H14 POSIX twin: the read-only bit is a directory-permission
        // question on unix — DELETE of a mode-0444 file (alone and inside a
        // tree) succeeds; the clear hook is a no-op and must not change
        // that.
        use std::os::unix::fs::PermissionsExt as _;

        let tmp = TempDir::new("readonly-delete-unix");
        let mut store = DiskStore::new(tmp.path().to_path_buf());
        store.write_file(&sp(&["locked.txt"]), b"x").expect("seed");
        store.mkcol(&sp(&["tree"])).expect("mkcol");
        store.write_file(&sp(&["tree", "a.txt"]), b"a").expect("seed");
        std::fs::set_permissions(tmp.path().join("locked.txt"), std::fs::Permissions::from_mode(0o444))
            .expect("chmod");
        std::fs::set_permissions(tmp.path().join("tree").join("a.txt"), std::fs::Permissions::from_mode(0o444))
            .expect("chmod");

        assert_eq!(store.delete(&sp(&["locked.txt"])), Ok(()));
        assert_eq!(store.delete(&sp(&["tree"])), Ok(()));
        assert_eq!(store.kind(&sp(&["locked.txt"])), None);
        assert_eq!(store.kind(&sp(&["tree"])), None);
    }

    #[cfg(windows)]
    #[test]
    fn windows_readonly_targets_are_cleared_and_replaced() {
        // M-26: a read-only destination blocks rename-over on Windows (the
        // oracle's fsp.rename fails). The store clears the attribute before
        // replacing — PUT overwrite (atomic_write) and MOVE file→file alike.
        let tmp = TempDir::new("readonly");
        let mut store = DiskStore::new(tmp.path().to_path_buf());
        store.write_file(&sp(&["target.txt"]), b"old").expect("seed");
        let host = tmp.path().join("target.txt");
        let make_readonly = || {
            let mut permissions = std::fs::metadata(&host).expect("meta").permissions();
            permissions.set_readonly(true);
            std::fs::set_permissions(&host, permissions).expect("set readonly");
        };
        make_readonly();
        assert!(store.write_file(&sp(&["target.txt"]), b"new").is_ok());
        assert_eq!(store.read(&sp(&["target.txt"])).unwrap(), b"new");

        store.write_file(&sp(&["source.txt"]), b"moved").expect("seed source");
        make_readonly();
        assert!(store.move_path(&sp(&["source.txt"]), &sp(&["target.txt"])).is_ok());
        assert_eq!(store.read(&sp(&["target.txt"])).unwrap(), b"moved");
        assert_eq!(store.kind(&sp(&["source.txt"])), None);
    }
}