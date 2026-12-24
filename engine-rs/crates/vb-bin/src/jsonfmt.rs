//! `JSON.stringify(value, null, 2)` — the exact 2-space pretty printer the
//! TS oracle uses for `meta.json` and `base-manifest.json`
//! (`registry.ts`: `JSON.stringify(meta, null, 2) + "\n"`).
//!
//! `vb-model`'s `json` module only has the compact serializer (the
//! config-generation hash input), so the indented form lives here. Member
//! order is the parser/construction order (objects are ordered pairs), which
//! is what `JSON.stringify` emits — no key canonicalization. Escapes and
//! number formatting are shared with the compact path (`json_escape` /
//! `json_number`), so both writers agree byte-for-byte on leaves.

use vb_model::json::{json_escape, json_number, Value};

fn write_value(out: &mut String, value: &Value, indent: usize) {
    match value {
        // The parser never produces `Undefined`; emit the JSON.stringify
        // leaf form anyway so the writer is total.
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&json_number(*n)),
        Value::Str(s) => {
            out.push('"');
            out.push_str(&json_escape(s));
            out.push('"');
        }
        Value::Arr(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push_str("[\n");
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(",\n");
                }
                out.push_str(&" ".repeat((indent + 1) * 2));
                write_value(out, item, indent + 1);
            }
            out.push('\n');
            out.push_str(&" ".repeat(indent * 2));
            out.push(']');
        }
        Value::Obj(members) => {
            if members.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push_str("{\n");
            for (i, (key, v)) in members.iter().enumerate() {
                if i > 0 {
                    out.push_str(",\n");
                }
                out.push_str(&" ".repeat((indent + 1) * 2));
                out.push('"');
                out.push_str(&json_escape(key));
                out.push_str("\": ");
                write_value(out, v, indent + 1);
            }
            out.push('\n');
            out.push_str(&" ".repeat(indent * 2));
            out.push('}');
        }
    }
}

/// `JSON.stringify(value, null, 2)`.
pub fn stringify_pretty(value: &Value) -> String {
    let mut out = String::new();
    write_value(&mut out, value, 0);
    out
}

/// `JSON.stringify(value, null, 2) + "\n"` — the exact on-disk form of
/// `meta.json` / `base-manifest.json`.
pub fn stringify_pretty_nl(value: &Value) -> String {
    let mut out = stringify_pretty(value);
    out.push('\n');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use vb_model::json::parse;

    #[test]
    fn scalars_and_empty_containers() {
        assert_eq!(stringify_pretty(&Value::Null), "null");
        assert_eq!(stringify_pretty(&Value::Bool(true)), "true");
        assert_eq!(stringify_pretty(&Value::Number(7.0)), "7");
        assert_eq!(stringify_pretty(&Value::Str("a\nb".into())), "\"a\\nb\"");
        assert_eq!(stringify_pretty(&Value::Arr(vec![])), "[]");
        assert_eq!(stringify_pretty(&Value::Obj(vec![])), "{}");
    }

    #[test]
    fn nested_indentation_matches_json_stringify() {
        // Byte-comparison against real Node output for this exact document:
        // {"a":1,"b":{"c":[1,2],"d":"x"},"e":[]}
        let src = r#"{"a":1,"b":{"c":[1,2],"d":"x"},"e":[]}"#;
        let v = parse(src).unwrap();
        let want = "{\n  \"a\": 1,\n  \"b\": {\n    \"c\": [\n      1,\n      2\n    ],\n    \
                    \"d\": \"x\"\n  },\n  \"e\": []\n}";
        assert_eq!(stringify_pretty(&v), want);
        assert!(stringify_pretty_nl(&v).ends_with("}\n"));
    }
}
