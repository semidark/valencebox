//! The `ShareFs` service layer: maps a vb-share [`NormalizedPath`] + method +
//! `Depth` onto [`ShareStore`] operations and produces typed outcomes with
//! the exact status codes the oracle produces.
//!
//! # Ordering
//!
//! Every method mirrors the source ordering (`nephele/dist/Methods/*.js`
//! over `@nephele/adapter-file-system`), with the containment policy layered
//! on top:
//!
//! 1. **Symlink/traversal refusal** (hardening, `ForbiddenError` → 403):
//!    if the target or any ancestor is a [`EntryKind::Symlink`], the
//!    operation is refused without touching the store. This is a deliberate
//!    fail-closed deviation from the source's `followLinks: true` default,
//!    which *follows* symlinks and can therefore reach outside the workspace
//!    root; refusing keeps containment unconditional (design P1 spirit).
//!    Root-confinement itself is structural — store paths derive from
//!    clamped `NormalizedPath` segments, see [`crate::path`].
//! 2. Root-resource protection: `DELETE /` is refused 403 (`isAdapterRoot`
//!    in `DELETE.js` runs first); `PUT`/`MKCOL /` are refused 403 because
//!    `getParentResource` returns `undefined` for the root, which the methods
//!    treat as "parent is not a collection".
//! 3. Parent checks (`getParentResource` + `parent.isCollection()`):
//!    missing parent → `ResourceTreeNotCompleteError` **409**; parent exists
//!    but is not a collection → `ForbiddenError` **403**.
//! 4. Target-kind dispatch, exactly as the source:
//!
//! | Method | Situation | Source step | Status |
//! | --- | --- | --- | --- |
//! | GET/HEAD | missing | `getResource` `ResourceNotFoundError` | 404 |
//! | GET/HEAD | collection | `mediaType == null ? 204 : 200` | 204 |
//! | GET/HEAD | file | stream body | 200 |
//! | PUT | new file | `newResource` + `201` | 201 |
//! | PUT | overwrite file | `newResource` false + `204` | 204 |
//! | PUT | existing collection | `setStream` `MethodNotSupportedError` | 405 |
//! | DELETE | file or collection (recursive) | `resource.delete` | 204 |
//! | MKCOL | new collection | `resource.create` | 201 |
//! | MKCOL | existing target | `resource.create` `ResourceExistsError` | 405 |
//! | MOVE | missing source | `getResource` `ResourceNotFoundError` | 404 |
//! | MOVE | root source | `isAdapterRoot` `ForbiddenError` | 403 |
//! | MOVE | missing/invalid `Destination` | `BadRequestError` | 400 |
//! | MOVE | destination is source/ancestor/descendant | `BadRequestError` | 400 |
//! | MOVE | `Overwrite: F` + existing destination | `PreconditionFailedError` | 412 |
//! | MOVE | new destination | `201` + `Location` | 201 |
//! | MOVE | existing destination (replaced) | `204` | 204 |
//!
//! `POST`/`PATCH` → 405 and unknown methods → 501 already at the vb-share
//! policy layer; the same outcomes are produced defensively here so `handle`
//! is total. Routed-but-unmodeled methods (COPY/PROPPATCH/LOCK/UNLOCK — all
//! of which need XML bodies or lock state beyond the fs model) → 501. MOVE
//! is modeled (header-driven, no body): davfs2 1.7.0 turns every guest
//! `rename(2)` into a MOVE and maps any MOVE failure to EIO, so the sync
//! path depends on it.
//!
//! PROPFIND returns 207 with the depth-selected [`PropfindEntry`] set as data
//! (sorted deterministically by URL; each entry carries the store's size/mtime
//! data when available); XML serialization is a separate item.
//! Missing target → 404.
use vb_share::method::WebDavMethod;
use vb_share::path::NormalizedPath;

use crate::model::{EntryKind, Outcome, PropfindDepth, PropfindEntry};
use crate::path::StorePath;
use crate::store::{ShareStore, StoreError};

/// The request headers the service layer reads. Only MOVE consumes them
/// (`Destination` + `Overwrite`, `nephele/dist/Methods/MOVE.js`); every
/// other verb ignores them. The wire layer extracts the first value per
/// name (express `req.get` semantics: case-insensitive, first wins).
#[derive(Clone, Copy, Debug, Default)]
pub struct RequestHeaders<'a> {
    /// Raw `Destination` header value (origin-form or absolute-form URI).
    pub destination: Option<&'a str>,
    /// Raw `Overwrite` header value; exactly `"F"` refuses replacement.
    pub overwrite: Option<&'a str>,
}

/// The WebDAV share filesystem/CRUD service over any [`ShareStore`].
pub struct ShareFs<S: ShareStore> {
    store: S,
}

impl<S: ShareStore> ShareFs<S> {
    #[must_use]
    pub fn new(store: S) -> Self {
        Self { store }
    }

    /// Borrow the underlying store (read-only introspection).
    #[must_use]
    pub fn store(&self) -> &S {
        &self.store
    }

    /// Borrow the underlying store mutably (drivers build initial trees
    /// through the store — e.g. seeding symlinks an adapter surfaced).
    pub fn store_mut(&mut self) -> &mut S {
        &mut self.store
    }

    /// Total dispatch: policy-checked method + target + PROPFIND depth +
    /// PUT payload + MOVE headers → typed outcome. `body` carries the PUT
    /// payload; all other methods ignore it (the wire layer rejects MKCOL
    /// bodies with 415 before this service is reached). `headers` carries the
    /// request headers the service reads (currently only MOVE's
    /// `Destination`/`Overwrite`); pass [`RequestHeaders::default()`] when
    /// none are relevant.
    #[must_use]
    pub fn handle(
        &mut self,
        method: &WebDavMethod,
        target: &NormalizedPath,
        depth: PropfindDepth,
        body: Option<&[u8]>,
        headers: RequestHeaders<'_>,
    ) -> Outcome {
        match method {
            WebDavMethod::Get => self.get(target, false),
            WebDavMethod::Head => self.get(target, true),
            WebDavMethod::Put => self.put(target, body.unwrap_or(&[])),
            WebDavMethod::Delete => self.delete(target),
            WebDavMethod::Move => self.move_resource(target, headers),
            WebDavMethod::Mkcol => self.mkcol(target),
            WebDavMethod::Propfind => self.propfind(target, depth),
            WebDavMethod::Options => Outcome::options(),
            WebDavMethod::Post | WebDavMethod::Patch => Outcome::method_not_allowed(),
            WebDavMethod::Copy
            | WebDavMethod::Lock
            | WebDavMethod::Unlock
            | WebDavMethod::Proppatch
            | WebDavMethod::Other(_) => Outcome::not_implemented(),
        }
    }

    /// Refuse any operation whose target or ancestor chain contains a
    /// symlink ("symlink/traversal refusal") — never follow, never touch.
    fn symlink_blocked(&self, path: &StorePath) -> bool {
        path.ancestors_including_self()
            .iter()
            .any(|ancestor| self.store.kind(ancestor) == Some(EntryKind::Symlink))
    }

    fn get(&self, target: &NormalizedPath, is_head: bool) -> Outcome {
        let path = StorePath::from(target);
        if self.symlink_blocked(&path) {
            return Outcome::forbidden();
        }
        match self.store.kind(&path) {
            None => Outcome::not_found(),
            Some(EntryKind::Collection) => Outcome::get_file(204, None),
            Some(EntryKind::File) if is_head => {
                // HEAD never reads the payload (H3: no slurp of a large
                // file just to discard it; `Content-Length: 0` is the
                // documented wire deviation).
                Outcome::get_file(200, None)
            }
            Some(EntryKind::File) => {
                // GET streams (H3/W5-F2): the wire layer drains the store in
                // bounded chunks with Content-Length from the stat size. A
                // store that cannot report a size falls back to the buffered
                // path (never reachable for the filesystem adapter).
                match self.store.stat(&path).and_then(|stat| stat.size) {
                    Some(size) => Outcome::stream_file(size),
                    None => match self.store.read(&path) {
                        Ok(contents) => Outcome::get_file(200, Some(contents)),
                        Err(err) => self.store_error(err),
                    },
                }
            }
            Some(EntryKind::Symlink) => Outcome::forbidden(),
        }
    }

    fn put(&mut self, target: &NormalizedPath, body: &[u8]) -> Outcome {
        let path = StorePath::from(target);
        if self.symlink_blocked(&path) {
            return Outcome::forbidden();
        }
        // Source: getParentResource("/") → undefined → ForbiddenError 403.
        if path.is_root() {
            return Outcome::forbidden();
        }
        let parent = path.parent().expect("non-root has a parent");
        match self.store.kind(&parent) {
            None => return Outcome::conflict(),
            Some(EntryKind::Collection) => {}
            Some(EntryKind::File | EntryKind::Symlink) => return Outcome::forbidden(),
        }
        match self.store.kind(&path) {
            None => match self.store.write_file(&path, body) {
                Ok(()) => Outcome::created(),
                Err(err) => self.store_error(err),
            },
            Some(EntryKind::File) => match self.store.write_file(&path, body) {
                Ok(()) => Outcome::put_ok(),
                Err(err) => self.store_error(err),
            },
            // setStream on a collection → MethodNotSupportedError → 405.
            Some(EntryKind::Collection) => Outcome::method_not_allowed(),
            Some(EntryKind::Symlink) => Outcome::forbidden(),
        }
    }

    fn mkcol(&mut self, target: &NormalizedPath) -> Outcome {
        let path = StorePath::from(target);
        if self.symlink_blocked(&path) {
            return Outcome::forbidden();
        }
        if path.is_root() {
            return Outcome::forbidden();
        }
        let parent = path.parent().expect("non-root has a parent");
        match self.store.kind(&parent) {
            None => return Outcome::conflict(),
            Some(EntryKind::Collection) => {}
            Some(EntryKind::File | EntryKind::Symlink) => return Outcome::forbidden(),
        }
        match self.store.kind(&path) {
            // resource.create → ResourceExistsError → 405 for any collision.
            Some(EntryKind::File | EntryKind::Collection) => Outcome::method_not_allowed(),
            Some(EntryKind::Symlink) => Outcome::forbidden(),
            None => match self.store.mkcol(&path) {
                Ok(()) => Outcome::created(),
                Err(err) => self.store_error(err),
            },
        }
    }

    fn delete(&mut self, target: &NormalizedPath) -> Outcome {
        let path = StorePath::from(target);
        // isAdapterRoot runs first in the source → root DELETE is 403.
        if path.is_root() {
            return Outcome::forbidden();
        }
        if self.symlink_blocked(&path) {
            return Outcome::forbidden();
        }
        match self.store.kind(&path) {
            None => Outcome::not_found(),
            Some(EntryKind::File | EntryKind::Collection) => match self.store.delete(&path) {
                Ok(()) => Outcome::put_ok(),
                Err(err) => self.store_error(err),
            },
            Some(EntryKind::Symlink) => Outcome::forbidden(),
        }
    }

    /// MOVE mirroring `nephele/dist/Methods/MOVE.js` (the oracle), with this
    /// codebase's hardening layered on. Status ordering follows the source:
    ///
    /// 1. root source → 403 (`isAdapterRoot` runs first in the source);
    /// 2. symlink-blocked source → 403 (this codebase's fail-closed refusal,
    ///    mirroring DELETE);
    /// 3. a present-but-invalid `Destination` → 400 (the source parses the
    ///    header *before* resolving the source resource);
    /// 4. missing source → 404 (`getResource` `ResourceNotFoundError`);
    /// 5. missing `Destination` → 400 (the source's null-check runs *after*
    ///    the lookup, so a missing source outranks it);
    /// 6. destination is the root or symlink-blocked → 403 (fail-closed;
    ///    nephele would recursively delete the root's children here);
    /// 7. destination parent missing → 409, not a collection → 403 (the
    ///    PUT/MKCOL parent rules; the source's adapter fails the same way);
    /// 8. destination equal to the source, an ancestor of it (the source's
    ///    own-ancestor check), or a descendant of it (RFC 4918 §8.3.1, which
    ///    the source leaves to the adapter) → 400;
    /// 9. `Overwrite: F` with an existing destination → 412
    ///    (`PreconditionFailedError`);
    /// 10. success → 204 when the destination existed (it was replaced), else
    ///     201 + `Location` (the canonical destination URL).
    ///
    /// Deviations from the source (documented): a non-blank request body is
    /// ignored (the source answers 415; davfs2 never sends one), relative
    /// `Destination` values are refused 400 instead of being resolved
    /// against the request URL, and `Location` carries the canonical
    /// share-relative URL instead of the echoed absolute URI.
    fn move_resource(&mut self, target: &NormalizedPath, headers: RequestHeaders<'_>) -> Outcome {
        let from = StorePath::from(target);
        // isAdapterRoot runs first in the source → moving the root is 403.
        if from.is_root() {
            return Outcome::forbidden();
        }
        if self.symlink_blocked(&from) {
            return Outcome::forbidden();
        }
        // The source parses Destination BEFORE resolving the source resource
        // (a malformed header is a 400 that outranks the source's 404)…
        let destination = match headers.destination {
            Some(raw) => match destination_target(raw) {
                Some(path) => Some(StorePath::from(&path)),
                None => return Outcome::bad_request(),
            },
            // …but a *missing* header is only refused after the lookup: a
            // missing source is a 404 even without a Destination.
            None => None,
        };
        match self.store.kind(&from) {
            None => return Outcome::not_found(),
            Some(EntryKind::Symlink) => return Outcome::forbidden(),
            Some(EntryKind::File | EntryKind::Collection) => {}
        }
        let to = match destination {
            Some(to) => to,
            None => return Outcome::bad_request(),
        };
        // Replacing the root is unrepresentable; a symlink on either side is
        // the same fail-closed refusal DELETE applies.
        if to.is_root() || self.symlink_blocked(&to) {
            return Outcome::forbidden();
        }
        let to_parent = to.parent().expect("non-root has a parent");
        match self.store.kind(&to_parent) {
            None => return Outcome::conflict(),
            Some(EntryKind::Collection) => {}
            Some(EntryKind::File | EntryKind::Symlink) => return Outcome::forbidden(),
        }
        // Self-move, move into own ancestor (the source's check), or move
        // into own descendant (RFC 4918 §8.3.1) → 400. Runs after the parent
        // checks so a destination under a FILE source (e.g. `/file/x`) keeps
        // the parent-not-collection 403 instead of the descendant 400.
        if from.segments().starts_with(to.segments()) || to.segments().starts_with(from.segments())
        {
            return Outcome::bad_request();
        }
        let destination_existed = self.store.kind(&to).is_some();
        if destination_existed && headers.overwrite == Some("F") {
            return Outcome::precondition_failed();
        }
        match self.store.move_path(&from, &to) {
            Ok(()) if destination_existed => Outcome::put_ok(),
            Ok(()) => Outcome::created_at(to.to_url()),
            Err(err) => self.store_error(err),
        }
    }

    fn propfind(&self, target: &NormalizedPath, depth: PropfindDepth) -> Outcome {
        let path = StorePath::from(target);
        if self.symlink_blocked(&path) {
            return Outcome::forbidden();
        }
        let stat = match self.store.stat(&path) {
            None => return Outcome::not_found(),
            Some(stat) => stat,
        };
        let mut entries = vec![PropfindEntry::for_path(&path, &stat)];
        if stat.kind == EntryKind::Collection {
            if let Ok(children) = self.store.list(&path) {
                match depth {
                    PropfindDepth::Zero => {}
                    PropfindDepth::One => {
                        self.append_children(&children, &mut entries);
                    }
                    PropfindDepth::Infinity => {
                        self.append_subtree(&children, &mut entries);
                    }
                }
            }
        }
        // Deterministic order: the source's readdir order is arbitrary; the
        // model fixes URL order.
        entries.sort_by(|a, b| a.url.cmp(&b.url));
        Outcome::multistatus(entries)
    }

    /// Direct children as entries (depth 1).
    fn append_children(&self, children: &[StorePath], out: &mut Vec<PropfindEntry>) {
        for child in children {
            if let Some(stat) = self.store.stat(child) {
                out.push(PropfindEntry::for_path(child, &stat));
            }
        }
    }

    /// Full recursive subtree as entries (depth infinity). Symlink members
    /// are listed but never followed, so the walk is cycle-free by
    /// construction (root-anchored tree + no link traversal).
    ///
    /// Iterative by explicit stack (M5/W5-F3): recursion would overflow the
    /// stack on a deep MKCOL tree (the XML parser caps at 128 levels, but
    /// Depth:infinity has no such bound); the stack holds only the pending
    /// level lists, never the call frame.
    fn append_subtree(&self, children: &[StorePath], out: &mut Vec<PropfindEntry>) {
        let mut stack: Vec<Vec<StorePath>> = vec![children.to_vec()];
        while let Some(level) = stack.pop() {
            for child in &level {
                if let Some(stat) = self.store.stat(child) {
                    out.push(PropfindEntry::for_path(child, &stat));
                    if stat.kind == EntryKind::Collection {
                        if let Ok(grandchildren) = self.store.list(child) {
                            stack.push(grandchildren);
                        }
                    }
                }
            }
        }
    }

    /// Defensive mapping for store errors the service's preconditions ruled
    /// out (keeps `handle` total without panicking).
    fn store_error(&self, err: StoreError) -> Outcome {
        match err {
            StoreError::NotFound => Outcome::not_found(),
            StoreError::Exists => Outcome::method_not_allowed(),
            StoreError::ParentMissing => Outcome::conflict(),
            StoreError::ParentNotCollection => Outcome::forbidden(),
            StoreError::WrongKind => Outcome::method_not_allowed(),
            StoreError::Symlink => Outcome::forbidden(),
            StoreError::Forbidden => Outcome::forbidden(),
        }
    }
}

/// Extract the share-relative target from a raw `Destination` header and
/// route it through the SAME policy normalization every other verb uses
/// ([`vb_share::path::normalize_target`]: raw dot-segment refusal, percent
/// decoding, clamp-to-root) — root confinement stays structural, never
/// hand-parsed.
///
/// Absolute-form destinations (`http://host/…`, the shape davfs2 sends)
/// keep their path component; the origin is ignored — the share has exactly
/// one adapter, so the source's `pathsHaveSameAdapter` check always passes
/// and only `destination.pathname` is ever consulted (`MOVE.js`). Query and
/// fragment are cut like the request target. `None` = refuse with 400:
/// empty value, a relative path (the source resolves those against the
/// request URL; failing closed here is the documented deviation), a
/// non-URI-shaped value, raw dot segments, malformed percent-escapes, or a
/// NUL.
fn destination_target(header: &str) -> Option<vb_share::path::NormalizedPath> {
    let rest = if header.starts_with('/') {
        header
    } else if let Some(scheme_end) = header.find("://") {
        // RFC 3986 scheme: ALPHA *( ALPHA / DIGIT / "+" / "-" / "." )
        let scheme = &header[..scheme_end];
        let scheme_ok = !scheme.is_empty()
            && scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
        if !scheme_ok {
            return None;
        }
        let after_authority = &header[scheme_end + 3..];
        if after_authority.is_empty() {
            // `http://` — empty authority, malformed URI (the source's
            // `new URL` throws → 400).
            return None;
        }
        match after_authority.find('/') {
            Some(slash) => &after_authority[slash..],
            // `http://host` (no path): the share root.
            None => "/",
        }
    } else {
        return None;
    };
    vb_share::path::normalize_target(vb_share::path::split_query(rest)).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::BodyClass;
    use crate::store::MemStore;

    fn np(raw: &str) -> NormalizedPath {
        vb_share::path::normalize_target(raw).expect("valid target")
    }

    fn sp(parts: &[&str]) -> StorePath {
        StorePath::from_segments(parts.iter().map(|s| (*s).to_string()).collect())
    }

    fn out(status: u16, body: BodyClass) -> Outcome {
        Outcome { status, body }
    }

    fn contents(outcome: &Outcome) -> Option<&[u8]> {
        match &outcome.body {
            BodyClass::GetFile { contents } => contents.as_deref(),
            _ => None,
        }
    }

    fn urls_of(outcome: &Outcome) -> Vec<String> {
        match &outcome.body {
            BodyClass::Multistatus { entries } => entries.iter().map(|e| e.url.clone()).collect(),
            other => panic!("expected multistatus, got {other:?}"),
        }
    }

    fn kinds_of(outcome: &Outcome) -> Vec<EntryKind> {
        match &outcome.body {
            BodyClass::Multistatus { entries } => entries.iter().map(|e| e.kind).collect(),
            other => panic!("expected multistatus, got {other:?}"),
        }
    }

    /// The fixture oracle's baseline tree (share.test.ts seeds `seeded.txt`).
    fn seeded() -> ShareFs<MemStore> {
        let mut fs = ShareFs::new(MemStore::new());
        let put = fs.handle(&WebDavMethod::Put, &np("/seeded.txt"), PropfindDepth::Zero, Some(b"hello"), RequestHeaders::default());
        assert_eq!(put.status, 201);
        fs
    }

    // ---- GET / HEAD ----

    #[test]
    fn get_missing_is_404() {
        let mut fs = seeded();
        let outcome = fs.handle(&WebDavMethod::Get, &np("/nope.txt"), PropfindDepth::Zero, None, RequestHeaders::default());
        assert_eq!(outcome, out(404, BodyClass::NotFound));
    }

    #[test]
    fn get_file_returns_200_as_stream_with_the_reported_size() {
        let mut fs = seeded();
        let outcome = fs.handle(&WebDavMethod::Get, &np("/seeded.txt"), PropfindDepth::Zero, None, RequestHeaders::default());
        // GET is streamed (H3): the wire layer drains the store in bounded
        // chunks; the size the stat reported becomes Content-Length.
        assert_eq!(outcome, out(200, BodyClass::StreamFile { size: 5 }));
        assert_eq!(fs.store().contents(&sp(&["seeded.txt"])), Some(&b"hello"[..]));
    }

    #[test]
    fn head_file_returns_200_without_contents() {
        let mut fs = seeded();
        let outcome = fs.handle(&WebDavMethod::Head, &np("/seeded.txt"), PropfindDepth::Zero, None, RequestHeaders::default());
        assert_eq!(outcome, out(200, BodyClass::GetFile { contents: None }));
    }

    #[test]
    fn get_collection_and_root_are_204_no_content() {
        let mut fs = seeded();
        assert_eq!(
            fs.handle(&WebDavMethod::Mkcol, &np("/subdir"), PropfindDepth::Zero, None, RequestHeaders::default()).status,
            201
        );
        let outcome = fs.handle(&WebDavMethod::Get, &np("/subdir"), PropfindDepth::Zero, None, RequestHeaders::default());
        assert_eq!(outcome.status, 204);
        assert!(contents(&outcome).is_none());
        let outcome = fs.handle(&WebDavMethod::Head, &np("/"), PropfindDepth::Zero, None, RequestHeaders::default());
        assert_eq!(outcome.status, 204);
        assert!(contents(&outcome).is_none());
    }

    #[test]
    fn get_under_a_file_is_404() {
        let mut fs = seeded();
        // /seeded.txt is a file; /seeded.txt/x cannot exist.
        let outcome = fs.handle(&WebDavMethod::Get, &np("/seeded.txt/x"), PropfindDepth::Zero, None, RequestHeaders::default());
        assert_eq!(outcome.status, 404);
    }

    #[test]
    fn get_through_symlink_is_refused_403() {
        let mut fs = seeded();
        fs.store_mut().seed_symlink(sp(&["link"]));
        let outcome = fs.handle(&WebDavMethod::Get, &np("/link/secret.txt"), PropfindDepth::Zero, None, RequestHeaders::default());
        assert_eq!(outcome, out(403, BodyClass::Forbidden));
        let direct = fs.handle(&WebDavMethod::Get, &np("/link"), PropfindDepth::Zero, None, RequestHeaders::default());
        assert_eq!(direct.status, 403);
    }

    // ---- PUT ----

    #[test]
    fn put_new_file_is_201_and_persisted() {
        let mut fs = ShareFs::new(MemStore::new());
        let outcome = fs.handle(&WebDavMethod::Put, &np("/newfile.txt"), PropfindDepth::Zero, Some(b"synced content"), RequestHeaders::default());
        assert_eq!(outcome, out(201, BodyClass::Created));
        let store = fs.store();
        assert_eq!(store.kind(&sp(&["newfile.txt"])), Some(EntryKind::File));
        assert_eq!(store.contents(&sp(&["newfile.txt"])), Some(&b"synced content"[..]));
    }

    #[test]
    fn put_overwrite_is_204_and_replaces() {
        let mut fs = seeded();
        let outcome = fs.handle(&WebDavMethod::Put, &np("/seeded.txt"), PropfindDepth::Zero, Some(b"v2"), RequestHeaders::default());
        assert_eq!(outcome, out(204, BodyClass::PutOk));
        assert_eq!(fs.store().contents(&sp(&["seeded.txt"])), Some(&b"v2"[..]));
    }

    #[test]
    fn put_nested_under_existing_collection_is_201() {
        let mut fs = seeded();
        assert_eq!(
            fs.handle(&WebDavMethod::Mkcol, &np("/subdir"), PropfindDepth::Zero, None, RequestHeaders::default()).status,
            201
        );
        let outcome = fs.handle(&WebDavMethod::Put, &np("/subdir/inner.txt"), PropfindDepth::Zero, Some(b"nested"), RequestHeaders::default());
        assert_eq!(outcome, out(201, BodyClass::Created));
    }

    #[test]
    fn put_over_collection_is_405() {
        let mut fs = seeded();
        assert_eq!(
            fs.handle(&WebDavMethod::Mkcol, &np("/subdir"), PropfindDepth::Zero, None, RequestHeaders::default()),
            out(201, BodyClass::Created)
        );
        let outcome = fs.handle(&WebDavMethod::Put, &np("/subdir"), PropfindDepth::Zero, Some(b"x"), RequestHeaders::default());
        assert_eq!(outcome, out(405, BodyClass::MethodNotAllowed));
    }

    #[test]
    fn put_missing_parent_is_409() {
        let mut fs = seeded();
        let outcome = fs.handle(&WebDavMethod::Put, &np("/no/such/parent.txt"), PropfindDepth::Zero, Some(b"x"), RequestHeaders::default());
        assert_eq!(outcome, out(409, BodyClass::Conflict));
    }

    #[test]
    fn put_parent_is_file_is_403() {
        let mut fs = seeded();
        let outcome = fs.handle(&WebDavMethod::Put, &np("/seeded.txt/x"), PropfindDepth::Zero, Some(b"x"), RequestHeaders::default());
        assert_eq!(outcome, out(403, BodyClass::Forbidden));
    }

    #[test]
    fn put_root_is_403() {
        let mut fs = seeded();
        let outcome = fs.handle(&WebDavMethod::Put, &np("/"), PropfindDepth::Zero, Some(b"x"), RequestHeaders::default());
        assert_eq!(outcome, out(403, BodyClass::Forbidden));
    }

    #[test]
    fn put_through_symlink_is_refused_403_and_writes_nothing() {
        let mut fs = seeded();
        fs.store_mut().seed_symlink(sp(&["link"]));
        let outcome = fs.handle(&WebDavMethod::Put, &np("/link/secret.txt"), PropfindDepth::Zero, Some(b"escaped"), RequestHeaders::default());
        assert_eq!(outcome, out(403, BodyClass::Forbidden));
        // Nothing was created anywhere (confinement: only 201-able path is
        // still absent, and the symlink entry itself is untouched).
        let store = fs.store();
        assert_eq!(store.kind(&sp(&["link"])), Some(EntryKind::Symlink));
        assert_eq!(store.kind(&sp(&["link", "secret.txt"])), None);
    }

    // ---- MKCOL ----

    #[test]
    fn mkcol_new_is_201() {
        let mut fs = seeded();
        let outcome = fs.handle(&WebDavMethod::Mkcol, &np("/subdir"), PropfindDepth::Zero, None, RequestHeaders::default());
        assert_eq!(outcome, out(201, BodyClass::Created));
        assert_eq!(fs.store().kind(&sp(&["subdir"])), Some(EntryKind::Collection));
    }

    #[test]
    fn mkcol_existing_file_or_collection_is_405() {
        let mut fs = seeded();
        assert_eq!(
            fs.handle(&WebDavMethod::Mkcol, &np("/subdir"), PropfindDepth::Zero, None, RequestHeaders::default()),
            out(201, BodyClass::Created)
        );
        assert_eq!(
            fs.handle(&WebDavMethod::Mkcol, &np("/subdir"), PropfindDepth::Zero, None, RequestHeaders::default()),
            out(405, BodyClass::MethodNotAllowed),
            "MKCOL over a collection is 405 (ResourceExistsError)"
        );
        assert_eq!(
            fs.handle(&WebDavMethod::Mkcol, &np("/seeded.txt"), PropfindDepth::Zero, None, RequestHeaders::default()),
            out(405, BodyClass::MethodNotAllowed),
            "MKCOL over a file is 405"
        );
    }

    #[test]
    fn mkcol_missing_parent_is_409_and_file_parent_is_403() {
        let mut fs = seeded();
        assert_eq!(
            fs.handle(&WebDavMethod::Mkcol, &np("/a/b"), PropfindDepth::Zero, None, RequestHeaders::default()),
            out(409, BodyClass::Conflict)
        );
        assert_eq!(
            fs.handle(&WebDavMethod::Mkcol, &np("/seeded.txt/x"), PropfindDepth::Zero, None, RequestHeaders::default()),
            out(403, BodyClass::Forbidden)
        );
        assert_eq!(
            fs.handle(&WebDavMethod::Mkcol, &np("/"), PropfindDepth::Zero, None, RequestHeaders::default()),
            out(403, BodyClass::Forbidden),
            "MKCOL on the root: parent undefined → 403"
        );
    }

    #[test]
    fn mkcol_through_symlink_is_403() {
        let mut fs = seeded();
        fs.store_mut().seed_symlink(sp(&["link"]));
        let outcome = fs.handle(&WebDavMethod::Mkcol, &np("/link/newdir"), PropfindDepth::Zero, None, RequestHeaders::default());
        assert_eq!(outcome, out(403, BodyClass::Forbidden));
    }

    // ---- DELETE ----

    #[test]
    fn delete_file_is_204_and_removes() {
        let mut fs = seeded();
        let outcome = fs.handle(&WebDavMethod::Delete, &np("/seeded.txt"), PropfindDepth::Zero, None, RequestHeaders::default());
        assert_eq!(outcome, out(204, BodyClass::PutOk));
        assert_eq!(fs.store().kind(&sp(&["seeded.txt"])), None);
    }

    #[test]
    fn delete_collection_is_recursive_204() {
        let mut fs = seeded();
        assert_eq!(
            fs.handle(&WebDavMethod::Mkcol, &np("/subdir"), PropfindDepth::Zero, None, RequestHeaders::default()),
            out(201, BodyClass::Created)
        );
        assert_eq!(
            fs.handle(&WebDavMethod::Put, &np("/subdir/inner.txt"), PropfindDepth::Zero, Some(b"n"), RequestHeaders::default()),
            out(201, BodyClass::Created)
        );
        let outcome = fs.handle(&WebDavMethod::Delete, &np("/subdir"), PropfindDepth::Zero, None, RequestHeaders::default());
        assert_eq!(outcome, out(204, BodyClass::PutOk));
        assert_eq!(fs.store().kind(&sp(&["subdir"])), None);
        assert_eq!(fs.store().kind(&sp(&["subdir", "inner.txt"])), None);
    }

    #[test]
    fn delete_missing_is_404() {
        let mut fs = seeded();
        assert_eq!(
            fs.handle(&WebDavMethod::Delete, &np("/nope"), PropfindDepth::Zero, None, RequestHeaders::default()),
            out(404, BodyClass::NotFound)
        );
    }

    #[test]
    fn delete_root_is_403() {
        let mut fs = seeded();
        assert_eq!(
            fs.handle(&WebDavMethod::Delete, &np("/"), PropfindDepth::Zero, None, RequestHeaders::default()),
            out(403, BodyClass::Forbidden)
        );
    }

    #[test]
    fn delete_through_symlink_is_403() {
        let mut fs = seeded();
        fs.store_mut().seed_symlink(sp(&["link"]));
        assert_eq!(
            fs.handle(&WebDavMethod::Delete, &np("/link"), PropfindDepth::Zero, None, RequestHeaders::default()),
            out(403, BodyClass::Forbidden)
        );
        assert_eq!(
            fs.handle(&WebDavMethod::Delete, &np("/link/x"), PropfindDepth::Zero, None, RequestHeaders::default()),
            out(403, BodyClass::Forbidden)
        );
    }

    // ---- PROPFIND (depth as data) ----

    #[test]
    fn propfind_missing_is_404() {
        let mut fs = seeded();
        for depth in [PropfindDepth::Zero, PropfindDepth::One, PropfindDepth::Infinity] {
            let outcome = fs.handle(&WebDavMethod::Propfind, &np("/nope"), depth, None, RequestHeaders::default());
            assert_eq!(outcome, out(404, BodyClass::NotFound), "{depth:?}");
        }
    }

    #[test]
    fn propfind_entries_carry_store_live_prop_data() {
        let mut fs = ShareFs::new(MemStore::new());
        fs.store_mut()
            .seed_file_with_mtime(sp(&["timed.txt"]), b"hello", 1_769_430_000);
        fs.store_mut().seed_file(sp(&["plain.txt"]), b"hi");
        fs.store_mut().seed_collection(sp(&["dir"]));
        let outcome = fs.handle(&WebDavMethod::Propfind, &np("/"), PropfindDepth::One, None, RequestHeaders::default());
        assert_eq!(outcome.status, 207);
        match &outcome.body {
            BodyClass::Multistatus { entries } => {
                let by_url: std::collections::BTreeMap<&str, _> =
                    entries.iter().map(|e| (e.url.as_str(), e)).collect();
                let timed = by_url["/timed.txt"];
                assert_eq!(timed.size, Some(5));
                assert_eq!(timed.mtime, Some(1_769_430_000));
                let plain = by_url["/plain.txt"];
                assert_eq!(plain.size, Some(2));
                assert_eq!(plain.mtime, None, "no clock value is invented");
                assert_eq!(by_url["/dir/"].size, None, "collections carry neither");
                assert_eq!(by_url["/dir/"].mtime, None);
                assert_eq!(by_url["/"].size, None);
                assert_eq!(by_url["/"].mtime, None);
            }
            other => panic!("expected multistatus, got {other:?}"),
        }
    }

    #[test]
    fn propfind_after_put_reports_written_size() {
        let mut fs = seeded();
        let outcome = fs.handle(&WebDavMethod::Propfind, &np("/seeded.txt"), PropfindDepth::Zero, None, RequestHeaders::default());
        match &outcome.body {
            BodyClass::Multistatus { entries } => {
                assert_eq!(entries.len(), 1);
                assert_eq!(entries[0].url, "/seeded.txt");
                assert_eq!(entries[0].size, Some(5), "size follows the PUT body");
                assert_eq!(entries[0].mtime, None);
            }
            other => panic!("expected multistatus, got {other:?}"),
        }
    }

    #[test]
    fn propfind_file_has_no_children_at_any_depth() {
        let mut fs = seeded();
        for depth in [PropfindDepth::Zero, PropfindDepth::One, PropfindDepth::Infinity] {
            let outcome = fs.handle(&WebDavMethod::Propfind, &np("/seeded.txt"), depth, None, RequestHeaders::default());
            assert_eq!(outcome.status, 207);
            assert_eq!(urls_of(&outcome), vec!["/seeded.txt"]);
            assert_eq!(kinds_of(&outcome), vec![EntryKind::File]);
        }
    }

    #[test]
    fn propfind_collection_depth_zero_is_just_the_collection() {
        let mut fs = test_tree();
        let outcome = fs.handle(&WebDavMethod::Propfind, &np("/subdir"), PropfindDepth::Zero, None, RequestHeaders::default());
        assert_eq!(outcome.status, 207);
        assert_eq!(urls_of(&outcome), vec!["/subdir/"]);
        assert_eq!(kinds_of(&outcome), vec![EntryKind::Collection]);
    }

    #[test]
    fn propfind_collection_depth_one_is_direct_children() {
        let mut fs = test_tree();
        let outcome = fs.handle(&WebDavMethod::Propfind, &np("/subdir"), PropfindDepth::One, None, RequestHeaders::default());
        assert_eq!(outcome.status, 207);
        assert_eq!(
            urls_of(&outcome),
            // Sorted by URL: collection hrefs ("/…/") sort before deeper files.
            vec!["/subdir/", "/subdir/b.txt", "/subdir/nested/", "/subdir/z.txt"]
        );
        // Nested (depth 2) entries are excluded at depth 1.
        assert!(!urls_of(&outcome).contains(&"/subdir/nested/deep.txt".to_string()));
    }

    #[test]
    fn propfind_collection_depth_infinity_is_full_subtree() {
        let mut fs = test_tree();
        let outcome = fs.handle(&WebDavMethod::Propfind, &np("/subdir"), PropfindDepth::Infinity, None, RequestHeaders::default());
        assert_eq!(outcome.status, 207);
        assert_eq!(
            urls_of(&outcome),
            vec![
                "/subdir/",
                "/subdir/b.txt",
                "/subdir/nested/",
                "/subdir/nested/deep.txt",
                "/subdir/z.txt"
            ]
        );
    }

    #[test]
    fn propfind_root_depth_one_lists_root_and_children() {
        // share.test.ts fixture: PROPFIND "/" Depth 1 lists seeded.txt.
        let mut fs = seeded();
        let outcome = fs.handle(&WebDavMethod::Propfind, &np("/"), PropfindDepth::One, None, RequestHeaders::default());
        assert_eq!(outcome.status, 207);
        assert_eq!(urls_of(&outcome), vec!["/", "/seeded.txt"]);
        assert_eq!(kinds_of(&outcome), vec![EntryKind::Collection, EntryKind::File]);
    }

    /// Test-only chain store: a single-child collection per level (`level-0`
    /// → `level-1` → … → `deepest.txt`), so `stat`/`list` are O(1) per node —
    /// the deep-walk test isolates the walk's stack depth from MemStore's
    /// range-scan cost (4096 levels run in milliseconds).
    struct ChainStore {
        /// One collection name per level, root-adjacent first.
        chain: Vec<String>,
    }

    impl ShareStore for ChainStore {
        fn stat(&self, path: &StorePath) -> Option<crate::model::EntryStat> {
            let segs = path.segments();
            if segs.is_empty() {
                return Some(crate::model::EntryStat {
                    kind: EntryKind::Collection,
                    size: None,
                    mtime: None,
                });
            }
            if segs.len() <= self.chain.len() {
                if segs.iter().eq(self.chain[..segs.len()].iter()) {
                    return Some(crate::model::EntryStat {
                        kind: EntryKind::Collection,
                        size: None,
                        mtime: None,
                    });
                }
                return None;
            }
            // One level below the deepest collection: the file.
            if segs.len() == self.chain.len() + 1
                && segs[..self.chain.len()] == self.chain[..]
                && segs.last().map(String::as_str) == Some("deepest.txt")
            {
                return Some(crate::model::EntryStat {
                    kind: EntryKind::File,
                    size: Some(6),
                    mtime: None,
                });
            }
            None
        }

        fn read(&self, path: &StorePath) -> Result<Vec<u8>, StoreError> {
            match self.stat(path) {
                Some(stat) if stat.kind == EntryKind::File => Ok(b"bottom".to_vec()),
                Some(_) => Err(StoreError::WrongKind),
                None => Err(StoreError::NotFound),
            }
        }

        fn write_file(&mut self, _path: &StorePath, _contents: &[u8]) -> Result<(), StoreError> {
            Err(StoreError::Forbidden)
        }

        fn mkcol(&mut self, _path: &StorePath) -> Result<(), StoreError> {
            Err(StoreError::Exists)
        }

        fn delete(&mut self, _path: &StorePath) -> Result<(), StoreError> {
            Err(StoreError::Forbidden)
        }

        fn move_path(&mut self, _from: &StorePath, _to: &StorePath) -> Result<(), StoreError> {
            Err(StoreError::Forbidden)
        }

        fn list(&self, path: &StorePath) -> Result<Vec<StorePath>, StoreError> {
            let segs = path.segments();
            if segs.len() > self.chain.len() {
                return Err(StoreError::NotFound);
            }
            if !segs.iter().eq(self.chain[..segs.len()].iter()) {
                return Err(StoreError::NotFound);
            }
            // The deepest collection's only child is the file.
            let mut child = if segs.len() == self.chain.len() {
                self.chain.clone()
            } else {
                self.chain[..=segs.len()].to_vec()
            };
            if segs.len() == self.chain.len() {
                child.push("deepest.txt".to_string());
            }
            Ok(vec![StorePath::from_segments(child)])
        }
    }

    #[test]
    fn propfind_depth_infinity_walks_a_deep_tree_iteratively() {
        // M5/W5-F3: Depth:infinity on a 4096-level MKCOL tree must complete
        // (the old recursive walk deepened one stack frame per level — a
        // worker stack overflow on deep trees). The explicit-stack walk
        // covers every level and the deepest file is reachable. A dedicated
        // O(1)-per-level chain store isolates the walk depth from MemStore's
        // range-scan cost so 4096 levels run in milliseconds.
        const DEPTH: usize = 4096;
        let mut fs = ShareFs::new(ChainStore {
            chain: (0..DEPTH).map(|level| format!("level-{level}")).collect(),
        });
        let outcome = fs.handle(&WebDavMethod::Propfind, &np("/"), PropfindDepth::Infinity, None, RequestHeaders::default());
        assert_eq!(outcome.status, 207);
        let urls = urls_of(&outcome);
        // Root + DEPTH collections + the deepest file — every level listed.
        assert_eq!(urls.len(), 1 + DEPTH + 1, "{:?}", &urls[..5]);
        let deep_url = format!("/{}", (0..DEPTH).map(|l| format!("level-{l}")).collect::<Vec<_>>().join("/"));
        // URL renderer appends a trailing slash to collections.
        assert!(urls.contains(&format!("{deep_url}/")), "deepest collection url");
        assert!(urls.contains(&format!("{deep_url}/deepest.txt")), "deepest file url");
    }

    #[test]
    fn propfind_through_symlink_is_403() {
        let mut fs = test_tree();
        fs.store_mut().seed_symlink(sp(&["link"]));
        let outcome = fs.handle(&WebDavMethod::Propfind, &np("/link"), PropfindDepth::One, None, RequestHeaders::default());
        assert_eq!(outcome, out(403, BodyClass::Forbidden));
    }

    #[test]
    fn propfind_lists_symlink_member_but_does_not_follow_it() {
        let mut fs = test_tree();
        assert_eq!(
            fs.handle(&WebDavMethod::Put, &np("/anchor.txt"), PropfindDepth::Zero, Some(b"a"), RequestHeaders::default()),
            out(201, BodyClass::Created)
        );
        fs.store_mut().seed_symlink(sp(&["link"]));
        let outcome = fs.handle(&WebDavMethod::Propfind, &np("/"), PropfindDepth::Infinity, None, RequestHeaders::default());
        assert_eq!(outcome.status, 207);
        let urls = urls_of(&outcome);
        // The link shows up as a member…
        assert!(urls.contains(&"/link".to_string()));
        // …but anything behind it is unreachable — no /link/* entries.
        assert!(!urls.iter().any(|u| u.starts_with("/link/")));
    }

    // ---- dispatch totality ----

    #[test]
    fn options_is_200() {
        let mut fs = seeded();
        let outcome = fs.handle(&WebDavMethod::Options, &np("/"), PropfindDepth::Zero, None, RequestHeaders::default());
        assert_eq!(outcome.status, 200);
        assert_eq!(outcome.body, BodyClass::Options);
    }

    #[test]
    fn post_patch_are_405_and_unknown_501() {
        let mut fs = seeded();
        for method in [WebDavMethod::Post, WebDavMethod::Patch] {
            let outcome = fs.handle(&method, &np("/x"), PropfindDepth::Zero, None, RequestHeaders::default());
            assert_eq!(outcome.status, 405, "{method}");
        }
        let outcome = fs.handle(
            &WebDavMethod::Other("FOO".into()),
            &np("/x"),
            PropfindDepth::Zero,
            None,
            RequestHeaders::default(),
        );
        assert_eq!(outcome.status, 501);
    }

    #[test]
    fn routed_but_unmodeled_methods_are_501() {
        // MOVE is modeled now (the davfs2 rename path); COPY/PROPPATCH/
        // LOCK/UNLOCK stay 501: davfs2 1.7.0 never sends COPY, locks are
        // disabled in the guest, and the oracle advertised class 1 only.
        let mut fs = seeded();
        for method in [
            WebDavMethod::Copy,
            WebDavMethod::Lock,
            WebDavMethod::Unlock,
            WebDavMethod::Proppatch,
        ] {
            let outcome = fs.handle(
                &method,
                &np("/x"),
                PropfindDepth::Zero,
                None,
                RequestHeaders::default(),
            );
            assert_eq!(outcome.status, 501, "{method}");
        }
    }

    // ---- MOVE (the davfs2 rename path) ----

    /// `move_headers` — MOVE with a Destination header (the only shape that
    /// gets past the 400 checks).
    fn move_headers<'a>(destination: &'a str) -> RequestHeaders<'a> {
        RequestHeaders { destination: Some(destination), overwrite: None }
    }

    #[test]
    fn move_publishes_unison_temp_then_renames() {
        // The exact unison guest→host flow: PUT `<name>.unison.tmp` then
        // rename → MOVE to the final name. davfs2 sends Destination as an
        // absolute URL, so the fixture uses that shape end to end.
        let mut fs = seeded();
        assert_eq!(
            fs.handle(
                &WebDavMethod::Mkcol,
                &np("/dir"),
                PropfindDepth::Zero,
                None,
                RequestHeaders::default(),
            ),
            out(201, BodyClass::Created)
        );
        assert_eq!(
            fs.handle(
                &WebDavMethod::Put,
                &np("/dir/file.unison.tmp"),
                PropfindDepth::Zero,
                Some(b"synced"),
                RequestHeaders::default(),
            ),
            out(201, BodyClass::Created)
        );
        let outcome = fs.handle(
            &WebDavMethod::Move,
            &np("/dir/file.unison.tmp"),
            PropfindDepth::Zero,
            None,
            move_headers("http://127.0.0.1:8081/dir/file"),
        );
        assert_eq!(outcome.status, 201, "new destination → 201");
        assert_eq!(
            outcome.body,
            BodyClass::CreatedWithLocation { location: "/dir/file".to_string() }
        );
        // The content is reachable under the new name; the temp is gone.
        let get = fs.handle(
            &WebDavMethod::Get,
            &np("/dir/file"),
            PropfindDepth::Zero,
            None,
            RequestHeaders::default(),
        );
        assert_eq!(get.status, 200);
        assert_eq!(fs.store().contents(&sp(&["dir", "file"])), Some(&b"synced"[..]));
        assert_eq!(
            fs.handle(
                &WebDavMethod::Get,
                &np("/dir/file.unison.tmp"),
                PropfindDepth::Zero,
                None,
                RequestHeaders::default(),
            )
            .status,
            404
        );
    }

    #[test]
    fn move_over_existing_destination_is_204_and_replaces() {
        let mut fs = seeded();
        assert_eq!(
            fs.handle(
                &WebDavMethod::Put,
                &np("/tmp.txt"),
                PropfindDepth::Zero,
                Some(b"v2"),
                RequestHeaders::default(),
            ),
            out(201, BodyClass::Created)
        );
        let outcome = fs.handle(
            &WebDavMethod::Move,
            &np("/tmp.txt"),
            PropfindDepth::Zero,
            None,
            move_headers("/seeded.txt"),
        );
        assert_eq!(outcome, out(204, BodyClass::PutOk), "destination existed → 204");
        assert_eq!(fs.store().contents(&sp(&["seeded.txt"])), Some(&b"v2"[..]));
        assert_eq!(fs.store().kind(&sp(&["tmp.txt"])), None);
    }

    #[test]
    fn move_over_existing_collection_replaces_the_tree() {
        let mut fs = test_tree();
        assert_eq!(
            fs.handle(
                &WebDavMethod::Mkcol,
                &np("/fresh"),
                PropfindDepth::Zero,
                None,
                RequestHeaders::default(),
            ),
            out(201, BodyClass::Created)
        );
        let outcome = fs.handle(
            &WebDavMethod::Move,
            &np("/fresh"),
            PropfindDepth::Zero,
            None,
            move_headers("/subdir"),
        );
        assert_eq!(outcome.status, 204, "existing collection replaced → 204");
        assert_eq!(fs.store().kind(&sp(&["subdir"])), Some(EntryKind::Collection));
        assert_eq!(fs.store().kind(&sp(&["subdir", "b.txt"])), None, "old tree is gone");
        assert_eq!(fs.store().kind(&sp(&["fresh"])), None);
    }

    #[test]
    fn move_overwrite_f_with_existing_destination_is_412() {
        let mut fs = seeded();
        assert_eq!(
            fs.handle(
                &WebDavMethod::Put,
                &np("/tmp.txt"),
                PropfindDepth::Zero,
                Some(b"v2"),
                RequestHeaders::default(),
            ),
            out(201, BodyClass::Created)
        );
        let outcome = fs.handle(
            &WebDavMethod::Move,
            &np("/tmp.txt"),
            PropfindDepth::Zero,
            None,
            RequestHeaders { destination: Some("/seeded.txt"), overwrite: Some("F") },
        );
        assert_eq!(outcome, out(412, BodyClass::PreconditionFailed));
        // Nothing moved: both sides intact.
        assert_eq!(fs.store().contents(&sp(&["seeded.txt"])), Some(&b"hello"[..]));
        assert_eq!(fs.store().kind(&sp(&["tmp.txt"])), Some(EntryKind::File));
        // Overwrite T (and a missing header) do replace.
        assert_eq!(
            fs.handle(
                &WebDavMethod::Move,
                &np("/tmp.txt"),
                PropfindDepth::Zero,
                None,
                RequestHeaders { destination: Some("/seeded.txt"), overwrite: Some("T") },
            )
            .status,
            204
        );
    }

    #[test]
    fn move_missing_source_is_404() {
        let mut fs = seeded();
        let outcome = fs.handle(
            &WebDavMethod::Move,
            &np("/nope.txt"),
            PropfindDepth::Zero,
            None,
            move_headers("/somewhere.txt"),
        );
        assert_eq!(outcome, out(404, BodyClass::NotFound));
    }

    #[test]
    fn move_missing_destination_parent_is_409_and_file_parent_is_403() {
        let mut fs = seeded();
        assert_eq!(
            fs.handle(
                &WebDavMethod::Move,
                &np("/seeded.txt"),
                PropfindDepth::Zero,
                None,
                move_headers("/no/such/parent.txt"),
            ),
            out(409, BodyClass::Conflict)
        );
        assert_eq!(
            fs.handle(
                &WebDavMethod::Move,
                &np("/seeded.txt"),
                PropfindDepth::Zero,
                None,
                move_headers("/seeded.txt/x"),
            ),
            out(403, BodyClass::Forbidden)
        );
        // Nothing moved.
        assert_eq!(fs.store().kind(&sp(&["seeded.txt"])), Some(EntryKind::File));
    }

    #[test]
    fn move_destination_traversal_is_refused_or_clamped() {
        let mut fs = seeded();
        // Raw dot segments in Destination: refused 400 (same raw-segment
        // policy as the request target).
        for raw in ["/../escape.txt", "/../../escape.txt"] {
            let outcome = fs.handle(
                &WebDavMethod::Move,
                &np("/seeded.txt"),
                PropfindDepth::Zero,
                None,
                move_headers(raw),
            );
            assert_eq!(outcome.status, 400, "raw traversal {raw:?}");
        }
        // Encoded traversal: clamped inside the root (same normalization as
        // every other verb) — the move lands at /escape.txt, never outside.
        assert_eq!(
            fs.handle(
                &WebDavMethod::Move,
                &np("/seeded.txt"),
                PropfindDepth::Zero,
                None,
                move_headers("/..%2Fescape.txt"),
            )
            .status,
            201
        );
        assert_eq!(fs.store().kind(&sp(&["escape.txt"])), Some(EntryKind::File));
        assert_eq!(fs.store().kind(&sp(&["seeded.txt"])), None);
    }

    #[test]
    fn move_into_own_descendant_and_own_ancestor_are_400() {
        let mut fs = test_tree();
        // /subdir/nested exists; moving /subdir into its own descendant…
        assert_eq!(
            fs.handle(
                &WebDavMethod::Move,
                &np("/subdir"),
                PropfindDepth::Zero,
                None,
                move_headers("/subdir/nested"),
            ),
            out(400, BodyClass::BadRequest),
            "move into own descendant"
        );
        // …and the source's own-ancestor check (move /subdir/nested to /subdir).
        assert_eq!(
            fs.handle(
                &WebDavMethod::Move,
                &np("/subdir/nested"),
                PropfindDepth::Zero,
                None,
                move_headers("/subdir"),
            ),
            out(400, BodyClass::BadRequest),
            "move into own ancestor"
        );
        // A move onto itself is equally refused.
        assert_eq!(
            fs.handle(
                &WebDavMethod::Move,
                &np("/subdir"),
                PropfindDepth::Zero,
                None,
                move_headers("/subdir"),
            ),
            out(400, BodyClass::BadRequest)
        );
        // The tree is untouched.
        assert_eq!(fs.store().kind(&sp(&["subdir", "nested", "deep.txt"])), Some(EntryKind::File));
    }

    #[test]
    fn move_subtree_moves_every_member() {
        let mut fs = test_tree();
        let outcome = fs.handle(
            &WebDavMethod::Move,
            &np("/subdir"),
            PropfindDepth::Zero,
            None,
            move_headers("/renamed"),
        );
        assert_eq!(outcome.status, 201);
        assert_eq!(fs.store().kind(&sp(&["subdir"])), None);
        assert_eq!(fs.store().kind(&sp(&["renamed"])), Some(EntryKind::Collection));
        assert_eq!(fs.store().contents(&sp(&["renamed", "b.txt"])), Some(&b"b"[..]));
        assert_eq!(fs.store().contents(&sp(&["renamed", "nested", "deep.txt"])), Some(&b"d"[..]));
    }

    #[test]
    fn move_root_is_403() {
        let mut fs = seeded();
        assert_eq!(
            fs.handle(
                &WebDavMethod::Move,
                &np("/"),
                PropfindDepth::Zero,
                None,
                move_headers("/elsewhere"),
            ),
            out(403, BodyClass::Forbidden)
        );
        // Moving ONTO the root is equally refused (nephele would recursively
        // delete the root's children here — fail closed instead).
        assert_eq!(
            fs.handle(
                &WebDavMethod::Move,
                &np("/seeded.txt"),
                PropfindDepth::Zero,
                None,
                move_headers("/"),
            ),
            out(403, BodyClass::Forbidden)
        );
        assert_eq!(fs.store().kind(&sp(&["seeded.txt"])), Some(EntryKind::File));
    }

    #[test]
    fn move_missing_or_invalid_destination_is_400() {
        let mut fs = seeded();
        // No Destination at all (source exists — the lookup passes, the
        // null-check then refuses).
        assert_eq!(
            fs.handle(
                &WebDavMethod::Move,
                &np("/seeded.txt"),
                PropfindDepth::Zero,
                None,
                RequestHeaders::default(),
            ),
            out(400, BodyClass::BadRequest)
        );
        // A missing source outranks the missing header (source ordering).
        assert_eq!(
            fs.handle(
                &WebDavMethod::Move,
                &np("/nope"),
                PropfindDepth::Zero,
                None,
                RequestHeaders::default(),
            )
            .status,
            404
        );
        // Present but unusable values.
        for raw in ["", "relative/path.txt", "not a uri", "http://", "://host/x", "/%zz"] {
            let outcome = fs.handle(
                &WebDavMethod::Move,
                &np("/seeded.txt"),
                PropfindDepth::Zero,
                None,
                move_headers(raw),
            );
            assert_eq!(outcome.status, 400, "destination {raw:?}");
        }
        assert_eq!(fs.store().kind(&sp(&["seeded.txt"])), Some(EntryKind::File));
    }

    #[test]
    fn move_absolute_form_destination_uses_only_the_path() {
        // davfs2 sends an absolute URL; the origin is ignored (single
        // adapter — the source's pathsHaveSameAdapter always passes), only
        // the path component is normalized like any request target.
        let mut fs = seeded();
        assert_eq!(
            fs.handle(
                &WebDavMethod::Move,
                &np("/seeded.txt"),
                PropfindDepth::Zero,
                None,
                move_headers("http://anywhere.invalid/moved.txt"),
            )
            .status,
            201
        );
        assert_eq!(fs.store().contents(&sp(&["moved.txt"])), Some(&b"hello"[..]));
    }

    #[test]
    fn move_through_symlink_is_403_on_either_side() {
        let mut fs = seeded();
        fs.store_mut().seed_symlink(sp(&["link"]));
        // Source through the symlink.
        assert_eq!(
            fs.handle(
                &WebDavMethod::Move,
                &np("/link/anything"),
                PropfindDepth::Zero,
                None,
                move_headers("/somewhere.txt"),
            ),
            out(403, BodyClass::Forbidden)
        );
        // Destination through (or onto) the symlink.
        assert_eq!(
            fs.handle(
                &WebDavMethod::Move,
                &np("/seeded.txt"),
                PropfindDepth::Zero,
                None,
                move_headers("/link/elsewhere"),
            ),
            out(403, BodyClass::Forbidden)
        );
        assert_eq!(
            fs.handle(
                &WebDavMethod::Move,
                &np("/seeded.txt"),
                PropfindDepth::Zero,
                None,
                move_headers("/link"),
            ),
            out(403, BodyClass::Forbidden)
        );
        assert_eq!(fs.store().kind(&sp(&["seeded.txt"])), Some(EntryKind::File));
    }

    // ---- root confinement (workspace-root structural safety) ----

    #[test]
    fn encoded_traversal_stays_inside_the_root_end_to_end() {
        // share.test.ts's encoded-traversal fixtures: nothing may escape the
        // workspace root; vb-share clamps every target into root-anchored
        // segments before this service ever sees it, and the store is keyed
        // by segments only, so an escape is unrepresentable.
        let mut fs = ShareFs::new(MemStore::new());
        // Host-side parent so the "/etc/passwd" shape can actually be written
        // — the point is it lands at root/etc/passwd, never outside.
        assert_eq!(
            fs.handle(&WebDavMethod::Mkcol, &np("/etc"), PropfindDepth::Zero, None, RequestHeaders::default()),
            out(201, BodyClass::Created)
        );
        let put = fs.handle(&WebDavMethod::Put, &np("/..%2Fvb-escape-target.txt"), PropfindDepth::Zero, Some(b"e1"), RequestHeaders::default());
        assert_eq!(put.status, 201);
        let put = fs.handle(&WebDavMethod::Put, &np("/%2e%2e/vb-escape-target.txt"), PropfindDepth::Zero, Some(b"e2"), RequestHeaders::default());
        assert_eq!(put.status, 204, "same clamped path → overwrite");
        let put = fs.handle(&WebDavMethod::Put, &np("/..%2f..%2fetc/passwd"), PropfindDepth::Zero, Some(b"e3"), RequestHeaders::default());
        assert_eq!(put.status, 201);
        let put = fs.handle(&WebDavMethod::Put, &np("/subdir/%2e%2e/%2e%2e/escape.txt"), PropfindDepth::Zero, Some(b"e4"), RequestHeaders::default());
        assert_eq!(put.status, 201);

        // All writes landed inside the root — the oracle's security property
        // ("nothing is written outside the root"), stated structurally.
        let store = fs.store();
        assert_eq!(store.kind(&sp(&["vb-escape-target.txt"])), Some(EntryKind::File));
        assert_eq!(store.contents(&sp(&["vb-escape-target.txt"])), Some(&b"e2"[..]));
        assert_eq!(store.kind(&sp(&["etc", "passwd"])), Some(EntryKind::File));
        assert_eq!(store.kind(&sp(&["escape.txt"])), Some(EntryKind::File));
        for (path, _) in store.entries() {
            assert!(!path.is_root());
            let url = path.to_url();
            assert!(url.starts_with('/') && !url.starts_with("//"), "{url}");
        }
    }

    #[test]
    fn raw_dot_segments_are_rejected_before_the_service() {
        // vb-share's policy refuses raw traversal (400 at the policy layer)
        // before normalization, so a StorePath for it cannot even be built —
        // fail-closed at the boundary.
        for raw in ["/../escape.txt", "/subdir/../../escape.txt", "/..", "/."] {
            assert!(vb_share::path::normalize_target(raw).is_err(), "{raw}");
        }
        // Whatever passes normalization is root-anchored.
        let normalized = vb_share::path::normalize_target("/..%2Fescape.txt").expect("clamped");
        let path = StorePath::from(&normalized);
        assert!(!path.is_root());
        assert_eq!(path.segments(), ["escape.txt"]);
    }

    #[test]
    fn symlink_refusal_blocks_subtree_operations() {
        // A symlink planted inside the tree blocks everything at/through it —
        // the "never follow" containment guarantee (deviation from the
        // source's followLinks: true, which could reach outside the root).
        let mut fs = seeded();
        fs.store_mut().seed_symlink(sp(&["link"]));
        let store = fs.store();
        assert_eq!(store.kind(&sp(&["link"])), Some(EntryKind::Symlink));
        for method in [
            WebDavMethod::Get,
            WebDavMethod::Head,
            WebDavMethod::Put,
            WebDavMethod::Delete,
            WebDavMethod::Move,
            WebDavMethod::Mkcol,
            WebDavMethod::Propfind,
        ] {
            let outcome = fs.handle(&method, &np("/link"), PropfindDepth::One, Some(b"x"), RequestHeaders::default());
            assert_eq!(outcome.status, 403, "{method} on symlink target");
            let deep = fs.handle(&method, &np("/link/anything"), PropfindDepth::One, Some(b"x"), RequestHeaders::default());
            assert_eq!(deep.status, 403, "{method} through symlink ancestor");
        }
    }

    // ---- shared fixtures / helpers ----

    /// `/seeded.txt`, `/subdir/{b.txt,z.txt}`, `/subdir/nested/deep.txt`.
    fn test_tree() -> ShareFs<MemStore> {
        let mut fs = seeded();
        assert_eq!(
            fs.handle(&WebDavMethod::Mkcol, &np("/subdir"), PropfindDepth::Zero, None, RequestHeaders::default()),
            out(201, BodyClass::Created)
        );
        assert_eq!(
            fs.handle(&WebDavMethod::Put, &np("/subdir/b.txt"), PropfindDepth::Zero, Some(b"b"), RequestHeaders::default()),
            out(201, BodyClass::Created)
        );
        assert_eq!(
            fs.handle(&WebDavMethod::Put, &np("/subdir/z.txt"), PropfindDepth::Zero, Some(b"z"), RequestHeaders::default()),
            out(201, BodyClass::Created)
        );
        assert_eq!(
            fs.handle(&WebDavMethod::Mkcol, &np("/subdir/nested"), PropfindDepth::Zero, None, RequestHeaders::default()),
            out(201, BodyClass::Created)
        );
        assert_eq!(
            fs.handle(
                &WebDavMethod::Put,
                &np("/subdir/nested/deep.txt"),
                PropfindDepth::Zero,
                Some(b"d"),
                RequestHeaders::default(),
            ),
            out(201, BodyClass::Created)
        );
        fs
    }
}
