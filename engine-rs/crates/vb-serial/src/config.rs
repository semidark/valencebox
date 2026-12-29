// Bounded serial-console channel configuration (fail-closed validation).
//
// ARCHITECTURE.md §5: log/serial storage needs *explicit* size/admission
// limits — every bound lives in one config struct, and `validate()` rejects
// nonsensical values at construction (RS-06) instead of failing later or,
// worse, silently (a zero line width or an empty redaction secret would be
// pathological, not "permissive").
//
// The default values are deliberate model choices, not oracle transcriptions:
// the TS reference has no line discipline and its serial logfile is
// unbounded (`qemu.ts` VALENCEBOX_SERIAL_LOGFILE). Defaults keep a console
// usable while guaranteeing bounded memory (RS-05).

use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::redact::RedactionPolicy;

/// Default cap on one console line's content width, in bytes. Generous for
/// terminal output (kernel lines, login banners), small enough to bound a
/// runaway binary stream quickly.
pub const DEFAULT_MAX_LINE_BYTES: usize = 16 * 1024;

/// Default concurrent attach sessions per serial console. Mirrors the v1
/// oracle: `worker-main.ts` `attachActive` allows exactly one attach and
/// refuses a second ("already attached (single-attach v1 ...)").
pub const DEFAULT_MAX_ATTACH_SESSIONS: usize = 1;

/// Default cap on an attach session name, in bytes.
pub const DEFAULT_MAX_ATTACH_NAME_LEN: usize = 64;

/// What to do when a partial line reaches `max_line_bytes` without a
/// terminator (checked before the next content byte is appended).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineOverflow {
    /// Discard the over-wide partial line and keep consuming (a runaway
    /// binary stream must not force gigabytes of garbage into a log). The
    /// drop is observable (`LineOutcome::Overflow`), never silent.
    Drop,
    /// Emit the full-width chunk as a line and start a new one (preserves
    /// every byte; suits transports where truncation is worse than noise).
    ForceSplit,
}

/// Line-discipline configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LineConfig {
    /// Maximum content width of one line, in bytes. A line terminated at or
    /// below this width is never subject to the overflow policy; the pending
    /// buffer is bounded by this value plus at most one transient `\r`.
    pub max_line_bytes: usize,
    /// Overflow behavior once the width cap is hit mid-line.
    pub overflow: LineOverflow,
}

impl Default for LineConfig {
    fn default() -> Self {
        Self {
            max_line_bytes: DEFAULT_MAX_LINE_BYTES,
            overflow: LineOverflow::Drop,
        }
    }
}

/// Full serial-channel configuration: line bounds, redaction policy, and
/// attach admission. Validated once, fail-closed, by
/// [`SerialChannel::new`](crate::channel::SerialChannel::new).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SerialChannelConfig {
    /// Line width cap + overflow policy.
    pub line: LineConfig,
    /// Console/log redaction policy (secret literals, optional placeholder
    /// masking, marker).
    pub redaction: RedactionPolicy,
    /// Maximum concurrent attach sessions on this serial console
    /// (admission bound; default 1 = single-attach v1).
    pub max_attach_sessions: usize,
    /// Maximum attach session name length, in bytes.
    pub max_attach_name_len: usize,
}

impl Default for SerialChannelConfig {
    fn default() -> Self {
        Self {
            line: LineConfig::default(),
            redaction: RedactionPolicy::default(),
            max_attach_sessions: DEFAULT_MAX_ATTACH_SESSIONS,
            max_attach_name_len: DEFAULT_MAX_ATTACH_NAME_LEN,
        }
    }
}

impl SerialChannelConfig {
    /// Validate every bound; `Err` carries the first failure reason.
    ///
    /// Rejects: zero line width, zero attach capacity, zero name cap, and
    /// every [`RedactionPolicy`] problem (empty marker, control characters
    /// in the marker — which would corrupt line framing — and empty secret
    /// literals, which would match everywhere).
    pub fn validate(&self) -> Result<(), String> {
        if self.line.max_line_bytes == 0 {
            return Err("line.max_line_bytes must be >= 1".to_string());
        }
        if self.max_attach_sessions == 0 {
            return Err("max_attach_sessions must be >= 1".to_string());
        }
        if self.max_attach_name_len == 0 {
            return Err("max_attach_name_len must be >= 1".to_string());
        }
        self.redaction.validate()
    }

    /// Convenience: a config with the default bounds but an explicit set of
    /// secret literals to redact from console/log output.
    pub fn with_secrets(secrets: Vec<String>) -> Self {
        Self {
            redaction: RedactionPolicy::new(secrets),
            ..Self::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn defaults_are_bounded_and_single_attach() {
        let cfg = SerialChannelConfig::default();
        assert_eq!(cfg.line.max_line_bytes, DEFAULT_MAX_LINE_BYTES);
        assert_eq!(cfg.line.overflow, LineOverflow::Drop);
        assert_eq!(cfg.max_attach_sessions, 1);
        assert_eq!(cfg.max_attach_name_len, DEFAULT_MAX_ATTACH_NAME_LEN);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn zero_bounds_are_rejected() {
        let mut cfg = SerialChannelConfig::default();
        cfg.line.max_line_bytes = 0;
        assert!(cfg.validate().is_err());
        cfg = SerialChannelConfig::default();
        cfg.max_attach_sessions = 0;
        assert!(cfg.validate().is_err());
        cfg = SerialChannelConfig::default();
        cfg.max_attach_name_len = 0;
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn with_secrets_applies_policy_to_defaults() {
        let cfg = SerialChannelConfig::with_secrets(vec!["s3cr3t".to_string()]);
        assert!(cfg.validate().is_ok());
        assert_eq!(cfg.redaction.secrets(), &["s3cr3t".to_string()][..]);
    }
}