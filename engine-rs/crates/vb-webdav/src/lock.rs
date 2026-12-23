//! LOCK bodies: `lockinfo` request parsing, the `lockdiscovery`/active-lock
//! response serialization, the `Timeout` header codec, and lock tokens.
//!
//! Mirrors `nephele/dist/Methods/LOCK.js` + `Method.formatLocks`:
//!
//! - request: root must be `lockinfo` in `DAV:`, with a `lockscope`
//!   (`exclusive`/`shared`) — *"LOCK methods requires a lockscope element."*,
//!   a `locktype` (`write`) — *"LOCK methods requires a locktype element."*,
//!   and a non-empty `owner` — *"LOCK method requires a filled owner
//!   element."*; unknown values fail closed with the oracle's messages;
//! - response: `<prop xmlns="DAV:"><lockdiscovery>` with one
//!   `<activelock>` per lock in `formatLocks` order: `locktype`, `lockscope`,
//!   `depth`, `owner`, `timeout`, `locktoken`, `lockroot`;
//! - `Timeout` header: `Infinite` or comma-separated `Second-<n>` (the last
//!   valid value wins; anything else → *"Timeout header must contain only
//!   valid timeouts."*);
//! - tokens: `urn:uuid:…` bodies wrapped in `<…>` for the `Lock-Token`
//!   header (the oracle generates `urn:uuid:${uuid()}`).
//!
//! The product pins `locks: "disallow"` and the frozen guest runs davfs2 with
//! `use_locks 0`, so LOCK/UNLOCK never arrive in production; the codec feeds
//! the *typed* discovery the future locks store would produce.
use crate::error::WebdavCodecError;
use crate::xml::write::{escape_text, XML_DECLARATION};
use crate::xml::{parse::parse_document, Element};

/// The `lockscope` value of a lock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockScope {
    Exclusive,
    Shared,
}

/// The `locktype` value the server accepts (only `write`, per the oracle).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockType {
    Write,
}

/// The `owner` of a lock, captured to the two shapes that matter.
///
/// The oracle stores the parsed owner tree and echoes it verbatim; this
/// subset captures the `<owner><href>…</href></owner>` and
/// `<owner>text</owner>` forms (and empty), which is what real clients send;
/// deeper foreign-NS trees are preserved as [`Owner::Text`] of their
/// concatenated text.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum Owner {
    #[default]
    Empty,
    Href(String),
    Text(String),
}

impl Owner {
    #[must_use]
    fn is_filled(&self) -> bool {
        !matches!(self, Owner::Empty)
    }
}

/// A parsed LOCK request body (`lockinfo`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockInfo {
    pub scope: LockScope,
    pub lock_type: LockType,
    pub owner: Owner,
}

impl LockInfo {
    /// Parse a LOCK body. A missing/blank body, a non-`lockinfo` root, a
    /// missing `lockscope`/`locktype`/`owner`, or an unsupported value is a
    /// typed error carrying the oracle's message.
    pub fn parse(body: Option<&[u8]>) -> Result<Self, WebdavCodecError> {
        let body = body.unwrap_or_default();
        if body.iter().all(u8::is_ascii_whitespace) {
            return Err(WebdavCodecError::invalid_body(
                "The given body was not understood by the server.",
            ));
        }
        let doc = parse_document(body)?;
        let root = &doc.root;
        if !root.name.is_dav() || root.name.local != "lockinfo" {
            return Err(WebdavCodecError::invalid_body(
                "LOCK methods requires a lockinfo element.",
            ));
        }
        let mut scope: Option<LockScope> = None;
        let mut lock_type: Option<LockType> = None;
        let mut owner: Option<Owner> = None;

        for child in root.elements() {
            if !child.name.is_dav() {
                continue;
            }
            match child.name.local.as_str() {
                // First occurrence wins per key (the oracle reads
                // `lockscope[0]`/`locktype[0]`/`owner[0]`).
                "lockscope" if scope.is_none() => scope = Some(parse_scope(child)?),
                "locktype" if lock_type.is_none() => lock_type = Some(parse_lock_type(child)?),
                "owner" if owner.is_none() => owner = Some(parse_owner(child)?),
                // Other DAV children are ignored (the oracle only reads the
                // three keys above).
                _ => {}
            }
        }

        let scope = scope.ok_or_else(|| {
            WebdavCodecError::invalid_body("LOCK methods requires a lockscope element.")
        })?;
        let lock_type = lock_type
            .ok_or_else(|| WebdavCodecError::invalid_body("LOCK methods requires a locktype element."))?;
        let owner = owner.ok_or_else(|| {
            WebdavCodecError::invalid_body("LOCK method requires a filled owner element.")
        })?;
        if !owner.is_filled() {
            return Err(WebdavCodecError::invalid_body(
                "LOCK method requires a filled owner element.",
            ));
        }

        Ok(Self {
            scope,
            lock_type,
            owner,
        })
    }
}

fn parse_scope(lockscope: &Element) -> Result<LockScope, WebdavCodecError> {
    for child in lockscope.elements() {
        if child.name.is_dav() {
            return match child.name.local.as_str() {
                "exclusive" => Ok(LockScope::Exclusive),
                "shared" => Ok(LockScope::Shared),
                _ => Err(WebdavCodecError::invalid_body(
                    "This server only supports exclusive and shared locks.",
                )),
            };
        }
    }
    Err(WebdavCodecError::invalid_body(
        "LOCK methods requires a lockscope element.",
    ))
}

fn parse_lock_type(locktype: &Element) -> Result<LockType, WebdavCodecError> {
    for child in locktype.elements() {
        if child.name.is_dav() {
            return match child.name.local.as_str() {
                "write" => Ok(LockType::Write),
                _ => Err(WebdavCodecError::invalid_body(
                    "This server only supports write locks.",
                )),
            };
        }
    }
    Err(WebdavCodecError::invalid_body(
        "LOCK methods requires a locktype element.",
    ))
}

fn parse_owner(owner: &Element) -> Result<Owner, WebdavCodecError> {
    // `<owner><href>…</href></owner>` wins; else direct text; else empty.
    for child in owner.elements() {
        if child.name.is_dav() && child.name.local == "href" {
            if let Some(text) = child.plain_text() {
                return Ok(Owner::Href(text));
            }
        }
    }
    let text = owner.text_content().trim().to_string();
    if text.is_empty() {
        Ok(Owner::Empty)
    } else {
        Ok(Owner::Text(text))
    }
}

/// The lock depth carried on a discovered lock (header-derived at request
/// time; the oracle only accepts `0`/`infinity` for LOCK).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockDepth {
    Zero,
    Infinity,
}

impl LockDepth {
    #[must_use]
    pub const fn wire_str(&self) -> &'static str {
        match self {
            Self::Zero => "0",
            Self::Infinity => "infinity",
        }
    }
}

/// A lock timeout: `Infinite` or a whole number of seconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockTimeout {
    Infinite,
    Seconds(u64),
}

impl LockTimeout {
    /// Parse the `Timeout` header (`Infinite`, or comma-separated `Second-<n>`;
    /// last valid value wins; invalid → error, exactly like LOCK.js's loop).
    pub fn from_header(value: Option<&str>) -> Result<Self, WebdavCodecError> {
        let value = value.unwrap_or("Infinite");
        if value.trim().is_empty() {
            return Err(WebdavCodecError::invalid_body(
                "Timeout header must contain only valid timeouts.",
            ));
        }
        let mut chosen: Option<LockTimeout> = None;
        for part in value.split(',') {
            let part = part.trim();
            if part == "Infinite" {
                chosen = Some(LockTimeout::Infinite);
            } else if let Some(secs) = part.strip_prefix("Second-") {
                let secs: u64 = secs
                    .parse()
                    .map_err(|_| WebdavCodecError::invalid_body(
                        "Timeout header must contain only valid timeouts.",
                    ))?;
                chosen = Some(LockTimeout::Seconds(secs));
            } else {
                return Err(WebdavCodecError::invalid_body(
                    "Timeout header must contain only valid timeouts.",
                ));
            }
        }
        Ok(chosen.unwrap_or(LockTimeout::Infinite))
    }

    /// The wire form `formatLocks` emits (`Second-<n>` or `Infinite`).
    #[must_use]
    pub fn wire_str(&self) -> String {
        match self {
            Self::Infinite => "Infinite".to_string(),
            Self::Seconds(secs) => format!("Second-{secs}"),
        }
    }
}

/// A lock token (`urn:uuid:…`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct LockToken(pub String);

impl LockToken {
    /// The wire form `<urn:uuid:…>` used by the `Lock-Token` header and the
    /// `If` header (the oracle's `formatLocks` renders `href` with the bare
    /// token, the header wraps it in angle brackets).
    #[must_use]
    pub fn to_header(&self) -> String {
        format!("<{}>", self.0)
    }
}

impl std::fmt::Display for LockToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.to_header())
    }
}

/// One discovered active lock (serialized inside `lockdiscovery`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveLock {
    pub scope: LockScope,
    pub depth: LockDepth,
    pub owner: Owner,
    pub timeout: LockTimeout,
    /// The bare token (`urn:uuid:…` — no angle brackets).
    pub token: LockToken,
    /// The canonical URL pathname of the lock root.
    pub root: String,
}

/// Serialize the LOCK response body: `<prop xmlns="DAV:"><lockdiscovery>…`
/// for the given locks (empty list → `<lockdiscovery/>`), oracle-identical.
#[must_use]
pub fn lock_discovery_body(locks: &[ActiveLock]) -> String {
    let mut out = String::from(XML_DECLARATION);
    out.push_str("<prop xmlns=\"DAV:\">");
    if locks.is_empty() {
        out.push_str("<lockdiscovery/></prop>");
        return out;
    }
    out.push_str("<lockdiscovery>");
    for lock in locks {
        out.push_str("<activelock>");
        out.push_str("<locktype><write/></locktype>");
        out.push_str("<lockscope>");
        match lock.scope {
            LockScope::Exclusive => out.push_str("<exclusive/>"),
            LockScope::Shared => out.push_str("<shared/>"),
        }
        out.push_str("</lockscope>");
        out.push_str("<depth>");
        out.push_str(lock.depth.wire_str());
        out.push_str("</depth>");
        write_owner(&mut out, &lock.owner);
        out.push_str("<timeout>");
        out.push_str(&lock.timeout.wire_str());
        out.push_str("</timeout>");
        out.push_str("<locktoken><href>");
        out.push_str(&escape_text(&lock.token.0));
        out.push_str("</href></locktoken>");
        out.push_str("<lockroot><href>");
        out.push_str(&escape_text(&lock.root));
        out.push_str("</href></lockroot>");
        out.push_str("</activelock>");
    }
    out.push_str("</lockdiscovery></prop>");
    out
}

fn write_owner(out: &mut String, owner: &Owner) {
    out.push_str("<owner>");
    match owner {
        Owner::Empty => {}
        Owner::Href(href) => {
            out.push_str("<href>");
            out.push_str(&escape_text(href));
            out.push_str("</href>");
        }
        Owner::Text(text) => out.push_str(&escape_text(text)),
    }
    out.push_str("</owner>");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_str(body: &str) -> LockInfo {
        LockInfo::parse(Some(body.as_bytes())).expect("parse ok")
    }

    fn davfs2_style_owner() -> String {
        r#"<D:lockinfo xmlns:D="DAV:">
             <D:lockscope><D:exclusive/></D:lockscope>
             <D:locktype><D:write/></D:locktype>
             <D:owner><D:href>http://example.com/~davfs2</D:href></D:owner>
           </D:lockinfo>"#
            .to_string()
    }

    #[test]
    fn davfs2_style_exclusive_write_owner_href() {
        let info = parse_str(&davfs2_style_owner());
        assert_eq!(info.scope, LockScope::Exclusive);
        assert_eq!(info.lock_type, LockType::Write);
        assert_eq!(info.owner, Owner::Href("http://example.com/~davfs2".into()));
    }

    #[test]
    fn shared_scope_and_text_owner() {
        let info = parse_str(
            r#"<D:lockinfo xmlns:D="DAV:"><D:lockscope><D:shared/></D:lockscope><D:locktype><D:write/></D:locktype><D:owner>me</D:owner></D:lockinfo>"#,
        );
        assert_eq!(info.scope, LockScope::Shared);
        assert_eq!(info.owner, Owner::Text("me".into()));
    }

    #[test]
    fn empty_owner_rejected_with_oracle_message() {
        let err = LockInfo::parse(Some(
            r#"<D:lockinfo xmlns:D="DAV:"><D:lockscope><D:exclusive/></D:lockscope><D:locktype><D:write/></D:locktype><D:owner/></D:lockinfo>"#.as_bytes(),
        ))
        .unwrap_err();
        assert_eq!(err.message(), "LOCK method requires a filled owner element.");
    }

    #[test]
    fn missing_parts_rejected_with_oracle_messages() {
        let cases: &[(&str, &str)] = &[
            (r#"<x xmlns="urn:x"/>"#, "LOCK methods requires a lockinfo element."),
            (
                r#"<D:lockinfo xmlns:D="DAV:"><D:locktype><D:write/></D:locktype><D:owner>x</D:owner></D:lockinfo>"#,
                "LOCK methods requires a lockscope element.",
            ),
            (
                r#"<D:lockinfo xmlns:D="DAV:"><D:lockscope><D:exclusive/></D:lockscope><D:owner>x</D:owner></D:lockinfo>"#,
                "LOCK methods requires a locktype element.",
            ),
            (
                r#"<D:lockinfo xmlns:D="DAV:"><D:lockscope><D:read/></D:lockscope><D:locktype><D:write/></D:locktype><D:owner>x</D:owner></D:lockinfo>"#,
                "This server only supports exclusive and shared locks.",
            ),
            (
                r#"<D:lockinfo xmlns:D="DAV:"><D:lockscope><D:exclusive/></D:lockscope><D:locktype><D:read/></D:locktype><D:owner>x</D:owner></D:lockinfo>"#,
                "This server only supports write locks.",
            ),
            (r#"<D:lockinfo xmlns:D="DAV:"><D:lockscope><D:exclusive/></D:lockscope><D:locktype><D:write/></D:locktype></D:lockinfo>"#, "LOCK method requires a filled owner element."),
        ];
        for (body, message) in cases {
            let err = LockInfo::parse(Some(body.as_bytes())).unwrap_err();
            assert_eq!(err.message(), *message, "body {body}");
        }
    }

    #[test]
    fn blank_body_rejected() {
        assert_eq!(
            LockInfo::parse(None).unwrap_err().message(),
            "The given body was not understood by the server."
        );
    }

    #[test]
    fn timeout_header_parses_infinite_and_seconds() {
        assert_eq!(LockTimeout::from_header(None).unwrap(), LockTimeout::Infinite);
        assert_eq!(LockTimeout::from_header(Some("Infinite")).unwrap(), LockTimeout::Infinite);
        assert_eq!(LockTimeout::from_header(Some("Second-300")).unwrap(), LockTimeout::Seconds(300));
        // Comma list: last valid wins (LOCK.js scans without breaking).
        assert_eq!(LockTimeout::from_header(Some("Second-1, Second-2, Infinite")).unwrap(), LockTimeout::Infinite);
        assert_eq!(LockTimeout::from_header(Some("Infinite, Second-45")).unwrap(), LockTimeout::Seconds(45));
        for bad in ["", "  ", "Second-", "Second-x", "2", "second-30", "INFINITE"] {
            assert!(LockTimeout::from_header(Some(bad)).is_err(), "bad {bad:?}");
        }
        assert_eq!(LockTimeout::Seconds(45).wire_str(), "Second-45");
        assert_eq!(LockTimeout::Infinite.wire_str(), "Infinite");
    }

    #[test]
    fn token_header_round_trip() {
        let token = LockToken("urn:uuid:12345678-1234-1234-1234-123456789abc".into());
        assert_eq!(token.to_header(), "<urn:uuid:12345678-1234-1234-1234-123456789abc>");
    }

    #[test]
    fn discovery_single_and_multiple_locks_golden() {
        let locks = vec![ActiveLock {
            scope: LockScope::Exclusive,
            depth: LockDepth::Zero,
            owner: Owner::Href("http://example.com/~davfs2".into()),
            timeout: LockTimeout::Seconds(300),
            token: LockToken("urn:uuid:aaa".into()),
            root: "/dir/".to_string(),
        }];
        let body = lock_discovery_body(&locks);
        assert_eq!(
            body,
            r#"<?xml version="1.0" encoding="UTF-8"?><prop xmlns="DAV:"><lockdiscovery><activelock><locktype><write/></locktype><lockscope><exclusive/></lockscope><depth>0</depth><owner><href>http://example.com/~davfs2</href></owner><timeout>Second-300</timeout><locktoken><href>urn:uuid:aaa</href></locktoken><lockroot><href>/dir/</href></lockroot></activelock></lockdiscovery></prop>"#
        );

        let multi = lock_discovery_body(&[
            ActiveLock {
                scope: LockScope::Shared,
                depth: LockDepth::Infinity,
                owner: Owner::Text("me".into()),
                timeout: LockTimeout::Infinite,
                token: LockToken("urn:uuid:bbb".into()),
                root: "/".to_string(),
            },
            ActiveLock {
                scope: LockScope::Exclusive,
                depth: LockDepth::Zero,
                owner: Owner::Empty,
                timeout: LockTimeout::Seconds(1),
                token: LockToken("urn:uuid:ccc".into()),
                root: "/x".to_string(),
            },
        ]);
        assert!(multi.contains("<depth>infinity</depth>"), "got {multi}");
        assert!(multi.contains("<owner>me</owner>"), "got {multi}");
        assert!(multi.contains("<timeout>Infinite</timeout>"), "got {multi}");
        assert!(multi.contains("<owner></owner>"), "got {multi}");
        assert!(multi.contains("<timeout>Second-1</timeout>"), "got {multi}");
        assert!(multi.matches("<activelock>").count() == 2, "got {multi}");
    }

    #[test]
    fn discovery_no_locks_is_empty() {
        assert_eq!(
            lock_discovery_body(&[]),
            r#"<?xml version="1.0" encoding="UTF-8"?><prop xmlns="DAV:"><lockdiscovery/></prop>"#
        );
    }

    #[test]
    fn owner_text_is_escaped() {
        let body = lock_discovery_body(&[ActiveLock {
            scope: LockScope::Shared,
            depth: LockDepth::Zero,
            owner: Owner::Text("a & b <c>".into()),
            timeout: LockTimeout::Infinite,
            token: LockToken("urn:uuid:t".into()),
            root: "/".to_string(),
        }]);
        assert!(body.contains("<owner>a &amp; b &lt;c&gt;</owner>"), "got {body}");
    }

    #[test]
    fn lockinfo_ignores_unknown_dav_and_foreign_children() {
        // A second lockscope (duplicate) — first wins, like the oracle's
        // `lockscope[0]`; unknown children ignored.
        let info = parse_str(
            r#"<D:lockinfo xmlns:D="DAV:" xmlns:z="urn:z"><z:thing/><D:foo/><D:lockscope><D:shared/></D:lockscope><D:lockscope><D:exclusive/></D:lockscope><D:locktype><D:write/></D:locktype><D:owner><z:nested>deep &amp; text</z:nested></D:owner></D:lockinfo>"#,
        );
        assert_eq!(info.scope, LockScope::Shared);
        assert_eq!(info.owner, Owner::Text("deep & text".into()));
    }
}
