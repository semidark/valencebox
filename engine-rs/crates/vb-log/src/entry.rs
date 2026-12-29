//! Log entries with subsystem attribution — models a logger.ts line.
//!
//! Every line carries the attribution the legacy logger renders as
//! `[vm:<id>][subsystem]` (ARCHITECTURE.md §5 "attribution"). The entry is a
//! pure value: the timestamp is injected by the caller (no clock here), and
//! `byte_size` gives the ring buffer a deterministic accounting basis.

use alloc::string::String;

use crate::level::LogLevel;

/// An entry in a bounded log stream.
///
/// `timestamp_ms` is caller-injected (milliseconds; the real worker uses
/// `Date.now()`), so tests and replays construct entries directly.
/// `redacted` records that at least one redaction rule rewrote the message —
/// the flag survives even when the original secret text is gone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogEntry {
    /// Injected timestamp, milliseconds since an arbitrary epoch.
    pub timestamp_ms: u64,
    /// Severity of the line.
    pub level: LogLevel,
    /// Subsystem tag, e.g. `"qemu"`, `"egress-proxy"`, `"mux.qmp"`.
    pub subsystem: String,
    /// Optional per-VM attribution tag (`[vm:<id>]` in logger.ts).
    pub vm_id: Option<String>,
    /// The message body (already through redaction policy if applicable).
    pub message: String,
    /// True when a redaction rule rewrote `message` at construction time.
    pub redacted: bool,
}

impl LogEntry {
    /// Convenience constructor for the common fully-attributed case.
    pub fn new(
        timestamp_ms: u64,
        level: LogLevel,
        subsystem: impl Into<String>,
        message: impl Into<String>,
    ) -> LogEntry {
        LogEntry {
            timestamp_ms,
            level,
            subsystem: subsystem.into(),
            vm_id: None,
            message: message.into(),
            redacted: false,
        }
    }

    /// Attach a VM id to this entry (builder-style; logger.ts `vmId`).
    pub fn with_vm_id(mut self, vm_id: impl Into<String>) -> LogEntry {
        self.vm_id = Some(vm_id.into());
        self
    }

    /// Mark this entry as redacted.
    pub fn with_redacted(mut self) -> LogEntry {
        self.redacted = true;
        self
    }

    /// Attribution tag list in logger.ts render order: `[vm:<id>]` first,
    /// then `[subsystem]` (when present).
    pub fn attribution_tags(&self) -> Vec<String> {
        let mut tags = Vec::new();
        if let Some(vm_id) = &self.vm_id {
            tags.push(alloc::format!("vm:{vm_id}"));
        }
        if !self.subsystem.is_empty() {
            tags.push(self.subsystem.clone());
        }
        tags
    }
}

/// Size accounting for ring admission. Implemented for [`LogEntry`]; the
/// accounting is deterministic UTF-8 byte length plus the fixed-size tag
/// overhead the renderer would pay, never an allocation-graph estimate.
pub trait ByteSized {
    /// Deterministic byte size used for ring-buffer total-byte caps.
    fn byte_size(&self) -> usize;
}

/// Overhead the renderer attributes to every entry beyond message text:
/// level name, two tag brackets and a space separator. Fixed constant, so
/// admission bounds are stable across runs.
const ENTRY_OVERHEAD_BYTES: usize = 16;

impl ByteSized for LogEntry {
    fn byte_size(&self) -> usize {
        self.message.len()
            + self.subsystem.len()
            + self.vm_id.as_deref().map_or(0, |id| 3 + id.len()) // "vm:" + id
            + self.level.as_str().len()
            + ENTRY_OVERHEAD_BYTES
    }
}

#[cfg(test)]
mod tests {
    use alloc::{string::ToString, vec};

    use super::*;
    use crate::level::LogLevel;

    #[test]
    fn attribution_tags_follow_logger_render_order() {
        let entry = LogEntry::new(1, LogLevel::Info, "mux.qmp", "hello").with_vm_id("v1");
        assert_eq!(entry.attribution_tags(), vec!["vm:v1".to_string(), "mux.qmp".to_string()]);

        let no_vm = LogEntry::new(1, LogLevel::Info, "qemu", "hello");
        assert_eq!(no_vm.attribution_tags(), vec!["qemu".to_string()]);

        let bare = LogEntry::new(1, LogLevel::Info, "", "hello");
        assert!(bare.attribution_tags().is_empty());
    }

    #[test]
    fn byte_size_is_deterministic_and_grows_with_content() {
        let a = LogEntry::new(1, LogLevel::Info, "mux", "aaaa");
        let b = LogEntry::new(1, LogLevel::Info, "mux", "aaaaaaaaaa");
        assert!(b.byte_size() > a.byte_size());
        assert_eq!(a.byte_size(), b.byte_size().checked_sub(6).expect("6-byte delta"));
    }

    #[test]
    fn redacted_flag_defaults_false_and_setters_work() {
        let entry = LogEntry::new(1, LogLevel::Warn, "egress-proxy", "msg");
        assert!(!entry.redacted);
        let redacted = entry.clone().with_redacted();
        assert!(redacted.redacted);
        // Original unchanged (value semantics).
        assert!(!entry.redacted);
    }
}