//! MemStore ↔ DiskStore parity: the same tree — same entries, same sizes,
//! same mtimes — must produce byte-identical PROPFIND 207 bodies through
//! `ShareFs` + this crate's multistatus adapter. The DiskStore side pins real
//! file mtimes with `std::fs::FileTimes` (no external crates), so both stores
//! carry provably identical live-property data before rendering.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use vb_share::method::WebDavMethod;
use vb_share::path::{normalize_target, NormalizedPath};
use vb_share_fs::DiskStore;
use vb_share_http::multistatus::render_propfind;
use vb_sharefs::model::{BodyClass, PropfindDepth, PropfindEntry};
use vb_sharefs::path::StorePath;
use vb_sharefs::service::ShareFs;
use vb_sharefs::store::{MemStore, ShareStore};

/// The pinned mtime both stores carry: `Mon, 26 Jan 2026 12:20:00 GMT`.
const MTIME: u64 = 1_769_430_000;
const MTIME_WIRE: &str = "Mon, 26 Jan 2026 12:20:00 GMT";

/// The frozen guest's davfs2 selection.
const DAVFS2_BODY: &[u8] = br#"<D:propfind xmlns:D="DAV:"><D:prop><D:resourcetype/><D:getcontentlength/><D:getlastmodified/></D:prop></D:propfind>"#;

/// A unique temp dir removed on drop (test hygiene, mirrors vb-share-fs).
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "vb-share-http-parity-{tag}-{}-{}",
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

fn sp(parts: &[&str]) -> StorePath {
    StorePath::from_segments(parts.iter().map(|s| (*s).to_string()).collect())
}

fn np(raw: &str) -> NormalizedPath {
    normalize_target(raw).expect("valid target")
}

/// The tree: `/note.txt` ("hello", mtime `MTIME`), `/sub/` (collection),
/// `/sub/deep.txt` ("deep content", mtime `MTIME`).
fn mem_store() -> MemStore {
    let mut store = MemStore::new();
    store.seed_file_with_mtime(sp(&["note.txt"]), b"hello", MTIME);
    store.seed_collection(sp(&["sub"]));
    store.seed_file_with_mtime(sp(&["sub", "deep.txt"]), b"deep content", MTIME);
    store
}

fn disk_store(dir: &Path) -> DiskStore {
    let mut store = DiskStore::new(dir.to_path_buf());
    store.mkcol(&sp(&["sub"])).expect("mkcol");
    store.write_file(&sp(&["note.txt"]), b"hello").expect("write");
    store.write_file(&sp(&["sub", "deep.txt"]), b"deep content").expect("write");
    for name in ["note.txt", "sub/deep.txt"] {
        let file = File::options()
            .write(true)
            .open(dir.join(name))
            .expect("open for set_times");
        file.set_times(
            std::fs::FileTimes::new()
                .set_modified(UNIX_EPOCH + Duration::from_secs(MTIME)),
        )
        .expect("set_times");
    }
    store
}

fn propfind_entries<S: ShareStore>(store: S) -> Vec<PropfindEntry> {
    let mut fs = ShareFs::new(store);
    let outcome = fs.handle(&WebDavMethod::Propfind, &np("/"), PropfindDepth::Infinity, None);
    match outcome.body {
        BodyClass::Multistatus { entries } => entries,
        other => panic!("expected multistatus, got {other:?}"),
    }
}

#[test]
fn mem_and_disk_stores_render_identical_propfind_bodies() {
    let tmp = TempDir::new("parity");
    let disk_entries = propfind_entries(disk_store(tmp.path()));
    let mem_entries = propfind_entries(mem_store());
    assert_eq!(disk_entries, mem_entries, "store data must match");

    let disk_xml = render_propfind(&disk_entries, Some(DAVFS2_BODY)).expect("render disk");
    let mem_xml = render_propfind(&mem_entries, Some(DAVFS2_BODY)).expect("render mem");
    assert_eq!(disk_xml, mem_xml, "identical data must render byte-identically");

    // The exact values are present (not merely equal to each other): both
    // files answer 200 with their size and the pinned RFC 1123 date.
    assert!(disk_xml.contains("<getcontentlength>5</getcontentlength>"), "{disk_xml}");
    assert!(disk_xml.contains("<getcontentlength>12</getcontentlength>"), "{disk_xml}");
    assert_eq!(
        disk_xml.matches(&format!("<getlastmodified>{MTIME_WIRE}</getlastmodified>")).count(),
        2
    );
}

#[test]
fn collection_responses_group_length_and_mtime_into_404() {
    // Same tree, davfs2 selection: the two files answer 200; the root and
    // /sub/ (collections) get the grouped 404 propstat (the oracle's shape
    // for properties a resource does not expose).
    let entries = propfind_entries(mem_store());
    let xml = render_propfind(&entries, Some(DAVFS2_BODY)).expect("render");
    assert_eq!(
        xml.matches(
            "<propstat><status>HTTP/1.1 404 Not Found</status><responsedescription>The getcontentlength, getlastmodified properties were not found.</responsedescription><prop><getcontentlength/><getlastmodified/></prop></propstat>"
        )
        .count(),
        2,
        "{xml}"
    );
    assert_eq!(
        xml.matches(&format!("<getlastmodified>{MTIME_WIRE}</getlastmodified>")).count(),
        2
    );
}
