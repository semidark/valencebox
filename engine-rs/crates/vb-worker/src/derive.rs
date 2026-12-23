// Derived VM state machine — exact port of `sandbox/src/core/state.ts`
// (`deriveState`, `stateLine`, `isWorkerState`, `isTerminalState`).
//
// State is *derived at read time* from injected observations (worker pid
// liveness, QEMU liveness, socket reachability, the parsed `last-exit` hint,
// the boot marker) — never stored authoritatively (design
// "Directory-as-truth": nothing can drift after a crash). Contracts STATE-03
// and CD-11: the pure derivation prioritizes supplied live facts; production
// discovery (`Registry.status()` supplying `qemuAlive: false`) is a separate
// concern this module must not invent.

use alloc::string::{String, ToString};
use alloc::format;

use vb_model::domain::{FailureKind, StopReason, VmState};
use vb_model::dto::last_exit::LastExit;
use vb_model::json::json_number;

/// Raw observations a caller gathers before calling [`derive_state`]
/// (mirror of `state.ts` `StateInputs`).
///
/// `hello_observed` / `stop_in_progress` are worker-reported facts known only
/// via `vm.get`; `None` means unknown, which the derivation treats as
/// "not yet running" (TS `undefined` is falsy).
#[derive(Clone, Debug, Default)]
pub struct StateInputs {
    /// Worker pidfile pid is alive (or `worker.sock` connect proved a live worker).
    pub worker_alive: bool,
    /// A live QEMU process carrying this VM's identity exists.
    pub qemu_alive: bool,
    /// `worker.sock` accepted a connection (control plane reachable).
    pub socket_reachable: bool,
    /// Worker reported the guest's mux HELLO (only known via `vm.get`).
    pub hello_observed: Option<bool>,
    /// Worker reported its stop sequence in progress (only known via `vm.get`).
    pub stop_in_progress: Option<bool>,
    /// Parsed `state/last-exit` hint; reconcile may overwrite it.
    pub last_exit: Option<LastExit>,
    /// `boot-generation` marker is `never`: created but never booted.
    pub never_started: bool,
}

/// Derived status: the state enum plus the reason/failure detail
/// (mirror of `state.ts` `VmStatus`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VmStatus {
    pub state: VmState,
    /// Present for `stopped`.
    pub reason: Option<StopReason>,
    /// Present for `failed`.
    pub failure: Option<FailureKind>,
    /// QEMU exit code for `failed` with `qemu-exit`.
    pub exit_code: Option<f64>,
}

impl VmStatus {
    /// Construct a bare state status (no reason/failure detail).
    pub fn bare(state: VmState) -> VmStatus {
        VmStatus {
            state,
            reason: None,
            failure: None,
            exit_code: None,
        }
    }
}

/// Derive the VM state from the observation inputs — exact precedence port of
/// `state.ts` `deriveState`:
///
/// 1. worker-side facts win while the worker is alive (it owns the truth):
///    `stopInProgress` → `stopping`; else `socketReachable && helloObserved
///    && qemuAlive` → `running`; else `starting`;
/// 2. no worker: a live QEMU → `orphaned` even if a stale last-exit exists
///    (reconcile reaps it and rewrites the reason);
/// 3. never started (BOOT_NEVER marker) with no hint → plain `stopped`
///    (nothing ever ran, so no crash reason applies);
/// 4. a recorded failure outranks a recorded stop;
/// 5. with no hint at all, a dead worker with no exit record is
///    `stopped(worker-crash)` — the honest worst case for a worker that died
///    mid-write (fail-closed).
pub fn derive_state(inputs: &StateInputs) -> VmStatus {
    if inputs.worker_alive {
        if inputs.stop_in_progress == Some(true) {
            return VmStatus::bare(VmState::Stopping);
        }
        if inputs.socket_reachable && inputs.hello_observed == Some(true) && inputs.qemu_alive {
            return VmStatus::bare(VmState::Running);
        }
        return VmStatus::bare(VmState::Starting);
    }
    if inputs.qemu_alive {
        return VmStatus::bare(VmState::Orphaned);
    }
    let last = inputs.last_exit.as_ref();
    if inputs.never_started && last.is_none() {
        return VmStatus::bare(VmState::Stopped);
    }
    if let Some(LastExit::Failed {
        failure,
        exit_code,
        ..
    }) = last
    {
        return VmStatus {
            state: VmState::Failed,
            reason: None,
            failure: Some(*failure),
            exit_code: *exit_code,
        };
    }
    if let Some(LastExit::Stopped { reason, .. }) = last {
        return VmStatus {
            state: VmState::Stopped,
            reason: Some(*reason),
            failure: None,
            exit_code: None,
        };
    }
    VmStatus {
        state: VmState::Stopped,
        reason: Some(StopReason::WorkerCrash),
        failure: None,
        exit_code: None,
    }
}

/// One-line state rendering shared by `vb` and the Electron UI — exact port
/// of `state.ts` `stateLine`:
///   - `stopped(<reason>)` when stopped with a reason;
///   - `failed(<failure>[ code=<exitCode>])` when failed (failure renders
///     `unknown` when absent);
///   - otherwise the bare state name.
///
/// Exit codes render through [`json_number`], the same f64→string rendering
/// the vb-model wire layer uses; for the integral exit codes production
/// records this matches the TS template-literal rendering.
pub fn state_line(status: &VmStatus) -> String {
    if status.state == VmState::Stopped {
        if let Some(reason) = status.reason {
            return format!("stopped({})", reason.as_str());
        }
    }
    if status.state == VmState::Failed {
        let failure = status
            .failure
            .map_or("unknown", |f| f.as_str());
        match status.exit_code {
            Some(code) => return format!("failed({failure} code={})", json_number(code)),
            None => return format!("failed({failure})"),
        }
    }
    status.state.as_str().to_string()
}

/// States in which a worker process is expected to be alive (`state.ts`
/// `isWorkerState`).
pub fn is_worker_state(state: VmState) -> bool {
    matches!(state, VmState::Starting | VmState::Running | VmState::Stopping)
}

/// True when the VM holds no live processes (safe to rebuild/destroy without
/// stop — `state.ts` `isTerminalState`).
pub fn is_terminal_state(state: VmState) -> bool {
    matches!(state, VmState::Stopped | VmState::Failed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inputs() -> StateInputs {
        StateInputs::default()
    }

    #[test]
    fn worker_alive_precedence() {
        // stopping wins over everything worker-side.
        let mut i = inputs();
        i.worker_alive = true;
        i.stop_in_progress = Some(true);
        i.socket_reachable = true;
        i.hello_observed = Some(true);
        i.qemu_alive = true;
        assert_eq!(derive_state(&i).state, VmState::Stopping);

        // running needs all three worker-side facts.
        let mut i = inputs();
        i.worker_alive = true;
        i.socket_reachable = true;
        i.hello_observed = Some(true);
        i.qemu_alive = true;
        assert_eq!(derive_state(&i).state, VmState::Running);

        // each missing fact degrades to starting.
        for (socket, hello, qemu) in [
            (false, Some(true), true),
            (true, Some(false), true),
            (true, Some(true), false),
            (true, None, true),
        ] {
            let mut i = inputs();
            i.worker_alive = true;
            i.socket_reachable = socket;
            i.hello_observed = hello;
            i.qemu_alive = qemu;
            assert_eq!(derive_state(&i).state, VmState::Starting);
        }
    }

    #[test]
    fn orphaned_beats_stale_hints() {
        let mut i = inputs();
        i.qemu_alive = true;
        i.last_exit = Some(LastExit::Failed {
            failure: FailureKind::QemuExit,
            exit_code: Some(137.0),
            at: "2026-01-01T00:00:00.000Z".to_string(),
        });
        let s = derive_state(&i);
        assert_eq!(s.state, VmState::Orphaned);
        assert_eq!(s.failure, None);
    }

    #[test]
    fn never_started_plain_stopped() {
        let mut i = inputs();
        i.never_started = true;
        let s = derive_state(&i);
        assert_eq!(s.state, VmState::Stopped);
        assert_eq!(s.reason, None);
        assert_eq!(state_line(&s), "stopped");

        // a hint outranks the never-started marker.
        let mut i = inputs();
        i.never_started = true;
        i.last_exit = Some(LastExit::Stopped {
            reason: StopReason::UserStop,
            at: "x".to_string(),
        });
        assert_eq!(derive_state(&i).reason, Some(StopReason::UserStop));
    }

    #[test]
    fn hint_precedence_and_worker_crash_fallback() {
        let mut i = inputs();
        i.last_exit = Some(LastExit::Failed {
            failure: FailureKind::BootTimeout,
            exit_code: None,
            at: "x".to_string(),
        });
        let s = derive_state(&i);
        assert_eq!(s.state, VmState::Failed);
        assert_eq!(s.failure, Some(FailureKind::BootTimeout));
        assert_eq!(state_line(&s), "failed(boot-timeout)");

        let mut i = inputs();
        i.last_exit = Some(LastExit::Stopped {
            reason: StopReason::GraceTimeout,
            at: "x".to_string(),
        });
        let s = derive_state(&i);
        assert_eq!(s.state, VmState::Stopped);
        assert_eq!(state_line(&s), "stopped(grace-timeout)");

        // no hint at all → worker-crash (fail-closed worst case).
        let s = derive_state(&inputs());
        assert_eq!(s.state, VmState::Stopped);
        assert_eq!(s.reason, Some(StopReason::WorkerCrash));
        assert_eq!(state_line(&s), "stopped(worker-crash)");
    }

    #[test]
    fn state_line_failed_variants() {
        let s = VmStatus {
            state: VmState::Failed,
            reason: None,
            failure: Some(FailureKind::QemuExit),
            exit_code: Some(137.0),
        };
        assert_eq!(state_line(&s), "failed(qemu-exit code=137)");
        let s = VmStatus {
            state: VmState::Failed,
            reason: None,
            failure: None,
            exit_code: None,
        };
        assert_eq!(state_line(&s), "failed(unknown)");
        assert_eq!(state_line(&VmStatus::bare(VmState::Running)), "running");
        assert_eq!(state_line(&VmStatus::bare(VmState::Stopping)), "stopping");
        assert_eq!(state_line(&VmStatus::bare(VmState::Orphaned)), "orphaned");
        assert_eq!(state_line(&VmStatus::bare(VmState::Starting)), "starting");
    }

    #[test]
    fn worker_and_terminal_state_tables() {
        for s in [
            VmState::Starting,
            VmState::Running,
            VmState::Stopping,
        ] {
            assert!(is_worker_state(s));
            assert!(!is_terminal_state(s));
        }
        for s in [VmState::Stopped, VmState::Failed] {
            assert!(is_terminal_state(s));
            assert!(!is_worker_state(s));
        }
        assert!(!is_worker_state(VmState::Orphaned));
        assert!(!is_terminal_state(VmState::Orphaned));
    }
}