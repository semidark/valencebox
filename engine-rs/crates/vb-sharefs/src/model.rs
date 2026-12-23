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
    /// `created` — 201 with an empty body (PUT create, MKCOL).
    Created,
    /// `put-ok` — 204 with an empty body (PUT overwrite, DELETE success).
    PutOk,
    /// PROPFIND — 207 with the selected resources as data (no XML body;
    /// serialization is a separate milestone).
    Multistatus { entries: Vec<Entry> },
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
    /// 501 — routed method with no filesystem model yet (COPY/MOVE/LOCK/…).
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

    #[must_use]
    pub fn created() -> Self {
        Self {
            status: 201,
            body: BodyClass::Created,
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
    pub fn multistatus(entries: Vec<Entry>) -> Self {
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
}
