//! Structured VM conditions (M7, review W6-F-02): the oracle
//! `recordCondition`/`VmCondition` list (`vm-instance.ts:195-197`,
//! `shared/ipc.ts:14-23`) — named, coded, human-readable problems on the VM
//! that are not fatal, surfaced via `vm.get` and rendered by `vb ls` as
//! `name/code: message` lines.
//!
//! The list is bounded exactly like the oracle: a new condition pushes, and
//! the oldest entry is dropped once the list exceeds 32.

use std::sync::Mutex;

use crate::assembly::epoch_ms;

/// One recorded condition (`VmCondition`): `at` is epoch milliseconds, like
/// the oracle's `Date.now()`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VmCondition {
    /// Subsystem that raised it, e.g. `"port-forward"`.
    pub name: String,
    /// Stable machine code, e.g. `MUX_OPEN_FAILED`.
    pub code: String,
    /// Human-readable detail (port, guest target, underlying error).
    pub message: String,
    /// Epoch ms when the condition was recorded.
    pub at: u64,
}

/// Oracle `recordCondition` cap: keep the newest 32 entries.
pub const CONDITION_CAP: usize = 32;

/// A shared, bounded condition list. One per worker (`VmAssembly` owns it,
/// `WorkerCore` reads and records through it).
#[derive(Debug, Default)]
pub struct ConditionSink {
    inner: Mutex<Vec<VmCondition>>,
}

impl ConditionSink {
    /// An empty sink.
    #[must_use]
    pub fn new() -> Self {
        ConditionSink::default()
    }

    /// Record one condition with the current time (`recordCondition`:
    /// push, then drop the oldest entry past the cap).
    pub fn record(&self, name: impl Into<String>, code: impl Into<String>, message: impl Into<String>) {
        let condition = VmCondition {
            name: name.into(),
            code: code.into(),
            message: message.into(),
            at: epoch_ms(),
        };
        let mut inner = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.push(condition);
        if inner.len() > CONDITION_CAP {
            inner.remove(0);
        }
    }

    /// Snapshot of the recorded conditions, oldest first.
    #[must_use]
    pub fn snapshot(&self) -> Vec<VmCondition> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Helper for callers that only care whether anything was recorded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_in_order_and_caps_at_32() {
        let sink = ConditionSink::new();
        for i in 0..40 {
            sink.record("test", format!("C{i}"), format!("message {i}"));
        }
        let all = sink.snapshot();
        assert_eq!(all.len(), CONDITION_CAP);
        // The oldest eight fell off the front.
        assert_eq!(all[0].code, "C8");
        assert_eq!(all.last().map(|c| c.code.as_str()), Some("C39"));
        for c in &all {
            assert_eq!(c.name, "test");
            assert!(c.at > 0);
        }
    }
}
