//! PROPFIND request bodies → typed prop selection.
//!
//! Mirrors `nephele/dist/Methods/PROPFIND.js`'s body handling:
//!
//! - no body / empty body → **allprop** (the method treats a missing body as
//!   `allprop = true`);
//! - root element must be `propfind` in `DAV:` (else the oracle 400s with
//!   *"PROPFIND methods requires a propfind element."*);
//! - `propname` wins over `prop`/`allprop`, then `allprop` over `prop`;
//! - `<prop><p1/><p2/></prop>` selects the named properties (all `<prop>`
//!   elements are unions, exactly like the oracle's `for (let prop of
//!   xml.propfind.prop)` over xml2js arrays);
//! - `<allprop><include><x/></include></allprop>` keeps the allprop mode and
//!   surfaces the include set (the oracle merges them into `requestedProps`);
//! - unknown elements are ignored; properties in a foreign namespace keep
//!   their namespace ([`crate::QName`]).
//!
//! `Depth` is an **HTTP header**, not part of the body: the vb-share policy
//! layer validates it (PROPFIND allows `0` / `1` / `infinity`) and vb-sharefs
//! carries the typed [`vb_sharefs::model::PropfindDepth`]; this crate bridges
//! nothing on the wire for it (see [`crate::propfind::Depth`]).
use crate::error::WebdavCodecError;
use crate::name::QName;
use crate::xml::{parse::parse_document, Element};
use vb_sharefs::model::PropfindDepth;

/// PROPFIND depth, mirrored one-for-one onto vb-sharefs' typed value so
/// callers can pass the same value to `ShareFs::handle` and to this codec.
///
/// Wire spellings are the oracle's exact, case-sensitive ones (`"0"`, `"1"`,
/// `"infinity"`); the vb-share policy layer rejects anything else with a 400
/// *before* any body parsing happens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Depth {
    Zero,
    One,
    Infinity,
}

impl Depth {
    /// The exact header spelling the oracle accepts.
    #[must_use]
    pub const fn wire_str(&self) -> &'static str {
        match self {
            Self::Zero => "0",
            Self::One => "1",
            Self::Infinity => "infinity",
        }
    }

    /// True for `0`/`1` — the depths PROPFIND actually serves (`infinity` is
    /// refused by the source's PROPFIND for safety; see `nephele/dist/createServer.js`).
    #[must_use]
    pub const fn is_served(&self) -> bool {
        matches!(self, Self::Zero | Self::One)
    }
}

impl From<Depth> for PropfindDepth {
    fn from(d: Depth) -> Self {
        match d {
            Depth::Zero => PropfindDepth::Zero,
            Depth::One => PropfindDepth::One,
            Depth::Infinity => PropfindDepth::Infinity,
        }
    }
}

impl From<PropfindDepth> for Depth {
    fn from(d: PropfindDepth) -> Self {
        match d {
            PropfindDepth::Zero => Depth::Zero,
            PropfindDepth::One => Depth::One,
            PropfindDepth::Infinity => Depth::Infinity,
        }
    }
}

/// What a PROPFIND request body asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PropfindMode {
    /// `<allprop/>` (or no body at all).
    AllProp,
    /// `<allprop><include>…</include></allprop>` — allprop plus explicitly
    /// included property names (RFC 4918 §9.1).
    AllPropWith { include: Vec<QName> },
    /// `<propname/>` — names only.
    PropName,
    /// `<prop><p1/><p2/></prop>` — the selected property names, in document
    /// order, deduplicated.
    Selected(Vec<QName>),
}

/// A parsed PROPFIND request body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PropfindRequest {
    pub mode: PropfindMode,
}

impl PropfindRequest {
    /// Parse a PROPFIND body. `None`/empty/whitespace-only bodies are
    /// allprop (the oracle's `getBodyXML` returns null for a blank body).
    pub fn parse(body: Option<&[u8]>) -> Result<Self, WebdavCodecError> {
        let body = body.unwrap_or_default();
        if body.iter().all(u8::is_ascii_whitespace) {
            // Empty body → allprop (xml2js `parseXml(xml == null)` path).
            return Ok(Self {
                mode: PropfindMode::AllProp,
            });
        }
        let doc = parse_document(body)?;
        let root = &doc.root;
        if !root.name.is_dav() || root.name.local != "propfind" {
            return Err(WebdavCodecError::invalid_body(
                "PROPFIND methods requires a propfind element.",
            ));
        }
        let mode = classify_propfind(root)?;
        Ok(Self { mode })
    }
}

fn classify_propfind(root: &Element) -> Result<PropfindMode, WebdavCodecError> {
    // The oracle reads `propname`/`allprop`/`include`/`prop` as keys of the
    // propfind element regardless of order; `propname` wins at render time.
    let mut propname = false;
    let mut allprop = false;
    let mut include: Vec<QName> = Vec::new();
    let mut prop_elements: Vec<QName> = Vec::new();

    for child in root.elements() {
        if child.name.is_dav() {
            match child.name.local.as_str() {
                "propname" => propname = true,
                "allprop" => {
                    allprop = true;
                    // RFC 4918 nests `<include>` inside `<allprop>`.
                    for inc in child.elements() {
                        if inc.name.is_dav() && inc.name.local == "include" {
                            include.extend(inc.elements().iter().map(|el| el.name.clone()));
                        }
                    }
                }
                "include" => include.extend(child.elements().iter().map(|el| el.name.clone())),
                "prop" => prop_elements.extend(prop_names(child)),
                // Unknown DAV child: ignored (xml2js would carry the key and
                // PROPFIND.js never reads it) — never fail on it.
                _ => {}
            }
        }
        // Foreign-namespace children are ignored too (oracle keys them as
        // uri%%local and PROPFIND.js does not look at those keys).
    }

    if propname {
        return Ok(PropfindMode::PropName);
    }
    if allprop {
        return Ok(if include.is_empty() {
            PropfindMode::AllProp
        } else {
            PropfindMode::AllPropWith { include }
        });
    }
    // "prop" present (even empty) → a selection request; the caller decides
    // what an empty selection means (the oracle answers href+207 with no
    // propstat in that case).
    dedup_order(&mut prop_elements);
    Ok(PropfindMode::Selected(prop_elements))
}

/// Property names selected by one `<prop>` element: every element child
/// (namespace-resolved), in document order.
fn prop_names(prop: &Element) -> Vec<QName> {
    prop.elements().iter().map(|el| el.name.clone()).collect()
}

/// Deduplicate keeping first occurrence (the oracle's object keys collapse
/// duplicates; preserving first position keeps document order deterministic).
fn dedup_order(names: &mut Vec<QName>) {
    let mut seen: Vec<QName> = Vec::new();
    names.retain(|name| {
        if seen.contains(name) {
            false
        } else {
            seen.push(name.clone());
            true
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DAV_NAMESPACE;

    fn dav(local: &str) -> QName {
        QName::in_dav(local)
    }

    fn parse_str(body: &str) -> PropfindRequest {
        PropfindRequest::parse(Some(body.as_bytes())).expect("parse ok")
    }

    fn selected(body: &str) -> PropfindMode {
        parse_str(body).mode
    }

    #[test]
    fn empty_body_is_allprop() {
        assert_eq!(PropfindRequest::parse(None).unwrap().mode, PropfindMode::AllProp);
        assert_eq!(PropfindRequest::parse(Some(b"")).unwrap().mode, PropfindMode::AllProp);
        assert_eq!(PropfindRequest::parse(Some(b"   \n\t ")).unwrap().mode, PropfindMode::AllProp);
    }

    #[test]
    fn davfs2_real_body_selected() {
        // The frozen guest's davfs2 PROPFIND shape (D: prefix + ns0 alias).
        let mode = selected(
            r#"<?xml version="1.0" encoding="utf-8"?>
            <D:propfind xmlns:D="DAV:" xmlns:ns0="DAV:">
              <D:prop>
                <D:resourcetype/>
                <D:getcontentlength/>
                <D:getlastmodified/>
                <D:creationdate/>
                <D:displayname/>
                <ns0:getcontenttype/>
                <ns0:quota-available-bytes/>
                <ns0:quota-used-bytes/>
              </D:prop>
            </D:propfind>"#,
        );
        match mode {
            PropfindMode::Selected(props) => {
                let keys: Vec<String> = props.iter().map(|p| p.oracle_key()).collect();
                assert_eq!(
                    keys,
                    [
                        "resourcetype",
                        "getcontentlength",
                        "getlastmodified",
                        "creationdate",
                        "displayname",
                        "getcontenttype",
                        "quota-available-bytes",
                        "quota-used-bytes",
                    ]
                );
                // Every selected prop resolved into the DAV: namespace (both
                // the D: prefix and the ns0: alias land here).
                assert!(props.iter().all(|p| p.namespace.as_deref() == Some(DAV_NAMESPACE)));
            }
            other => panic!("expected Selected, got {other:?}"),
        }
    }

    #[test]
    fn allprop_and_include() {
        assert_eq!(selected("<D:propfind xmlns:D=\"DAV:\"><D:allprop/></D:propfind>"), PropfindMode::AllProp);
        let mode = selected(
            r#"<D:propfind xmlns:D="DAV:"><D:allprop><D:include><D:getetag/><D:mycustom/></D:include></D:allprop></D:propfind>"#,
        );
        assert_eq!(
            mode,
            PropfindMode::AllPropWith {
                include: vec![dav("getetag"), dav("mycustom")],
            }
        );
    }

    #[test]
    fn propname_wins_over_prop_and_allprop() {
        // propname is checked first in PROPFIND.js's render branch.
        let mode = selected(
            r#"<D:propfind xmlns:D="DAV:"><D:propname/><D:prop><D:getlastmodified/></D:prop></D:propfind>"#,
        );
        assert_eq!(mode, PropfindMode::PropName);
    }

    #[test]
    fn allprop_wins_over_prop() {
        let mode = selected(
            r#"<D:propfind xmlns:D="DAV:"><D:prop><D:getlastmodified/></D:prop><D:allprop/></D:propfind>"#,
        );
        assert_eq!(mode, PropfindMode::AllProp);
    }

    #[test]
    fn multiple_prop_elements_are_union() {
        let mode = selected(
            r#"<D:propfind xmlns:D="DAV:"><D:prop><D:a/></D:prop><D:prop><D:b/><D:a/></D:prop></D:propfind>"#,
        );
        assert_eq!(mode, PropfindMode::Selected(vec![dav("a"), dav("b")]));
    }

    #[test]
    fn empty_prop_is_selected_empty() {
        assert_eq!(selected("<D:propfind xmlns:D=\"DAV:\"><D:prop/></D:propfind>"), PropfindMode::Selected(vec![]));
    }

    #[test]
    fn bare_propfind_without_namespace_tolerated() {
        // Documented tolerance: no-namespace root is accepted as DAV:.
        assert_eq!(selected("<propfind><prop><getlastmodified/></prop></propfind>"), PropfindMode::Selected(vec![QName::in_no_namespace("getlastmodified")]));
    }

    #[test]
    fn unknown_and_foreign_elements_ignored() {
        let mode = selected(
            r#"<D:propfind xmlns:D="DAV:"><foo/><D:prop><D:x/></D:prop><bar/></D:propfind>"#,
        );
        assert_eq!(mode, PropfindMode::Selected(vec![dav("x")]));
    }

    #[test]
    fn foreign_namespace_prop_keeps_namespace() {
        let mode = selected(
            r#"<D:propfind xmlns:D="DAV:" xmlns:z="urn:z"><D:prop><z:win32thing/><D:getlastmodified/></D:prop></D:propfind>"#,
        );
        assert_eq!(
            mode,
            PropfindMode::Selected(vec![QName::in_ns("urn:z", "win32thing"), dav("getlastmodified")])
        );
    }

    #[test]
    fn wrong_root_rejected_with_oracle_message() {
        let err = PropfindRequest::parse(Some(b"<D:findprop xmlns:D=\"DAV:\"/>")).unwrap_err();
        assert_eq!(err.message(), "PROPFIND methods requires a propfind element.");
        let err = PropfindRequest::parse(Some(b"<x xmlns=\"urn:other\"><allprop/></x>")).unwrap_err();
        assert_eq!(err.message(), "PROPFIND methods requires a propfind element.");
    }

    #[test]
    fn malformed_xml_fails_closed() {
        let err = PropfindRequest::parse(Some(b"<D:propfind xmlns:D=\"DAV:\"><D:prop></D:propfind>")).unwrap_err();
        assert!(!err.message().is_empty());
    }

    // ---- depth semantics, mapped to the vb-share family ----

    #[test]
    fn depth_wire_spellings_are_oracle_exact() {
        assert_eq!(Depth::Zero.wire_str(), "0");
        assert_eq!(Depth::One.wire_str(), "1");
        assert_eq!(Depth::Infinity.wire_str(), "infinity");
    }

    #[test]
    fn depth_maps_onto_vb_sharefs_propfind_depth() {
        use vb_sharefs::model::PropfindDepth;
        for (dav_depth, sharefs_depth) in [
            (Depth::Zero, PropfindDepth::Zero),
            (Depth::One, PropfindDepth::One),
            (Depth::Infinity, PropfindDepth::Infinity),
        ] {
            assert_eq!(PropfindDepth::from(dav_depth), sharefs_depth);
            assert_eq!(Depth::from(sharefs_depth), dav_depth);
        }
        // vb-sharefs parses the same wire spellings we emit.
        assert_eq!(PropfindDepth::from_header(Some(Depth::One.wire_str())), Some(PropfindDepth::One));
        assert_eq!(PropfindDepth::from_header(None), Some(PropfindDepth::Infinity));
    }

    #[test]
    fn propfind_serves_only_served_depths() {
        assert!(Depth::Zero.is_served());
        assert!(Depth::One.is_served());
        assert!(!Depth::Infinity.is_served());
    }
}
