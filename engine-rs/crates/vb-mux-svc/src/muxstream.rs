//! The per-stream duplex handle handed to route handlers.
//!
//! A `MuxStream` is an `AsyncRead + AsyncWrite` view of one mux stream. It
//! never touches the channel directly: inbound bytes arrive through a
//! bounded mpsc queue and outbound bytes go through a bounded shared queue
//! (`OutQueue`), both drained by the pump task that owns the `MuxChannel`.
//! A stalled or dead handler can only ever hold its own credit window —
//! never block the tunnel or another stream (RS-05, per-stream isolation).

use std::collections::VecDeque;
use std::fmt;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::{mpsc, Notify};

/// One inbound delivery from the pump to a stream consumer.
#[derive(Debug)]
pub(crate) enum Inbound {
    /// Payload bytes.
    Data(Vec<u8>),
    /// Peer half-closed (FIN) and everything was delivered: reads end at EOF.
    Eof,
    /// The stream was reset (peer RESET, handler teardown, channel death):
    /// reads fail with `ConnectionReset`.
    Reset,
}

/// Max bytes accepted into one outbound write (mirrors the mux DATA frame
/// practice size; the pump chunks further by send credit).
const MAX_WRITE_CHUNK: usize = 64 * 1024;
/// Bound on outbound bytes waiting for the pump (RS-05): beyond this,
/// `poll_write` parks until the pump drains.
const MAX_QUEUED: usize = 4 * MAX_WRITE_CHUNK;

/// Bounded outbound queue shared by one handler and the pump. tokio's mpsc
/// `Sender` has no poll-based readiness, so the queue stores the parked
/// writer's waker and the pump wakes it after each drain.
pub(crate) struct OutQueue {
    inner: Mutex<OutInner>,
    pump_wake: Arc<Notify>,
}

struct OutInner {
    queue: VecDeque<Vec<u8>>,
    bytes: usize,
    /// `poll_shutdown` was called: the pump sends FIN once drained.
    fin: bool,
    /// The handler dropped its `MuxStream` without finishing: the pump
    /// resets the stream.
    closed: bool,
    writer: Option<Waker>,
}

impl OutQueue {
    pub(crate) fn new(pump_wake: Arc<Notify>) -> Arc<OutQueue> {
        Arc::new(OutQueue {
            inner: Mutex::new(OutInner {
                queue: VecDeque::new(),
                bytes: 0,
                fin: false,
                closed: false,
                writer: None,
            }),
            pump_wake,
        })
    }

    fn poll_write(&self, cx: &mut Context<'_>, chunk: &[u8]) -> Poll<io::Result<usize>> {
        let mut inner = self.inner.lock().expect("out queue lock");
        if inner.closed || inner.fin {
            return Poll::Ready(Err(io::Error::from(io::ErrorKind::BrokenPipe)));
        }
        if inner.bytes >= MAX_QUEUED {
            inner.writer = Some(cx.waker().clone());
            return Poll::Pending;
        }
        let n = chunk.len().min(MAX_WRITE_CHUNK);
        inner.bytes += n;
        inner.queue.push_back(chunk[..n].to_vec());
        drop(inner);
        self.pump_wake.notify_waiters();
        Poll::Ready(Ok(n))
    }

    /// Pop one queued chunk for the pump; wakes a parked writer if any.
    pub(crate) fn try_pop(&self) -> Option<Vec<u8>> {
        let mut inner = self.inner.lock().expect("out queue lock");
        let chunk = inner.queue.pop_front()?;
        inner.bytes -= chunk.len();
        if let Some(waker) = inner.writer.take() {
            waker.wake();
        }
        Some(chunk)
    }

    pub(crate) fn request_fin(&self) {
        let mut inner = self.inner.lock().expect("out queue lock");
        inner.fin = true;
        drop(inner);
        self.pump_wake.notify_waiters();
    }

    /// Handler gone (dropped or stream released): writes fail with
    /// `BrokenPipe` and a parked writer is woken to observe it.
    pub(crate) fn mark_closed(&self) {
        let mut inner = self.inner.lock().expect("out queue lock");
        inner.closed = true;
        if let Some(waker) = inner.writer.take() {
            waker.wake();
        }
        drop(inner);
        self.pump_wake.notify_waiters();
    }

    pub(crate) fn is_fin(&self) -> bool {
        self.inner.lock().expect("out queue lock").fin
    }

    /// Whether every queued chunk has been popped (FIN may only follow a
    /// fully drained queue, not just an empty `pending` window).
    pub(crate) fn is_empty(&self) -> bool {
        self.inner.lock().expect("out queue lock").queue.is_empty()
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.inner.lock().expect("out queue lock").closed
    }
}

/// A live mux stream, host side, as a duplex byte stream.
///
/// Dropping it without [`tokio::io::AsyncWriteExt::shutdown`] aborts the
/// stream (RESET); calling `shutdown()` first half-closes it gracefully
/// (FIN), matching the mux protocol's FIN/RESET semantics.
pub struct MuxStream {
    id: u32,
    rx: mpsc::Receiver<Inbound>,
    out: Arc<OutQueue>,
    /// Bytes of the last `Inbound::Data` not yet consumed by `poll_read`.
    leftover: Vec<u8>,
    /// Wakes the pump after queue changes (both directions).
    wake: Arc<Notify>,
}

impl MuxStream {
    pub(crate) fn new(
        id: u32,
        rx: mpsc::Receiver<Inbound>,
        out: Arc<OutQueue>,
        wake: Arc<Notify>,
    ) -> MuxStream {
        MuxStream {
            id,
            rx,
            out,
            leftover: Vec::new(),
            wake,
        }
    }

    /// The mux stream id.
    #[must_use]
    pub const fn id(&self) -> u32 {
        self.id
    }
}

impl Drop for MuxStream {
    fn drop(&mut self) {
        // Tells the pump this stream's handler is gone (FIN if shutdown was
        // called first, RESET otherwise).
        self.out.mark_closed();
    }
}

impl fmt::Debug for MuxStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MuxStream")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl AsyncRead for MuxStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let s = self.get_mut();
        if s.leftover.is_empty() {
            match s.rx.poll_recv(cx) {
                Poll::Ready(Some(Inbound::Data(data))) => s.leftover = data,
                // EOF: peer FIN fully drained, or the stream was released.
                Poll::Ready(Some(Inbound::Eof)) | Poll::Ready(None) => {
                    return Poll::Ready(Ok(()));
                }
                Poll::Ready(Some(Inbound::Reset)) => {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::ConnectionReset,
                        "mux stream reset",
                    )));
                }
                Poll::Pending => return Poll::Pending,
            }
        }
        let n = s.leftover.len().min(buf.remaining());
        buf.initialize_unfilled_to(n).copy_from_slice(&s.leftover[..n]);
        s.leftover.drain(..n);
        buf.advance(n);
        // Consumer drained: let the pump refill from the channel buffer
        // (this is what releases mux credit back to the guest).
        s.wake.notify_waiters();
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for MuxStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        chunk: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.get_mut().out.poll_write(cx, chunk)
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        // Queued bytes are handed to the pump synchronously; the pump owns
        // the socket flush.
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.get_mut().out.request_fin();
        Poll::Ready(Ok(()))
    }
}
