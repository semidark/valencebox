//! The 207 Multi-Status body model + serializer, oracle-exact.
//!
//! Mirrors `nephele/dist/MultiStatus.js`:
//!
//! - root `<multistatus xmlns="DAV:">`, all `DAV:` children rendered
//!   unprefixed under the default namespace (the oracle's `renderXml` keeps
//!   DAV names unprefixed and declares `xmlns="DAV:"` on the root);
//! - a [`Response`] with propstats renders `<href>` then `<propstat>*` (**no**
//!   `<status>` line — the 207 lives on the HTTP status line, per RFC 4918);
//!   a [`ResponseKind::Simple`] response renders `<href>` then `<status>`;
//! - a [`PropStat`] renders, in this exact order: `<status>`, optional
//!   `<responsedescription>`, `<prop>`, optional `<error>` (matching
//!   `PropStatStatus.render()`'s insertion order);
//! - `<status>` text comes from [`crate::status::StatusLine`].
//!
//! Property elements are [`Prop`]s with a typed [`PropValue`]; the two
//! structured values the live-property set uses are modelled directly:
//! `resourcetype` (collection / empty) and generic empty child elements
//! (`supportedlock`'s `<lockentry>`s). Foreign-namespace property names are
//! rendered with an explicit `xmlns="…"` on the property element (the oracle
//! resolves prefixes/declares namespaces dynamically; the product only emits
//! DAV-namespaced live properties, so this deterministic form never appears
//! in production and is documented as the subset's convention).
use vb_sharefs::model::{Entry, EntryKind};

use crate::name::QName;
use crate::status::StatusLine;
use crate::xml::write::{escape_attr, escape_text, XML_DECLARATION};

/// A complete 207 body (or the LOCK-failure multistatus bodies).
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct MultiStatus {
    pub responses: Vec<Response>,
}

impl MultiStatus {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// One minimal, davfs2-viable response per store entry: `<href>` +
    /// a single 200 propstat carrying only `resourcetype` (collection or
    /// empty) — the one property davfs2 needs to classify a listing entry.
    /// Full live-property propstats (length, mtime, …) are the future
    /// adapter's data; this guarantees the codec can already serialize the
    /// depth-selected [`Entry`] set vb-sharefs produces.
    #[must_use]
    pub fn from_entries(entries: &[Entry]) -> Self {
        Self {
            responses: entries.iter().map(Response::from_entry).collect(),
        }
    }

    /// Serialize to the oracle-shaped 207 XML body.
    #[must_use]
    pub fn serialize(&self) -> String {
        let mut out = String::from(XML_DECLARATION);
        if self.responses.is_empty() {
            out.push_str("<multistatus xmlns=\"DAV:\"/>");
            return out;
        }
        out.push_str("<multistatus xmlns=\"DAV:\">");
        for response in &self.responses {
            response.write(&mut out);
        }
        out.push_str("</multistatus>");
        out
    }
}

/// One `<response>`: a canonical href plus either per-prop propstats or a
/// bare status (with optional error).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Response {
    /// Canonical, percent-encoded share-relative href (`/`, `/a/`, `/a b.txt`
    /// → `/a%20b.txt`). The caller (entry path) owns the encoding.
    pub href: String,
    pub kind: ResponseKind,
}

impl Response {
    /// Minimal resource response for a store entry: href + 200 propstat with
    /// `resourcetype` (`<collection/>` for collections, empty otherwise).
    #[must_use]
    pub fn from_entry(entry: &Entry) -> Self {
        let resource_type = match entry.kind {
            EntryKind::Collection => PropValue::Collection,
            EntryKind::File | EntryKind::Symlink => PropValue::Empty,
        };
        Self {
            href: entry.url.clone(),
            kind: ResponseKind::PropStats(vec![PropStat {
                status: 200,
                props: vec![Prop::new(QName::in_dav("resourcetype"), resource_type)],
                description: None,
                error: None,
            }]),
        }
    }

    /// A bare status response (the oracle's `Status` without propstats): used
    /// for PROPFIND authorization/errors (`status` 401/500 with description)
    /// and the UNLOCK 412 body.
    #[must_use]
    pub fn simple(href: impl Into<String>, status: u16, description: Option<String>) -> Self {
        Self {
            href: href.into(),
            kind: ResponseKind::Simple {
                status,
                description,
                error: None,
            },
        }
    }

    fn write(&self, out: &mut String) {
        out.push_str("<response><href>");
        out.push_str(&escape_text(&self.href));
        out.push_str("</href>");
        match &self.kind {
            ResponseKind::PropStats(stats) => {
                for stat in stats {
                    stat.write(out);
                }
            }
            ResponseKind::Simple { status, description, error } => {
                if let Some(desc) = description {
                    out.push_str("<responsedescription>");
                    out.push_str(&escape_text(desc));
                    out.push_str("</responsedescription>");
                }
                out.push_str("<status>");
                out.push_str(&StatusLine(*status).render());
                out.push_str("</status>");
                if let Some(code) = error {
                    write_error(out, *code);
                }
            }
        }
        out.push_str("</response>");
    }
}

/// What a [`Response`] carries beyond the href.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResponseKind {
    /// PROPSTAT carries 207; per-prop outcomes live in each [`PropStat`].
    PropStats(Vec<PropStat>),
    /// A plain `<status>` element (error classification, no properties).
    Simple {
        status: u16,
        description: Option<String>,
        error: Option<ErrorCode>,
    },
}

/// One `<propstat>`, in the oracle's child order: `<status>` first (yes,
/// before `<prop>` — `PropStatStatus.render()` builds `{status,
/// responsedescription?, prop, …}` and xml2js renders object key order),
/// then description, prop, error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PropStat {
    pub status: u16,
    pub props: Vec<Prop>,
    pub description: Option<String>,
    pub error: Option<ErrorCode>,
}

impl PropStat {
    #[must_use]
    pub fn new(status: u16, props: Vec<Prop>) -> Self {
        Self {
            status,
            props,
            description: None,
            error: None,
        }
    }

    fn write(&self, out: &mut String) {
        out.push_str("<propstat><status>");
        out.push_str(&StatusLine(self.status).render());
        out.push_str("</status>");
        if let Some(desc) = &self.description {
            out.push_str("<responsedescription>");
            out.push_str(&escape_text(desc));
            out.push_str("</responsedescription>");
        }
        out.push_str("<prop>");
        for prop in &self.props {
            prop.write(out);
        }
        out.push_str("</prop>");
        if let Some(code) = self.error {
            write_error(out, code);
        }
        out.push_str("</propstat>");
    }
}

/// The `DAV:` error elements the oracle emits inside `<error>` bodies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorCode {
    /// PROPPATCH on a protected property → 403 `cannot-modify-protected-property`.
    CannotModifyProtectedProperty,
    /// UNLOCK with a token no lock matches → 412 `lock-token-matches-request-uri`.
    LockTokenMatchesRequestUri,
    /// LOCK refused below a conflict → 423/424 `no-conflicting-lock`.
    NoConflictingLock,
}

fn write_error(out: &mut String, code: ErrorCode) {
    out.push_str("<error><");
    match code {
        ErrorCode::CannotModifyProtectedProperty => out.push_str("cannot-modify-protected-property"),
        ErrorCode::LockTokenMatchesRequestUri => out.push_str("lock-token-matches-request-uri"),
        ErrorCode::NoConflictingLock => out.push_str("no-conflicting-lock"),
    }
    out.push_str("/></error>");
}

/// One property element in a `<prop>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Prop {
    pub name: QName,
    pub value: PropValue,
}

impl Prop {
    #[must_use]
    pub fn new(name: QName, value: PropValue) -> Self {
        Self { name, value }
    }

    fn write(&self, out: &mut String) {
        let foreign = !self.name.is_dav();
        out.push('<');
        out.push_str(&self.name.local);
        if foreign {
            let uri = self.name.namespace.as_deref().unwrap_or_default();
            out.push_str(" xmlns=\"");
            out.push_str(&escape_attr(uri));
            out.push('"');
        }
        match &self.value {
            PropValue::Empty => out.push_str("/>"),
            PropValue::Text(text) => {
                out.push('>');
                out.push_str(&escape_text(text));
                out.push_str("</");
                out.push_str(&self.name.local);
                out.push('>');
            }
            PropValue::Collection => {
                out.push_str("><collection/></");
                out.push_str(&self.name.local);
                out.push('>');
            }
            PropValue::Children(children) => {
                out.push('>');
                for child in children {
                    out.push('<');
                    out.push_str(&child.local);
                    out.push_str("/>");
                }
                out.push_str("</");
                out.push_str(&self.name.local);
                out.push('>');
            }
        }
    }
}

/// The value forms a property element can take in the subset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PropValue {
    /// `<p/>` (e.g. a live property with no value, a not-found prop).
    Empty,
    /// `<p>text</p>` (e.g. `getcontentlength`, `getlastmodified`).
    Text(String),
    /// `<p><collection/></p>` — `resourcetype` on a collection.
    Collection,
    /// `<p><a/><b/></p>` — empty DAV children (the subset models one level,
    /// enough for `supportedlock`'s `<lockentry>` shells in a 200 propstat).
    Children(Vec<QName>),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dav(local: &str) -> QName {
        QName::in_dav(local)
    }

    fn entry(url: &str, kind: EntryKind) -> Entry {
        Entry {
            url: url.to_string(),
            kind,
        }
    }

    #[test]
    fn empty_multistatus_self_closes() {
        assert_eq!(MultiStatus::new().serialize(), r#"<?xml version="1.0" encoding="UTF-8"?><multistatus xmlns="DAV:"/>"#);
    }

    #[test]
    fn propstat_child_order_matches_oracle() {
        // PropStatStatus.render returns { status, prop } — status BEFORE prop.
        let ms = MultiStatus {
            responses: vec![Response {
                href: "/".to_string(),
                kind: ResponseKind::PropStats(vec![PropStat::new(
                    200,
                    vec![Prop::new(dav("getcontentlength"), PropValue::Text("0".into()))],
                )]),
            }],
        };
        assert_eq!(
            ms.serialize(),
            r#"<?xml version="1.0" encoding="UTF-8"?><multistatus xmlns="DAV:"><response><href>/</href><propstat><status>HTTP/1.1 200 OK</status><prop><getcontentlength>0</getcontentlength></prop></propstat></response></multistatus>"#
        );
    }

    #[test]
    fn resourcetype_collection_and_file_golden() {
        let ms = MultiStatus {
            responses: vec![
                Response::from_entry(&entry("/", EntryKind::Collection)),
                Response::from_entry(&entry("/file.txt", EntryKind::File)),
            ],
        };
        assert_eq!(
            ms.serialize(),
            r#"<?xml version="1.0" encoding="UTF-8"?><multistatus xmlns="DAV:"><response><href>/</href><propstat><status>HTTP/1.1 200 OK</status><prop><resourcetype><collection/></resourcetype></prop></propstat></response><response><href>/file.txt</href><propstat><status>HTTP/1.1 200 OK</status><prop><resourcetype/></prop></propstat></response></multistatus>"#
        );
    }

    #[test]
    fn collection_trailing_slash_href_preserved() {
        let ms = MultiStatus {
            responses: vec![Response::from_entry(&entry("/subdir/", EntryKind::Collection))],
        };
        assert!(ms.serialize().contains("<href>/subdir/</href>"), "got {}", ms.serialize());
    }

    #[test]
    fn propstat_per_prop_statuses_with_description() {
        let ms = MultiStatus {
            responses: vec![Response {
                href: "/dir/".to_string(),
                kind: ResponseKind::PropStats(vec![
                    PropStat::new(
                        200,
                        vec![Prop::new(dav("getlastmodified"), PropValue::Text("Wed, 23 Dec 2026 12:00:00 GMT".into()))],
                    ),
                    PropStat {
                        status: 404,
                        props: vec![Prop::new(dav("displayname"), PropValue::Empty)],
                        description: Some("The displayname property was not found.".into()),
                        error: None,
                    },
                ]),
            }],
        };
        assert_eq!(
            ms.serialize(),
            r#"<?xml version="1.0" encoding="UTF-8"?><multistatus xmlns="DAV:"><response><href>/dir/</href><propstat><status>HTTP/1.1 200 OK</status><prop><getlastmodified>Wed, 23 Dec 2026 12:00:00 GMT</getlastmodified></prop></propstat><propstat><status>HTTP/1.1 404 Not Found</status><responsedescription>The displayname property was not found.</responsedescription><prop><displayname/></prop></propstat></response></multistatus>"#
        );
    }

    #[test]
    fn simple_status_response_writes_href_and_status() {
        let ms = MultiStatus {
            responses: vec![Response::simple(
                "/any",
                500,
                Some("An internal server error occurred.".into()),
            )],
        };
        assert_eq!(
            ms.serialize(),
            r#"<?xml version="1.0" encoding="UTF-8"?><multistatus xmlns="DAV:"><response><href>/any</href><responsedescription>An internal server error occurred.</responsedescription><status>HTTP/1.1 500 Internal Server Error</status></response></multistatus>"#
        );
    }

    #[test]
    fn simple_status_with_error_body() {
        let ms = MultiStatus {
            responses: vec![Response {
                href: "/locked.txt".to_string(),
                kind: ResponseKind::Simple {
                    status: 412,
                    description: None,
                    error: Some(ErrorCode::LockTokenMatchesRequestUri),
                },
            }],
        };
        assert!(
            ms.serialize().ends_with(
                r#"<response><href>/locked.txt</href><status>HTTP/1.1 412 Precondition Failed</status><error><lock-token-matches-request-uri/></error></response></multistatus>"#
            ),
            "got {}",
            ms.serialize()
        );
    }

    #[test]
    fn protected_property_error_body() {
        let ms = MultiStatus {
            responses: vec![Response {
                href: "/x".to_string(),
                kind: ResponseKind::PropStats(vec![PropStat {
                    status: 403,
                    props: vec![Prop::new(dav("lockdiscovery"), PropValue::Empty)],
                    description: Some("lockdiscovery is a protected property.".into()),
                    error: Some(ErrorCode::CannotModifyProtectedProperty),
                }]),
            }],
        };
        assert!(
            ms.serialize().ends_with(
                r#"<propstat><status>HTTP/1.1 403 Forbidden</status><responsedescription>lockdiscovery is a protected property.</responsedescription><prop><lockdiscovery/></prop><error><cannot-modify-protected-property/></error></propstat></response></multistatus>"#
            ),
            "got {}",
            ms.serialize()
        );
    }

    #[test]
    fn text_escaping_inside_prop_values() {
        let ms = MultiStatus {
            responses: vec![Response {
                href: "/a&b<c>".to_string(),
                kind: ResponseKind::PropStats(vec![PropStat::new(
                    200,
                    vec![Prop::new(dav("getetag"), PropValue::Text("\"a&b\"\r\n".into()))],
                )]),
            }],
        };
        let xml = ms.serialize();
        assert!(xml.contains("<href>/a&amp;b&lt;c&gt;</href>"), "got {xml}");
        // Text escaping: quotes stay literal (only & < > \r are escaped).
        assert!(xml.contains("<getetag>\"a&amp;b\"&#xD;\n</getetag>"), "got {xml}");
    }

    #[test]
    fn foreign_namespace_prop_declares_xmlns() {
        let ms = MultiStatus {
            responses: vec![Response {
                href: "/x".to_string(),
                kind: ResponseKind::PropStats(vec![PropStat::new(
                    200,
                    vec![Prop::new(QName::in_ns("urn:lcgdm", "mode"), PropValue::Text("644".into()))],
                )]),
            }],
        };
        assert!(
            ms.serialize().contains(r#"<mode xmlns="urn:lcgdm">644</mode>"#),
            "got {}",
            ms.serialize()
        );
    }

    #[test]
    fn colon_in_local_name_round_trips_without_corruption() {
        // M-29(2): a parsed name carrying more than one ':' used to resolve
        // to local `a:b` and serialize as `<a:b/>` — malformed XML (the "a"
        // reads as an undeclared prefix and the "D" prefix is lost). The
        // parser now preserves the raw name, so the serializer round-trips
        // it verbatim.
        let doc = crate::xml::parse::parse_document(br#"<D:a:b xmlns:D="DAV:"/>"#).expect("parses");
        assert_eq!(doc.root.name.local, "D:a:b");
        let ms = MultiStatus {
            responses: vec![Response {
                href: "/x".to_string(),
                kind: ResponseKind::PropStats(vec![PropStat::new(
                    200,
                    vec![Prop::new(doc.root.name.clone(), PropValue::Empty)],
                )]),
            }],
        };
        assert!(ms.serialize().contains("<D:a:b/>"), "got {}", ms.serialize());
    }

    #[test]
    fn serialized_body_is_deterministic() {
        let mk = |i: usize| {
            MultiStatus::from_entries(&[
                entry(&format!("/d{i}"), EntryKind::Collection),
                entry("/f.txt", EntryKind::File),
            ])
        };
        assert_eq!(mk(1).serialize(), mk(1).serialize());
        assert!(mk(1).serialize() != mk(2).serialize());
    }
}
