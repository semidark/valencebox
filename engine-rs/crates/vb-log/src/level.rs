//! Severity levels — port of `logger.ts` `LogLevel` / `LEVEL_ORDER`.
//!
//! The legacy logger drops lines below its configured threshold
//! (default `info`; `VERBOSE=1` → `debug`). This module keeps the same
//! four-level ordering and expresses filtering as a pure predicate.

use core::fmt;

/// Log severity, ordered low → high exactly like `logger.ts`
/// `LEVEL_ORDER` (`debug: 0, info: 1, warn: 2, error: 3`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LogLevel {
    Debug,
    Info,
    Warn,
    Error,
}

impl LogLevel {
    /// Numeric rank; higher is more severe (`LEVEL_ORDER` in logger.ts).
    pub fn rank(self) -> u8 {
        match self {
            LogLevel::Debug => 0,
            LogLevel::Info => 1,
            LogLevel::Warn => 2,
            LogLevel::Error => 3,
        }
    }

    /// The lowercase wire name used in rendered lines / configs.
    pub fn as_str(self) -> &'static str {
        match self {
            LogLevel::Debug => "debug",
            LogLevel::Info => "info",
            LogLevel::Warn => "warn",
            LogLevel::Error => "error",
        }
    }

    /// Parse a config/wire name (case-insensitive), mirroring the TS union.
    pub fn parse(name: &str) -> Option<LogLevel> {
        match name.to_ascii_lowercase().as_str() {
            "debug" => Some(LogLevel::Debug),
            "info" => Some(LogLevel::Info),
            "warn" => Some(LogLevel::Warn),
            "error" => Some(LogLevel::Error),
            _ => None,
        }
    }

    /// Severity filtering predicate (`emit` in logger.ts): a line passes
    /// when its level is at or above `threshold`.
    pub fn passes(self, threshold: LogLevel) -> bool {
        self.rank() >= threshold.rank()
    }

    /// The default threshold from logger.ts (`info` unless verbose).
    pub fn default_threshold() -> LogLevel {
        LogLevel::Info
    }
}

impl fmt::Display for LogLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::LogLevel;

    #[test]
    fn severity_ordering_matches_logger_levels() {
        assert!(LogLevel::Debug.rank() < LogLevel::Info.rank());
        assert!(LogLevel::Info.rank() < LogLevel::Warn.rank());
        assert!(LogLevel::Warn.rank() < LogLevel::Error.rank());
        // Ord derive agrees with rank.
        assert!(LogLevel::Debug < LogLevel::Error);
    }

    #[test]
    fn threshold_filtering_drops_below_and_keeps_at_or_above() {
        let threshold = LogLevel::Info;
        assert!(!LogLevel::Debug.passes(threshold));
        assert!(LogLevel::Info.passes(threshold));
        assert!(LogLevel::Warn.passes(threshold));
        assert!(LogLevel::Error.passes(threshold));
    }

    #[test]
    fn debug_threshold_keeps_everything() {
        for level in [LogLevel::Debug, LogLevel::Info, LogLevel::Warn, LogLevel::Error] {
            assert!(level.passes(LogLevel::Debug), "{level} dropped at debug threshold");
        }
    }

    #[test]
    fn error_threshold_keeps_only_error() {
        assert!(!LogLevel::Warn.passes(LogLevel::Error));
        assert!(LogLevel::Error.passes(LogLevel::Error));
    }

    #[test]
    fn parse_round_trips_wire_names() {
        for level in [LogLevel::Debug, LogLevel::Info, LogLevel::Warn, LogLevel::Error] {
            assert_eq!(LogLevel::parse(level.as_str()), Some(level));
            assert_eq!(LogLevel::parse(&level.as_str().to_uppercase()), Some(level));
        }
        assert_eq!(LogLevel::parse("trace"), None);
        assert_eq!(LogLevel::parse(""), None);
    }
}