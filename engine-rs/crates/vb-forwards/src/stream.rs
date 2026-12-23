//! The injected duplex-stream trait — **trait only, no sockets**.
//!
//! This is the seam a transport adapter implements for the two real endpoints
//! of a forwarded connection: the host-side forward socket (AF_UNIX socket, or
//! named pipe on win32) and the guest-side mux stream (`OPEN "fwd:<port>"`).
//! The pure bridge logic in [`crate::registry`] turns endpoint events into
//! [`crate::BridgeAction`]s; this trait defines the operations those actions
//! map to, with explicit half-close and reset semantics:
//!
//! - EOF/half-close: `read` returning `0` means the peer closed **its** write
//!   side (it will send no more data). `shutdown` closes **our** write side
//!   (sends FIN), so the peer will observe EOF on its next read — exactly the
//!   mux protocol's FIN, which mirrors TCP's FIN and lets both directions wind
//!   down independently.
//! - Reset/abort: `reset` destroys **both** directions immediately (like the
//!   oracle's `sock.destroy()`/`stream.destroy()` pairing); after a reset all
//!   operations on the stream fail and no further events must be fed.
//! - `write` after `shutdown` (FIN already sent) is an error; `write` after
//!   `reset` is `Err(Reset)`.
//!
//! The oracle (`port-forwards.ts`) wires a raw pipe with aggressive destroy;
//! this crate replaces "destroy on close" with explicit FIN propagation so the
//! connection model is deterministic and testable, and the adapter can run
//! real transports behind it.

use std::fmt;

/// Why a stream operation failed.
///
/// Mirrors the oracle's two failure modes: an ordinary I/O error (which the
/// bridge treats as a reset — `stream.on("error", …)` destroys the socket)
/// and a peer-triggered reset (`destroyed`/`close` after teardown).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamError {
    /// Ordinary transport-level I/O failure. The bridge treats it as a reset.
    Io,
    /// The stream was reset (locally via [`DuplexStream::reset`] or by the
    /// peer); the connection is gone and must be torn down.
    Reset,
}

impl fmt::Display for StreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StreamError::Io => f.write_str("io error"),
            StreamError::Reset => f.write_str("stream reset"),
        }
    }
}

impl std::error::Error for StreamError {}

/// A bidirectional byte stream with explicit half-close/reset semantics.
///
/// Implementations must keep the direction flags consistent:
/// - write data before the first `shutdown`; after `shutdown`, `write` fails
///   ([`StreamError::Io`] — FIN sent, no more data allowed);
/// - `read` returns `Ok(0)` exactly once, at the peer's FIN;
/// - once `reset` has been called (either side), `read`/`write`/`shutdown`
///   fail with [`StreamError::Reset`] and further `reset` calls are no-ops.
///
/// The registry ([`crate::ForwardRegistry`]) never calls this trait directly —
/// an adapter translates the returned [`crate::BridgeAction`]s into these
/// calls, which keeps the model deterministic (see module tests).
pub trait DuplexStream {
    /// Write all of `data` toward the peer.
    ///
    /// `Ok(())` on acceptance; `Err(Io)` for a transport failure (peer should
    /// be reset), `Err(Reset)` when this stream is already reset.
    fn write(&mut self, data: &[u8]) -> Result<(), StreamError>;

    /// Read into `buf`. `Ok(0)` = peer half-closed its write side (EOF).
    /// `Err(Io)` for a transport failure; `Err(Reset)` when reset.
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, StreamError>;

    /// Half-close **our** write side: no more data follows, send FIN.
    /// Idempotent — a second `shutdown` is `Ok(())`; after `reset` it is
    /// `Err(Reset)`.
    fn shutdown(&mut self) -> Result<(), StreamError>;

    /// Abort both directions immediately. Idempotent; after `reset` all other
    /// operations return [`StreamError::Reset`].
    fn reset(&mut self);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deterministic in-memory duplex for contract tests. Reads are served
    /// from a script; writes/shutdown/reset are recorded; either endpoint can
    /// be reset, after which every operation reports [`StreamError::Reset`].
    #[derive(Debug)]
    struct ScriptedDuplex {
        /// Scripted reads in order: bytes to return, then `true` to signal
        /// EOF once all preceding data is drained.
        recv: Vec<(Vec<u8>, bool)>,
        written: Vec<Vec<u8>>,
        shutdowns: usize,
        resets: usize,
        reset: bool,
        fin_sent: bool,
    }

    impl ScriptedDuplex {
        fn new(recv: Vec<(Vec<u8>, bool)>) -> ScriptedDuplex {
            ScriptedDuplex {
                recv,
                written: Vec::new(),
                shutdowns: 0,
                resets: 0,
                reset: false,
                fin_sent: false,
            }
        }
    }

    impl DuplexStream for ScriptedDuplex {
        fn write(&mut self, data: &[u8]) -> Result<(), StreamError> {
            if self.reset {
                return Err(StreamError::Reset);
            }
            if self.fin_sent {
                return Err(StreamError::Io);
            }
            self.written.push(data.to_vec());
            Ok(())
        }

        fn read(&mut self, buf: &mut [u8]) -> Result<usize, StreamError> {
            if self.reset {
                return Err(StreamError::Reset);
            }
            loop {
                let Some((data, _eof)) = self.recv.first_mut() else {
                    // Nothing left scripted: the peer stays silent → EOF.
                    return Ok(0);
                };
                if data.is_empty() {
                    let (_, eof) = self.recv.remove(0);
                    return if eof {
                        Ok(0)
                    } else {
                        continue;
                    };
                }
                let n = data.len().min(buf.len());
                buf[..n].copy_from_slice(&data[..n]);
                if n == data.len() {
                    let eof = self.recv.remove(0).1;
                    self.recv.push((Vec::new(), eof));
                } else {
                    data.drain(..n);
                }
                return Ok(n);
            }
        }

        fn shutdown(&mut self) -> Result<(), StreamError> {
            if self.reset {
                return Err(StreamError::Reset);
            }
            self.shutdowns += 1;
            self.fin_sent = true;
            Ok(())
        }

        fn reset(&mut self) {
            self.resets += 1;
            self.reset = true;
        }
    }

    #[test]
    fn read_returns_data_then_eof_once() {
        let mut s = ScriptedDuplex::new(vec![(b"abc".to_vec(), false), (b"d".to_vec(), true)]);
        let mut buf = [0u8; 4];
        assert_eq!(s.read(&mut buf).unwrap(), 3);
        assert_eq!(&buf[..3], b"abc");
        assert_eq!(s.read(&mut buf).unwrap(), 1);
        assert_eq!(buf[0], b'd');
        assert_eq!(s.read(&mut buf).unwrap(), 0);
        assert_eq!(s.read(&mut buf).unwrap(), 0);
    }

    #[test]
    fn write_after_shutdown_fails_and_after_reset_poisons() {
        let mut s = ScriptedDuplex::new(Vec::new());
        s.shutdown().unwrap();
        assert_eq!(s.write(b"late"), Err(StreamError::Io));
        s.reset();
        assert_eq!(s.write(b"x"), Err(StreamError::Reset));
        assert_eq!(s.read(&mut [0u8; 1]), Err(StreamError::Reset));
        assert_eq!(s.shutdown(), Err(StreamError::Reset));
        s.reset(); // idempotent
        assert_eq!(s.resets, 2);
    }

    #[test]
    fn reset_records_and_poisons_the_stream() {
        let mut s = ScriptedDuplex::new(vec![(b"data".to_vec(), false)]);
        s.reset();
        assert_eq!(s.read(&mut [0u8; 4]), Err(StreamError::Reset));
        assert_eq!(s.write(b"x"), Err(StreamError::Reset));
        assert_eq!(s.resets, 1);
    }

    #[test]
    fn shutdown_is_recorder_friendly_and_sets_fin() {
        let mut s = ScriptedDuplex::new(Vec::new());
        s.shutdown().unwrap();
        s.shutdown().unwrap();
        assert_eq!(s.shutdowns, 2);
    }
}
