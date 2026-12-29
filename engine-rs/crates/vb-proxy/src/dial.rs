//! The connect actor boundary: how the machine orders an upstream stream.
//!
//! The machine computes the dial *target* first — the pure
//! [`vb_egress::no_proxy::route_for`] decision (direct vs. chain through the
//! host-side upstream proxy), mirroring `egress-proxy.ts` `connectUpstream` /
//! `isDirectUpstream` — then hands it to the injected [`Connect`] actor. The
//! actor answers immediately (already connected, or a hard failure) or with
//! [`DialStatus::Pending`], in which case the driver must deliver the eventual
//! outcome via [`crate::service::EgressProxyService::dial_outcome`].

use crate::stream::DuplexStream;
use vb_egress::upstream::UpstreamProxy;

/// Where the machine wants bytes dialed to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DialTarget {
    /// Dial `host:port` directly (no upstream configured, or the target
    /// matches the no_proxy set — including the always-loopback entries).
    Direct { host: String, port: u16 },
    /// Dial the upstream proxy and speak `CONNECT target_host:target_port`
    /// through it (host-side chaining, `connectViaUpstreamProxy`). The
    /// upstream's pre-rendered `Proxy-Authorization` rides along.
    ViaUpstream {
        target_host: String,
        target_port: u16,
        upstream: UpstreamProxy,
    },
}

/// Result of the injected actor's dial attempt.
pub enum DialStatus {
    /// Connected synchronously; the machine owns the stream from here on.
    Connected(Box<dyn DuplexStream>),
    /// Dial started but not finished: the driver will deliver the result via
    /// `Service::dial_outcome` (transport-level async, TS Promise semantics).
    Pending,
    /// Hard failure (DNS/refused/timeout) with a message for the 502 body.
    Failed(String),
}

/// The injected connect actor (`egress-proxy.ts` `connectDirect` /
/// `connectViaUpstreamProxy`, made a trait so the service state machine never
/// touches a socket).
pub trait Connect {
    fn dial(&mut self, target: &DialTarget) -> DialStatus;
}
