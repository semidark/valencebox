//! M6-R1 — destructive-op data preservation.
//!
//! The host workspace is canonical only after the guest's final unison flush
//! has run. A stop that failed, timed out, or never reached the worker leaves
//! the workspace qcow2 as the only holder of recent guest edits, so the
//! destructive verbs (`rm`, and `rebuild` once it lands) must REFUSE and
//! preserve the VM dir until either a clean stop re-establishes durability or
//! the operator passes `--force-after-uncertain-sync`.
//!
//! Uncertainty is recorded durably as `<vm dir>/state/stop-uncertain.json`
//! (the same `state/` dir as `last-exit`) by the stop path, and is also
//! derived from the registry state itself (failed exit, worker crash, reaped,
//! host shutdown, orphaned QEMU) so a VM that died outside any `vb stop`
//! call is covered too. A clean stop (`stopped(user-stop)` or a never-booted
//! VM) clears the marker.

use std::path::{Path, PathBuf};

use vb_model::domain::{StopReason, VmState};
use vb_registry::state::VmStatus;

/// Marker file under `<vm dir>/state/`.
const MARKER_FILE: &str = "stop-uncertain.json";

/// Why the final sync is unconfirmed, already phrased for the refusal.
pub type Detail = String;

fn marker_path(vm_dir: &Path) -> PathBuf {
    vm_dir.join("state").join(MARKER_FILE)
}

/// Escape a reason string for the tiny hand-rolled JSON body (reasons are
/// CLI-authored, but keep the file parseable no matter what).
fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// Record that a stop path left the final guest→host sync unconfirmed.
pub fn record(vm_dir: &Path, reason: &str, recorded_at: &str) -> std::io::Result<()> {
    let path = marker_path(vm_dir);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let body = format!(
        "{{\"reason\":\"{}\",\"recordedAt\":\"{}\"}}\n",
        json_escape(reason),
        json_escape(recorded_at)
    );
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, body)?;
    std::fs::rename(&tmp, &path)
}

/// Read the recorded uncertainty reason. A marker that exists but does not
/// parse counts as uncertain (fail closed): its presence alone proves a stop
/// path recorded doubt.
pub fn read(vm_dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(marker_path(vm_dir)).ok()?;
    match vb_model::json::parse(&text) {
        Ok(value) => value
            .get("reason")
            .and_then(vb_model::json::Value::as_str)
            .map(|r| r.to_string())
            .or_else(|| Some("recorded stop uncertainty (marker unreadable)".to_string())),
        Err(_) => Some("recorded stop uncertainty (marker unreadable)".to_string()),
    }
}

/// Clear the marker after a stop confirmed the final sync.
pub fn clear(vm_dir: &Path) {
    let _ = std::fs::remove_file(marker_path(vm_dir));
}

/// Derive uncertainty from a derived VM status. `None` means the state
/// positively proves the last shutdown was clean (or the VM never booted).
/// Live states are the caller's problem (stop first), hence `None` here.
pub fn status_uncertainty(status: &VmStatus) -> Option<Detail> {
    match status.state {
        VmState::Failed => Some("the last worker run failed".to_string()),
        VmState::Orphaned => {
            Some("QEMU outlived its worker (no final guest flush ran)".to_string())
        }
        VmState::Stopped => match status.reason {
            // No reason ⇒ never booted: nothing to lose. user-stop ⇒ the
            // guest shut down gracefully, flush included.
            None | Some(StopReason::UserStop) => None,
            Some(reason) => Some(match reason {
                StopReason::WorkerCrash => "the worker died without a clean stop",
                StopReason::GraceTimeout => "the last stop timed out before the guest shut down",
                StopReason::Reaped => "the last run was force-reaped",
                StopReason::HostShutdown => "the host died while the VM was running",
                StopReason::Unknown => "the last stop outcome is unknown",
                StopReason::UserStop => "", // matched above
            }.to_string()),
        },
        VmState::Starting | VmState::Running | VmState::Stopping => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vb_model::domain::FailureKind;

    fn status(state: VmState, reason: Option<StopReason>) -> VmStatus {
        VmStatus {
            state,
            reason,
            failure: None,
            exit_code: None,
        }
    }

    fn tmp_vm_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "vb-uncertain-{}-{}-{}",
            tag,
            std::process::id(),
            {
                static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
                SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            }
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn record_read_clear_round_trip() {
        let dir = tmp_vm_dir("rt");
        assert_eq!(read(&dir), None);
        record(&dir, "stop grace window expired", "2026-12-24T00:00:00Z").unwrap();
        assert_eq!(read(&dir).as_deref(), Some("stop grace window expired"));
        clear(&dir);
        assert_eq!(read(&dir), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unreadable_marker_is_uncertain() {
        let dir = tmp_vm_dir("junk");
        std::fs::create_dir_all(dir.join("state")).unwrap();
        std::fs::write(dir.join("state").join(MARKER_FILE), "not json").unwrap();
        assert!(read(&dir).is_some());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn clean_states_are_certain() {
        assert_eq!(status_uncertainty(&status(VmState::Stopped, None)), None);
        assert_eq!(
            status_uncertainty(&status(VmState::Stopped, Some(StopReason::UserStop))),
            None
        );
        assert_eq!(status_uncertainty(&status(VmState::Running, None)), None);
    }

    #[test]
    fn dirty_states_are_uncertain() {
        let mut failed = status(VmState::Failed, None);
        failed.failure = Some(FailureKind::QemuExit);
        assert!(status_uncertainty(&failed).is_some());
        assert!(status_uncertainty(&status(VmState::Orphaned, None)).is_some());
        for reason in [
            StopReason::WorkerCrash,
            StopReason::GraceTimeout,
            StopReason::Reaped,
            StopReason::HostShutdown,
            StopReason::Unknown,
        ] {
            assert!(
                status_uncertainty(&status(VmState::Stopped, Some(reason))).is_some(),
                "{reason:?} must be uncertain"
            );
        }
    }
}
