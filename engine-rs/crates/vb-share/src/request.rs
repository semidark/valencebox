//! Incremental HTTP/1.1 request codec — transport-agnostic by construction.
//!
//! The parser consumes arbitrary byte chunks (a TCP socket today, a
//! mux-injected stream tomorrow — it never sees either) and yields owned
//! [`ParsedRequest`]s. It is deliberately a *codec + framing* layer only:
//! no server semantics, no response construction.
//!
//! Source-derived framing decisions:
//!
//! - Line endings: CRLF, strict. The frozen guest's davfs2/neon client
//!   always emits CRLF; the codec fails closed on anything else.
//! - Request line: `METHOD SP target SP HTTP/1.x`, exactly three space-
//!   separated tokens, method and header names RFC 7230 `tchar`.
//! - Header size cap: 16 KiB, Node's default `maxHeaderSize` — the source
//!   stack (node http server) refuses larger heads with 400.
//! - Obs-fold (continuation lines starting with SP/HTAB) is rejected, as
//!   node does.
//! - `Content-Length`: required for bodies; duplicate headers with the same
//!   value are tolerated, conflicting values are refused (node behaviour).
//!   The declared body is capped at [`MAX_BODY_BYTES`]: a larger declared
//!   body is refused with a 413 (the source stack has no cap — this is
//!   availability hardening for the worker context, which owns QEMU and every
//!   other VM service; see HARDENING/H3 in review findings-w5 F2).
//! - `Transfer-Encoding` (chunked and anything else) is a typed rejection:
//!   the source stack (node + express + nephele) would decode chunked
//!   transparently, but the frozen guest never sends it (davfs2 is configured
//!   `use_expect100 0` and PUTs with `Content-Length` — see
//!   `guest/Dockerfile`), and chunked framing is unimplemented here.
//!   This is a documented deviation, fail-closed at 400, until the M4
//!   service layer implements chunked bodies.
//! - `Expect: 100-continue` is carried as an ordinary header (the frozen
//!   guest has `use_expect100 0`); interim-response handling belongs to the
//!   future server layer.
//!
//! Pipelining: after a request is yielded, remaining buffered bytes are the
//! next request — [`RequestParser::try_parse`] simply parses again. A parsed
//! head is carried across `feed` calls until its body completes (no
//! per-chunk head re-parse), and the read buffer releases body-sized
//! capacity back to a head-sized warm buffer after every request.
use std::fmt;

use crate::method::WebDavMethod;

/// Node's default `maxHeaderSize` (16 KiB): request line + header fields +
/// the terminating blank line must fit in this many bytes.
pub const MAX_HEADER_BLOCK_BYTES: usize = 16 * 1024;

/// Hard cap on any single request body (`Content-Length`), 64 MiB. The
/// oracle (node http + express + nephlele) has no body cap and buffers
/// whole declared bodies; the worker that owns QEMU and every other VM
/// service must not let one guest request pin tens of gigabytes of RAM
/// (H3 / review findings-w5 F2). A declared body above the cap is refused
/// with 413 before any body byte is buffered; the cap is re-exported by the
/// wire layer (`vb-share-http`) so the transport and its tests share one
/// number.
pub const MAX_BODY_BYTES: usize = 64 * 1024 * 1024;

/// The HTTP versions the codec accepts (node's HTTP/1 parser).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HttpVersion {
    V1_0,
    V1_1,
}

/// Parsed request headers, preserving order and duplicates (the source's
/// express `req.get(name)` reads the *first* value, case-insensitively).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Headers {
    pairs: Vec<(String, String)>, // (lowercased name, trimmed value)
}

impl Headers {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// First value for `name`, case-insensitive — express `req.get(name)`.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&str> {
        let lower = name.to_ascii_lowercase();
        self.pairs
            .iter()
            .find(|(n, _)| *n == lower)
            .map(|(_, v)| v.as_str())
    }

    /// All values for `name`, case-insensitive, in order.
    #[must_use]
    pub fn get_all(&self, name: &str) -> Vec<&str> {
        let lower = name.to_ascii_lowercase();
        self.pairs
            .iter()
            .filter(|(n, _)| *n == lower)
            .map(|(_, v)| v.as_str())
            .collect()
    }

    #[must_use]
    pub fn contains(&self, name: &str) -> bool {
        self.get(name).is_some()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.pairs.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.pairs.is_empty()
    }

    /// Iterates `(name, value)` pairs in arrival order; names are
    /// lowercased.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.pairs.iter().map(|(n, v)| (n.as_str(), v.as_str()))
    }
}

/// A fully framed HTTP/1.1 request: request line + headers + body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedRequest {
    /// Raw method token, parsed case-sensitively (see [`WebDavMethod::parse`]).
    pub method: WebDavMethod,
    /// The raw request target exactly as sent (origin-form path + optional
    /// query). Policy layers decode/normalize it.
    pub target: String,
    pub http_version: HttpVersion,
    pub headers: Headers,
    /// Body bytes (empty unless `Content-Length` > 0).
    pub body: Vec<u8>,
}

/// Codec failures. All of them (except [`RequestParseError::Incomplete`],
/// which is a streaming-layer signal, and
/// [`RequestParseError::TransferEncodingUnsupported`], a documented
/// deviation) correspond to what the source stack answers with 400 Bad
/// Request (node's llhttp error handling).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RequestParseError {
    /// Not enough bytes buffered yet (one-shot convenience only; the
    /// streaming layer just waits for more data).
    Incomplete,
    /// Request line did not have exactly `METHOD SP target SP HTTP/1.x`.
    RequestLineMalformed,
    /// Version token was not `HTTP/1.0` or `HTTP/1.1`.
    InvalidHttpVersion,
    /// A header line was not `name: value` with a tchar name, or a value
    /// contained control characters.
    InvalidHeaderLine,
    /// Obs-fold continuation line (node rejects these).
    ObsFold,
    /// Head exceeded [`MAX_HEADER_BLOCK_BYTES`] (node `maxHeaderSize`).
    HeadersTooLarge,
    /// Head bytes were not valid UTF-8.
    InvalidHeadEncoding,
    /// `Content-Length` was not a plain non-negative decimal integer.
    InvalidContentLength,
    /// Multiple `Content-Length` headers with different values.
    ConflictingContentLength,
    /// `Transfer-Encoding` present (chunked et al.). Documented deviation:
    /// the source stack decodes chunked transparently; this codec refuses
    /// it fail-closed until the M4 service implements chunked framing.
    /// The frozen guest never sends it.
    TransferEncodingUnsupported,
    /// `Content-Length` above [`MAX_BODY_BYTES`]. Availability hardening
    /// (the source stack buffers whole declared bodies with no cap): the
    /// codec refuses before buffering a single body byte, and the wire
    /// layer answers 413.
    BodyTooLarge,
}

impl RequestParseError {
    /// The status the source stack would answer with for this failure
    /// (node/express → 400 for every head-level error). The one exception
    /// is [`Self::BodyTooLarge`] → 413: no oracle status exists (the oracle
    /// has no cap), and 413 is the RFC 9110 shape for it.
    #[must_use]
    pub fn status(&self) -> u16 {
        match self {
            Self::BodyTooLarge => 413,
            _ => 400,
        }
    }
}

impl fmt::Display for RequestParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Incomplete => f.write_str("incomplete request"),
            Self::RequestLineMalformed => f.write_str("malformed request line"),
            Self::InvalidHttpVersion => f.write_str("invalid HTTP version"),
            Self::InvalidHeaderLine => f.write_str("invalid header line"),
            Self::ObsFold => f.write_str("obs-fold in headers"),
            Self::HeadersTooLarge => write!(f, "header block exceeds {MAX_HEADER_BLOCK_BYTES} bytes"),
            Self::InvalidHeadEncoding => f.write_str("header block is not valid UTF-8"),
            Self::InvalidContentLength => f.write_str("invalid Content-Length"),
            Self::ConflictingContentLength => f.write_str("conflicting Content-Length values"),
            Self::TransferEncodingUnsupported => f.write_str("Transfer-Encoding is not supported by this codec"),
            Self::BodyTooLarge => write!(f, "Content-Length exceeds the {MAX_BODY_BYTES}-byte body cap"),
        }
    }
}

impl std::error::Error for RequestParseError {}

/// Incremental request parser over an owned byte buffer.
///
/// Head state is carried across [`Self::feed`] calls (M-28): once a head is
/// parsed it is kept in [`Self::head`] until its body completes, so chunked
/// bodies never re-parse the head; and after a request is yielded the read
/// buffer's retained capacity is released back to a head-sized warm buffer
/// (M-28), so an idle keep-alive connection does not hold a body-sized
/// allocation for its whole lifetime.
#[derive(Clone, Debug, Default)]
pub struct RequestParser {
    buf: Vec<u8>,
    /// Byte index into `buf` where the next `\r\n\r\n` search resumes;
    /// positions below it were already checked and held no match. Reset to 0
    /// whenever a request is consumed.
    scan_from: usize,
    /// Parsed head awaiting its body bytes (see [`Self::try_parse`]).
    head: Option<PendingHead>,
}

/// A fully parsed head whose body has not arrived (or not fully) yet.
#[derive(Clone, Debug)]
struct PendingHead {
    /// Byte index just past the head's terminating blank line.
    head_end: usize,
    /// Validated `Content-Length` (0 when absent).
    body_len: usize,
    method: WebDavMethod,
    target: String,
    http_version: HttpVersion,
    headers: Headers,
}

/// Idle-retention cap for the read buffer between requests on a keep-alive
/// connection (M-28): after a request is yielded, capacity above this is
/// released (any pipelined remainder is copied into the fresh buffer). The
/// warm size equals the head cap — enough to buffer the next request line +
/// headers without a realloc, far below a body-sized retention.
const KEEPALIVE_RETENTION_BYTES: usize = MAX_HEADER_BLOCK_BYTES;

impl RequestParser {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Append received bytes (any chunk boundaries — mux streams, TCP
    /// segments, or one big blob).
    pub fn feed(&mut self, chunk: &[u8]) {
        self.buf.extend_from_slice(chunk);
    }

    /// Bytes buffered but not yet yielded as a request.
    #[must_use]
    pub fn buffered(&self) -> usize {
        self.buf.len()
    }

    /// Try to yield the next complete request.
    ///
    /// - `Ok(Some(request))`: a full request (head + `Content-Length` body)
    ///   was consumed; any remaining bytes stay buffered for the next
    ///   request (pipelining).
    /// - `Ok(None)`: more bytes are needed (head terminator or body not yet
    ///   complete).
    /// - `Err(e)`: the buffered head is malformed (or too large). The caller
    ///   must treat the connection/stream as broken afterwards (the source
    ///   stack answers 400 and does not keep parsing).
    pub fn try_parse(&mut self) -> Result<Option<ParsedRequest>, RequestParseError> {
        // Reuse the head parsed on an earlier call; only parse a fresh one
        // when no head is pending (M-28: no per-chunk re-parse).
        let pending = match self.head.take() {
            Some(pending) => pending,
            None => {
                // Locate the blank line terminating the head, resuming where
                // the previous search left off (minus the 3-byte window
                // overlap a chunk boundary could complete).
                let Some(blank) = find_double_crlf_from(&self.buf, self.scan_from) else {
                    // Positions < buf.len()-3 were checked and found no match.
                    self.scan_from = self.buf.len().saturating_sub(3);
                    // Cap-check while waiting: node refuses heads over maxHeaderSize.
                    if self.buf.len() > MAX_HEADER_BLOCK_BYTES {
                        return Err(RequestParseError::HeadersTooLarge);
                    }
                    return Ok(None);
                };
                let head_end = blank + 4; // through the blank line's CRLF
                if head_end > MAX_HEADER_BLOCK_BYTES {
                    return Err(RequestParseError::HeadersTooLarge);
                }

                let head = &self.buf[..head_end];
                let (method, target, http_version, headers) = parse_head(head)?;

                // Transfer-Encoding: any value → typed rejection (see module docs).
                if headers.contains("transfer-encoding") {
                    return Err(RequestParseError::TransferEncodingUnsupported);
                }

                // Content-Length: duplicates must agree; values must be plain decimals.
                let lengths: Vec<&str> = headers.get_all("content-length");
                let mut body_len: Option<usize> = None;
                for value in &lengths {
                    let parsed = parse_content_length(value)?;
                    match body_len {
                        None => body_len = Some(parsed),
                        Some(existing) if existing != parsed => {
                            return Err(RequestParseError::ConflictingContentLength);
                        }
                        Some(_) => {} // identical duplicate: tolerated (node behaviour)
                    }
                }
                let body_len = body_len.unwrap_or(0);

                // Body cap: a declared body above MAX_BODY_BYTES is refused before
                // a single body byte is buffered (H3; the parser only ever holds
                // at most the cap + one head in memory).
                if body_len > MAX_BODY_BYTES {
                    return Err(RequestParseError::BodyTooLarge);
                }

                PendingHead { head_end, body_len, method, target, http_version, headers }
            }
        };

        // Wait for the full body.
        let total = pending.head_end + pending.body_len;
        if self.buf.len() < total {
            self.head = Some(pending);
            return Ok(None);
        }
        let body = self.buf[pending.head_end..total].to_vec();
        self.buf.drain(..total);
        self.head = None;
        self.scan_from = 0;
        self.release_retained_capacity();
        Ok(Some(ParsedRequest {
            method: pending.method,
            target: pending.target,
            http_version: pending.http_version,
            headers: pending.headers,
            body,
        }))
    }

    /// M-28: drop body-sized buffer capacity once a request has been
    /// yielded, keeping at most a head-sized warm buffer (plus any
    /// pipelined remainder) for the rest of the connection's life.
    fn release_retained_capacity(&mut self) {
        if self.buf.capacity() > KEEPALIVE_RETENTION_BYTES {
            let mut next = Vec::with_capacity(self.buf.len().max(KEEPALIVE_RETENTION_BYTES));
            next.extend_from_slice(&self.buf);
            self.buf = next;
        }
    }
}

/// One-shot convenience: parse the first complete request in `input`.
/// Trailing bytes (pipelined follow-ups) are ignored. `None`-equivalent
/// input yields [`RequestParseError::Incomplete`].
pub fn parse_request(input: &[u8]) -> Result<ParsedRequest, RequestParseError> {
    let mut parser = RequestParser::new();
    parser.feed(input);
    parser.try_parse()?.ok_or(RequestParseError::Incomplete)
}

fn find_double_crlf_from(buf: &[u8], from: usize) -> Option<usize> {
    let from = from.min(buf.len());
    buf[from..].windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + from)
}

// Test hook (M-28): counts `parse_head` invocations on the current thread
// so tests can assert the head is parsed once per request, not once per
// fed chunk. Thread-local: parallel test threads never observe each other.
#[cfg(test)]
thread_local! {
    static HEAD_PARSE_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn head_parse_count() -> usize {
    HEAD_PARSE_COUNT.with(std::cell::Cell::get)
}

#[cfg(test)]
fn reset_head_parse_count() {
    HEAD_PARSE_COUNT.with(|c| c.set(0));
}

fn parse_head(head: &[u8]) -> Result<(WebDavMethod, String, HttpVersion, Headers), RequestParseError> {
    #[cfg(test)]
    HEAD_PARSE_COUNT.with(|c| c.set(c.get() + 1));
    let head_str = std::str::from_utf8(head).map_err(|_| RequestParseError::InvalidHeadEncoding)?;
    // head includes the terminating blank line; the last split element is "".
    let mut lines = head_str.split('\n');

    // ---- request line ----
    let request_line = lines.next().expect("split always yields at least one element");
    let request_line = request_line.strip_suffix('\r').unwrap_or(request_line);
    let parts: Vec<&str> = request_line.split(' ').collect();
    if parts.len() != 3 {
        return Err(RequestParseError::RequestLineMalformed);
    }
    let (method_token, target, version_token) = (parts[0], parts[1], parts[2]);
    if method_token.is_empty() || !method_token.bytes().all(is_tchar) {
        return Err(RequestParseError::RequestLineMalformed);
    }
    if target.is_empty() || target.bytes().any(is_control_char) {
        return Err(RequestParseError::RequestLineMalformed);
    }
    let http_version = match version_token {
        "HTTP/1.0" => HttpVersion::V1_0,
        "HTTP/1.1" => HttpVersion::V1_1,
        _ => return Err(RequestParseError::InvalidHttpVersion),
    };

    // ---- header fields ----
    let mut headers = Headers::new();
    for line in lines {
        // Strip the CR first: the element after the blank line's \r\n is a
        // lone "\r", which becomes empty once stripped — that is the head
        // terminator, not a header line.
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.is_empty() {
            break;
        }
        if line.starts_with(' ') || line.starts_with('\t') {
            return Err(RequestParseError::ObsFold);
        }
        let Some(colon) = line.find(':') else {
            return Err(RequestParseError::InvalidHeaderLine);
        };
        let (name, value) = (&line[..colon], &line[colon + 1..]);
        if name.is_empty() || !name.bytes().all(is_tchar) {
            return Err(RequestParseError::InvalidHeaderLine);
        }
        let value = value.trim_matches(|c: char| c == ' ' || c == '\t');
        if value.bytes().any(|b| is_control_char(b) && b != b'\t') {
            return Err(RequestParseError::InvalidHeaderLine);
        }
        headers.pairs.push((name.to_ascii_lowercase(), value.to_string()));
    }
    Ok((WebDavMethod::parse(method_token), target.to_string(), http_version, headers))
}

fn parse_content_length(value: &str) -> Result<usize, RequestParseError> {
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return Err(RequestParseError::InvalidContentLength);
    }
    value.parse::<usize>().map_err(|_| RequestParseError::InvalidContentLength)
}

fn is_tchar(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'!' | b'#' | b'$' | b'%' | b'&' | b'\'' | b'*' | b'+' | b'-' | b'.' | b'^' | b'_' | b'`' | b'|' | b'~'
        )
}

fn is_control_char(b: u8) -> bool {
    b <= 0x1F || b == 0x7F
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed_parse(input: &[u8]) -> Result<ParsedRequest, RequestParseError> {
        let mut parser = RequestParser::new();
        parser.feed(input);
        parser.try_parse()?.ok_or(RequestParseError::Incomplete)
    }

    fn basic_get() -> Vec<u8> {
        b"GET /a/b.txt HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n".to_vec()
    }

    #[test]
    fn parses_simple_get() {
        let req = feed_parse(&basic_get()).expect("parses");
        assert_eq!(req.method, WebDavMethod::Get);
        assert_eq!(req.target, "/a/b.txt");
        assert_eq!(req.http_version, HttpVersion::V1_1);
        assert_eq!(req.headers.get("Host"), Some("127.0.0.1"));
        assert!(req.body.is_empty());
    }

    #[test]
    fn parses_propfind_with_depth_and_body_none() {
        let input = b"PROPFIND / HTTP/1.1\r\nDepth: 1\r\nContent-Type: text/xml\r\n\r\n";
        let req = feed_parse(input).expect("parses");
        assert_eq!(req.method, WebDavMethod::Propfind);
        assert_eq!(req.target, "/");
        assert_eq!(req.headers.get("depth"), Some("1")); // case-insensitive
    }

    #[test]
    fn parses_put_with_content_length_body() {
        let input = b"PUT /newfile.txt HTTP/1.1\r\nContent-Length: 14\r\n\r\nsynced content";
        let req = feed_parse(input).expect("parses");
        assert_eq!(req.method, WebDavMethod::Put);
        assert_eq!(req.body, b"synced content");
    }

    #[test]
    fn header_lookup_is_case_insensitive_and_first_wins() {
        let input = b"GET / HTTP/1.1\r\nAuthorization: first\r\nauthorization: second\r\n\r\n";
        let req = feed_parse(input).expect("parses");
        // express req.get() returns the FIRST value.
        assert_eq!(req.headers.get("AUTHORIZATION"), Some("first"));
        assert_eq!(req.headers.get_all("Authorization"), vec!["first", "second"]);
    }

    #[test]
    fn header_values_are_trimmed() {
        let input = b"GET / HTTP/1.1\r\nDepth:   1   \r\nX-Empty:\r\n\r\n";
        let req = feed_parse(input).expect("parses");
        assert_eq!(req.headers.get("Depth"), Some("1"));
        assert_eq!(req.headers.get("X-Empty"), Some(""));
    }

    #[test]
    fn incremental_feeding_matches_one_shot() {
        // Transport-independence: the same bytes delivered in 1-byte chunks
        // (mux stream) must produce the identical request as one blob (TCP).
        let input = b"PUT /f.txt HTTP/1.1\r\nContent-Length: 5\r\n\r\nhello";
        let expected = feed_parse(input).expect("one-shot");

        let mut parser = RequestParser::new();
        let mut got = None;
        for byte in input {
            parser.feed(&[*byte]);
            if let Some(r) = parser.try_parse().expect("no error") {
                got = Some(r);
                break;
            }
        }
        assert_eq!(got, Some(expected));
    }

    #[test]
    fn body_waits_for_full_content_length() {
        let mut parser = RequestParser::new();
        parser.feed(b"PUT /f HTTP/1.1\r\nContent-Length: 9\r\n\r\nabc");
        assert_eq!(parser.try_parse().expect("ok"), None, "body incomplete");
        parser.feed(b"defgh");
        assert_eq!(parser.try_parse().expect("ok"), None, "8 of 9 bytes");
        parser.feed(b"i");
        let req = parser.try_parse().expect("ok").expect("complete");
        assert_eq!(req.body, b"abcdefghi");
    }

    #[test]
    fn pipelined_requests_parse_in_order() {
        let mut parser = RequestParser::new();
        parser.feed(
            b"GET /one HTTP/1.1\r\n\r\nGET /two HTTP/1.1\r\n\r\n",
        );
        let first = parser.try_parse().expect("ok").expect("first");
        assert_eq!(first.target, "/one");
        let second = parser.try_parse().expect("ok").expect("second");
        assert_eq!(second.target, "/two");
        assert_eq!(parser.try_parse().expect("ok"), None);
    }

    #[test]
    fn head_too_large_is_refused() {
        // node maxHeaderSize default: 16 KiB.
        let mut input = b"GET / HTTP/1.1\r\nX-Fill: ".to_vec();
        while input.len() <= MAX_HEADER_BLOCK_BYTES {
            input.push(b'a');
        }
        input.extend_from_slice(b"\r\n\r\n");
        assert_eq!(feed_parse(&input), Err(RequestParseError::HeadersTooLarge));

        // Just under the cap is fine.
        let mut ok = b"GET / HTTP/1.1\r\nX-Fill: ".to_vec();
        while ok.len() < MAX_HEADER_BLOCK_BYTES - 4 {
            ok.push(b'a');
        }
        ok.extend_from_slice(b"\r\n\r\n");
        assert!(feed_parse(&ok).is_ok());
    }

    #[test]
    fn incomplete_head_needs_more_data() {
        let mut parser = RequestParser::new();
        parser.feed(b"GET /a HTTP/1.1\r\nHost: x");
        assert_eq!(parser.try_parse().expect("ok"), None);
    }

    #[test]
    fn malformed_request_lines() {
        for bad in [
            &b"GET / HTTP/1.1 extra\r\n\r\n"[..], // 4 tokens
            &b"GET /\r\n\r\n"[..],                  // 2 tokens
            &b"/ HTTP/1.1\r\n\r\n"[..],            // method missing
            &b"GET  / HTTP/1.1\r\n\r\n"[..],       // empty target (double space)
            &b"GE T / HTTP/1.1\r\n\r\n"[..],       // space inside method
            &b"\r\n\r\n"[..],                      // empty request line
        ] {
            assert_eq!(feed_parse(bad), Err(RequestParseError::RequestLineMalformed), "{bad:?}");
        }
    }

    #[test]
    fn invalid_http_version() {
        assert_eq!(feed_parse(b"GET / HTTP/2.0\r\n\r\n"), Err(RequestParseError::InvalidHttpVersion));
        assert_eq!(feed_parse(b"GET / HTTP/1.2\r\n\r\n"), Err(RequestParseError::InvalidHttpVersion));
        assert_eq!(feed_parse(b"GET / http/1.1\r\n\r\n"), Err(RequestParseError::InvalidHttpVersion));
        // 1.0 is accepted (node does too).
        assert_eq!(feed_parse(b"GET / HTTP/1.0\r\n\r\n").expect("ok").http_version, HttpVersion::V1_0);
    }

    #[test]
    fn malformed_header_lines() {
        assert_eq!(feed_parse(b"GET / HTTP/1.1\r\nNoColon\r\n\r\n"), Err(RequestParseError::InvalidHeaderLine));
        assert_eq!(feed_parse(b"GET / HTTP/1.1\r\n: novalue\r\n\r\n"), Err(RequestParseError::InvalidHeaderLine));
        assert_eq!(feed_parse(b"GET / HTTP/1.1\r\nBad Name: v\r\n\r\n"), Err(RequestParseError::InvalidHeaderLine));
        // Control char in value (node rejects).
        assert_eq!(
            feed_parse(b"GET / HTTP/1.1\r\nX-Bad: va\x01lue\r\n\r\n"),
            Err(RequestParseError::InvalidHeaderLine)
        );
    }

    #[test]
    fn obs_fold_is_refused() {
        assert_eq!(
            feed_parse(b"GET / HTTP/1.1\r\nX-A: 1\r\n  continued\r\n\r\n"),
            Err(RequestParseError::ObsFold)
        );
    }

    #[test]
    fn content_length_rules() {
        // Invalid values.
        assert_eq!(
            feed_parse(b"PUT /f HTTP/1.1\r\nContent-Length: abc\r\n\r\n"),
            Err(RequestParseError::InvalidContentLength)
        );
        assert_eq!(
            feed_parse(b"PUT /f HTTP/1.1\r\nContent-Length: -5\r\n\r\n"),
            Err(RequestParseError::InvalidContentLength)
        );
        assert_eq!(
            feed_parse(b"PUT /f HTTP/1.1\r\nContent-Length: 5.0\r\n\r\n"),
            Err(RequestParseError::InvalidContentLength)
        );
        // Conflicting duplicates.
        assert_eq!(
            feed_parse(b"PUT /f HTTP/1.1\r\nContent-Length: 5\r\nContent-Length: 6\r\n\r\nhello"),
            Err(RequestParseError::ConflictingContentLength)
        );
        // Identical duplicates tolerated (node behaviour).
        let req = feed_parse(b"PUT /f HTTP/1.1\r\nContent-Length: 5\r\nContent-Length: 5\r\n\r\nhello")
            .expect("same-value duplicates ok");
        assert_eq!(req.body, b"hello");
    }

    #[test]
    fn body_over_the_cap_is_413_before_any_body_byte() {
        // H3: a declared body over MAX_BODY_BYTES is refused at head parse
        // time — the error is 413 and no body bytes are consumed/buffered.
        let head = format!("PUT /f HTTP/1.1\r\nContent-Length: {}\r\n\r\n", MAX_BODY_BYTES + 1);
        let mut parser = RequestParser::new();
        parser.feed(head.as_bytes());
        let err = parser.try_parse().expect_err("over-cap declared body");
        assert_eq!(err, RequestParseError::BodyTooLarge);
        assert_eq!(err.status(), 413, "the wire layer answers 413");
        // The head was not consumed: the codec gives up entirely (the wire
        // layer closes the connection after any parse error).
        assert_eq!(parser.buffered(), head.len());

        // Exactly the cap is still accepted (the boundary, not a blanket
        // range: davfs2 PUTs of a full 64 MiB file must keep working).
        let body = vec![b'x'; MAX_BODY_BYTES];
        let mut exactly = b"PUT /f HTTP/1.1\r\nContent-Length: ".to_vec();
        exactly.extend_from_slice(MAX_BODY_BYTES.to_string().as_bytes());
        exactly.extend_from_slice(b"\r\n\r\n");
        exactly.extend_from_slice(&body);
        let req = feed_parse(&exactly).expect("exactly at the cap parses");
        assert_eq!(req.body.len(), MAX_BODY_BYTES);
    }

    #[test]
    fn multi_chunk_body_stays_bounded_and_parses() {
        // H3: a body arriving in many chunks must parse without the parser
        // ever holding more than the declared (capped) body; the store then
        // drains it in bounded chunks (vb-share-fs). Feeding 1 MiB in small
        // chunks yields the identical request, and the parser's buffer is
        // empty afterwards (pipelining invariant preserved).
        let mut parser = RequestParser::new();
        parser.feed(b"PUT /f HTTP/1.1\r\nContent-Length: 1048576\r\n\r\n");
        assert_eq!(parser.try_parse().expect("ok"), None, "head parsed, body pending");
        const CHUNK: usize = 4096;
        const TOTAL: usize = 1024 * 1024;
        let body = vec![b'a'; TOTAL];
        let mut req: Option<ParsedRequest> = None;
        for start in (0..TOTAL).step_by(CHUNK) {
            let end = (start + CHUNK).min(TOTAL);
            parser.feed(&body[start..end]);
            match parser.try_parse().expect("ok") {
                Some(parsed) if end == TOTAL => req = Some(parsed),
                Some(_) => panic!("request completed before the declared end"),
                None => {}
            }
        }
        let req = req.expect("the final chunk completes the request");
        assert_eq!(req.body.len(), TOTAL);
        assert!(req.body.iter().all(|b| *b == b'a'));
        assert_eq!(parser.buffered(), 0, "nothing left after the body");
    }

    #[test]
    fn head_is_parsed_once_across_chunked_body() {
        // M-28: `try_parse` must carry head state across chunk reads
        // instead of re-parsing the head from scratch on every call (the
        // pre-fix parser re-parsed it ~8,000x per 64 MiB PUT arriving in
        // 8 KiB chunks). The test hook counts `parse_head` invocations.
        let mut parser = RequestParser::new();
        reset_head_parse_count();
        parser.feed(b"PUT /f HTTP/1.1\r\nContent-Length: 65536\r\n\r\n");
        assert_eq!(parser.try_parse().expect("ok"), None, "head consumed, body pending");
        let chunk = vec![0u8; 1024];
        for i in 1..=64 {
            parser.feed(&chunk);
            let done = parser.try_parse().expect("ok").is_some();
            assert_eq!(done, i == 64, "request must complete exactly at the declared end");
        }
        assert_eq!(head_parse_count(), 1, "head must be parsed once, not once per chunk");
    }

    #[test]
    fn pipelined_requests_parse_each_head_once_in_order() {
        // M-28 companion: with carried head state, pipelined requests still
        // parse in order, each head exactly once.
        let mut parser = RequestParser::new();
        reset_head_parse_count();
        parser.feed(b"GET /one HTTP/1.1\r\nContent-Length: 3\r\n\r\naaaGET /two HTTP/1.1\r\n\r\n");
        let first = parser.try_parse().expect("ok").expect("first");
        assert_eq!(first.target, "/one");
        assert_eq!(first.body, b"aaa");
        let second = parser.try_parse().expect("ok").expect("second");
        assert_eq!(second.target, "/two");
        assert_eq!(parser.try_parse().expect("ok"), None);
        assert_eq!(head_parse_count(), 2, "one head parse per pipelined request");
    }

    #[test]
    fn idle_keep_alive_connection_releases_large_body_buffer() {
        // M-28: after a request is yielded, the parser must not retain the
        // body-sized buffer for the (possibly long-idle) keep-alive
        // connection — 64 connections x 64 MiB was multi-GiB idle retention.
        // Struct inspection (not timing): the retained capacity is capped at
        // the head-size warm buffer once the request is out.
        let body = vec![b'x'; 4 * 1024 * 1024];
        let mut input = format!("PUT /f HTTP/1.1\r\nContent-Length: {}\r\n\r\n", body.len()).into_bytes();
        input.extend_from_slice(&body);
        let mut parser = RequestParser::new();
        parser.feed(&input);
        let req = parser.try_parse().expect("ok").expect("complete");
        assert_eq!(req.body.len(), body.len());
        assert!(
            parser.buf.capacity() <= MAX_HEADER_BLOCK_BYTES,
            "idle parser retained {} bytes of buffer capacity",
            parser.buf.capacity()
        );
        // The connection stays usable: the next request parses normally.
        parser.feed(b"GET /next HTTP/1.1\r\n\r\n");
        let next = parser.try_parse().expect("ok").expect("complete");
        assert_eq!(next.target, "/next");
    }

    #[test]
    fn transfer_encoding_is_typed_rejection() {
        // Documented deviation: the source stack decodes chunked; this codec
        // refuses it fail-closed (frozen guest never sends it).
        assert_eq!(
            feed_parse(b"PUT /f HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n"),
            Err(RequestParseError::TransferEncodingUnsupported)
        );
        // Any value, even garbage.
        assert_eq!(
            feed_parse(b"PUT /f HTTP/1.1\r\nTransfer-Encoding: banana\r\n\r\n"),
            Err(RequestParseError::TransferEncodingUnsupported)
        );
    }

    #[test]
    fn expect_100_continue_is_carried_not_executed() {
        // davfs2 runs with use_expect100 0; the header is carried through for
        // the future server layer, never acted on here.
        let req = feed_parse(b"PUT /f HTTP/1.1\r\nExpect: 100-continue\r\nContent-Length: 2\r\n\r\nhi")
            .expect("ok");
        assert_eq!(req.headers.get("Expect"), Some("100-continue"));
        assert_eq!(req.body, b"hi");
    }

    #[test]
    fn head_must_be_utf8() {
        assert_eq!(
            feed_parse(b"GET / HTTP/1.1\r\nX-Bad: \xFF\xFE\r\n\r\n"),
            Err(RequestParseError::InvalidHeadEncoding)
        );
    }

    #[test]
    fn one_shot_helper_reports_incomplete() {
        assert_eq!(parse_request(b"GET / HT"), Err(RequestParseError::Incomplete));
    }

    #[test]
    fn one_shot_helper_ignores_trailing_pipeline() {
        let req = parse_request(b"GET /first HTTP/1.1\r\n\r\nGET /second HTTP/1.1\r\n\r\n").expect("ok");
        assert_eq!(req.target, "/first");
    }

    #[test]
    fn target_may_contain_query() {
        let req = feed_parse(b"GET /f.txt?x=1 HTTP/1.1\r\n\r\n").expect("ok");
        assert_eq!(req.target, "/f.txt?x=1");
    }

    #[test]
    fn http_1_0_without_body_is_fine() {
        let req = feed_parse(b"OPTIONS * HTTP/1.0\r\n\r\n").expect("ok");
        // '*' target is carried raw; policy refuses non-origin-form later.
        assert_eq!(req.target, "*");
        assert_eq!(req.method, WebDavMethod::Options);
    }
}
