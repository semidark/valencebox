//! The deterministic store model: [`ShareStore`] — read/write/delete/list/
//! stat/mkcol over injected abstract [`StorePath`]s — plus a pure in-memory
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

use crate::model::EntryKind;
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
    /// The kind of the entry at `path`, or `None` if it does not exist.
    /// A non-collection ancestor makes the path non-existent (`None`), exactly
    /// like the source's `stat` raising `ENOTDIR` → `getResource` 404.
    fn stat(&self, path: &StorePath) -> Option<EntryKind>;

    /// Read a file's bytes. `WrongKind` if the entry is not a file.
    fn read(&self, path: &StorePath) -> Result<Vec<u8>, StoreError>;

    /// Write (create or overwrite) a file at `path`.
    fn write_file(&mut self, path: &StorePath, contents: &[u8]) -> Result<(), StoreError>;

    /// Create a collection at `path` (fails with `Exists` if occupied).
    fn mkcol(&mut self, path: &StorePath) -> Result<(), StoreError>;

    /// Delete a file or collection (collections delete recursively).
    fn delete(&mut self, path: &StorePath) -> Result<(), StoreError>;

    /// The direct children of a collection (one more segment), sorted
    /// deterministically.
    fn list(&self, path: &StorePath) -> Result<Vec<StorePath>, StoreError>;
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
}

impl MemStore {
    /// An empty store: just the workspace root collection.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Seed a file (test/init helper; bypasses structural checks).
    pub fn seed_file(&mut self, path: StorePath, contents: impl Into<Vec<u8>>) -> &mut Self {
        debug_assert!(!path.is_root(), "the root cannot be a file");
        self.kinds.insert(path.clone(), EntryKind::File);
        self.files.insert(path, contents.into());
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

    /// The kind recorded for a path (same as [`ShareStore::stat`]).
    #[must_use]
    pub fn kind(&self, path: &StorePath) -> Option<EntryKind> {
        self.stat(path)
    }

    /// The bytes recorded for a file path, if any.
    #[must_use]
    pub fn contents(&self, path: &StorePath) -> Option<&[u8]> {
        self.files.get(path).map(Vec::as_slice)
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
        }
    }
}

impl ShareStore for MemStore {
    fn stat(&self, path: &StorePath) -> Option<EntryKind> {
        if path.is_root() {
            return Some(EntryKind::Collection);
        }
        self.kinds.get(path).copied()
    }

    fn read(&self, path: &StorePath) -> Result<Vec<u8>, StoreError> {
        match self.stat(path) {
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
        match self.stat(&path.parent().expect("non-root has parent")) {
            None => return Err(StoreError::ParentMissing),
            Some(EntryKind::Collection) => {}
            Some(EntryKind::File | EntryKind::Symlink) => {
                return Err(StoreError::ParentNotCollection);
            }
        }
        match self.stat(path) {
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
        match self.stat(&path.parent().expect("non-root has parent")) {
            None => return Err(StoreError::ParentMissing),
            Some(EntryKind::Collection) => {}
            Some(EntryKind::File | EntryKind::Symlink) => {
                return Err(StoreError::ParentNotCollection);
            }
        }
        if self.stat(path).is_some() {
            return Err(StoreError::Exists);
        }
        self.kinds.insert(path.clone(), EntryKind::Collection);
        Ok(())
    }

    fn delete(&mut self, path: &StorePath) -> Result<(), StoreError> {
        if path.is_root() {
            return Err(StoreError::Forbidden);
        }
        if self.stat(path).is_none() {
            return Err(StoreError::NotFound);
        }
        self.remove_tree(path);
        Ok(())
    }

    fn list(&self, path: &StorePath) -> Result<Vec<StorePath>, StoreError> {
        match self.stat(path) {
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
    fn root_is_always_an_existing_collection() {
        let store = MemStore::new();
        assert_eq!(store.stat(&StorePath::root()), Some(EntryKind::Collection));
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
        assert_eq!(store.stat(&sp(&["a"])), None);
        assert_eq!(store.stat(&sp(&["a", "b.txt"])), None);
        assert_eq!(store.stat(&sp(&["top.txt"])), Some(EntryKind::File));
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
}
