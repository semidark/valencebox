//! HTTP/1.1 response construction: status line + headers + body bytes, and
//! the mapping from pure-crate outcomes (`vb_sharefs::Outcome`,
//! `vb_share::error::ShareError`) to wire responses.
//!
//! Framing is strict HTTP/1.1 (CRLF, `Content-Length` on every response that
//! may have a body, no chunked — the codec rejects `Transfer-Encoding`
//! inbound, so nothing chunked goes out either). Keep-alive decisions belong
//! to the connection driver ([`crate::server`]), which passes them in as a
//! [`ConnMode`].
//!
//! # Placeholder deviations (documented; parity is a follow-up)
//!
//! - **Reason phrases / bodies**: the oracle (express + nephele) answers
//!   errors with HTML bodies and derives `Content-Type` from file extensions;
//!   this server sends short `text/plain` bodies and no `Content-Type` for
//!   file GETs (davfs2 consumes status codes; it re-derives types locally).
//!   TODO(oracle parity): HTML error bodies + extension-derived MIME.
//! - **HEAD `Content-Length`**: node answers HEAD with the file's real
//!   `Content-Length`; this server sends `Content-Length: 0` (valid HTTP/1.1;
//!   davfs2 does not rely on it). TODO(oracle parity).
//! - **OPTIONS**: oracle parity, probed live against the deployed
//!   `http-share.ts` config: 200 + `Cache-Control: max-age=604800`, `Date`,
//!   `Allow`, `DAV: 1, 3`, `Content-Length: 0` on every path, auth-exempt.
//!   The earlier note here ("davfs2 probes capabilities via the status line")
//!   was empirically false — davfs2 1.7.0 gates the mount on the `DAV`
//!   header containing class 1 (`engine-rs/review/EVIDENCE-2026-12-24-h2.md`
//!   §2). Class 2 is absent because `http-share.ts` sets `locks: "disallow"`
//!   (`@nephele/adapter-file-system` `getComplianceClasses` → `[]`), so
//!   nephele advertises `1, 3` and omits LOCK/UNLOCK from `Allow`
//!   (`nephele/dist/Methods/OPTIONS.js` adds them only with class 2). The
//!   oracle's `Server`/`X-Powered-By` are server identification, not
//!   compliance headers, and are not replicated. `OPTIONS *` stays the
//!   policy's fail-closed 400 (the oracle's express 404s it — no route
//!   matches `*` — and advertises nothing there; davfs2 only sends
//!   origin-form).
use vb_share::error::ShareError;
use vb_share::request::RequestParseError;
use vb_sharefs::model::{BodyClass, Outcome};
use vb_sharefs::store::StoreError;

use crate::multistatus::{http_date, render_multistatus};

/// Keep-alive decision for one response.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnMode {
    /// Send `Connection: keep-alive` (HTTP/1.1 default; the driver only
    /// chooses this when the request allows a follow-up on the same socket).
    KeepAlive,
    /// Send `Connection: close` and shut the socket down after flushing.
    Close,
}

/// A fully constructed HTTP/1.1 response.
///
/// Streamed GET bodies (H3): when `stream` is `Some`, the head is written
/// and then the reader is drained in bounded chunks by the connection
/// driver ([`crate::server`]) — `body` stays empty and `Content-Length` was
/// already attached from the store-reported size. Also not
/// `Clone`/`Debug`/`Eq` anymore: a boxed reader has none of those.
pub struct Response {
    pub status: u16,
    pub headers: Vec<(&'static str, String)>,
    pub body: Vec<u8>,
    /// Streaming body (overrides `body` when set): never materialized whole.
    pub stream: Option<Box<dyn std::io::Read + Send>>,
    pub mode: ConnMode,
}

impl Response {
    /// Attach the streamed body the connection driver drains after the head.
    #[must_use]
    pub fn with_stream(mut self, stream: Box<dyn std::io::Read + Send>) -> Self {
        self.stream = Some(stream);
        self
    }

    /// Detach the streamed body, if any (the driver drains it in bounded
    /// chunks — see [`Self::head_bytes`]).
    pub fn take_stream(&mut self) -> Option<Box<dyn std::io::Read + Send>> {
        self.stream.take()
    }

    /// Serialize to wire bytes (status line + `Connection` + headers +
    /// blank line + body). For responses with a `stream` body this emits
    /// only the head — the driver writes the drained body afterwards.
    #[must_use]
    pub fn serialize(&self) -> Vec<u8> {
        let mut out = self.head_bytes();
        if self.stream.is_none() {
            out.extend_from_slice(&self.body);
        }
        out
    }

    /// The wire head: status line + `Connection` + headers + blank line.
    /// The streaming driver writes this, then drains [`Self::stream`].
    #[must_use]
    pub fn head_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(128);
        out.extend_from_slice(format!("HTTP/1.1 {} {}\r\n", self.status, reason_phrase(self.status)).as_bytes());
        // The connection decision travels on the wire (HTTP/1.1: `close`
        // must be explicit; `keep-alive` is the default but sent for
        // clarity).
        let connection = match self.mode {
            ConnMode::KeepAlive => "keep-alive",
            ConnMode::Close => "close",
        };
        out.extend_from_slice(format!("Connection: {connection}\r\n").as_bytes());
        for (name, value) in &self.headers {
            out.extend_from_slice(format!("{name}: {value}\r\n").as_bytes());
        }
        out.extend_from_slice(b"\r\n");
        out
    }
}

/// The status-line reason phrase. Subset of `nephele/dist/HTTPStatusMessages.js`
/// covering every status this server can produce (plus the RFC 7231 ones the
/// pure crates map). Unknown codes fall back to an empty phrase — the status
/// line stays valid (`HTTP/1.1 <code> ` would be malformed, so unknown codes
/// get "Unknown" instead).
#[must_use]
pub fn reason_phrase(code: u16) -> &'static str {
    match code {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        207 => "Multi-Status",
        304 => "Not Modified",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        412 => "Precondition Failed",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        423 => "Locked",
        424 => "Failed Dependency",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        507 => "Insufficient Storage",
        _ => "Unknown",
    }
}

/// Minimal `text/plain` error body (placeholder; see module docs).
fn text_body(status: u16) -> Vec<u8> {
    format!("{}\n", reason_phrase(status)).into_bytes()
}

fn base(status: u16, mode: ConnMode) -> Response {
    Response { status, headers: vec![], body: vec![], stream: None, mode }
}

/// The oracle's OPTIONS compliance classes (`DAV` header): `1, 3`. Class 2
/// is absent because `http-share.ts` configures the adapter with
/// `locks: "disallow"` (`@nephele/adapter-file-system/dist/Adapter.js`
/// `getComplianceClasses` returns `[]`), and `nephele/dist/Methods/OPTIONS.js`
/// prepends only `'1', '3'`. davfs2 refuses to mount unless class 1 is
/// advertised here (the header, not the status line — see module docs).
pub const OPTIONS_DAV: &str = "1, 3";

/// The oracle's OPTIONS `Allow` list: `nephele/dist/Methods/OPTIONS.js`
/// `allowedMethods` with the locks-disallow adapter (LOCK/UNLOCK are added
/// only when class 2 is advertised; the adapter's `getAllowedMethods`
/// contributes nothing).
pub const OPTIONS_ALLOW: &str = "OPTIONS, GET, HEAD, POST, PUT, DELETE, COPY, MOVE, MKCOL, PROPFIND, PROPPATCH";

/// The adapter's fixed OPTIONS `Cache-Control`
/// (`@nephele/adapter-file-system/dist/Adapter.js`
/// `getOptionsResponseCacheControl`).
pub const OPTIONS_CACHE_CONTROL: &str = "max-age=604800";

/// Whole seconds since the Unix epoch, for the OPTIONS `Date` header (the
/// oracle sends `new Date().toUTCString()`). A clock before the epoch
/// (impossible on any real host) clamps to the epoch.
fn now_epoch_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// Map a [`ShareError`] (policy refusal) to its wire response. 401s carry
/// the authenticator's `WWW-Authenticate` challenge; every other status
/// gets a minimal body.
#[must_use]
pub fn from_share_error(err: &ShareError, mode: ConnMode) -> Response {
    let mut resp = base(err.status(), mode);
    resp.headers.push(("Content-Type", "text/plain; charset=utf-8".to_string()));
    if let Some(challenge) = err.www_authenticate() {
        resp.headers.push(("WWW-Authenticate", challenge.to_string()));
    }
    resp.body = text_body(err.status());
    set_content_length(&mut resp);
    resp
}

/// Map a codec failure to its wire response: the codec's status (400 for
/// every head-level failure; [`RequestParseError::BodyTooLarge`] → 413),
/// minimal body. The connection driver closes the socket after this (the
/// codec contract: a broken head is never re-parsed).
#[must_use]
pub fn from_parse_error(err: &RequestParseError, mode: ConnMode) -> Response {
    let status = err.status();
    let mut resp = base(status, mode);
    resp.headers.push(("Content-Type", "text/plain; charset=utf-8".to_string()));
    resp.body = text_body(status);
    set_content_length(&mut resp);
    resp
}

/// 207 with a pre-rendered Multi-Status XML body (the PROPFIND path, where
/// the request body selected the property set — see [`crate::multistatus`]).
/// The oracle's 207 `Content-Type` is `application/xml; charset=utf-8`.
#[must_use]
pub fn multistatus(xml: String, mode: ConnMode) -> Response {
    let mut resp = base(207, mode);
    resp.headers.push(("Content-Type", "application/xml; charset=utf-8".to_string()));
    resp.body = xml.into_bytes();
    set_content_length(&mut resp);
    resp
}

/// 400 for a request body the `vb-webdav` codec refused (e.g. a PROPFIND
/// body whose root is not `DAV:propfind` — the oracle's `BadRequestError`).
#[must_use]
pub fn bad_request_body(message: &str, mode: ConnMode) -> Response {
    let mut resp = base(400, mode);
    resp.headers.push(("Content-Type", "text/plain; charset=utf-8".to_string()));
    resp.body = format!("{message}\n").into_bytes();
    set_content_length(&mut resp);
    resp
}

/// 415 for routed methods the wire layer refuses before the service (MKCOL
/// with a body — `nephele/dist/Methods/MKCOL.js`; the service docs pin this
/// as wire-layer behavior).
#[must_use]
pub fn unsupported_media_type(mode: ConnMode) -> Response {
    let mut resp = base(415, mode);
    resp.headers.push(("Content-Type", "text/plain; charset=utf-8".to_string()));
    resp.body = text_body(415);
    set_content_length(&mut resp);
    resp
}

/// Map a store error the wire layer surfaces directly (the streamed-GET
/// reader open, which happens outside the service's own mapping) to the
/// statuses `ShareFs::store_error` produces for the same error.
#[must_use]
pub fn from_store_error(err: &StoreError, mode: ConnMode) -> Response {
    let status = match err {
        StoreError::NotFound => 404,
        StoreError::Exists => 405,
        StoreError::ParentMissing => 409,
        StoreError::ParentNotCollection => 403,
        StoreError::WrongKind => 405,
        StoreError::Symlink | StoreError::Forbidden => 403,
    };
    let mut resp = base(status, mode);
    resp.headers.push(("Content-Type", "text/plain; charset=utf-8".to_string()));
    resp.body = text_body(status);
    set_content_length(&mut resp);
    resp
}

/// Map a [`vb_sharefs`] outcome to its wire response (status + body class →
/// status line, headers, bytes).
#[must_use]
pub fn from_outcome(outcome: &Outcome, mode: ConnMode) -> Response {
    let mut resp = base(outcome.status, mode);
    match &outcome.body {
        BodyClass::GetFile { contents } => match contents {
            // GET of a file: 200 + bytes. (A 200 with `None` is HEAD — the
            // service strips contents for HEAD; see BodyClass docs.)
            Some(bytes) => {
                resp.body = bytes.clone();
                set_content_length(&mut resp);
            }
            // 204 (collection GET/HEAD) must not carry a body or
            // Content-Length (RFC 9110 §6.4); 200-with-no-body is HEAD →
            // Content-Length: 0 (TODO(oracle parity): real length).
            None if resp.status == 204 => {}
            None => {
                set_content_length(&mut resp);
            }
        },
        // Streamed GET (H3): the head carries Content-Length from the
        // store-reported size; the connection driver attches the reader via
        // `with_stream` and drains it in bounded chunks.
        BodyClass::StreamFile { size } => {
            resp.headers.push(("Content-Length", size.to_string()));
        }
        BodyClass::Created => set_content_length(&mut resp),
        // MOVE to a new destination: the source sets `Location` +
        // `Content-Length: 0` (`MOVE.js`); this server sends the canonical
        // share-relative URL as the Location value.
        BodyClass::CreatedWithLocation { location } => {
            resp.headers.push(("Location", location.clone()));
            set_content_length(&mut resp);
        }
        // 204: no body, no Content-Length.
        BodyClass::PutOk => {}
        BodyClass::Multistatus { entries } => {
            let xml = render_multistatus(entries);
            resp.headers.push(("Content-Type", "application/xml; charset=utf-8".to_string()));
            resp.body = xml.into_bytes();
            set_content_length(&mut resp);
        }
        BodyClass::Options => {
            // davfs2's mount gate: the oracle answers OPTIONS on every path
            // (root, collection, file, missing) with this exact set,
            // authenticated or not — header order matches the oracle's
            // `response.set` block (Cache-Control, Date, Allow, DAV,
            // Content-Length). See the module docs for the live probe.
            resp.headers.push(("Cache-Control", OPTIONS_CACHE_CONTROL.to_string()));
            resp.headers.push(("Date", http_date(now_epoch_seconds())));
            resp.headers.push(("Allow", OPTIONS_ALLOW.to_string()));
            resp.headers.push(("DAV", OPTIONS_DAV.to_string()));
            set_content_length(&mut resp);
        }
        BodyClass::BadRequest
        | BodyClass::Forbidden
        | BodyClass::NotFound
        | BodyClass::MethodNotAllowed
        | BodyClass::Conflict
        | BodyClass::PreconditionFailed
        | BodyClass::NotImplemented
        | BodyClass::Internal => {
            resp.headers.push(("Content-Type", "text/plain; charset=utf-8".to_string()));
            resp.body = text_body(resp.status);
            set_content_length(&mut resp);
        }
    }
    resp
}

/// `Content-Length` for every response that may carry a body — except 204,
/// which must never include it (RFC 9110).
fn set_content_length(resp: &mut Response) {
    if resp.status == 204 {
        return;
    }
    let len = resp.body.len();
    resp.headers.push(("Content-Length", len.to_string()));
}

#[cfg(test)]
mod tests {
    use super::*;
    use vb_sharefs::model::{EntryKind, PropfindEntry};

    #[test]
    fn status_line_shape() {
        let resp = from_outcome(&Outcome::created(), ConnMode::KeepAlive);
        let bytes = resp.serialize();
        let text = String::from_utf8(bytes).expect("ascii");
        assert!(text.starts_with("HTTP/1.1 201 Created\r\n"));
        assert!(text.contains("Content-Length: 0\r\n"));
        assert!(text.ends_with("\r\n\r\n"));
    }

    #[test]
    fn outcome_204_omits_content_length() {
        let resp = from_outcome(&Outcome::put_ok(), ConnMode::Close);
        let text = String::from_utf8(resp.serialize()).expect("ascii");
        assert!(text.starts_with("HTTP/1.1 204 No Content\r\n"));
        assert!(!text.contains("Content-Length"));
        assert!(text.contains("Connection: close\r\n"));
        assert!(text.ends_with("\r\n\r\n"));
    }

    /// MOVE to a new destination: the source's `201 + Location +
    /// Content-Length: 0` (`MOVE.js`).
    #[test]
    fn move_created_carries_location_and_zero_length() {
        let resp = from_outcome(&Outcome::created_at("/dir/file.txt".to_string()), ConnMode::KeepAlive);
        assert_eq!(resp.status, 201);
        let text = String::from_utf8(resp.serialize()).expect("ascii");
        assert!(text.starts_with("HTTP/1.1 201 Created\r\n"), "{text}");
        assert!(text.contains("Location: /dir/file.txt\r\n"), "{text}");
        assert!(text.contains("Content-Length: 0\r\n"), "{text}");
    }

    /// 412 (Overwrite: F) renders like the other error classes.
    #[test]
    fn precondition_failed_is_412_with_body() {
        let resp = from_outcome(&Outcome::precondition_failed(), ConnMode::KeepAlive);
        assert_eq!(resp.status, 412);
        let text = String::from_utf8(resp.serialize()).expect("ascii");
        assert!(text.starts_with("HTTP/1.1 412 Precondition Failed\r\n"), "{text}");
    }

    #[test]
    fn multistatus_body_is_xml_with_length() {
        let entries = vec![PropfindEntry {
            url: "/".to_string(),
            kind: EntryKind::Collection,
            size: None,
            mtime: None,
        }];
        let resp = from_outcome(&Outcome::multistatus(entries), ConnMode::KeepAlive);
        assert_eq!(resp.status, 207);
        let text = String::from_utf8(resp.serialize()).expect("utf8");
        assert!(text.contains("Content-Type: application/xml; charset=utf-8\r\n"));
        assert!(text.contains("<multistatus xmlns=\"DAV:\">"));
    }

    #[test]
    fn unauthorized_carries_www_authenticate() {
        let err = ShareError::Unauthorized("You must authenticate to access this server.".to_string());
        let resp = from_share_error(&err, ConnMode::Close);
        assert_eq!(resp.status, 401);
        let text = String::from_utf8(resp.serialize()).expect("ascii");
        assert!(text.contains("WWW-Authenticate: Basic realm=\"ValenceBox Workspace\", charset=\"UTF-8\"\r\n"));
    }

    #[test]
    fn parse_error_is_400() {
        let resp = from_parse_error(&RequestParseError::RequestLineMalformed, ConnMode::Close);
        assert_eq!(resp.status, 400);
        assert!(String::from_utf8(resp.serialize()).expect("ascii").starts_with("HTTP/1.1 400 Bad Request\r\n"));
    }

    #[test]
    fn body_too_large_is_413_payload_too_large() {
        // H3: an over-cap declared body is the one 413 this wire layer can
        // produce (no oracle status exists — the oracle has no cap).
        let resp = from_parse_error(&RequestParseError::BodyTooLarge, ConnMode::Close);
        assert_eq!(resp.status, 413);
        let text = String::from_utf8(resp.serialize()).expect("ascii");
        assert!(text.starts_with("HTTP/1.1 413 Payload Too Large\r\n"), "{text}");
        assert!(text.contains("Connection: close\r\n"), "{text}");
    }

    #[test]
    fn get_file_200_carries_bytes() {
        let outcome = Outcome::get_file(200, Some(b"hello".to_vec()));
        let resp = from_outcome(&outcome, ConnMode::KeepAlive);
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"hello");
        let text = String::from_utf8(resp.serialize()).expect("ascii");
        assert!(text.contains("Content-Length: 5\r\n"));
    }

    /// The oracle's OPTIONS 200 (probed live against the deployed
    /// `http-share.ts` config; `nephele/dist/Methods/OPTIONS.js`
    /// `response.set` block): `Cache-Control: max-age=604800`, `Date`,
    /// `Allow: OPTIONS, GET, HEAD, POST, PUT, DELETE, COPY, MOVE, MKCOL,
    /// PROPFIND, PROPPATCH`, `DAV: 1, 3`, `Content-Length: 0` — in that
    /// order, empty body.
    #[test]
    fn options_outcome_carries_the_oracle_headers() {
        let resp = from_outcome(&Outcome::options(), ConnMode::KeepAlive);
        assert_eq!(resp.status, 200);
        assert!(resp.body.is_empty());
        let text = String::from_utf8(resp.serialize()).expect("ascii");
        assert!(text.contains("Cache-Control: max-age=604800\r\n"), "{text}");
        assert!(
            text.contains("Allow: OPTIONS, GET, HEAD, POST, PUT, DELETE, COPY, MOVE, MKCOL, PROPFIND, PROPPATCH\r\n"),
            "{text}"
        );
        assert!(text.contains("DAV: 1, 3\r\n"), "{text}");
        assert!(text.contains("Content-Length: 0\r\n"), "{text}");
        // Date is the IMF-fixdate the oracle's `new Date().toUTCString()`
        // produces ("Wdy, DD Mon YYYY HH:MM:SS GMT").
        let date = text.lines().find(|line| line.starts_with("Date: ")).expect("Date header");
        assert_eq!(date.len(), "Date: Sun, 06 Nov 1994 08:49:37 GMT".len(), "{date}");
        assert!(date.ends_with(" GMT"), "{date}");
        // The oracle's `response.set` insertion order is preserved.
        let at = |needle: &str| text.find(needle).expect("header present");
        assert!(at("Cache-Control:") < at("Date:"));
        assert!(at("Date:") < at("Allow:"));
        assert!(at("Allow:") < at("DAV:"));
        assert!(at("DAV:") < at("Content-Length:"));
    }
}