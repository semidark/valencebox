//! vb-workerd-testkit — a fake QEMU + fake guest for the vb-workerd
//! integration tests. Rust mirror of `sandbox/test/fake-qemu.js` (the
//! fixture the TS worker integration suite stages as the QEMU binary).
//!
//! Given the chardev paths a worker would pass to real QEMU (vb-qemu emits
//! every socket chardev with `server=on`/`server,nowait` — QEMU binds, the
//! host connects — so the fake binds and accepts on all three), the fake
//! emulates the full boot surface:
//!
//! - **QMP socket**: greeting `{"QMP":{"version":{"fake":true},...}}`,
//!   negotiation-gated like real QEMU (only `qmp_capabilities` is legal
//!   pre-negotiation — everything else, including `quit`, gets a
//!   `CommandNotSupported` error — H4), then `query-status` (running),
//!   `query-balloon`, `balloon`, `system_powerdown` (recorded; exits unless
//!   poweroff is off), `quit` (exits), everything else answered with a
//!   `GenericError`.
//! - **mux chardev**: a real `vb-mux` guest-role [`MuxChannel`] — HELLO on
//!   connect, PING→PONG, incoming OPEN accepted and recorded; `proxy`/
//!   `share`/`fwd:*`/`tproxy:*` streams echo bytes back (simulating guest
//!   services), and the `shutdown` target triggers the fake poweroff
//!   (close everything + exit 0) unless disabled.
//! - **serial chardev**: a configurable boot trail ending in the login
//!   prompt the `LOGIN_DETECTOR` oracle matches (`/login:/`,
//!   sandbox/src/core/vm-instance.ts; default trail mirrors the TS fake:
//!   `"\r\nUbuntu 24.04.1 LTS\r\n\r\nsandbox login: "`).
//!
//! Lifecycle knobs: `boot_delay` / `login_after` (serial pacing),
//! `die_after(delay, exit)` (simulated qemu-exit with code/signal),
//! `poweroff_on_shutdown` (the TS `FAKE_QEMU_STALL` inverse). Every QMP
//! command, mux stream open, powerdown and exit is recorded as a
//! [`FakeEvent`] queryable from the handle.
//!
//! Threading: [`FakeQemuBuilder::spawn`] starts one supervisor OS thread
//! owning a current-thread tokio runtime (the "fake process"); QMP and
//! serial sessions run as tasks in its internal `JoinSet`, and the mux
//! session runs on a dedicated thread because `vb-mux::MuxChannel` is
//! `!Send` (same constraint as vb-mux-io). `shutdown()` signals the
//! supervisor, which aborts sessions and removes the socket files.

#![forbid(unsafe_code)]
// The whole kit is a Unix-socket fixture (QMP/mux/serial chardevs + the
// `worker.sock` control plane); on Windows it compiles to an empty crate and
// every consumer test is gated `#[cfg(unix)]` too.
#![cfg(unix)]

pub mod fake_worker;
mod json;
mod mux;
mod qmp;
mod serial;
mod supervisor;

pub use fake_worker::{FakeWorker, BUSY_MESSAGE, FAKE_PID, NONCE};

use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;
use tokio::time::{sleep, Instant};

use supervisor::Config;

/// Why the fake QEMU "exited" (mirrors what a real QEMU wait() would imply).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitReason {
    /// `system_powerdown` was answered and poweroff is enabled.
    SystemPowerdown,
    /// A mux stream opened the `shutdown` target and poweroff is enabled.
    MuxShutdown,
    /// The QMP `quit` command was answered.
    QmpQuit,
    /// The configured `die_after` delay elapsed.
    DieAfter,
}

/// A recorded fake exit: exactly one of `code`/`signal` is `Some`, matching
/// the shape a process exit report carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FakeExit {
    /// Exit code (clean exits).
    pub code: Option<i32>,
    /// Terminating signal number (simulated kills).
    pub signal: Option<i32>,
    /// Which fake behavior produced the exit.
    pub reason: ExitReason,
}

impl FakeExit {
    /// A clean exit with `code`.
    #[must_use]
    pub const fn exit_code(code: i32, reason: ExitReason) -> FakeExit {
        FakeExit { code: Some(code), signal: None, reason }
    }

    /// A simulated kill by `signal` (e.g. the SIGKILL mid-boot fixture).
    #[must_use]
    pub const fn terminated(signal: i32, reason: ExitReason) -> FakeExit {
        FakeExit { code: None, signal: Some(signal), reason }
    }
}

/// Something the fake did, recorded in order for tests to assert on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FakeEvent {
    /// A QMP command line arrived (command name).
    QmpCommand(String),
    /// A mux stream opened toward the fake guest (target string).
    MuxStreamOpened(String),
    /// `system_powerdown` was answered (regardless of poweroff setting).
    Powerdown,
    /// The fake exited.
    Exit(FakeExit),
}

/// A simulated qemu-exit: after `delay` the fake exits with `exit`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DieAfter {
    /// How long the fake "runs" before dying.
    pub delay: Duration,
    /// The exit to record and broadcast.
    pub exit: FakeExit,
}

/// Entry point: `FakeQemu::builder()` configures and spawns the fake.
#[derive(Debug, Default)]
pub struct FakeQemu;

impl FakeQemu {
    /// A fresh builder (no sockets bound, default boot trail, poweroff on).
    #[must_use]
    pub fn builder() -> FakeQemuBuilder {
        FakeQemuBuilder::default()
    }
}

/// Builder for [`FakeQemu::builder`]. Only the sockets that are configured
/// get bound; the fake emulates exactly the surfaces a worker passes.
#[derive(Clone, Debug)]
pub struct FakeQemuBuilder {
    qmp_path: Option<PathBuf>,
    mux_path: Option<PathBuf>,
    serial_path: Option<PathBuf>,
    boot_delay: Duration,
    login_after: Duration,
    boot_trail: Vec<String>,
    login_prompt: String,
    die_after: Option<DieAfter>,
    poweroff_on_shutdown: bool,
    balloon_bytes: u64,
}

impl Default for FakeQemuBuilder {
    fn default() -> FakeQemuBuilder {
        FakeQemuBuilder {
            qmp_path: None,
            mux_path: None,
            serial_path: None,
            boot_delay: Duration::ZERO,
            login_after: Duration::ZERO,
            // Mirrors the TS fake's serial fixture.
            boot_trail: vec!["\r\nUbuntu 24.04.1 LTS\r\n\r\n".to_owned()],
            login_prompt: "sandbox login: ".to_owned(),
            die_after: None,
            poweroff_on_shutdown: true,
            balloon_bytes: 256 * 1024 * 1024,
        }
    }
}

impl FakeQemuBuilder {
    /// Bind the QMP socket at `path` (`-qmp unix:<path>,server,nowait`).
    #[must_use]
    pub fn qmp_unix(mut self, path: impl Into<PathBuf>) -> FakeQemuBuilder {
        self.qmp_path = Some(path.into());
        self
    }

    /// Bind the mux chardev socket at `path`
    /// (`-chardev socket,id=mux,path=<path>,server=on,wait=off`).
    #[must_use]
    pub fn mux_unix(mut self, path: impl Into<PathBuf>) -> FakeQemuBuilder {
        self.mux_path = Some(path.into());
        self
    }

    /// Bind the serial chardev socket at `path`
    /// (`-serial unix:<path>,server,nowait`).
    #[must_use]
    pub fn serial_unix(mut self, path: impl Into<PathBuf>) -> FakeQemuBuilder {
        self.serial_path = Some(path.into());
        self
    }

    /// Delay before the serial boot trail starts (simulated boot time).
    #[must_use]
    pub fn boot_delay(mut self, delay: Duration) -> FakeQemuBuilder {
        self.boot_delay = delay;
        self
    }

    /// Extra delay between the boot trail and the login prompt.
    #[must_use]
    pub fn login_after(mut self, delay: Duration) -> FakeQemuBuilder {
        self.login_after = delay;
        self
    }

    /// Replace the boot trail written before the login prompt.
    #[must_use]
    pub fn boot_trail(mut self, trail: Vec<String>) -> FakeQemuBuilder {
        self.boot_trail = trail;
        self
    }

    /// Replace the login prompt (must contain `login:` to satisfy the
    /// `LOGIN_DETECTOR` oracle).
    #[must_use]
    pub fn login_prompt(mut self, prompt: impl Into<String>) -> FakeQemuBuilder {
        self.login_prompt = prompt.into();
        self
    }

    /// Simulate a qemu-exit: after `delay` the fake exits with `exit`
    /// (code or signal), closing every transport.
    #[must_use]
    pub fn die_after(mut self, delay: Duration, exit: FakeExit) -> FakeQemuBuilder {
        self.die_after = Some(DieAfter { delay, exit });
        self
    }

    /// When `false`, `system_powerdown` and the mux `shutdown` target are
    /// answered and recorded but never exit the fake (the TS
    /// `FAKE_QEMU_STALL` fixture for stop-grace-timeout tests).
    #[must_use]
    pub fn poweroff_on_shutdown(mut self, enabled: bool) -> FakeQemuBuilder {
        self.poweroff_on_shutdown = enabled;
        self
    }

    /// The `actual` value answered for `query-balloon` (bytes).
    #[must_use]
    pub fn balloon_bytes(mut self, bytes: u64) -> FakeQemuBuilder {
        self.balloon_bytes = bytes;
        self
    }

    /// Spawn the fake: binds every configured socket and starts the
    /// supervisor. Fails if any socket cannot be bound (stale socket files
    /// are unlinked first).
    pub fn spawn(self) -> io::Result<FakeQemuHandle> {
        let config = Config {
            qmp_path: self.qmp_path,
            mux_path: self.mux_path,
            serial_path: self.serial_path,
            boot_delay: self.boot_delay,
            login_after: self.login_after,
            boot_trail: self.boot_trail,
            login_prompt: self.login_prompt,
            die_after: self.die_after,
            poweroff_on_shutdown: self.poweroff_on_shutdown,
            balloon_bytes: self.balloon_bytes,
        };
        let running = supervisor::spawn(config)?;
        Ok(FakeQemuHandle {
            shared: running.shared,
            exit_rx: running.exit_rx,
            shutdown_tx: running.shutdown_tx,
            thread: Some(running.thread),
        })
    }
}

/// Handle on a running fake: recorded events, the exit report, and
/// shutdown. Dropping the handle requests shutdown (the supervisor thread
/// then tears down detached).
pub struct FakeQemuHandle {
    shared: Arc<supervisor::Shared>,
    exit_rx: watch::Receiver<Option<FakeExit>>,
    shutdown_tx: watch::Sender<bool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl FakeQemuHandle {
    /// A cheap, `Clone` view of the fake's recorded state plus a kill
    /// switch, so a test can assert (and force the "process" dead) while a
    /// child wrapper owns the handle itself.
    #[must_use]
    pub fn probe(&self) -> FakeQemuProbe {
        FakeQemuProbe {
            shared: Arc::clone(&self.shared),
            exit_rx: self.exit_rx.clone(),
            shutdown_tx: self.shutdown_tx.clone(),
        }
    }

    /// All recorded events, in order.
    #[must_use]
    pub fn events(&self) -> Vec<FakeEvent> {
        self.shared.snapshot()
    }

    /// The QMP command names seen, in order.
    #[must_use]
    pub fn qmp_commands(&self) -> Vec<String> {
        self.events()
            .into_iter()
            .filter_map(|event| match event {
                FakeEvent::QmpCommand(cmd) => Some(cmd),
                _ => None,
            })
            .collect()
    }

    /// The mux stream targets opened toward the fake guest, in order.
    #[must_use]
    pub fn mux_targets(&self) -> Vec<String> {
        self.events()
            .into_iter()
            .filter_map(|event| match event {
                FakeEvent::MuxStreamOpened(target) => Some(target),
                _ => None,
            })
            .collect()
    }

    /// The recorded exit, if the fake has exited.
    #[must_use]
    pub fn exit(&self) -> Option<FakeExit> {
        *self.exit_rx.borrow()
    }

    /// Wait up to `timeout` for the fake to exit; `None` on timeout.
    pub async fn wait_for_exit(&self, timeout: Duration) -> Option<FakeExit> {
        let mut rx = self.exit_rx.clone();
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(exit) = *rx.borrow_and_update() {
                return Some(exit);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            if tokio::time::timeout(remaining, rx.changed()).await.is_err() {
                return None;
            }
        }
    }

    /// Poll the event log until `pred` matches an event or `timeout` elapses.
    pub async fn wait_for_event(
        &self,
        timeout: Duration,
        pred: impl Fn(&FakeEvent) -> bool,
    ) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if self.events().iter().any(&pred) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            sleep(Duration::from_millis(5)).await;
        }
    }

    /// Clean shutdown: signal the supervisor, wait for it to abort all
    /// sessions and remove the socket files.
    pub async fn shutdown(mut self) -> io::Result<()> {
        let _ = self.shutdown_tx.send(true);
        if let Some(thread) = self.thread.take() {
            tokio::task::spawn_blocking(move || {
                thread.join().map_err(|_| {
                    io::Error::other("fake-qemu supervisor thread panicked")
                })
            })
            .await
            .map_err(|err| io::Error::other(format!("fake-qemu shutdown: {err}")))??;
        }
        Ok(())
    }
}

impl Drop for FakeQemuHandle {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
        // Supervisor exits promptly; the thread is detached here because
        // Drop cannot await.
    }
}

/// A `Clone` view of the fake's state: recorded events, the exit watch and
/// a kill switch. Lets a test assert on QMP/mux activity and force the
/// "process" dead while a [`vb_workerd::child::QemuProcess`] wrapper owns
/// the real handle.
#[derive(Clone)]
pub struct FakeQemuProbe {
    shared: Arc<supervisor::Shared>,
    exit_rx: watch::Receiver<Option<FakeExit>>,
    shutdown_tx: watch::Sender<bool>,
}

impl FakeQemuProbe {
    /// All recorded events, in order.
    #[must_use]
    pub fn events(&self) -> Vec<FakeEvent> {
        self.shared.snapshot()
    }

    /// The QMP command names seen, in order.
    #[must_use]
    pub fn qmp_commands(&self) -> Vec<String> {
        self.events()
            .into_iter()
            .filter_map(|event| match event {
                FakeEvent::QmpCommand(cmd) => Some(cmd),
                _ => None,
            })
            .collect()
    }

    /// The mux stream targets opened toward the fake guest, in order.
    #[must_use]
    pub fn mux_targets(&self) -> Vec<String> {
        self.events()
            .into_iter()
            .filter_map(|event| match event {
                FakeEvent::MuxStreamOpened(target) => Some(target),
                _ => None,
            })
            .collect()
    }

    /// The recorded exit, if the fake has exited.
    #[must_use]
    pub fn exit(&self) -> Option<FakeExit> {
        *self.exit_rx.borrow()
    }

    /// Wait up to `timeout` for the fake to exit; `None` on timeout.
    pub async fn wait_for_exit(&self, timeout: Duration) -> Option<FakeExit> {
        let mut rx = self.exit_rx.clone();
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(exit) = *rx.borrow_and_update() {
                return Some(exit);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            if tokio::time::timeout(remaining, rx.changed()).await.is_err() {
                return None;
            }
        }
    }

    /// Force the fake to stop now (supervisor tears down sessions and
    /// removes sockets; no exit is recorded — the caller synthesizes one,
    /// mirroring a kill).
    pub fn kill(&self) {
        let _ = self.shutdown_tx.send(true);
    }
}
