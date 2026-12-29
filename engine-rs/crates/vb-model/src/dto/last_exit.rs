//! Wire-DTO ↔ domain mapping for `state/last-exit`.
//!
//! TS oracle: `sandbox/src/core/state.ts` — `LastExit`, `parseLastExit`,
//! `formatLastExit`. The disposition in `contracts.md` CD-06 governs tolerance:
//!   - extra fields are ignored (tolerant readers stay tolerant, RS-01);
//!   - `at` only needs to be a string — non-date strings are accepted;
//!   - `exitCode` is not restricted to a nonnegative integer (may be fractional);
//!   - a non-number `exitCode` is dropped (treated as absent), not fatal;
//!   - unknown `kind` / `reason` / `failure` values, malformed JSON, and
//!     non-object top-level shapes fail closed to `None`.
//!
//! This module is the boundary that validates the raw wire once (RS-01); the
//! domain `LastExit` cannot be constructed with an invalid reason/failure.

use alloc::format;
use alloc::string::{String, ToString};

use crate::domain::{FailureKind, StopReason};
use crate::json::{json_escape, json_number, parse, Value};

/// The validated domain representation of a `last-exit` record.
#[derive(Clone, Debug, PartialEq)]
pub enum LastExit {
    Stopped { reason: StopReason, at: String },
    Failed { failure: FailureKind, exit_code: Option<f64>, at: String },
}

/// Parse the `state/last-exit` file contents. Returns `None` for anything
/// malformed or unknown (fail-closed — `state.ts` derived text: an unparseable
/// hint is treated as no hint, which later derives `stopped(worker-crash)`).
pub fn parse_last_exit(text: &str) -> Option<LastExit> {
    let value = parse(text).ok()?;
    match &value {
        // TS: `typeof obj !== "object" || obj === null || Array.isArray(obj)`
        // rejects non-objects. Only JSON objects reach this arm (arrays parse
        // to Value::Arr, null to Value::Null).
        Value::Obj(_) => {}
        _ => return None,
    }
    let at = value.get("at")?.as_str()?;

    match value.get("kind")?.as_str()? {
        "stopped" => {
            let reason = value
                .get("reason")?
                .as_str()
                .and_then(StopReason::parse)?;
            Some(LastExit::Stopped {
                reason,
                at: at.to_string(),
            })
        }
        "failed" => {
            let failure = value
                .get("failure")?
                .as_str()
                .and_then(FailureKind::parse)?;
            // Non-number exitCode is dropped (matches `typeof === "number" ? : undefined`).
            let exit_code = value.get("exitCode").and_then(Value::as_f64);
            Some(LastExit::Failed {
                failure,
                exit_code,
                at: at.to_string(),
            })
        }
        _ => None,
    }
}

/// Serialize a `LastExit` for atomic write to `state/last-exit`, matching
/// `JSON.stringify(exit)` key order and formatting in `state.ts`.
pub fn format_last_exit(exit: &LastExit) -> String {
    match exit {
        LastExit::Stopped { reason, at } => format!(
            r#"{{"kind":"stopped","reason":"{}","at":"{}"}}"#,
            reason.as_str(),
            json_escape(at)
        ),
        LastExit::Failed { failure, exit_code, at } => match exit_code {
            Some(ec) => format!(
                r#"{{"kind":"failed","failure":"{}","exitCode":{},"at":"{}"}}"#,
                failure.as_str(),
                json_number(*ec),
                json_escape(at)
            ),
            None => format!(
                r#"{{"kind":"failed","failure":"{}","at":"{}"}}"#,
                failure.as_str(),
                json_escape(at)
            ),
        },
    }
}
