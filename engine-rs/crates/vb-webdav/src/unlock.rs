//! UNLOCK: the `Lock-Token` header codec and the 412 multistatus body.
//!
//! Mirrors `nephele/dist/Methods/UNLOCK.js`: an UNLOCK carries **no XML body**
//! — the lock is identified by the `Lock-Token` header (`<urn:uuid:…>`),
//! trimmed and stripped of its angle brackets (`.slice(1, -1)`). A missing or
//! empty header is a typed error with the oracle's message, and a token that
//! matches no lock produces the `lock-token-matches-request-uri` 412
//! multistatus body (built with [`crate::multistatus`]).
use crate::error::WebdavCodecError;
use crate::lock::LockToken;
use crate::multistatus::{ErrorCode, MultiStatus, Response, ResponseKind};

impl LockToken {
    /// Parse the `Lock-Token` header of an UNLOCK request: trim, require the
    /// `<…>` wrapping, strip it. Any non-empty result is accepted (the oracle
    /// only strips brackets; matching against stored locks is the store's
    /// job).
    pub fn from_unlock_header(value: &str) -> Result<Self, WebdavCodecError> {
        let value = value.trim();
        if value.is_empty() {
            return Err(WebdavCodecError::invalid_body(
                "UNLOCK method must include a lock token in the Lock-Token header.",
            ));
        }
        let stripped = value
            .strip_prefix('<')
            .and_then(|rest| rest.strip_suffix('>'))
            .ok_or_else(|| {
                WebdavCodecError::invalid_body(
                    "UNLOCK method must include a lock token in the Lock-Token header.",
                )
            })?
            .trim();
        if stripped.is_empty() {
            return Err(WebdavCodecError::invalid_body(
                "UNLOCK method must include a lock token in the Lock-Token header.",
            ));
        }
        Ok(LockToken(stripped.to_string()))
    }
}

/// Build the UNLOCK-failure 207 body the oracle sends when no lock matches
/// the token: one `response` with the request URI and status **412
/// Precondition Failed** plus the `lock-token-matches-request-uri` error.
#[must_use]
pub fn unlock_matching_error(href: impl Into<String>) -> MultiStatus {
    MultiStatus {
        responses: vec![Response {
            href: href.into(),
            kind: ResponseKind::Simple {
                status: 412,
                description: None,
                error: Some(ErrorCode::LockTokenMatchesRequestUri),
            },
        }],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_wrapped_tokens() {
        assert_eq!(
            LockToken::from_unlock_header("<urn:uuid:1234>").unwrap().0,
            "urn:uuid:1234"
        );
        assert_eq!(
            LockToken::from_unlock_header("  <urn:uuid:abc>  ").unwrap().0,
            "urn:uuid:abc"
        );
    }

    #[test]
    fn missing_empty_or_unwrapped_tokens_fail_with_oracle_message() {
        let message = "UNLOCK method must include a lock token in the Lock-Token header.";
        for bad in ["", "   ", "urn:uuid:1234", "<urn:uuid:1234", "urn:uuid:1234>", "<>"] {
            let err = LockToken::from_unlock_header(bad).unwrap_err();
            assert_eq!(err.message(), message, "bad {bad:?}");
        }
    }

    #[test]
    fn unlock_error_multistatus_body() {
        let body = unlock_matching_error("/locked.txt").serialize();
        assert_eq!(
            body,
            r#"<?xml version="1.0" encoding="UTF-8"?><multistatus xmlns="DAV:"><response><href>/locked.txt</href><status>HTTP/1.1 412 Precondition Failed</status><error><lock-token-matches-request-uri/></error></response></multistatus>"#
        );
    }

    #[test]
    fn token_round_trips_through_header_form() {
        let token = LockToken::from_unlock_header("<urn:uuid:zzz>").unwrap();
        assert_eq!(token.to_header(), "<urn:uuid:zzz>");
        assert_eq!(LockToken::from_unlock_header(&token.to_header()).unwrap(), token);
    }
}
