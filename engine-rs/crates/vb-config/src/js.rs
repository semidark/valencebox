//! JavaScript value-coercion semantics needed by the oracle's error templates.
//!
//! The TS oracle interpolates raw values into error messages with
//! `JSON.stringify(...)` and `${...}` (implicit `ToString`), tests values
//! against regexes (which coerce via `ToString`), and percent-decodes with
//! `decodeURIComponent`. Those coercions are observable behavior (the exact
//! error text is the contract), so they are reimplemented here:
//!
//!   - [`stringify`] / [`stringify_opt`]: `JSON.stringify` of a parsed value
//!     (`undefined` has no JSON representation; the oracle's templates show
//!     the literal `undefined` for missing fields).
//!   - [`to_display_string`]: JS `ToString` coercion (used by `${x}`
//!     interpolation, `String(x)`, regex `.test(x)` coercion, and the
//!     `new URL(x)` argument coercion in `parseUpstreamProxy`).
//!   - [`base64_encode`]: `Buffer.from(s, "utf-8").toString("base64")`.
//!
//! M-06 (REVIEW-2026-12-28): the string-level helpers the upstream/no_proxy
//! parsers needed ([`vb_egress::js`]`::js_trim`, `js_lowercase`,
//! `js_number`, `js_is_integer`, `split_comma_ws`, `hostname_re`,
//! `decode_uri_component`) moved to `vb-egress` — the parsers themselves
//! live there now (the single oracle-faithful stack shared with the worker
//! boot path). [`js_is_integer`] is re-exported here for the validators.

use vb_model::json::{json_escape, json_number, Value};

/// `Number.isInteger` — re-exported from the shared `vb-egress` module (M-06:
/// the parser stack lives there; the validators here use the same check).
pub use vb_egress::js::js_is_integer;

/// `JSON.stringify(v)` for a parsed JSON value.
///
/// Matches the observable subset of `JSON.stringify` that the oracle's error
/// templates can hit: insertion key order (no sorting), integer-valued numbers
/// without a decimal point, `null`/`true`/`false` literals, and `JSON.stringify`
/// string escaping. Non-finite numbers serialize as `null` (JS behavior:
/// `JSON.stringify(Infinity) === "null"`).
pub fn stringify(v: &Value) -> String {
    match v {
        Value::Null => "null".to_string(),
        Value::Bool(b) => if *b { "true" } else { "false" }.to_string(),
        Value::Number(n) => {
            if n.is_finite() {
                json_number(*n)
            } else {
                // JSON.stringify(Infinity | -Infinity | NaN) === "null"
                "null".to_string()
            }
        }
        Value::Str(s) => format!("\"{}\"", json_escape(s)),
        Value::Arr(items) => {
            let parts: Vec<String> = items.iter().map(stringify).collect();
            format!("[{}]", parts.join(","))
        }
        Value::Obj(fields) => {
            let parts: Vec<String> = fields
                .iter()
                .map(|(k, v)| format!("\"{}\":{}", json_escape(k), stringify(v)))
                .collect();
            format!("{{{}}}", parts.join(","))
        }
    }
}

/// `JSON.stringify(v)` where a missing key renders as the literal `undefined`
/// (the oracle interpolates `${JSON.stringify(fwd.guestPort)}` etc., and a
/// missing field shows as `undefined`).
pub fn stringify_opt(v: Option<&Value>) -> String {
    match v {
        Some(v) => stringify(v),
        None => "undefined".to_string(),
    }
}

/// JS `ToString` coercion of a parsed JSON value.
///
/// Used wherever the oracle relies on implicit string coercion:
/// `${x}` template interpolation, `String(x)`, `regex.test(x)`, and the
/// `new URL(x)` argument coercion inside `parseUpstreamProxy`.
///
/// Mirrors JS: objects → `[object Object]`; arrays → element-wise `ToString`
/// joined with `,` (so `[]` → `""` and `[1, 2]` → `"1,2"`).
pub fn to_display_string(v: &Value) -> String {
    match v {
        Value::Null => "null".to_string(),
        Value::Bool(b) => if *b { "true" } else { "false" }.to_string(),
        Value::Number(n) => {
            if n.is_finite() {
                json_number(*n)
            } else {
                // String(Infinity) === "Infinity", String(NaN) === "NaN"
                if n.is_nan() {
                    "NaN".to_string()
                } else if *n > 0.0 {
                    "Infinity".to_string()
                } else {
                    "-Infinity".to_string()
                }
            }
        }
        Value::Str(s) => s.clone(),
        Value::Arr(items) => {
            // Array.prototype.toString delegates to join(","), which maps
            // null/undefined elements to "" (String([null]) === "", whereas
            // the direct coercion String(null) === "null").
            let parts: Vec<String> = items
                .iter()
                .map(|item| match item {
                    Value::Null => String::new(),
                    other => to_display_string(other),
                })
                .collect();
            parts.join(",")
        }
        Value::Obj(_) => "[object Object]".to_string(),
    }
}

/// `Buffer.from(s, "utf-8").toString("base64")` — standard alphabet with `=`
/// padding. (Kept for the vb-config API surface; the parser stack uses the
/// byte-identical `vb_egress::base64::encode`.)
pub fn base64_encode(s: &str) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[(n >> 18) as usize & 0x3f] as char);
        out.push(ALPHABET[(n >> 12) as usize & 0x3f] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[(n >> 6) as usize & 0x3f] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[n as usize & 0x3f] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use vb_model::json::parse;

    #[test]
    fn stringify_matches_json_stringify_shapes() {
        assert_eq!(stringify(&parse("{}").unwrap()), "{}");
        assert_eq!(stringify(&parse("{\"a\":1,\"b\":\"x\"}").unwrap()), "{\"a\":1,\"b\":\"x\"}");
        assert_eq!(stringify(&parse("[1,2.5,true,null,\"s\"]").unwrap()), "[1,2.5,true,null,\"s\"]");
        assert_eq!(stringify(&parse("2048").unwrap()), "2048");
        assert_eq!(stringify(&parse("-0").unwrap()), "0");
        assert_eq!(stringify(&parse("null").unwrap()), "null");
        assert_eq!(stringify(&parse("true").unwrap()), "true");
        assert_eq!(stringify_opt(None), "undefined");
        assert_eq!(stringify_opt(Some(&parse("null").unwrap())), "null");
        // Key insertion order is preserved (no sorting).
        assert_eq!(
            stringify(&parse("{\"b\":1,\"a\":2}").unwrap()),
            "{\"b\":1,\"a\":2}"
        );
        // String escaping.
        assert_eq!(stringify(&parse("\"a\\\"b\"").unwrap()), "\"a\\\"b\"");
        // Non-finite numbers stringify as null (JS behavior). M-05: the
        // parser rejects non-finite literals outright now, so construct the
        // value directly.
        assert_eq!(stringify(&Value::Number(f64::INFINITY)), "null");
        assert_eq!(stringify(&Value::Number(f64::NAN)), "null");
    }

    #[test]
    fn to_display_string_matches_js_string() {
        assert_eq!(to_display_string(&parse("null").unwrap()), "null");
        assert_eq!(to_display_string(&parse("true").unwrap()), "true");
        assert_eq!(to_display_string(&parse("5").unwrap()), "5");
        assert_eq!(to_display_string(&parse("\"x\"").unwrap()), "x");
        assert_eq!(to_display_string(&parse("{}").unwrap()), "[object Object]");
        assert_eq!(to_display_string(&parse("[]").unwrap()), "");
        assert_eq!(to_display_string(&parse("[1,2]").unwrap()), "1,2");
        assert_eq!(to_display_string(&parse("[null]").unwrap()), "");
    }

    #[test]
    fn base64_matches_node_buffer() {
        // Values captured from Node: Buffer.from(s, "utf-8").toString("base64")
        assert_eq!(base64_encode("user:pass"), "dXNlcjpwYXNz");
        assert_eq!(base64_encode("user:"), "dXNlcjo=");
        assert_eq!(base64_encode(":pw"), "OnB3");
        assert_eq!(base64_encode("a@b:"), "YUBiOg==");
        assert_eq!(base64_encode("USER:p@ss"), "VVNFUjpwQHNz");
        assert_eq!(base64_encode(""), "");
        assert_eq!(base64_encode("f"), "Zg==");
        assert_eq!(base64_encode("fo"), "Zm8=");
        assert_eq!(base64_encode("foo"), "Zm9v");
        assert_eq!(base64_encode("f\u{e9}o"), "ZsOpbw==");
        // The re-exported vb-egress encoder is byte-identical (M-06: the
        // parser stack and this module must not diverge).
        for s in ["user:pass", "", "f", "fo", "foo", "f\u{e9}o", "a@b:", "USER:p@ss"] {
            assert_eq!(base64_encode(s), vb_egress::base64::encode(s.as_bytes()), "mismatch for {s:?}");
        }
    }
}