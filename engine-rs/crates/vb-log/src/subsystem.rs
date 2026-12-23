//! Hierarchical subsystem filtering — attribution-aware log selection.
//!
//! logger.ts attributes every line as `[vm:<id>][subsystem]` and derives
//! child loggers by dotted suffix (`base.child("qmp")` → `mux.qmp`). A log
//! filter therefore needs the same hierarchy semantics: a filter selects
//! exact subsystems and, when the filter ends at a segment boundary, whole
//! subtrees (`mux` covers `mux` and `mux.qmp` but never `muxqlib`).
//!
//! Pure string predicates: no fs, no registry lookups.

use alloc::string::String;
use alloc::vec::Vec;

use crate::entry::LogEntry;

/// True when `subsystem` is selected by `filter`.
///
/// Rules:
/// - An empty filter selects everything.
/// - An exact match selects the subsystem.
/// - A filter is a prefix at a **dot-segment boundary**: `mux` selects
///   `mux` and `mux.qmp`; `mux.q` does not select `mux.qmp`.
pub fn subsystem_matches(subsystem: &str, filter: &str) -> bool {
    if filter.is_empty() {
        return true;
    }
    if subsystem == filter {
        return true;
    }
    subsystem.len() > filter.len()
        && subsystem.starts_with(filter)
        && subsystem.as_bytes()[filter.len()] == b'.'
}

/// True when `subsystem` is selected by any filter in `filters` (empty list
/// selects everything, matching the empty-filter rule).
pub fn subsystems_match(subsystem: &str, filters: &[String]) -> bool {
    if filters.is_empty() {
        return true;
    }
    filters.iter().any(|f| subsystem_matches(subsystem, f))
}

/// A named set of subsystem filters for repeated use (per-VM log config).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SubsystemFilter {
    filters: Vec<String>,
}

impl SubsystemFilter {
    /// Build from filter patterns; see [`subsystem_matches`] for semantics.
    /// An empty list selects everything.
    pub fn new(filters: Vec<String>) -> SubsystemFilter {
        SubsystemFilter { filters }
    }

    /// True when an entry's subsystem is selected.
    pub fn accepts(&self, subsystem: &str) -> bool {
        subsystems_match(subsystem, &self.filters)
    }

    /// True when a whole log entry passes subsystem filtering. (Level and
    /// redaction filtering are separate concerns — see [`crate::level`] and
    /// [`crate::redaction`].)
    pub fn accepts_entry(&self, entry: &LogEntry) -> bool {
        self.accepts(&entry.subsystem)
    }

    /// The filter patterns, oldest-first as supplied.
    pub fn filters(&self) -> &[String] {
        &self.filters
    }
}

#[cfg(test)]
mod tests {
    use alloc::{string::ToString, vec};

    use super::*;
    use crate::entry::LogEntry;
    use crate::level::LogLevel;

    #[test]
    fn empty_filter_selects_everything() {
        assert!(subsystem_matches("mux", ""));
        assert!(subsystem_matches("anything.at.all", ""));
        let f = SubsystemFilter::new(vec![]);
        assert!(f.accepts("qemu"));
    }

    #[test]
    fn exact_match_selects_subsystem() {
        assert!(subsystem_matches("mux", "mux"));
        assert!(subsystem_matches("egress-proxy", "egress-proxy"));
        assert!(!subsystem_matches("mux", "qemu"));
    }

    #[test]
    fn filter_selects_whole_subtrees_at_dot_boundaries() {
        assert!(subsystem_matches("mux.qmp", "mux"));
        assert!(subsystem_matches("mux.qmp.frame", "mux"));
        assert!(subsystem_matches("mux.qmp", "mux.qmp"));
        assert!(!subsystem_matches("mux.qmp", "mux.q")); // not a boundary
        assert!(!subsystem_matches("muxqlib", "mux")); // not a boundary
        assert!(subsystem_matches("mux", "mux"));
        assert!(!subsystem_matches("qemu.mux", "mux")); // filter is a suffix, not a prefix
    }

    #[test]
    fn any_of_filters_selects() {
        let f = SubsystemFilter::new(vec!["mux".to_string(), "share".to_string()]);
        assert!(f.accepts("mux"));
        assert!(f.accepts("mux.qmp"));
        assert!(f.accepts("share"));
        assert!(!f.accepts("qemu"));
    }

    #[test]
    fn entry_filtering_uses_subsystem_only() {
        let f = SubsystemFilter::new(vec!["worker".to_string()]);
        let hit = LogEntry::new(1, LogLevel::Debug, "worker.main", "x");
        let miss = LogEntry::new(1, LogLevel::Debug, "share.webdav", "x");
        assert!(f.accepts_entry(&hit));
        assert!(!f.accepts_entry(&miss));
    }

    #[test]
    fn filters_accessor_round_trips() {
        let f = SubsystemFilter::new(vec!["a".to_string(), "b.c".to_string()]);
        assert_eq!(f.filters(), &[ "a".to_string(), "b.c".to_string()][..]);
    }
}