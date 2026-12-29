//! Typed codec errors, fail-closed by construction.
//!
//! Every parse failure is a [`WebdavCodecError`] with a static message; the
//! vb-share policy layer maps the codec's outcomes onto 400 responses (the
//! same classification the TT source uses for `BadRequestError`). Where the
//! oracle throws with an exact sentence (e.g. `PROPFIND methods requires a
//! propfind element.`), that sentence is the message here so wire-level
//! behaviour stays source-derived.
use std::fmt;

/// Why a WebDAV XML body (or the one header the codec owns) is invalid.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebdavCodecError {
    detail: &'static str,
}

impl WebdavCodecError {
    /// Malformed XML (structure): unterminated elements/entities/comments,
    /// unbound prefixes, DTDs, non-UTF-8, NUL, over-deep nesting.
    #[must_use]
    pub const fn malformed(detail: &'static str) -> Self {
        Self { detail }
    }

    /// XML parsed, but the body is not the shape the method requires (bad
    /// root element, invalid proppatch, lockinfo/token/timeout violations).
    /// The messages mirror the oracle's `BadRequestError` texts.
    #[must_use]
    pub const fn invalid_body(detail: &'static str) -> Self {
        Self { detail }
    }

    /// The human-readable (oracle-derived) message.
    #[must_use]
    pub const fn message(&self) -> &'static str {
        self.detail
    }
}

impl fmt::Display for WebdavCodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.detail)
    }
}

impl std::error::Error for WebdavCodecError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_are_static_and_distinct() {
        let a = WebdavCodecError::malformed("unterminated element");
        let b = WebdavCodecError::invalid_body("PROPFIND methods requires a propfind element.");
        assert_eq!(a.message(), "unterminated element");
        assert_ne!(a, b);
        assert_eq!(format!("{b}"), "PROPFIND methods requires a propfind element.");
    }
}
