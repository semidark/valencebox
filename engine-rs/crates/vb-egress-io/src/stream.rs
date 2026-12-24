//! The `DuplexStream` implementation over a real tokio `TcpStream`.
//!
//! The vb-proxy machine treats every stream call as synchronous bookkeeping
//! (`stream.rs` doc comment), so writes are queued onto a bounded channel and
//! a per-stream *write pump* task performs the actual socket writes — the
//! same fire-and-forget shape the TS oracle gets from `socket.write` +
//! `pipe`. `end` maps to `socket.end()` (half-close: FIN after queued bytes),
//! `destroy` to `socket.destroy()` (immediate teardown).
//!
//! Backpressure: the machine cannot await, so a full queue is fail-closed —
//! the duplex drops its sender and a detached task guarantees the terminal
//! command lands, tearing the connection down instead of silently dropping
//! bytes (the TS oracle relies on socket-level backpressure instead; see the
//! crate report).

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::OwnedWriteHalf;
use tokio::sync::{mpsc, oneshot};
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
pub(crate) fn spawn_write_pump(mut w: OwnedWriteHalf, mut rx: mpsc::Receiver<StreamCmd>) {
    tokio::task::spawn_local(async move {
        while let Some(cmd) = rx.recv().await {
            match cmd {
                StreamCmd::Data(b) => {
                    if w.write_all(&b).await.is_err() {
                        return;
                    }
                }
                StreamCmd::End | StreamCmd::Destroy => {
                    let _ = w.shutdown().await;
                    return;
                }
                StreamCmd::FlushTake(tx) => {
                    let _ = w.flush().await;
                    let _ = tx.send(w);
                    return;
                }
            }
        }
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
            // Queue full or pump gone: fail closed. Detach a task that awaits
            // the terminal Destroy so no queued byte is silently dropped
            // before teardown.
            let tx = self.tx.take().expect("checked above");
            tokio::task::spawn_local(async move {
                let _ = tx.send(StreamCmd::Destroy).await;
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
