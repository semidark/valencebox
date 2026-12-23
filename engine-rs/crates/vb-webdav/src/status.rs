//! HTTP status ⇒ reason phrase and the `<status>` line text, copied from the
//! oracle's exact table (`nephele/dist/HTTPStatusMessages.js`).
//!
//! Only the phrases the oracle's table defines are defined here (including
//! codes the WebDAV subset never emits, so the line `HTTP/1.1 401
//! Unauthorized` is byte-identical to the oracle for any propstat the oracle
//! can produce). Unknown codes render with an empty phrase, matching the
//! oracle's `HTTPStatusMessages[code] || ''`.
/// Reason phrase from the oracle's `HTTPStatusMessages` table; `""` when the
/// code is unknown to it.
#[must_use]
pub fn reason_phrase(code: u16) -> &'static str {
    match code {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        203 => "Non-Authoritative Information",
        204 => "No Content",
        205 => "Reset Content",
        206 => "Partial Content",
        207 => "Multi-Status",
        208 => "Already Reported",
        300 => "Multiple Choices",
        301 => "Moved Permanently",
        302 => "Found",
        303 => "See Other",
        304 => "Not Modified",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        402 => "Payment Required",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        406 => "Not Acceptable",
        407 => "Proxy Authentication Required",
        408 => "Request Timeout",
        409 => "Conflict",
        410 => "Gone",
        411 => "Length Required",
        412 => "Precondition Failed",
        413 => "Payload Too Large",
        414 => "URI Too Long",
        415 => "Unsupported Media Type",
        416 => "Range Not Satisfiable",
        417 => "Expectation Failed",
        422 => "Unprocessable Entity",
        423 => "Locked",
        424 => "Failed Dependency",
        425 => "Too Early",
        426 => "Upgrade Required",
        428 => "Precondition Required",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        451 => "Unavailable For Legal Reasons",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        505 => "HTTP Version Not Supported",
        506 => "Variant Also Negotiates",
        507 => "Insufficient Storage",
        508 => "Loop Detected",
        510 => "Not Extended",
        511 => "Network Authentication Required",
        _ => "",
    }
}

/// An HTTP status line as the oracle emits it inside `<status>` /
/// `<dashboard>`-less multistatus bodies: `HTTP/1.1 <code> <phrase>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StatusLine(pub u16);

impl StatusLine {
    /// `HTTP/1.1 404 Not Found` — oracle-identical (same capitalization, same
    /// spacing; e.g. `413 Payload Too Large`, `451 Unavailable For Legal
    /// Reasons`).
    #[must_use]
    pub fn render(&self) -> String {
        format!("HTTP/1.1 {} {}", self.0, reason_phrase(self.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oracle_exact_phrases_for_webdav_codes() {
        // The codes the codec can emit, with the oracle's exact text.
        assert_eq!(StatusLine(200).render(), "HTTP/1.1 200 OK");
        assert_eq!(StatusLine(207).render(), "HTTP/1.1 207 Multi-Status");
        assert_eq!(StatusLine(400).render(), "HTTP/1.1 400 Bad Request");
        assert_eq!(StatusLine(401).render(), "HTTP/1.1 401 Unauthorized");
        assert_eq!(StatusLine(403).render(), "HTTP/1.1 403 Forbidden");
        assert_eq!(StatusLine(404).render(), "HTTP/1.1 404 Not Found");
        assert_eq!(StatusLine(409).render(), "HTTP/1.1 409 Conflict");
        assert_eq!(StatusLine(412).render(), "HTTP/1.1 412 Precondition Failed");
        assert_eq!(StatusLine(423).render(), "HTTP/1.1 423 Locked");
        assert_eq!(StatusLine(424).render(), "HTTP/1.1 424 Failed Dependency");
        assert_eq!(StatusLine(500).render(), "HTTP/1.1 500 Internal Server Error");
    }

    #[test]
    fn unknown_code_empty_phrase_like_oracle() {
        assert_eq!(StatusLine(599).render(), "HTTP/1.1 599 ");
        assert_eq!(reason_phrase(0), "");
    }
}
