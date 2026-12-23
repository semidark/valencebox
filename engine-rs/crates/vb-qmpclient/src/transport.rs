//! The injected transport boundary.
//!
//! The TS oracle owns a `net.Socket` (`sandbox/src/core/qmp.ts`). This crate
//! never creates one: the transport is an injected [`Transport`] object whose
//! four methods mirror exactly what the TS client does with the socket —
//! create/connect (`net.createConnection`), read (`sock.on("data")`), write
//! (`sock.write`) and destroy (`sock.destroy`) — plus the caller's clock.
//!
//! UTF-8 disposition is the adapter's job: [`Transport::read`] yields `String`
//! chunks (TS relies on `sock.setEncoding("utf8")`, `qmp.ts:65`), and
//! [`Transport::write`] takes the exact request line the session produced.
//! A real QMP chardev/Unix-socket adapter (future layer) maps its byte stream
//! onto this trait; nothing here performs I/O.

use alloc::string::String;

/// A transport-level failure, carrying the reason text the TS client would
/// surface from the socket `error` event or a failed `createConnection`
/// attempt. The text is propagated verbatim into
/// [`vb_qmp::session::SessionError::Transport`], which rejects outstanding
/// work with it (TS `qmp.ts:68-69`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransportError {
    message: String,
}

impl TransportError {
    /// Wrap a reason message (e.g. `"connect ECONNREFUSED"`, `"QMP chardev
    /// gone"`).
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    /// The reason text.
    pub fn message(&self) -> &str {
        &self.message
    }
}

/// A QMP transport: connect/read/write/close over something that is not a
/// socket in this crate (the real chardev adapter lives outside the boundary).
///
/// The client calls these in lockstep with the TS oracle:
///   - [`Transport::connect`](trait@Transport::connect) on every
///     `tryConnect` attempt (the first attempt fires at the first pump after
///     [`QmpClient::connect`](crate::client::QmpClient::connect));
///   - [`Transport::read`](trait@Transport::read) drained after the transport
///     is up (greeting, events and replies arrive as `String` chunks);
///   - [`Transport::write`](trait@Transport::write) for every request line the
///     session promotes (initial send or queue promotion);
///   - [`Transport::close`](trait@Transport::close) on every teardown path
///     (replacement, disconnect, transport failure, timeout) — mirroring
///     `cleanup`'s `sock?.destroy()` (`qmp.ts:76`).
///
/// Implementations must be cheap and non-blocking from the caller's viewpoint:
/// `read` returns `Ok(None)` when no data is available yet, and the client
/// treats `Err` as the socket `close`/`error` equivalent.
pub trait Transport {
    /// Establish the connection (TS `net.createConnection` inside
    /// `tryConnect`, `qmp.ts:60`). `Err` is a failed attempt: the retry loop
    /// keeps it as `lastErr` and backs off before trying again.
    fn connect(&mut self) -> Result<(), TransportError>;

    /// Poll for readable data. `Ok(None)` means "nothing yet" (the client
    /// stops draining); `Ok(Some(chunk))` is one chunk of the byte-as-text
    /// stream; `Err` means the transport closed or failed (TS `close`/`error`
    /// handlers, `qmp.ts:68-69`): the client tears everything down with the
    /// error message.
    fn read(&mut self) -> Result<Option<String>, TransportError>;

    /// Write one complete request line (with its trailing `\n`). `Err` is
    /// recorded and surfaces as a transport failure on the next pump (TS
    /// write errors arrive asynchronously on the socket).
    fn write(&mut self, line: &str) -> Result<(), TransportError>;

    /// Destroy the transport (TS `sock?.destroy()`). Idempotent; the client
    /// calls it exactly once per teardown, before dropping its reference.
    fn close(&mut self);
}