#![forbid(unsafe_code)]
//! tokio transport adapter for the vb-qmpclient [`Transport`] trait, plus the
//! async run loop that drives the QMP session machine end to end.
//!
//! This crate is the layer `vb-qmpclient` deliberately leaves to its caller
//! ("The real chardev/QMP-socket adapter implements `Transport` and supplies
//! the clock; it is deliberately not part of this crate"):
//!
//! - [`QmpEndpoint`] names the two control-socket shapes the TS oracle
//!   implements (`sandbox/src/core/qmp.ts`): a Unix domain socket path
//!   (`connectPath`) and a loopback TCP `host:port` (`connect`).
//! - [`QmpTransport`] implements the synchronous
//!   [`Transport`](vb_qmpclient::transport::Transport) trait over a real
//!   socket: async deadline-bounded connect ([`connect_async`](QmpTransport::connect_async)),
//!   non-blocking std data path (the `into_std()` pivot — see the transport
//!   module docs for why tokio readiness cannot gate `read`/`write` here),
//!   bounded write buffering and UTF-8 chunking with fail-closed decoding.
//! - [`QmpIo`] is the async run loop: a native connect-retry loop mirroring
//!   `connectRetry` (`qmp.ts:35-53`) that hands the connected transport to
//!   the tested [`QmpClient`](vb_qmpclient::client::QmpClient) machine and
//!   pumps it, emitting typed [`IoEvent`]s to a bounded consumer channel.
//!   Framing, id correlation and command lifecycle stay in
//!   vb-qmp/vb-qmpclient (design A).
//!
//! Nothing in this crate spawns or manages QEMU processes; the tests use
//! loopback fakes only.

mod endpoint;
mod io;
mod transport;

pub use crate::endpoint::QmpEndpoint;
pub use crate::io::{GuestStats, IoConfig, IoError, IoEvent, IoEvents, QmpIo};
pub use crate::transport::{QmpTransport, DEFAULT_ATTEMPT_TIMEOUT, READ_CAP, WRITE_BUFFER_CAP};

// Types carried by the public event/ack surface — re-exported so consumers
// can name them without depending on vb-qmp/vb-model directly.
pub use vb_model::json::Value;
pub use vb_qmp::session::{MAX_LINE_LEN, NEGOTIATION_COMMAND, SessionError, Settled};