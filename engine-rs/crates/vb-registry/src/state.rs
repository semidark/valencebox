// Derived VM state machine (design item 23) — pure port of
// `sandbox/src/core/state.ts` (`deriveState`, `stateLine`, `isWorkerState`,
// `isTerminalState`).
//
// State is **derived at read time** from worker pid liveness, nonce-matched
// QEMU liveness, worker-socket reachability, and the recorded `state/last-exit`
// hint — never stored authoritatively, so nothing can drift after a crash
// ("directory-as-truth": no authoritative runtime state).
//
// The worker-reported facts (`helloObserved`, `stopInProgress`) come from the
// `vm.get` RPC: HELLO-observed and stop-in-progress are worker-side facts a
// client probe cannot derive alone. When the socket is unreachable they are
// simply unknown, which the derivation treats as "not yet running".
//
// The `LastExit` wire codec (`formatLastExit`/`parseLastExit`, CD-06 tolerance)
// already lives in `vb-model::dto::last_exit` and is re-exported here so the
// registry surface is one-stop; this module adds only the derivation table and
// the one-line rendering.

use alloc::format;
use alloc::string::{String, ToString};

use vb_model::domain::{FailureKind, StopReason, VmState};
use vb_model::json::json_number;

pub use vb_model::dto::last_exit::{format_last_exit, parse_last_exit, LastExit};

/// Raw observations a caller gathers before calling [`derive_state`].
///
/// Mirrors the TS `StateInputs` interface. The TS optional booleans
/// (`helloObserved`/`stopInProgress`/`neverStarted`) collapse to plain `bool`
/// here: every use site in `deriveState` is a truthiness check, so `false`
/// and "unknown" behave identically (TS: `undefined` is falsy).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StateInputs {
    /// Worker pidfile pid is alive (or `worker.sock` connect proved a live worker).
    pub worker_alive: bool,
    /// A live QEMU process carrying this VM's identity nonce exists.
    pub qemu_alive: bool,
    /// `worker.sock` accepted a connection (control plane reachable).
    pub socket_reachable: bool,
    /// Worker reported the guest's mux HELLO (only known via `vm.get`).
    pub hello_observed: bool,
    /// Worker reported its stop sequence in progress (only known via `vm.get`).
    pub stop_in_progress: bool,
    /// Parsed `state/last-exit` hint; reconcile may overwrite it.
    pub last_exit: Option<LastExit>,
    /// `boot-generation` marker is `never`: the VM was created but never booted.
    pub never_started: bool,
}

/// Derived status: the state enum plus the reason/failure detail.
///
/// Mirrors the TS `VmStatus` interface (`state.ts:79-87`).
#[derive(Clone, Debug, PartialEq)]
pub struct VmStatus {
    pub state: VmState,
    /// Present for `stopped`.
    pub reason: Option<StopReason>,
    /// Present for `failed`.
    pub failure: Option<FailureKind>,
    /// QEMU exit code for `failed` with `qemu-exit`.
    pub exit_code: Option<f64>,
}

// `VmState` has no `Default` in vb-model (the enum's natural unit is
// `Stopped`), so the struct default is hand-rolled instead of derived.
impl Default for VmStatus {
    fn default() -> Self {
        Self {
            state: VmState::Stopped,
            reason: None,
            failure: None,
            exit_code: None,
        }
    }
}

impl VmStatus {
    /// One-line state rendering shared by `vb` and the Electron UI
    /// (`state.ts:90-94`, corpus C-STATE `state-stateline`):
    /// `stopped(<reason>)`, `failed(<failure>[ code=<n>])`, or the bare enum.
    pub fn state_line(&self) -> String {
        if self.state == VmState::Stopped {
            if let Some(reason) = self.reason {
                return format!("stopped({})", reason.as_str());
            }
        }
        if self.state == VmState::Failed {
            let failure = self.failure.map_or("unknown", |f| f.as_str());
            let code = match self.exit_code {
                Some(ec) => format!(" code={}", json_number(ec)),
                None => String::new(),
            };
            return format!("failed({failure}{code})");
        }
        self.state.as_str().to_string()
    }
}

/// Derive the VM state from the observation inputs (design state table,
/// `state.ts:115-133`; corpus C-STATE `state-derive-table`):
///
/// | `starting` | worker alive, no mux HELLO yet                        |
/// | `running`  | worker alive + QEMU alive + HELLO recorded            |
/// | `stopping` | worker alive, stop in progress                      |
/// | `stopped`  | no worker, no nonce-matched QEMU; reason recorded   |
/// | `stopped` (plain) | created, never booted, no exit hint          |
/// | `orphaned` | QEMU found with nonce, worker dead                  |
/// | `failed`   | recorded failure + no live processes                |
///
/// Precedence: worker-side facts win while the worker is alive (it owns the
/// truth); a live nonce-matched QEMU without a worker is `orphaned` even if a
/// stale last-exit exists (reconcile reaps it and rewrites the reason); with
/// no live processes, a recorded failure outranks a recorded stop; a VM that
/// was created but never booted (BOOT_NEVER marker, no hint) is plain
/// `stopped` — nothing ever ran, so no crash reason applies; with no hint at
/// all, a dead worker with no exit record is `worker-crash`.
pub fn derive_state(inputs: &StateInputs) -> VmStatus {
    if inputs.worker_alive {
        if inputs.stop_in_progress {
            return VmStatus {
                state: VmState::Stopping,
                ..VmStatus::default()
            };
        }
        if inputs.socket_reachable && inputs.hello_observed && inputs.qemu_alive {
            return VmStatus {
                state: VmState::Running,
                ..VmStatus::default()
            };
        }
        return VmStatus {
            state: VmState::Starting,
            ..VmStatus::default()
        };
    }
    if inputs.qemu_alive {
        return VmStatus {
            state: VmState::Orphaned,
            ..VmStatus::default()
        };
    }
    let last = inputs.last_exit.as_ref();
    if inputs.never_started && last.is_none() {
        return VmStatus {
            state: VmState::Stopped,
            ..VmStatus::default()
        };
    }
    if let Some(LastExit::Failed { failure, exit_code, .. }) = last {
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
            ..VmStatus::default()
        };
    }
    VmStatus {
        state: VmState::Stopped,
        reason: Some(StopReason::WorkerCrash),
        ..VmStatus::default()
    }
}

/// States in which a worker process is expected to be alive
/// (`state.ts:136-138`).
pub fn is_worker_state(state: VmState) -> bool {
    matches!(state, VmState::Starting | VmState::Running | VmState::Stopping)
}

/// True when the VM holds no live processes (safe to rebuild/destroy without
/// stop; `state.ts:141-143`). Note `orphaned` is NOT terminal — reconcile acts
/// on it.
pub fn is_terminal_state(state: VmState) -> bool {
    matches!(state, VmState::Stopped | VmState::Failed)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Mirrors the TS oracle's `derive({...defaults, ...overrides})`: callers
    // build overrides with `..StateInputs::default()`, so unspecified facts
    // are already false here (TS `undefined` is falsy at every use site).
    fn derive(overrides: StateInputs) -> VmStatus {
        derive_state(&overrides)
    }

    fn stopped(reason: StopReason) -> LastExit {
        LastExit::Stopped {
            reason,
            at: "2026-12-16T00:00:00Z".to_string(),
        }
    }

    fn failed(failure: FailureKind, exit_code: Option<f64>) -> LastExit {
        LastExit::Failed {
            failure,
            exit_code,
            at: "2026-12-16T00:00:00Z".to_string(),
        }
    }

    fn expect(state: VmState) -> VmStatus {
        VmStatus {
            state,
            ..VmStatus::default()
        }
    }

    // --- worker-alive states (mirrors state.unit.ts) ------------------------

    #[test]
    fn starting_when_worker_alive_no_hello() {
        assert_eq!(
            derive(StateInputs {
                worker_alive: true,
                ..StateInputs::default()
            }),
            expect(VmState::Starting)
        );
    }

    #[test]
    fn starting_when_qemu_alive_but_no_hello() {
        assert_eq!(
            derive(StateInputs {
                worker_alive: true,
                qemu_alive: true,
                ..StateInputs::default()
            }),
            expect(VmState::Starting)
        );
    }

    #[test]
    fn starting_when_hello_but_qemu_not_alive() {
        assert_eq!(
            derive(StateInputs {
                worker_alive: true,
                socket_reachable: true,
                hello_observed: true,
                ..StateInputs::default()
            }),
            expect(VmState::Starting)
        );
    }

    #[test]
    fn starting_when_hello_unknown_without_socket() {
        assert_eq!(
            derive(StateInputs {
                worker_alive: true,
                qemu_alive: true,
                hello_observed: true,
                ..StateInputs::default()
            }),
            expect(VmState::Starting)
        );
    }

    #[test]
    fn running_when_all_worker_facts_present() {
        assert_eq!(
            derive(StateInputs {
                worker_alive: true,
                qemu_alive: true,
                socket_reachable: true,
                hello_observed: true,
                ..StateInputs::default()
            }),
            expect(VmState::Running)
        );
    }

    #[test]
    fn stopping_outranks_running() {
        assert_eq!(
            derive(StateInputs {
                worker_alive: true,
                qemu_alive: true,
                socket_reachable: true,
                hello_observed: true,
                stop_in_progress: true,
                ..StateInputs::default()
            }),
            expect(VmState::Stopping)
        );
    }

    #[test]
    fn stopping_during_boot() {
        assert_eq!(
            derive(StateInputs {
                worker_alive: true,
                stop_in_progress: true,
                ..StateInputs::default()
            }),
            expect(VmState::Stopping)
        );
    }

    #[test]
    fn worker_facts_outrank_stale_hint() {
        assert_eq!(
            derive(StateInputs {
                worker_alive: true,
                stop_in_progress: true,
                last_exit: Some(failed(FailureKind::BootTimeout, None)),
                ..StateInputs::default()
            }),
            expect(VmState::Stopping)
        );
    }

    // --- worker-dead states --------------------------------------------------

    #[test]
    fn orphaned_when_qemu_alive_worker_dead() {
        assert_eq!(
            derive(StateInputs {
                qemu_alive: true,
                ..StateInputs::default()
            }),
            expect(VmState::Orphaned)
        );
    }

    #[test]
    fn orphaned_outranks_stale_stop_hint() {
        assert_eq!(
            derive(StateInputs {
                qemu_alive: true,
                last_exit: Some(stopped(StopReason::UserStop)),
                ..StateInputs::default()
            }),
            expect(VmState::Orphaned)
        );
    }

    #[test]
    fn stopped_with_each_recorded_reason() {
        for reason in StopReason::ALL {
            assert_eq!(
                derive(StateInputs {
                    last_exit: Some(stopped(reason)),
                    ..StateInputs::default()
                }),
                VmStatus {
                    state: VmState::Stopped,
                    reason: Some(reason),
                    ..VmStatus::default()
                }
            );
        }
    }

    #[test]
    fn no_hint_derives_worker_crash() {
        assert_eq!(derive(StateInputs::default()), {
            VmStatus {
                state: VmState::Stopped,
                reason: Some(StopReason::WorkerCrash),
                ..VmStatus::default()
            }
        });
    }

    #[test]
    fn never_started_is_plain_stopped() {
        assert_eq!(
            derive(StateInputs {
                never_started: true,
                ..StateInputs::default()
            }),
            expect(VmState::Stopped)
        );
    }

    #[test]
    fn hint_outranks_never_started() {
        assert_eq!(
            derive(StateInputs {
                never_started: true,
                last_exit: Some(stopped(StopReason::UserStop)),
                ..StateInputs::default()
            }),
            VmStatus {
                state: VmState::Stopped,
                reason: Some(StopReason::UserStop),
                ..VmStatus::default()
            }
        );
    }

    #[test]
    fn failed_subtypes() {
        assert_eq!(
            derive(StateInputs {
                last_exit: Some(failed(FailureKind::BootTimeout, None)),
                ..StateInputs::default()
            }),
            VmStatus {
                state: VmState::Failed,
                failure: Some(FailureKind::BootTimeout),
                ..VmStatus::default()
            }
        );
        assert_eq!(
            derive(StateInputs {
                last_exit: Some(failed(FailureKind::QemuExit, Some(1.0))),
                ..StateInputs::default()
            }),
            VmStatus {
                state: VmState::Failed,
                failure: Some(FailureKind::QemuExit),
                exit_code: Some(1.0),
                ..VmStatus::default()
            }
        );
        assert_eq!(
            derive(StateInputs {
                last_exit: Some(failed(FailureKind::ConfigError, None)),
                ..StateInputs::default()
            }),
            VmStatus {
                state: VmState::Failed,
                failure: Some(FailureKind::ConfigError),
                ..VmStatus::default()
            }
        );
    }

    // --- helpers ---------------------------------------------------------------

    #[test]
    fn worker_state_membership() {
        assert!(is_worker_state(VmState::Starting));
        assert!(is_worker_state(VmState::Running));
        assert!(is_worker_state(VmState::Stopping));
        assert!(!is_worker_state(VmState::Stopped));
        assert!(!is_worker_state(VmState::Orphaned));
        assert!(!is_worker_state(VmState::Failed));
    }

    #[test]
    fn terminal_state_membership() {
        assert!(is_terminal_state(VmState::Stopped));
        assert!(is_terminal_state(VmState::Failed));
        assert!(!is_terminal_state(VmState::Orphaned));
    }

    // --- stateLine renderings (corpus C-STATE `state-stateline`) ---------------

    #[test]
    fn state_line_renderings() {
        assert_eq!(
            VmStatus {
                state: VmState::Stopped,
                reason: Some(StopReason::UserStop),
                ..VmStatus::default()
            }
            .state_line(),
            "stopped(user-stop)"
        );
        assert_eq!(
            VmStatus {
                state: VmState::Failed,
                failure: Some(FailureKind::BootTimeout),
                ..VmStatus::default()
            }
            .state_line(),
            "failed(boot-timeout)"
        );
        assert_eq!(
            VmStatus {
                state: VmState::Failed,
                failure: Some(FailureKind::QemuExit),
                exit_code: Some(1.0),
                ..VmStatus::default()
            }
            .state_line(),
            "failed(qemu-exit code=1)"
        );
        assert_eq!(
            VmStatus {
                state: VmState::Failed,
                failure: None,
                ..VmStatus::default()
            }
            .state_line(),
            "failed(unknown)"
        );
        assert_eq!(expect(VmState::Running).state_line(), "running");
        assert_eq!(expect(VmState::Starting).state_line(), "starting");
        assert_eq!(expect(VmState::Stopping).state_line(), "stopping");
        assert_eq!(expect(VmState::Orphaned).state_line(), "orphaned");
        // stopped without a reason renders the bare enum (TS: reason guard).
        assert_eq!(expect(VmState::Stopped).state_line(), "stopped");
    }

    // --- last-exit codec re-export round-trip (corpus C-STATE) -----------------

    #[test]
    fn last_exit_round_trip() {
        let cases = [
            stopped(StopReason::UserStop),
            failed(FailureKind::QemuExit, Some(3.0)),
        ];
        for exit in cases {
            let text = format_last_exit(&exit);
            assert_eq!(parse_last_exit(&text), Some(exit));
        }
    }
}