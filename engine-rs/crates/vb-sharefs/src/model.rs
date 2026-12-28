//! Shared data model: resource kinds, list entries, PROPFIND depth, and the
//! typed operation outcomes (status code + body classification).
//!
//! The outcome taxonomy mirrors the six classes the model drives for the
//! filesystem/CRUD matrix — `get-file` / `put-ok` / `created` / `conflict` /
//! `not-found` / `method-not-allowed` — plus the auxiliary classes the
//! service is total on (`multistatus` for PROPFIND data, `options`, and the
//! defensive `bad-request` / `forbidden` / `not-implemented` outcomes).
//! Status codes are the exact ones the oracle produces (see `service.rs`).
use crate::path::StorePath;

/// The kind of a store entry.
///
/// `Symlink` has no real filesystem counterpart here — the *model* can hold a
/// link entry (seeded by tests / a future adapter) so the service can hash out
/// the refusal policy ("symlink/traversal refusal") without a filesystem.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Collection,
    Symlink,
}

/// One resource in a PROPFIND (or other listing) response — the "as data"
/// form. XML serialization of these entries is a separate later item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// Canonical, percent-encoded share-relative URL (`/`, `/a`, `/a/b/`).
    /// Collections carry the trailing slash exactly like the source's
    /// `getCanonicalUrl` hrefs (davfs2 depends on it).
    pub url: String,
    pub kind: EntryKind,
}

impl Entry {
    /// Build the canonical entry for a store path and its kind.
    #[must_use]
    pub fn for_path(path: &StorePath, kind: EntryKind) -> Self {
        let mut url = path.to_url();
        if kind == EntryKind::Collection && !path.is_root() {
            url.push('/');
        }
        Self { url, kind }
    }
}

/// What a store reports about an existing entry: its kind plus the live-property
/// data the PROPFIND renderer needs — `size` in bytes (`getcontentlength`) and
/// `mtime` as whole seconds since the Unix epoch (`getlastmodified`).
///
/// Both are `Option`: a store that cannot compute one (an in-memory model
/// without a clock, a filesystem whose mtime is unavailable) reports `None`,
/// and the wire layer renders that live property as a 404 propstat — the
/// oracle's own shape for a property a resource does not expose. Collections
/// carry an `mtime` when the store can compute it (the oracle serves
/// `stats.mtime` for every resource; W5-F1/H2 — the DiskStore does), but
/// never a `size` (the oracle answers `getcontentlength` only for
/// non-collections; see `vb-share-http`'s multistatus adapter).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EntryStat {
    pub kind: EntryKind,
    pub size: Option<u64>,
    pub mtime: Option<u64>,
}

impl EntryStat {
    /// A stat carrying only the kind (no live-property data).
    #[must_use]
    pub fn kind_only(kind: EntryKind) -> Self {
        Self {
            kind,
            size: None,
            mtime: None,
        }
    }
}

/// One PROPFIND response target: the canonical [`Entry`] URL/kind plus the
/// store's live-property data (`size`/`mtime`, `None` when unavailable).
/// This is what [`BodyClass::Multistatus`] carries as data; the wire layer
/// (`vb-share-http`) renders `getcontentlength`/`getlastmodified` from it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PropfindEntry {
    /// Canonical, percent-encoded share-relative URL (same contract as
    /// [`Entry::url`]).
    pub url: String,
    pub kind: EntryKind,
    pub size: Option<u64>,
    pub mtime: Option<u64>,
}

impl PropfindEntry {
    /// Build the canonical entry for a store path and its [`EntryStat`]
    /// (URL rules identical to [`Entry::for_path`]; the stat's live-property
    /// data rides along unchanged).
    #[must_use]
    pub fn for_path(path: &StorePath, stat: &EntryStat) -> Self {
        let entry = Entry::for_path(path, stat.kind);
        Self {
            url: entry.url,
            kind: entry.kind,
            size: stat.size,
            mtime: stat.mtime,
        }
    }
}

/// PROPFIND `Depth` semantics modeled as data (RFC 4918 §9.1):
/// the set of entries a 207 response must cover. The raw header string is
/// parsed here exactly as the source's PROPFIND method does
/// (`"0"`, `"1"`, `"infinity"`; missing header defaults to infinity).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PropfindDepth {
    Zero,
    One,
    Infinity,
}

impl PropfindDepth {
    /// Parse the exact, case-sensitive header value the source accepts.
    /// `None` for anything else (the vb-share policy layer answers 400
    /// before this service is reached; this is for self-contained callers).
    #[must_use]
    pub fn from_header(header: Option<&str>) -> Option<Self> {
        match header.unwrap_or("infinity") {
            "0" => Some(Self::Zero),
            "1" => Some(Self::One),
            "infinity" => Some(Self::Infinity),
            _ => None,
        }
    }
}

/// Response body/representation classification for one share operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BodyClass {
    /// `get-file` — the target is a file (GET/HEAD). `contents` holds the
    /// bytes for GET and is `None` for HEAD; a *collection* GET/HEAD yields
    /// `contents: None` with status 204 (source: `mediaType == null ? 204 :
    /// 200` in `Methods/GET_HEAD.js`).
    GetFile { contents: Option<Vec<u8>> },
    /// `get-file` streamed — GET of a file whose size the store reported,
    /// served by the wire layer in bounded chunks straight out of the store
    /// (`ShareStore::open_read`) instead of materializing the file in
    /// memory. Availability hardening for the worker (H3 / W5-F2: an
    /// unbounded file must never be slurped whole); the oracle streams GET
    /// bodies. `size` is the store-reported byte count — it becomes the
    /// response's `Content-Length`.
    StreamFile { size: u64 },
    /// `created` — 201 with an empty body (PUT create, MKCOL).
    Created,
    /// 201 with a `Location` — MOVE creating a new destination resource.
    /// The source sets `Location: <destination>` (`MOVE.js`); this server
    /// sends the canonical share-relative URL of the destination.
    CreatedWithLocation { location: String },
    /// `put-ok` — 204 with an empty body (PUT overwrite, DELETE success,
    /// MOVE over an existing destination).
    PutOk,
    /// PROPFIND — 207 with the selected resources as data (no XML body;
    /// serialization is a separate milestone). Each entry carries the store's
    /// live-property data (`size`/`mtime`) when the store can compute it.
    Multistatus { entries: Vec<PropfindEntry> },
    /// OPTIONS — 200 with an empty body (`Allow` header construction is a
    /// wire-layer concern).
    Options,
    /// 400 (defensive; the vb-share policy usually arrests bad requests).
    BadRequest,
    /// 403 — root-resource deletion and the symlink/traversal refusals.
    Forbidden,
    /// 404 — the target (or its ancestor chain) does not exist.
    NotFound,
    /// 405 — the target exists but does not support the method (PUT over a
    /// collection, MKCOL over an existing resource).
    MethodNotAllowed,
    /// 409 — intermediate collections missing.
    Conflict,
    /// 412 — `Overwrite: F` with an existing MOVE destination
    /// (`PreconditionFailedError` in the source's MOVE).
    PreconditionFailed,
    /// 501 — routed method with no filesystem model yet (COPY/PROPPATCH/
    /// LOCK/UNLOCK).
    NotImplemented,
    /// 500 — defensive only: a store reported a failure the service's
    /// preconditions ruled out (a future filesystem adapter could still fail
    /// mid-I/O).
    Internal,
}

/// The typed outcome of one share operation: exact HTTP status plus body
/// classification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outcome {
    pub status: u16,
    pub body: BodyClass,
}

impl Outcome {
    #[must_use]
    pub fn get_file(status: u16, contents: Option<Vec<u8>>) -> Self {
        Self {
            status,
            body: BodyClass::GetFile { contents },
        }
    }

    /// 200 with a streamed file body: the wire layer drains the store in
    /// bounded chunks and answers with `Content-Length: size`.
    #[must_use]
    pub fn stream_file(size: u64) -> Self {
        Self {
            status: 200,
            body: BodyClass::StreamFile { size },
        }
    }

    #[must_use]
    pub fn created() -> Self {
        Self {
            status: 201,
            body: BodyClass::Created,
        }
    }

    /// 201 with a `Location` header value (MOVE to a destination that did
    /// not exist — the source's `201 + Location` shape).
    #[must_use]
    pub fn created_at(location: String) -> Self {
        Self {
            status: 201,
            body: BodyClass::CreatedWithLocation { location },
        }
    }

    #[must_use]
    pub fn put_ok() -> Self {
        Self {
            status: 204,
            body: BodyClass::PutOk,
        }
    }

    #[must_use]
    pub fn multistatus(entries: Vec<PropfindEntry>) -> Self {
        Self {
            status: 207,
            body: BodyClass::Multistatus { entries },
        }
    }

    #[must_use]
    pub fn options() -> Self {
        Self {
            status: 200,
            body: BodyClass::Options,
        }
    }

    #[must_use]
    pub fn bad_request() -> Self {
        Self {
            status: 400,
            body: BodyClass::BadRequest,
        }
    }

    #[must_use]
    pub fn forbidden() -> Self {
        Self {
            status: 403,
            body: BodyClass::Forbidden,
        }
    }

    #[must_use]
    pub fn not_found() -> Self {
        Self {
            status: 404,
            body: BodyClass::NotFound,
        }
    }

    #[must_use]
    pub fn method_not_allowed() -> Self {
        Self {
            status: 405,
            body: BodyClass::MethodNotAllowed,
        }
    }

    #[must_use]
    pub fn conflict() -> Self {
        Self {
            status: 409,
            body: BodyClass::Conflict,
        }
    }

    #[must_use]
    pub fn precondition_failed() -> Self {
        Self {
            status: 412,
            body: BodyClass::PreconditionFailed,
        }
    }

    #[must_use]
    pub fn not_implemented() -> Self {
        Self {
            status: 501,
            body: BodyClass::NotImplemented,
        }
    }

    #[must_use]
    pub fn internal() -> Self {
        Self {
            status: 500,
            body: BodyClass::Internal,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn propfind_depth_parse_matches_source_values() {
        assert_eq!(PropfindDepth::from_header(None), Some(PropfindDepth::Infinity));
        assert_eq!(PropfindDepth::from_header(Some("0")), Some(PropfindDepth::Zero));
        assert_eq!(PropfindDepth::from_header(Some("1")), Some(PropfindDepth::One));
        assert_eq!(PropfindDepth::from_header(Some("infinity")), Some(PropfindDepth::Infinity));
        // Invalid values (the policy layer answers 400 first).
        for bad in ["2", "INFINITY", "0,1", "", " 1"] {
            assert_eq!(PropfindDepth::from_header(Some(bad)), None, "{bad:?}");
        }
    }

    #[test]
    fn entry_urls_carry_collection_trailing_slash() {
        let root = Entry::for_path(&StorePath::root(), EntryKind::Collection);
        assert_eq!(root.url, "/");

        let dir = Entry::for_path(&StorePath::from_segments(vec!["subdir".into()]), EntryKind::Collection);
        assert_eq!(dir.url, "/subdir/");

        let file = Entry::for_path(&StorePath::from_segments(vec!["subdir".into(), "a b.txt".into()]), EntryKind::File);
        assert_eq!(file.url, "/subdir/a%20b.txt");

        let link = Entry::for_path(&StorePath::from_segments(vec!["mylink".into()]), EntryKind::Symlink);
        assert_eq!(link.url, "/mylink");
    }

    #[test]
    fn entry_stat_kind_only_carries_no_live_props() {
        let stat = EntryStat::kind_only(EntryKind::File);
        assert_eq!(stat.kind, EntryKind::File);
        assert_eq!(stat.size, None);
        assert_eq!(stat.mtime, None);
    }

    #[test]
    fn stream_file_outcome_is_200_with_the_reported_size() {
        let outcome = Outcome::stream_file(9_876_543_210);
        assert_eq!(outcome.status, 200);
        assert_eq!(outcome.body, BodyClass::StreamFile { size: 9_876_543_210 });
    }

    #[test]
    fn propfind_entry_for_path_keeps_url_rules_and_live_prop_data() {
        let dir = StorePath::from_segments(vec!["subdir".into()]);
        let collection = PropfindEntry::for_path(
            &dir,
            &EntryStat {
                kind: EntryKind::Collection,
                size: Some(4096),
                mtime: Some(100),
            },
        );
        assert_eq!(collection.url, "/subdir/");
        assert_eq!(collection.kind, EntryKind::Collection);
        // The stat data rides through unchanged — the render layer decides
        // liveness (collections expose mtime when the store computed it,
        // never size).
        assert_eq!(collection.size, Some(4096));
        assert_eq!(collection.mtime, Some(100));

        let file = StorePath::from_segments(vec!["a b.txt".into()]);
        let entry = PropfindEntry::for_path(
            &file,
            &EntryStat {
                kind: EntryKind::File,
                size: Some(5),
                mtime: Some(1_769_430_000),
            },
        );
        assert_eq!(entry.url, "/a%20b.txt");
        assert_eq!(entry.size, Some(5));
        assert_eq!(entry.mtime, Some(1_769_430_000));

        let root = PropfindEntry::for_path(&StorePath::root(), &EntryStat::kind_only(EntryKind::Collection));
        assert_eq!(root.url, "/");
        assert_eq!(root.size, None);
        assert_eq!(root.mtime, None);
    }
}
