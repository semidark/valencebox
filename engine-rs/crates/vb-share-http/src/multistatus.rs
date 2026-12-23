//! 207 Multi-Status body rendering — the `vb-webdav` codec adapter.
//!
//! PROPFIND outcomes from [`vb_sharefs`] carry entries *as data*
//! (`BodyClass::Multistatus`); this module turns them into a wire body through
//! the oracle-exact codec `vb-webdav::multistatus` (the Rust mirror of
//! `nephele/dist/MultiStatus.js`). Hrefs are the canonical, percent-encoded
//! URLs `vb-sharefs` already computed (`StorePath::to_url` + collection
//! trailing slash); this layer never re-encodes them.
//!
//! # PROPFIND request bodies (the oracle's `Methods/PROPFIND.js` branches)
//!
//! The request body selects *which* properties each `<response>` carries, and
//! [`render_propfind`] honors it via `vb_webdav::propfind::PropfindRequest`:
//!
//! - **no body / `<allprop/>`** → the live-property set in one 200 propstat
//!   (identical to [`render_multistatus`]);
//! - **`<allprop><include>`** → live set + one grouped 404 propstat for the
//!   included names this server cannot compute (the oracle fetches each
//!   included name individually and groups misses into one 404 propstat);
//! - **`<propname/>`** → one 200 propstat with the live names as *empty*
//!   elements (the oracle's `props.listByUser` shape);
//! - **`<prop>` selection** → found properties in one 200 propstat (request
//!   order), misses in one grouped 404 propstat whose description joins the
//!   names exactly like the oracle (`The a, b property was not found.` /
//!   `… properties were not found.`, `%%` stripped);
//! - **empty `<prop/>`** → `<response><href>…</href></response>` with no
//!   propstat (the oracle's empty-selection shape).
//!
//! # Remaining gap (precise)
//!
//! The live-property set computable from a [`vb_sharefs::model::Entry`] is
//! exactly `resourcetype`: the entry model carries only `url` + `kind`, so
//! `getcontentlength` / `getlastmodified` (and every other DAV live property)
//! have no data source. The oracle's filesystem adapter answers them 200;
//! this server answers them in the 404 propstat — the oracle's own shape for
//! a property the resource does not expose, and davfs2-tolerable (it renders
//! unknown size/mtime as such). Closing this needs `vb-sharefs` to carry
//! size/mtime on `Entry` (adapter data), not a change here.
//!
//! Foreign-namespace properties are never computable and always land in the
//! 404 group.
use vb_sharefs::model::{Entry, EntryKind};
use vb_webdav::error::WebdavCodecError;
use vb_webdav::multistatus::{MultiStatus, Prop, PropStat, PropValue, Response, ResponseKind};
use vb_webdav::name::QName;
use vb_webdav::propfind::{PropfindMode, PropfindRequest};

/// The `DAV:` live properties this server can compute from an [`Entry`] —
/// exactly `resourcetype` (see the module docs on the remaining gap).
const LIVE_PROPS: &[&str] = &["resourcetype"];

/// The value of one requested property for one entry, if computable.
fn live_value(name: &QName, entry: &Entry) -> Option<PropValue> {
    if name.is_dav() && LIVE_PROPS.contains(&name.local.as_str()) {
        return Some(match entry.kind {
            EntryKind::Collection => PropValue::Collection,
            EntryKind::File | EntryKind::Symlink => PropValue::Empty,
        });
    }
    None
}

/// The oracle's not-found description for a group of properties
/// (`PROPFIND.js`: names joined with `, `, `%%` stripped, singular/plural).
fn not_found_description(names: &[&QName]) -> String {
    let joined: Vec<String> = names.iter().map(|n| n.oracle_key().replace("%%", "")).collect();
    let list = joined.join(", ");
    if names.len() == 1 {
        format!("The {list} property was not found.")
    } else {
        format!("The {list} properties were not found.")
    }
}

/// Split requested names into (computable, not-found) preserving request
/// order, deduplicating against the live set.
fn split_props<'a>(names: impl Iterator<Item = &'a QName>, entry: &Entry) -> (Vec<&'a QName>, Vec<&'a QName>) {
    let mut found: Vec<&QName> = Vec::new();
    let mut missing: Vec<&QName> = Vec::new();
    for name in names {
        if live_value(name, entry).is_some() {
            if !found.contains(&name) {
                found.push(name);
            }
        } else if !missing.contains(&name) {
            missing.push(name);
        }
    }
    (found, missing)
}

/// The propstats one `<response>` carries for the requested mode: a 200
/// propstat for the computable properties (empty ones for `propname`), then
/// one grouped 404 propstat for the rest — the oracle's grouping.
fn propstats_for(entry: &Entry, mode: &PropfindMode) -> Vec<PropStat> {
    let mut stats: Vec<PropStat> = Vec::new();
    match mode {
        PropfindMode::AllProp => {
            stats.push(PropStat::new(200, vec![resourcetype_prop(entry)]));
        }
        PropfindMode::AllPropWith { include } => {
            stats.push(PropStat::new(200, vec![resourcetype_prop(entry)]));
            let (_, missing) = split_props(include.iter(), entry);
            if !missing.is_empty() {
                stats.push(not_found_stat(&missing));
            }
        }
        PropfindMode::PropName => {
            // The oracle lists live names as empty elements.
            stats.push(PropStat::new(
                200,
                LIVE_PROPS.iter().map(|n| Prop::new(QName::in_dav(*n), PropValue::Empty)).collect(),
            ));
        }
        PropfindMode::Selected(names) => {
            let (found, missing) = split_props(names.iter(), entry);
            if !found.is_empty() {
                let props = found
                    .iter()
                    .map(|name| Prop::new((*name).clone(), live_value(name, entry).expect("found is computable")))
                    .collect();
                stats.push(PropStat::new(200, props));
            }
            if !missing.is_empty() {
                stats.push(not_found_stat(&missing));
            }
        }
    }
    stats
}

fn resourcetype_prop(entry: &Entry) -> Prop {
    let value = live_value(&QName::in_dav("resourcetype"), entry).expect("resourcetype is live");
    Prop::new(QName::in_dav("resourcetype"), value)
}

fn not_found_stat(names: &[&QName]) -> PropStat {
    PropStat {
        status: 404,
        props: names.iter().map(|n| Prop::new((*n).clone(), PropValue::Empty)).collect(),
        description: Some(not_found_description(names)),
        error: None,
    }
}

/// Render the depth-selected entry set as the default (allprop) 207 body:
/// one response per entry, one 200 propstat carrying `resourcetype`. An
/// empty entry set serializes to an empty `<multistatus/>` root.
#[must_use]
pub fn render_multistatus(entries: &[Entry]) -> String {
    MultiStatus::from_entries(entries).serialize()
}

/// Parse a PROPFIND request body (`None`/empty → allprop) and render the
/// matching 207 body for `entries`. A malformed or non-`propfind` body is
/// the codec's typed error — the wire layer answers 400 (the oracle's
/// `BadRequestError` path, reached only after the resource lookup succeeded).
pub fn render_propfind(entries: &[Entry], body: Option<&[u8]>) -> Result<String, WebdavCodecError> {
    let request = PropfindRequest::parse(body)?;
    let responses: Vec<Response> = entries
        .iter()
        .map(|entry| Response {
            href: entry.url.clone(),
            kind: ResponseKind::PropStats(propstats_for(entry, &request.mode)),
        })
        .collect();
    Ok(MultiStatus { responses }.serialize())
}

#[cfg(test)]
mod tests {
    use super::*;
    use vb_sharefs::model::Entry;

    fn entry(url: &str, kind: EntryKind) -> Entry {
        Entry {
            url: url.to_string(),
            kind,
        }
    }

    fn entries() -> Vec<Entry> {
        vec![entry("/", EntryKind::Collection), entry("/a%20b.txt", EntryKind::File)]
    }

    fn render(body: &str) -> String {
        render_propfind(&entries(), Some(body.as_bytes())).expect("renders")
    }

    #[test]
    fn empty_set_is_empty_root() {
        assert_eq!(render_multistatus(&[]), r#"<?xml version="1.0" encoding="UTF-8"?><multistatus xmlns="DAV:"/>"#);
    }

    #[test]
    fn no_body_is_allprop_and_matches_default_render() {
        let entries = entries();
        assert_eq!(render_propfind(&entries, None).expect("ok"), render_multistatus(&entries));
        assert_eq!(render_propfind(&entries, Some(b"")).expect("ok"), render_multistatus(&entries));
        let xml = render_multistatus(&entries);
        assert!(xml.starts_with(r#"<?xml version="1.0" encoding="UTF-8"?><multistatus xmlns="DAV:">"#));
        assert!(xml.contains("<href>/</href>"));
        assert!(xml.contains("<href>/a%20b.txt</href>"));
        assert!(xml.contains("<status>HTTP/1.1 200 OK</status>"));
        // The collection response carries <collection/>, the file one does not.
        assert_eq!(xml.matches("<collection/>").count(), 1);
        assert!(xml.ends_with("</multistatus>"));
    }

    #[test]
    fn allprop_body_matches_default_render() {
        let xml = render(r#"<D:propfind xmlns:D="DAV:"><D:allprop/></D:propfind>"#);
        assert_eq!(xml, render_multistatus(&entries()));
    }

    #[test]
    fn allprop_with_include_adds_grouped_404_propstat() {
        let xml = render(
            r#"<D:propfind xmlns:D="DAV:"><D:allprop><D:include><D:getetag/></D:include></D:allprop></D:propfind>"#,
        );
        assert!(xml.contains("<propstat><status>HTTP/1.1 200 OK</status><prop><resourcetype><collection/></resourcetype></prop></propstat>"));
        assert!(xml.contains("<propstat><status>HTTP/1.1 404 Not Found</status><responsedescription>The getetag property was not found.</responsedescription><prop><getetag/></prop></propstat>"));
    }

    #[test]
    fn propname_lists_names_as_empty_elements() {
        let xml = render(r#"<D:propfind xmlns:D="DAV:"><D:propname/></D:propfind>"#);
        // Names only: <resourcetype/> empty, never <collection/>.
        assert!(xml.contains("<prop><resourcetype/></prop>"), "{xml}");
        assert!(!xml.contains("<collection/>"), "{xml}");
        assert_eq!(xml.matches("<status>HTTP/1.1 200 OK</status>").count(), 2);
    }

    #[test]
    fn selected_splits_found_and_not_found_groups() {
        // The frozen guest's davfs2 body: resourcetype is computable, the
        // rest land in ONE grouped 404 propstat (the oracle's grouping).
        let xml = render(
            r#"<D:propfind xmlns:D="DAV:"><D:prop><D:resourcetype/><D:getcontentlength/><D:getlastmodified/></D:prop></D:propfind>"#,
        );
        assert!(xml.contains(
            "<propstat><status>HTTP/1.1 200 OK</status><prop><resourcetype><collection/></resourcetype></prop></propstat>"
        ), "{xml}");
        assert!(xml.contains(
            "<propstat><status>HTTP/1.1 404 Not Found</status><responsedescription>The getcontentlength, getlastmodified properties were not found.</responsedescription><prop><getcontentlength/><getlastmodified/></prop></propstat>"
        ), "{xml}");
    }

    #[test]
    fn selected_without_resourcetype_is_all_not_found() {
        let xml = render(r#"<D:propfind xmlns:D="DAV:"><D:prop><D:displayname/></D:prop></D:propfind>"#);
        assert!(!xml.contains("200 OK"), "{xml}");
        assert!(xml.contains("<responsedescription>The displayname property was not found.</responsedescription>"));
    }

    #[test]
    fn empty_selection_renders_href_without_propstat() {
        let xml = render(r#"<D:propfind xmlns:D="DAV:"><D:prop/></D:propfind>"#);
        assert!(xml.contains("<response><href>/</href></response>"), "{xml}");
        assert!(!xml.contains("<propstat>"), "{xml}");
    }

    #[test]
    fn foreign_namespace_prop_lands_in_404_group() {
        let xml = render(
            r#"<D:propfind xmlns:D="DAV:" xmlns:z="urn:z"><D:prop><z:win32thing/></D:prop></D:propfind>"#,
        );
        // The oracle strips `%%` in the description; the element keeps its
        // namespace via the documented xmlns-on-prop convention.
        assert!(xml.contains("<responsedescription>The urn:zwin32thing property was not found.</responsedescription>"), "{xml}");
        assert!(xml.contains(r#"<win32thing xmlns="urn:z"/>"#), "{xml}");
    }

    #[test]
    fn malformed_body_is_a_typed_codec_error() {
        let err = render_propfind(&entries(), Some(b"<D:findprop xmlns:D=\"DAV:\"/>")).unwrap_err();
        assert_eq!(err.message(), "PROPFIND methods requires a propfind element.");
    }
}
