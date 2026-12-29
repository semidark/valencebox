//! Supervisor: the fake "process". One OS thread owns a current-thread
//! tokio runtime (the internal `JoinSet` of sessions), binds the configured
//! chardev sockets, and tears everything down on exit or shutdown.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::net::UnixListener;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::sleep;

use crate::{DieAfter, FakeEvent, FakeExit};

/// Resolved builder configuration (internal).
#[derive(Clone, Debug)]
pub(crate) struct Config {
    pub(crate) qmp_path: Option<PathBuf>,
    pub(crate) mux_path: Option<PathBuf>,
    pub(crate) serial_path: Option<PathBuf>,
    pub(crate) boot_delay: Duration,
    pub(crate) login_after: Duration,
    pub(crate) boot_trail: Vec<String>,
    pub(crate) login_prompt: String,
    pub(crate) die_after: Option<DieAfter>,
    pub(crate) poweroff_on_shutdown: bool,
    pub(crate) balloon_bytes: u64,
}

/// State shared between the supervisor, the session tasks and the handle.
pub(crate) struct Shared {
    events: Mutex<Vec<FakeEvent>>,
    exited: AtomicBool,
    exit_tx: watch::Sender<Option<FakeExit>>,
}

impl Shared {
    /// Record one event (best-effort: a poisoned lock never kills the fake).
    pub(crate) fn record(&self, event: FakeEvent) {
        if let Ok(mut events) = self.events.lock() {
            events.push(event);
        }
    }

    /// Snapshot of the recorded events, in order.
    pub(crate) fn snapshot(&self) -> Vec<FakeEvent> {
        self.events
            .lock()
            .map(|events| events.clone())
            .unwrap_or_default()
    }

    /// Whether the fake has already exited.
    pub(crate) fn exited(&self) -> bool {
        self.exited.load(Ordering::SeqCst)
    }

    /// Record and broadcast the exit (first caller wins).
    pub(crate) fn trigger_exit(&self, exit: FakeExit) {
        if self.exited.swap(true, Ordering::SeqCst) {
            return;
        }
        self.record(FakeEvent::Exit(exit));
        let _ = self.exit_tx.send(Some(exit));
    }
}

/// The spawned supervisor, handed to the public handle.
pub(crate) struct Running {
    pub(crate) shared: Arc<Shared>,
    pub(crate) exit_rx: watch::Receiver<Option<FakeExit>>,
    pub(crate) shutdown_tx: watch::Sender<bool>,
    pub(crate) thread: std::thread::JoinHandle<()>,
}

/// Bind a chardev socket: unlink a stale socket file, create parent dirs.
pub(crate) fn bind_listener(path: &Path) -> io::Result<UnixListener> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    UnixListener::bind(path)
}

/// Start the supervisor thread; returns once every socket is bound.
pub(crate) fn spawn(cfg: Config) -> io::Result<Running> {
    let (exit_tx, exit_rx) = watch::channel(None);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let shared = Arc::new(Shared {
        events: Mutex::new(Vec::new()),
        exited: AtomicBool::new(false),
        exit_tx,
    });
    let (bind_tx, bind_rx) = std::sync::mpsc::channel();
    let thread_shared = Arc::clone(&shared);
    let thread_exit_rx = exit_rx.clone();
    let thread = std::thread::Builder::new()
        .name("vb-fake-qemu".to_owned())
        .spawn(move || run_thread(cfg, thread_shared, thread_exit_rx, shutdown_rx, bind_tx))
        .map_err(|err| io::Error::other(format!("fake-qemu supervisor: {err}")))?;
    match bind_rx.recv() {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            let _ = thread.join();
            return Err(err);
        }
        Err(_) => {
            let _ = thread.join();
            return Err(io::Error::other("fake-qemu supervisor died before binding"));
        }
    }
    Ok(Running { shared, exit_rx, shutdown_tx, thread })
}

fn run_thread(
    cfg: Config,
    shared: Arc<Shared>,
    exit_rx: watch::Receiver<Option<FakeExit>>,
    shutdown_rx: watch::Receiver<bool>,
    bind_tx: std::sync::mpsc::Sender<io::Result<()>>,
) {
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(err) => {
            let _ = bind_tx.send(Err(err));
            return;
        }
    };
    runtime.block_on(supervise(cfg, shared, exit_rx, shutdown_rx, bind_tx));
}

async fn supervise(
    cfg: Config,
    shared: Arc<Shared>,
    mut exit_rx: watch::Receiver<Option<FakeExit>>,
    mut shutdown_rx: watch::Receiver<bool>,
    bind_tx: std::sync::mpsc::Sender<io::Result<()>>,
) {
    let mut set = JoinSet::new();
    let mut paths: Vec<PathBuf> = Vec::new();
    let mut mux_thread: Option<std::thread::JoinHandle<()>> = None;

    if let Some(path) = cfg.qmp_path.clone() {
        match bind_listener(&path) {
            Ok(listener) => {
                paths.push(path);
                set.spawn(crate::qmp::serve(listener, Arc::clone(&shared), cfg.clone()));
            }
            Err(err) => {
                let _ = bind_tx.send(Err(err));
                cleanup(&paths);
                return;
            }
        }
    }
    if let Some(path) = cfg.serial_path.clone() {
        match bind_listener(&path) {
            Ok(listener) => {
                paths.push(path);
                set.spawn(crate::serial::serve(listener, cfg.clone()));
            }
            Err(err) => {
                let _ = bind_tx.send(Err(err));
                if let Some(join) = mux_thread.take() {
                    let _ = join.join();
                }
                cleanup(&paths);
                return;
            }
        }
    }
    if let Some(path) = cfg.mux_path.clone() {
        // MuxChannel is !Send: the mux surface runs on its own thread with a
        // current-thread runtime (same constraint as vb-mux-io).
        paths.push(path.clone());
        let (reply_tx, reply_rx) = std::sync::mpsc::channel();
        let join = std::thread::spawn({
            let shared = Arc::clone(&shared);
            let cfg = cfg.clone();
            let shutdown_rx = shutdown_rx.clone();
            let exit_rx = exit_rx.clone();
            move || crate::mux::run_thread(path, shared, cfg, shutdown_rx, exit_rx, reply_tx)
        });
        let bound = match reply_rx.recv() {
            Ok(result) => result,
            Err(_) => Err(io::Error::other("fake-qemu mux thread died before binding")),
        };
        match bound {
            Ok(()) => mux_thread = Some(join),
            Err(err) => {
                let _ = join.join();
                let _ = bind_tx.send(Err(err));
                cleanup(&paths);
                return;
            }
        }
    }

    if let Some(die) = cfg.die_after {
        let shared = Arc::clone(&shared);
        set.spawn(async move {
            sleep(die.delay).await;
            shared.trigger_exit(die.exit);
        });
    }

    let _ = bind_tx.send(Ok(()));

    // Run until the fake exits (powerdown / shutdown stream / quit / die)
    // or the handle requests shutdown.
    loop {
        if shared.exited() || *shutdown_rx.borrow_and_update() {
            break;
        }
        tokio::select! {
            _ = exit_rx.changed() => {}
            _ = shutdown_rx.changed() => {}
        }
    }

    set.abort_all();
    while set.join_next().await.is_some() {}
    if let Some(join) = mux_thread {
        let _ = join.join();
    }
    cleanup(&paths);
}

fn cleanup(paths: &[PathBuf]) {
    for path in paths {
        let _ = std::fs::remove_file(path);
    }
}
