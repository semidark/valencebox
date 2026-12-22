//! Golden-table tests for pure state derivation (state.ts deriveState /
//! stateLine / isWorkerState / isTerminalState). The table mirrors the design
//! state table in `sandbox/src/core/state.ts`.

use vb_model::dto::last_exit::LastExit;
use vb_model::domain::{FailureKind, StopReason, VmState};
use vb_transform::state::{derive_state, is_terminal_state, is_worker_state, state_line, StateInputs, VmStatus};

fn inputs() -> StateInputs<'static> {
    StateInputs {
        worker_alive: false,
        qemu_alive: false,
        socket_reachable: false,
        hello_observed: false,
        stop_in_progress: false,
        last_exit: None,
        never_started: false,
    }
}

fn stopped(reason: StopReason) -> LastExit {
    LastExit::Stopped {
        reason,
        at: "2024-01-01T00:00:00Z".into(),
    }
}

fn failed(failure: FailureKind, exit_code: Option<f64>) -> LastExit {
    LastExit::Failed {
        failure,
        exit_code,
        at: "2024-01-01T00:00:00Z".into(),
    }
}

#[test]
fn derive_state_table() {
    // worker alive, no HELLO yet => starting
    let mut i = inputs();
    i.worker_alive = true;
    assert_eq!(derive_state(i.clone()).state, VmState::Starting);

    // worker alive + QEMU alive + HELLO + socket reachable => running
    let mut i = inputs();
    i.worker_alive = true;
    i.qemu_alive = true;
    i.socket_reachable = true;
    i.hello_observed = true;
    assert_eq!(derive_state(i.clone()).state, VmState::Running);

    // worker alive + stop in progress => stopping (wins over running)
    let mut i = inputs();
    i.worker_alive = true;
    i.qemu_alive = true;
    i.socket_reachable = true;
    i.hello_observed = true;
    i.stop_in_progress = true;
    assert_eq!(derive_state(i.clone()).state, VmState::Stopping);

    // QEMU alive, worker dead => orphaned (even with a stale last-exit)
    let stale = stopped(StopReason::UserStop);
    let mut i = inputs();
    i.qemu_alive = true;
    i.last_exit = Some(&stale);
    assert_eq!(derive_state(i).state, VmState::Orphaned);

    // created, never booted, no hint => plain stopped
    let mut i = inputs();
    i.never_started = true;
    let s = derive_state(i);
    assert_eq!(s.state, VmState::Stopped);
    assert_eq!(s.reason, None);

    // recorded failure outranks recorded stop
    let failure_exit = failed(FailureKind::QemuExit, Some(3.0));
    let mut i = inputs();
    i.last_exit = Some(&failure_exit);
    let s = derive_state(i);
    assert_eq!(s.state, VmState::Failed);
    assert_eq!(s.failure, Some(FailureKind::QemuExit));
    assert_eq!(s.exit_code, Some(3.0));

    // recorded stop => stopped(reason)
    let stop_exit = stopped(StopReason::HostShutdown);
    let mut i = inputs();
    i.last_exit = Some(&stop_exit);
    let s = derive_state(i);
    assert_eq!(s.state, VmState::Stopped);
    assert_eq!(s.reason, Some(StopReason::HostShutdown));

    // no hint at all, dead worker => stopped(worker-crash)
    let s = derive_state(inputs());
    assert_eq!(s.state, VmState::Stopped);
    assert_eq!(s.reason, Some(StopReason::WorkerCrash));
}

#[test]
fn state_line_golden() {
    let stopped = VmStatus {
        state: VmState::Stopped,
        reason: Some(StopReason::GraceTimeout),
        failure: None,
        exit_code: None,
    };
    assert_eq!(state_line(&stopped), "stopped(grace-timeout)");

    let plain = VmStatus {
        state: VmState::Stopped,
        reason: None,
        failure: None,
        exit_code: None,
    };
    assert_eq!(state_line(&plain), "stopped");

    let failed = VmStatus {
        state: VmState::Failed,
        reason: None,
        failure: Some(FailureKind::QemuExit),
        exit_code: Some(1.0),
    };
    assert_eq!(state_line(&failed), "failed(qemu-exit code=1)");

    let failed_no_code = VmStatus {
        state: VmState::Failed,
        reason: None,
        failure: Some(FailureKind::ConfigError),
        exit_code: None,
    };
    assert_eq!(state_line(&failed_no_code), "failed(config-error)");

    let failed_unknown = VmStatus {
        state: VmState::Failed,
        reason: None,
        failure: None,
        exit_code: None,
    };
    assert_eq!(state_line(&failed_unknown), "failed(unknown)");

    assert_eq!(
        state_line(&VmStatus {
            state: VmState::Running,
            reason: None,
            failure: None,
            exit_code: None,
        }),
        "running"
    );
    assert_eq!(
        state_line(&VmStatus {
            state: VmState::Orphaned,
            reason: None,
            failure: None,
            exit_code: None,
        }),
        "orphaned"
    );
}

#[test]
fn worker_and_terminal_state_predicates() {
    assert!(is_worker_state(VmState::Starting));
    assert!(is_worker_state(VmState::Running));
    assert!(is_worker_state(VmState::Stopping));
    assert!(!is_worker_state(VmState::Stopped));
    assert!(!is_worker_state(VmState::Failed));
    assert!(!is_worker_state(VmState::Orphaned));

    assert!(is_terminal_state(VmState::Stopped));
    assert!(is_terminal_state(VmState::Failed));
    assert!(!is_terminal_state(VmState::Orphaned));
    assert!(!is_terminal_state(VmState::Running));
}
