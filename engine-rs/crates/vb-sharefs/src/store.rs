//! The deterministic store model: [`ShareStore`] — read/write/delete/list/
//! stat/mkcol/move over injected abstract [`StorePath`]s — plus a pure in-memory
//! implementation used by the tests and by any driver that wants a
//! deterministic store without a filesystem.
//!
//! The store enforces *structural* integrity (a write needs an existing
//! parent collection, MKCOL refuses an existing target, collections delete
//! recursively). Policy on top — which status an integrity violation maps to,
//! symlink/traversal refusal, root-resource protection, PROPFIND depth
//! expansion — lives in [`crate::service::ShareFs`], mirroring the source's
//! split between `Adapter` (fs) and `Methods/*.js` (HTTP policy).
//!
//! Crucial for confinement: the store is keyed by root-anchored
//! [`StorePath`]s only — "outside the workspace root" is unrepresentable, so
//! a store can never escape it. See [`crate::path`] for why.
use std::collections::BTreeMap;

use crate::model::{EntryKind, EntryStat};
use crate::path::StorePath;

/// Why a store operation was refused (structural integrity, not HTTP policy —
/// see [`crate::service`] for the status mapping).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoreError {
    /// The target does not exist.
    NotFound,
    /// MKCOL would collide with an existing entry.
    Exists,
    /// The target's parent collection does not exist.
    ParentMissing,
    /// The target's parent exists but is not a collection.
    ParentNotCollection,
    /// The entry exists but its kind does not support the operation
    /// (read of a collection, write over a collection, list of a file).
    WrongKind,
    /// The entry is a symlink and the store refuses to act on it
    /// (the service performs the same check earlier; belt and braces).
    Symlink,
    /// The store's own invariants forbid the operation (deleting the root).
    Forbidden,
}

/// A store of share resources. Implementations are expected to be
/// deterministic over [`StorePath`] keys; a real workspace-directory adapter
/// is a future milestone (it maps each segment to one host path component and
/// fails closed on symlinks instead of following them).
pub trait ShareStore {
    /// What the entry at `path` is: its kind plus the live-property data
    /// (`size`/`mtime`) when the store can compute them, or `None` if the path
    /// does not exist. A non-collection ancestor makes the path non-existent
    /// (`None`), exactly like the source's `stat` raising `ENOTDIR` →
    /// `getResource` 404.
    fn stat(&self, path: &StorePath) -> Option<EntryStat>;

    /// The kind of the entry at `path` (convenience over [`Self::stat`] for
    /// callers that do not need the live-property data).
    fn kind(&self, path: &StorePath) -> Option<EntryKind> {
        self.stat(path).map(|stat| stat.kind)
    }

    /// Read a file's bytes. `WrongKind` if the entry is not a file.
    ///
    /// **Buffered by contract** (the caller asked for the bytes); stores
    /// that can serve large files should prefer [`Self::open_read`] so the
    /// wire layer never materializes a file whole (H3 / W5-F2).
    fn read(&self, path: &StorePath) -> Result<Vec<u8>, StoreError>;

    /// Open a file for bounded-chunk streaming reads (the wire layer's GET
    /// path: it fills an 8 KiB-class buffer, writes to the socket, repeats).
    /// Harbors the same errors as [`Self::read`]; the returned reader may
    /// only be used on the thread that opened it. Defaults to a buffered
    /// [`Self::read`] behind a `Cursor` — stores that can stream (the real
    /// filesystem adapter) override it so a large file never exists twice
    /// in memory.
    fn open_read(&self, path: &StorePath) -> Result<Box<dyn std::io::Read + Send>, StoreError> {
        let bytes = self.read(path)?;
        Ok(Box::new(std::io::Cursor::new(bytes)))
    }

    /// Write (create or overwrite) a file at `path`.
    fn write_file(&mut self, path: &StorePath, contents: &[u8]) -> Result<(), StoreError>;

    /// Create a collection at `path` (fails with `Exists` if occupied).
    fn mkcol(&mut self, path: &StorePath) -> Result<(), StoreError>;

    /// Delete a file or collection (collections delete recursively).
    fn delete(&mut self, path: &StorePath) -> Result<(), StoreError>;

    /// Move the entry at `from` onto `to` (the WebDAV MOVE verb). An existing
    /// `to` is replaced (collections recursively — the source's MOVE deletes
    /// a destination collection before moving into its place). Refusals:
    /// `Forbidden` for either endpoint being the root or a self/descendant
    /// move, `NotFound` for a missing `from`, `ParentMissing` /
    /// `ParentNotCollection` for `to`'s parent, `Symlink` for either endpoint
    /// (the service performs the same checks earlier; belt and braces).
    fn move_path(&mut self, from: &StorePath, to: &StorePath) -> Result<(), StoreError>;

    /// Whether `from` and `to` resolve to the **same filesystem entry**
    /// (identity comparison). The default is the structural same-path check:
    /// a pure in-memory store has no identity concept beyond the path itself
    /// ([`MemStore`] keeps it, so the seam costs nothing and stays
    /// deterministic). A real filesystem adapter overrides it with the OS
    /// identity — `(dev, ino)` on Unix, volume identity on Windows — so the
    /// service layer can, without any filesystem knowledge (C-03):
    ///
    /// - refuse 400 a MOVE whose destination **aliases an ancestor** of its
    ///   source (a case-insensitive spelling of a parent/child, which the
    ///   lexical ancestor check misses on APFS/NTFS), and
    /// - skip the `Overwrite: F` refusal when the destination is merely a
    ///   same-entry spelling of the source (a case-only rename is not a
    ///   replacement).
    ///
    /// `Ok(false)` when either side does not exist (a missing entry cannot
    /// be identical to anything).
    fn same_entry(&self, from: &StorePath, to: &StorePath) -> Result<bool, StoreError> {
        Ok(from.segments() == to.segments())
    }

    /// The direct children of a collection (one more segment), sorted
    /// deterministically.
    fn list(&self, path: &StorePath) -> Result<Vec<StorePath>, StoreError>;
}

/// Boxed stores delegate transparently, so `Box<dyn ShareStore + Send>` is
/// itself a `ShareStore` — the type-erasure seam the HTTP server uses to hold
/// either `MemStore` (tests) or a real filesystem store (the worker) without
/// making the wire layer generic.
impl<S: ShareStore + ?Sized> ShareStore for Box<S> {
    fn stat(&self, path: &StorePath) -> Option<EntryStat> {
        (**self).stat(path)
    }
    fn kind(&self, path: &StorePath) -> Option<EntryKind> {
        (**self).kind(path)
    }
    fn read(&self, path: &StorePath) -> Result<Vec<u8>, StoreError> {
        (**self).read(path)
    }
    fn open_read(&self, path: &StorePath) -> Result<Box<dyn std::io::Read + Send>, StoreError> {
        (**self).open_read(path)
    }
    fn write_file(&mut self, path: &StorePath, contents: &[u8]) -> Result<(), StoreError> {
        (**self).write_file(path, contents)
    }
    fn mkcol(&mut self, path: &StorePath) -> Result<(), StoreError> {
        (**self).mkcol(path)
    }
    fn delete(&mut self, path: &StorePath) -> Result<(), StoreError> {
        (**self).delete(path)
    }
    fn move_path(&mut self, from: &StorePath, to: &StorePath) -> Result<(), StoreError> {
        (**self).move_path(from, to)
    }
    fn same_entry(&self, from: &StorePath, to: &StorePath) -> Result<bool, StoreError> {
        (**self).same_entry(from, to)
    }
    fn list(&self, path: &StorePath) -> Result<Vec<StorePath>, StoreError> {
        (**self).list(path)
    }
}

/// An in-memory [`ShareStore`]: a deterministic tree of file/collection/
/// symlink entries keyed by root-anchored segment paths.
///
/// The root is always an existing collection (never stored explicitly, like
/// every adapters' `root`). `seed_*` methods build initial trees for tests
/// and drivers; they bypass the structural checks on purpose.
#[derive(Clone, Debug, Default)]
pub struct MemStore {
    kinds: BTreeMap<StorePath, EntryKind>,
    files: BTreeMap<StorePath, Vec<u8>>,
    /// Seeded modification times (epoch seconds) for entries. `write_file`
    /// never invents a clock value: an entry's mtime is whatever was seeded,
    /// or `None` — keeping the model deterministic. Collections can carry a
    /// seeded mtime too (a filesystem adapter reports directory mtimes;
    /// W5-F1/H2), so parsity tests can mirror both store sides.
    mtimes: BTreeMap<StorePath, u64>,
    /// Seeded modification time for the root collection (the workspace dir's
    /// mtime a filesystem adapter would report; never invented by writes).
    root_mtime: Option<u64>,
}

impl MemStore {
    /// An empty store: just the workspace root collection.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Seed a file (test/init helper; bypasses structural checks). The entry's
    /// size is the contents' length; its mtime stays unavailable unless seeded
    /// via [`Self::seed_file_with_mtime`] / [`Self::set_mtime`].
    pub fn seed_file(&mut self, path: StorePath, contents: impl Into<Vec<u8>>) -> &mut Self {
        debug_assert!(!path.is_root(), "the root cannot be a file");
        self.kinds.insert(path.clone(), EntryKind::File);
        self.files.insert(path, contents.into());
        self
    }

    /// Seed a file with a known modification time (epoch seconds) — the
    /// deterministic stand-in for a filesystem's mtime (test/init helper).
    pub fn seed_file_with_mtime(
        &mut self,
        path: StorePath,
        contents: impl Into<Vec<u8>>,
        mtime: u64,
    ) -> &mut Self {
        self.seed_file(path.clone(), contents);
        self.mtimes.insert(path, mtime);
        self
    }

    /// Record a modification time (epoch seconds) for an existing entry
    /// (test/init helper). Collections may be seeded an mtime too — a
    /// filesystem adapter reports directory mtimes (H2/W5-F1), and parity
    /// tests mirror it.
    pub fn set_mtime(&mut self, path: StorePath, mtime: u64) -> &mut Self {
        self.mtimes.insert(path, mtime);
        self
    }

    /// Record a modification time (epoch seconds) for the root collection —
    /// the workspace dir's mtime a filesystem adapter reports (H2/W5-F1).
    pub fn set_root_mtime(&mut self, mtime: u64) -> &mut Self {
        self.root_mtime = Some(mtime);
        self
    }

    /// Seed a collection (test/init helper).
    pub fn seed_collection(&mut self, path: StorePath) -> &mut Self {
        debug_assert!(!path.is_root(), "the root is always a collection");
        self.kinds.insert(path, EntryKind::Collection);
        self
    }

    /// Seed a symlink entry (test/init helper). The model never follows link
    /// targets — the service refuses every operation through or on them.
    pub fn seed_symlink(&mut self, path: StorePath) -> &mut Self {
        debug_assert!(!path.is_root(), "the root cannot be a symlink");
        self.kinds.insert(path, EntryKind::Symlink);
        self
    }

    /// The bytes recorded for a file path, if any.
    #[must_use]
    pub fn contents(&self, path: &StorePath) -> Option<&[u8]> {
        self.files.get(path).map(Vec::as_slice)
    }

    /// The seeded modification time (epoch seconds) for a path, if any.
    #[must_use]
    pub fn mtime(&self, path: &StorePath) -> Option<u64> {
        self.mtimes.get(path).copied()
    }

    /// All stored non-root entries, in deterministic (segment) order.
    pub fn entries(&self) -> impl Iterator<Item = (&StorePath, EntryKind)> {
        self.kinds.iter().map(|(p, k)| (p, *k))
    }

    /// Remove `path` and every descendant (delete helper).
    fn remove_tree(&mut self, path: &StorePath) {
        let doomed: Vec<StorePath> = self
            .kinds
            .range(path.clone()..)
            .take_while(|(key, _)| key.segments().starts_with(path.segments()))
            .map(|(key, _)| key.clone())
            .collect();
        for key in doomed {
            self.kinds.remove(&key);
            self.files.remove(&key);
            self.mtimes.remove(&key);
        }
    }
}

impl ShareStore for MemStore {
    fn stat(&self, path: &StorePath) -> Option<EntryStat> {
        if path.is_root() {
            return Some(EntryStat {
                kind: EntryKind::Collection,
                size: None,
                mtime: self.root_mtime,
            });
        }
        let kind = self.kinds.get(path).copied()?;
        // Live-property data: files carry size (the recorded contents'
        // length) and whatever mtime was seeded; collections carry only the
        // mtime, when seeded (a filesystem adapter reports directory
        // mtimes; H2/W5-F1).
        let size = if kind == EntryKind::File {
            self.files.get(path).map(|bytes| bytes.len() as u64)
        } else {
            None
        };
        let mtime = self.mtimes.get(path).copied();
        Some(EntryStat { kind, size, mtime })
    }

    fn read(&self, path: &StorePath) -> Result<Vec<u8>, StoreError> {
        match self.kind(path) {
            None => Err(StoreError::NotFound),
            Some(EntryKind::File) => Ok(self.files.get(path).cloned().unwrap_or_default()),
            Some(EntryKind::Collection | EntryKind::Symlink) => Err(StoreError::WrongKind),
        }
    }

    fn write_file(&mut self, path: &StorePath, contents: &[u8]) -> Result<(), StoreError> {
        if path.is_root() {
            // The root is the workspace collection; it cannot be written as a
            // file (the service answers 403 for PUT `/` before this).
            return Err(StoreError::Forbidden);
        }
        match self.kind(&path.parent().expect("non-root has parent")) {
            None => return Err(StoreError::ParentMissing),
            Some(EntryKind::Collection) => {}
            Some(EntryKind::File | EntryKind::Symlink) => {
                return Err(StoreError::ParentNotCollection);
            }
        }
        match self.kind(path) {
            Some(EntryKind::Collection) => return Err(StoreError::WrongKind),
            Some(EntryKind::Symlink) => return Err(StoreError::Symlink),
            Some(EntryKind::File) | None => {}
        }
        self.kinds.insert(path.clone(), EntryKind::File);
        self.files.insert(path.clone(), contents.to_vec());
        Ok(())
    }

    fn mkcol(&mut self, path: &StorePath) -> Result<(), StoreError> {
        if path.is_root() {
            // The root already exists (source: MKCOL `/` → parent-undefined →
            // 403 at the service layer; here defensively "occupied").
            return Err(StoreError::Exists);
        }
        match self.kind(&path.parent().expect("non-root has parent")) {
            None => return Err(StoreError::ParentMissing),
            Some(EntryKind::Collection) => {}
            Some(EntryKind::File | EntryKind::Symlink) => {
                return Err(StoreError::ParentNotCollection);
            }
        }
        if self.kind(path).is_some() {
            return Err(StoreError::Exists);
        }
        self.kinds.insert(path.clone(), EntryKind::Collection);
        Ok(())
    }

    fn delete(&mut self, path: &StorePath) -> Result<(), StoreError> {
        if path.is_root() {
            return Err(StoreError::Forbidden);
        }
        if self.kind(path).is_none() {
            return Err(StoreError::NotFound);
        }
        self.remove_tree(path);
        Ok(())
    }

    fn move_path(&mut self, from: &StorePath, to: &StorePath) -> Result<(), StoreError> {
        if from.is_root() || to.is_root() {
            return Err(StoreError::Forbidden);
        }
        match self.kind(from) {
            None => return Err(StoreError::NotFound),
            Some(EntryKind::Symlink) => return Err(StoreError::Symlink),
            Some(EntryKind::File | EntryKind::Collection) => {}
        }
        match self.kind(&to.parent().expect("non-root has parent")) {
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
        match self.kind(to) {
            Some(EntryKind::Symlink) => return Err(StoreError::Symlink),
            // Replace-on-existing: the destination subtree is deleted first
            // (the source's MOVE recursively deletes a destination
            // collection before moving into its place).
            Some(EntryKind::File | EntryKind::Collection) => self.remove_tree(to),
            None => {}
        }
        // Re-key the whole subtree: kinds, contents, and seeded mtimes all
        // travel with their entries (live-property data follows the entry).
        let subtree: Vec<StorePath> = self
            .kinds
            .range(from.clone()..)
            .take_while(|(key, _)| key.segments().starts_with(from.segments()))
            .map(|(key, _)| key.clone())
            .collect();
        let cut = from.segments().len();
        for key in subtree {
            let mut segments = to.segments().to_vec();
            segments.extend_from_slice(&key.segments()[cut..]);
            let moved = StorePath::from_segments(segments);
            if let Some(kind) = self.kinds.remove(&key) {
                self.kinds.insert(moved.clone(), kind);
            }
            if let Some(bytes) = self.files.remove(&key) {
                self.files.insert(moved.clone(), bytes);
            }
            if let Some(mtime) = self.mtimes.remove(&key) {
                self.mtimes.insert(moved, mtime);
            }
        }
        Ok(())
    }

    fn list(&self, path: &StorePath) -> Result<Vec<StorePath>, StoreError> {
        match self.kind(path) {
            None => return Err(StoreError::NotFound),
            Some(EntryKind::File | EntryKind::Symlink) => return Err(StoreError::WrongKind),
            Some(EntryKind::Collection) => {}
        }
        let depth = path.segments().len() + 1;
        let mut children = Vec::new();
        for (key, _kind) in self.kinds.range(path.clone()..) {
            if !key.segments().starts_with(path.segments()) {
                break;
            }
            if key.segments().len() == depth {
                children.push(key.clone());
            }
        }
        Ok(children)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sp(parts: &[&str]) -> StorePath {
        StorePath::from_segments(parts.iter().map(|s| (*s).to_string()).collect())
    }

    #[test]
    fn same_entry_default_is_structural() {
        // The identity seam's default: a pure in-memory store has no identity
        // beyond the path itself. Equal paths are the same entry exactly when
        // their segments are equal — the case-differing spelling is *not* an
        // alias here (the filesystem adapter decides that; MemStore stays
        // deterministic).
        let store = MemStore::new();
        assert_eq!(store.same_entry(&sp(&["a"]), &sp(&["a"])), Ok(true));
        assert_eq!(store.same_entry(&sp(&["a"]), &sp(&["b"])), Ok(false));
        assert_eq!(store.same_entry(&sp(&["a"]), &sp(&["a", "b"])), Ok(false));
        assert_eq!(store.same_entry(&StorePath::root(), &StorePath::root()), Ok(true));
        // Missing paths are covered by the structural rule too (nothing is
        // "same" that is not the same path).
        assert_eq!(store.same_entry(&sp(&["nope"]), &sp(&["nope"])), Ok(true));
    }

    #[test]
    fn root_is_always_an_existing_collection() {
        let store = MemStore::new();
        assert_eq!(store.kind(&StorePath::root()), Some(EntryKind::Collection));
        assert_eq!(store.list(&StorePath::root()), Ok(vec![]));
    }

    #[test]
    fn write_requires_existing_parent_collection() {
        let mut store = MemStore::new();
        assert_eq!(
            store.write_file(&sp(&["a", "b.txt"]), b"x"),
            Err(StoreError::ParentMissing)
        );
        store.seed_collection(sp(&["a"]));
        assert!(store.write_file(&sp(&["a", "b.txt"]), b"x").is_ok());
        assert_eq!(store.contents(&sp(&["a", "b.txt"])), Some(&b"x"[..]));
    }

    #[test]
    fn write_over_non_collection_parent_is_refused() {
        let mut store = MemStore::new();
        store.seed_file(sp(&["a"]), "file");
        assert_eq!(
            store.write_file(&sp(&["a", "b.txt"]), b"x"),
            Err(StoreError::ParentNotCollection)
        );
        // A symlink parent is likewise not a collection.
        let mut store = MemStore::new();
        store.seed_symlink(sp(&["link"]));
        assert_eq!(
            store.write_file(&sp(&["link", "b.txt"]), b"x"),
            Err(StoreError::ParentNotCollection)
        );
    }

    #[test]
    fn write_over_symlink_or_collection_is_refused() {
        let mut store = MemStore::new();
        store.seed_collection(sp(&["dir"]));
        assert_eq!(
            store.write_file(&sp(&["dir"]), b"x"),
            Err(StoreError::WrongKind)
        );
        store.seed_symlink(sp(&["link"]));
        assert_eq!(
            store.write_file(&sp(&["link"]), b"x"),
            Err(StoreError::Symlink)
        );
        // The root cannot be written as a file either.
        assert_eq!(
            store.write_file(&StorePath::root(), b"x"),
            Err(StoreError::Forbidden)
        );
    }

    #[test]
    fn mkcol_refuses_occupied_and_missing_parent() {
        let mut store = MemStore::new();
        store.seed_file(sp(&["f"]), "x");
        store.seed_collection(sp(&["d"]));
        assert_eq!(store.mkcol(&sp(&["f"])), Err(StoreError::Exists));
        assert_eq!(store.mkcol(&sp(&["d"])), Err(StoreError::Exists));
        assert_eq!(store.mkcol(&sp(&["a", "b"])), Err(StoreError::ParentMissing));
        store.seed_file(sp(&["p"]), vec![]);
        assert_eq!(store.mkcol(&sp(&["p", "c"])), Err(StoreError::ParentNotCollection));
        assert_eq!(store.mkcol(&StorePath::root()), Err(StoreError::Exists));
    }

    #[test]
    fn delete_is_recursive_and_root_is_protected() {
        let mut store = MemStore::new();
        store.seed_collection(sp(&["a"]));
        store.seed_file(sp(&["a", "b.txt"]), "b");
        store.seed_file(sp(&["a", "c.txt"]), "c");
        store.seed_file(sp(&["top.txt"]), "t");
        assert_eq!(store.delete(&StorePath::root()), Err(StoreError::Forbidden));
        assert_eq!(store.delete(&sp(&["missing"])), Err(StoreError::NotFound));
        assert!(store.delete(&sp(&["a"])).is_ok());
        assert_eq!(store.kind(&sp(&["a"])), None);
        assert_eq!(store.kind(&sp(&["a", "b.txt"])), None);
        assert_eq!(store.kind(&sp(&["top.txt"])), Some(EntryKind::File));
        assert_eq!(store.contents(&sp(&["top.txt"])), Some(&b"t"[..]));
    }

    #[test]
    fn list_returns_direct_children_only_sorted() {
        let mut store = MemStore::new();
        store.seed_collection(sp(&["a"]));
        store.seed_file(sp(&["a", "z.txt"]), vec![]);
        store.seed_file(sp(&["a", "b.txt"]), vec![]);
        store.seed_collection(sp(&["a", "sub"]));
        store.seed_file(sp(&["a", "sub", "deep.txt"]), vec![]);
        store.seed_file(sp(&["other.txt"]), vec![]);
        let children = store.list(&sp(&["a"])).expect("collection");
        let names: Vec<Vec<&str>> = children
            .iter()
            .map(|c| c.segments().iter().map(String::as_str).collect())
            .collect();
        assert_eq!(names, vec![vec!["a", "b.txt"], vec!["a", "sub"], vec!["a", "z.txt"]]);
        assert_eq!(
            store.list(&sp(&["a", "b.txt"])),
            Err(StoreError::WrongKind),
            "listing a file is WrongKind"
        );
        assert_eq!(store.list(&sp(&["nope"])), Err(StoreError::NotFound));
    }

    #[test]
    fn every_entry_is_root_anchored_by_construction() {
        // Confinement: seeds are the only way to create entries, and all keys
        // are StorePaths built from segment lists — none can escape the root.
        let mut store = MemStore::new();
        for (parts, kind) in [
            (vec!["a"], EntryKind::Collection),
            (vec!["a", "b.txt"], EntryKind::File),
            (vec!["link"], EntryKind::Symlink),
        ] {
            let p = sp(&parts);
            match kind {
                EntryKind::File => store.seed_file(p, vec![]),
                EntryKind::Collection => store.seed_collection(p),
                EntryKind::Symlink => store.seed_symlink(p),
            };
        }
        for (path, kind) in store.entries() {
            assert!(!path.is_root());
            assert_eq!(store.kind(path), Some(kind));
            // Every key's url is share-relative (starts with exactly one '/').
            let url = path.to_url();
            assert!(url.starts_with('/') && !url.starts_with("//"), "{url}");
        }
    }

    #[test]
    fn stat_reports_size_and_seeded_mtime_for_files() {
        let mut store = MemStore::new();
        store.seed_file(sp(&["plain.txt"]), b"hello");
        store.seed_file_with_mtime(sp(&["timed.txt"]), b"hello world", 1_769_430_000);
        store.seed_collection(sp(&["dir"]));

        // A seeded file without an explicit mtime: size known, mtime absent.
        assert_eq!(
            store.stat(&sp(&["plain.txt"])),
            Some(EntryStat {
                kind: EntryKind::File,
                size: Some(5),
                mtime: None,
            })
        );
        assert_eq!(
            store.stat(&sp(&["timed.txt"])),
            Some(EntryStat {
                kind: EntryKind::File,
                size: Some(11),
                mtime: Some(1_769_430_000),
            })
        );
        // Collections and the root carry no live-property data.
        assert_eq!(
            store.stat(&sp(&["dir"])),
            Some(EntryStat::kind_only(EntryKind::Collection))
        );
        assert_eq!(
            store.stat(&StorePath::root()),
            Some(EntryStat::kind_only(EntryKind::Collection))
        );
        assert_eq!(store.stat(&sp(&["missing"])), None);
    }

    #[test]
    fn write_file_tracks_size_and_preserves_seeded_mtime() {
        let mut store = MemStore::new();
        store.write_file(&sp(&["f.txt"]), b"abc").expect("write");
        assert_eq!(
            store.stat(&sp(&["f.txt"])),
            Some(EntryStat {
                kind: EntryKind::File,
                size: Some(3),
                mtime: None,
            }),
            "size follows the written bytes; no clock value is invented"
        );
        store.set_mtime(sp(&["f.txt"]), 42);
        store.write_file(&sp(&["f.txt"]), b"abcdefgh").expect("overwrite");
        assert_eq!(
            store.stat(&sp(&["f.txt"])),
            Some(EntryStat {
                kind: EntryKind::File,
                size: Some(8),
                mtime: Some(42),
            })
        );
        assert_eq!(store.mtime(&sp(&["f.txt"])), Some(42));
    }

    #[test]
    fn delete_removes_live_prop_data() {
        let mut store = MemStore::new();
        store.seed_file_with_mtime(sp(&["gone.txt"]), b"x", 7);
        store.delete(&sp(&["gone.txt"])).expect("delete");
        store.seed_file_with_mtime(sp(&["back.txt"]), b"x", 7);
        store.delete(&sp(&["back.txt"])).expect("delete again");
        assert_eq!(store.mtime(&sp(&["gone.txt"])), None);
        assert_eq!(store.mtime(&sp(&["back.txt"])), None);
    }

    #[test]
    fn move_path_rekeys_subtree_with_live_prop_data() {
        let mut store = MemStore::new();
        store.seed_collection(sp(&["src"]));
        store.seed_file_with_mtime(sp(&["src", "a.txt"]), b"aaa", 11);
        store.seed_collection(sp(&["src", "inner"]));
        store.seed_file(sp(&["src", "inner", "deep.txt"]), b"deep");
        store.seed_file(sp(&["keep.txt"]), b"k");
        assert!(store.move_path(&sp(&["src"]), &sp(&["dst"])).is_ok());
        // The whole subtree moved, live-property data included.
        assert_eq!(store.kind(&sp(&["src"])), None);
        assert_eq!(store.kind(&sp(&["src", "a.txt"])), None);
        assert_eq!(store.kind(&sp(&["dst"])), Some(EntryKind::Collection));
        assert_eq!(store.contents(&sp(&["dst", "a.txt"])), Some(&b"aaa"[..]));
        assert_eq!(store.mtime(&sp(&["dst", "a.txt"])), Some(11));
        assert_eq!(store.kind(&sp(&["dst", "inner"])), Some(EntryKind::Collection));
        assert_eq!(store.contents(&sp(&["dst", "inner", "deep.txt"])), Some(&b"deep"[..]));
        // Neighbours are untouched.
        assert_eq!(store.kind(&sp(&["keep.txt"])), Some(EntryKind::File));
    }

    #[test]
    fn move_path_replaces_existing_destination_recursively() {
        let mut store = MemStore::new();
        store.seed_file(sp(&["tmp.txt"]), b"new");
        store.seed_collection(sp(&["file.txt"]));
        store.seed_file(sp(&["file.txt", "stale.txt"]), b"stale");
        assert!(store.move_path(&sp(&["tmp.txt"]), &sp(&["file.txt"])).is_ok());
        // The destination collection (and its children) were replaced by the
        // source file — MOVE-over-existing deletes the destination first.
        assert_eq!(store.kind(&sp(&["file.txt"])), Some(EntryKind::File));
        assert_eq!(store.contents(&sp(&["file.txt"])), Some(&b"new"[..]));
        assert_eq!(store.kind(&sp(&["file.txt", "stale.txt"])), None);
        assert_eq!(store.kind(&sp(&["tmp.txt"])), None);
    }

    #[test]
    fn move_path_refuses_root_missing_source_and_bad_destination_parents() {
        let mut store = MemStore::new();
        store.seed_file(sp(&["f.txt"]), b"x");
        store.seed_collection(sp(&["dir"]));
        store.seed_symlink(sp(&["link"]));
        // Root on either side is refused.
        assert_eq!(store.move_path(&StorePath::root(), &sp(&["x"])), Err(StoreError::Forbidden));
        assert_eq!(store.move_path(&sp(&["f.txt"]), &StorePath::root()), Err(StoreError::Forbidden));
        // Missing source.
        assert_eq!(store.move_path(&sp(&["missing"]), &sp(&["x"])), Err(StoreError::NotFound));
        // Symlink on either endpoint.
        assert_eq!(store.move_path(&sp(&["link"]), &sp(&["x"])), Err(StoreError::Symlink));
        store.seed_file(sp(&["link2.txt"]), b"y");
        store.seed_symlink(sp(&["target.txt"]));
        assert_eq!(
            store.move_path(&sp(&["link2.txt"]), &sp(&["target.txt"])),
            Err(StoreError::Symlink)
        );
        // Destination parent missing / not a collection.
        assert_eq!(
            store.move_path(&sp(&["f.txt"]), &sp(&["no", "such.txt"])),
            Err(StoreError::ParentMissing)
        );
        assert_eq!(
            store.move_path(&sp(&["f.txt"]), &sp(&["f.txt", "x"])),
            Err(StoreError::ParentNotCollection)
        );
        // Self-move and move-into-own-descendant are refused (the service
        // 400s these first; the store refuses them structurally).
        assert_eq!(store.move_path(&sp(&["dir"]), &sp(&["dir"])), Err(StoreError::Forbidden));
        assert_eq!(
            store.move_path(&sp(&["dir"]), &sp(&["dir", "sub"])),
            Err(StoreError::Forbidden)
        );
        // Nothing was disturbed by the refusals.
        assert_eq!(store.kind(&sp(&["f.txt"])), Some(EntryKind::File));
        assert_eq!(store.kind(&sp(&["dir"])), Some(EntryKind::Collection));
    }
}
