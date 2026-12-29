//! ValenceBox **WebDAV XML body codec** — the XML half of the host share.
//!
//! A self-contained, deterministic codec for the minimal WebDAV XML subset
//! the share actually exchanges: PROPFIND / PROPPATCH / LOCK / UNLOCK request
//! bodies and the 207 Multi-Status (and LOCK discovery) response bodies, with
//! **no third-party dependencies** — the XML handling in [`xml`] is hand-rolled
//! so the codec stays minimal, deterministic, and independent of any shared
//! XML stack (the oracle has none).
//!
//! # Layering
//!
//! ```text
//! vb-share  policy (auth → path → method → Depth header)   — no XML
//! vb-sharefs ShareFs (CRUD status mapping; PROPFIND entry set as data)
//!        │  NormalizedPath + WebDavMethod + PropfindDepth + Vec<Entry>
//!        ▼
//! vb-webdav THIS CRATE — XML bodies only:
//!   propfind  (prop/allprop/include/propname request bodies)
//!   proppatch (ordered set/remove + per-prop status responses)
//!   lock      (lockinfo, lockdiscovery/activelock, Timeout, lock tokens)
//!   unlock    (Lock-Token header)
//!   multistatus (207 serialization, oracle-identical shape & status lines)
//!   mkcol     (body refusal, 415)
//! ```
//!
//! Body bytes go **in**, owned WebDAV values come **out** (and the reverse for
//! the writers). No HTTP, no headers policy, no filesystem: those live in
//! `vb-share` / `vb-sharefs` / a future transport.
//!
//! # Source of truth
//!
//! Every behaviour is derived from the existing TypeScript product, not
//! invented (the `nephele` stack wired up in `sandbox/src/core/http-share.ts`):
//!
//! | Concern | Source |
//! | --- | --- |
//! | 207 body shape, `<propstat>` child order, `status` line text | `nephele/dist/MultiStatus.js` (`Status`/`PropStatStatus`/`MultiStatus.render`) |
//! | Namespace handling (DAV: as bare names, others as `uri%%local`) | `nephele/dist/Methods/Method.js` (`parseXml`/`renderXml`) |
//! | PROPFIND request body → prop/allprop/include/propname + 200/403/401/404/500 propstat classes | `nephele/dist/Methods/PROPFIND.js` |
//! | PROPPATCH ordered set/remove, per-prop 424 default / 403 protected | `nephele/dist/Methods/PROPPATCH.js` |
//! | LOCK lockinfo requirements + active-lock discovery serialization + `Timeout` header | `nephele/dist/Methods/LOCK.js` + `Method.formatLocks` |
//! | UNLOCK `Lock-Token` header + 412 `lock-token-matches-request-uri` body | `nephele/dist/Methods/UNLOCK.js` |
//! | MKCOL body refusal (415) | `nephele/dist/Methods/MKCOL.js` |
//! | Reason phrases (`HTTP/1.1 404 Not Found`) | `nephele/dist/HTTPStatusMessages.js` |
//! | Typed depth + entry conventions | `vb-sharefs` (`PropfindDepth`, `Entry`, `EntryKind`) |
//! | Wire interop target | the frozen guest's davfs2 (`use_locks 0`, `use_expect100 0`) |
//!
//! # What is intentionally NOT here
//!
//! - **No HTTP server, no sockets**: bodies are `&[u8]` in, owned values out.
//! - **No header policy**: `Depth` / `Timeout` / `Lock-Token` headers are
//!   *codec-parsed* only where a body/handoff needs them ([`lock`]); the
//!   vb-share policy layer owns the accept/reject contract.
//! - **No property store semantics**: a 200-vs-404 propstat split is data the
//!   resource layer computes; this crate renders what it is given (and its
//!   tests freeze the oracle's exact propstat shapes and status lines).
//! - **No generic XML API**: the tree in [`xml`] is a private engine for the
//!   WebDAV subset, not a public serialization surface.
//!
//! # Deliberate deviations (all documented, all fail-closed)
//!
//! - **No namespace** (an element with neither prefix nor default `xmlns`) is
//!   treated as `DAV:` for request-level elements. The oracle 400s such
//!   bodies (`{%%propfind}` ≠ `propfind`); accepting them is a documented
//!   tolerance so hand-written fixtures and minimal clients parse. davfs2
//!   always declares `xmlns:D="DAV:"`, so this is never exercised in
//!   production.
//! - **Writer emits compact XML** (no pretty-printing). The oracle's pretty
//!   mode is `NODE_ENV != 'production'`-dependent; compact output is
//!   deterministic and namespace-equivalent, which is all davfs2 (a
//!   namespace-aware libxml2 parser) observes.
//! - **Unsupported constructs fail closed**: DTDs, unbound namespace
//!   prefixes, unterminated comments/CDATA/entities, over-deep nesting and
//!   non-UTF-8/NUL input are typed errors (policy maps them to 400), which is
//!   intentionally stricter than xml2js's lax behaviours on a few corners.
//! - **LOCK owner echo is simplified**: the oracle stores the parsed owner
//!   *tree* and echoes it; this codec captures the two shapes it matters for
//!   ([`Owner::Href`] / [`Owner::Text`]). Nested foreign-NS owner trees are
//!   not round-tripped byte-for-byte (the product pins `locks: "disallow"`
//!   and the guest runs `use_locks 0`, so the guest never sends one).
#![forbid(unsafe_code)]

pub mod error;
pub mod lock;
pub mod mkcol;
pub mod multistatus;
pub mod name;
pub mod propfind;
pub mod proppatch;
pub mod status;
pub mod unlock;
pub mod xml;

pub use error::WebdavCodecError;
pub use lock::{ActiveLock, LockDepth, LockInfo, LockScope, LockTimeout, LockToken, LockType, Owner};
pub use multistatus::{ErrorCode, MultiStatus, Prop, PropStat, PropValue, Response, ResponseKind};
pub use name::{QName, DAV_NAMESPACE};
pub use propfind::{Depth, PropfindMode, PropfindRequest};
pub use proppatch::{PropChange, PropChangeKind, PropPatchError, PropPatchFailures, ProppatchRequest};
