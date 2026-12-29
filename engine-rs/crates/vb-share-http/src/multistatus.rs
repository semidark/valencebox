//! 207 Multi-Status body rendering — the `vb-webdav` codec adapter.
//!
//! PROPFIND outcomes from [`vb_sharefs`] carry entries *as data*
//! (`BodyClass::Multistatus`); this module turns them into a wire body through
//! the oracle-exact codec `vb-webdav::multistatus` (the Rust mirror of
//! `nephele/dist/MultiStatus.js`). Hrefs are the canonical, percent-encoded
//! URLs `vb-sharefs` already computed (`StorePath::to_url` + collection
//! trailing slash); this layer never re-encodes them.
//!
//! # Live properties
//!
//! The live-property set mirrors the oracle's filesystem adapter
//! (`@nephele/adapter-file-system/dist/Properties.js`) restricted to what a
//! [`PropfindEntry`] can compute:
//!
//! - `resourcetype` — always (`<collection/>` for collections, empty else);
//! - `getcontentlength` — the entry's size in bytes, only for non-collections
//!   whose store reported one (the oracle's `getLength`);
//! - `getlastmodified` — the entry's mtime as an RFC 1123 HTTP-date (the
//!   oracle's `stats.mtime.toUTCString()`), for any entry — collections
//!   included — whose store reported one (H2/W5-F1: the oracle serves
//!   `stats.mtime` for every resource, and the heartbeat/`dirFastCheck`
//!   coherence contract refreshes directory mtimes through this property).
//!
//! A property the entry cannot compute is *unavailable*: a `<prop>` selection
//! answers it in the grouped 404 propstat (the oracle's `PropertyNotFound`
//! shape), `allprop` simply omits it (the oracle's `getAll` swallows
//! `PropertyNotFoundError`), and `propname` never lists it. Foreign-namespace
//! properties are never computable and always land in the 404 group.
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
use vb_sharefs::model::{EntryKind, PropfindEntry};
use vb_webdav::error::WebdavCodecError;
use vb_webdav::multistatus::{MultiStatus, Prop, PropStat, PropValue, Response, ResponseKind};
use vb_webdav::name::QName;
use vb_webdav::propfind::{PropfindMode, PropfindRequest};

/// RFC 1123 / RFC 7231 IMF-fixdate — the exact shape of the oracle's
/// `Date.toUTCString()` for `getlastmodified`: `Wdy, DD Mon YYYY HH:MM:SS
/// GMT`. Hand-rolled civil-date math (days since the epoch → proleptic
/// Gregorian y/m/d via Howard Hinnant's `civil_from_days`); no date crate.
/// The input is whole seconds since the Unix epoch (pre-epoch times are
/// unrepresentable here — stores report `None` for those and the property
/// goes unavailable).
#[must_use]
pub fn http_date(epoch_seconds: u64) -> String {
    const DAY_NAMES: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MONTH_NAMES: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let days = (epoch_seconds / 86_400) as i64;
    let seconds_of_day = epoch_seconds % 86_400;
    // civil_from_days (Hinnant). days >= 0 (u64 input), so the era floor is 0.
    let z = days + 719_468;
    let era = z / 146_097;
    let day_of_era = (z - era * 146_097) as u64; // 0..=146_096
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era as i64 + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153; // 0 = March
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    };
    if month <= 2 {
        year += 1;
    }
    format!(
        "{}, {:02} {} {} {:02}:{:02}:{:02} GMT",
        DAY_NAMES[(days % 7) as usize], // 1970-01-01 was a Thursday
        day,
        MONTH_NAMES[(month - 1) as usize],
        year,
        seconds_of_day / 3_600,
        (seconds_of_day % 3_600) / 60,
        seconds_of_day % 60,
    )
}

/// The value of one requested property for one entry, if computable.
fn live_value(name: &QName, entry: &PropfindEntry) -> Option<PropValue> {
    if !name.is_dav() {
        return None;
    }
    match name.local.as_str() {
        "resourcetype" => Some(match entry.kind {
            EntryKind::Collection => PropValue::Collection,
            EntryKind::File | EntryKind::Symlink => PropValue::Empty,
        }),
        // The oracle answers getcontentlength only for non-collections; a
        // store that could not compute the datum makes the property
        // unavailable (404 group / omitted from allprop), never a fabricated
        // value.
        "getcontentlength" if entry.kind != EntryKind::Collection => {
            entry.size.map(|size| PropValue::Text(size.to_string()))
        }
        // getlastmodified is live for every resource — collections included
        // (H2/W5-F1: the oracle serves `stats.mtime` for all resources).
        "getlastmodified" => entry.mtime.map(|mtime| PropValue::Text(http_date(mtime))),
        _ => None,
    }
}

/// The live property names computable for `entry`, in the oracle's `getAll`
/// insertion order (`getcontentlength`, `getlastmodified`, `resourcetype`).
fn live_names(entry: &PropfindEntry) -> Vec<QName> {
    ["getcontentlength", "getlastmodified", "resourcetype"]
        .into_iter()
        .map(QName::in_dav)
        .filter(|name| live_value(name, entry).is_some())
        .collect()
}

/// The 200 propstat's props for the allprop modes: every computable value.
fn live_props(entry: &PropfindEntry) -> Vec<Prop> {
    live_names(entry)
        .into_iter()
        .map(|name| {
            let value = live_value(&name, entry).expect("live names are computable");
            Prop::new(name, value)
        })
        .collect()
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
fn split_props<'a>(names: impl Iterator<Item = &'a QName>, entry: &PropfindEntry) -> (Vec<&'a QName>, Vec<&'a QName>) {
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
fn propstats_for(entry: &PropfindEntry, mode: &PropfindMode) -> Vec<PropStat> {
    let mut stats: Vec<PropStat> = Vec::new();
    match mode {
        PropfindMode::AllProp => {
            stats.push(PropStat::new(200, live_props(entry)));
        }
        PropfindMode::AllPropWith { include } => {
            stats.push(PropStat::new(200, live_props(entry)));
            let (_, missing) = split_props(include.iter(), entry);
            if !missing.is_empty() {
                stats.push(not_found_stat(&missing));
            }
        }
        PropfindMode::PropName => {
            // The oracle lists live names as empty elements.
            stats.push(PropStat::new(
                200,
                live_names(entry)
                    .into_iter()
                    .map(|name| Prop::new(name, PropValue::Empty))
                    .collect(),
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

fn not_found_stat(names: &[&QName]) -> PropStat {
    PropStat {
        status: 404,
        props: names.iter().map(|n| Prop::new((*n).clone(), PropValue::Empty)).collect(),
        description: Some(not_found_description(names)),
        error: None,
    }
}

/// Render the depth-selected entry set as the default (allprop) 207 body:
/// one response per entry, one 200 propstat carrying every computable live
/// property (`resourcetype`, plus `getcontentlength`/`getlastmodified` for
/// non-collections whose store reported them). An empty entry set serializes
/// to an empty `<multistatus/>` root.
#[must_use]
pub fn render_multistatus(entries: &[PropfindEntry]) -> String {
    let responses: Vec<Response> = entries
        .iter()
        .map(|entry| Response {
            href: entry.url.clone(),
            kind: ResponseKind::PropStats(vec![PropStat::new(200, live_props(entry))]),
        })
        .collect();
    MultiStatus { responses }.serialize()
}

/// Parse a PROPFIND request body (`None`/empty → allprop) and render the
/// matching 207 body for `entries`. A malformed or non-`propfind` body is
/// the codec's typed error — the wire layer answers 400 (the oracle's
/// `BadRequestError` path, reached only after the resource lookup succeeded).
pub fn render_propfind(entries: &[PropfindEntry], body: Option<&[u8]>) -> Result<String, WebdavCodecError> {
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

    fn entry(url: &str, kind: EntryKind) -> PropfindEntry {
        PropfindEntry {
            url: url.to_string(),
            kind,
            size: None,
            mtime: None,
        }
    }

    /// A file whose store reported both live-property data: size 5 bytes,
    /// mtime 1_769_430_000 = `Mon, 26 Jan 2026 12:20:00 GMT`.
    fn file_with_props() -> PropfindEntry {
        PropfindEntry {
            url: "/f.txt".to_string(),
            kind: EntryKind::File,
            size: Some(5),
            mtime: Some(1_769_430_000),
        }
    }

    const KNOWN_DATE: &str = "Mon, 26 Jan 2026 12:20:00 GMT";

    fn entries() -> Vec<PropfindEntry> {
        vec![entry("/", EntryKind::Collection), entry("/a%20b.txt", EntryKind::File)]
    }

    fn render(body: &str) -> String {
        render_propfind(&entries(), Some(body.as_bytes())).expect("renders")
    }

    fn render_one(entry: PropfindEntry, body: Option<&str>) -> String {
        render_propfind(&[entry], body.map(str::as_bytes)).expect("renders")
    }

    // ---- http_date ----

    #[test]
    fn http_date_epoch_and_known_instants() {
        assert_eq!(http_date(0), "Thu, 01 Jan 1970 00:00:00 GMT");
        assert_eq!(http_date(1_769_430_000), KNOWN_DATE);
        assert_eq!(http_date(1_798_027_200), "Wed, 23 Dec 2026 12:00:00 GMT");
        assert_eq!(http_date(951_782_400), "Tue, 29 Feb 2000 00:00:00 GMT");
        assert_eq!(http_date(2_147_483_647), "Tue, 19 Jan 2038 03:14:07 GMT");
    }

    // ---- existing oracle-shape pins (entries without size/mtime data) ----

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
        // Names only: empty <resourcetype/>, never <collection/>. The file
        // entry here has no size/mtime data, so only resourcetype is live.
        assert!(xml.contains("<prop><resourcetype/></prop>"), "{xml}");
        assert!(!xml.contains("<collection/>"), "{xml}");
        assert_eq!(xml.matches("<status>HTTP/1.1 200 OK</status>").count(), 2);
    }

    #[test]
    fn selected_splits_found_and_not_found_groups() {
        // The frozen guest's davfs2 body against entries WITHOUT store data:
        // resourcetype is computable, length/mtime are unavailable and land in
        // ONE grouped 404 propstat (the oracle's grouping).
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

    // ---- live properties from store data ----

    #[test]
    fn selected_file_props_render_200_with_exact_values() {
        // The davfs2 selection against a file whose store reported size and
        // mtime: everything lands in the 200 propstat, request order, with
        // the exact byte count and the RFC 1123 date.
        let xml = render_one(
            file_with_props(),
            Some(r#"<D:propfind xmlns:D="DAV:"><D:prop><D:resourcetype/><D:getcontentlength/><D:getlastmodified/></D:prop></D:propfind>"#),
        );
        assert!(xml.contains(&format!(
            "<propstat><status>HTTP/1.1 200 OK</status><prop><resourcetype/><getcontentlength>5</getcontentlength><getlastmodified>{KNOWN_DATE}</getlastmodified></prop></propstat>"
        )), "{xml}");
        assert!(!xml.contains("404"), "{xml}");
    }

    #[test]
    fn allprop_file_carries_length_and_mtime_in_oracle_order() {
        let xml = render_one(file_with_props(), None);
        assert!(xml.contains(&format!(
            "<prop><getcontentlength>5</getcontentlength><getlastmodified>{KNOWN_DATE}</getlastmodified><resourcetype/></prop>"
        )), "{xml}");
    }

    #[test]
    fn allprop_include_computable_file_props_are_not_404() {
        let xml = render_one(
            file_with_props(),
            Some(r#"<D:propfind xmlns:D="DAV:"><D:allprop><D:include><D:getcontentlength/></D:include></D:allprop></D:propfind>"#),
        );
        assert!(!xml.contains("404"), "{xml}");
        assert_eq!(xml.matches("<getcontentlength>5</getcontentlength>").count(), 1);
    }

    #[test]
    fn propname_lists_computable_file_names() {
        let xml = render_one(file_with_props(), Some(r#"<D:propfind xmlns:D="DAV:"><D:propname/></D:propfind>"#));
        assert!(xml.contains("<prop><getcontentlength/><getlastmodified/><resourcetype/></prop>"), "{xml}");
    }

    #[test]
    fn collection_without_mtime_data_omits_both_live_props() {
        // A collection whose store reported no mtime (e.g. MemStore without
        // a seeded clock): getlastmodified is unavailable like everything
        // else. allprop: the unavailable live props are simply absent (the
        // oracle's `getAll` swallows the miss).
        let xml = render_one(entry("/dir/", EntryKind::Collection), None);
        assert!(!xml.contains("getcontentlength"), "{xml}");
        assert!(!xml.contains("getlastmodified"), "{xml}");
        // <prop> selection: they land in the grouped 404 propstat instead.
        let xml = render_one(
            entry("/dir/", EntryKind::Collection),
            Some(r#"<D:propfind xmlns:D="DAV:"><D:prop><D:getcontentlength/><D:getlastmodified/></D:prop></D:propfind>"#),
        );
        assert!(xml.contains(
            "<propstat><status>HTTP/1.1 404 Not Found</status><responsedescription>The getcontentlength, getlastmodified properties were not found.</responsedescription><prop><getcontentlength/><getlastmodified/></prop></propstat>"
        ), "{xml}");
    }

    #[test]
    fn collection_with_mtime_renders_getlastmodified_200() {
        // H2/W5-F1: the oracle serves `stats.mtime` for every resource, so
        // the davfs2 selection against a collection whose store reported an
        // mtime answers getlastmodified 200; getcontentlength stays in the
        // 404 group (collections never report a size).
        let xml = render_one(
            PropfindEntry {
                url: "/dir/".to_string(),
                kind: EntryKind::Collection,
                size: None,
                mtime: Some(1_769_430_000),
            },
            Some(r#"<D:propfind xmlns:D="DAV:"><D:prop><D:resourcetype/><D:getcontentlength/><D:getlastmodified/></D:prop></D:propfind>"#),
        );
        assert!(xml.contains(
            r#"<propstat><status>HTTP/1.1 200 OK</status><prop><resourcetype><collection/></resourcetype><getlastmodified>Mon, 26 Jan 2026 12:20:00 GMT</getlastmodified></prop></propstat>"#
        ), "{xml}");
        assert!(xml.contains(
            "<propstat><status>HTTP/1.1 404 Not Found</status><responsedescription>The getcontentlength property was not found.</responsedescription><prop><getcontentlength/></prop></propstat>"
        ), "{xml}");
    }

    #[test]
    fn partial_store_data_renders_only_what_is_known() {
        // Size known, mtime absent: getcontentlength is 200, getlastmodified
        // is the lone 404 (no fabricated date).
        let entry = PropfindEntry {
            url: "/partial.txt".to_string(),
            kind: EntryKind::File,
            size: Some(3),
            mtime: None,
        };
        let xml = render_one(
            entry,
            Some(r#"<D:propfind xmlns:D="DAV:"><D:prop><D:getcontentlength/><D:getlastmodified/></D:prop></D:propfind>"#),
        );
        assert!(xml.contains("<propstat><status>HTTP/1.1 200 OK</status><prop><getcontentlength>3</getcontentlength></prop></propstat>"), "{xml}");
        assert!(xml.contains(
            "<propstat><status>HTTP/1.1 404 Not Found</status><responsedescription>The getlastmodified property was not found.</responsedescription><prop><getlastmodified/></prop></propstat>"
        ), "{xml}");
    }
}
