//! Rotation decision rule — when a log file should rotate, computed.
//!
//! ARCHITECTURE.md §5: log storage needs "explicit size/rotation/admission
//! limits". This module is the *decision* half only: given the policy, the
//! current file size and the size of the next write, it says whether the
//! file must be rotated before the write lands. The file operations
//! (rename, reopen, generation pruning) live in the worker I/O layer and
//! consume this verdict — nothing here touches a filesystem.
//!
//! Rules (deterministic, purely arithmetic on the supplied numbers — no
//! fs state is consulted):
//!
//! 1. A projected size (`current + incoming`) **above** `max_file_bytes`
//!    rotates (`RotationReason::SizeCap`). The arithmetic is unconditional:
//!    a file already over cap reports `Rotate` even for a zero-byte write
//!    (pruning oversized files belongs to the I/O layer).
//! 2. A single write **larger than** `max_file_bytes` cannot be prevented by
//!    rotating; it still reports `Rotate` (the caller must reject or split
//!    the oversized write — this module only decides rotation).
//! 3. A zero-byte file with a zero-byte write never rotates.

use core::fmt;

/// Why a rotation was decided.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RotationReason {
    /// The next write would exceed the size cap (or already exceeds it).
    SizeCap,
}

/// The rotation verdict for one prospective write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RotationDecision {
    /// Whether the active log file must be rotated before this write.
    pub rotate: bool,
    /// Reason when `rotate` is true.
    pub reason: Option<RotationReason>,
    /// Size the file would have after the write if it is NOT rotated
    /// (`current_size + incoming`), for logging/diagnostics.
    pub projected_size: u64,
}

impl RotationDecision {
    fn keep(current_size: u64, incoming: u64) -> RotationDecision {
        RotationDecision {
            rotate: false,
            reason: None,
            projected_size: current_size.saturating_add(incoming),
        }
    }
}

/// Size-cap rotation policy for one log file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RotationPolicy {
    /// Rotate before a write would take the file above this many bytes.
    pub max_file_bytes: u64,
    /// Number of rotated generations to retain (admission limit for the
    /// file side; pruning is performed by the I/O layer, decided here).
    pub max_files: u32,
}

impl RotationPolicy {
    /// Validate the policy shape. `max_file_bytes` must be ≥ 1 (a zero cap
    /// would demand rotation before every write, including empty ones).
    pub fn new(max_file_bytes: u64, max_files: u32) -> Result<RotationPolicy, String> {
        if max_file_bytes < 1 {
            return Err(alloc::string::String::from("rotation policy: max_file_bytes must be >= 1"));
        }
        Ok(RotationPolicy { max_file_bytes, max_files })
    }

    /// Decide whether an incoming write of `incoming_bytes` to a file
    /// currently `current_size_bytes` big requires rotation first.
    pub fn decide(&self, current_size_bytes: u64, incoming_bytes: u64) -> RotationDecision {
        if current_size_bytes == 0 && incoming_bytes == 0 {
            return RotationDecision::keep(0, 0);
        }
        // Saturating add: an absurd projected size still trips the cap.
        let projected = current_size_bytes.saturating_add(incoming_bytes);
        if projected > self.max_file_bytes {
            return RotationDecision {
                rotate: true,
                reason: Some(RotationReason::SizeCap),
                projected_size: projected,
            };
        }
        RotationDecision::keep(current_size_bytes, incoming_bytes)
    }

    /// Given `existing_files` rotated generations plus the active file, how
    /// many generations the I/O layer should prune after a rotation
    /// (`saturating_sub`; 0 means nothing to prune). The active file is not
    /// counted, matching "max_files = rotated generations retained".
    pub fn generations_to_prune(&self, existing_rotated_files: u32) -> u32 {
        existing_rotated_files.saturating_sub(self.max_files)
    }
}

impl fmt::Display for RotationReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RotationReason::SizeCap => f.write_str("size cap exceeded"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(cap: u64) -> RotationPolicy {
        RotationPolicy::new(cap, 3).expect("valid policy")
    }

    #[test]
    fn policy_rejects_zero_byte_cap() {
        assert!(RotationPolicy::new(0, 3).is_err());
        assert!(RotationPolicy::new(1, 0).is_ok()); // max_files 0 = keep none
    }

    #[test]
    fn under_cap_writes_never_rotate() {
        let p = policy(100);
        let d = p.decide(50, 40);
        assert!(!d.rotate);
        assert_eq!(d.reason, None);
        assert_eq!(d.projected_size, 90);
    }

    #[test]
    fn write_landing_exactly_on_the_cap_does_not_rotate() {
        let p = policy(100);
        let d = p.decide(80, 20);
        assert!(!d.rotate);
        assert_eq!(d.projected_size, 100);
    }

    #[test]
    fn write_crossing_the_cap_rotates() {
        let p = policy(100);
        let d = p.decide(80, 21);
        assert!(d.rotate);
        assert_eq!(d.reason, Some(RotationReason::SizeCap));
        assert_eq!(d.projected_size, 101);
    }

    #[test]
    fn single_oversized_write_still_reports_rotate() {
        // The write itself exceeds the cap: rotation cannot fix it, but the
        // decision must not claim "keep" — the caller rejects/splits.
        let p = policy(10);
        let d = p.decide(0, 999);
        assert!(d.rotate);
        assert_eq!(d.reason, Some(RotationReason::SizeCap));
    }

    #[test]
    fn empty_file_with_empty_write_never_rotates() {
        let p = policy(100);
        let d = p.decide(0, 0);
        assert!(!d.rotate);
        assert_eq!(d.projected_size, 0);
    }

    #[test]
    fn rotation_matrix_across_current_sizes() {
        let p = policy(64);
        // (current, incoming, expect_rotate)
        let matrix = [
            (0u64, 64u64, false),  // exactly fills
            (0, 65, true),         // first write over cap
            (63, 1, false),        // lands exactly on cap
            (63, 2, true),         // one byte over
            (64, 0, false),        // no write, full file: keep
            (128, 0, true),        // already over cap: the arithmetic alone
                                   // trips SizeCap (pruning an oversized
                                   // file is the I/O layer's job)
            (u64::MAX, 1, true),   // saturating projected size still trips
        ];
        for (current, incoming, expect) in matrix {
            let d = p.decide(current, incoming);
            assert_eq!(d.rotate, expect, "current={current} incoming={incoming}");
        }
    }

    #[test]
    fn generation_pruning_is_saturating() {
        let p = RotationPolicy::new(100, 3).expect("valid");
        assert_eq!(p.generations_to_prune(0), 0);
        assert_eq!(p.generations_to_prune(3), 0);
        assert_eq!(p.generations_to_prune(4), 1);
        assert_eq!(p.generations_to_prune(10), 7);
    }
}