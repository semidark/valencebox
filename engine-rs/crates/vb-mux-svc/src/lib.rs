//! vb-mux-svc — host-side mux service router: the glue that routes
//! guest-initiated mux streams to the host services.
//!
//! This is the Rust mirror of the TS oracle `wireMux()` in
//! `sandbox/src/core/vm-instance.ts`: it takes a connected host-role
//! [`vb_mux::MuxChannel`], accepts the streams the guest `valencebox-mux`
//! daemon opens, and lands their bytes in the service crates — egress
//! traffic in `vb-egress-io`, WebDAV share traffic in `vb-share-http` —
//! so vb-workerd only has to wire services in, not speak the mux protocol.
//!
//! # Targets (exact names from `guest/guest-mux/src/main.rs`)
//!
//! | Target | Direction | Handling |
//! | --- | --- | --- |
//! | `proxy` | guest → host | byte pump into the proxy's explicit-proxy loopback listener (guest speaks CONNECT / absolute-form + token there) |
//! | `tproxy:<host>:<port>` | guest → host | [`vb_egress_io::ProxyServer::inject_transparent`] |
//! | `share` | guest → host | byte pump into the share server's loopback listener |
//! | `shutdown` | host → guest | typed [`ShutdownNotifier`] callback; an inbound `shutdown` stream is accepted and gracefully dropped (oracle behavior) |
//! | `fwd:<guestPort>` | host → guest | registered [`FwdHandler`] pass-through (vb-workerd wires vb-forwards later; this crate does not depend on it) |
//! | anything else | — | refused: `OPEN_FAIL unknown target '<target>'` |
//!
//! # Architecture
//!
//! One pump task owns the `MuxChannel` and the transport socket. Every
//! routed stream gets a [`MuxStream`] (`AsyncRead + AsyncWrite`) backed by
//! bounded mpsc queues (RS-05): a stalled consumer holds mux credit instead
//! of memory, and a dead or erroring handler only ever resets its own
//! stream (isolation). FIN/RESET semantics map 1:1: `shutdown()` on a
//! `MuxStream` sends FIN, dropping it mid-stream sends RESET, and a peer
//! RESET surfaces as `ConnectionReset` on reads.
//!
//! # Known seam gaps (documented, interim by design)
//!
//! - **Share has no injection entry.** `vb-share-http` only accepts real
//!   TCP connections (its own docs list the mux seam as future work), so
//!   `share` streams are bridged to its loopback listener (`local_addr()`)
//!   by a byte pump. When vb-share-http grows an `inject_connection`-style
//!   entry, `Route::Share` switches to it without an API change here.
//! - **`tproxy` injection takes a `std::net::TcpStream`.**
//!   `ProxyServer::inject_transparent` is TCP-shaped, so each transparent
//!   stream is bridged through an ephemeral loopback socket pair (server
//!   end injected, client end pumped). The pair is set up fully async and
//!   the accepted peer is verified to be the pump's own client end (H-16),
//!   so no local process can race the ephemeral port into the VM's
//!   transparent egress stream. An abstract-duplex injection entry in
//!   vb-egress-io would remove the pair.
//!
//! [`ShutdownNotifier`]: crate::ShutdownNotifier
//! [`FwdHandler`]: crate::FwdHandler

#![forbid(unsafe_code)]

mod bridge;
mod error;
mod muxstream;
mod pump;

pub use bridge::{FwdHandler, MuxBridge, MuxBridgeBuilder, ShutdownNotifier};
pub use error::Error;
pub use muxstream::MuxStream;
