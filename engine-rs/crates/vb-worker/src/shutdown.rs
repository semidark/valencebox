// Staged shutdown coordinator — virtual-clock port of
// `sandbox/src/core/shutdown.ts` (`ShutdownCoordinator` + `withTimeout`) and
// the VM stop plan of `sandbox/src/core/vm-instance.ts` (`doStop`).
//
// Contracts BOOT-02 (grace-timeout outcome preserved), CD-13 (explicit
// cancellation, bounded stop, idempotent), RS-04 (deadlines, not dropped
// futures). This is a **deterministic simulation**: stages carry injected
// settle times on a virtual clock instead of real promises/timers. The
// coordinator's observable contract — what `shutdown.test.ts` `testCoordinator`
// asserts — is reproduced exactly:
//
//   - each stage is bounded by min(own timeout, overall deadline);
//   - a stage timeout or a thrown error is recorded and the run CONTINUES;
//   - the overall deadline fires once: forceStop (errors swallowed) +
//     finish(1) + skip all remaining stages;
//   - exit is called exactly once per run (the TS `exited` guard);
//   - `request()` returns the same completion forever — one shutdown per app
//     lifetime; repeated quit requests never re-run cleanup;
//   - all stages succeeding → finish(0).

use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;


use vb_model::domain::StopReason;

/// One stage's simulated behavior (the injected replacement for the TS
/// `stop: () => Promise<void>` closure).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StageScript {
    /// Stage name as the TS oracle logs it (e.g. `"vm stop"`).
    pub name: String,
    /// The stage's own timeout budget (`withTimeout` bound), ms on the
    /// virtual clock.
    pub timeout_ms: u64,
    /// Virtual time (relative to stage start) at which the stage's async work
    /// settles. `None` = never settles (hangs until its own timeout fires —
    /// the TS `new Promise(() => {})` stall fixture).
    pub settles_at_ms: Option<u64>,
    /// Whether the settled work succeeded. `false` = the stage's promise
    /// rejected (recorded as a failure; the run continues).
    pub succeeds: bool,
}

impl StageScript {
    /// A stage that hangs forever (the `testCoordinator` stall fixture).
    pub fn hanging(name: &str, timeout_ms: u64) -> StageScript {
        StageScript {
            name: name.to_string(),
            timeout_ms,
            settles_at_ms: None,
            succeeds: true,
        }
    }

    /// A stage that settles immediately (at 0 ms) with the given outcome.
    pub fn immediate(name: &str, timeout_ms: u64, succeeds: bool) -> StageScript {
        StageScript {
            name: name.to_string(),
            timeout_ms,
            settles_at_ms: Some(0),
            succeeds,
        }
    }
}

/// A shutdown plan: the stage list plus the overall deadline.
#[derive(Clone, Debug)]
pub struct ShutdownPlan {
    pub stages: Vec<StageScript>,
    /// Overall deadline from run start (`ShutdownCoordinator` constructor's
    /// `deadlineMs`, default 40_000 in TS; the VM stop plan uses
    /// `grace + 20_000`).
    pub deadline_ms: u64,
}

/// The outcome of one executed stage.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StageOutcome {
    /// The stage's work settled within its timeout (and before the deadline).
    Completed,
    /// The stage's work settled but rejected (the TS catch branch: recorded,
    /// `failed = true`, run continues).
    Failed,
    /// The stage's own timeout fired before settle (the `withTimeout`
    /// rejection: recorded, run continues).
    TimedOut { after_ms: u64 },
    /// The overall deadline was reached during this stage: forceStop +
    /// finish(1) + every remaining stage is skipped (the TS watchdog).
    DeadlineHit { at_ms: u64 },
}

/// One executed stage's record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StageEvent {
    pub name: String,
    pub outcome: StageOutcome,
}

/// The observable result of one shutdown run (`ShutdownRun` in the test's
/// terms: order of side effects, exit count, exit code, watchdog state).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShutdownRun {
    /// Executed stages in order, with outcomes.
    pub events: Vec<StageEvent>,
    /// Stages skipped after a deadline hit (never executed).
    pub skipped: Vec<String>,
    /// The exit code passed to `exit()` (0 = clean, 1 = failure/deadline).
    pub exit_code: i32,
    /// How many times `exit()` was called — exactly 1 in every run (the TS
    /// `exited` guard makes finish() idempotent).
    pub exit_calls: usize,
    /// Whether the deadline watchdog fired (forceStop called, errors
    /// swallowed per the TS try/catch around `this.forceStop()`).
    pub force_stopped: bool,
    /// Whether any stage failed or timed out (without a deadline hit).
    pub failed: bool,
    /// Whether every stage completed successfully (⇒ exit code 0).
    pub completed: bool,
    /// Total virtual elapsed time at run end, ms.
    pub elapsed_ms: u64,
}

/// The coordinator: one run per lifetime, cached completion (the TS
/// `completion` promise field).
#[derive(Clone, Debug)]
pub struct Coordinator {
    plan: ShutdownPlan,
    runs_started: usize,
    cached: Option<ShutdownRun>,
}

impl Coordinator {
    pub fn new(plan: ShutdownPlan) -> Coordinator {
        Coordinator {
            plan,
            runs_started: 0,
            cached: None,
        }
    }

    /// Mirror of `request()`: the first call runs the stages and caches the
    /// completion; every later call returns the cached run without re-running
    /// anything (`shutdown.test.ts`: `assert.equal(shutdown.request(), first)`).
    pub fn request(&mut self) -> ShutdownRun {
        if let Some(run) = self.cached.clone() {
            return run;
        }
        let run = self.run();
        self.runs_started += 1;
        self.cached = Some(run.clone());
        run
    }

    /// How many actual runs were started (must stay 1 no matter how many
    /// `request()` calls happen — repeated quit requests never bypass
    /// cleanup, and never re-run it).
    pub fn runs_started(&self) -> usize {
        self.runs_started
    }

    /// Simulate one run on the virtual clock.
    ///
    /// Per-stage resolution (earliest event wins; ties resolve in favor of
    /// the stage settling — the TS `Promise.race` is ambiguous at exact
    /// equality and the deterministic model picks the stage completing):
    ///   - settle ≤ own timeout and settle ≤ deadline remaining → the stage
    ///     ran to its settle point: `Completed` or `Failed`;
    ///   - own timeout ≤ deadline remaining (and settle later or never) →
    ///     `TimedOut` (recorded, continue);
    ///   - deadline remaining < both → `DeadlineHit`: forceStop + finish(1)
    ///     + skip the rest.
    fn run(&self) -> ShutdownRun {
        let mut elapsed = 0u64;
        let mut events: Vec<StageEvent> = Vec::new();
        let mut skipped: Vec<String> = Vec::new();
        let mut exit_calls = 0usize;
        let mut exit_code = 0i32;
        let mut force_stopped = false;
        let mut failed = false;
        let mut exited = false; // TS `exited`: finish() is idempotent

        for stage in self.plan.stages.iter() {
            if exited {
                // TS breaks out of the stage loop after the deadline; the
                // remaining stages are reported as skipped.
                skipped.push(stage.name.clone());
                continue;
            }
            let deadline_remaining = self.plan.deadline_ms.saturating_sub(elapsed);
            let settle = stage.settles_at_ms.unwrap_or(u64::MAX);

            if settle <= stage.timeout_ms && settle <= deadline_remaining {
                // Stage runs to its settle point.
                elapsed += settle;
                if stage.succeeds {
                    events.push(StageEvent {
                        name: stage.name.clone(),
                        outcome: StageOutcome::Completed,
                    });
                } else {
                    failed = true;
                    events.push(StageEvent {
                        name: stage.name.clone(),
                        outcome: StageOutcome::Failed,
                    });
                }
            } else if stage.timeout_ms <= deadline_remaining {
                // Own timeout fires first (settle later or never).
                elapsed += stage.timeout_ms;
                failed = true;
                events.push(StageEvent {
                    name: stage.name.clone(),
                    outcome: StageOutcome::TimedOut {
                        after_ms: stage.timeout_ms,
                    },
                });
            } else {
                // Overall deadline reached during this stage: the TS watchdog
                // forceStops (errors swallowed), finishes with 1, and the
                // stage loop breaks.
                elapsed = self.plan.deadline_ms;
                force_stopped = true;
                exit_code = 1;
                exit_calls += 1;
                exited = true;
                events.push(StageEvent {
                    name: stage.name.clone(),
                    outcome: StageOutcome::DeadlineHit {
                        at_ms: self.plan.deadline_ms,
                    },
                });
            }
        }

        if !exited {
            // finish(failed ? 1 : 0) — once.
            exit_code = if failed { 1 } else { 0 };
            exit_calls += 1;
        }

        let completed = !failed
            && !force_stopped
            && events.iter().all(|e| e.outcome == StageOutcome::Completed);

        ShutdownRun {
            events,
            skipped,
            exit_code,
            exit_calls,
            force_stopped,
            failed,
            completed,
            elapsed_ms: elapsed,
        }
    }
}

/// The static shape of the VM stop plan (`vm-instance.ts` `doStop`): stage
/// names, timeout budgets and the overall deadline, re-budgeted to fit the
/// stop grace.
#[derive(Clone, Debug)]
pub struct VmStopShape {
    pub stages: Vec<VmStopStageShape>,
    /// `grace + 20_000` (`vm-instance.ts:534`).
    pub deadline_ms: u64,
}

/// One stage of the VM stop shape.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VmStopStageShape {
    pub name: &'static str,
    pub timeout_ms: u64,
}

/// Build the VM stop shape for a stop grace (`vm-instance.ts:473-535`):
///
/// | stage           | timeout        |
/// |-----------------|----------------|
/// | `vm stop`       | `grace + 5000` |
/// | `port forwards` | 2000           |
/// | `proxy stop`    | 2000           |
/// | `share stop`    | 2000           |
///
/// overall deadline: `grace + 20_000`.
pub fn vm_stop_shape(grace_ms: u64) -> VmStopShape {
    VmStopShape {
        stages: vec![
            VmStopStageShape {
                name: "vm stop",
                timeout_ms: grace_ms + 5_000,
            },
            VmStopStageShape {
                name: "port forwards",
                timeout_ms: 2_000,
            },
            VmStopStageShape {
                name: "proxy stop",
                timeout_ms: 2_000,
            },
            VmStopStageShape {
                name: "share stop",
                timeout_ms: 2_000,
            },
        ],
        deadline_ms: grace_ms + 20_000,
    }
}

/// Convert a VM stop shape into a runnable plan, supplying each stage's
/// simulated settle behavior (the test seam standing in for the real async
/// teardown work).
pub fn vm_stop_plan(shape: &VmStopShape, behaviors: &[(Option<u64>, bool)]) -> ShutdownPlan {
    assert_eq!(
        shape.stages.len(),
        behaviors.len(),
        "one settle behavior per stage"
    );
    ShutdownPlan {
        stages: shape
            .stages
            .iter()
            .zip(behaviors.iter())
            .map(|(stage, (settles_at_ms, succeeds))| StageScript {
                name: stage.name.to_string(),
                timeout_ms: stage.timeout_ms,
                settles_at_ms: *settles_at_ms,
                succeeds: *succeeds,
            })
            .collect(),
        deadline_ms: shape.deadline_ms,
    }
}

/// Stop-reason classification (`vm-instance.ts:538`):
/// `!wasRunning || !killed ? "user-stop" : "grace-timeout"`.
///
/// A stop requested while still booting (`!wasRunning`) is a cancel and
/// records `user-stop`; a graceful stop that exited within the grace records
/// `user-stop`; only a stop that expired the grace and killed QEMU records
/// `grace-timeout`.
pub fn classify_stop_reason(was_running: bool, killed: bool) -> StopReason {
    if !was_running || !killed {
        StopReason::UserStop
    } else {
        StopReason::GraceTimeout
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Mirror of `shutdown.test.ts` `testCoordinator` scenario 1: a stalled
    /// stage, a failing stage, and a succeeding stage; deadline 1000 never
    /// fires; exit code 1; exactly one exit call; only the third stage's
    /// side effect ("stopped") happens.
    #[test]
    fn test_coordinator_stalled_and_failed() {
        let plan = ShutdownPlan {
            stages: vec![
                StageScript::hanging("stalled cleanup", 20),
                StageScript::immediate("failed stop", 100, false),
                StageScript::immediate("remaining resource", 100, true),
            ],
            deadline_ms: 1000,
        };
        let mut coord = Coordinator::new(plan);
        let first = coord.request();
        let second = coord.request();
        assert_eq!(first, second);
        assert_eq!(coord.runs_started(), 1);

        let names: Vec<&str> = first.events.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["stalled cleanup", "failed stop", "remaining resource"]);
        assert_eq!(first.events[0].outcome, StageOutcome::TimedOut { after_ms: 20 });
        assert_eq!(first.events[1].outcome, StageOutcome::Failed);
        assert_eq!(first.events[2].outcome, StageOutcome::Completed);
        // The "stopped" side effect only ever ran for the third stage.
        assert_eq!(first.events.iter().filter(|e| e.outcome == StageOutcome::Completed).count(), 1);
        assert_eq!(first.exit_code, 1);
        assert_eq!(first.exit_calls, 1);
        assert!(!first.force_stopped);
        assert!(first.failed);
        assert!(!first.completed);
        assert_eq!(first.elapsed_ms, 20); // 20 (stage-1 timeout) + 0 + 0
    }

    /// Mirror of scenario 2: a stage whose own timeout (500) exceeds the
    /// overall deadline (20) — the watchdog fires: forceStop + exit(1) +
    /// remaining stages skipped.
    #[test]
    fn test_coordinator_watchdog_deadline() {
        let plan = ShutdownPlan {
            stages: vec![StageScript::hanging("stuck VM", 500)],
            deadline_ms: 20,
        };
        let mut coord = Coordinator::new(plan);
        let run = coord.request();
        assert!(run.force_stopped);
        assert_eq!(run.exit_code, 1);
        assert_eq!(run.exit_calls, 1);
        assert_eq!(run.events[0].outcome, StageOutcome::DeadlineHit { at_ms: 20 });
        assert_eq!(run.elapsed_ms, 20);
        // Repeated request: same completion, no re-run.
        assert_eq!(coord.request(), run);
        assert_eq!(coord.runs_started(), 1);
    }

    #[test]
    fn all_success_exits_zero() {
        let plan = ShutdownPlan {
            stages: vec![
                StageScript::immediate("a", 100, true),
                StageScript::immediate("b", 100, true),
            ],
            deadline_ms: 1000,
        };
        let run = Coordinator::new(plan).request();
        assert_eq!(run.exit_code, 0);
        assert_eq!(run.exit_calls, 1);
        assert!(run.completed);
        assert!(!run.failed);
    }

    #[test]
    fn deadline_with_remaining_stages_skips_them() {
        let plan = ShutdownPlan {
            stages: vec![
                StageScript::immediate("a", 100, true),
                StageScript::hanging("b", 500),
                StageScript::immediate("c", 100, true),
                StageScript::immediate("d", 100, true),
            ],
            deadline_ms: 150, // a takes 0, b hits deadline at 150
        };
        let run = Coordinator::new(plan).request();
        assert!(run.force_stopped);
        assert_eq!(run.exit_code, 1);
        assert_eq!(run.exit_calls, 1);
        assert_eq!(run.events.len(), 2);
        assert_eq!(run.skipped, vec!["c".to_string(), "d".to_string()]);
    }

    #[test]
    fn vm_stop_shape_matches_oracle() {
        let shape = vm_stop_shape(120_000);
        let names: Vec<&str> = shape.stages.iter().map(|s| s.name).collect();
        assert_eq!(names, ["vm stop", "port forwards", "proxy stop", "share stop"]);
        assert_eq!(shape.stages[0].timeout_ms, 125_000); // grace + 5000
        assert_eq!(shape.stages[1].timeout_ms, 2_000);
        assert_eq!(shape.stages[2].timeout_ms, 2_000);
        assert_eq!(shape.stages[3].timeout_ms, 2_000);
        assert_eq!(shape.deadline_ms, 140_000); // grace + 20000
    }

    #[test]
    fn stop_reason_classification() {
        assert_eq!(classify_stop_reason(true, true), StopReason::GraceTimeout);
        assert_eq!(classify_stop_reason(true, false), StopReason::UserStop);
        assert_eq!(classify_stop_reason(false, true), StopReason::UserStop); // booting cancel
        assert_eq!(classify_stop_reason(false, false), StopReason::UserStop);
    }

    #[test]
    fn tie_goes_to_stage_settling() {
        // settle == timeout: the deterministic model lets the stage complete
        // (the TS Promise.race is ambiguous at exact equality).
        let plan = ShutdownPlan {
            stages: vec![StageScript {
                name: "tie".to_string(),
                timeout_ms: 50,
                settles_at_ms: Some(50),
                succeeds: true,
            }],
            deadline_ms: 1000,
        };
        let run = Coordinator::new(plan).request();
        assert_eq!(run.events[0].outcome, StageOutcome::Completed);
        assert_eq!(run.exit_code, 0);
    }

    #[test]
    fn zero_remaining_deadline_hits_immediately() {
        // A stage that cannot settle at t=0: the deadline expires first and
        // forceStop + finish(1) run (the hang has no microtask that could
        // win the race — the model's tie rule favors stages that genuinely
        // settle at the deadline).
        let plan = ShutdownPlan {
            stages: vec![StageScript::hanging("unsettled", 10)],
            deadline_ms: 0,
        };
        let run = Coordinator::new(plan).request();
        assert_eq!(run.events[0].outcome, StageOutcome::DeadlineHit { at_ms: 0 });
        assert!(run.force_stopped);
        assert_eq!(run.exit_code, 1);

        // A stage already settled at t=0 completes first instead: the model's
        // microtask-before-timer ordering (TS `Promise.race` with an already
        // resolved `stop` beats the 0 ms watchdog timer).
        let plan = ShutdownPlan {
            stages: vec![StageScript::immediate("settled", 10, true)],
            deadline_ms: 0,
        };
        let run = Coordinator::new(plan).request();
        assert_eq!(run.events[0].outcome, StageOutcome::Completed);
        assert_eq!(run.exit_code, 0);
    }
}