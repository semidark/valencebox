//! Pure VM state derivation — `state.ts` `deriveState` / `stateLine` /
//! `isWorkerState` / `isTerminalState`.

use vb_model::domain::{FailureKind, StopReason, VmState};
use vb_model::dto::last_exit::LastExit;
use vb_model::json::json_number;

/// Raw observations gathered by a caller before deriving state (`state.ts`
/// `StateInputs`). Production probe/discovery is separate (STATE-03); this is
/// the pure, deterministic decision over supplied facts.
#[derive(Clone, Debug)]
pub struct StateInputs<'a> {
    pub worker_alive: bool,
    pub qemu_alive: bool,
    pub socket_reachable: bool,
    /// Worker observed the guest's mux HELLO (unknown ⇒ false, matching how
    /// `undefined` is falsy in the TS precedence chain).
    pub hello_observed: bool,
    /// Worker reports its stop sequence in progress (unknown ⇒ false).
    pub stop_in_progress: bool,
    /// Parsed `state/last-exit` hint.
    pub last_exit: Option<&'a LastExit>,
    /// `boot-generation` marker is `never`: created but never booted.
    pub never_started: bool,
}

/// Derived status: state plus reason/failure/exit detail (`state.ts`
/// `VmStatus`).
#[derive(Clone, Debug, PartialEq)]
pub struct VmStatus {
    pub state: VmState,
    pub reason: Option<StopReason>,
    pub failure: Option<FailureKind>,
    pub exit_code: Option<f64>,
}

impl VmStatus {
    fn plain(state: VmState) -> VmStatus {
        VmStatus {
            state,
            reason: None,
            failure: None,
            exit_code: None,
        }
    }
}

/// Pure state derivation mirroring `state.ts` `deriveState` precedence:
///   - worker-side facts win while the worker is alive;
///   - a live QEMU without a worker is `orphaned`;
///   - with no live processes, a recorded failure outranks a recorded stop;
///   - a created-but-never-booted VM with no hint is plain `stopped`;
///   - with no hint at all, a dead worker is `stopped(worker-crash)`.
pub fn derive_state(inputs: StateInputs) -> VmStatus {
    if inputs.worker_alive {
        if inputs.stop_in_progress {
            return VmStatus::plain(VmState::Stopping);
        }
        if inputs.socket_reachable && inputs.hello_observed && inputs.qemu_alive {
            return VmStatus::plain(VmState::Running);
        }
        return VmStatus::plain(VmState::Starting);
    }
    if inputs.qemu_alive {
        return VmStatus::plain(VmState::Orphaned);
    }
    if inputs.never_started && inputs.last_exit.is_none() {
        return VmStatus::plain(VmState::Stopped);
    }
    if let Some(LastExit::Failed {
        failure,
        exit_code,
        ..
    }) = inputs.last_exit
    {
        return VmStatus {
            state: VmState::Failed,
            reason: None,
            failure: Some(*failure),
            exit_code: *exit_code,
        };
    }
    if let Some(LastExit::Stopped { reason, .. }) = inputs.last_exit {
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

/// One-line state rendering shared by `vb` and the UI (`state.ts` `stateLine`).
pub fn state_line(s: &VmStatus) -> String {
    match s.state {
        VmState::Stopped => match s.reason {
            Some(r) => format!("stopped({})", r.as_str()),
            None => String::from("stopped"),
        },
        VmState::Failed => {
            let failure = s.failure.map(|f| f.as_str()).unwrap_or("unknown");
            let mut out = format!("failed({failure}");
            if let Some(ec) = s.exit_code {
                out.push_str(&format!(" code={}", json_number(ec)));
            }
            out.push(')');
            out
        }
        _ => String::from(s.state.as_str()),
    }
}

/// States in which a worker is expected to be alive.
pub fn is_worker_state(state: VmState) -> bool {
    matches!(
        state,
        VmState::Starting | VmState::Running | VmState::Stopping
    )
}

/// True when the VM holds no live processes (safe to rebuild/destroy).
pub fn is_terminal_state(state: VmState) -> bool {
    matches!(state, VmState::Stopped | VmState::Failed)
}
