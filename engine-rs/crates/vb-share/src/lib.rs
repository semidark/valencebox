//! Transport-independent WebDAV/share request policy and codec.
//!
//! This crate is the pure half of the ValenceBox host WebDAV share: it turns
//! raw request bytes (from a TCP listener today, from a mux-injected stream in
//! strict network mode — the codec is transport-agnostic by construction) into
//! typed, policy-checked requests, and it owns the share configuration
//! boundary between the host and the frozen guest.
//!
//! # Source of truth
//!
//! Every behaviour here is derived from the existing TypeScript product, not
//! invented:
//!
//! | Concern | Source |
//! | --- | --- |
//! | Share auth (user `valence`, password = share token, realm) | `sandbox/src/core/http-share.ts` (`CustomAuthenticator` wiring) |
//! | Auth header parsing / 401 messages / `WWW-Authenticate` | `@nephele/authenticator-custom` + `http-auth-utils-hperrin` (resolved deps of the above) |
//! | Raw `..`/`.` segment refusal (400 "Bad request.") | `nephele/dist/createServer.js` (`checkRequestPath`) |
//! | Percent-decode + clamp-to-root path semantics | `@nephele/adapter-file-system` (`Adapter.urlToRelativePath`, `path.join`) |
//! | Method support / 405 / 501 split | `nephele/dist/createServer.js` routes + `Adapter.getMethod` |
//! | Error → status mapping | `nephele/dist/catchErrors.js` |
//! | PROPFIND `Depth` rules | `nephele/dist/Methods/PROPFIND.js` |
//! | Properties/locks "disallow" adapter config | `sandbox/src/core/http-share.ts` (`FileSystemAdapter` options) |
//! | Share config boundary (`{port, token}` fw_cfg payload) | `sandbox/src/core/spec.ts` (`shareConfigPayload`) + `sandbox/guest/usr/local/libexec/mount-share.sh` |
//! | Observable behaviour (401s, CRUD round-trip, traversal rejection) | `sandbox/test/share.test.ts` |
//!
//! # What is intentionally NOT here
//!
//! - No HTTP server, no sockets, no `std::net`: the codec operates on byte
//!   slices only. The future native service (M4) will feed it from either a
//!   listener or mux-injected streams.
//! - No filesystem backend: normalized paths are URL-level segment lists, not
//!   host paths. Mapping them onto a workspace root (with the adapter's
//!   `followLinks`/permission checks) is the future adapter's job.
//! - No TLS, no response construction (status codes are exposed, bodies are
//!   not built), no WebDAV XML (PROPFIND/PROPPATCH bodies) — policy and
//!   classification only.
//! - No chunked transfer decoding: the frozen guest's davfs2 is configured
//!   with `use_expect100 0` and sends `Content-Length` bodies
//!   (`sandbox/guest/Dockerfile`); `Transfer-Encoding` is rejected as a typed
//!   error. Real-client chunked interop is listed as remaining work in the
//!   report and in `README.md`.
//!
//! # Layering
//!
//! ```text
//! bytes ──▶ request.rs (HTTP/1.1 codec, incremental)
//!        ──▶ policy.rs (auth → path → method, in the source's middleware order)
//!              ├── auth.rs    (Basic auth policy, WWW-Authenticate)
//!              ├── path.rs    (raw dot-segment refusal, percent-decode, clamped normalize)
//!              ├── method.rs  (WebDavMethod + 405/501/routed classification)
//!              ├── config.rs  (ShareConfig, token, fw_cfg payload, adapter policy)
//!              └── error.rs   (typed errors + source-derived status mapping)
//! ```
#![forbid(unsafe_code)]

pub mod auth;
pub mod config;
pub mod error;
pub mod method;
pub mod path;
pub mod policy;
pub mod request;
