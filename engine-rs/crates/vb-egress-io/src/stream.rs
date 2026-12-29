//! The `DuplexStream` implementation over a real tokio `TcpStream`.
//!
//! The vb-proxy machine treats every stream call as synchronous bookkeeping
//! (`stream.rs` doc comment), so writes are queued onto an *unbounded*
//! channel and a per-stream *write pump* task performs the actual socket
//! writes — the same fire-and-forget shape the TS oracle gets from
//! `socket.write` + `pipe`. `end` maps to `socket.end()` (half-close: FIN
//! after queued bytes), `destroy` to `socket.destroy()` (immediate teardown).
//!
//! Backpressure (M-04 / C-02): the machine cannot await, so the queue is the
//! throttle point. A full queue no longer tears the connection down — the
//! duplex queues every command in strict FIFO channel order (no detached
//! parking tasks, which let a later `try_send` overtake a parked chunk) and
//! the session relay stalls the SOURCE side of that direction (stops reading
//! the client when the upstream pump has `STREAM_QUEUE` commands pending,
//! stops consuming upstream bytes when the client pump does), so memory
//! growth is bounded by one round trip instead of a full transfer. The
//! pending count is an `Arc<AtomicUsize>` shared between the sender handle
//! and the pump — incremented on every queued command, decremented when the
//! pump processes it (the queue is unbounded, so `capacity()` can never
//! measure occupancy again). Each pump carries a `drained` notify that fires
//! after every command and on exit; the relay's stall arms wake on it
//! (the TS oracle relies on socket-level backpressure instead; see the
//! crate report).

use std::sync::atomic::{AtomicUsize, Ordering};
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
/// `pending` is the shared C-02 command counter: each processed command is
/// accounted with `fetch_sub`, and commands dropped on early exit (the
/// receiver is abandoned with bytes still queued) are accounted the same way
/// so the session relay's live depth check never sees a phantom tail. `drained`
/// is notified after EVERY command and on exit (M-04): the session relay's
/// stall arms wait on it to release a source-side throttle (a queue that was
/// saturated is draining — each command consumed is one slot freed; the final
/// exit-notify covers the pump being gone).
pub(crate) fn spawn_write_pump(
    mut w: OwnedWriteHalf,
    mut rx: mpsc::UnboundedReceiver<StreamCmd>,
    pending: Arc<AtomicUsize>,
    drained: Arc<Notify>,
) {
    tokio::task::spawn_local(async move {
        while let Some(cmd) = rx.recv().await {
            pending.fetch_sub(1, Ordering::SeqCst);
            match cmd {
                StreamCmd::Data(b) => {
                    if w.write_all(&b).await.is_err() {
                        account_dropped(&mut rx, &pending);
                        drained.notify_one();
                        return;
                    }
                }
                StreamCmd::End | StreamCmd::Destroy => {
                    let _ = w.shutdown().await;
                    account_dropped(&mut rx, &pending);
                    drained.notify_one();
                    return;
                }
                StreamCmd::FlushTake(tx) => {
                    let _ = w.flush().await;
                    let _ = tx.send(w);
                    account_dropped(&mut rx, &pending);
                    drained.notify_one();
                    return;
                }
            }
            drained.notify_one();
        }
        drained.notify_one();
    });
}

/// On pump exit, commands that were queued (and already counted in `pending`)
/// but never processed are dropped with the receiver. Account for each one so
/// the relay's live depth check sees the true tail. The count is decremented
/// per message — never stored to zero — because a concurrent sender may still
/// be incrementing while we drain, and its failed send will fetch_sub on its
/// own.
fn account_dropped(rx: &mut mpsc::UnboundedReceiver<StreamCmd>, pending: &Arc<AtomicUsize>) {
    while rx.try_recv().is_ok() {
        pending.fetch_sub(1, Ordering::SeqCst);
    }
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
    tx: Option<mpsc::UnboundedSender<StreamCmd>>,
    /// Shared with the pump: live queued-command depth (C-02).
    pending: Arc<AtomicUsize>,
}

impl TokioDuplex {
    pub(crate) fn new(tx: mpsc::UnboundedSender<StreamCmd>, pending: Arc<AtomicUsize>) -> Self {
        TokioDuplex { tx: Some(tx), pending }
    }
}

impl DuplexStream for TokioDuplex {
    fn write(&mut self, bytes: &[u8]) {
        let Some(tx) = &self.tx else { return };
        // C-02: strict FIFO. The old path parked a full-queue write in a
        // detached `spawn_local(send.await)` task, and a later call's
        // `try_send` could overtake the parked chunk — reordering a
        // >queue-depth burst. The unbounded sender keeps EVERY command in
        // channel order and never parks; the pending counter (not the
        // channel's unbounded capacity) is what the session relay stalls on.
        self.pending.fetch_add(1, Ordering::SeqCst);
        if tx.send(StreamCmd::Data(bytes.to_vec())).is_err() {
            // Pump gone: the byte dies with the connection — socket-level
            // lossy teardown, not an artificial Destroy. Account for the
            // failed send.
            self.pending.fetch_sub(1, Ordering::SeqCst);
        }
    }

    fn end(&mut self) {
        if let Some(tx) = self.tx.take() {
            self.pending.fetch_add(1, Ordering::SeqCst);
            if tx.send(StreamCmd::End).is_err() {
                self.pending.fetch_sub(1, Ordering::SeqCst);
            }
        }
    }

    fn destroy(&mut self) {
        if let Some(tx) = self.tx.take() {
            self.pending.fetch_add(1, Ordering::SeqCst);
            if tx.send(StreamCmd::Destroy).is_err() {
                self.pending.fetch_sub(1, Ordering::SeqCst);
            }
        }
    }
}
