//! Duplex bridge handle for delegated mux streams (`attach`, `fwd:<port>`).
//!
//! When an accepted connection opens a non-`rpc` target and the session
//! gate passes (`vb_rpc::RpcServer::gate_target` semantics, mirrored in
//! `connection::decide`), the channel accepts the stream and the caller's
//! stream handler receives a [`StreamHandle`] — the duplex endpoint used to
//! bridge bytes (e.g. `attach` → serial console, `fwd:<port>` → a guest
//! tunnel stream opened through `vb-mux-io`, mirroring `worker-main.ts`
//! `onStream`).
//!
//! The handle is a command client to the connection pump (the sole owner of
//! the `MuxChannel`): writes go over a bounded queue; the pump admits each
//! write into a per-bridge outbound queue and emits DATA frames as mux send
//! credit allows, completing the command only when every byte is admitted
//! (H-13 — temporary credit exhaustion never kills a stream). Inbound bytes
//! are pushed proactively into a bounded queue with `try_send`, so a slow
//! bridge backpressures just its own stream through mux credit (RS-05) and
//! never parks the pump (H-14, AB-BA deadlock).
//!
//! Stalled-queue wakeups (R2-H06): when the pump finds the bridge's data
//! queue full it parks the stream's remaining inbound bytes in the mux
//! receive buffer and stops draining. The handle shares an
//! [`Arc<Notify>`](tokio::sync::Notify) with the connection pump and calls
//! `notify_one()` after every successful `recv()`, so the pump resumes the
//! drain the moment a queue slot frees — instead of waiting for the next
//! 5 s liveness tick.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, oneshot, Notify};

use crate::error::StreamError;

/// Pump-bound command for one bridged stream.
pub(crate) enum BridgeCmd {
    Write {
        id: u32,
        data: Vec<u8>,
        reply: oneshot::Sender<usize>,
    },
    Fin {
        id: u32,
    },
    Reset {
        id: u32,
    },
}

/// The caller-side endpoint of a delegated mux stream.
pub struct StreamHandle {
    id: u32,
    target: String,
    cmd_tx: mpsc::Sender<BridgeCmd>,
    data_rx: mpsc::Receiver<Vec<u8>>,
    /// Shared with the connection pump (R2-H06): `notify_one()` after every
    /// successful `recv()` so a full data queue resumes draining at once.
    wake: Arc<Notify>,
    cmd_timeout: Duration,
}

impl std::fmt::Debug for StreamHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamHandle")
            .field("id", &self.id)
            .field("target", &self.target)
            .finish_non_exhaustive()
    }
}

impl StreamHandle {
    pub(crate) const fn new(
        id: u32,
        target: String,
        cmd_tx: mpsc::Sender<BridgeCmd>,
        data_rx: mpsc::Receiver<Vec<u8>>,
        wake: Arc<Notify>,
        cmd_timeout: Duration,
    ) -> Self {
        Self { id, target, cmd_tx, data_rx, wake, cmd_timeout }
    }

    /// The mux stream id.
    pub const fn id(&self) -> u32 {
        self.id
    }

    /// The OPEN target (`attach`, `fwd:<port>`, …).
    pub fn target(&self) -> &str {
        &self.target
    }

    /// Next inbound chunk; `None` when the stream ended (both FINs, a
    /// RESET, or the connection finished).
    pub async fn read(&mut self) -> Option<Vec<u8>> {
        let data = self.data_rx.recv().await;
        if data.is_some() {
            // R2-H06: a queue slot just freed — wake the pump so the
            // parked bytes in the mux receive buffer resume flowing (no
            // wait for the liveness tick).
            self.wake.notify_one();
        }
        data
    }

    /// Write bytes on the stream. Returns the count accepted; blocks until
    /// the whole write is admitted by the pump's per-bridge outbound queue
    /// (H-13), so a successful call returns `data.len()` (a short count
    /// means the stream finished). Bounded by `cmd_timeout`.
    pub async fn write(&self, data: &[u8]) -> Result<usize, StreamError> {
        if data.is_empty() {
            return Ok(0);
        }
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(BridgeCmd::Write { id: self.id, data: data.to_vec(), reply })
            .await
            .map_err(|_| StreamError::Closed)?;
        tokio::time::timeout(self.cmd_timeout, rx)
            .await
            .map_err(|_| StreamError::Timeout)?
            .map_err(|_| StreamError::Closed)
    }

    /// Half-close our write side (FIN): the peer sees end-of-data.
    pub async fn half_close(&self) -> Result<(), StreamError> {
        self.cmd_tx.send(BridgeCmd::Fin { id: self.id }).await.map_err(|_| StreamError::Closed)
    }

    /// Abort the stream (RESET, subject to the channel's no-echo rules) and
    /// drop interest; subsequent reads report end-of-stream.
    pub async fn close(&self) -> Result<(), StreamError> {
        self.cmd_tx.send(BridgeCmd::Reset { id: self.id }).await.map_err(|_| StreamError::Closed)
    }

    /// Split into independent read and write halves so a bridge can pump
    /// both directions inside one `select!` (the halves borrow disjointly).
    #[must_use]
    pub fn split(self) -> (StreamReceiver, StreamSender) {
        (
            StreamReceiver {
                id: self.id,
                cmd_tx: self.cmd_tx.clone(),
                data_rx: self.data_rx,
                wake: self.wake.clone(),
            },
            StreamSender {
                id: self.id,
                cmd_tx: self.cmd_tx,
                cmd_timeout: self.cmd_timeout,
            },
        )
    }
}

/// Read half of a split [`StreamHandle`].
pub struct StreamReceiver {
    id: u32,
    cmd_tx: mpsc::Sender<BridgeCmd>,
    data_rx: mpsc::Receiver<Vec<u8>>,
    /// Shared with the connection pump (R2-H06), see [`StreamHandle`].
    wake: Arc<Notify>,
}

impl StreamReceiver {
    /// The mux stream id.
    pub const fn id(&self) -> u32 {
        self.id
    }

    /// Next inbound chunk; `None` when the stream ended.
    pub async fn read(&mut self) -> Option<Vec<u8>> {
        let data = self.data_rx.recv().await;
        if data.is_some() {
            // R2-H06: a queue slot just freed — wake the pump (see
            // [`StreamHandle::read`]).
            self.wake.notify_one();
        }
        data
    }

    /// Abort the stream (RESET) and drop interest.
    pub async fn close(&self) -> Result<(), StreamError> {
        self.cmd_tx
            .send(BridgeCmd::Reset { id: self.id })
            .await
            .map_err(|_| StreamError::Closed)
    }
}

/// Write half of a split [`StreamHandle`].
pub struct StreamSender {
    id: u32,
    cmd_tx: mpsc::Sender<BridgeCmd>,
    cmd_timeout: Duration,
}

impl StreamSender {
    /// The mux stream id.
    pub const fn id(&self) -> u32 {
        self.id
    }

    /// Write bytes on the stream. Returns the count accepted; with the
    /// pump's per-bridge outbound queue (H-13) this blocks until **all**
    /// bytes are admitted — either emitted as DATA frames immediately or
    /// queued behind the stream's mux send credit and emitted as CREDIT
    /// grants arrive — so a successful call returns `data.len()`. The
    /// await is bounded by `cmd_timeout`: a stalled peer surfaces as
    /// `Timeout`; a stream that died before admission surfaces as `Closed`
    /// (the pump drops the parked command, which resolves the oneshot).
    pub async fn write(&self, data: &[u8]) -> Result<usize, StreamError> {
        if data.is_empty() {
            return Ok(0);
        }
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(BridgeCmd::Write {
                id: self.id,
                data: data.to_vec(),
                reply,
            })
            .await
            .map_err(|_| StreamError::Closed)?;
        tokio::time::timeout(self.cmd_timeout, rx)
            .await
            .map_err(|_| StreamError::Timeout)?
            .map_err(|_| StreamError::Closed)
    }

    /// Write every byte. The pump admits the whole write into its
    /// per-bridge outbound queue and the mux emits it as send credit
    /// allows (H-13): temporary credit exhaustion is NOT an error — a
    /// sustained transfer larger than the 256 KiB mux window completes
    /// instead of killing the stream. A short count (Ok(n) with
    /// `n != data.len()`) means the stream finished before admission.
    pub async fn write_all(&self, data: &[u8]) -> Result<(), StreamError> {
        let n = self.write(data).await?;
        if n != data.len() {
            return Err(StreamError::Closed);
        }
        Ok(())
    }

    /// Half-close our write side (FIN).
    pub async fn half_close(&self) -> Result<(), StreamError> {
        self.cmd_tx
            .send(BridgeCmd::Fin { id: self.id })
            .await
            .map_err(|_| StreamError::Closed)
    }
}
