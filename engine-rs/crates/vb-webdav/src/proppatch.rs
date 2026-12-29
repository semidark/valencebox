//! PROPPATCH request bodies → ordered set/remove instructions, and the
//! per-prop status response builder.
//!
//! Mirrors `nephele/dist/Methods/PROPPATCH.js`:
//!
//! - a body is **required** (*"PROPPATCH method requires a body."*);
//! - the root must be `propertyupdate` in `DAV:` (*"PROPPATCH methods requires
//!   a propertyupdate element."*);
//! - the **order** of `set`/`remove` children is significant (the oracle
//!   parses with `preserveChildrenOrder` and applies instructions in order);
//!   a DAV child of `propertyupdate` that is neither gets *"Invalid XML
//!   provided."* (fail-closed); foreign-namespace and no-namespace children
//!   are ignored;
//! - each `set`/`remove` must contain a `prop` (else *"Invalid XML
//!   provided."*); each `<prop>` element child becomes one instruction
//!   (`set` with the property's text content, `remove` without).
//!
//! The response half matches the oracle's status model: all-ok ⇒ **one** 200
//! propstat containing every property; any failure ⇒ **per-prop** propstats
//! (default 424 `Failed Dependency`, 403 + `cannot-modify-protected-property`
//! for protected properties like `lockdiscovery`). See
//! [`Response::from_proppatch`].
use crate::error::WebdavCodecError;
use crate::multistatus::{ErrorCode, Prop, PropStat, PropValue, Response, ResponseKind};
use crate::name::QName;
use crate::xml::{parse::parse_document, Element};

/// One ordered PROPPATCH instruction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PropChange {
    pub prop: QName,
    pub kind: PropChangeKind,
}

/// Whether the instruction sets (replaces) or removes the property.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PropChangeKind {
    /// `<set>` — the property's new (text) value; a structured child set
    /// collapses to [`PropValue::Children`] (see [`set_value`]).
    Set {
        value: PropValue,
    },
    /// `<remove>`.
    Remove,
}

/// A parsed PROPPATCH request body: the ordered instruction list.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct ProppatchRequest {
    pub instructions: Vec<PropChange>,
}

/// Why a single PROPPATCH property failed (drives the response propstats).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PropPatchError {
    /// Protected property (`lockdiscovery`) → 403 + `cannot-modify-protected-property`.
    Protected,
    /// Anything else the store refused → 424 `Failed Dependency`.
    FailedDependency,
}

/// The per-property results of a PROPPATCH run, in instruction order. Also
/// the slice type [`Response::from_proppatch`] accepts.
pub type PropPatchFailures = Vec<(QName, Result<(), PropPatchError>)>;

impl PropPatchError {
    /// The exact HTTP status the oracle maps this failure to.
    #[must_use]
    pub const fn status(&self) -> u16 {
        match self {
            Self::Protected => 403,
            Self::FailedDependency => 424,
        }
    }

    fn to_error_code(self) -> Option<ErrorCode> {
        match self {
            Self::Protected => Some(ErrorCode::CannotModifyProtectedProperty),
            Self::FailedDependency => None,
        }
    }
}

impl ProppatchRequest {
    /// Parse a PROPPATCH body. Missing/blank bodies are errors (the oracle
    /// refuses them with `BadRequestError`).
    pub fn parse(body: Option<&[u8]>) -> Result<Self, WebdavCodecError> {
        let body = body.unwrap_or_default();
        if body.iter().all(u8::is_ascii_whitespace) {
            return Err(WebdavCodecError::invalid_body("PROPPATCH method requires a body."));
        }
        let doc = parse_document(body)?;
        let root = &doc.root;
        if !root.name.is_dav() || root.name.local != "propertyupdate" {
            return Err(WebdavCodecError::invalid_body(
                "PROPPATCH methods requires a propertyupdate element.",
            ));
        }
        Ok(Self {
            instructions: build_instructions(root)?,
        })
    }
}

/// Ordered instruction build, mirroring `getPropPatchOrder` + the instruction
/// loop in PROPPATCH.js: explicitly-`DAV:` children iterate in document order
/// and must be `set`/`remove`; foreign and no-namespace children are ignored.
fn build_instructions(root: &Element) -> Result<Vec<PropChange>, WebdavCodecError> {
    let mut instructions: Vec<PropChange> = Vec::new();
    for child in root.elements() {
        match child.name.local.as_str() {
            "set" if child.name.is_dav() => extend_instructions(child, Action::Set, &mut instructions)?,
            "remove" if child.name.is_dav() => extend_instructions(child, Action::Remove, &mut instructions)?,
            // An explicitly-`DAV:` child that is neither fails closed;
            // foreign-namespace and no-namespace children are ignored (the
            // oracle keys them as `uri%%local`/bare and never reads them).
            _ => {
                if child.name.namespace.as_deref() == Some(crate::DAV_NAMESPACE) {
                    return Err(WebdavCodecError::invalid_body("Invalid XML provided."));
                }
            }
        }
    }
    Ok(instructions)
}

/// The two shapes `set`/`remove` share.
#[derive(Clone, Copy)]
enum Action {
    Set,
    Remove,
}

fn extend_instructions(
    container: &Element,
    action: Action,
    out: &mut Vec<PropChange>,
) -> Result<(), WebdavCodecError> {
    let elements = container.elements();
    let prop = elements
        .iter()
        .find(|el| el.name.is_dav() && el.name.local == "prop")
        .ok_or_else(|| WebdavCodecError::invalid_body("Invalid XML provided."))?;
    for name_el in prop.elements() {
        let kind = match action {
            Action::Set => PropChangeKind::Set {
                value: set_value(name_el),
            },
            Action::Remove => PropChangeKind::Remove,
        };
        out.push(PropChange {
            prop: name_el.name.clone(),
            kind,
        });
    }
    Ok(())
}

/// The property value a `<set>` carries: text content if any (whitespace-only
/// counts as empty), a child set for nested structures, else empty.
fn set_value(prop: &Element) -> PropValue {
    let text = prop.text_content();
    if !text.trim().is_empty() {
        return PropValue::Text(text);
    }
    if !prop.elements().is_empty() {
        return PropValue::Children(prop.elements().iter().map(|el| el.name.clone()).collect());
    }
    PropValue::Empty
}

impl Response {
    /// Build the PROPPATCH 207 body for a set of results, oracle-shaped:
    /// success for every property ⇒ one 200 propstat containing every
    /// property; any failure ⇒ one per-failed-property propstat (status from
    /// [`PropPatchError::status`]) followed by a single 200 propstat with the
    /// rest. Results arrive in instruction order.
    #[must_use]
    pub fn from_proppatch(href: String, results: &[(QName, Result<(), PropPatchError>)]) -> Self {
        let mut ok_props: Vec<Prop> = Vec::new();
        let mut failed_stats: Vec<PropStat> = Vec::new();
        for (name, result) in results {
            match result {
                Ok(()) => ok_props.push(Prop::new(name.clone(), PropValue::Empty)),
                Err(error) => failed_stats.push(PropStat {
                    status: error.status(),
                    props: vec![Prop::new(name.clone(), PropValue::Empty)],
                    description: None,
                    error: error.to_error_code(),
                }),
            }
        }
        let mut stats = failed_stats;
        if !ok_props.is_empty() {
            stats.push(PropStat::new(200, ok_props));
        }
        Self {
            href,
            kind: ResponseKind::PropStats(stats),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::multistatus::MultiStatus;

    fn dav(local: &str) -> QName {
        QName::in_dav(local)
    }

    fn parse_str(body: &str) -> ProppatchRequest {
        ProppatchRequest::parse(Some(body.as_bytes())).expect("parse ok")
    }

    #[test]
    fn davfs2_style_ordered_set_remove() {
        let req = parse_str(
            r#"<?xml version="1.0" encoding="utf-8"?>
            <D:propertyupdate xmlns:D="DAV:" xmlns:Z="urn:z">
              <D:set><D:prop><Z:Win32CreationTime>2026-12-23T12:00:00.000Z</Z:Win32CreationTime></D:prop></D:set>
              <D:remove><D:prop><D:displayname/></D:prop></D:remove>
              <D:set><D:prop><D:getlastmodified/></D:prop></D:set>
            </D:propertyupdate>"#,
        );
        let keys: Vec<String> = req
            .instructions
            .iter()
            .map(|c| c.prop.oracle_key())
            .collect();
        assert_eq!(keys, ["urn:z%%Win32CreationTime", "displayname", "getlastmodified"]);
        assert_eq!(
            req.instructions[0].kind,
            PropChangeKind::Set {
                value: PropValue::Text("2026-12-23T12:00:00.000Z".into())
            }
        );
        assert_eq!(req.instructions[1].kind, PropChangeKind::Remove);
        assert_eq!(
            req.instructions[2].kind,
            PropChangeKind::Set {
                value: PropValue::Empty
            }
        );
    }

    #[test]
    fn set_without_value_is_empty() {
        assert_eq!(
            parse_str(r#"<D:propertyupdate xmlns:D="DAV:"><D:set><D:prop><D:foo/></D:prop></D:set></D:propertyupdate>"#)
                .instructions[0]
                .kind,
            PropChangeKind::Set {
                value: PropValue::Empty
            }
        );
    }

    #[test]
    fn set_with_nested_children_collapses() {
        let req = parse_str(
            r#"<D:propertyupdate xmlns:D="DAV:"><D:set><D:prop><D:resourcetype><D:collection/></D:resourcetype></D:prop></D:set></D:propertyupdate>"#,
        );
        assert_eq!(
            req.instructions[0].kind,
            PropChangeKind::Set {
                value: PropValue::Children(vec![dav("collection")])
            }
        );
    }

    #[test]
    fn missing_body_is_error() {
        assert_eq!(
            ProppatchRequest::parse(None).unwrap_err().message(),
            "PROPPATCH method requires a body."
        );
        assert_eq!(
            ProppatchRequest::parse(Some(b" \n")).unwrap_err().message(),
            "PROPPATCH method requires a body."
        );
    }

    #[test]
    fn wrong_root_and_unknown_dav_child_fail_closed() {
        assert_eq!(
            ProppatchRequest::parse(Some(b"<x xmlns=\"DAV:\"><set/></x>")).unwrap_err().message(),
            "PROPPATCH methods requires a propertyupdate element."
        );
        assert_eq!(
            ProppatchRequest::parse(Some(b"<D:propertyupdate xmlns:D=\"DAV:\"><D:bogus/></D:propertyupdate>"))
                .unwrap_err()
                .message(),
            "Invalid XML provided."
        );
        // set without prop → Invalid XML provided.
        assert_eq!(
            ProppatchRequest::parse(Some(
                b"<D:propertyupdate xmlns:D=\"DAV:\"><D:set><x/><D:y/></D:set></D:propertyupdate>"
            ))
            .unwrap_err()
            .message(),
            "Invalid XML provided."
        );
    }

    #[test]
    fn foreign_children_ignored() {
        let req = parse_str(
            r#"<D:propertyupdate xmlns:D="DAV:"><x><y/></x><D:remove><D:prop><D:a/></D:prop></D:remove></D:propertyupdate>"#,
        );
        assert_eq!(req.instructions.len(), 1);
        assert_eq!(req.instructions[0].prop, dav("a"));
    }

    #[test]
    fn empty_propertyupdate_ok() {
        assert_eq!(
            parse_str(r#"<D:propertyupdate xmlns:D="DAV:"></D:propertyupdate>"#).instructions,
            vec![]
        );
    }

    #[test]
    fn malformed_fails_closed() {
        assert!(ProppatchRequest::parse(Some(
            b"<D:propertyupdate xmlns:D=\"DAV:\"><D:set>"
        ))
        .is_err());
    }

    #[test]
    fn all_ok_single_200_propstat_with_props() {
        let response = Response::from_proppatch(
            "/x".into(),
            &[(dav("a"), Ok(())), (dav("b"), Ok(()))],
        );
        let xml = MultiStatus {
            responses: vec![response],
        }
        .serialize();
        assert_eq!(
            xml,
            r#"<?xml version="1.0" encoding="UTF-8"?><multistatus xmlns="DAV:"><response><href>/x</href><propstat><status>HTTP/1.1 200 OK</status><prop><a/><b/></prop></propstat></response></multistatus>"#
        );
    }

    #[test]
    fn protected_property_gets_403_with_error() {
        assert_eq!(PropPatchError::Protected.status(), 403);
        let response = Response::from_proppatch(
            "/x".into(),
            &[(dav("lockdiscovery"), Err(PropPatchError::Protected))],
        );
        let xml = MultiStatus {
            responses: vec![response],
        }
        .serialize();
        assert!(
            xml.contains(
                r#"<propstat><status>HTTP/1.1 403 Forbidden</status><prop><lockdiscovery/></prop><error><cannot-modify-protected-property/></error></propstat>"#
            ),
            "got {xml}"
        );
    }

    #[test]
    fn failed_dependency_default_424() {
        assert_eq!(PropPatchError::FailedDependency.status(), 424);
        let response = Response::from_proppatch(
            "/x".into(),
            &[(dav("myprop"), Err(PropPatchError::FailedDependency))],
        );
        let xml = MultiStatus {
            responses: vec![response],
        }
        .serialize();
        assert!(
            xml.contains("<propstat><status>HTTP/1.1 424 Failed Dependency</status><prop><myprop/></prop></propstat>"),
            "got {xml}"
        );
    }

    #[test]
    fn mixed_results_split_propstats_failures_first() {
        let response = Response::from_proppatch(
            "/x".into(),
            &[
                (dav("ok-a"), Ok(())),
                (dav("bad"), Err(PropPatchError::FailedDependency)),
                (dav("ok-b"), Ok(())),
            ],
        );
        assert_eq!(
            response.kind,
            ResponseKind::PropStats(vec![
                PropStat {
                    status: 424,
                    props: vec![Prop::new(dav("bad"), PropValue::Empty)],
                    description: None,
                    error: None,
                },
                PropStat {
                    status: 200,
                    props: vec![
                        Prop::new(dav("ok-a"), PropValue::Empty),
                        Prop::new(dav("ok-b"), PropValue::Empty),
                    ],
                    description: None,
                    error: None,
                },
            ])
        );
    }
}
