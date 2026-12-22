//! Integration tests for tolerant `state/last-exit` DTO parsing and formatting
//! (contracts.md CD-06 / state.ts parseLastExit / formatLastExit).

use vb_model::dto::last_exit::{format_last_exit, parse_last_exit, LastExit};
use vb_model::domain::{FailureKind, StopReason};

fn stopped(reason: StopReason, at: &str) -> LastExit {
    LastExit::Stopped {
        reason,
        at: at.into(),
    }
}

fn failed(failure: FailureKind, exit_code: Option<f64>, at: &str) -> LastExit {
    LastExit::Failed {
        failure,
        exit_code,
        at: at.into(),
    }
}

#[test]
fn parses_valid_stopped() {
    assert_eq!(
        parse_last_exit(r#"{"kind":"stopped","reason":"user-stop","at":"2024-01-01T00:00:00.000Z"}"#),
        Some(stopped(StopReason::UserStop, "2024-01-01T00:00:00.000Z"))
    );
}

#[test]
fn parses_valid_failed_with_exit_code() {
    assert_eq!(
        parse_last_exit(r#"{"kind":"failed","failure":"qemu-exit","exitCode":1,"at":"2024-01-01T00:00:00Z"}"#),
        Some(failed(FailureKind::QemuExit, Some(1.0), "2024-01-01T00:00:00Z"))
    );
}

#[test]
fn ignores_extra_fields_but_stays_tolerant() {
    // CD-06/RS-01: extra fields are dropped, not a reason to reject.
    assert_eq!(
        parse_last_exit(r#"{"kind":"stopped","reason":"reaped","at":"x","extra":123,"nested":{"a":1}}"#),
        Some(stopped(StopReason::Reaped, "x"))
    );
}

#[test]
fn tolerates_non_date_at_strings() {
    // CD-06: `at` only needs to be a string.
    assert_eq!(
        parse_last_exit(r#"{"kind":"failed","failure":"config-error","at":"not a date at all"}"#),
        Some(failed(FailureKind::ConfigError, None, "not a date at all"))
    );
}

#[test]
fn tolerates_fractional_exit_code() {
    // CD-06: exit codes are not restricted to nonnegative integers.
    assert_eq!(
        parse_last_exit(r#"{"kind":"failed","failure":"qemu-exit","exitCode":1.5,"at":"x"}"#),
        Some(failed(FailureKind::QemuExit, Some(1.5), "x"))
    );
}

#[test]
fn non_number_exit_code_is_dropped_not_fatal() {
    // Matches `typeof === "number" ? exitCode : undefined` — record still valid.
    assert_eq!(
        parse_last_exit(r#"{"kind":"failed","failure":"boot-timeout","exitCode":"oops","at":"x"}"#),
        Some(failed(FailureKind::BootTimeout, None, "x"))
    );
}

#[test]
fn rejects_unknown_kinds_and_variants() {
    assert_eq!(parse_last_exit(r#"{"kind":"unknown","at":"x"}"#), None);
    assert_eq!(parse_last_exit(r#"{"kind":"stopped","reason":"bogus","at":"x"}"#), None);
    assert_eq!(parse_last_exit(r#"{"kind":"failed","failure":"bogus","at":"x"}"#), None);
    assert_eq!(parse_last_exit(r#"{"kind":"stopped","at":"x"}"#), None);
    assert_eq!(parse_last_exit(r#"{"kind":"failed","at":"x"}"#), None);
}

#[test]
fn rejects_missing_or_non_string_at() {
    assert_eq!(parse_last_exit(r#"{"kind":"stopped","reason":"user-stop"}"#), None);
    assert_eq!(parse_last_exit(r#"{"kind":"stopped","reason":"user-stop","at":5}"#), None);
    assert_eq!(parse_last_exit(r#"{"kind":"stopped","reason":"user-stop","at":null}"#), None);
}

#[test]
fn rejects_malformed_json_and_non_object_top_level() {
    for malformed in [
        "{",
        r#"{"kind":"stopped""#,
        r#"{"kind":"stopped","reason":}"#,
        "not json",
        "",
        "[]",
        "[1]",
        "null",
        "42",
        "\"a string\"",
        "{} extra",
    ] {
        assert_eq!(
            parse_last_exit(malformed),
            None,
            "expected None for {malformed:?}"
        );
    }
}

#[test]
fn formats_stopped() {
    assert_eq!(
        format_last_exit(&stopped(StopReason::GraceTimeout, "2024-05-05T00:00:00Z")),
        r#"{"kind":"stopped","reason":"grace-timeout","at":"2024-05-05T00:00:00Z"}"#
    );
}

#[test]
fn formats_failed_with_and_without_exit_code() {
    assert_eq!(
        format_last_exit(&failed(FailureKind::QemuExit, Some(1.0), "2024-01-01T00:00:00Z")),
        r#"{"kind":"failed","failure":"qemu-exit","exitCode":1,"at":"2024-01-01T00:00:00Z"}"#
    );
    assert_eq!(
        format_last_exit(&failed(FailureKind::ConfigError, None, "2024-01-01T00:00:00Z")),
        r#"{"kind":"failed","failure":"config-error","at":"2024-01-01T00:00:00Z"}"#
    );
}

#[test]
fn formats_integer_and_fractional_exit_codes() {
    assert_eq!(
        format_last_exit(&failed(FailureKind::QemuExit, Some(2.0), "x")),
        r#"{"kind":"failed","failure":"qemu-exit","exitCode":2,"at":"x"}"#
    );
    assert_eq!(
        format_last_exit(&failed(FailureKind::QemuExit, Some(1.5), "x")),
        r#"{"kind":"failed","failure":"qemu-exit","exitCode":1.5,"at":"x"}"#
    );
}

#[test]
fn format_escapes_at() {
    assert_eq!(
        format_last_exit(&stopped(StopReason::UserStop, "a\"b\nc")),
        r#"{"kind":"stopped","reason":"user-stop","at":"a\"b\nc"}"#
    );
}
