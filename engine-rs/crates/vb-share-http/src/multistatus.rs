//! Minimal 207 Multi-Status XML body — placeholder with the real seam.
//!
//! PROPFIND outcomes from [`vb_sharefs`] carry entries *as data*
//! (`BodyClass::Multistatus`); this module turns them into a wire body.
//!
//! # Seam (TODO: wire `vb-webdav`)
//!
//! The oracle-exact codec is `vb-webdav::multistatus` (`MultiStatus::
//! from_entries` + `serialize`, mirroring `nephele/dist/MultiStatus.js`).
//! That crate is mid-construction and does not compile yet, so this crate
//! cannot depend on it; the serializer below is a **minimal placeholder**
//! reproducing the oracle's shape for the one property davfs2 needs:
//!
//! ```xml
//! <?xml version="1.0" encoding="UTF-8"?>
//! <multistatus xmlns="DAV:">
//!   <response>
//!     <href>/subdir/</href>
//!     <propstat>
//!       <status>HTTP/1.1 200 OK</status>
//!       <prop><resourcetype><collection/></resourcetype></prop>
//!     </propstat>
//!   </response>
//!   ...
//! </multistatus>
//! ```
//!
//! TODO(vb-webdav stabilization): replace `render_multistatus` with
//! `vb_webdav::multistatus::MultiStatus::from_entries(entries).serialize()`
//! (adding the `vb-webdav` path dependency once its modules compile). The
//! entry set, ordering and canonical hrefs are identical either way —
//! `vb-sharefs` produces them, so the swap is body-serialization only.
//!
//! Deviations from the placeholder target (documented): no live properties
//! beyond `resourcetype` (the oracle's full propstat carries length/mtime —
//! future adapter data), and hrefs are taken verbatim from
//! [`vb_sharefs::model::Entry::url`] (already canonical + percent-encoded by
//! the store model).
use vb_sharefs::model::{Entry, EntryKind};

/// The XML declaration every WebDAV XML body in the product starts with
/// (same constant as the future `vb-webdav` codec).
const XML_DECLARATION: &str = r#"<?xml version="1.0" encoding="UTF-8"?>"#;

/// Status-line text for the per-response `<status>` element
/// (`nephele/dist/HTTPStatusMessages.js` shape: `HTTP/1.1 <code> <phrase>`).
fn status_line(code: u16) -> String {
    format!("HTTP/1.1 {code} {}", crate::response::reason_phrase(code))
}

/// Escape XML text content (minimal: the five predefined entities; entry
/// hrefs are canonical URL paths and never need more).
fn escape_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Render the depth-selected entry set as a minimal 207 body.
///
/// One `<response>` per entry: canonical href + a single 200 propstat
/// carrying only `resourcetype` (`<collection/>` for collections, empty
/// element otherwise) — the one property davfs2 needs to classify a listing.
/// An empty entry set serializes to an empty `<multistatus/>` root.
#[must_use]
pub fn render_multistatus(entries: &[Entry]) -> String {
    let mut out = String::from(XML_DECLARATION);
    if entries.is_empty() {
        out.push_str("<multistatus xmlns=\"DAV:\"/>");
        return out;
    }
    out.push_str("<multistatus xmlns=\"DAV:\">");
    for entry in entries {
        out.push_str("<response>");
        out.push_str("<href>");
        out.push_str(&escape_text(&entry.url));
        out.push_str("</href><propstat>");
        out.push_str("<status>");
        out.push_str(&status_line(200));
        out.push_str("</status><prop><resourcetype>");
        if entry.kind == EntryKind::Collection {
            out.push_str("<collection/>");
        }
        out.push_str("</resourcetype></prop></propstat></response>");
    }
    out.push_str("</multistatus>");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use vb_sharefs::model::Entry;

    #[test]
    fn empty_set_is_empty_root() {
        assert_eq!(render_multistatus(&[]), XML_DECLARATION.to_string() + "<multistatus xmlns=\"DAV:\"/>");
    }

    #[test]
    fn entries_render_oracle_shaped_responses() {
        let entries = vec![
            Entry { url: "/".to_string(), kind: EntryKind::Collection },
            Entry { url: "/a%20b.txt".to_string(), kind: EntryKind::File },
        ];
        let xml = render_multistatus(&entries);
        assert!(xml.starts_with(XML_DECLARATION));
        assert!(xml.contains("<multistatus xmlns=\"DAV:\">"));
        assert!(xml.contains("<href>/</href>"));
        assert!(xml.contains("<href>/a%20b.txt</href>"));
        assert!(xml.contains("<status>HTTP/1.1 200 OK</status>"));
        assert!(xml.contains("<collection/>"));
        // The file response has an empty resourcetype, the collection does not.
        assert_eq!(xml.matches("<collection/>").count(), 1);
        assert!(xml.ends_with("</multistatus>"));
    }
}