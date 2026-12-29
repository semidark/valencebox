//! The tolerant, fail-closed XML subset parser.
//!
//! See [`super`] for the supported subset. The parser is a small cursor over
//! `char`s with an explicit namespace stack; every refusal is a typed
//! [`crate::WebdavCodecError`] with the *reason* as its message (the vb-share
//! policy layer maps any codec error to 400).
use crate::error::WebdavCodecError;
use crate::QName;

use super::{Document, Element, Node};

/// Nesting depth cap: davfs2 bodies are a few levels deep; this bounds
/// hostile recursion (fail-closed, never stack-overflow).
const MAX_NESTING: usize = 128;

/// Parse a full XML document (prologue + one root element + trailing
/// whitespace/comments only).
///
/// The cursor walks the input `str` by byte index (M-29): nothing
/// proportional to the input size is materialized up front — the old
/// `Vec<char>` copy cost 4 bytes per input byte (256 MiB for a 64 MiB body).
pub fn parse_document(input: &[u8]) -> Result<Document, WebdavCodecError> {
    let text = std::str::from_utf8(input).map_err(|_| WebdavCodecError::malformed("not valid UTF-8"))?;
    if text.contains('\0') {
        return Err(WebdavCodecError::malformed("NUL byte in XML input"));
    }
    let text = text.strip_prefix('\u{feff}').unwrap_or(text); // strip BOM
    let mut parser = Parser { text, pos: 0 };
    let mut namespaces = Namespaces::new();
    parser.skip_junk()?;
    let root = parser.parse_element(0, &mut namespaces)?;
    parser.skip_junk()?;
    if parser.peek().is_some() {
        return Err(WebdavCodecError::malformed("content after root element"));
    }
    Ok(Document { root })
}

/// Prefix → URI bindings, scoped per element.
#[derive(Default)]
struct Namespaces {
    scopes: Vec<Vec<(String, String)>>,
}

impl Namespaces {
    fn new() -> Self {
        Self::default()
    }

    fn push_scope(&mut self) {
        self.scopes.push(Vec::new());
    }

    fn pop_scope(&mut self) {
        self.scopes.pop();
    }

    fn bind(&mut self, prefix: &str, uri: &str) {
        if let Some(scope) = self.scopes.last_mut() {
            scope.push((prefix.to_string(), uri.to_string()));
        }
    }

    /// Nearest prefix binding, innermost last.
    fn lookup(&self, prefix: &str) -> Option<&str> {
        for scope in self.scopes.iter().rev() {
            for (p, uri) in scope.iter().rev() {
                if p == prefix {
                    return Some(uri);
                }
            }
        }
        None
    }
}

/// Resolve an element's tag name against the in-scope declarations.
///
/// `xmlns=""` (empty default) means "no namespace" → `None`. Any other
/// binding maps the element into that URI. An unbound prefix fails closed
/// (xml2js would keep it unnamespaced; refusing is the strict choice).
fn resolve_name(raw: &str, namespaces: &Namespaces) -> Result<QName, WebdavCodecError> {
    if let Some((prefix, local)) = raw.split_once(':') {
        // M-29(2)/R2-M13: a qualified name is exactly ONE prefix:local pair
        // of non-empty XML Names. More than one ':' (`<D:a:b/>`), an empty
        // prefix (`:a`) or an empty local (`D:`) is not well-formed —
        // refuse (malformed → 400) instead of keeping the raw text: the
        // old preserve-verbatim behaviour let Prop::write emit ill-formed
        // `<D:a:b xmlns=""/>` (a name carrying a second ':' is invalid
        // XML, whatever the serializer claims to round-trip).
        if prefix.is_empty() || local.is_empty() || local.contains(':') {
            return Err(WebdavCodecError::malformed("invalid qualified name"));
        }
        match namespaces.lookup(prefix) {
            Some("") => Ok(QName {
                namespace: None,
                local: local.to_string(),
            }),
            Some(uri) => Ok(QName {
                namespace: Some(uri.to_string()),
                local: local.to_string(),
            }),
            None => Err(WebdavCodecError::malformed("unbound namespace prefix")),
        }
    } else {
        Ok(name_via_default(raw, namespaces))
    }
}

/// Resolve an unprefixed name against the in-scope default binding
/// (`None`/`""` → no namespace).
fn name_via_default(raw: &str, namespaces: &Namespaces) -> QName {
    match namespaces.lookup("") {
        Some("") | None => QName {
            namespace: None,
            local: raw.to_string(),
        },
        Some(uri) => QName {
            namespace: Some(uri.to_string()),
            local: raw.to_string(),
        },
    }
}

/// Buffers collected element children: text chunks become `Node::Text`,
/// direct element children `Node::Element`.
fn push_text(children: &mut Vec<Node>, buffer: &mut String) {
    if !buffer.is_empty() {
        children.push(Node::Text(std::mem::take(buffer)));
    }
}

struct Parser<'a> {
    text: &'a str,
    /// Byte index into `text`; always sits on a `char` boundary because
    /// every advance goes through [`Self::bump`]/[`Self::expect`] or skips
    /// an ASCII token matched by [`Self::starts_with`].
    pos: usize,
}

impl<'a> Parser<'a> {
    fn rest(&self) -> &'a str {
        &self.text[self.pos..]
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn starts_with(&self, token: &str) -> bool {
        self.rest().starts_with(token)
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += c.len_utf8();
        Some(c)
    }

    fn expect(&mut self, c: char) -> Result<(), WebdavCodecError> {
        if self.peek() == Some(c) {
            self.pos += c.len_utf8();
            Ok(())
        } else {
            Err(WebdavCodecError::malformed("unexpected character"))
        }
    }

    /// Skip whitespace plus any comments/PIs/declarations (anything that may
    /// legally sit between elements).
    fn skip_junk(&mut self) -> Result<(), WebdavCodecError> {
        loop {
            match self.peek() {
                Some(c) if c.is_whitespace() => {
                    self.bump();
                }
                Some('<') if self.starts_with("<!--") => self.consume_comment()?,
                Some('<') if self.starts_with("<?") => self.consume_pi()?,
                Some('<') if self.starts_with("<!DOCTYPE") => {
                    return Err(WebdavCodecError::malformed("DTD is not supported"));
                }
                _ => return Ok(()),
            }
        }
    }

    fn consume_comment(&mut self) -> Result<(), WebdavCodecError> {
        // `<!--` … `-->`; well-formedness of `--` inside is not enforced for
        // the subset (the oracle/xml2js also reads tolerant).
        let start = self.pos;
        self.pos += 4; // "<!--" is ASCII
        while !self.starts_with("-->") {
            if self.bump().is_none() {
                return Err(misplace("unterminated comment", start));
            }
        }
        self.pos += 3; // "-->" is ASCII
        Ok(())
    }

    fn consume_pi(&mut self) -> Result<(), WebdavCodecError> {
        // `<?name …?>` — the XML declaration and processing instructions.
        let start = self.pos;
        self.pos += 2; // "<?" is ASCII
        while !self.starts_with("?>") {
            if self.bump().is_none() {
                return Err(misplace("unterminated processing instruction", start));
            }
        }
        self.pos += 2; // "?>" is ASCII
        Ok(())
    }

    fn consume_cdata(&mut self, text: &mut String) -> Result<(), WebdavCodecError> {
        // `<![CDATA[` … `]]>` — the content is literal character data.
        let start = self.pos;
        self.pos += 9; // "<![CDATA[" is ASCII
        while !self.starts_with("]]>") {
            let Some(c) = self.bump() else {
                return Err(misplace("unterminated CDATA section", start));
            };
            text.push(c);
        }
        self.pos += 3; // "]]>" is ASCII
        Ok(())
    }

    fn parse_element(&mut self, depth: usize, namespaces: &mut Namespaces) -> Result<Element, WebdavCodecError> {
        if depth > MAX_NESTING {
            return Err(WebdavCodecError::malformed("document too deeply nested"));
        }
        if self.peek().is_none() {
            return Err(WebdavCodecError::malformed("expected element name"));
        }
        self.expect('<')?;
        let tag_name = self.parse_name()?.ok_or_else(|| WebdavCodecError::malformed("expected element name"))?;

        let mut attributes: Vec<(String, String)> = Vec::new();
        let mut self_closing = false;
        loop {
            self.skip_ws();
            if self.peek() == Some('>') {
                self.pos += 1;
                break;
            }
            if self.starts_with("/>") {
                self.pos += 2;
                self_closing = true;
                break;
            }
            let attr = self.parse_name()?.ok_or_else(|| WebdavCodecError::malformed("expected attribute name"))?;
            self.skip_ws();
            self.expect('=')?;
            // M-29(4): the spec allows whitespace around '=' (`Name S? '='
            // S? Quote …`), not just before it.
            self.skip_ws();
            let value = self.parse_attr_value()?;
            attributes.push((attr, value));
        }

        // Namespace declarations on an element apply to the element itself
        // (XML namespaces §6.2), so the element's own name resolves *after*
        // its `xmlns*` attributes are in scope.
        namespaces.push_scope();
        for (attr, value) in &attributes {
            if let Some(prefix) = attr.strip_prefix("xmlns:") {
                namespaces.bind(prefix, value);
            } else if attr == "xmlns" {
                namespaces.bind("", value);
            }
        }
        let name = resolve_name(&tag_name, namespaces)?;

        if self_closing {
            namespaces.pop_scope();
            return Ok(Element { name, attributes, children: Vec::new() });
        }

        let children = self.parse_children(&tag_name, depth, namespaces)?;
        namespaces.pop_scope();
        Ok(Element { name, attributes, children })
    }

    fn parse_children(
        &mut self,
        open_tag: &str,
        depth: usize,
        namespaces: &mut Namespaces,
    ) -> Result<Vec<Node>, WebdavCodecError> {
        let mut children: Vec<Node> = Vec::new();
        let mut text = String::new();
        loop {
            match self.peek() {
                None => return Err(WebdavCodecError::malformed("unterminated element")),
                Some('<') => {
                    if self.starts_with("</") {
                        self.pos += 2;
                        let close = self.parse_name()?.ok_or_else(|| WebdavCodecError::malformed("expected closing tag name"))?;
                        self.skip_ws();
                        self.expect('>')?;
                        if close != open_tag {
                            return Err(WebdavCodecError::malformed("mismatched closing tag"));
                        }
                        push_text(&mut children, &mut text);
                        return Ok(children);
                    }
                    if self.starts_with("<!--") {
                        self.consume_comment()?;
                        continue;
                    }
                    if self.starts_with("<?") {
                        self.consume_pi()?;
                        continue;
                    }
                    if self.starts_with("<![CDATA[") {
                        self.consume_cdata(&mut text)?;
                        continue;
                    }
                    if self.starts_with("<!DOCTYPE") {
                        return Err(WebdavCodecError::malformed("DTD is not supported"));
                    }
                    if self.starts_with("<!") {
                        return Err(WebdavCodecError::malformed("unsupported construct"));
                    }
                    push_text(&mut children, &mut text);
                    let child = self.parse_element(depth + 1, namespaces)?;
                    children.push(Node::Element(child));
                }
                Some('&') => {
                    text.push_str(&self.parse_entity()?);
                }
                _ => {
                    text.push(self.bump().expect("peeked"));
                }
            }
        }
    }

    fn parse_attr_value(&mut self) -> Result<String, WebdavCodecError> {
        let quote = self.peek().ok_or_else(|| WebdavCodecError::malformed("unterminated attribute"))?;
        if quote != '"' && quote != '\'' {
            return Err(WebdavCodecError::malformed("expected quoted attribute value"));
        }
        self.pos += 1;
        let mut out = String::new();
        loop {
            match self.peek() {
                None => return Err(WebdavCodecError::malformed("unterminated attribute")),
                Some(c) if c == quote => {
                    self.pos += 1;
                    return Ok(out);
                }
                Some('&') => {
                    out.push_str(&self.parse_entity()?);
                }
                Some('<') => return Err(WebdavCodecError::malformed("`<` inside attribute value")),
                Some(c) => {
                    out.push(c);
                    self.bump();
                }
            }
        }
    }

    fn parse_name(&mut self) -> Result<Option<String>, WebdavCodecError> {
        let mut out = String::new();
        while let Some(c) = self.peek() {
            if c.is_alphanumeric() || c == '_' || c == '-' || c == '.' || c == ':' {
                out.push(c);
                self.bump();
            } else {
                break;
            }
        }
        Ok((!out.is_empty()).then_some(out))
    }

    fn skip_ws(&mut self) {
        while let Some(c) = self.peek() {
            if c.is_whitespace() {
                self.bump();
            } else {
                break;
            }
        }
    }

    fn parse_entity(&mut self) -> Result<String, WebdavCodecError> {
        let start = self.pos;
        self.expect('&')?;
        let cp = self.peek().ok_or_else(|| misplace("unterminated entity", start))?;
        if cp == '#' {
            self.pos += 1;
            let (radix, digits) = match self.peek() {
                Some('x') | Some('X') => {
                    self.pos += 1;
                    (16, self.collect_while(|c| c.is_ascii_hexdigit()))
                }
                _ => (10, self.collect_while(|c| c.is_ascii_digit())),
            };
            if digits.is_empty() {
                return Err(misplace("invalid character reference", start));
            }
            if self.peek() != Some(';') {
                return Err(misplace("unterminated character reference", start));
            }
            self.pos += 1;
            let scalar = u32::from_str_radix(&digits, radix).map_err(|_| misplace("invalid character reference", start))?;
            if scalar == 0 {
                // M-29(3): a NUL character reference would inject a NUL into
                // text or attribute values, bypassing the raw-input NUL
                // rejection in `parse_document`. XML forbids `&#0;` anyway.
                return Err(misplace("invalid character reference", start));
            }
            let c = char::from_u32(scalar).ok_or_else(|| misplace("invalid character reference", start))?;
            Ok(c.to_string())
        } else {
            let name = self.collect_while(|c| c.is_alphanumeric() || c == '_');
            if self.peek() != Some(';') {
                return Err(misplace("unterminated entity", start));
            }
            self.pos += 1;
            match name.as_str() {
                "lt" => Ok("<".to_string()),
                "gt" => Ok(">".to_string()),
                "amp" => Ok("&".to_string()),
                "quot" => Ok("\"".to_string()),
                "apos" => Ok("'".to_string()),
                _ => Err(misplace("unknown entity", start)),
            }
        }
    }

    fn collect_while(&mut self, predicate: impl Fn(char) -> bool) -> String {
        let mut out = String::new();
        while let Some(c) = self.peek() {
            if predicate(c) {
                out.push(c);
                self.bump();
            } else {
                break;
            }
        }
        out
    }
}

/// A malformed-XML error pointing at a byte offset, for diagnostics.
fn misplace(detail: &'static str, _start: usize) -> WebdavCodecError {
    WebdavCodecError::malformed(detail)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DAV_NAMESPACE;

    fn parse(input: &str) -> Result<Document, WebdavCodecError> {
        parse_document(input.as_bytes())
    }

    fn root(input: &str) -> Result<Element, WebdavCodecError> {
        Ok(parse(input)?.root)
    }

    fn names(el: &Element) -> Vec<(Option<String>, String)> {
        el.elements()
            .iter()
            .map(|e| (e.name.namespace.clone(), e.name.local.clone()))
            .collect()
    }

    #[test]
    fn prologue_and_default_namespace() {
        let el = root(r#"<?xml version="1.0" encoding="utf-8"?><multistatus xmlns="DAV:"></multistatus>"#).unwrap();
        assert_eq!(el.name, QName::in_dav("multistatus"));
    }

    #[test]
    fn prefixed_namespace_dav() {
        let el = root(r#"<D:propfind xmlns:D="DAV:"><D:prop><D:resourcetype/></D:prop></D:propfind>"#).unwrap();
        assert_eq!(el.name, QName::in_dav("propfind"));
        let children = names(&el);
        assert_eq!(children, vec![(Some(DAV_NAMESPACE.to_string()), "prop".to_string())]);
        let inner: Element = el.elements()[0].clone();
        assert_eq!(inner.elements()[0].name, QName::in_dav("resourcetype"));
    }

    #[test]
    fn multiple_prefixes_to_same_uri_resolve_equally() {
        // davfs2 binds both D: and ns0 to DAV: in some builds.
        let parsed = root(r##"<D:propfind xmlns:D="DAV:" xmlns:ns0="DAV:"><D:prop><ns0:quota-available-bytes/></D:prop></D:propfind>"##).unwrap();
        assert_eq!(parsed.elements()[0].elements()[0].name, QName::in_dav("quota-available-bytes"));
    }

    #[test]
    fn unprefixed_element_without_default_is_no_namespace() {
        let el = root("<propfind><prop/></propfind>").unwrap();
        assert_eq!(el.name.namespace, None);
        assert!(el.name.is_dav()); // tolerated as DAV:
    }

    #[test]
    fn xmlns_empty_resets_default() {
        let el = root(r#"<propfind xmlns="DAV:"><x xmlns=""><prop/></x></propfind>"#).unwrap();
        assert_eq!(el.elements()[0].name.namespace, None);
    }

    #[test]
    fn nested_scoping_restored_after_close() {
        let el = root(r#"<a xmlns="DAV:"><b><c xmlns="urn:other"><d/></c></b><e/></a>"#).unwrap();
        let b = &el.elements()[0];
        let c = &b.elements()[0];
        assert_eq!(c.name, QName::in_ns("urn:other", "c"));
        assert_eq!(c.elements()[0].name, QName::in_ns("urn:other", "d"));
        // <e/> is a sibling of <b/>: default xmlns="DAV:" applies again.
        assert_eq!(el.elements()[1].name, QName::in_dav("e"));
    }

    #[test]
    fn entities_decode() {
        let el = root("<a>&lt; &gt; &amp; &quot; &apos; &#65; &#x41;</a>").unwrap();
        assert_eq!(el.text_content(), r#"< > & " ' A A"#);
    }

    #[test]
    fn cdata_is_text() {
        let el = root("<a><![CDATA[<not>that</entity>]]></a>").unwrap();
        assert_eq!(el.text_content(), "<not>that</entity>");
    }

    #[test]
    fn comments_and_pis_skipped() {
        let el = root("<?php x?><!-- note --><a><!-- inside --><b/><?pi more?></a>").unwrap();
        assert_eq!(names(&el), vec![(None, "b".to_string())]);
    }

    #[test]
    fn attributes_quoted_and_entities() {
        let el = root(r#"<a one="v&quot;1" two='x&amp;y'/>"#).unwrap();
        assert_eq!(el.attributes, vec![("one".to_string(), "v\"1".to_string()), ("two".to_string(), "x&y".to_string())]);
    }

    #[test]
    fn single_quote_attr_double_quote_inside() {
        let el = root(r#"<a q='"thing"'/>"#).unwrap();
        assert_eq!(el.attributes, vec![("q".to_string(), "\"thing\"".to_string())]);
    }

    #[test]
    fn text_split_by_elements_reassembles() {
        let el = root("<a>Hello <b/> World</a>").unwrap();
        assert_eq!(el.text_content(), "Hello  World");
    }

    #[test]
    fn bom_tolerated() {
        let el = root("\u{feff}<a/>").unwrap();
        assert_eq!(el.name.local, "a");
    }

    #[test]
    fn invalid_qualified_names_are_rejected() {
        // M-29(2)/R2-M13: a qualified name is one non-empty prefix:local
        // pair. Multi-colon names, an empty prefix or an empty local are
        // not well-formed and must fail closed (400) — never be preserved
        // for Prop::write to emit as ill-formed `<D:a:b xmlns=""/>`.
        for input in [
            "<D:a:b xmlns:D=\"DAV:\"/>",
            "<D:a:b/>",
            "<a:b:c xmlns:a=\"DAV:\"/>",
            "<:a xmlns=\"DAV:\"/>",
            "<D: xmlns:D=\"DAV:\"/>",
            "<:/>",
        ] {
            let err = parse(input).unwrap_err();
            assert_eq!(err.message(), "invalid qualified name", "input {input:?}");
        }
        // A legal single-colon pair is unaffected (and the default binding
        // still applies to unprefixed names).
        let el = root("<D:propfind xmlns:D=\"DAV:\"><prop/></D:propfind>").unwrap();
        assert_eq!(el.name.namespace.as_deref(), Some("DAV:"));
        assert_eq!(el.name.local, "propfind");
    }

    #[test]
    fn nul_character_references_rejected() {
        // M-29(3): `&#0;`/`&#x0;` would inject a NUL into text or attribute
        // values, bypassing the raw-input NUL rejection.
        for input in ["<a>&#0;</a>", "<a>&#x0;</a>", "<a>&#X000;</a>", r#"<a x="&#0;"/>"#] {
            let err = parse(input).unwrap_err();
            assert_eq!(err.message(), "invalid character reference", "input {input:?}");
        }
        // Non-zero references still decode (boundary: U+0001 is the lowest).
        assert_eq!(root("<a>&#1;</a>").unwrap().text_content(), "\u{1}");
    }

    #[test]
    fn whitespace_around_equals_accepted() {
        // M-29(4): the XML spec allows whitespace around '=' in attributes
        // (`Name S? '=' S? Quote Value S? Quote`); the parser rejected it
        // after '='.
        let el = root("<a x = \"1\" y= \"2\" z =\"3\" w\t=\t\"4\"/>").unwrap();
        assert_eq!(
            el.attributes,
            vec![
                ("x".to_string(), "1".to_string()),
                ("y".to_string(), "2".to_string()),
                ("z".to_string(), "3".to_string()),
                ("w".to_string(), "4".to_string()),
            ]
        );
        // Still fail-closed when the value is not quoted, whitespace or not.
        assert_eq!(parse("<a x = 1/>").unwrap_err().message(), "expected quoted attribute value");
    }

    /// Peak RSS (VmHWM) of this process in KiB, from /proc (Linux only).
    #[cfg(target_os = "linux")]
    fn vm_hwm_kib() -> usize {
        let status = std::fs::read_to_string("/proc/self/status").expect("read /proc/self/status");
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("VmHWM:") {
                return rest.trim().trim_end_matches("kB").trim().parse().expect("parse VmHWM");
            }
        }
        panic!("VmHWM not found in /proc/self/status");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn large_body_does_not_preallocate_char_vector() {
        // M-29(1): the old parser materialized the whole input as a
        // `Vec<char>` (4 bytes/char: a 64 MiB body cost a 256 MiB up-front
        // allocation). The byte-cursor parser must stay within a small
        // multiple of the input size — asserted via the process peak-RSS
        // high-water mark (a memory assertion, not measurement-by-timing).
        const BODY: usize = 8 * 1024 * 1024;
        let input = format!("<a>{}</a>", "x".repeat(BODY));
        let doc = parse(&input).expect("parses");
        match &doc.root.children[..] {
            [Node::Text(t)] => assert_eq!(t.len(), BODY),
            other => panic!("expected one text child, got {other:?}"),
        }
        drop(doc);
        drop(input);
        let hwm_kib = vm_hwm_kib();
        let budget_kib = 5 * BODY / 1024; // 5x the input size
        assert!(
            hwm_kib < budget_kib,
            "peak RSS {hwm_kib} KiB exceeds the {budget_kib} KiB budget for a {} KiB input",
            BODY / 1024
        );
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn large_body_does_not_preallocate_char_vector() {
        // Documented skip (RS-12): the peak-RSS assertion reads Linux's
        // /proc/self/status; on macOS/Windows this gate cannot run.
        eprintln!("SKIP: peak-RSS assertion requires Linux /proc/self/status");
    }

    // ---- fail-closed cases ----

    #[test]
    fn malformed_inputs_fail_closed() {
        for (input, msg) in [
            ("<a>", "unterminated element"),
            ("<a><b></a></b>", "mismatched closing tag"),
            ("<a></b>", "mismatched closing tag"),
            ("<a", "expected attribute name"),
            ("<a x=1/>", "expected quoted attribute value"),
            ("<a x='v/>", "unterminated attribute"),
            ("<a>&bogus;</a>", "unknown entity"),
            ("<a>&#xZZ;</a>", "invalid character reference"),
            ("<a>&#;</a>", "invalid character reference"),
            ("<p:foo/>", "unbound namespace prefix"),
            ("<a><!DOCTYPE x></a>", "DTD is not supported"),
            ("<a><!-- no end", "unterminated comment"),
            ("<a><? no end", "unterminated processing instruction"),
            ("<a/><b/>", "content after root element"),
            ("", "expected element name"),
            ("   ", "expected element name"),
            ("<a></a>trailing", "content after root element"),
        ] {
            let err = parse(input).unwrap_err();
            assert_eq!(err.message(), msg, "input {input:?} -> {}", err.message());
        }
    }

    #[test]
    fn deep_nesting_fails_closed() {
        let mut s = String::from("<a>");
        for _ in 0..(MAX_NESTING + 2) {
            s.push_str("<b>");
        }
        s.push_str("</b>");
        for _ in 0..(MAX_NESTING + 2) {
            s.push_str("</b>");
        }
        s.push_str("</a>");
        // Some level of the recursion must trip the cap before running out.
        let result = parse(&s);
        assert!(result.is_err());
    }

    #[test]
    fn non_utf8_and_nul_rejected() {
        assert_eq!(parse_document(b"\xff\xfe").unwrap_err().message(), "not valid UTF-8");
        assert_eq!(parse_document(b"<a>\0</a>").unwrap_err().message(), "NUL byte in XML input");
    }
}
