// QEMU child lifetime policy — `sandbox/src/core/qemu.ts:150-161`.
//
// The spawn shape differs by platform but the *survival contract* is the
// same (LIFE-01, RS-03):
//
//   - win32: `detached: true` — a non-detached child shares the worker's
//     console job and is killed with it when the worker is force-killed
//     (TerminateProcess). Detached, the QEMU process image keeps the
//     `qemu-system-*` name reconcile's CIM enumeration matches.
//   - POSIX: `detached: false` — current process-group semantics. Worker
//     death does not take QEMU with it (no group kill on worker exit).
//
// In both cases the orphan-reap design **requires QEMU to OUTLIVE a crashed
// worker** so reconcile can find and reap it. There is no universal
// kill-on-drop: the only QEMU kill paths are explicit (`vm-instance.ts`
// `forceStop()` on stop-grace expiry / teardown, or reconcile's SIGKILL),
// each with a named owner (RS-03). "Zero QEMU immediately after crash" is
// NOT a valid universal gate.

use alloc::string::{String, ToString};
use alloc::vec::Vec;
use alloc::format;

/// Platform axis of the spawn shape (`qemu.ts` `process.platform`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Platform {
    /// linux / darwin (and anything not win32): process-group semantics.
    Posix,
    /// win32: detached spawn, named-job independence.
    Win32,
}

/// The spawn shape chosen for the QEMU child.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ChildLifetime {
    /// win32: spawned detached — QEMU does not share the worker's console
    /// job and survives worker force-kill/crash.
    Win32Detached,
    /// POSIX: same process group as the worker (`detached: false`). Worker
    /// death leaves QEMU running; reconcile owns reaping.
    PosixProcessGroup,
}

/// Select the child lifetime for a platform (`qemu.ts:159`
/// `detached: process.platform === "win32"`).
pub fn child_lifetime(platform: Platform) -> ChildLifetime {
    match platform {
        Platform::Win32 => ChildLifetime::Win32Detached,
        Platform::Posix => ChildLifetime::PosixProcessGroup,
    }
}

/// How the worker process ended (injected observation).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WorkerDeathCause {
    /// Crash / unhandled failure — reconcile must still find QEMU.
    Crash,
    /// Ordinary exit (stop sequence completed or start refused).
    NormalExit,
    /// External force-kill of the worker (e.g. `vb destroy --force` SIGTERM
    /// path, OS kill).
    ForceKilled,
}

/// What happened to the QEMU child as a result of an event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QemuFate {
    /// QEMU intentionally survives; reconcile finds and reaps it (or the
    /// next stop path kills it). `reason` names the platform mechanism.
    Survives { reason: String },
    /// QEMU was killed by an explicitly requested force stop.
    KilledByForceStop { owner: String },
}

/// Assess the QEMU fate after a worker death. QEMU ALWAYS survives a worker
/// death on both platforms (LIFE-01): the win32 detached spawn and the POSIX
/// process-group semantics both exist so reconcile can find the orphan.
pub fn on_worker_death(_platform: Platform, cause: WorkerDeathCause) -> QemuFate {
    let reason = match cause {
        WorkerDeathCause::Crash => {
            "orphan-reap design requires QEMU to outlive a crashed worker (qemu.ts:153-158)".to_string()
        }
        WorkerDeathCause::NormalExit => {
            "worker exit never kills QEMU implicitly; only explicit forceStop does (RS-03)".to_string()
        }
        WorkerDeathCause::ForceKilled => {
            "worker force-kill does not take QEMU with it on either platform (win32 detached; POSIX group untouched)".to_string()
        }
    };
    QemuFate::Survives { reason }
}

/// A named QEMU kill record (RS-03: every kill has a named owner and release
/// policy — no fire-and-forget work).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QemuKill {
    /// Who requested the kill: e.g. `"stop-grace-expiry"` (vm-instance
    /// `forceStop`), `"teardown"` (fail path), `"reconcile-sigkill"`
    /// (registry reconcile).
    pub owner: &'static str,
}

/// Deterministic model of the QEMU child's lifetime inside one worker.
///
/// Tracks only the lifecycle facts this crate's invariants need: whether the
/// child exists, and which explicit requests killed it. Worker death is an
/// *observation* that never kills the child; only [`ChildPolicyModel::force_stop`]
/// (the explicit stop/teardown/reconcile path) does.
#[derive(Clone, Debug, Default)]
pub struct ChildPolicyModel {
    /// Whether the QEMU child is currently running.
    pub qemu_running: bool,
    /// The platform the child was spawned for.
    pub platform: Option<Platform>,
    /// Named owners of every kill issued (empty until an explicit kill).
    pub kills: Vec<QemuKill>,
    /// Observations of worker death events (recorded, never fatal to QEMU).
    pub worker_deaths: Vec<WorkerDeathCause>,
}

impl ChildPolicyModel {
    /// Record the spawn (`qemu.ts` spawn path).
    pub fn spawn(&mut self, platform: Platform) {
        self.qemu_running = true;
        self.platform = Some(platform);
    }

    /// Observe a worker death. QEMU is NOT killed by any worker death cause
    /// (LIFE-01): the assessment is recorded for reconcile/stop logic.
    pub fn observe_worker_death(&mut self, cause: WorkerDeathCause) -> QemuFate {
        self.worker_deaths.push(cause);
        let platform = self.platform.unwrap_or(Platform::Posix);
        on_worker_death(platform, cause)
    }

    /// The explicit kill path (`vm-instance.ts` `forceStopNow` /
    /// `vm.forceStop()`, or reconcile's SIGKILL). Idempotent: killing an
    /// already-dead child records nothing.
    pub fn force_stop(&mut self, owner: &'static str) -> Option<QemuFate> {
        if !self.qemu_running {
            return None;
        }
        self.qemu_running = false;
        self.kills.push(QemuKill { owner });
        Some(QemuFate::KilledByForceStop {
            owner: owner.to_string(),
        })
    }

    /// Whether any explicit kill has been issued.
    pub fn killed(&self) -> bool {
        !self.kills.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lifetime_selection() {
        assert_eq!(child_lifetime(Platform::Win32), ChildLifetime::Win32Detached);
        assert_eq!(child_lifetime(Platform::Posix), ChildLifetime::PosixProcessGroup);
    }

    #[test]
    fn worker_death_never_kills_qemu() {
        for platform in [Platform::Win32, Platform::Posix] {
            for cause in [
                WorkerDeathCause::Crash,
                WorkerDeathCause::NormalExit,
                WorkerDeathCause::ForceKilled,
            ] {
                let fate = on_worker_death(platform, cause);
                assert!(matches!(fate, QemuFate::Survives { .. }));
            }
        }
    }

    #[test]
    fn policy_model_survival_and_named_kills() {
        let mut m = ChildPolicyModel::default();
        m.spawn(Platform::Win32);
        assert!(m.qemu_running);

        // Worker crash: QEMU survives, no kill recorded.
        let fate = m.observe_worker_death(WorkerDeathCause::Crash);
        assert!(matches!(fate, QemuFate::Survives { .. }));
        assert!(m.qemu_running);
        assert!(!m.killed());

        // Explicit force stop kills with a named owner, once.
        let fate = m.force_stop("stop-grace-expiry");
        assert!(matches!(fate, Some(QemuFate::KilledByForceStop { .. })));
        assert!(!m.qemu_running);
        assert!(m.killed());

        // Second force stop on a dead child is a no-op (idempotent).
        assert!(m.force_stop("again").is_none());
        assert_eq!(m.kills.len(), 1);
    }

    #[test]
    fn posix_survival_matches_win32_contract() {
        let mut m = ChildPolicyModel::default();
        m.spawn(Platform::Posix);
        // LIFE-01: the survival assertion is platform-independent — the
        // difference is only the spawn shape (detached vs group).
        assert!(matches!(
            m.observe_worker_death(WorkerDeathCause::ForceKilled),
            QemuFate::Survives { .. }
        ));
        assert!(m.qemu_running);
    }
}