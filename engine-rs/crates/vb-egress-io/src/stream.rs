//! The `DuplexStream` implementation over a real tokio `TcpStream`.
//!
//! The vb-proxy machine treats every stream call as synchronous bookkeeping
//! (`stream.rs` doc comment), so writes are queued onto a bounded channel and
//! a per-stream *write pump* task performs the actual socket writes — the
//! same fire-and-forget shape the TS oracle gets from `socket.write` +
//! `pipe`. `end` maps to `socket.end()` (half-close: FIN after queued bytes),
//! `destroy` to `socket.destroy()` (immediate teardown).
//!
//! Backpressure (M-04): the machine cannot await, so the queue is the
//! throttle point. A full queue no longer tears the connection down — the
//! duplex parks the bytes in a detached awaited `Data` send (channel order
//! preserved) and the session relay stalls the SOURCE side of that
//! direction (stops reading the client when the upstream pump queue is
//! saturated, stops consuming upstream bytes when the client pump queue is
//! saturated), so memory growth is bounded by one round trip instead of a
//! full transfer. Each pump carries a `drained` notify that fires after
//! every command and on exit; the relay's stall arms wake on it
//! (the TS oracle relies on socket-level backpressure instead; see the
//! crate report).

use std::sync::Arc;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::OwnedWriteHalf;
use tokio::sync::{mpsc, oneshot, Notify};
use vb_proxy::DuplexStream;

/// Queue command for a write pump.
pub(crate) enum StreamCmd {
    Data(Vec<u8>),
    End,
    Destroy,
    /// Flush everything queued so far, then hand the owned write half back
    /// (MITM socket takeover: the TLS driver needs the raw socket to wrap it
    /// with `TlsAcceptor` after the machine's `200 Connection Established`
    /// left the queue).
    FlushTake(oneshot::Sender<OwnedWriteHalf>),
}

/// Events from an upstream read pump: payload or terminal close.
pub(crate) enum UpEvent {
    Bytes(Vec<u8>),
    Closed,
}

/// Spawn the write pump owning the socket's write half. Exits (dropping the
/// half) when the queue closes; `End`/`Destroy` shut the write side down so
/// the peer observes EOF; `FlushTake` drains queued commands (channel order
/// guarantees the machine's 200 is written first), flushes, and ships the
/// half back to the MITM driver, after which the pump is done.
///
/// `drained` is notified after EVERY command and on exit (M-04): the
/// session relay's stall arms wait on it to release a source-side throttle
/// (a queue that was saturated is draining — each command consumed is one
/// permit freed; the final exit-notify covers the pump being gone).
pub(crate) fn spawn_write_pump(
    mut w: OwnedWriteHalf,
    mut rx: mpsc::Receiver<StreamCmd>,
    drained: Arc<Notify>,
) {
    tokio::task::spawn_local(async move {
        while let Some(cmd) = rx.recv().await {
            match cmd {
                StreamCmd::Data(b) => {
                    if w.write_all(&b).await.is_err() {
                        drained.notify_waiters();
                        return;
                    }
                }
                StreamCmd::End | StreamCmd::Destroy => {
                    let _ = w.shutdown().await;
                    drained.notify_waiters();
                    return;
                }
                StreamCmd::FlushTake(tx) => {
                    let _ = w.flush().await;
                    let _ = tx.send(w);
                    drained.notify_waiters();
                    return;
                }
            }
            drained.notify_waiters();
        }
        drained.notify_waiters();
    });
}

/// Spawn the upstream read pump: socket bytes become `UpEvent`s on a bounded
/// channel (a full queue applies real backpressure to the upstream socket).
pub(crate) fn spawn_upstream_read_pump<R>(mut r: R, tx: mpsc::Sender<UpEvent>, chunk: usize)
where
    R: AsyncRead + Unpin + Send + 'static,
{
    tokio::task::spawn_local(async move {
        let mut buf = vec![0u8; chunk];
        loop {
            match r.read(&mut buf).await {
                Ok(0) | Err(_) => {
                    let _ = tx.send(UpEvent::Closed).await;
                    return;
                }
                Ok(n) => {
                    if tx.send(UpEvent::Bytes(buf[..n].to_vec())).await.is_err() {
                        return;
                    }
                }
            }
        }
    });
}

/// The machine-facing handle: queues commands onto the write pump.
pub(crate) struct TokioDuplex {
    tx: Option<mpsc::Sender<StreamCmd>>,
}

impl TokioDuplex {
    pub(crate) fn new(tx: mpsc::Sender<StreamCmd>) -> Self {
        TokioDuplex { tx: Some(tx) }
    }
}

impl DuplexStream for TokioDuplex {
    fn write(&mut self, bytes: &[u8]) {
        let Some(tx) = &self.tx else { return };
        if tx.try_send(StreamCmd::Data(bytes.to_vec())).is_err() {
            // Queue full (or pump gone): M-04 — do NOT fail closed with a
            // Destroy. The old behavior aborted the whole tunnel on
            // momentary backpressure (a 64-frame burst while the peer
            // stalled). Instead park this write in a detached task that
            // awaits queue capacity and sends the SAME Data command; the
            // pump keeps draining (and notifying `drained`), so the session
            // relay's source-side throttle lets the queue empty and the
            // byte is delivered. The sender is kept (never taken): a send
            // error here only means the receiver is gone, in which case the
            // byte is dropped with the connection — matching socket-level
            // lossy teardown, not an artificial Destroy.
            let tx = tx.clone();
            // Copy before the async move (the sender lives longer than the
            // method's borrow of `bytes`).
            let bytes = bytes.to_vec();
            tokio::task::spawn_local(async move {
                let _ = tx.send(StreamCmd::Data(bytes)).await;
            });
        }
    }

    fn end(&mut self) {
        if let Some(tx) = self.tx.take() {
            if tx.try_send(StreamCmd::End).is_err() {
                tokio::task::spawn_local(async move {
                    let _ = tx.send(StreamCmd::End).await;
                });
            }
        }
    }

    fn destroy(&mut self) {
        if let Some(tx) = self.tx.take() {
            if tx.try_send(StreamCmd::Destroy).is_err() {
                tokio::task::spawn_local(async move {
                    let _ = tx.send(StreamCmd::Destroy).await;
                });
            }
        }
    }
}
