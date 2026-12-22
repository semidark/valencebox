//! Integration tests for the minimal JSON parser (no third-party deps).

use vb_model::json::{json_escape, json_number, parse, Value};

#[test]
fn parses_scalars() {
    assert_eq!(parse("null").unwrap(), Value::Null);
    assert_eq!(parse("true").unwrap(), Value::Bool(true));
    assert_eq!(parse("false").unwrap(), Value::Bool(false));
    assert_eq!(parse("\"hello\"").unwrap(), Value::Str("hello".into()));
    assert_eq!(parse("42").unwrap(), Value::Number(42.0));
    assert_eq!(parse("-7.5").unwrap(), Value::Number(-7.5));
    assert_eq!(parse("1e3").unwrap(), Value::Number(1000.0));
    assert_eq!(parse("-0.0").unwrap(), Value::Number(-0.0));
    assert_eq!(parse("1E-2").unwrap(), Value::Number(0.01));
}

#[test]
fn parses_containers_and_nesting() {
    let v = parse(r#"{"a":1,"b":[true,null],"c":{"d":"e"}}"#).unwrap();
    assert_eq!(v.get("a"), Some(&Value::Number(1.0)));
    assert_eq!(v.get("b"), Some(&Value::Arr(vec![Value::Bool(true), Value::Null])));
    let c = v.get("c").unwrap();
    assert_eq!(c.get("d"), Some(&Value::Str("e".into())));
    assert_eq!(parse("[]").unwrap(), Value::Arr(vec![]));
    assert_eq!(parse("{}").unwrap(), Value::Obj(vec![]));
}

#[test]
fn rejects_malformed_input() {
    for malformed in [
        "",
        "{",
        "}",        // empty-ish structural error
        "[1,",      // trailing comma / unclosed
        "{\"a\"}",  // missing colon (key then no `:` then `}`… see grammar)
        "{\"a\":}", // missing value
        "tru",      // truncated literal
        "01",       // leading zero
        "1.",       // trailing dot
        ".5",       // leading dot
        "-",        // bare minus
        "1e",       // missing exponent digits
        "\"unterminated",
        "\"bad\\x\"",
        "\"ctrl\u{0007}char\"", // raw control char in string
        "{} extra", // trailing input
        "\"\\uD800\"", // lone high surrogate
        "\"\\uD800\\u0041\"", // high surrogate without low surrogate
    ]
    .into_iter()
    {
        let r = parse(malformed);
        assert!(r.is_err(), "expected error for {malformed:?}, got {r:?}");
    }
}

#[test]
fn duplicate_keys_resolve_to_last_like_js_parse() {
    let v = parse(r#"{"k":1,"k":2}"#).unwrap();
    assert_eq!(v.get("k"), Some(&Value::Number(2.0)));
}

#[test]
fn object_preserves_key_order() {
    // Order preservation matters for later config-generation hashing (HASH-C5).
    let v = parse(r#"{"b":1,"a":2,"9":3,"10":4,"02":5}"#).unwrap();
    match v {
        Value::Obj(pairs) => {
            let keys: Vec<&str> = pairs.iter().map(|(k, _)| k.as_str()).collect();
            assert_eq!(keys, ["b", "a", "9", "10", "02"]);
        }
        other => panic!("expected object, got {other:?}"),
    }
}

#[test]
fn string_escapes_and_surrogate_pairs() {
    assert_eq!(parse(r#""a\nb\tc\"d\\e\/""#).unwrap(), Value::Str("a\nb\tc\"d\\e/".into()));
    assert_eq!(parse(r#""\u0041""#).unwrap(), Value::Str("A".into()));
    // Surrogate pair → U+1F600 (😀).
    assert_eq!(parse(r#""\uD83D\uDE00""#).unwrap(), Value::Str("\u{1F600}".into()));
}

#[test]
fn json_escape_matches_json_stringify() {
    assert_eq!(json_escape("a\"b\\c"), "a\\\"b\\\\c");
    assert_eq!(json_escape("line1\nline2"), "line1\\nline2");
    assert_eq!(json_escape("tab\t"), "tab\\t");
    assert_eq!(json_escape("\u{0007}"), "\\u0007");
    assert_eq!(json_escape("plain"), "plain");
}

#[test]
fn json_number_matches_json_stringify_for_common_values() {
    assert_eq!(json_number(1.0), "1");
    assert_eq!(json_number(-3.0), "-3");
    assert_eq!(json_number(1.5), "1.5");
    assert_eq!(json_number(0.0), "0");
    assert_eq!(json_number(-0.0), "0");
    assert_eq!(json_number(100.0), "100");
}
