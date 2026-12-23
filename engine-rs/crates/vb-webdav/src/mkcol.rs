//! MKCOL body policy: the oracle refuses any provided body.
//!
//! `nephele/dist/Methods/MKCOL.js` streams the request body and throws
//! `MediaTypeNotSupportedError` (415) — *"This server doesn't understand the
//! body sent in the request."* — the moment any non-whitespace chunk arrives.
//! A whitespace-only body is tolerated (treated as no body). MKCOL therefore
//! has **no XML payload** in this codec: the only body value modelled is
//! "provided (and not blank)".
use crate::error::WebdavCodecError;

/// Reject a non-blank MKCOL body exactly like the oracle: `Err` carries the
/// 415 message, `Ok(())` means the body is absent or whitespace-only (the
/// vb-share policy layer maps the error to 415).
pub fn check_body(body: Option<&[u8]>) -> Result<(), WebdavCodecError> {
    let body = body.unwrap_or_default();
    if body.iter().all(|b| b.is_ascii_whitespace()) {
        Ok(())
    } else {
        Err(WebdavCodecError::invalid_body(
            "This server doesn't understand the body sent in the request.",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_body_or_blank_ok() {
        assert_eq!(check_body(None), Ok(()));
        assert_eq!(check_body(Some(b"")), Ok(()));
        assert_eq!(check_body(Some(b"  \n\t ")), Ok(()));
    }

    #[test]
    fn any_content_rejected_with_415_message() {
        let err = check_body(Some(b"<x/>")).unwrap_err();
        assert_eq!(
            err.message(),
            "This server doesn't understand the body sent in the request."
        );
        assert_eq!(check_body(Some(b"x")), Err(err.clone()));
        assert_eq!(check_body(Some(b"0")), Err(err));
    }
}
