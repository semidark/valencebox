//! Minimal JSON string-field extraction for QMP request lines.
//!
//! The fake is a QMP *server*: it only needs the `execute` command name and
//! the correlation `id` from request lines the vb-qmp client emits as
//! `{"execute":"<cmd>","arguments":{...},"id":"<id>"}` (vb-qmp
//! `wire::serialize_request`). A full JSON parser is deliberately not
//! pulled in; the extractor below finds `"key"`, requires a `:` after it
//! (so a key-shaped substring inside a string value is skipped and the
//! search continues), and reads the following string literal.

/// Extract the string value of `key` from a flat JSON object line.
pub(crate) fn string_field(line: &str, key: &str) -> Option<String> {
    let pattern = format!("\"{key}\"");
    let bytes = line.as_bytes();
    let mut search_from = 0;
    while let Some(rel) = line[search_from..].find(&pattern) {
        let mut i = search_from + rel + pattern.len();
        i = skip_ws(bytes, i);
        if i >= bytes.len() || bytes[i] != b':' {
            search_from = search_from + rel + 1;
            continue;
        }
        i = skip_ws(bytes, i + 1);
        if i >= bytes.len() || bytes[i] != b'"' {
            search_from = search_from + rel + 1;
            continue;
        }
        i += 1;
        let mut value = Vec::new();
        while i < bytes.len() {
            match bytes[i] {
                b'"' => return Some(String::from_utf8_lossy(&value).into_owned()),
                b'\\' if i + 1 < bytes.len() => {
                    value.push(bytes[i + 1]);
                    i += 2;
                }
                byte => {
                    value.push(byte);
                    i += 1;
                }
            }
        }
        return None; // unterminated string
    }
    None
}

fn skip_ws(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

#[cfg(test)]
mod tests {
    use super::string_field;

    #[test]
    fn extracts_execute_and_id_from_wire_shape() {
        // Exact vb-qmp wire::serialize_request output.
        let line = r#"{"execute":"query-status","id":"1"}"#;
        assert_eq!(string_field(line, "execute").as_deref(), Some("query-status"));
        assert_eq!(string_field(line, "id").as_deref(), Some("1"));
    }

    #[test]
    fn skips_arguments_object() {
        let line = r#"{"execute":"balloon","arguments":{"value":268435456},"id":"7"}"#;
        assert_eq!(string_field(line, "execute").as_deref(), Some("balloon"));
        assert_eq!(string_field(line, "id").as_deref(), Some("7"));
    }

    #[test]
    fn missing_key_and_non_string_value() {
        assert_eq!(string_field(r#"{"execute":"query-status"}"#, "id"), None);
        assert_eq!(string_field(r#"{"return":{},"id":"1"}"#, "execute"), None);
        assert_eq!(string_field(r#"{"id":42}"#, "id"), None);
    }

    #[test]
    fn key_shaped_substring_in_value_is_skipped() {
        let line = r#"{"execute":"x","note":"has \"id\" text","id":"9"}"#;
        assert_eq!(string_field(line, "execute").as_deref(), Some("x"));
        assert_eq!(string_field(line, "id").as_deref(), Some("9"));
    }
}
