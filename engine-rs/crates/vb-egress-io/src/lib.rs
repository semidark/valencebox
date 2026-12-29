//! vb-egress-io — the real tokio egress proxy server: the transport adapter
//! that wires the pure `vb-egress` decision codecs and the deterministic
//! `vb-proxy` service state machine onto real loopback TCP sockets.
//!
//! Oracle: `sandbox/src/core/egress-proxy.ts` (`EgressProxy`: CONNECT
//! forward proxy + absolute-form plain-HTTP forwarding, token auth, policy
//! denials, upstream chaining with `no_proxy` bypass, transparent
//! `tproxy:<host>:<port>` injection, graceful stop) and
//! `sandbox/docs/NET-CONTAINMENT.md` (the guest reaches this proxy through
//! its mux relay at `127.0.0.1:3128`; non-proxy-aware clients land on the
//! transparent entry at 3129).
//!
//! Design (mirrors the vb-qmp-io adapter pattern): the state machines stay
//! authoritative — every admission, auth, rate, host/port decision, route
//! selection, 407/403/429/502/503/200 response and teardown join happens
//! inside `EgressProxyService`. This crate only implements the injected
//! actors over tokio:
//!
//! - [`stream`] — `DuplexStream` over `TcpStream` (bounded queue + write
//!   pump; `end` = FIN, `destroy` = teardown; `FlushTake` hands the write
//!   half back for the MITM socket takeover).
//! - [`dial`] — `Connect` spawning real async dials (direct or chained via
//!   the upstream proxy's `CONNECT`), answering `Pending` and delivering
//!   `dial_outcome` through the owning session task.
//! - [`forward`] — the driver side of `Action::Forward` (plain-HTTP
//!   exchange, header rewrite gate, raw response relay).
//! - [`certs`] — MITM CA + leaf certificate generation and on-disk
//!   persistence (`mitmCertsDir` layout, SHA-256-named leaf cache).
//! - [`mitm`] — the MITM TLS driver: leaf provider, guest TLS termination
//!   (rustls), header + streamed-body placeholder rewriting, upstream
//!   re-encryption (system trust + `caCertFile`, verification ON), response
//!   head sanitization.
//! - [`session`] — per-connection driver tasks (explicit + transparent
//!   pipelines, bounded 64 KiB chunk relay through the machine).
//! - [`server`] — [`ProxyServer`]: loopback listener, `inject_transparent`
//!   entry, graceful shutdown.
//!
//! Known gaps (deliberate, see the crate report):
//! - No mux relay wiring: `inject_transparent` takes an already-accepted
//!   stream; the worker's mux channel feeds it (same shape as TS
//!   `injectConnection`/`injectTransparentConnection`).
//! - MITM relays `Content-Length`-framed request bodies only: guest-chunked
//!   request bodies fail closed with 501, and one decrypted request is
//!   served per upstream TLS connection (`Connection: close`).
//! - No upstream TLS for absolute-form `https://` forwarding (501).
//! - Rate-limit/peek timing uses the machine clock advanced by a 250 ms
//!   housekeeping tick rather than per-event wall clock.

#![forbid(unsafe_code)]

mod certs;
mod config;
mod dial;
mod forward;
mod mitm;
mod server;
mod session;
mod stream;

pub use config::ProxyConfig;
pub use server::{InjectError, ProxyServer};
// Re-exports so callers can build a `ProxyConfig` without path-depping the
// pure crates themselves (worker wiring convenience, same pattern as
// vb-proxy re-exporting vb-egress pieces).
pub use vb_egress::policy::EgressPolicyConfig;
pub use vb_egress::upstream::{parse_upstream_proxy, UpstreamProxy};
pub use vb_model::domain::EgressPolicy;
