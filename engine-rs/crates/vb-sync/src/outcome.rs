//! [`SyncOutcome`]: the five-way classification of a workspace-sync run.
//!
//! Oracle: `workspace-sync.sh` runs
//! `unison /host-workspace /workspace -batch -auto -prefer /host-workspace
//! -repeat 2`, waits on it, and exits with unison's rc; the cleanup trap
//! kills both the heartbeat and unison on SIGTERM. Real unison is out of
//! scope for this crate (no subprocesses), so a run is represented by an
//! injected [`UnisonReport`] and classified deterministically:
//!
//! | condition (in priority order)      | outcome     |
//! |------------------------------------|-------------|
//! | I/O error during the pass (ENOTCONN stale mount) | [`SyncOutcome::MountLost`] |
//! | unison reported conflicts          | [`SyncOutcome::Conflict`] |
//! | pass did not complete (killed mid-pass) | [`SyncOutcome::Pending`] |
//! | non-zero exit code                 | [`SyncOutcome::Unsynced`] |
//! | clean exit                         | [`SyncOutcome::Success`] |
//!
//! The ordering matters: a lost mount invalidates any conflict list
//! collected before it died, and an interrupted pass is *unknown*, not
//! failed — the coordination layer ([`crate::coordination`]) refuses
//! destructive action on anything but a recorded [`SyncOutcome::Success`]
//! (ARCHITECTURE.md §6: guest edits "are not durable there until sync
//! succeeds"; "No existing host-side unsynced-file detector is available").

/// An injected summary of one unison run. Every field is observation data;
/// this crate never runs unison and never inspects real output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnisonReport {
    /// The process exit code (0 = clean). Under `-repeat 2` unison loops
    /// forever, so a recorded report normally describes a completed pass or
    /// a run that was terminated (see `pass_completed`).
    pub exit_code: i32,
    /// Paths unison reported as conflicting despite `-auto`/`-batch`.
    pub conflicts: Vec<String>,
    /// An I/O error during the pass (the oracle's stale davfs2 endpoint:
    /// ENOTCONN, "Transport endpoint is not connected").
    pub io_error: bool,
    /// False when the process was killed before the pass finished (the
    /// shutdown trap kills unison mid-`-repeat`); the sync state is then
    /// unknown, not failed.
    pub pass_completed: bool,
    /// How many clean passes completed in the run (informational).
    pub passes_completed: u64,
}

/// Why a run counts as unsynced.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UnsyncedReason {
    /// unison exited non-zero without conflicts or I/O errors.
    PassFailed { exit_code: i32 },
    /// Sync never started (e.g. the guest gave up waiting for the
    /// `.valence-sync-marker` handshake, or the share mount failed its
    /// retries before the loop began).
    NeverStarted,
}

/// The five-way sync result the coordination layer consumes.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum SyncOutcome {
    /// A pass completed cleanly: guest edits from before that pass are
    /// durable on the (canonical) host side.
    Success { passes_completed: u64 },
    /// A pass is in flight or was interrupted: the sync state is unknown.
    Pending { passes_completed: u64 },
    /// The run did not sync (failed pass or never started): guest edits are
    /// NOT known to be durable.
    Unsynced { reason: UnsyncedReason },
    /// unison reported conflicts; host and guest diverged and need human
    /// resolution before either side is canonical.
    Conflict { path: Option<String> },
    /// The host share mount died mid-run (stale davfs2 FUSE endpoint).
    MountLost,
}

impl SyncOutcome {
    /// Classify an injected unison report (priority order in module docs).
    pub fn classify_unison(report: &UnisonReport) -> Self {
        if report.io_error {
            return SyncOutcome::MountLost;
        }
        if let Some(first) = report.conflicts.first() {
            return SyncOutcome::Conflict { path: Some(first.clone()) };
        }
        if !report.pass_completed {
            return SyncOutcome::Pending { passes_completed: report.passes_completed };
        }
        if report.exit_code != 0 {
            return SyncOutcome::Unsynced {
                reason: UnsyncedReason::PassFailed { exit_code: report.exit_code },
            };
        }
        SyncOutcome::Success { passes_completed: report.passes_completed }
    }

    /// A stable short label for logs/reports.
    pub fn label(&self) -> &'static str {
        match self {
            SyncOutcome::Success { .. } => "success",
            SyncOutcome::Pending { .. } => "pending",
            SyncOutcome::Unsynced { .. } => "unsynced",
            SyncOutcome::Conflict { .. } => "conflict",
            SyncOutcome::MountLost => "mount-lost",
        }
    }

    /// True only for a recorded clean pass: the sole outcome that makes
    /// guest edits durable on the host (ARCHITECTURE.md §6).
    pub fn guest_edits_durable(&self) -> bool {
        matches!(self, SyncOutcome::Success { .. })
    }

    /// True when the outcome is a *known* state. `Pending` is the only
    /// unknown: the run may still converge. The coordination layer treats
    /// unknown like uncertain (destructive action refused).
    pub fn is_known(&self) -> bool {
        !matches!(self, SyncOutcome::Pending { .. })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report() -> UnisonReport {
        UnisonReport {
            exit_code: 0,
            conflicts: Vec::new(),
            io_error: false,
            pass_completed: true,
            passes_completed: 1,
        }
    }

    #[test]
    fn clean_pass_is_success() {
        assert_eq!(
            SyncOutcome::classify_unison(&report()),
            SyncOutcome::Success { passes_completed: 1 }
        );
    }

    #[test]
    fn conflicts_classify_as_conflict_with_first_path() {
        let mut r = report();
        r.conflicts = vec!["a/b.txt".to_string(), "c.txt".to_string()];
        assert_eq!(
            SyncOutcome::classify_unison(&r),
            SyncOutcome::Conflict { path: Some("a/b.txt".to_string()) }
        );
    }

    #[test]
    fn io_error_beats_conflicts_and_exit_code() {
        let mut r = report();
        r.io_error = true;
        r.exit_code = 2;
        r.conflicts = vec!["x".to_string()];
        assert_eq!(SyncOutcome::classify_unison(&r), SyncOutcome::MountLost);
    }

    #[test]
    fn interrupted_pass_is_pending_not_failed() {
        let mut r = report();
        r.pass_completed = false;
        r.exit_code = 143; // SIGTERM via the cleanup trap
        assert_eq!(
            SyncOutcome::classify_unison(&r),
            SyncOutcome::Pending { passes_completed: 1 }
        );
    }

    #[test]
    fn conflicts_beat_interrupted_pass() {
        let mut r = report();
        r.pass_completed = false;
        r.conflicts = vec!["y".to_string()];
        assert_eq!(
            SyncOutcome::classify_unison(&r),
            SyncOutcome::Conflict { path: Some("y".to_string()) }
        );
    }

    #[test]
    fn non_zero_exit_is_unsynced_pass_failed() {
        let mut r = report();
        r.exit_code = 1;
        assert_eq!(
            SyncOutcome::classify_unison(&r),
            SyncOutcome::Unsynced {
                reason: UnsyncedReason::PassFailed { exit_code: 1 }
            }
        );
    }

    #[test]
    fn never_started_is_constructed_by_the_coordination_layer() {
        let outcome = SyncOutcome::Unsynced { reason: UnsyncedReason::NeverStarted };
        assert!(!outcome.guest_edits_durable());
        assert!(outcome.is_known());
    }

    #[test]
    fn only_success_makes_guest_edits_durable() {
        assert!(SyncOutcome::Success { passes_completed: 3 }.guest_edits_durable());
        assert!(!SyncOutcome::Pending { passes_completed: 0 }.guest_edits_durable());
        assert!(
            !SyncOutcome::Unsynced { reason: UnsyncedReason::NeverStarted }.guest_edits_durable()
        );
        assert!(!SyncOutcome::Conflict { path: None }.guest_edits_durable());
        assert!(!SyncOutcome::MountLost.guest_edits_durable());
    }

    #[test]
    fn pending_is_the_only_unknown_state() {
        assert!(!SyncOutcome::Pending { passes_completed: 0 }.is_known());
        assert!(SyncOutcome::Success { passes_completed: 0 }.is_known());
        assert!(
            SyncOutcome::Unsynced { reason: UnsyncedReason::NeverStarted }.is_known()
        );
        assert!(SyncOutcome::Conflict { path: None }.is_known());
        assert!(SyncOutcome::MountLost.is_known());
    }

    #[test]
    fn labels_are_stable() {
        assert_eq!(SyncOutcome::Success { passes_completed: 0 }.label(), "success");
        assert_eq!(SyncOutcome::Pending { passes_completed: 0 }.label(), "pending");
        assert_eq!(
            SyncOutcome::Unsynced { reason: UnsyncedReason::NeverStarted }.label(),
            "unsynced"
        );
        assert_eq!(SyncOutcome::Conflict { path: None }.label(), "conflict");
        assert_eq!(SyncOutcome::MountLost.label(), "mount-lost");
    }
}