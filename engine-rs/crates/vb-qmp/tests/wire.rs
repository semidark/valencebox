//! Wire-encoding tests: request lines must match the TS oracle byte for byte
//! (`sandbox/src/core/qmp.ts:111-113`), error text must match `qmp.ts:182`.

use vb_model::json::{parse, Value};
use vb_qmp::wire::{error_message, serialize_request, value_to_json};

#[test]
fn request_without_arguments_matches_ts() {
    assert_eq!(
        serialize_request("query-status", None, "1"),
        "{\"execute\":\"query-status\",\"id\":\"1\"}\n"
    );
}

#[test]
fn request_with_arguments_matches_ts_key_order() {
    let args = parse(r#"{"value":1048576}"#).unwrap();
    assert_eq!(
        serialize_request("balloon", Some(&args), "7"),
        "{\"execute\":\"balloon\",\"arguments\":{\"value\":1048576},\"id\":\"7\"}\n"
    );
}

#[test]
fn value_serialization_matches_json_stringify() {
    let v = parse(r#"{"a":[1,2.5,true,null,false],"b":"he\"llo\n","c":"ünicode","d":{}}"#).unwrap();
    assert_eq!(
        value_to_json(&v),
        r#"{"a":[1,2.5,true,null,false],"b":"he\"llo\n","c":"ünicode","d":{}}"#
    );
    // Integer-valued floats render without a decimal point (JSON.stringify).
    assert_eq!(value_to_json(&Value::Number(1.0)), "1");
    assert_eq!(value_to_json(&Value::Number(-0.0)), "0");
    assert_eq!(value_to_json(&Value::Arr(vec![])), "[]");
    assert_eq!(value_to_json(&Value::Obj(vec![])), "{}");
}

#[test]
fn control_characters_are_escaped_like_json_stringify() {
    // C0 controls (< 0x20) are escaped; U+007F is NOT (JSON.stringify only
    // mandates C0 escaping, and vb-model's json_escape matches that).
    let v = parse(r#""a\u0001b\u007fc""#).unwrap();
    assert_eq!(value_to_json(&v), "\"a\\u0001b\u{7f}c\"");
    // The remaining C0 escapes match JSON.stringify's short forms.
    let v = parse(r#""\b\t\n\f\r\"\\ ""#).unwrap();
    assert_eq!(value_to_json(&v), r#""\b\t\n\f\r\"\\ ""#);
}

#[test]
fn error_message_uses_em_dash_exactly() {
    // qmp.ts:182 — `QMP error: <class> — <desc>`, em dash U+2014.
    assert_eq!(
        error_message("CommandNotFound", "No such command"),
        "QMP error: CommandNotFound — No such command"
    );
    assert!(error_message("", "").contains('\u{2014}'));
}
