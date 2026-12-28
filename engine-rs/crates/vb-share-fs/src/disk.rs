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
//! (the taxonomy has no I/O variant), and Windows path semantics are not
//! differentially tested.

use std::ffi::OsStr;
use std::fs::{Metadata, OpenOptions};
use std::io::{ErrorKind, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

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
            Ok(meta) if meta.is_symlink() => Some(EntryStat::kind_only(EntryKind::Symlink)),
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
            if meta.is_symlink() {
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
                Ok(meta) if meta.is_symlink() => remove_file_lenient(&path)?,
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
fn remove_file_lenient(host: &Path) -> Result<(), StoreError> {
    match std::fs::remove_file(host) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(_) => Err(StoreError::Forbidden),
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
            Some(EntryKind::File) => match std::fs::remove_file(&host) {
                Ok(()) => Ok(()),
                Err(err) if err.kind() == ErrorKind::NotFound => Err(StoreError::NotFound),
                Err(_) => Err(StoreError::Forbidden),
            },
        }
    }

    /// Real rename(2) over the workspace: `std::fs::rename` moves files and
    /// whole directory trees in one operation (same-filesystem by
    /// construction — everything lives under `root`). Replace-on-existing
    /// deletes the destination first (recursively for collections), the same
    /// delete-then-rename order [`Self::atomic_write`] relies on for Windows,
    /// where the target must be gone for the rename to succeed.
    fn move_path(&mut self, from: &StorePath, to: &StorePath) -> Result<(), StoreError> {
        if from.is_root() || to.is_root() {
            return Err(StoreError::Forbidden);
        }
        let host_from = self.host_path(from)?;
        let host_to = self.host_path(to)?;
        match self.stat_walk(from)?.map(|stat| stat.kind) {
            None => return Err(StoreError::NotFound),
            Some(EntryKind::Symlink) => return Err(StoreError::Symlink),
            Some(EntryKind::File | EntryKind::Collection) => {}
        }
        match self.stat_walk(&to.parent().expect("non-root has parent"))?.map(|stat| stat.kind) {
            None => return Err(StoreError::ParentMissing),
            Some(EntryKind::Collection) => {}
            Some(EntryKind::File | EntryKind::Symlink) => {
                return Err(StoreError::ParentNotCollection);
            }
        }
        // A subtree can never be moved onto itself or into its own ancestor
        // or descendant (the service 400s/403s these first; belt and braces —
        // and it keeps the destination-delete below from ever eating the
        // source).
        if to.segments().starts_with(from.segments())
            || from.segments().starts_with(to.segments())
        {
            return Err(StoreError::Forbidden);
        }
        match self.stat_walk(to)?.map(|stat| stat.kind) {
            Some(EntryKind::Symlink) => return Err(StoreError::Symlink),
            Some(EntryKind::Collection) => self.remove_tree(&host_to)?,
            Some(EntryKind::File) => remove_file_lenient(&host_to)?,
            None => {}
        }
        std::fs::rename(&host_from, &host_to).map_err(|err| match err.kind() {
            ErrorKind::NotFound => StoreError::NotFound,
            ErrorKind::NotADirectory => StoreError::ParentNotCollection,
            _ => StoreError::Forbidden,
        })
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
        const DEPTH: usize = 1900;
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

    #[cfg(unix)]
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
}