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
//!
//! One derived failure is NOT uncertain: a `failed(config-error)` run died in
//! the worker's §2 gates / §3 pre-spawn phase, before QEMU ever spawned — the
//! guest never booted, so it cannot hold edits the host lacks (see
//! [`status_uncertainty`]). A refused `vb start` therefore leaves the previous
//! stop's certainty standing instead of stranding the VM behind
//! `--force-after-uncertain-sync`.

use std::io::Write;
use std::path::{Path, PathBuf};

use vb_model::domain::{FailureKind, StopReason, VmState};
use vb_registry::state::VmStatus;

/// Marker file under `<vm dir>/state/`.
const MARKER_FILE: &str = "stop-uncertain.json";

/// Per-writer atomic counter for the tmp-file suffix (L3 — the oracle's
/// `writeFileAtomic` uses a pid-unique tmp so concurrent writers never race
/// the same fixed name; the seq breaks pid reuse within one process).
static TMP_SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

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
/// Written durably (fsync before the rename makes it visible) through a
/// pid+seq-unique tmp file, so a concurrent writer can never clobber this
/// write mid-way (L3, oracle `writeFileAtomic`).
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
    let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = path.with_file_name(format!("{MARKER_FILE}.{}.{seq}.tmp", std::process::id()));
    {
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(body.as_bytes())?;
        // L3 durability: flush data + metadata to disk before the rename
        // promotes the tmp to the marker (no crash-window loss).
        file.sync_all()?;
    }
    std::fs::rename(&tmp, &path)
}

/// Read the recorded uncertainty reason. `None` only when the marker file is
/// absent (fresh VM / never uncertain). A marker that EXISTS but cannot be
/// read (EACCES/ENOTDIR/EIO — L2) or parsed counts as uncertain (fail
/// closed): its presence alone proves a stop path recorded doubt.
pub fn read(vm_dir: &Path) -> Option<String> {
    let text = match std::fs::read_to_string(marker_path(vm_dir)) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
        Err(_) => {
            return Some("recorded stop uncertainty (marker unreadable)".to_string());
        }
    };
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
        VmState::Failed => match status.failure {
            // `failed(config-error)` is a pre-QEMU-spawn death (the §2
            // config-load/base-hash gates in the worker, or §3 pre-spawn /
            // child-spawn errors — the guest never booted, so no guest edit
            // can exist). The previous clean stop's certainty stands: a
            // refused `vb start` must not leave the VM refusing `rebuild`/
            // `rm` without the override.
            Some(FailureKind::ConfigError) => None,
            // Every post-boot failure (QemuExit, BootTimeout) may have left
            // edits in the workspace qcow2 — uncertain, exactly as before.
            _ => Some("the last worker run failed".to_string()),
        },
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
        // Parse garbage: the marker's presence alone proves doubt.
        let dir = tmp_vm_dir("junk");
        std::fs::create_dir_all(dir.join("state")).unwrap();
        std::fs::write(dir.join("state").join(MARKER_FILE), "not json").unwrap();
        assert!(read(&dir).is_some());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unreadable_marker_file_refuses_not_absent() {
        // L2: a read I/O error (here: the marker path is a directory, so
        // read_to_string yields EISDIR, not NotFound) must be uncertainty,
        // NOT treated as "no marker".
        let dir = tmp_vm_dir("eisdir");
        std::fs::create_dir_all(dir.join("state").join(MARKER_FILE)).unwrap();
        assert_eq!(
            read(&dir).as_deref(),
            Some("recorded stop uncertainty (marker unreadable)")
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn record_leaves_no_tmp_leftover() {
        // L3: the unique tmp is renamed away; nothing partial stays behind.
        let dir = tmp_vm_dir("l3");
        record(&dir, "reason", "2026-12-24T00:00:00Z").unwrap();
        let state = dir.join("state");
        let leftovers: Vec<String> = std::fs::read_dir(&state)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "tmp file must be renamed into place: {leftovers:?}"
        );
        assert_eq!(read(&dir).as_deref(), Some("reason"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn concurrent_records_do_not_clobber_each_other() {
        // L3: two writers on the same marker each own a unique tmp, so both
        // records succeed and the final marker is one complete body.
        let dir = tmp_vm_dir("l3c");
        let t1_dir = dir.clone();
        let t2_dir = dir.clone();
        let t1 = std::thread::spawn(move || {
            record(&t1_dir, "first", "2026-12-24T00:00:00Z").unwrap();
        });
        let t2 = std::thread::spawn(move || {
            record(&t2_dir, "second", "2026-12-24T00:00:00Z").unwrap();
        });
        t1.join().unwrap();
        t2.join().unwrap();
        let reason = read(&dir).expect("marker present");
        assert!(
            reason == "first" || reason == "second",
            "marker is a complete record, got: {reason:?}"
        );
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
        // A gate-refused start recorded `failed(config-error)` before QEMU
        // ever spawned: no guest edits can exist, certainty stands.
        let mut refused = status(VmState::Failed, None);
        refused.failure = Some(FailureKind::ConfigError);
        assert_eq!(status_uncertainty(&refused), None);
    }

    #[test]
    fn dirty_states_are_uncertain() {
        let mut failed = status(VmState::Failed, None);
        failed.failure = Some(FailureKind::QemuExit);
        assert!(status_uncertainty(&failed).is_some());
        // BootTimeout = QEMU ran but the guest never came up — the guest may
        // have touched the workspace disk, so it stays uncertain.
        let mut boot = status(VmState::Failed, None);
        boot.failure = Some(FailureKind::BootTimeout);
        assert!(status_uncertainty(&boot).is_some());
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
