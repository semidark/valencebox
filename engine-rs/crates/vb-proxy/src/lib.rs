//! ValenceBox transport-independent egress proxy **service state machine**.
//!
//! The service layer that consumes the pure policy decisions of `vb-egress`
//! and owns the deterministic lifecycle of proxied sessions — built exactly on
//! the `sandbox/src/core/egress-proxy.ts` `EgressProxy` class, minus every
//! transport concern:
//!
//! - **No sockets.** Bytes move through the injected [`stream::DuplexStream`]
//!   trait; dialring through the injected [`dial::Connect`] trait
//!   ([`dial::DialTarget`] encodes direct vs. upstream-proxy chaining).
//! - **No TLS.** The MITM *architecture* (secret-host gate, leaf-before-200,
//!   TLS handoff, decrypted-request rewrite gate) is modeled as state
//!   transitions over the injected [`mitm::MitmLeafProvider`]; the TLS codec
//!   is a driver concern.
//! - **No async runtime, no timers.** Every event is a plain method call
//!   ([`service::EgressProxyService`]); wall-clock behavior (rate-limit
//!   windows, the transparent peek deadline) is driven by injected
//!   [`service::EgressProxyService::tick`] and the injected
//!   [`ratelimit::RateLimiter`]. `tick` is clock-only: peek-expired sessions
//!   surface as per-session [`session::Action::Dial`]s the driver performs
//!   and attributes by session id (H-01).
//!
//! The machine mirrors the TS check/decision ordering exactly:
//!
//! 1. proxy authentication ([`vb_egress::decision::authenticate`], 407),
//! 2. per-client rate limit ([`ratelimit::RateLimiter`], 429),
//! 3. host policy, then port policy ([`vb_egress::decision::decide_request`],
//!    403),
//! 4. upstream route selection ([`vb_egress::no_proxy::route_for`]: direct vs.
//!    via-proxy, honoring the always-loopback no_proxy set),
//! 5. dial (injected `Connect`), then tunnel relay / HTTP forward / MITM
//!    handoff — with the same policy gate re-applied to decrypted MITM
//!    requests (`submit_mitm_request`, C-01).
//!
//! Teardown/join mirrors the TS pipes: one side closing or erroring destroys
//! the peer; a session is `Closed` only once both sides are gone. Terminal
//! transitions (`Denied`/`Failed`) release the admission slot and drop the
//! session immediately (C-05); closed sessions are never retained (H-09).
#![forbid(unsafe_code)]

pub mod classify;
pub mod dial;
pub mod mitm;
pub mod ratelimit;
pub mod service;
pub mod session;
pub mod stream;

pub use dial::{Connect, DialStatus, DialTarget};
pub use mitm::{LeafHandle, LeafStatus, MitmLeafProvider};
pub use ratelimit::{FixedWindowRateLimiter, RateLimiter};
pub use service::{Acceptance, EgressProxyService, MitmRoute, ServiceConfig, ServiceStats, SubmitOutcome};
pub use session::{Action, CloseCause, ForwardSpec, SessionId, SessionKind, SessionPhase, SessionView, Transport};
pub use stream::DuplexStream;

/// Re-export of the pure response-header sanitizer (HSTS/HPKP/Expect-CT
/// stripping): the MITM/TLS driver applies it when relaying upstream response
/// headers, mirroring `egress-proxy.ts` `sanitizeResponseHeaders`.
pub use vb_egress::secrets::sanitize_response_headers;
