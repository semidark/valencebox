//! MemStore ↔ DiskStore parity: the same tree — same entries, same sizes,
//! same mtimes — must produce byte-identical PROPFIND 207 bodies through
//! `ShareFs` + this crate's multistatus adapter. The DiskStore side pins real
//! file *and* collection mtimes with `std::fs::FileTimes` (no external
//! crates), so both stores carry provably identical live-property data
//! before rendering — collections included (H2/W5-F1: the oracle serves
//! `stats.mtime` for every resource, so directory mtimes must render as
//! `getlastmodified`).

// `File::open` is only the pin_mtime path on non-Windows (see pin_mtime's
// cfg split); on Windows the write-open uses OpenOptions directly.
#[cfg(not(windows))]
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use vb_share::method::WebDavMethod;
use vb_share::path::{normalize_target, NormalizedPath};
use vb_share_fs::DiskStore;
use vb_share_http::multistatus::render_propfind;
use vb_sharefs::model::{BodyClass, PropfindDepth, PropfindEntry};
#[cfg(not(unix))]
use vb_sharefs::model::EntryKind;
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

/// The tree: `/note.txt` ("hello", mtime `MTIME`), `/sub/` (collection,
/// mtime `MTIME`), `/sub/deep.txt` ("deep content", mtime `MTIME`). The
/// root collection carries mtime `MTIME` too — a filesystem adapter reports
/// the workspace dir's mtime (H2/W5-F1), and parity requires it.
fn mem_store() -> MemStore {
    let mut store = MemStore::new();
    store.seed_file_with_mtime(sp(&["note.txt"]), b"hello", MTIME);
    store.seed_collection(sp(&["sub"]));
    store.set_mtime(sp(&["sub"]), MTIME);
    store.seed_file_with_mtime(sp(&["sub", "deep.txt"]), b"deep content", MTIME);
    store.set_root_mtime(MTIME);
    store
}

fn pin_mtime(path: &Path) {
    // Windows requires FILE_WRITE_ATTRIBUTES on the handle for SetFileTime —
    // a read-only open fails with ERROR_ACCESS_DENIED (hosted windows run
    // 52453906892). Unix tolerates a read-only fd (futimens), and the unix
    // directory-pinning loop below RELIES on File::open(dir) working — a
    // write-open of a directory is EISDIR — so the split stays exact.
    #[cfg(windows)]
    let file = {
        use std::fs::OpenOptions;
        OpenOptions::new()
            .write(true)
            .open(path)
            .expect("open for set_times")
    };
    #[cfg(not(windows))]
    let file = File::open(path).expect("open for set_times");
    file.set_times(
        std::fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(MTIME)),
    )
    .expect("set_times");
}

fn disk_store(dir: &Path) -> DiskStore {
    let mut store = DiskStore::new(dir.to_path_buf());
    store.mkcol(&sp(&["sub"])).expect("mkcol");
    store.write_file(&sp(&["note.txt"]), b"hello").expect("write");
    store.write_file(&sp(&["sub", "deep.txt"]), b"deep content").expect("write");
    for name in ["note.txt", "sub/deep.txt"] {
        pin_mtime(&dir.join(name));
    }
    // Collection mtimes (H2): std can pin a directory's mtime on unix
    // (read-only open + FileTimes). Without that capability (Windows), the
    // disk side reports live dir mtimes and the parity assertions below
    // degrade to the portable subset.
    #[cfg(unix)]
    for name in ["", "sub"] {
        pin_mtime(&dir.join(name));
    }
    store
}

fn propfind_entries<S: ShareStore>(store: S) -> Vec<PropfindEntry> {
    let mut fs = ShareFs::new(store);
    let outcome = fs.handle(
        &WebDavMethod::Propfind,
        &np("/"),
        PropfindDepth::Infinity,
        None,
        vb_sharefs::RequestHeaders::default(),
    );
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

    let disk_xml = render_propfind(&disk_entries, Some(DAVFS2_BODY)).expect("render disk");
    #[cfg(unix)]
    let mem_xml = render_propfind(&mem_entries, Some(DAVFS2_BODY)).expect("render mem");

    #[cfg(unix)]
    {
        // Unix: directory mtimes are pinnable, so the models are identical —
        // entries AND rendered bytes (collections included, H2).
        assert_eq!(disk_entries, mem_entries, "store data must match");
        assert_eq!(disk_xml, mem_xml, "identical data must render byte-identically");
    }
    #[cfg(not(unix))]
    {
        // Without a std way to pin directory mtimes, collection mtimes are
        // live values on the disk side (never fabricated); the file data —
        // the deterministic part — must still match exactly.
        let strip = |entries: Vec<PropfindEntry>| -> Vec<PropfindEntry> {
            entries
                .into_iter()
                .map(|mut e| {
                    if e.kind == EntryKind::Collection {
                        e.mtime = None;
                    }
                    e
                })
                .collect()
        };
        assert_eq!(strip(disk_entries), strip(mem_entries), "file data must match");
    }

    // The exact values are present (not merely equal to each other): both
    // files answer 200 with their size and the pinned RFC 1123 date, and so
    // does every collection whose mtime carries the pinned value (root +
    // /sub/, H2).
    assert!(disk_xml.contains("<getcontentlength>5</getcontentlength>"), "{disk_xml}");
    assert!(disk_xml.contains("<getcontentlength>12</getcontentlength>"), "{disk_xml}");
    let tagged = disk_xml.matches(&format!("<getlastmodified>{MTIME_WIRE}</getlastmodified>")).count();
    #[cfg(unix)]
    let expected_tagged = 4; // root, /sub/, and the two files
    #[cfg(not(unix))]
    let expected_tagged = 2; // the two files only
    assert_eq!(tagged, expected_tagged, "{disk_xml}");
}

#[test]
fn collection_responses_group_length_into_404_but_serve_mtime() {
    // Same tree, davfs2 selection: the two files answer 200 for all three
    // properties; root and /sub/ (collections) answer resourcetype +
    // getlastmodified 200 (H2) and group only getcontentlength into the
    // 404 propstat (collections never report a size).
    let entries = propfind_entries(mem_store());
    let xml = render_propfind(&entries, Some(DAVFS2_BODY)).expect("render");
    // Exactly two grouped 404s, both naming only getcontentlength.
    assert_eq!(
        xml.matches(
            "<propstat><status>HTTP/1.1 404 Not Found</status><responsedescription>The getcontentlength property was not found.</responsedescription><prop><getcontentlength/></prop></propstat>"
        )
        .count(),
        2,
        "{xml}"
    );
    // getlastmodified is 200 everywhere: root + /sub/ + the two files.
    assert_eq!(
        xml.matches(&format!("<getlastmodified>{MTIME_WIRE}</getlastmodified>")).count(),
        4,
        "{xml}"
    );
    // …and never lands in a 404 group.
    assert!(!xml.contains("The getcontentlength, getlastmodified properties"), "{xml}");
}
