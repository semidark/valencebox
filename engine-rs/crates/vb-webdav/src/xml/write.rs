//! Deterministic XML writing primitives for the WebDAV subset.
//!
//! The serializers in [`crate::multistatus`] and [`crate::lock`] build their
//! output with the oracle's exact shapes; this module owns the *mechanics*:
//! the XML declaration and the escape rules (a deterministic superset of the
//! oracle's `xml2js`/xmlbuilder escaping, chosen so any character that could
//! alter XML structure is escaped):
//!
//! - text/data: `&` → `&amp;`, `<` → `&lt;`, `>` → `&gt;`, `\r` → `&#xD;`;
//! - attribute values: the above plus `"` → `&quot;` and `'` → `&apos;`.
//!
//! Output is compact (no pretty-printing): byte-deterministic regardless of
//! environment — the oracle's `pretty` flag is `NODE_ENV`-dependent, and
//! namespace-equivalent whitespace is all a namespace-aware client (davfs2 +
//! libxml2) observes.
/// The XML declaration, exactly as the oracle's `xml2js` builder emits it
/// (`xmldec: { version: "1.0", encoding: "UTF-8" }`).
pub const XML_DECLARATION: &str = r#"<?xml version="1.0" encoding="UTF-8"?>"#;

/// Escape a text/data node.
#[must_use]
pub fn escape_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\r' => out.push_str("&#xD;"),
            other => out.push(other),
        }
    }
    out
}

/// Escape an attribute value (adds quote escaping on top of text rules).
#[must_use]
pub fn escape_attr(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\r' => out.push_str("&#xD;"),
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_escape_rules() {
        assert_eq!(escape_text("a & b < c > d"), "a &amp; b &lt; c &gt; d");
        assert_eq!(escape_text("carriage\rreturn"), "carriage&#xD;return");
        assert_eq!(escape_text("plain"), "plain");
        // Quotes are legal in text.
        assert_eq!(escape_text("say \"hi\" it's"), "say \"hi\" it's");
    }

    #[test]
    fn attr_escape_rules() {
        assert_eq!(escape_attr("a \"quoted\" 'fs' & <x>"), "a &quot;quoted&quot; &apos;fs&apos; &amp; &lt;x&gt;");
    }

    #[test]
    fn declaration_matches_oracle() {
        assert_eq!(XML_DECLARATION, r#"<?xml version="1.0" encoding="UTF-8"?>"#);
    }

    #[test]
    fn escaping_is_deterministic_and_injective_on_structure() {
        // Round-trip through the parser keeps the original characters.
        let value = "Tom & Jerry <quotes> \"x\" 'y'\r\nend";
        let escaped = escape_text(value);
        let doc = crate::xml::parse::parse_document(
            format!("<a>{escaped}</a>").as_bytes(),
        )
        .expect("escaped output must parse");
        assert_eq!(doc.root.text_content(), "Tom & Jerry <quotes> \"x\" 'y'\r\nend");
    }
}
