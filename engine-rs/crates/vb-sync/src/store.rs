//! The injected store seam: abstract directory stat/readdir plus an
//! in-memory implementation. **No real filesystem anywhere in this crate.**
//!
//! Oracle: `workspace-sync.sh` decides what the guest can see with exactly
//! two primitives — `mountpoint -q /host-workspace` (the mount point
//! exists) and `ls /host-workspace` (opendir only, no child stats) — and
//! unison's `dirFastCheck` compares one `stat()` (mtime + inode) against its
//! archive. [`WorkspaceProbe`] models those two operations;
//! [`probe_host_mount`] maps them to the oracle's `host_ws_ok()` health
//! verdict, including the stale-FUSE case (mount point present, every I/O
//! fails with ENOTCONN — "Transport endpoint is not connected").
//!
//! All times are caller-supplied milliseconds (monotonic by convention);
//! the store never reads a clock.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Display, Formatter};

use crate::path::RelPath;

/// A directory (or file) stat, reduced to the fields unison/davfs2 decisions
/// actually consume: inode identity and mtime (plus size for file nodes).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct DirStat {
    pub inode: u64,
    pub mtime_ms: u64,
    pub size: u64,
}

/// Entry kind, as `readdir` reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EntryKind {
    File,
    Dir,
}

/// One `readdir` result: name, kind and stat.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct DirEntry {
    pub name: String,
    pub kind: EntryKind,
    pub stat: DirStat,
}

/// Why a probe failed. `NotConnected` is the stale davfs2 FUSE endpoint
/// (ENOTCONN): `mountpoint -q` passes but any I/O fails.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ProbeError {
    NotFound,
    NotConnected,
    Other,
}

impl Display for ProbeError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            ProbeError::NotFound => f.write_str("not found"),
            ProbeError::NotConnected => f.write_str("transport endpoint is not connected"),
            ProbeError::Other => f.write_str("probe failed"),
        }
    }
}

impl std::error::Error for ProbeError {}

/// The abstract stat/readdir seam (no fs in this crate — adapters live
/// elsewhere). Implementations must be deterministic: no clocks, no IO
/// beyond the injected state.
pub trait WorkspaceProbe {
    /// `stat()` of a path (the operation unison's `dirFastCheck` and
    /// davfs2's cached mtime revolve around).
    fn stat_dir(&self, path: &RelPath) -> Result<DirStat, ProbeError>;

    /// `readdir()` of a directory, sorted by name for determinism. The
    /// oracle's heartbeat is opendir-only (no child stats); the seam returns
    /// child stats too so richer scans can be modelled, but the heartbeat
    /// model only ever uses the fact that an opendir happened.
    fn read_dir(&self, path: &RelPath) -> Result<Vec<DirEntry>, ProbeError>;
}

#[derive(Clone, Debug)]
struct Node {
    kind: EntryKind,
    stat: DirStat,
    children: BTreeSet<String>,
}

/// In-memory [`WorkspaceProbe`]: a seeded directory tree plus a
/// mount-lost switch. Parents are auto-created on `mkdir`/`write_file`
/// (mirroring `mkdirSync(..., { recursive: true })` in `workspace.ts`), so
/// seeding order does not matter.
#[derive(Clone, Debug, Default)]
pub struct InMemoryWorkspace {
    nodes: BTreeMap<RelPath, Node>,
    mount_lost: bool,
    next_inode: u64,
}

/// Split a non-root path into (parent, last segment).
fn split_parent(path: &RelPath) -> Option<(RelPath, String)> {
    let segments = path.segments();
    if segments.is_empty() {
        return None;
    }
    let name = segments[segments.len() - 1].clone();
    let mut parent = RelPath::root();
    for segment in &segments[..segments.len() - 1] {
        parent = parent.child(segment).ok()?;
    }
    Some((parent, name))
}

impl InMemoryWorkspace {
    /// An empty workspace with only the root node.
    pub fn new() -> Self {
        let mut this = Self::default();
        this.create_dir(&RelPath::root());
        this
    }

    /// Create a directory node if missing and link it into its (already
    /// existing) parent. The root has no parent and is handled here too.
    fn ensure_dir(&mut self, path: RelPath) {
        if self.nodes.contains_key(&path) {
            return;
        }
        let inode = self.fresh_inode();
        self.nodes.insert(
            path.clone(),
            Node { kind: EntryKind::Dir, stat: DirStat { inode, mtime_ms: 0, size: 0 }, children: BTreeSet::new() },
        );
        if let Some((parent, name)) = split_parent(&path) {
            if let Some(node) = self.nodes.get_mut(&parent) {
                node.children.insert(name);
            }
        }
    }

    /// Create (or ensure) a directory, auto-creating parents.
    pub fn mkdir(&mut self, path: &RelPath) {
        self.create_dir(path);
    }

    /// Create (or replace) a file with the given mtime/size, auto-creating
    /// parent dirs.
    pub fn write_file(&mut self, path: &RelPath, mtime_ms: u64, size: u64) {
        let parent = split_parent(path).map(|(parent, _)| parent).unwrap_or_else(RelPath::root);
        self.create_dir(&parent);
        let inode = self.fresh_inode();
        self.insert(path, EntryKind::File, DirStat { inode, mtime_ms, size });
    }

    /// Change a node's mtime/inode (the `dirFastCheck` inputs).
    pub fn set_stat(&mut self, path: &RelPath, inode: u64, mtime_ms: u64) -> bool {
        match self.nodes.get_mut(path) {
            Some(node) => {
                node.stat.inode = inode;
                node.stat.mtime_ms = mtime_ms;
                true
            }
            None => false,
        }
    }

    /// Remove a node (recursively for dirs); returns whether it existed.
    /// The root can never be removed.
    pub fn remove(&mut self, path: &RelPath) -> bool {
        if path.is_root() || !self.nodes.contains_key(path) {
            return false;
        }
        let children: Vec<String> = self
            .nodes
            .get(path)
            .map(|node| node.children.iter().cloned().collect())
            .unwrap_or_default();
        for name in children {
            if let Ok(child) = path.child(&name) {
                self.remove(&child);
            }
        }
        self.nodes.remove(path);
        if let Some((parent, name)) = split_parent(path) {
            if let Some(node) = self.nodes.get_mut(&parent) {
                node.children.remove(&name);
            }
        }
        true
    }

    /// Flip the stale-mount switch: while set, every probe returns
    /// [`ProbeError::NotConnected`] (the oracle's ENOTCONN davfs2 endpoint).
    pub fn set_mount_lost(&mut self, lost: bool) {
        self.mount_lost = lost;
    }

    fn fresh_inode(&mut self) -> u64 {
        self.next_inode += 1;
        self.next_inode
    }

    /// Ensure `path` exists as a directory, creating every missing ancestor
    /// top-down so each node is linked into its (already existing) parent.
    /// The root is always ensured first.
    fn create_dir(&mut self, path: &RelPath) {
        self.ensure_dir(RelPath::root());
        for depth in 1..=path.segments().len() {
            let mut ancestor = RelPath::root();
            for segment in &path.segments()[..depth] {
                ancestor = ancestor.child(segment).unwrap();
            }
            self.ensure_dir(ancestor);
        }
    }

    fn insert(&mut self, path: &RelPath, kind: EntryKind, stat: DirStat) {
        self.nodes.insert(
            path.clone(),
            Node { kind, stat, children: BTreeSet::new() },
        );
        if let Some((parent, name)) = split_parent(path) {
            if let Some(node) = self.nodes.get_mut(&parent) {
                node.children.insert(name);
            }
        }
    }
}

impl WorkspaceProbe for InMemoryWorkspace {
    fn stat_dir(&self, path: &RelPath) -> Result<DirStat, ProbeError> {
        if self.mount_lost {
            return Err(ProbeError::NotConnected);
        }
        self.nodes
            .get(path)
            .map(|node| node.stat)
            .ok_or(ProbeError::NotFound)
    }

    fn read_dir(&self, path: &RelPath) -> Result<Vec<DirEntry>, ProbeError> {
        if self.mount_lost {
            return Err(ProbeError::NotConnected);
        }
        let node = self.nodes.get(path).ok_or(ProbeError::NotFound)?;
        if node.kind != EntryKind::Dir {
            return Err(ProbeError::Other); // ENOTDIR
        }
        let mut entries = Vec::new();
        for name in &node.children {
            let child = path.child(name).unwrap();
            let node = self
                .nodes
                .get(&child)
                .ok_or(ProbeError::NotFound)?;
            entries.push(DirEntry {
                name: name.clone(),
                kind: node.kind,
                stat: node.stat,
            });
        }
        Ok(entries)
    }
}

/// The oracle's `host_ws_ok()`: `mountpoint -q /host-workspace` (the mount
/// point exists) followed by `ls /host-workspace` (a bare opendir). A stale
/// davfs2 mount passes the first check but every I/O returns ENOTCONN.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HostMountHealth {
    Healthy,
    StaleMount,
    Absent,
    Unusable,
}

pub fn probe_host_mount(probe: &dyn WorkspaceProbe, root: &RelPath) -> HostMountHealth {
    match probe.stat_dir(root) {
        Ok(_) => match probe.read_dir(root) {
            Ok(_) => HostMountHealth::Healthy,
            Err(ProbeError::NotConnected) => HostMountHealth::StaleMount,
            Err(_) => HostMountHealth::Unusable,
        },
        // A stale davfs2 endpoint fails stat with ENOTCONN too; only a
        // genuine miss is "absent".
        Err(ProbeError::NotConnected) => HostMountHealth::StaleMount,
        Err(ProbeError::NotFound) => HostMountHealth::Absent,
        Err(ProbeError::Other) => HostMountHealth::Unusable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_exists_and_is_listable() {
        let ws = InMemoryWorkspace::new();
        let root = RelPath::root();
        assert_eq!(ws.stat_dir(&root).unwrap().inode, 1);
        assert!(ws.read_dir(&root).unwrap().is_empty());
    }

    #[test]
    fn write_file_creates_parents_and_links() {
        let mut ws = InMemoryWorkspace::new();
        ws.write_file(&RelPath::parse("a/b/c.txt").unwrap(), 100, 7);
        let entries = ws.read_dir(&RelPath::parse("a/b").unwrap()).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "c.txt");
        assert_eq!(entries[0].kind, EntryKind::File);
        assert_eq!(entries[0].stat.mtime_ms, 100);
        assert_eq!(entries[0].stat.size, 7);
        // The intermediate dir shows up under its parent.
        let under_a = ws.read_dir(&RelPath::parse("a").unwrap()).unwrap();
        assert_eq!(under_a.len(), 1);
        assert_eq!(under_a[0].name, "b");
        assert_eq!(under_a[0].kind, EntryKind::Dir);
    }

    #[test]
    fn read_dir_is_sorted_and_typed() {
        let mut ws = InMemoryWorkspace::new();
        ws.mkdir(&RelPath::parse("sub").unwrap());
        ws.write_file(&RelPath::parse("b.txt").unwrap(), 1, 1);
        ws.write_file(&RelPath::parse("a.txt").unwrap(), 2, 2);
        let entries = ws.read_dir(&RelPath::root()).unwrap();
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["a.txt", "b.txt", "sub"]);
        assert_eq!(entries[2].kind, EntryKind::Dir);
    }

    #[test]
    fn missing_paths_are_not_found() {
        let ws = InMemoryWorkspace::new();
        assert_eq!(ws.stat_dir(&RelPath::parse("nope").unwrap()), Err(ProbeError::NotFound));
        assert_eq!(ws.read_dir(&RelPath::parse("nope").unwrap()), Err(ProbeError::NotFound));
    }

    #[test]
    fn read_dir_on_a_file_is_enotdir() {
        let mut ws = InMemoryWorkspace::new();
        ws.write_file(&RelPath::parse("f.txt").unwrap(), 1, 1);
        // stat is kind-agnostic; readdir on a file is the ENOTDIR case.
        assert!(ws.stat_dir(&RelPath::parse("f.txt").unwrap()).is_ok());
        assert_eq!(ws.read_dir(&RelPath::parse("f.txt").unwrap()), Err(ProbeError::Other));
    }

    #[test]
    fn mount_lost_fails_every_probe_with_not_connected() {
        let mut ws = InMemoryWorkspace::new();
        ws.write_file(&RelPath::parse("x.txt").unwrap(), 1, 1);
        ws.set_mount_lost(true);
        assert_eq!(ws.stat_dir(&RelPath::root()), Err(ProbeError::NotConnected));
        assert_eq!(ws.read_dir(&RelPath::root()), Err(ProbeError::NotConnected));
        assert_eq!(probe_host_mount(&ws, &RelPath::root()), HostMountHealth::StaleMount);
    }

    #[test]
    fn probe_host_mount_maps_oracle_health() {
        let mut ws = InMemoryWorkspace::new();
        assert_eq!(probe_host_mount(&ws, &RelPath::root()), HostMountHealth::Healthy);
        ws.set_mount_lost(true);
        assert_eq!(probe_host_mount(&ws, &RelPath::root()), HostMountHealth::StaleMount);
        // Absent: a workspace whose root node does not exist at all.
        let empty = InMemoryWorkspace::default();
        assert_eq!(probe_host_mount(&empty, &RelPath::root()), HostMountHealth::Absent);
    }

    #[test]
    fn set_stat_changes_fast_check_inputs() {
        let mut ws = InMemoryWorkspace::new();
        let before = ws.stat_dir(&RelPath::root()).unwrap();
        assert!(ws.set_stat(&RelPath::root(), 9, 500));
        let after = ws.stat_dir(&RelPath::root()).unwrap();
        assert_ne!(before, after);
        assert!(!ws.set_stat(&RelPath::parse("ghost").unwrap(), 1, 1));
    }

    #[test]
    fn remove_unlinks_recursively() {
        let mut ws = InMemoryWorkspace::new();
        ws.write_file(&RelPath::parse("keep/d.txt").unwrap(), 1, 1);
        ws.write_file(&RelPath::parse("gone/a.txt").unwrap(), 1, 1);
        ws.write_file(&RelPath::parse("gone/b/c.txt").unwrap(), 1, 1);
        assert!(ws.remove(&RelPath::parse("gone").unwrap()));
        assert!(!ws.remove(&RelPath::parse("gone").unwrap()));
        assert!(!ws.remove(&RelPath::root()));
        let remaining = ws.read_dir(&RelPath::root()).unwrap();
        let names: Vec<&str> = remaining.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["keep"]);
    }

    #[test]
    fn seeding_order_does_not_matter() {
        let mut ws = InMemoryWorkspace::new();
        ws.write_file(&RelPath::parse("deep/nested/file.txt").unwrap(), 5, 5);
        ws.mkdir(&RelPath::parse("deep/other").unwrap());
        let entries = ws.read_dir(&RelPath::parse("deep").unwrap()).unwrap();
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["nested", "other"]);
    }
}