//! The `JSON.stringify(stable(host))` equivalent (`docs/rewrite/hash-boundary.md`
//! §2) — compact JSON bytes exactly as V8 would emit, byte for byte.
//!
//! Two mechanisms from `spec.ts` `configGenerationOf` are reproduced:
//!
//! 1. **`stable()` object rebuild** — iterates `Object.keys(v).sort()`
//!    (default sort = UTF-16 code-unit order) and drops `undefined` members.
//!    Because objects are stored as an ordered member list (`value.rs`), the
//!    *storage* order is irrelevant: the final emitted order is fully
//!    determined here.
//! 2. **`JSON.stringify` enumeration** — canonical integer-index keys
//!    (`0`..`2^32-2`, no leading zeros) emit first in ascending numeric order,
//!    then the remaining keys in default-sort order (HASH-C5 pins `"9"`,
//!    `"10"`, `"02"` → `"9","10","02"`).
//!
//! Arrays are never sorted (HASH-C6); `undefined` array members serialize as
//! `null` (HASH-C10) while `undefined` object members are omitted (HASH-C4).

use crate::jsstr::JsStr;
use crate::number::number_to_string;
use crate::value::Value;

/// The largest canonical array index (`2^32 - 2`); `2^32 - 1` is reserved by
/// the JS array-index definition (`ToUint32` semantics), so `4294967294` is
/// the largest index `JSON.stringify` hoists.
const MAX_ARRAY_INDEX: u64 = 4_294_967_294;

/// Serialize `v` exactly like `JSON.stringify(stable(v))` (compact JSON,
/// UTF-8-encodeable bytes). Returns a `String` whose bytes equal the hash
/// input.
pub fn stable_stringify(v: &Value) -> String {
    let mut out = Vec::new();
    emit(v, &mut out, true);
    // The emitter only produces ASCII punctuation + valid UTF-8 for literal
    // runs, so the result is always valid UTF-8.
    String::from_utf8(out).expect("stable_stringify emits valid UTF-8")
}

/// Emit `v`. `canonical`: `true` for the top value being stringified.
/// `JSON.stringify` requires a sole element to be non-undefined; `stable()`
/// never produces `Undefined` at the root for our pipeline, and callers are
/// the only constructors — mirroring JS, an `Undefined` root emits nothing.
fn emit(v: &Value, out: &mut Vec<u8>, _canonical: bool) {
    match v {
        Value::Null | Value::Undefined => out.extend_from_slice(b"null"),
        Value::Bool(b) => out.extend_from_slice(if *b { b"true" } else { b"false" }),
        Value::Number(n) => {
            if n.is_finite() {
                out.extend_from_slice(number_to_string(*n).as_bytes());
            } else {
                // JSON.stringify: NaN / ±Infinity -> null.
                out.extend_from_slice(b"null");
            }
        }
        Value::Str(s) => s.emit_quoted(out),
        Value::Array(items) => {
            out.push(b'[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                // Arrays bypass the undefined guard: `undefined` -> `null`.
                emit(item, out, false);
            }
            out.push(b']');
        }
        Value::Object(members) => {
            out.push(b'{');
            let ordered = ordered_members(members);
            for (i, (key, val)) in ordered.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                key.emit_quoted(out);
                out.push(b':');
                emit(val, out, false);
            }
            out.push(b'}');
        }
    }
}

/// Apply the two-phase JS enumeration rule to a member list:
/// dropped `undefined` members first, then integer-index keys ascending, then
/// the rest in UTF-16 default-sort order.
fn ordered_members(members: &[(JsStr, Value)]) -> Vec<(&JsStr, &Value)> {
    let kept: Vec<&(JsStr, Value)> = members.iter().filter(|(_, v)| !v.is_undefined()).collect();

    let mut indices: Vec<(u64, &JsStr, &Value)> = Vec::new();
    let mut rest: Vec<(&JsStr, &Value)> = Vec::new();
    for (k, v) in kept {
        if let Some(idx) = canonical_index(k) {
            indices.push((idx, k, v));
        } else {
            rest.push((k, v));
        }
    }
    indices.sort_unstable_by_key(|(idx, _, _)| *idx);
    rest.sort_by(|a, b| a.0.js_cmp(b.0));

    indices
        .into_iter()
        .map(|(_, k, v)| (k, v))
        .chain(rest)
        .collect()
}

/// `Some(n)` when the key is a canonical array index (`"0"`..`"4294967294"`).
fn canonical_index(key: &JsStr) -> Option<u64> {
    let units = key.units();
    // Fast reject: digits only, no leading zero unless it is exactly "0".
    if units.is_empty() {
        return None;
    }
    if units.len() > 1 && units[0] == u16::from(b'0') {
        return None;
    }
    let mut n: u64 = 0;
    for u in units {
        if !(u16::from(b'0')..=u16::from(b'9')).contains(u) {
            return None;
        }
        n = n
            .saturating_mul(10)
            .saturating_add(u64::from(u - u16::from(b'0')));
    }
    if n <= MAX_ARRAY_INDEX {
        Some(n)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value::Value as V;

    #[test]
    fn c5_integer_index_hoist() {
        let u16s = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
        // Keys 9, 10, 02 -> emit "9","10","02" (indices first ascending,
        // then "02" which sorts after "10" lexically but came from sort()).
        let obj = V::object_utf16_keys(vec![
            (u16s("9"), V::Number(10.0)),
            (u16s("10"), V::Number(20.0)),
            (u16s("02"), V::Number(30.0)),
        ]);
        assert_eq!(stable_stringify(&obj), r#"{"9":10,"10":20,"02":30}"#);
    }

    #[test]
    fn c8_blank_key_sorts_first() {
        let obj = V::object(vec![
            ("b", V::Number(2.0)),
            ("", V::str("blank")),
            ("a", V::Number(1.0)),
        ]);
        assert_eq!(stable_stringify(&obj), r#"{"":"blank","a":1,"b":2}"#);
    }

    #[test]
    fn c9_utf16_key_sort() {
        let u16s = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
        let obj = V::object_utf16_keys(vec![
            (u16s("\u{1D531}"), V::str("val")), // "𝔱"
            (u16s("a"), V::Number(1.0)),
        ]);
        assert_eq!(stable_stringify(&obj), r#"{"a":1,"𝔱":"val"}"#);
    }

    #[test]
    fn object_undefined_omitted_array_undefined_null() {
        let obj = V::object(vec![("x", V::Undefined), ("y", V::Null)]);
        assert_eq!(stable_stringify(&obj), r#"{"y":null}"#);
        let arr = V::array(vec![V::Undefined, V::Number(1.0)]);
        assert_eq!(stable_stringify(&arr), r#"[null,1]"#);
    }

    #[test]
    fn nonfinite_serializes_as_null() {
        assert_eq!(stable_stringify(&V::Number(f64::INFINITY)), "null");
        assert_eq!(stable_stringify(&V::Number(f64::NEG_INFINITY)), "null");
        assert_eq!(stable_stringify(&V::Number(f64::NAN)), "null");
        assert_eq!(stable_stringify(&V::Number(-0.0)), "0");
    }
}
