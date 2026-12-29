// VmInstance phase/classification model — deterministic port of the
// deterministic parts of `sandbox/src/core/vm-instance.ts` (`VmInstance`).
//
// Contracts BOOT-02 (boot readiness needs guest mux HELLO and serial login,
// in either order), CD-08 (post-spawn non-QEMU failures bucket as
// boot-timeout), CD-13 (stop is idempotent, bounded, cached once).
//
// This models the *phase machine and the classification rules* only. The
// QEMU child aggregate, mux wiring, share/proxy/forward teardown and the
// staged shutdown coordinator are the other modules' concerns (the stage
// list itself is `crate::shutdown::vm_stop_shape`); nothing here spawns
// processes, opens sockets, or reads the clock. Milestones and exit facts
// are injected observations (`mark_*` calls, `observe_exit`), not I/O.
//
// Phase table (vm-instance.ts `Phase` union + `phaseName`):
//
//   | phase     | meaning                                                    |
//   |-----------|------------------------------------------------------------|
//   | new       | created; `start()` is the only legal transition            |
//   | starting  | booting: pre-spawn setup → spawn → QMP → HELLO+login      |
//   | running   | boot complete (BOOT-02 both facts) — `start()` succeeded   |
//   | stopping  | `stop()` in progress; unsubscribe from unrequested-exit    |
//   | stopped   | stop finished; `lastReason` cached (CD-13 idempotence)     |
//   | failed    | `fail()` ran; stop() short-circuits to `user-stop`         |

use alloc::format;
use alloc::string::{String, ToString};

use vb_model::domain::{FailureKind, StopReason};

use crate::shutdown::classify_stop_reason;

/// The `start()` guard failure (`vm-instance.ts:248`: "already <phase>").
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartRejected {
    /// The phase that refused the start.
    pub phase: Phase,
}

/// The `complete_boot` guard failure (boot cannot complete before HELLO +
/// login — BOOT-02 — or from a non-starting phase).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BootIncomplete {
    pub phase: Phase,
    pub spawned: bool,
    pub boot_ready: bool,
}

/// Instance phase (`vm-instance.ts` `Phase` union). `as_str` matches
/// `phaseName`, which worker-main.ts compares against `"new"` for the
/// `vm.start` guard.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Phase {
    New,
    Starting,
    Running,
    Stopping,
    Stopped,
    Failed,
}

impl Phase {
    pub const ALL: [Phase; 6] = [
        Phase::New,
        Phase::Starting,
        Phase::Running,
        Phase::Stopping,
        Phase::Stopped,
        Phase::Failed,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Phase::New => "new",
            Phase::Starting => "starting",
            Phase::Running => "running",
            Phase::Stopping => "stopping",
            Phase::Stopped => "stopped",
            Phase::Failed => "failed",
        }
    }
}

/// Named boot milestones (`vm-instance.ts` `BootMilestones` keys; recorded in
/// arrival order — the model keeps a set, making the two boot-readiness facts
/// order-independent exactly like the TS `waitSerial`/`awaitMuxHello` race).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Milestone {
    Spawn,
    Qmp,
    Login,
    MuxHello,
    SyncActive,
}

/// Set of reached milestones. Reaching one twice is a no-op.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BootMilestones {
    pub spawn: bool,
    pub qmp: bool,
    pub login: bool,
    pub mux_hello: bool,
    pub sync_active: bool,
}

impl BootMilestones {
    pub fn reach(&mut self, m: Milestone) {
        match m {
            Milestone::Spawn => self.spawn = true,
            Milestone::Qmp => self.qmp = true,
            Milestone::Login => self.login = true,
            Milestone::MuxHello => self.mux_hello = true,
            Milestone::SyncActive => self.sync_active = true,
        }
    }

    pub fn reached(&self, m: Milestone) -> bool {
        match m {
            Milestone::Spawn => self.spawn,
            Milestone::Qmp => self.qmp,
            Milestone::Login => self.login,
            Milestone::MuxHello => self.mux_hello,
            Milestone::SyncActive => self.sync_active,
        }
    }
}

/// A QEMU exit observation (`vm-instance.ts` `qemuExit`:
/// `{ code, signal }` from the QemuProcess exit event). Presence is the
/// load-bearing fact for failure classification; code/signal only feed the
/// diagnostic message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QemuExitInfo {
    /// Exit code (`null` when killed by a signal).
    pub code: Option<i64>,
    /// Signal name (`NodeJS.Signals`), when killed.
    pub signal: Option<&'static str>,
}

impl QemuExitInfo {
    /// The `failureFor` message shape: `qemu exited unexpectedly (code X,
    /// signal Y)` with `?`/`none` for the missing fields.
    pub fn message(&self) -> String {
        let code = match self.code {
            Some(c) => c.to_string(),
            None => "?".to_string(),
        };
        let signal = self.signal.unwrap_or("none");
        format!("qemu exited unexpectedly (code {code}, signal {signal})")
    }
}

/// The deterministic part of `VmInstance`: phase, milestones, and the flags
/// that decide whether an unrequested QEMU exit fails the instance.
///
/// State is mutated by the injected observations; the instance never performs
/// I/O or timing itself (CD-13 cancellation and the stage schedule live in
/// `crate::shutdown`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Instance {
    pub phase: Phase,
    pub milestones: BootMilestones,
    /// `start()` pre-spawn setup passed and QEMU was spawned (`spawned`).
    pub spawned: bool,
    /// Stop sequence in progress (`stopInProgress`).
    pub stop_in_progress: bool,
    /// Stop-grace kill was requested (`killRequested`).
    pub kill_requested: bool,
    /// The unrequested QEMU exit observation, once recorded.
    pub unrequested_exit: Option<QemuExitInfo>,
    /// Cached result of the first completed stop (`lastReason`) — CD-13
    /// idempotence: repeated `stop()` returns the same reason without
    /// re-running cleanup.
    last_stop_reason: Option<StopReason>,
}

impl Default for Instance {
    fn default() -> Instance {
        Instance::new()
    }
}

impl Instance {
    pub fn new() -> Instance {
        Instance {
            phase: Phase::New,
            milestones: BootMilestones::default(),
            spawned: false,
            stop_in_progress: false,
            kill_requested: false,
            unrequested_exit: None,
            last_stop_reason: None,
        }
    }

    /// `start()` mirror (`vm-instance.ts:247-249`): only `new` may start;
    /// anything else is the "already <phase>" rejection surfaced as
    /// `method-error` by the RPC layer.
    pub fn start(&mut self) -> Result<(), StartRejected> {
        if self.phase != Phase::New {
            return Err(StartRejected { phase: self.phase });
        }
        self.phase = Phase::Starting;
        Ok(())
    }

    /// Reach a milestone (`mark()`). `Spawn` additionally flips `spawned`,
    /// mirroring `this.mark("spawn"); this.spawned = true`.
    pub fn mark(&mut self, m: Milestone) {
        if m == Milestone::Spawn {
            self.spawned = true;
        }
        self.milestones.reach(m);
    }

    /// The boot-readiness check (BOOT-02): both the guest mux HELLO and the
    /// serial login must be observed, in *either* order (the TS races the two
    /// waits; the milestone set has no order).
    pub fn boot_ready(&self) -> bool {
        self.milestones.reached(Milestone::MuxHello) && self.milestones.reached(Milestone::Login)
    }

    /// The `start()` success path: once the waits complete and no QEMU exit
    /// aborted them (`vm-instance.ts:354-356`), the phase moves to `running`.
    pub fn complete_boot(&mut self) -> Result<(), BootIncomplete> {
        if self.phase != Phase::Starting || !self.spawned || !self.boot_ready() {
            return Err(BootIncomplete {
                phase: self.phase,
                spawned: self.spawned,
                boot_ready: self.boot_ready(),
            });
        }
        self.phase = Phase::Running;
        Ok(())
    }

    /// The QemuProcess `exit` event handler (`vm-instance.ts:371-378`):
    /// record the unrequested exit; if the instance is not mid-stop, not
    /// marked killed, and not already failed, fail it with `qemu-exit`.
    /// Returns the failure kind when the instance transitioned to `failed`.
    pub fn observe_exit(&mut self, exit: &QemuExitInfo) -> Option<FailureKind> {
        self.unrequested_exit = Some(exit.clone());
        if !self.stop_in_progress && !self.kill_requested && self.phase != Phase::Failed {
            let kind = classify_failure(self.spawned, Some(exit), "");
            self.phase = Phase::Failed;
            return Some(kind);
        }
        None
    }

    /// `stop()` entry mirror (`vm-instance.ts:459-464`), the CD-13 idempotent
    /// gate:
    ///   - `stopped` with a cached reason → that reason, immediately;
    ///   - `failed` → `user-stop` (a failed instance is already torn down);
    ///   - otherwise begin the stop (first call only) and return `Pending`.
    pub fn request_stop(&mut self) -> StopRequest {
        if let Some(reason) = self.last_stop_reason {
            return StopRequest::Resolved(reason);
        }
        if self.phase == Phase::Failed {
            let reason = StopReason::UserStop;
            self.last_stop_reason = Some(reason);
            return StopRequest::Resolved(reason);
        }
        if self.stop_in_progress || self.phase == Phase::Stopping {
            // Second call while the first stop is running: never re-runs
            // cleanup (the TS returns the shared stopPromise).
            return StopRequest::Pending;
        }
        self.stop_in_progress = true;
        self.phase = Phase::Stopping;
        StopRequest::Pending
    }

    /// After the staged shutdown run completes (`vm-instance.ts:536-543`):
    /// classify the stop reason, persist the phase/reason, and cache it for
    /// idempotence.
    pub fn finish_stop(&mut self, was_running: bool, killed: bool) -> StopReason {
        let reason = classify_stop_reason(was_running, killed);
        self.last_stop_reason = Some(reason);
        self.stop_in_progress = false;
        self.phase = Phase::Stopped;
        reason
    }

    /// Apply the `fail()` classification directly (the `start()` catch path
    /// and the teardown path both end in `failed`).
    pub fn fail(&mut self, spawned: bool, unrequested_exit: Option<&QemuExitInfo>, message: &str) -> FailureKind {
        let kind = classify_failure(spawned, unrequested_exit, message);
        self.spawned = spawned;
        self.phase = Phase::Failed;
        kind
    }
}

/// The idempotent `stop()` entry result (CD-13).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopRequest {
    /// A previous stop already produced this reason; return it now.
    Resolved(StopReason),
    /// No cached result: the first stop is running (or was already running);
    /// the caller awaits completion and receives the reason via `finish_stop`.
    Pending,
}

/// Failure classification — exact port of `vm-instance.ts:436-446` (`fail`):
///
///   | condition                                     | failure        |
///   |-----------------------------------------------|----------------|
///   | unrequested QEMU exit recorded                | `qemu-exit`    |
///   | no QEMU exit and never spawned               | `config-error` |
///   | message matches /timeout|timed out/i          | `boot-timeout` |
///   | spawned but boot never completed (no exit)   | `boot-timeout` |
///
/// The last row is CD-08: non-QEMU post-spawn failures bucket as
/// `boot-timeout` (the persisted category is preserved even though the
/// internal cause may differ).
pub fn classify_failure(
    spawned: bool,
    unrequested_exit: Option<&QemuExitInfo>,
    message: &str,
) -> FailureKind {
    if unrequested_exit.is_some() {
        return FailureKind::QemuExit;
    }
    if !spawned {
        return FailureKind::ConfigError;
    }
    let lower = message.to_ascii_lowercase();
    if lower.contains("timeout") || lower.contains("timed out") {
        return FailureKind::BootTimeout;
    }
    FailureKind::BootTimeout
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phase_names_match_oracle() {
        for (phase, name) in [
            (Phase::New, "new"),
            (Phase::Starting, "starting"),
            (Phase::Running, "running"),
            (Phase::Stopping, "stopping"),
            (Phase::Stopped, "stopped"),
            (Phase::Failed, "failed"),
        ] {
            assert_eq!(phase.as_str(), name);
        }
        assert_eq!(Phase::ALL.len(), 6);
    }

    #[test]
    fn start_guard_only_accepts_new() {
        let mut i = Instance::new();
        assert!(i.start().is_ok());
        // Second start while 'starting' is the "already <phase>" rejection.
        assert_eq!(i.start().unwrap_err().phase, Phase::Starting);
        i.phase = Phase::Running;
        assert_eq!(i.start().unwrap_err().phase, Phase::Running);
    }

    #[test]
    fn boot_ready_requires_hello_and_login_either_order() {
        // BOOT-02: both orders arrive ready.
        let mut i = Instance::new();
        i.mark(Milestone::MuxHello);
        i.mark(Milestone::Login);
        assert!(i.boot_ready());
        let mut j = Instance::new();
        j.mark(Milestone::Login);
        j.mark(Milestone::MuxHello);
        assert!(j.boot_ready());
        // Neither fact alone is enough.
        let mut k = Instance::new();
        k.mark(Milestone::MuxHello);
        assert!(!k.boot_ready());
        // Milestones are a set: re-reaching is a no-op.
        let mut m = Instance::new();
        m.mark(Milestone::Spawn);
        m.mark(Milestone::Spawn);
        assert!(i.milestones.reached(Milestone::Login));
        assert!(m.milestones.spawn);
        assert!(!m.milestones.reached(Milestone::Login));
    }

    #[test]
    fn complete_boot_requires_starting_spawned_ready() {
        // Not started at all.
        let mut i = Instance::new();
        assert!(i.complete_boot().is_err());
        // Started but the facts are missing.
        i.start().unwrap();
        assert!(i.complete_boot().is_err());
        i.mark(Milestone::Spawn);
        i.mark(Milestone::MuxHello);
        assert!(i.complete_boot().is_err()); // login missing
        i.mark(Milestone::Login);
        assert!(i.complete_boot().is_ok());
        assert_eq!(i.phase, Phase::Running);
        // Already running: complete_boot refuses (start()'s guard pattern).
        assert!(i.complete_boot().is_err());
    }

    #[test]
    fn cd08_failure_classification_table() {
        let exit = QemuExitInfo {
            code: Some(137),
            signal: None,
        };
        // The unrequested exit wins over everything (fail() order).
        assert_eq!(classify_failure(false, Some(&exit), ""), FailureKind::QemuExit);
        assert_eq!(classify_failure(true, Some(&exit), "timeout"), FailureKind::QemuExit);
        // Never spawned: config-error, whatever the message.
        assert_eq!(classify_failure(false, None, "boom"), FailureKind::ConfigError);
        assert_eq!(classify_failure(false, None, "timed out"), FailureKind::ConfigError);
        // Spawned + timeout message → boot-timeout.
        assert_eq!(classify_failure(true, None, "mux HELLO not observed within 240000ms"), FailureKind::BootTimeout);
        assert_eq!(classify_failure(true, None, "Timed Out"), FailureKind::BootTimeout);
        // CD-08: spawned but no exit and no timeout (mux never came up) also
        // buckets as boot-timeout.
        assert_eq!(classify_failure(true, None, "qemu started but something else"), FailureKind::BootTimeout);
    }

    #[test]
    fn observe_exit_fails_only_when_not_stopping() {
        // Running instance, no stop in progress: unrequested exit → failed.
        let mut i = Instance::new();
        i.start().unwrap();
        i.mark(Milestone::Spawn);
        i.mark(Milestone::MuxHello);
        i.mark(Milestone::Login);
        i.complete_boot().unwrap();
        let kind = i.observe_exit(&QemuExitInfo { code: None, signal: Some("KILL") });
        assert_eq!(kind, Some(FailureKind::QemuExit));
        assert_eq!(i.phase, Phase::Failed);
        assert_eq!(i.unrequested_exit.as_ref().unwrap().message(), "qemu exited unexpectedly (code ?, signal KILL)");

        // While stopping, the same exit records the fact but does not fail
        // the instance (the stop path owns the outcome).
        let mut s = Instance::new();
        s.start().unwrap();
        s.mark(Milestone::Spawn);
        s.mark(Milestone::MuxHello);
        s.mark(Milestone::Login);
        s.complete_boot().unwrap();
        s.request_stop();
        assert!(s.stop_in_progress);
        assert_eq!(
            s.observe_exit(&QemuExitInfo { code: Some(0), signal: None }),
            None
        );
        assert_eq!(s.phase, Phase::Stopping);
    }

    #[test]
    fn stop_is_idempotent_and_cached() {
        let mut i = Instance::new();
        i.start().unwrap();
        i.mark(Milestone::Spawn);
        i.mark(Milestone::MuxHello);
        i.mark(Milestone::Login);
        i.complete_boot().unwrap();
        // First stop begins and, once finished, caches the reason (CD-13).
        assert_eq!(i.request_stop(), StopRequest::Pending);
        let reason = i.finish_stop(true, true);
        assert_eq!(reason, StopReason::GraceTimeout);
        assert_eq!(i.phase, Phase::Stopped);
        // Every later stop resolves to the cached reason — no re-run.
        assert_eq!(i.request_stop(), StopRequest::Resolved(StopReason::GraceTimeout));
        assert_eq!(i.last_stop_reason, Some(StopReason::GraceTimeout));

        // A failed instance resolves immediately to user-stop.
        let mut f = Instance::new();
        f.fail(false, None, "config boom");
        assert_eq!(f.request_stop(), StopRequest::Resolved(StopReason::UserStop));
        assert_eq!(f.phase, Phase::Failed);
    }

    #[test]
    fn stop_during_boot_is_a_cancel() {
        // was_running = false → user-stop even when QEMU had to be killed.
        let mut i = Instance::new();
        i.start().unwrap();
        i.request_stop();
        assert_eq!(i.phase, Phase::Stopping);
        let reason = i.finish_stop(false, true);
        assert_eq!(reason, StopReason::UserStop);
    }
}
