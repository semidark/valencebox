//! vb-serial-io — tokio transport adapter for the QEMU serial chardev.
//!
//! Real-socket adapter behind the pure `vb-serial` channel model: dials the
//! QEMU serial chardev socket (Unix socket on POSIX, loopback TCP on win32 —
//! the shapes `sandbox/src/core/transports.ts` allocates and
//! `vb-qemu/src/args.rs` renders with `server,nowait`), wires the established
//! connection's byte stream into [`SerialChannel::feed`], forwards host input
//! through the channel's [`ByteSink`] path (`SerialChannel::send_input`)
//! back to the socket, and surfaces typed `vb_serial::SerialEvent`s to a subscriber
//! over a bounded mpsc.
//!
//! Listen-vs-dial: the emitted chardev args are
//! `-serial unix:<path>,server,nowait` / `tcp:127.0.0.1:<port>,server,nowait`
//! (`vb-qemu/src/args.rs`, logfile variant
//! `-chardev socket,id=serial0,path=<path>,server,nowait,logfile=<log>`),
//! i.e. QEMU owns the listening end. This adapter is therefore the *client*:
//! it connects and never binds. When the chardev drops (VM stop/restart), the
//! supervisor re-dials within the [`Retry`] budget — QEMU's server chardev
//! accepts a fresh connection once the previous one is gone.
//!
//! Transport-only by construction: redaction, line framing, attach admission
//! and event typing all stay in `vb-serial`; this crate moves bytes and calls
//! the model. FIFO is preserved per direction: inbound socket chunks are fed
//! in arrival order, and host input chunks are written in submission order
//! through a single session pump.
//!
//! Design constraints honored (RUST-STANDARDS.md): bounded queues and
//! backpressure (RS-05 — every queue is a bounded tokio mpsc; a slow
//! subscriber applies backpressure back through the read pump instead of
//! dropping console output), typed errors (RS-06, [`Error`], fail-closed
//! config validation at [`Console::connect`]) and no unsafe in host code
//! (RS-07, crate-wide `#![forbid(unsafe_code)]`). tokio 1.55.0 is the
//! spike-approved pin (docs/rewrite/spike-dependencies.md §3.1/§9).
//!
//! Not implemented here (separate work items): driving
//! [`SerialChannel::attach`]/`detach` from the caller (vb-serial's
//! `AttachId` has no cross-task constructor, so admission stays with the
//! worker/control plane that owns the channel handle) and live-QEMU
//! integration — tests here use in-process Unix/TCP listener peers.

#![forbid(unsafe_code)]

mod address;
mod error;
mod transport;

pub use address::{Address, Socket};
pub use error::Error;
pub use transport::{Console, ConsoleEvent, ConsoleOptions, Retry, SessionEnd};

#[cfg(test)]
mod tests;