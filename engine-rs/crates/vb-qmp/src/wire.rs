//! Wire encoding helpers for the QMP session model.
//!
//! Mirrors the TS oracle byte-for-byte where it matters:
//!   - request lines are built the way `JSON.stringify({ execute, arguments?,
//!     id }) + "\n"` emits them (`qmp.ts:111-113`), including key order;
//!   - the QMP error text is formatted the way `qmp.ts:182` rejects with
//!     `QMP error: <class> — <desc>` (em dash U+2014, spaces around it).
//!
//! Decoding itself is the tolerant `vb_model::json::parse` call in
//! [`crate::session`]; this module only serializes.
//!
//! Serialization covers the `JSON.stringify` surface QMP arguments need:
//! `null`/booleans, numbers via [`vb_model::json::json_number`] (JS number
//! rendering), strings via [`vb_model::json::json_escape`], and arrays/
//! objects in insertion order. Exotic float formatting is not a load-bearing
//! contract here (same limit as the `vb-model` exit-code formatter).

use alloc::string::{String, ToString};
use vb_model::json::{json_escape, json_number};

/// Serialize one QMP command request line exactly as the TS oracle emits it
/// (`qmp.ts:111-113`):
///
/// - with arguments: `{"execute":<cmd>,"arguments":<args>,"id":"<id>"}` + `\n`
/// - without arguments: `{"execute":<cmd>,"id":"<id>"}` + `\n`
///
/// The trailing `\n` is part of the returned line (NDJSON framing).
pub fn serialize_request(cmd: &str, args: Option<&vb_model::json::Value>, id: &str) -> String {
    let mut out = String::new();
    out.push_str("{\"execute\":\"");
    out.push_str(&json_escape(cmd));
    out.push('"');
    if let Some(args) = args {
        out.push_str(",\"arguments\":");
        out.push_str(&value_to_json(args));
    }
    out.push_str(",\"id\":");
    out.push('"');
    out.push_str(&json_escape(id));
    out.push_str("\"}\n");
    out
}

/// Serialize a [`vb_model::json::Value`] the way `JSON.stringify` would for
/// the subset QMP arguments carry. Object key order is preserved (the model
/// stores ordered pairs).
pub fn value_to_json(v: &vb_model::json::Value) -> String {
    match v {
        vb_model::json::Value::Null => "null".to_string(),
        vb_model::json::Value::Bool(true) => "true".to_string(),
        vb_model::json::Value::Bool(false) => "false".to_string(),
        vb_model::json::Value::Number(n) => json_number(*n),
        vb_model::json::Value::Str(s) => {
            let mut out = String::with_capacity(s.len() + 2);
            out.push('"');
            out.push_str(&json_escape(s));
            out.push('"');
            out
        }
        vb_model::json::Value::Arr(items) => {
            let mut out = String::from("[");
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&value_to_json(item));
            }
            out.push(']');
            out
        }
        vb_model::json::Value::Obj(fields) => {
            let mut out = String::from("{");
            for (i, (key, val)) in fields.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push('"');
                out.push_str(&json_escape(key));
                out.push_str("\":");
                out.push_str(&value_to_json(val));
            }
            out.push('}');
            out
        }
    }
}

/// Format a QMP error reply exactly as the TS oracle rejects with it
/// (`qmp.ts:182`): `QMP error: <class> — <desc>` — em dash U+2014 with one
/// space on each side.
pub fn error_message(class: &str, desc: &str) -> String {
    let mut out = String::from("QMP error: ");
    out.push_str(class);
    out.push_str(" \u{2014} ");
    out.push_str(desc);
    out
}
