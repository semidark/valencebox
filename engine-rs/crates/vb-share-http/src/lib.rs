//! ValenceBox **WebDAV share HTTP/1.1 server** — the real tokio transport for
//! the share, wiring the pure, fixture-verified crates into a running server.
//!
//! # Layering
//!
//! ```text
//! tokio TcpListener (127.0.0.1:<fw_cfg port>)
//!        │  per-connection task, bounded by a Semaphore (RS-05)
//!        ▼
//! vb-share::request::RequestParser   byte chunks → ParsedRequest (framing)
//! vb-share::policy::evaluate         auth (OPTIONS-exempt) → raw path →
//!                                    method → Depth → normalize
//!                                    (the http-share.ts oracle order)
//! vb-sharefs::ShareFs::handle        typed Outcome (status + BodyClass)
//!        │
//!        ▼
//! THIS CRATE  Outcome/ShareError → HTTP/1.1 response bytes, keep-alive,
//!             graceful shutdown (JoinSet drain), fw_cfg config loading
//! ```
//!
//! # Source of truth
//!
//! | Concern | Source |
//! | --- | --- |
//! | Framing/policy/status mapping | `vb-share` (itself derived from `sandbox/src/core/http-share.ts` + the nephele stack) — consumed, never re-implemented here |
//! | CRUD outcomes (201/204/207/404/…) | `vb-sharefs::ShareFs` — consumed |
//! | 207 serialization + PROPFIND body parsing | `vb-webdav` (mirror of `nephele/dist/MultiStatus.js` + `Methods/PROPFIND.js`) — consumed, never re-implemented here |
//! | Listener shape (`127.0.0.1`, `{port, token}` fw_cfg payload) | `sandbox/src/core/http-share.ts` `start()` (`server.listen(port, "127.0.0.1")`) + `sandbox/src/core/spec.ts` `shareConfigPayload` |
//! | tokio API facts (TcpListener::accept, AsyncReadExt/AsyncWriteExt, spawn/JoinSet/Semaphore/Notify, task cancellation) | docs.rs/tokio 1.55 via Context7, spike `docs/rewrite/spike-dependencies.md` §3.1/§5.1/§8.1 |
//!
//! # What is intentionally NOT here
//!
//! - **No filesystem backend.** The server runs [`ShareFs`] over
//!   [`MemStore`] (deterministic in-memory tree). The real workspace-directory
//!   adapter (host-path mapping, symlink policy) is a future milestone; the
//!   store is injected at construction so swapping it is a one-line change.
//! - **No complete live-property set.** The 207 body is rendered by the
//!   oracle-exact `vb-webdav` codec ([`multistatus`]). The live set is
//!   `resourcetype` plus `getcontentlength`/`getlastmodified` for
//!   non-collections whose store reported size/mtime; every other DAV live
//!   property the oracle answers (`getetag`, `creationdate`, `getcontenttype`,
//!   `supportedlock`, quotas) stays in the 404 propstat (precise gap:
//!   `src/multistatus.rs`).
//! - **Bounded buffering, streamed GET bodies.** Request bodies are fully
//!   buffered by the codec (davfs2 PUTs with `Content-Length`,
//!   `use_expect100 0`) but capped at [`MAX_BODY_BYTES`] (413 beyond — H3);
//!   file GET responses stream out of the store in bounded chunks
//!   (never materialized whole). `Expect: 100-continue` is *not* acted on
//!   (the codec yields head+body atomically, so a body-waiting client would
//!   stall — the frozen guest never sends it).
//! - **No mux-injected connection path yet.** Strict network mode hands the
//!   TS share mux streams via `injectConnection`; here the listener is the
//!   only transport. The per-connection handler is transport-shape-neutral
//!   (parser + policy + fs are pure), so the mux seam is future work.
//!
//! # Deliberate deviations (all fail-closed, all documented)
//!
//! - **Parse errors close the connection** after a 400 (the codec contract:
//!   the source stack stops parsing a broken head).
//! - **Per-connection idle deadline** (RS-04): a connection idle for
//!   [`DEFAULT_IDLE_TIMEOUT`] between requests is closed. The TS server sets
//!   no timeout; this is a bounded-resource hardening (RS-05) for the worker
//!   context and is configurable.
//! - **Reason phrases / error bodies** are minimal placeholders: the oracle
//!   (express/nephele) sends HTML error pages and extension-derived
//!   `Content-Type`s; davfs2 consumes status codes, not bodies. TODOs mark
//!   the parity work.
#![forbid(unsafe_code)]

pub mod fwcfg;
pub mod multistatus;
pub mod response;
pub mod server;

pub use fwcfg::{load_share_config, loopback_bind_address};
pub use server::{DEFAULT_IDLE_TIMEOUT, ShareHttp, ShareHttpServer, ShutdownHandle};
/// The wire transport re-exports the codec's body cap so the server and its
/// end-to-end tests share one number with the parser (H3).
pub use vb_share::request::MAX_BODY_BYTES;