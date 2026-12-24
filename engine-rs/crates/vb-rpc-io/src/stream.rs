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
//! the `MuxChannel`): writes go over a bounded queue and return the byte
//! count accepted into DATA frames (credit-bounded, like
//! `vb_mux_io::Transport::stream_write` — the remainder stays with the
//! caller); inbound bytes are pushed proactively into a bounded queue, so
//! a slow bridge backpressures the pump and, through it, the socket (RS-05).

use std::time::Duration;

use tokio::sync::{mpsc, oneshot};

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
        cmd_timeout: Duration,
    ) -> Self {
        Self { id, target, cmd_tx, data_rx, cmd_timeout }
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
        self.data_rx.recv().await
    }

    /// Write bytes on the stream. Returns the count accepted into DATA
    /// frames (send-credit bounded); re-send the remainder.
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
}

impl StreamReceiver {
    /// The mux stream id.
    pub const fn id(&self) -> u32 {
        self.id
    }

    /// Next inbound chunk; `None` when the stream ended.
    pub async fn read(&mut self) -> Option<Vec<u8>> {
        self.data_rx.recv().await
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

    /// Write bytes on the stream (credit-bounded; re-send the remainder).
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

    /// Write every byte (bounded retry on credit backpressure).
    pub async fn write_all(&self, data: &[u8]) -> Result<(), StreamError> {
        let mut offset = 0;
        while offset < data.len() {
            let n = self.write(&data[offset..]).await?;
            if n == 0 {
                return Err(StreamError::Closed);
            }
            offset += n;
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
