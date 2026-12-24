//! Fake control-plane worker: the real `vb-rpc-io` [`ControlServer`] on a
//! real `worker.sock`, serving the production control contract without
//! workerd or QEMU.
//!
//! This is the fixture the `attach` e2e tests drive (the same shape
//! `vb-bin/tests/cli.rs` inlines for its in-process CLI runs, lifted into a
//! reusable module): one [`vb_rpc::ServerConfig`] identity (nonce + fake
//! pid), the three RPC methods the worker contract names (`vm.get`,
//! `vm.start`, `vm.stop` — `vm.hello` is built into `vb-rpc`), and an
//! `attach` stream target that echoes every inbound byte back (a minimal
//! serial console) behind the oracle's single-attach gate:
//!
//! * the [`stream_gate`](vb_rpc_io::StreamGateFn) reserves the slot with an
//!   atomic swap and refuses a second concurrent attach with the workerd's
//!   exact busy message (oracle `worker-main.ts` `onStream` throw →
//!   OPEN_FAIL);
//! * the stream handler bridges the attached stream as a pure echo and
//!   half-closes it when the test pulls the release knob
//!   ([`FakeWorker::release_attach`]) — the deterministic stand-in for the
//!   guest serial ending (the real workerd's `attach_bridge` half-closes
//!   after the serial stream ends; the CLI never half-closes from its side,
//!   so without the knob an echo console would never close).
//!
//! Lifecycle: [`FakeWorker::spawn`] creates `<runtime_dir>/<id>/`, writes
//! the `worker.pid` JSON the client nonce gate requires
//! (`{"pid":<fake>,"nonce":"<nonce>"}`), binds `<runtime_dir>/<id>/worker.sock`
//! and returns once the server is accepting. `vm.stop` (or
//! [`FakeWorker::shutdown`], also run on drop) stops the server and removes
//! both files.
//!
//! Threading mirrors `supervisor.rs`: one OS thread owns a current-thread
//! tokio runtime (the `ControlServer` accept loop and connection pumps run
//! on their own threads inside it; the listener hand-over is done by
//! `ControlServer::spawn`).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use tokio::sync::Notify;
use vb_rpc::json::Value;
use vb_rpc::session::{MethodHandler, RpcSession};
use vb_rpc::ServerConfig;
use vb_rpc_io::{ControlServer, ControlServerOptions, FnRegistry, StreamGateFn, StreamHandle, StreamHandlerFn};

/// The pidfile nonce every fake-worker client must present in `vm.hello`
/// (same value the `vb-bin` CLI tests pin).
pub const NONCE: &str = "test-nonce";

/// The pid the fake records in `worker.pid` (the real worker's pid is the
/// workerd process; the fake is a library, so a fixed sentinel).
pub const FAKE_PID: i64 = 4242;

/// The workerd's exact single-attach refusal (vb-workerd `rpc.rs`
/// `stream_gate`); a second concurrent `attach` must fail with this text
/// verbatim (the CLI propagates the OPEN_FAIL message untouched).
pub const BUSY_MESSAGE: &str = "already attached (single-attach v1; detach the other client first)";

/// How long [`FakeWorker::spawn`] waits for the supervisor thread to bind
/// `worker.sock` before failing the test.
const READY_TIMEOUT: Duration = Duration::from_secs(10);

/// A running fake worker: `worker.sock` + `worker.pid` under
/// `<runtime_dir>/<id>/`, serving the RPC contract + an echo `attach`
/// stream behind the single-attach gate.
pub struct FakeWorker {
    dir: PathBuf,
    sock_path: PathBuf,
    pid_path: PathBuf,
    /// Reserved by the gate while an attach stream is open (the oracle's
    /// `attach_active`).
    attach_active: Arc<AtomicBool>,
    /// Set once an attach stream was accepted and its echo handler is
    /// running (test synchronization: the second attach must only race the
    /// gate after this is true).
    attach_opened: Arc<AtomicBool>,
    /// Test knob: one permit FINs the active attach stream (the deterministic
    /// console close — see the module docs).
    release: Arc<Notify>,
    /// Set by `vm.stop` or [`FakeWorker::shutdown`]; the supervisor thread
    /// polls it, then shuts the server down and removes both files.
    stopping: Arc<AtomicBool>,
    supervisor: Option<JoinHandle<()>>,
}

impl FakeWorker {
    /// Spawn the fake for VM `id` under `runtime_dir`. Returns once
    /// `worker.sock` is bound and accepting; `worker.pid` is already
    /// written. Panics when the supervisor cannot bind or serve (a broken
    /// test fixture, never a silent skip).
    #[must_use]
    pub fn spawn(runtime_dir: &Path, id: &str) -> FakeWorker {
        let dir = runtime_dir.join(id);
        std::fs::create_dir_all(&dir).expect("fake worker: create runtime dir");
        let sock_path = dir.join("worker.sock");
        let pid_path = dir.join("worker.pid");
        std::fs::write(
            &pid_path,
            format!(r#"{{"pid":{FAKE_PID},"nonce":"{NONCE}"}}"#),
        )
        .expect("fake worker: write worker.pid");
        // A stale socket from a previous run must not shadow the new bind.
        let _ = std::fs::remove_file(&sock_path);

        let attach_active = Arc::new(AtomicBool::new(false));
        let attach_opened = Arc::new(AtomicBool::new(false));
        let release = Arc::new(Notify::new());
        let stopping = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();

        let thread = SupervisorArgs {
            sock_path: sock_path.clone(),
            attach_active: Arc::clone(&attach_active),
            attach_opened: Arc::clone(&attach_opened),
            release: Arc::clone(&release),
            stopping: Arc::clone(&stopping),
            ready_tx,
        };
        let cleanup_sock = sock_path.clone();
        let cleanup_pid = pid_path.clone();
        let supervisor = std::thread::Builder::new()
            .name("vb-fake-worker".to_string())
            .spawn(move || {
                supervise(thread);
                let _ = std::fs::remove_file(&cleanup_sock);
                let _ = std::fs::remove_file(&cleanup_pid);
            })
            .expect("fake worker: spawn supervisor thread");

        match ready_rx.recv_timeout(READY_TIMEOUT) {
            Ok(Ok(())) => {}
            Ok(Err(err)) => panic!("fake worker: startup failed: {err}"),
            Err(_) => panic!("fake worker: supervisor never signalled readiness"),
        }

        FakeWorker {
            dir,
            sock_path,
            pid_path,
            attach_active,
            attach_opened,
            release,
            stopping,
            supervisor: Some(supervisor),
        }
    }

    /// The bound control socket (`<runtime_dir>/<id>/worker.sock`).
    #[must_use]
    pub fn socket_path(&self) -> &Path {
        &self.sock_path
    }

    /// The pidfile the client nonce gate reads (`<runtime_dir>/<id>/worker.pid`).
    #[must_use]
    pub fn pid_path(&self) -> &Path {
        &self.pid_path
    }

    /// The VM runtime directory the fake was spawned under.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// True once an `attach` stream was accepted and its echo handler is
    /// running. Test synchronization only: the single-attach gate may
    /// already have reserved the slot before this flips (the gate runs
    /// before the handler), so a second attach racing this flag is the
    /// caller's ordering decision, not the fake's.
    #[must_use]
    pub fn attach_opened(&self) -> bool {
        self.attach_opened.load(Ordering::SeqCst)
    }

    /// Whether the single-attach slot is currently reserved (an attach
    /// stream is open and has not been released or ended).
    #[must_use]
    pub fn attach_active(&self) -> bool {
        self.attach_active.load(Ordering::SeqCst)
    }

    /// Pull the release knob: the active attach stream is half-closed
    /// (server FIN) by its echo handler — the deterministic stand-in for the
    /// guest serial ending. No-op when no attach is open (a stray permit is
    /// consumed by the next handler's first wait, mirroring `Notify`
    /// semantics).
    pub fn release_attach(&self) {
        self.release.notify_one();
    }

    /// Stop serving and remove `worker.sock` + `worker.pid` (idempotent;
    /// [`Drop`] runs the same path). Bounded: the server shutdown drains for
    /// at most two seconds, then abandons live connections.
    pub fn shutdown(&mut self) {
        self.stopping.store(true, Ordering::SeqCst);
        if let Some(handle) = self.supervisor.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for FakeWorker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Everything the supervisor thread needs (moved in one bundle).
struct SupervisorArgs {
    sock_path: PathBuf,
    attach_active: Arc<AtomicBool>,
    attach_opened: Arc<AtomicBool>,
    release: Arc<Notify>,
    stopping: Arc<AtomicBool>,
    ready_tx: mpsc::Sender<Result<(), String>>,
}

/// The supervisor loop: bind, serve, wait for the stop signal, shut down.
/// Runs on its own OS thread inside a current-thread tokio runtime (the
/// listener hand-over to the accept thread is `ControlServer::spawn`'s job).
fn supervise(args: SupervisorArgs) {
    let SupervisorArgs {
        sock_path,
        attach_active,
        attach_opened,
        release,
        stopping,
        ready_tx,
        ..
    } = args;
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(err) => {
            let _ = ready_tx.send(Err(err.to_string()));
            return;
        }
    };
    runtime.block_on(async move {
        let listener = match tokio::net::UnixListener::bind(&sock_path) {
            Ok(listener) => listener,
            Err(err) => {
                let _ = ready_tx.send(Err(format!("bind {}: {err}", sock_path.display())));
                return;
            }
        };
        let config = ServerConfig::new(vb_rpc::PROTOCOL_VERSION, "fake", FAKE_PID)
            .with_auth_nonce(NONCE);
        let registry = FnRegistry::new()
            .with("vm.get", vm_get_handler())
            .with("vm.start", vm_start_handler())
            .with("vm.stop", vm_stop_handler(Arc::clone(&stopping)));
        let mut options = ControlServerOptions::new(config, Arc::new(registry));
        options.on_stream = Some(echo_stream_handler(
            Arc::clone(&attach_active),
            Arc::clone(&attach_opened),
            Arc::clone(&release),
        ));
        options.stream_gate = Some(single_attach_gate(Arc::clone(&attach_active)));
        let handle = match ControlServer::spawn(listener, options) {
            Ok(handle) => handle,
            Err(err) => {
                let _ = ready_tx.send(Err(err.to_string()));
                return;
            }
        };
        let _ = ready_tx.send(Ok(()));
        while !stopping.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let _ = handle.shutdown(Duration::from_secs(2));
    });
}

/// `vm.get`: the running-state shape `vb-client`'s `VmGetResult::decode`
/// accepts (a `state` object whose own `state` is a known `VmState`).
fn vm_get_handler() -> MethodHandler {
    Arc::new(|_params: Option<&Value>, _session: &RpcSession| {
        Ok(Value::Obj(vec![(
            "state".to_string(),
            Value::Obj(vec![("state".to_string(), Value::Str("running".to_string()))]),
        )]))
    })
}

/// `vm.start`: the oracle's race-window answer.
fn vm_start_handler() -> MethodHandler {
    Arc::new(|_params: Option<&Value>, _session: &RpcSession| {
        Ok(Value::Str("starting".to_string()))
    })
}

/// `vm.stop`: answers `"stopping"` and asks the supervisor to shut down
/// (the oracle's worker-exits-after-stop shape).
fn vm_stop_handler(stopping: Arc<AtomicBool>) -> MethodHandler {
    Arc::new(move |_params: Option<&Value>, _session: &RpcSession| {
        stopping.store(true, Ordering::SeqCst);
        Ok(Value::Str("stopping".to_string()))
    })
}

/// The single-attach gate (oracle `stream_gate`): reserves the slot with an
/// atomic swap and refuses a second concurrent `attach` with the exact
/// workerd busy message; every other target is unsupported (the fake has no
/// guest tunnel, so `fwd:` cannot be served either).
fn single_attach_gate(attach_active: Arc<AtomicBool>) -> StreamGateFn {
    Arc::new(move |target: &str| -> Option<String> {
        if target == vb_rpc::ATTACH_TARGET {
            if attach_active.swap(true, Ordering::SeqCst) {
                return Some(BUSY_MESSAGE.to_string());
            }
            return None;
        }
        Some(format!("unsupported target '{target}'"))
    })
}

/// The echo stream handler: every inbound byte is written back (a minimal
/// serial console). The handler ends when the client ends the stream or the
/// test pulls the release knob — then it half-closes (server FIN) and
/// releases the attach slot (the oracle's `AttachGuard` drop).
fn echo_stream_handler(
    attach_active: Arc<AtomicBool>,
    attach_opened: Arc<AtomicBool>,
    release: Arc<Notify>,
) -> StreamHandlerFn {
    Arc::new(move |target: String, stream: StreamHandle| {
        let attach_active = Arc::clone(&attach_active);
        let attach_opened = Arc::clone(&attach_opened);
        let release = Arc::clone(&release);
        Box::pin(async move {
            if target != vb_rpc::ATTACH_TARGET {
                // The gate refuses every other target; defensive only.
                return;
            }
            let (mut rd, wr) = stream.split();
            attach_opened.store(true, Ordering::SeqCst);
            loop {
                tokio::select! {
                    data = rd.read() => match data {
                        Some(bytes) => {
                            if wr.write_all(&bytes).await.is_err() {
                                break;
                            }
                        }
                        None => break,
                    },
                    _ = release.notified() => {
                        let _ = wr.half_close().await;
                        break;
                    }
                }
            }
            attach_active.store(false, Ordering::SeqCst);
        })
    })
}