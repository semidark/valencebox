//! Typed share-layer errors with the status mapping derived from the source.
//!
//! `nephele/dist/catchErrors.js` maps each WebDAV error class to exactly one
//! status code; this enum mirrors the subset the request policy can produce,
//! plus the full reference table as documentation for the future server layer.
//!
//! # Source table (`nephele/dist/catchErrors.js`, verbatim order)
//!
//! | Error class | Status |
//! | --- | --- |
//! | `ResourceNotModifiedError` | 304 |
//! | `BadRequestError` | 400 |
//! | `UnauthorizedError` | 401 |
//! | `ForbiddenError`, `PropertyIsProtectedError` | 403 |
//! | `ResourceNotFoundError` | 404 |
//! | `MethodNotSupportedError`, **`ResourceExistsError`** | 405 |
//! | `EncodingNotSupportedError`, `NotAcceptableError` | 406 |
//! | `RequestTimeoutError` | 408 |
//! | `ResourceTreeNotCompleteError` | 409 |
//! | `PreconditionFailedError` | 412 |
//! | `RequestURITooLongError` | 414 |
//! | `MediaTypeNotSupportedError` | 415 |
//! | `RangeNotSatisfiableError` | 416 |
//! | `UnprocessableEntityError` | 422 |
//! | `LockedError` | 423 |
//! | `FailedDependencyError` | 424 |
//! | `InternalServerError` | 500 |
//! | `MethodNotImplementedError` | 501 |
//! | `BadGatewayError` | 502 |
//! | `ServiceUnavailableError` | 503 |
//! | `InsufficientStorageError` | 507 |
//! | anything else (unhandled) | 500 |
//!
//! Two source quirks worth remembering (both preserved as notes, not bugs):
//! - `ResourceExistsError` maps to **405**, not 409 (e.g. PUT over a
//!   collection);
//! - unhandled errors (a `URIError` from `decodeURIComponent`,
//!   `E_UNKNOWN_AUTH_MECHANISM` from the auth parser, …) surface as **500**
//!   because they escape nephele's `catchErrors`. This policy crate
//!   deliberately fails those closed as 400/401 instead — see [`ShareError`]
//!   variant docs and `policy.rs`.
use std::fmt;

/// A refusal (or, for [`ShareError::Internal`], a failure) produced by the
/// share request policy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShareError {
    /// `BadRequestError` → 400. Produced for raw `..`/`.` path segments
    /// (source message: `"Bad request."`), invalid `Depth` headers, malformed
    /// percent-encoding (source: unhandled `URIError` → 500; here fail-closed
    /// 400), malformed HTTP request lines/headers (node/express → 400), and
    /// non-origin-form request targets.
    BadRequest(String),
    /// `UnauthorizedError` → 401. Carries the authenticator's exact message
    /// (see [`crate::auth::AuthError::message`]). A 401 is always paired with
    /// [`ShareError::www_authenticate`].
    Unauthorized(String),
    /// `ForbiddenError` / `PropertyIsProtectedError` → 403.
    Forbidden(String),
    /// `ResourceNotFoundError` → 404.
    NotFound(String),
    /// `MethodNotSupportedError` → 405 (`POST`/`PATCH` per
    /// `Adapter.getMethod`). The source also routes `ResourceExistsError`
    /// here (405, not 409).
    MethodNotSupported(String),
    /// `MethodNotImplementedError` → 501 (`Adapter.getMethod` default).
    NotImplemented(String),
    /// Escape hatch for failures the policy layer does not produce itself
    /// (future resource layer: `InternalServerError` → 500 and friends).
    /// The TS stack surfaces unhandled errors (e.g. `URIError` from
    /// `decodeURIComponent`) as 500; this crate maps those cases to
    /// fail-closed 400/401 instead, so `Internal` stays for real server
    /// failures only.
    Internal(String),
}

impl ShareError {
    /// The HTTP status this error maps to, per the `catchErrors.js` table
    /// above.
    #[must_use]
    pub fn status(&self) -> u16 {
        match self {
            ShareError::BadRequest(_) => 400,
            ShareError::Unauthorized(_) => 401,
            ShareError::Forbidden(_) => 403,
            ShareError::NotFound(_) => 404,
            ShareError::MethodNotSupported(_) => 405,
            ShareError::NotImplemented(_) => 501,
            ShareError::Internal(_) => 500,
        }
    }

    /// The nephele error class this variant corresponds to (for logs and for
    /// the future server's response construction).
    #[must_use]
    pub fn source_variant(&self) -> &'static str {
        match self {
            ShareError::BadRequest(_) => "BadRequestError",
            ShareError::Unauthorized(_) => "UnauthorizedError",
            ShareError::Forbidden(_) => "ForbiddenError",
            ShareError::NotFound(_) => "ResourceNotFoundError",
            ShareError::MethodNotSupported(_) => "MethodNotSupportedError",
            ShareError::NotImplemented(_) => "MethodNotImplementedError",
            ShareError::Internal(_) => "InternalServerError",
        }
    }

    /// The human-readable message (what the source would put in the response
    /// body / log line).
    #[must_use]
    pub fn message(&self) -> &str {
        match self {
            ShareError::BadRequest(m)
            | ShareError::Unauthorized(m)
            | ShareError::Forbidden(m)
            | ShareError::NotFound(m)
            | ShareError::MethodNotSupported(m)
            | ShareError::NotImplemented(m)
            | ShareError::Internal(m) => m,
        }
    }

    /// The `WWW-Authenticate` value that must accompany a 401, per
    /// `@nephele/authenticator-custom` (`Basic realm="…", charset="UTF-8"`;
    /// digest is not configured on this server so only Basic is offered).
    #[must_use]
    pub fn www_authenticate(&self) -> Option<&'static str> {
        match self {
            ShareError::Unauthorized(_) => Some(crate::auth::WWW_AUTHENTICATE_HEADER),
            _ => None,
        }
    }
}

impl fmt::Display for ShareError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", self.message(), self.source_variant())
    }
}

impl std::error::Error for ShareError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_mapping_matches_catcherrors_table() {
        assert_eq!(ShareError::BadRequest(String::new()).status(), 400);
        assert_eq!(ShareError::Unauthorized(String::new()).status(), 401);
        assert_eq!(ShareError::Forbidden(String::new()).status(), 403);
        assert_eq!(ShareError::NotFound(String::new()).status(), 404);
        assert_eq!(ShareError::MethodNotSupported(String::new()).status(), 405);
        assert_eq!(ShareError::NotImplemented(String::new()).status(), 501);
        assert_eq!(ShareError::Internal(String::new()).status(), 500);
    }

    #[test]
    fn only_unauthorized_carries_www_authenticate() {
        assert!(ShareError::Unauthorized("x".into()).www_authenticate().is_some());
        assert!(ShareError::BadRequest("x".into()).www_authenticate().is_none());
        assert!(ShareError::Internal("x".into()).www_authenticate().is_none());
    }
}
