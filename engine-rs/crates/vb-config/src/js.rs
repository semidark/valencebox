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
//!   - [`decode_uri_component`]: `decodeURIComponent` incl. its `URIError`
//!     ("URI malformed") failure mode.
//!   - [`js_trim`], [`js_lowercase`], [`split_comma_ws`]: string helpers used
//!     by the no_proxy parser.
//!   - [`hostname_re`]: the oracle's `HOSTNAME_RE`.

use vb_model::json::{json_escape, json_number, Value};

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
            let parts: Vec<String> = items.iter().map(to_display_string).collect();
            parts.join(",")
        }
        Value::Obj(_) => "[object Object]".to_string(),
    }
}

/// `Buffer.from(s, "utf-8").toString("base64")` — standard alphabet with `=`
/// padding.
pub fn base64_encode(s: &str) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let bytes = s.as_bytes();
    let mut out = String::with_capacity((bytes.len() + 2) / 3 * 4);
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

/// `decodeURIComponent(s)`.
///
/// Decodes `%XX` byte escapes and reassembles UTF-8; returns `Err(())` where
/// JS throws `URIError: URI malformed` (invalid escape, truncated/invalid
/// UTF-8, or an encoded lone surrogate — all of which Rust's UTF-8 validation
/// rejects, matching JS).
pub fn decode_uri_component(s: &str) -> Result<String, ()> {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(());
            }
            let hi = hex_val(bytes[i + 1]).ok_or(())?;
            let lo = hex_val(bytes[i + 2]).ok_or(())?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| ())
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// JS `String.prototype.trim` — strips leading/trailing whitespace
/// (Unicode `White_Space` property, the same class JS `\s` uses for trim).
pub fn js_trim(s: &str) -> &str {
    s.trim_matches(|c: char| c.is_whitespace())
}

/// JS `String.prototype.toLowerCase` (Rust's `to_lowercase` matches JS
/// lowercase for the BMP characters reachable from config strings; locale
/// edge cases like Turkish dotless-i do not apply to JS `toLowerCase`).
pub fn js_lowercase(s: &str) -> String {
    s.to_lowercase()
}

/// Split on `/[,\s]+/` — the oracle's `spec.split(/[,\s]+/)` for the
/// no_proxy string form. `\s` is the Unicode whitespace class plus `,`.
pub fn split_comma_ws(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for c in s.chars() {
        if c == ',' || c.is_whitespace() {
            if !cur.is_empty() {
                out.push(core::mem::take(&mut cur));
            }
        } else {
            cur.push(c);
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// The oracle's `HOSTNAME_RE`:
/// `/^[a-z0-9]([a-z0-9-]*[a-z0-9])?(\.[a-z0-9]([a-z0-9-]*[a-z0-9])?)*$/`
///
/// Hand-rolled matcher: a hostname is one or more dot-separated labels; each
/// label starts and ends with `[a-z0-9]` and may contain `-` in between.
/// Input is assumed already lowercased (the oracle tests against the
/// lowercased entry after stripping a leading dot).
pub fn hostname_re(s: &str) -> bool {
    let mut label_start = true; // expecting a label at position 0 or after '.'
    for c in s.chars() {
        match c {
            '.' => {
                if label_start {
                    // Empty label (leading dot, "..", or trailing dot).
                    return false;
                }
                label_start = true;
            }
            'a'..='z' | '0'..='9' => {
                label_start = false;
            }
            '-' => {
                if label_start {
                    // Label may not start with '-'.
                    return false;
                }
            }
            _ => return false,
        }
    }
    // Must have consumed at least one label and not end right after a '.'.
    !s.is_empty() && !label_start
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
        // Non-finite numbers stringify as null (JS behavior).
        assert_eq!(stringify(&parse("1e400").unwrap()), "null");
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
    }

    #[test]
    fn decode_uri_component_semantics() {
        assert_eq!(decode_uri_component("p%40ss").unwrap(), "p@ss");
        assert_eq!(decode_uri_component("t%65st").unwrap(), "test");
        assert_eq!(decode_uri_component("plain").unwrap(), "plain");
        assert!(decode_uri_component("%zz").is_err());
        assert!(decode_uri_component("%").is_err());
        assert!(decode_uri_component("%2").is_err());
        // Encoded lone surrogate -> URI malformed in JS; invalid UTF-8 here.
        assert!(decode_uri_component("%ED%A0%80").is_err());
        // Valid multi-byte UTF-8 via escapes.
        assert_eq!(decode_uri_component("%C3%A9").unwrap(), "\u{e9}");
    }

    #[test]
    fn split_comma_ws_matches_oracle_regex() {
        assert_eq!(split_comma_ws("a, b,c  d"), vec!["a", "b", "c", "d"]);
        assert_eq!(split_comma_ws(",,"), Vec::<String>::new());
        assert_eq!(split_comma_ws("a,b"), vec!["a", "b"]);
        // Empty segments collapse (regex `+`).
        assert_eq!(split_comma_ws("10.0.0.0/8, ::1"), vec!["10.0.0.0/8", "::1"]);
    }

    #[test]
    fn hostname_re_matches_oracle() {
        assert!(hostname_re("a"));
        assert!(hostname_re("localhost"));
        assert!(hostname_re("a-b"));
        assert!(hostname_re("a.b.c"));
        assert!(hostname_re("0.1"));
        assert!(!hostname_re(""));
        assert!(!hostname_re("-a"));
        assert!(!hostname_re("a-"));
        assert!(!hostname_re("a..b"));
        assert!(!hostname_re("."));
        assert!(!hostname_re("a."));
        assert!(!hostname_re(".a"));
        assert!(!hostname_re("a_b"));
        assert!(!hostname_re("A")); // uppercase fails (input assumed lowercased)
        // The oracle routes "1.2.3" here (not an IP literal) and it PASSES the
        // regex — all-numeric dot-separated labels are valid hostnames.
        assert!(hostname_re("1.2.3"));
    }
}