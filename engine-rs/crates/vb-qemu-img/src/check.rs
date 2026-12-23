//! `qemu-img check` outcome mapping — the dirty-overlay gating contract.
//!
//! The TS oracle treats ANY non-zero exit as "not clean"
//! (`Registry.checkOverlay`: success -> `clean: true`, any failure ->
//! `clean: false` + last-3-lines output), and `uncleanStartBlock` refuses
//! `vb start` after an unclean shutdown until the overlay passes check again
//! (or `--allow-unclean`). This crate refines that into four outcomes from
//! the exit code plus the stdout marker, per the pinned staged build's
//! observed behaviour (`qemu-img 11.1.4`, `scripts/qemu.version`):
//!
//! | exit | meaning                                        | outcome   |
//! |------|------------------------------------------------|-----------|
//! | 0    | "No errors were found on the image."           | `Clean`   |
//! | 1    | errors found (NET-R1 dirty-gating signal)      | `Unclean` |
//! | 2    | errors found that check cannot fix             | `Unfixable` |
//! | other| leaked clusters (3), unsupported format (63),  | `Error`   |
//! |      | open failure, signal death, …                  |           |
//!
//! Two documented conflations, both fail-closed for gating:
//!   - exit 1 also covers "Could not open" (missing/unreadable overlay).
//!     Both block the start gate, matching the oracle's `clean: false`.
//!   - exit 3 (leaked clusters: wasted space, no data harm) maps to
//!     `Error`; callers must treat everything except `Clean` as blocking
//!     (the oracle blocks on it too).
//!
//! Exit 0 is additionally validated against the stdout marker
//! [`NO_ERRORS_MARKER`]: exit 0 without it is `Error` (unexpected output —
//! e.g. a future binary whose wording changed — fail closed, not a silent
//! pass). The repair path (`check -r all`, `vb doctor --repair`) is not
//! modelled here; see README "Gaps".

/// The clean-image stdout marker emitted by the pinned staged build.
pub(crate) const NO_ERRORS_MARKER: &str = "No errors were found";

/// Result of `qemu-img check <overlay>` for the dirty-overlay gate.
///
/// Everything except [`CheckOutcome::Clean`] must block a start after an
/// unclean shutdown (NET-R1), mirroring the oracle's `clean: false`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckOutcome {
    /// Exit 0 and the "No errors were found" marker is present.
    Clean,
    /// Exit 1: errors were found on the image (the `vb start` refusal
    /// signal). Also covers unopenable files — fail-closed.
    Unclean,
    /// Exit 2: errors were found that `check` cannot fix.
    Unfixable,
    /// Any other exit status (leaked clusters, unsupported format, signal
    /// death) — or exit 0 whose stdout lacks the clean marker.
    Error,
}

/// Full `qemu-img check` result: the gated outcome plus the raw child
/// output. The oracle's refusal message quotes the last lines of the
/// child's output (`uncleanStartBlock`), so callers that render a refusal
/// need [`CheckReport::stdout`] / [`CheckReport::stderr`]; `check` alone
/// drops them for callers that only need the gate decision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckReport {
    /// Gated outcome derived from the exit code + stdout marker.
    pub outcome: CheckOutcome,
    /// Process exit code, or `None` when the child died from a signal.
    pub exit_code: Option<i32>,
    /// Child stdout (UTF-8, lossy).
    pub stdout: String,
    /// Child stderr (UTF-8, lossy).
    pub stderr: String,
}

/// Map an exit code + stdout onto a [`CheckOutcome`] (see module docs for
/// the table and the two documented conflations).
pub(crate) fn classify(exit_code: Option<i32>, stdout: &str) -> CheckOutcome {
    match exit_code {
        Some(0) => {
            if stdout.contains(NO_ERRORS_MARKER) {
                CheckOutcome::Clean
            } else {
                // Exit 0 without the clean marker: unexpected output shape.
                CheckOutcome::Error
            }
        }
        Some(1) => CheckOutcome::Unclean,
        Some(2) => CheckOutcome::Unfixable,
        _ => CheckOutcome::Error,
    }
}