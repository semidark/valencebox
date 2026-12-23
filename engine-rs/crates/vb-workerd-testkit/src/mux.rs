//! Fake guest mux side: a real `vb-mux` guest-role [`MuxChannel`] behind the
//! chardev socket. HELLO on connect, PING→PONG, incoming OPENs accepted and
//! recorded, stream bytes echoed back (simulating the guest proxy/share/fwd
//! services), and the `shutdown` target triggering the fake poweroff —
//! mirroring the mux section of sandbox/test/fake-qemu.js.
//!
//! `MuxChannel` is `!Send` (its open handler is a plain `dyn FnMut`), so the
//! whole mux surface runs on a dedicated OS thread with a current-thread
//! runtime — the same constraint vb-mux-io works around.

use std::cell::Cell;
use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::unix::OwnedWriteHalf;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::watch;
use vb_mux::{Event, MuxChannel, Role};

use crate::supervisor::{bind_listener, Config, Shared};
use crate::{ExitReason, FakeEvent, FakeExit};

/// Max bytes drained from a stream per pump pass (echo chunk size).
const ECHO_CHUNK: usize = 64 * 1024;

/// Thread entry: bind the mux chardev socket, report the bind result, then
/// serve until exit/shutdown.
pub(crate) fn run_thread(
    path: PathBuf,
    shared: Arc<Shared>,
    cfg: Config,
    shutdown_rx: watch::Receiver<bool>,
    exit_rx: watch::Receiver<Option<FakeExit>>,
    reply_tx: std::sync::mpsc::Sender<io::Result<()>>,
) {
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(err) => {
            let _ = reply_tx.send(Err(err));
            return;
        }
    };
    runtime.block_on(async move {
        let listener = match bind_listener(&path) {
            Ok(listener) => listener,
            Err(err) => {
                let _ = reply_tx.send(Err(err));
                return;
            }
        };
        let _ = reply_tx.send(Ok(()));
        serve(listener, shared, cfg, shutdown_rx, exit_rx).await;
        let _ = std::fs::remove_file(&path);
    });
}

async fn serve(
    listener: UnixListener,
    shared: Arc<Shared>,
    cfg: Config,
    mut shutdown_rx: watch::Receiver<bool>,
    mut exit_rx: watch::Receiver<Option<FakeExit>>,
) {
    loop {
        if shared.exited() || *shutdown_rx.borrow_and_update() {
            break;
        }
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    session(stream, &shared, cfg.poweroff_on_shutdown, &mut shutdown_rx, &mut exit_rx).await;
                }
                Err(_) => break,
            },
            _ = shutdown_rx.changed() => break,
            _ = exit_rx.changed() => break,
        }
    }
}

async fn session(
    stream: UnixStream,
    shared: &Arc<Shared>,
    poweroff: bool,
    shutdown_rx: &mut watch::Receiver<bool>,
    exit_rx: &mut watch::Receiver<Option<FakeExit>>,
) {
    let (mut rd, mut wr) = stream.into_split();
    let mut channel = MuxChannel::new(Role::Guest);
    // Guest role queues its HELLO at construction; the open handler records
    // every target and flags the `shutdown` open (handled after OPEN_OK is
    // flushed, like the TS fake answering OPEN_OK before exiting).
    let recorder = Arc::clone(shared);
    let shutdown_open = Rc::new(Cell::new(false));
    let flag = Rc::clone(&shutdown_open);
    channel.set_open_handler(move |target: &str| {
        recorder.record(FakeEvent::MuxStreamOpened(target.to_owned()));
        if target == "shutdown" {
            flag.set(true);
        }
        None // accept every target
    });
    let mut pending: HashMap<u32, Vec<u8>> = HashMap::new();
    if !flush(&mut channel, &mut wr, &mut pending).await {
        return;
    }
    let mut buf = vec![0u8; ECHO_CHUNK];
    loop {
        let n = tokio::select! {
            read = rd.read(&mut buf) => match read {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            },
            _ = shutdown_rx.changed() => break,
            _ = exit_rx.changed() => break,
        };
        channel.feed(&buf[..n]);
        pump(&mut channel, &mut pending);
        if !flush(&mut channel, &mut wr, &mut pending).await {
            return;
        }
        if shutdown_open.get() {
            if poweroff {
                shared.trigger_exit(FakeExit::exit_code(0, ExitReason::MuxShutdown));
            }
            break;
        }
    }
}

/// After a feed: echo every stream's received bytes back (credit-bounded,
/// leftovers retried on the next pass) and FIN streams the peer half-closed.
fn pump(channel: &mut MuxChannel, pending: &mut HashMap<u32, Vec<u8>>) {
    for id in channel.registry().ids() {
        let drained = channel.stream_read(id, ECHO_CHUNK);
        if !drained.is_empty() {
            pending.entry(id).or_default().extend_from_slice(&drained);
        }
        if let Some(buffer) = pending.get_mut(&id) {
            let written = channel.stream_write(id, buffer);
            if written > 0 {
                buffer.drain(..written);
            }
            if buffer.is_empty() {
                pending.remove(&id);
            }
        }
        let fin_back = channel
            .registry()
            .get(id)
            .is_some_and(|stream| stream.fin_received() && !stream.fin_sent())
            && !pending.contains_key(&id);
        if fin_back {
            channel.stream_fin(id);
        }
    }
}

/// Drain channel events: encode frames to the socket, drop echo state for
/// finished streams. False on a socket write failure.
async fn flush(
    channel: &mut MuxChannel,
    wr: &mut OwnedWriteHalf,
    pending: &mut HashMap<u32, Vec<u8>>,
) -> bool {
    let mut bytes = Vec::new();
    for event in channel.drain_out() {
        match event {
            Event::Frame(frame) => frame.encode(&mut bytes),
            Event::StreamDone { id } => {
                pending.remove(&id);
            }
            _ => {}
        }
    }
    if bytes.is_empty() {
        return true;
    }
    wr.write_all(&bytes).await.is_ok() && wr.flush().await.is_ok()
}
