//! Transport-independent TCP port-forward model — socket inversion (design
//! item 28, strict network containment).
//!
//! In strict mode the worker binds **no host TCP listener**: each forward is a
//! per-VM Unix socket in the VM runtime dir (`<name>.sock`), bridged over mux
//! streams opened to the target `fwd:<guestPort>` (the guest's loopback
//! service). The host never listens on TCP for forwards; consumers attach to
//! the socket (`vb __sshbridge`). This crate is the pure model behind that:
//! configuration validation, socket-name derivation, and a forward registry
//! with per-forward state, bounded admission, and explicit half-close/reset
//! connection semantics.
//!
//! TS oracle: `sandbox/src/core/port-forwards.ts`,
//! `sandbox/src/config.ts` (`validateNetworkConfig`) and
//! `sandbox/src/core/mux-rpc.ts` (`fwdTarget`/`isFwdTarget`).
//!
//! Module map:
//!   - [`config`]: [`ForwardConfig`] plus the typed validation mirror of the
//!     oracle's reject rules (UDP fail-closed, port ranges, socket-name
//!     charset) in [`ForwardCandidate::validate`]. Oracle error texts are the
//!     contract, see [`ForwardValidationError`].
//!   - [`name`]: socket-name / socket-path derivation
//!     (explicit name, else `ssh` for guest port 22, else `fwd-<port>`), the
//!     `<runtimeDir>/<name>.sock` path, the win32 named-pipe mapping, and the
//!     `fwd:<guestPort>` mux target helpers.
//!   - [`stream`]: the injected duplex-stream trait ([`DuplexStream`]) with
//!     explicit half-close ([`DuplexStream::shutdown`]) and reset
//!     ([`DuplexStream::reset`]) semantics. Trait only — no sockets, no
//!     transports.
//!   - [`registry`]: [`ForwardRegistry`] — per-forward state
//!     (accepted/attached/closed), per-connection state, bounded admission
//!     ([`ForwardPolicy`]), duplicate socket-name rejection, and the
//!     connection lifecycle that turns endpoint events into
//!     [`BridgeAction`]s (write / half-close / reset).
//!
//! Determinism: everything here is synchronous and side-effect free apart from
//! mutation of the registry; transport events are fed in by an adapter, so
//! the lifecycle is unit-testable without real sockets.
//!
//! Known gaps (adapter surface only): no real AF_UNIX socket binding, no mux
//! stream adapter, and the `ssh` ProxyCommand bridge (`vb __sshbridge`) — all
//! live behind [`DuplexStream`] and are out of scope for this pure slice.

#![forbid(unsafe_code)]

pub mod config;
pub mod name;
pub mod registry;
pub mod stream;

pub use config::{ForwardCandidate, ForwardConfig, ForwardValidationError, Protocol};
pub use name::{
    forward_socket_name, forward_socket_path, fwd_port, fwd_target, is_fwd_target,
};
pub use registry::{
    AttachError, BridgeAction, ConnectionId, ConnectionState, Event, ForwardId, ForwardPolicy,
    ForwardRegistry, ForwardState, HandleError, MUX_OPEN_FAILED, RegisterError, Side,
};
pub use stream::{DuplexStream, StreamError};
