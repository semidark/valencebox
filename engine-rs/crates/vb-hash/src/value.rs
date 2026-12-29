//! Minimal, order-preserving value model for the resolved `HostConfig` tree.
//!
//! This is deliberately *not* `serde_json::Value`:
//! - objects keep their members in a `Vec<(JsStr, Value)>` in the exact order
//!   given by construction/parsing. `serialize.rs` (the `stable()` +
//!   `JSON.stringify` equivalent) applies the two-phase JS key ordering at
//!   hash-input time, so the *storage* order must not be canonicalized by a
//!   BTreeMap like `serde_json::Value` does (verified via Context7: serde_json
//!   object maps are BTreeMaps that sort keys automatically).
//! - `Undefined` is representable, mirroring `configGenerationOf`'s
//!   `val !== undefined` guard (HASH-C4) and `JSON.stringify([undefined]) ===
//!   "[null]"` (HASH-C10). Construct-only, but part of the contract.
//! - Strings are `JsStr` (UTF-16 code units) so lone surrogates (HASH-C7) and
//!   supplementary-plane keys (HASH-C9) behave exactly as they do in JS.

use crate::jsstr::JsStr;

/// A JavaScript value as handled by `stable()` / `JSON.stringify`.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    /// `null` — retained and serialized as `null` (HASH-C4).
    Null,
    /// `undefined` — dropped as an object member; serialized as `null` inside
    /// an array (HASH-C4 / HASH-C10). Construct-only, never from JSON text.
    Undefined,
    Bool(bool),
    /// IEEE-754 double exactly as JS stores it, including `-0.0` and the
    /// nonfinites `NaN`/`±Infinity` (serialize as `null`).
    Number(f64),
    Str(JsStr),
    Array(Vec<Value>),
    /// Members in the order given at construction; `serialize` re-orders by
    /// the two-phase JS enumeration rule.
    Object(Vec<(JsStr, Value)>),
}

impl Value {
    pub fn str(s: &str) -> Value {
        Value::Str(JsStr::from_utf8(s))
    }

    pub fn str_utf16(units: &[u16]) -> Value {
        Value::Str(JsStr::from_utf16(units))
    }

    pub fn object(pairs: Vec<(&str, Value)>) -> Value {
        Value::Object(
            pairs
                .into_iter()
                .map(|(k, v)| (JsStr::from_utf8(k), v))
                .collect(),
        )
    }

    pub fn object_utf16_keys(pairs: Vec<(Vec<u16>, Value)>) -> Value {
        Value::Object(
            pairs
                .into_iter()
                .map(|(k, v)| (JsStr::from_utf16(&k), v))
                .collect(),
        )
    }

    pub fn array(items: Vec<Value>) -> Value {
        Value::Array(items)
    }

    /// True when this is `Value::Undefined`.
    pub fn is_undefined(&self) -> bool {
        matches!(self, Value::Undefined)
    }

    /// Look up a member by exact code-unit key (construction helper; the
    /// serializer does ordering, this just needs membership tests).
    pub fn get(&self, key: &str) -> Option<&Value> {
        match self {
            Value::Object(members) => {
                let want = JsStr::from_utf8(key);
                members
                    .iter()
                    .rev()
                    .find(|(k, _)| k.js_cmp(&want) == std::cmp::Ordering::Equal)
                    .map(|(_, v)| v)
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn get_returns_latest_duplicate_value() {
        let v = Value::object(vec![("a", Value::Number(1.0)), ("a", Value::Number(2.0))]);
        assert_eq!(v.get("a"), Some(&Value::Number(2.0)));
    }
}
