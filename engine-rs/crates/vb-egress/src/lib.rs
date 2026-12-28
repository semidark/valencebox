// ValenceBox transport-independent egress policy/proxy codec + decision library.
//
// Oracle: `sandbox/src/core/egress-proxy.ts` (policy checks, auth,
// placeholder/secret rewriting, tproxy target parsing) and
// `sandbox/src/config.ts` (upstream proxy URL parsing, no_proxy parsing and
// matching, fail-closed config validation). This crate owns the *decisions*
// and the *wire-shape codecs*; it owns no sockets, no TLS, no filesystem and
// no environment access — the production proxy (worker/Electron) injects
// streams and asks this library what to do.
//
// Hard constraints (enforced at compile time, mirroring vb-model/vb-transform):
//   - `#![no_std]` + alloc-only: no `std`, therefore no fs/env/net/process.
//   - `#![forbid(unsafe_code)]` (RS-07).
//   - Zero third-party dependencies; only `vb-model` (domain enums + JSON
//     value model for fail-closed config input).
//
// M-06 (REVIEW-2026-12-28): this crate owns the SINGLE oracle-faithful
// `upstreamProxy`/`upstreamNoProxy` parser stack ([`js`], [`ip`],
// [`upstream`], [`no_proxy`]); `vb-config` delegates to it so config-load
// and worker-boot accept exactly the same inputs (the two divergent
// parsers were the review finding).
//
// Known gaps (deliberately out of scope, see PLAN M1 row and the crate report):
//   - No production socket proxy, CONNECT/MITM TLS handling, or mux/share
//     integration (those consume `decision::decide_request` + `secrets`).
//   - Secret *resolution* (reading `fromFile`/`fromEnv`) is I/O and stays
//     with the config-loading layer; here only the pure config shape is
//     validated (`config::SecretSpec`). Placeholder *generation* needs a
//     CSPRNG owned by the caller (`secrets::placeholder_from_seed`).
//   - Randomness for the proxy auth token is likewise the caller's job
//     (`spec.ts` `generatePlaceholder()`); this crate only gates on it.
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod base64;
pub mod config;
pub mod decision;
pub mod host;
pub mod ip;
pub mod js;
pub mod no_proxy;
pub mod policy;
pub mod secrets;
pub mod upstream;

pub use policy::{host_allowed, port_allowed, EgressPolicyConfig};
pub use vb_model::domain::EgressPolicy;
