//! Disposition enum and applicability rules (PLAN.md §4 "Report fields and
//! disposition").

use std::fmt;

/// Final disposition of an acceptance-gate run (PLAN.md §4).
///
/// The exact definitions, reproduced from the PLAN:
///
/// - [`Disposition::Pass`] — relevant prerequisites established, exit 0,
///   expected named scenario/terminal evidence complete, no required
///   scenarios skipped. A single checkmark is not sufficient.
/// - [`Disposition::Fail`] — nonzero exit, missing/incomplete expected
///   execution evidence, or failed assertions, even after some successes.
/// - [`Disposition::Blocked`] — a required prerequisite or
///   effective-configuration evidence is missing; never count as PASS.
/// - [`Disposition::Na`] — excluded by an approved milestone/platform
///   applicability rule, **not** by absent Cargo/QEMU/KVM/tooling or
///   missing assets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Disposition {
    Pass,
    Fail,
    Blocked,
    Na,
}

impl Disposition {
    /// Short machine-readable tag (`"PASS"`/`"FAIL"`/`"BLOCKED"`/`"N-A"`).
    pub fn tag(self) -> &'static str {
        match self {
            Disposition::Pass => "PASS",
            Disposition::Fail => "FAIL",
            Disposition::Blocked => "BLOCKED",
            Disposition::Na => "N-A",
        }
    }

    /// Whether the gate counts as satisfied for adoption purposes. Only
    /// [`Disposition::Pass`] does; a skipped prerequisite is not a passing
    /// required gate (contracts.md §7).
    pub fn is_satisfied(self) -> bool {
        self == Disposition::Pass
    }
}

impl fmt::Display for Disposition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.tag())
    }
}

/// Whether a required gate applies to this run at all.
///
/// The only route to [`Disposition::Na`] is an **approved** milestone or
/// platform applicability rule. Absent tooling (Cargo, QEMU, KVM, test
/// certificates), missing staged assets, or an unavailable host capability
/// are never N/A: they yield [`Disposition::Blocked`] under
/// [`Applicability::Required`] (PLAN.md §4: "BLOCKED: a required prerequisite
/// or effective-configuration evidence is missing; never count as PASS";
/// "N/A: excluded by an approved milestone/platform applicability rule, not
/// by absent Cargo/QEMU/KVM/tooling or missing assets").
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Applicability {
    /// The gate is required for this platform/milestone. Missing
    /// prerequisites block; they never demote the gate to N/A.
    Required,
    /// The gate is excluded by an approved milestone/platform applicability
    /// rule (e.g. "Windows named-pipe gate approved out of a Linux-only
    /// run's platform matrix"). The `rule` records the approved authority so
    /// the exclusion is auditable, never invented at decide time.
    ApprovedNotApplicable { rule: String },
}

impl Applicability {
    /// Construct a required applicability.
    pub fn required() -> Self {
        Applicability::Required
    }

    /// Construct an approved N/A applicability. Callers must only use this
    /// for rules that were actually approved (milestone/platform matrices);
    /// the type cannot prove approval, so the rule text is required.
    pub fn approved_not_applicable(rule: impl Into<String>) -> Self {
        Applicability::ApprovedNotApplicable { rule: rule.into() }
    }

    /// The approved rule text, if this applicability yields N/A.
    pub fn approved_rule(&self) -> Option<&str> {
        match self {
            Applicability::Required => None,
            Applicability::ApprovedNotApplicable { rule } => Some(rule.as_str()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disposition_tags_match_plan_vocabulary() {
        assert_eq!(Disposition::Pass.tag(), "PASS");
        assert_eq!(Disposition::Fail.tag(), "FAIL");
        assert_eq!(Disposition::Blocked.tag(), "BLOCKED");
        assert_eq!(Disposition::Na.tag(), "N-A");
    }

    #[test]
    fn only_pass_counts_as_satisfied() {
        assert!(Disposition::Pass.is_satisfied());
        assert!(!Disposition::Fail.is_satisfied());
        assert!(!Disposition::Blocked.is_satisfied());
        assert!(!Disposition::Na.is_satisfied());
    }

    #[test]
    fn approved_rule_is_only_na_route() {
        assert_eq!(Applicability::required().approved_rule(), None);
        let na = Applicability::approved_not_applicable("M6 platform matrix row 3");
        assert_eq!(na.approved_rule(), Some("M6 platform matrix row 3"));
    }
}
