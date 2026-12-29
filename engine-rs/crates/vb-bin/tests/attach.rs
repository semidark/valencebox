//! `vb attach <id>` end-to-end: the compiled `vb` binary run as a real
//! child process (piped stdio) against an inline fake control-plane
//! worker.
//! The fake worker is the same fixture shape as `vb-workerd-testkit`'s
//! `fake_worker` module, inlined here because vb-bin does not depend on
//! the testkit (and its manifest is out of this test's ownership): one
//! `vb-rpc-io` [`ControlServer`] identity (nonce + fake pid) on a real
//! `worker.sock`, the three worker RPC methods (`vm.get`/`vm.start`/
//! `vm.stop`; `vm.hello` is built into vb-rpc), and an `attach` stream
//! target that echoes every inbound byte behind the oracle's single-attach
//! gate. One deliberate divergence from the testkit's pure echo: this fake
//! prints a console banner on open ([`BANNER`]), like a real login prompt
//! (the quiet variant skips it to pin stdin forwarding on a silent
//! console). A release
//! knob ([`FakeWorker::release_attach`]) half-closes the console from the
//! server side — the deterministic stand-in for the guest serial ending
//! (the CLI never half-closes from its side, so without the knob an echo
//! console would never close).
//!
//! Coverage:
//! * round-trip: stdin bytes echo back on stdout; the server FIN (release
//!   knob) ends the console and the CLI exits 0 (the oracle's stream-close
//!   path — a parked read resolves to EOF once the peer FINs);
//! * silent console: stdin typed while the fake sends nothing still
//!   reaches the stream (the pump polls its read; regression against the
//!   pre-poll deadlock where input waited for console output);
//! * busy: a second concurrent `vb attach` is refused with the workerd's
//!   exact single-attach message (the OPEN_FAIL text verbatim, exit 1).
//!
//! The not-running refusal is already covered by `tests/cli.rs`
//! (`attach_refuses_when_not_running`) and is deliberately not duplicated.
//!
//! Unix-socket fixture (the `worker.sock` control plane via the real
//! `vb-rpc-io` `ControlServer`); skipped on Windows.
#![cfg(unix)]

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::Notify;
use vb_rpc::json::Value;
use vb_rpc::session::{MethodHandler, RpcSession};
use vb_rpc::{ServerConfig, ATTACH_TARGET, PROTOCOL_VERSION};
use vb_rpc_io::{
    ControlServer, ControlServerOptions, FnRegistry, StreamGateFn, StreamHandle, StreamHandlerFn,
};

/// The pidfile nonce the fake publishes and every client must present.
const NONCE: &str = "test-nonce";
/// The pid the fake records in `worker.pid` (the real worker's pid is the
/// workerd process; the fake is a library, so a fixed sentinel).
const FAKE_PID: i64 = 4242;
/// The workerd's exact single-attach refusal (vb-workerd `rpc.rs`
/// `stream_gate`); a second concurrent `attach` must fail with this text
/// verbatim (the CLI propagates the OPEN_FAIL message untouched).
const BUSY_MESSAGE: &str = "already attached (single-attach v1; detach the other client first)";
/// The banner the fake prints when an attach stream opens (unless spawned
/// quiet). A real guest serial always prints (a login prompt) before it
/// takes input. Historically this output was also what woke the CLI's pump
/// to flush queued stdin; the pump now polls its stream read, so input
/// flows on a silent console and the banner is realism only.
const BANNER: &[u8] = b"fake-console\n";

/// How long [`FakeWorker::spawn`] waits for the supervisor thread to bind
/// `worker.sock` before failing the test.
const READY_TIMEOUT: Duration = Duration::from_secs(10);

// ---- the inline fake worker (testkit `fake_worker` shape) ----

/// A running fake worker: `worker.sock` + `worker.pid` under
/// `<runtime_dir>/<id>/`, serving the RPC contract + an echo `attach`
/// stream behind the single-attach gate.
struct FakeWorker {
    /// Reserved by the gate while an attach stream is open (the oracle's
    /// `attach_active`).
    attach_active: Arc<AtomicBool>,
    /// Set once an attach stream was accepted and its echo handler is
    /// running (test synchronization: the second attach must only race the
    /// gate after this is true).
    attach_opened: Arc<AtomicBool>,
    /// Test knob: one permit FINs the active attach stream (the
    /// deterministic console close).
    release: Arc<Notify>,
    /// Set by [`FakeWorker::shutdown`] (and `vm.stop`); the supervisor
    /// thread polls it, then shuts the server down and removes both files.
    stopping: Arc<AtomicBool>,
    supervisor: Option<std::thread::JoinHandle<()>>,
}

impl FakeWorker {
    /// Spawn the fake for VM `id` under `runtime_dir`. Returns once
    /// `worker.sock` is bound and accepting; `worker.pid` is already
    /// written. Panics when the supervisor cannot bind or serve (a broken
    /// test fixture, never a silent skip).
    fn spawn(runtime_dir: &Path, id: &str) -> FakeWorker {
        Self::spawn_inner(runtime_dir, id, false)
    }

    /// Like [`FakeWorker::spawn`], but the attach stream prints no banner:
    /// the console is silent until input arrives (regression fixture for
    /// stdin forwarding on an idle console).
    fn spawn_quiet(runtime_dir: &Path, id: &str) -> FakeWorker {
        Self::spawn_inner(runtime_dir, id, true)
    }

    fn spawn_inner(runtime_dir: &Path, id: &str, silent: bool) -> FakeWorker {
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

        let cleanup_sock = sock_path.clone();
        let cleanup_pid = pid_path.clone();
        let thread = SupervisorArgs {
            sock_path: sock_path.clone(),
            attach_active: Arc::clone(&attach_active),
            attach_opened: Arc::clone(&attach_opened),
            release: Arc::clone(&release),
            stopping: Arc::clone(&stopping),
            silent,
            ready_tx,
        };
        let supervisor = std::thread::Builder::new()
            .name("vb-fake-worker-e2e".to_string())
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
            attach_active,
            attach_opened,
            release,
            stopping,
            supervisor: Some(supervisor),
        }
    }

    /// True once an `attach` stream was accepted and its echo handler is
    /// running.
    fn attach_opened(&self) -> bool {
        self.attach_opened.load(Ordering::SeqCst)
    }

    /// Whether the single-attach slot is currently reserved.
    fn attach_active(&self) -> bool {
        self.attach_active.load(Ordering::SeqCst)
    }

    /// Pull the release knob: the active attach stream is half-closed
    /// (server FIN) by its echo handler — the deterministic stand-in for
    /// the guest serial ending.
    fn release_attach(&self) {
        self.release.notify_one();
    }

    /// Stop serving and remove `worker.sock` + `worker.pid` (idempotent;
    /// [`Drop`] runs the same path).
    fn shutdown(&mut self) {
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
    /// Skip the console banner (silent-console regression test).
    silent: bool,
    ready_tx: mpsc::Sender<Result<(), String>>,
}

/// The supervisor loop: bind, serve, wait for the stop signal, shut down.
/// Runs on its own OS thread inside a current-thread tokio runtime (the
/// listener hand-over to the accept thread is `ControlServer::spawn`'s
/// job — the same shape `tests/cli.rs` `serve_worker` uses).
fn supervise(args: SupervisorArgs) {
    let SupervisorArgs {
        sock_path,
        attach_active,
        attach_opened,
        release,
        stopping,
        silent,
        ready_tx,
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
        let config = ServerConfig::new(PROTOCOL_VERSION, "fake", FAKE_PID).with_auth_nonce(NONCE);
        let registry = FnRegistry::new()
            .with("vm.get", vm_get_handler())
            .with("vm.start", vm_start_handler())
            .with("vm.stop", vm_stop_handler(Arc::clone(&stopping)));
        let mut options = ControlServerOptions::new(config, Arc::new(registry));
        options.on_stream = Some(echo_stream_handler(
            Arc::clone(&attach_active),
            Arc::clone(&attach_opened),
            Arc::clone(&release),
            silent,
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
/// accepts.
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

/// `vm.stop`: answers `"stopping"` and asks the supervisor to shut down.
fn vm_stop_handler(stopping: Arc<AtomicBool>) -> MethodHandler {
    Arc::new(move |_params: Option<&Value>, _session: &RpcSession| {
        stopping.store(true, Ordering::SeqCst);
        Ok(Value::Str("stopping".to_string()))
    })
}

/// The single-attach gate (oracle `stream_gate`): reserves the slot with an
/// atomic swap and refuses a second concurrent `attach` with the exact
/// workerd busy message; every other target is unsupported.
fn single_attach_gate(attach_active: Arc<AtomicBool>) -> StreamGateFn {
    Arc::new(move |target: &str| -> Option<String> {
        if target == ATTACH_TARGET {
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
    silent: bool,
) -> StreamHandlerFn {
    Arc::new(move |target: String, stream: StreamHandle| {
        let attach_active = Arc::clone(&attach_active);
        let attach_opened = Arc::clone(&attach_opened);
        let release = Arc::clone(&release);
        Box::pin(async move {
            if target != ATTACH_TARGET {
                // The gate refuses every other target; defensive only.
                return;
            }
            let (mut rd, wr) = stream.split();
            attach_opened.store(true, Ordering::SeqCst);
            // Print the console banner first (see [`BANNER`]) unless the
            // fixture was spawned quiet (silent-console test).
            if silent || wr.write_all(BANNER).await.is_ok() {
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
            }
            attach_active.store(false, Ordering::SeqCst);
        })
    })
}

// ---- the e2e harness ----

/// Process-scoped disposable fixture roots. The directory component stays
/// short on purpose: the fixture mirrors the product layout
/// `<runtime_dir>/<id>/worker.sock` under `std::env::temp_dir()`, and hosted
/// macOS runners report a ~49-char temp root (`/var/folders/<x>/<h>/T/`)
/// while a unix socket bind rejects paths that reach `SUN_LEN` (104 on
/// macOS). `at-<pid>-<seq>-<tag>` stays ≤ 19 chars, keeping the full socket
/// path ≤ ~95 bytes on those runners — the pre-fix `vb-bin-attach-e2e-*`
/// component pushed the GH macOS path to 105 bytes and failed with "path
/// must be shorter than SUN_LEN".
fn tmp_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "at-{}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
        tag
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

/// The CLI under test: `vb attach testvm` with the state/runtime roots
/// redirected at the fixture and all three stdios piped.
fn vb_child(state_dir: &Path, runtime_dir: &Path) -> Child {
    Command::new(env!("CARGO_BIN_EXE_vb-bin"))
        .args(["attach", "testvm"])
        .env("VALENCEBOX_STATE_DIR", state_dir)
        .env("VALENCEBOX_RUNTIME_DIR", runtime_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn vb attach")
}

/// Poll until the fake's attach handler is running; fail the test (and
/// reap the child) when the CLI exits first or the handler never starts.
fn wait_attach_opened(fake: &FakeWorker, child: &mut Child) {
    for _ in 0..500 {
        if fake.attach_opened() {
            return;
        }
        if let Some(status) = child.try_wait().expect("try_wait") {
            let mut stderr = String::new();
            if let Some(err) = child.stderr.as_mut() {
                let _ = err.read_to_string(&mut stderr);
            }
            panic!("vb attach exited before opening the console: {status}; stderr: {stderr:?}");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let _ = child.kill();
    panic!("fake worker attach handler never started");
}

/// Bounded [`Child::wait`]: kill + panic on timeout so a hung CLI fails
/// the test instead of hanging the suite.
fn wait_exited(child: &mut Child, timeout: Duration) -> ExitStatus {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            return status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let status = child.wait().expect("wait after kill");
            panic!("vb attach did not exit within {timeout:?} (killed; {status})");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

// ---- the tests ----

#[test]
fn attach_round_trips_the_console_and_exits_zero_when_the_stream_closes() {
    let dir = tmp_dir("echo");
    let state_dir = dir.join("state");
    let runtime_dir = dir.join("runtime");
    std::fs::create_dir_all(&state_dir).expect("state dir");
    std::fs::create_dir_all(&runtime_dir).expect("runtime dir");
    let mut fake = FakeWorker::spawn(&runtime_dir, "testvm");

    let mut child = vb_child(&state_dir, &runtime_dir);
    // Queue the console input immediately: the CLI's stdin bridge reads it
    // the moment the attach opens, and the pump loop forwards it as soon as
    // the fake's banner wakes the next stream read (queued input is only
    // interleaved *between* reads — see [`BANNER`]).
    child
        .stdin
        .as_mut()
        .expect("piped stdin")
        .write_all(b"ping")
        .expect("write stdin");
    child.stdin.as_mut().expect("piped stdin").flush().expect("flush stdin");
    // The CLI connects, handshakes (pidfile nonce) and opens the console;
    // the fake's gate reserved the slot and the echo handler is running.
    wait_attach_opened(&fake, &mut child);
    assert!(fake.attach_active(), "single-attach slot reserved");

    // stdout: the console banner, then the echoed stdin bytes
    // (stdin → stream → fake echo → stream → stdout).
    let mut banner = [0u8; BANNER.len()];
    child
        .stdout
        .as_mut()
        .expect("piped stdout")
        .read_exact(&mut banner)
        .expect("read banner");
    assert_eq!(&banner, BANNER);
    let mut echo = [0u8; 4];
    child
        .stdout
        .as_mut()
        .expect("piped stdout")
        .read_exact(&mut echo)
        .expect("read echo");
    assert_eq!(&echo, b"ping");

    // The release knob half-closes the console (server FIN): the CLI's
    // parked stream read resolves to EOF and the process exits 0 — the
    // oracle's stream-close path (the CLI never half-closes from its side).
    fake.release_attach();
    let status = wait_exited(&mut child, Duration::from_secs(10));
    assert!(status.success(), "vb attach must exit 0 on stream close: {status}");
    let mut stderr = String::new();
    child.stderr.as_mut().expect("piped stderr").read_to_string(&mut stderr).expect("read stderr");
    assert!(stderr.is_empty(), "success path must not write stderr: {stderr:?}");

    fake.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn attach_forwards_stdin_on_a_silent_console() {
    // Regression: the pump must not need console output to flush typed
    // input (the oracle pipes stdin concurrently). The quiet fake prints
    // nothing on open; the CLI's poll-budgeted read must drain the stdin
    // queue on its own and the echo must come back with zero
    // server-initiated bytes.
    let dir = tmp_dir("silent");
    let state_dir = dir.join("state");
    let runtime_dir = dir.join("runtime");
    std::fs::create_dir_all(&state_dir).expect("state dir");
    std::fs::create_dir_all(&runtime_dir).expect("runtime dir");
    let mut fake = FakeWorker::spawn_quiet(&runtime_dir, "testvm");

    let mut child = vb_child(&state_dir, &runtime_dir);
    wait_attach_opened(&fake, &mut child);
    // Let the CLI park its (poll-budgeted) read on the silent console
    // before typing, so the input genuinely arrives mid-park.
    std::thread::sleep(Duration::from_millis(250));
    child
        .stdin
        .as_mut()
        .expect("piped stdin")
        .write_all(b"ping")
        .expect("write stdin");
    child.stdin.as_mut().expect("piped stdin").flush().expect("flush stdin");

    // Bounded read: without the poll budget this blocks forever (the
    // pre-fix deadlock), so a hung pump must fail the test, not the run.
    let mut stdout = child.stdout.take().expect("piped stdout");
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = [0u8; 4];
        if stdout.read_exact(&mut buf).is_ok() {
            let _ = tx.send(buf);
        }
    });
    let echo = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("stdin must reach a silent console (pump deadlocked waiting for output)");
    assert_eq!(&echo, b"ping");

    fake.release_attach();
    let status = wait_exited(&mut child, Duration::from_secs(10));
    assert!(status.success(), "vb attach must exit 0 on stream close: {status}");
    fake.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_second_concurrent_attach_is_refused_with_the_busy_message() {
    let dir = tmp_dir("busy");
    let state_dir = dir.join("state");
    let runtime_dir = dir.join("runtime");
    std::fs::create_dir_all(&state_dir).expect("state dir");
    std::fs::create_dir_all(&runtime_dir).expect("runtime dir");
    let mut fake = FakeWorker::spawn(&runtime_dir, "testvm");

    // The first CLI holds the console (handler running).
    let mut first = vb_child(&state_dir, &runtime_dir);
    wait_attach_opened(&fake, &mut first);

    // The second CLI is refused: the gate's OPEN_FAIL text reaches the
    // client untouched (`TransportError::Other` → generic exit 1).
    let mut second = vb_child(&state_dir, &runtime_dir);
    let status = wait_exited(&mut second, Duration::from_secs(10));
    assert_eq!(status.code(), Some(1), "busy refusal must exit 1: {status}");
    let mut stderr = String::new();
    second
        .stderr
        .as_mut()
        .expect("piped stderr")
        .read_to_string(&mut stderr)
        .expect("read stderr");
    assert!(
        stderr.contains(BUSY_MESSAGE),
        "stderr must carry the workerd busy text verbatim: {stderr:?}"
    );

    // The refusal must not free the first console; release it and let the
    // first CLI exit 0 through the same stream-close path.
    assert!(fake.attach_active(), "the refusal must not free the first slot");
    fake.release_attach();
    let status = wait_exited(&mut first, Duration::from_secs(10));
    assert!(status.success(), "the held attach must still exit 0: {status}");

    fake.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}