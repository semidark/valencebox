//! The real transport: a tokio-connected QMP socket exposed through the
//! synchronous [`vb_qmpclient::transport::Transport`] trait.
//!
//! This is the layer `vb-qmpclient/src/lib.rs` leaves to its caller ("The
//! real chardev/QMP-socket adapter implements `Transport` and supplies the
//! clock; it is deliberately not part of this crate"). It owns the socket —
//! the two control-socket shapes the TS oracle implements via
//! `net.createConnection` (`qmp.ts:28/:32`) — and the UTF-8 chunking the TS
//! client gets from `sock.setEncoding("utf8")` (`qmp.ts:65`). Framing, id
//! correlation and command lifecycle stay in `vb-qmp`/`vb-qmpclient`;
//! nothing here parses QMP.
//!
//! Connection path vs. data path:
//!   - Connecting is async and deadline-bounded: [`QmpTransport::connect_async`]
//!     runs `tokio::net::{UnixStream,TcpStream}::connect` under
//!     `tokio::time::timeout` (RS-04: every connect attempt carries an
//!     explicit deadline; the run loop passes the per-attempt budget).
//!   - Once connected, the stream is converted with `into_std()` and kept
//!     **non-blocking**, so the trait's synchronous `read`/`write` contract
//!     ("`Ok(None)` when no data is available yet") is served by plain
//!     non-blocking syscalls returning `WouldBlock`.
//!
//!     Why not tokio's `try_read`/`try_write` directly? Their readiness
//!     gating depends on a live runtime driver updating the registration's
//!     readiness bits (`tokio::runtime::io::Registration::try_io` reads
//!     `ScheduledIo::ready_event`); a stream that outlives the runtime that
//!     created it (the synchronous [`Transport::connect`] facade below, and
//!     any caller outside the driving runtime) would never see readiness
//!     updates and would wedge in `WouldBlock` forever. The `into_std()`
//!     conversion happens while the runtime is still alive (inside
//!     `connect_async`), after which no reactor state is needed at all. The
//!     data path is therefore identical inside and outside a runtime — one
//!     implementation, no runtime-lifetime footgun.
//!
//! The sync [`Transport::connect`] facade: already-connected is `Ok(())`;
//! inside a tokio runtime it fails closed (a blocking connect on a reactor
//! thread is forbidden — callers must use [`connect_async`](Self::connect_async)
//! and the run loop pre-connects before handing the transport to
//! [`vb_qmpclient::client::QmpClient`]); outside a runtime it builds a
//! temporary current-thread runtime and bounds the attempt with
//! [`attempt_timeout`](Self::with_attempt_timeout).
//!
//! Bounds (RS-05): pending writes are buffered up to [`WRITE_BUFFER_CAP`]
//! bytes (64 KiB) — beyond that [`Transport::write`] fails instead of growing
//! without limit. Reads are drained per call (one 4 KiB buffer at a time) and
//! bounded by the peer. A clean EOF (`read` → `Ok(0)`) never swallows data:
//! the call that observes EOF still delivers the bytes drained so far, and
//! only the next read reports the closed connection (M-11).
//!
//! UTF-8 disposition (the adapter's job per `vb-qmpclient` docs): incomplete
//! multi-byte tails are held between reads; genuinely invalid UTF-8 fails
//! closed (TS would surface a replacement-char stream, but QMP is ASCII/JSON
//! by construction and a decode failure here means a broken peer — fail
//! closed is the safe disposition for a control channel).

use std::io::{self, Read, Write};
use std::time::Duration;

use vb_qmpclient::transport::{Transport, TransportError};

use crate::endpoint::QmpEndpoint;

/// Maximum pending write bytes before [`Transport::write`] fails (RS-05
/// bound). A peer that stops reading cannot grow this buffer without limit.
pub const WRITE_BUFFER_CAP: usize = 64 * 1024;

/// Default per-attempt connect budget for the synchronous
/// [`Transport::connect`] facade (the async run loop passes its own
/// per-attempt deadline to [`QmpTransport::connect_async`] instead).
pub const DEFAULT_ATTEMPT_TIMEOUT: Duration = Duration::from_millis(2_000);

/// Read drain granularity per [`Transport::read`] call.
const READ_CHUNK: usize = 4096;

/// Hard cap on bytes drained per [`Transport::read`] call (R2-H07): an
/// unbounded drain would buffer an arbitrarily large peer burst before
/// `decode`/`feed` ever saw a line — an OOM months before the session's
/// 1 MiB line cap (`MAX_LINE_LEN` in `vb-qmp`) could respond.
pub const READ_CAP: usize = 64 * 1024;

/// The connected socket, after `into_std()` conversion: plain non-blocking
/// std streams. Both variants expose the same non-blocking `read`/`write`
/// surface, so the transport body never branches on the variant.
pub enum QmpStream {
    /// Non-blocking Unix domain socket (POSIX control sockets).
    #[cfg(unix)]
    Unix(std::os::unix::net::UnixStream),
    /// Non-blocking TCP socket (loopback QEMU chardev / win32 TCP chardev).
    Tcp(std::net::TcpStream),
}

impl Read for QmpStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            #[cfg(unix)]
            QmpStream::Unix(s) => s.read(buf),
            QmpStream::Tcp(s) => s.read(buf),
        }
    }
}

impl Write for QmpStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            #[cfg(unix)]
            QmpStream::Unix(s) => s.write(buf),
            QmpStream::Tcp(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(()) // non-blocking std sockets are unbuffered
    }
}

/// A [`Transport`] over a real QMP control socket (Unix domain or TCP).
///
/// Lifecycle: [`connect_async`](Self::connect_async) (async, deadline-bounded)
/// or [`Transport::connect`] (sync facade; see the module docs) brings the
/// stream up; the run loop then drives [`Transport::read`]/[`Transport::write`]
/// from its pump tick; every teardown calls [`Transport::close`] (TS
/// `sock?.destroy()`, `qmp.ts:76` — dropping the stream, clearing buffers).
pub struct QmpTransport {
    endpoint: QmpEndpoint,
    /// The live stream. `None` before the first successful connect and after
    /// [`Transport::close`].
    stream: Option<QmpStream>,
    /// Incomplete multi-byte UTF-8 tail held between reads (a code point
    /// split across two socket reads is buffered here until its remainder
    /// arrives).
    tail: Vec<u8>,
    /// Pending write bytes not yet accepted by the socket (partial writes /
    /// `WouldBlock`), FIFO. Bounded by [`WRITE_BUFFER_CAP`].
    out: Vec<u8>,
    /// Clean EOF observed on the socket (peer closed the read side, M-11).
    /// The read call that first sees EOF still delivers the bytes drained so
    /// far; every later read reports the closed connection. Reset by a
    /// successful connect and by [`Transport::close`].
    eof: bool,
    /// Per-attempt connect budget for the sync facade.
    attempt_timeout: Duration,
}

impl QmpTransport {
    /// A transport for `endpoint`, not yet connected. The sync
    /// [`Transport::connect`] facade bounds each attempt with
    /// [`DEFAULT_ATTEMPT_TIMEOUT`]; the async run loop supplies its own
    /// deadline via [`connect_async`](Self::connect_async).
    pub fn new(endpoint: QmpEndpoint) -> Self {
        Self {
            endpoint,
            stream: None,
            tail: Vec::new(),
            out: Vec::new(),
            eof: false,
            attempt_timeout: DEFAULT_ATTEMPT_TIMEOUT,
        }
    }

    /// Set the per-attempt connect budget used by the sync
    /// [`Transport::connect`] facade.
    pub fn with_attempt_timeout(mut self, timeout: Duration) -> Self {
        self.attempt_timeout = timeout;
        self
    }

    /// Whether a stream is currently connected.
    pub fn is_connected(&self) -> bool {
        self.stream.is_some()
    }

    /// Connect with an explicit deadline (RS-04). `deadline` bounds this one
    /// attempt: on expiry the attempt fails with a `QMP connect timed out
    /// after <n>ms` transport error (the run loop records it as `lastErr`,
    /// mirroring TS `connectRetry`'s caught attempt failure, `qmp.ts:45-47`).
    /// Connecting when already connected is `Ok(())` (idempotent — the run
    /// loop's phase 2 hands an already-up transport to `QmpClient`, whose
    /// first pump attempt must succeed without a new socket).
    pub async fn connect_async(&mut self, deadline: Duration) -> Result<(), TransportError> {
        if self.stream.is_some() {
            return Ok(());
        }
        let stream = match &self.endpoint {
            #[cfg(unix)]
            QmpEndpoint::Unix(path) => {
                match tokio::time::timeout(deadline, tokio::net::UnixStream::connect(path)).await {
                    Ok(Ok(s)) => {
                        let std = s.into_std().map_err(map_io)?;
                        std.set_nonblocking(true).map_err(map_io)?;
                        QmpStream::Unix(std)
                    }
                    Ok(Err(e)) => return Err(TransportError::new(e.to_string())),
                    Err(_elapsed) => return Err(connect_timeout(deadline)),
                }
            }
            QmpEndpoint::Tcp { host, port } => {
                match tokio::time::timeout(
                    deadline,
                    tokio::net::TcpStream::connect((host.as_str(), *port)),
                )
                .await
                {
                    Ok(Ok(s)) => {
                        let std = s.into_std().map_err(map_io)?;
                        std.set_nonblocking(true).map_err(map_io)?;
                        QmpStream::Tcp(std)
                    }
                    Ok(Err(e)) => return Err(TransportError::new(e.to_string())),
                    Err(_elapsed) => return Err(connect_timeout(deadline)),
                }
            }
        };
        self.stream = Some(stream);
        self.eof = false;
        Ok(())
    }

    /// Push pending write bytes into the socket until it would block.
    /// Partial writes keep the remainder in `out` for the next call;
    /// `WouldBlock` is the success path (RS-05: the buffer stays bounded).
    fn flush(&mut self) -> Result<(), TransportError> {
        // Nothing pending: done. (Checking before the loop matters — a std
        // `write` of an empty slice returns `Ok(0)`, which the loop below
        // reads as a closed connection.)
        if self.out.is_empty() {
            return Ok(());
        }
        loop {
            let stream = match self.stream.as_mut() {
                Some(s) => s,
                None => {
                    return Err(TransportError::new("QMP transport closed"));
                }
            };
            match stream.write(&self.out) {
                Ok(0) => return Err(TransportError::new("QMP connection closed")),
                Ok(n) => {
                    self.out.drain(..n);
                    if self.out.is_empty() {
                        return Ok(());
                    }
                }
                Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(e) => return Err(TransportError::new(e.to_string())),
            }
        }
    }

    /// Combine the held tail with freshly read bytes and decode one UTF-8
    /// chunk. An incomplete multi-byte tail is held for the next read; truly
    /// invalid UTF-8 fails closed (see module docs).
    fn decode(&mut self, received: &[u8]) -> Result<Option<String>, TransportError> {
        let mut data = std::mem::take(&mut self.tail);
        data.extend_from_slice(received);
        match std::str::from_utf8(&data) {
            Ok(s) => {
                let out = s.to_string();
                self.tail.clear();
                Ok(Some(out))
            }
            Err(e) => {
                let valid = e.valid_up_to();
                self.tail = data[valid..].to_vec();
                if e.error_len().is_none() {
                    // Incomplete tail: hold it, deliver the decodable head.
                    if valid == 0 {
                        return Ok(None);
                    }
                    // `valid_up_to` is by definition a valid UTF-8 boundary,
                    // so the re-check cannot fail; fail closed if it ever did.
                    return match std::str::from_utf8(&data[..valid]) {
                        Ok(head) => Ok(Some(head.to_string())),
                        Err(_) => {
                            self.tail.clear();
                            Err(TransportError::new(
                                "QMP stream contained invalid UTF-8",
                            ))
                        }
                    };
                }
                self.tail.clear();
                Err(TransportError::new("QMP stream contained invalid UTF-8"))
            }
        }
    }
}

impl Transport for QmpTransport {
    fn connect(&mut self) -> Result<(), TransportError> {
        if self.stream.is_some() {
            return Ok(());
        }
        if tokio::runtime::Handle::try_current().is_ok() {
            // Fail closed: a blocking connect (or a temp-runtime block_on) on
            // a reactor thread stalls the whole runtime. The async run loop
            // pre-connects via `connect_async`; any other in-runtime caller
            // must do the same.
            return Err(TransportError::new(
                "QmpTransport::connect() called inside a tokio runtime: use connect_async() instead",
            ));
        }
        // Sync context: a temporary current-thread runtime bounds the attempt
        // (RS-04). The stream is converted to std inside `connect_async`, so
        // the returned transport needs no live runtime afterwards.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()
            .map_err(|e| TransportError::new(e.to_string()))?;
        rt.block_on(self.connect_async(self.attempt_timeout))
    }

    fn read(&mut self) -> Result<Option<String>, TransportError> {
        // Deliver any buffered write bytes before consuming socket data (the
        // session promotes queued commands through `write`; keeping the
        // output path ahead of the input path preserves request ordering).
        self.flush()?;
        if self.eof {
            // EOF was already delivered together with the bytes drained in
            // the call that observed it (M-11); the connection is closed.
            return Err(TransportError::new("QMP connection closed"));
        }
        let mut buf = [0u8; READ_CHUNK];
        let mut received = Vec::new();
        loop {
            let stream = match self.stream.as_mut() {
                Some(s) => s,
                None => return Err(TransportError::new("QMP transport closed")),
            };
            match stream.read(&mut buf) {
                Ok(0) => {
                    // Clean EOF (M-11): stop draining, but deliver whatever
                    // was already read in this call first — a peer that
                    // writes its final message and closes must not have that
                    // message dropped on the floor. The next read reports
                    // the closed connection.
                    self.eof = true;
                    break;
                }
                Ok(n) => {
                    received.extend_from_slice(&buf[..n]);
                    if received.len() >= READ_CAP {
                        // R2-H07: the per-call drain cap. Without it a peer
                        // bursting N bytes makes this loop buffer all N
                        // before `decode`/`feed` ever sees a line — an OOM
                        // months before the session's 1 MiB line cap
                        // ([`crate::MAX_LINE_LEN`] in vb-qmp) can respond.
                        break;
                    }
                    if n < buf.len() {
                        break;
                    }
                }
                Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(TransportError::new(e.to_string())),
            }
        }
        if received.is_empty() {
            if self.eof {
                return Err(TransportError::new("QMP connection closed"));
            }
            return Ok(None);
        }
        self.decode(&received)
    }

    fn write(&mut self, line: &str) -> Result<(), TransportError> {
        self.flush()?;
        if self.out.len() + line.len() > WRITE_BUFFER_CAP {
            return Err(TransportError::new(format!(
                "QMP write buffer exceeded {} bytes",
                WRITE_BUFFER_CAP
            )));
        }
        self.out.extend_from_slice(line.as_bytes());
        self.flush()
    }

    fn close(&mut self) {
        // TS `sock?.destroy()` (`qmp.ts:76`): drop the stream (fd closed),
        // discard any buffered input/output. Idempotent.
        self.stream = None;
        self.tail.clear();
        self.out.clear();
        self.eof = false;
    }
}

/// Map a std `io::Error` (from `into_std`/`set_nonblocking`) into the
/// transport error surface.
fn map_io(e: io::Error) -> TransportError {
    TransportError::new(e.to_string())
}

/// The per-attempt deadline-expiry error (RS-04): the run loop records it as
/// `lastErr`, mirroring TS `connectRetry`'s caught attempt failure.
fn connect_timeout(deadline: Duration) -> TransportError {
    TransportError::new(format!(
        "QMP connect timed out after {}ms",
        deadline.as_millis()
    ))
}