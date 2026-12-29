//! A minimal home-grown XML subset engine (tree, parser, writer).
//!
//! Deliberately **not** a general XML library: enough well-formed-XML subset
//! to read the frozen guest's davfs2 bodies (and the many hand-written
//! clients that speak the same dialect) and to deterministically emit the
//! oracle's 207 / LOCK bodies. No third-party XML crate, so the oracle's
//! "no shared XML dependency" property is preserved and the output is
//! byte-deterministic.
//!
//! Supported subset (parser):
//!
//! - UTF-8 input only (BOM tolerated, NUL rejected), optional XML
//!   declaration / PIs / comments before and inside the root;
//! - one root element; elements may be nested or self-closing;
//! - attributes with `"` or `'` quoting (whitespace around `=` allowed, per
//!   the spec); `xmlns`/`xmlns:p` declarations with full prefix-tracking
//!   (multiple prefixes bound to `DAV:` — davfs2 uses both `D:` and `ns0:` —
//!   resolve to the same [`crate::QName`]); a name with more than one `:`,
//!   an empty prefix or an empty local is not a valid prefix:local pair and
//!   is rejected (R2-M13 — never preserved for the serializer to emit as
//!   ill-formed `<D:a:b xmlns=""/>`);
//! - text with entity references (`&lt; &gt; &amp; &quot; &apos;`, decimal
//!   and hex character references; a `&#0;` NUL reference is rejected);
//! - `<![CDATA[…]]>`; comments and PIs are skipped;
//! - explicit failure (typed `WebdavCodecError`) on DTDs, unbound prefixes,
//!   unterminated constructs, mismatched close tags, over-deep nesting,
//!   trailing content, invalid UTF-8, `]]>` in an attribute… (anything
//!   outside the subset fails closed).
//!
//! Writer: see [`self::write`] for the exact escape rules; the serializers in
//! [`crate::multistatus`] / [`crate::lock`] build on them.
pub mod parse;
pub mod write;

use std::fmt;

use crate::QName;

/// One parsed document: exactly one root element.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Document {
    pub root: Element,
}

/// An element: namespace-resolved name, raw attributes, ordered children.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Element {
    pub name: QName,
    /// Raw (unresolved) attribute name/value pairs, in document order. The
    /// namespaces on *attributes* are deliberately not tracked: the subset
    /// only needs `xmlns*` (handled during parsing) and ignores all others.
    pub attributes: Vec<(String, String)>,
    /// Ordered child nodes: nested elements and character data.
    pub children: Vec<Node>,
}

/// One child node of an element.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Node {
    Element(Element),
    Text(String),
}

impl Element {
    /// Direct element children (skips text nodes).
    #[must_use]
    pub fn elements(&self) -> Vec<&Element> {
        self.children
            .iter()
            .filter_map(|node| match node {
                Node::Element(el) => Some(el),
                Node::Text(_) => None,
            })
            .collect()
    }

    /// All descendant character data concatenated (XML `text content`).
    #[must_use]
    pub fn text_content(&self) -> String {
        let mut out = String::new();
        self.collect_text(&mut out);
        out
    }

    /// True when the element has no element children and its text content
    /// (trimmed) is empty — an "empty property" like `<D:displayname/>`.
    #[must_use]
    pub fn is_empty_content(&self) -> bool {
        self.text_content().trim().is_empty()
    }

    /// The trimmed text content of an element that must contain only text
    /// (e.g. `<D:href>…</D:href>`). `None` when element children are present.
    #[must_use]
    pub fn plain_text(&self) -> Option<String> {
        if self.elements().is_empty() {
            let text = self.text_content();
            if text.trim().is_empty() {
                None
            } else {
                Some(text)
            }
        } else {
            None
        }
    }

    fn collect_text(&self, out: &mut String) {
        for node in &self.children {
            match node {
                Node::Text(t) => out.push_str(t),
                Node::Element(el) => el.collect_text(out),
            }
        }
    }
}

impl fmt::Display for Element {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Debug-form name, not an XML serialization — for test diagnostics.
        write!(f, "<{}>", self.name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_content_concat_and_plain() {
        let el = Element {
            name: QName::in_dav("owner"),
            attributes: vec![],
            children: vec![
                Node::Element(Element {
                    name: QName::in_dav("href"),
                    attributes: vec![],
                    children: vec![Node::Text("http://x/".into())],
                }),
                Node::Text(" ".to_string()),
            ],
        };
        assert_eq!(el.text_content(), "http://x/ ");
        // plain_text refuses mixed content with element children.
        assert_eq!(el.plain_text(), None);
        assert!(!el.is_empty_content());
    }

    #[test]
    fn empty_and_text_plain() {
        let empty = Element {
            name: QName::in_dav("displayname"),
            attributes: vec![],
            children: vec![],
        };
        assert!(empty.is_empty_content());
        assert_eq!(empty.plain_text(), None);

        let texty = Element {
            name: QName::in_dav("displayname"),
            attributes: vec![],
            children: vec![Node::Text("  my dir  ".into())],
        };
        assert!(!texty.is_empty_content());
        assert_eq!(texty.plain_text(), Some("  my dir  ".to_string()));
    }
}
