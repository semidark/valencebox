//! ValenceBox **transport-independent WebDAV share filesystem/CRUD model**.
//!
//! The resource layer that sits below the pure request policy of `vb-share`
//! and above any future HTTP/`mux` transport: a deterministic store model and
//! a service that turns a policy-checked method + target + `Depth` into the
//! exact status/body outcome the oracle produces — with **no filesystem, no
//! XML, no HTTP server**.
//!
//! # Source of truth
//!
//! Every behaviour is derived from the existing TypeScript product, not
//! invented:
//!
//! | Concern | Source |
//! | --- | --- |
//! | CRUD status codes (PUT 201/204, MKCOL 201, DELETE 204, GET 200/204, 404) | `nephele/dist/Methods/{PUT,GET_HEAD,DELETE,MKCOL}.js` over `@nephele/adapter-file-system` (wired in `sandbox/src/core/http-share.ts`) |
//! | Collection semantics (PUT over collection 405, MKCOL over existing 405, parent-missing 409, parent-not-collection 403, root-resource 403) | same, incl. `Adapter.getParentResource` + `Resource.setStream`/`create` |
//! | PROPFIND `Depth` expansion as data (0/1/infinity) | `nephele/dist/Methods/PROPFIND.js` |
//! | Confinement (nothing written outside the root) | `sandbox/test/share.test.ts` traversal section + `Adapter.urlToRelativePath` clamp (already enforced by `vb-share::path`) |
//! | Canonical hrefs (`encodeURIComponent` per segment, collection trailing slash) | `Resource.getCanonicalPath`/`getCanonicalUrl` |
//!
//! # What is intentionally NOT here
//!
//! - **No filesystem.** [`store::ShareStore`] operates on injected abstract
//!   segment paths ([`path::StorePath`]); a real workspace-directory adapter
//!   is a future milestone (it maps segments to host path components and
//!   fails closed on symlinks — see below).
//! - **No WebDAV XML.** PROPFIND yields the depth-selected [`model::PropfindEntry`]
//!   list *as data* (canonical URL, kind, and the store's size/mtime when
//!   available); 207 XML serialization (and PROPPATCH/COPY/LOCK bodies) are
//!   separate later items. MOVE is modeled (header-driven, no body — the
//!   davfs2 rename path); COPY/PROPPATCH/LOCK/UNLOCK return 501 here.
//! - **No HTTP server / no auth / no codec.** Byte transport, Basic auth,
//!   `Depth`-header validation and raw-vs-encoded path policy all live in
//!   `vb-share`; this crate consumes their outputs ([`vb_share::path::NormalizedPath`],
//!   [`vb_share::method::WebDavMethod`]) and a typed [`model::PropfindDepth`].
//!
//! # Deliberate deviations (all fail-closed, all documented)
//!
//! - **Symlink/traversal refusal:** the oracle adapter defaults to
//!   `followLinks: true` and *follows* in-tree symlinks — a link can reach
//!   outside the workspace root. This service refuses 403 any operation whose
//!   target or ancestor is a symlink instead (the "never follow" containment
//!   guarantee). Root-confinement is additionally structural: store paths are
//!   root-anchored segment lists, so "outside the root" is unrepresentable.
//! - **Deterministic listing order:** PROPFIND entry lists are sorted by
//!   canonical URL (the oracle's `readdir` order is arbitrary).
//! - **Total dispatch:** any method/state combination produces a typed
//!   outcome (never a panic); store failures beyond the service's
//!   preconditions map defensively to [`model::BodyClass::Internal`].
//!
//! # Layering
//!
//! ```text
//! vb-share policy (auth → path → method → depth)
//!        │  NormalizedPath + WebDavMethod + Depth
//!        ▼
//! service.rs  ShareFs —— containment/refusal + status mapping
//!        │  ShareStore::stat/read/write_file/mkcol/delete/move_path/list
//!        │  /same_entry (StorePath)
//!        ▼
//! store.rs    ShareStore trait + MemStore (deterministic in-memory tree)
//! ```
#![forbid(unsafe_code)]

pub mod model;
pub mod path;
pub mod service;
pub mod store;

pub use model::{BodyClass, Entry, EntryKind, EntryStat, Outcome, PropfindDepth, PropfindEntry};
pub use path::StorePath;
pub use service::{RequestHeaders, ShareFs};
pub use store::{MemStore, ShareStore, StoreError};
