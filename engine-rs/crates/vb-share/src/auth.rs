//! Share authentication policy: HTTP Basic with the fixed `valence` user and
//! the share token as password.
//!
//! Source chain:
//! - `http-share.ts` wires `CustomAuthenticator` with
//!   `getUser: username === "valence" ? User : null`,
//!   `authBasic: password === this.token`, `realm: "ValenceBox Workspace"`.
//!   Digest is *not* configured.
//! - `@nephele/authenticator-custom` (`Authenticator.authenticate`) decides
//!   the exact failure modes and messages (encoded below as
//!   [`AuthError`]); `nephele`'s `createServer` turns `UnauthorizedError`
//!   into a 401 and attaches the `WWW-Authenticate` header the authenticator
//!   built.
//! - `http-auth-utils-hperrin` parses the header: mechanism matching is
//!   case-sensitive prefix matching (`strict = true`), Basic credentials are
//!   decoded with Node's *lenient* base64 (`Buffer.from(hash, 'base64')`
//!   skips invalid characters and stops at the first `=`), then
//!   `.toString().split(':')` with username = first part and password = the
//!   remainder re-joined (so colons inside the password survive).
//!
//! OPTIONS requests are exempt from authentication — but that exemption
//! lives in `nephele`'s `createServer` authenticate middleware, so it is
//! applied in [`crate::policy`], not here.
use crate::config::{ShareConfig, SHARE_USERNAME};

/// The exact `WWW-Authenticate` header value the source stack sends with a
/// 401: `@nephele/authenticator-custom` builds
/// `Basic ${BASIC.buildWWWAuthenticateRest({ realm })}, charset="UTF-8"`,
/// and `buildWWWAuthenticateRest` emits `realm="<realm>"` (realm is the only
/// authorized key and is required). Digest challenges are absent because
/// digest is not configured. The realm is a fixed constant containing no
/// quotes or commas, so no escaping is needed.
pub const WWW_AUTHENTICATE_HEADER: &str = "Basic realm=\"ValenceBox Workspace\", charset=\"UTF-8\"";

/// A parsed `Authorization` header value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Authorization {
    /// `Basic <base64(username:password)>` with the lenient decode above.
    Basic { username: String, password: String },
    /// Recognized mechanism, but this server does not configure digest
    /// (`authDigest == null` → 401 "Digest authentication is not supported
    /// on this server.").
    Digest,
    /// Recognized by the source's mechanism list but unhandled by the
    /// authenticator (neither Basic nor Digest branch matches → falls
    /// through to "You must authenticate to access this server.").
    Bearer,
    /// Any other scheme. The source throws `E_UNKNOWN_AUTH_MECHANISM`, which
    /// is *not* an `UnauthorizedError`, so the TS stack surfaces it as an
    /// unhandled 500; this policy fails closed with 401 instead (see
    /// [`AuthError::MalformedHeader`]).
    Unknown(String),
}

/// Header-level parse failures (as opposed to credential failures).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthHeaderError {
    /// `Basic ` with an empty rest: the source's `BASIC.parseAuthorizationRest`
    /// throws `E_EMPTY_AUTH` (unhandled → 500 in the TS stack).
    EmptyBasicCredentials,
}

impl std::fmt::Display for AuthHeaderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AuthHeaderError::EmptyBasicCredentials => f.write_str("empty Basic credentials"),
        }
    }
}

impl std::error::Error for AuthHeaderError {}

/// Parse an `Authorization` header value the way the source stack does.
///
/// Mechanism matching is case-sensitive (`"basic …"` is `Unknown`, matching
/// `parseAuthorizationHeader`'s `strict = true` prefix check against
/// `Basic`/`Digest`/`Bearer`).
pub fn parse_authorization(value: &str) -> Result<Authorization, AuthHeaderError> {
    if let Some(rest) = value.strip_prefix("Basic ") {
        if rest.is_empty() {
            return Err(AuthHeaderError::EmptyBasicCredentials);
        }
        let (username, password) = decode_basic_hash(rest);
        return Ok(Authorization::Basic { username, password });
    }
    if let Some(_rest) = value.strip_prefix("Digest ") {
        // Digest payload is irrelevant: this server never configures digest.
        return Ok(Authorization::Digest);
    }
    if value.starts_with("Bearer ") {
        return Ok(Authorization::Bearer);
    }
    Ok(Authorization::Unknown(value.to_string()))
}

/// Decode a Basic hash with Node's lenient `Buffer.from(hash, 'base64')`
/// semantics, then `.toString().split(':')`:
/// - characters outside the base64 alphabet (and whitespace) are skipped;
/// - decoding stops at the first `=` padding character;
/// - the byte result is decoded as UTF-8 with replacement (lossy), matching
///   Node's `Buffer.toString()`;
/// - username is the part before the first `:`, password is everything after
///   it (re-joined, so further colons are preserved).
fn decode_basic_hash(hash: &str) -> (String, String) {
    let bytes = decode_base64_lenient(hash);
    let text = String::from_utf8_lossy(&bytes).into_owned();
    match text.split_once(':') {
        Some((username, password)) => (username.to_string(), password.to_string()),
        None => (text, String::new()),
    }
}

/// Lenient base64 decode mirroring Node's `Buffer.from(s, 'base64')`:
/// skip non-alphabet bytes, stop at `=`, emit whole 6-bit groups.
fn decode_base64_lenient(input: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let mut accumulator: u32 = 0;
    let mut bits: u32 = 0;
    for &b in input.as_bytes() {
        let value = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break, // Node stops at the first padding character.
            _ => continue, // invalid/whitespace bytes are skipped.
        };
        accumulator = (accumulator << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((accumulator >> bits) as u8);
        }
    }
    out
}

/// An authenticated share user (mirrors `@nephele/authenticator-custom`'s
/// `User({ username })`; the product only ever creates the `valence` user).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShareUser {
    pub username: String,
}

/// Why authentication failed. Every variant is a 401 in this policy; the
/// message strings are the authenticator's exact messages so logs and tests
/// stay comparable with the TS stack.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthError {
    /// No `Authorization` header, or a recognized-but-unhandled mechanism
    /// (Bearer). Message: `"You must authenticate to access this server."`
    Missing,
    /// Digest was offered but not configured. Message:
    /// `"Digest authentication is not supported on this server."`
    DigestNotSupported,
    /// Basic credentials decoded to an empty username *and* password.
    /// Message: `"You must provide a username and password to access this server."`
    EmptyCredentials,
    /// Unknown username or wrong password (the source deliberately uses one
    /// message for both). Message: `"The provided credentials are not correct."`
    BadCredentials,
    /// Header-level malformation the source surfaces as an unhandled 500
    /// (`E_EMPTY_AUTH`, `E_UNKNOWN_AUTH_MECHANISM`); this policy fails closed
    /// with 401.
    MalformedHeader,
}

impl AuthError {
    /// The authenticator's exact message for this failure.
    #[must_use]
    pub fn message(&self) -> &'static str {
        match self {
            AuthError::Missing => "You must authenticate to access this server.",
            AuthError::DigestNotSupported => {
                "Digest authentication is not supported on this server."
            }
            AuthError::EmptyCredentials => {
                "You must provide a username and password to access this server."
            }
            AuthError::BadCredentials => "The provided credentials are not correct.",
            AuthError::MalformedHeader => "The provided credentials are not correct.",
        }
    }

    /// Always 401: the policy fails every auth failure closed.
    #[must_use]
    pub fn status(&self) -> u16 {
        401
    }
}

impl std::fmt::Display for AuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for AuthError {}

/// Authenticate a request against the share configuration.
///
/// Faithful to `CustomAuthenticator`'s decision order:
/// 1. no header → [`AuthError::Missing`];
/// 2. `Basic ` with empty rest → [`AuthError::MalformedHeader`] (source:
///    unhandled 500; here fail-closed 401);
/// 3. `Digest` → [`AuthError::DigestNotSupported`] (digest unconfigured);
/// 4. `Bearer` → [`AuthError::Missing`] (recognized but unhandled — the
///    source falls through to the generic "must authenticate" error);
/// 5. unknown scheme → [`AuthError::MalformedHeader`] (source: unhandled
///    `E_UNKNOWN_AUTH_MECHANISM` 500; here fail-closed 401);
/// 6. empty username *and* password → [`AuthError::EmptyCredentials`];
/// 7. username ≠ `valence` → [`AuthError::BadCredentials`];
/// 8. password ≠ share token → [`AuthError::BadCredentials`];
/// 9. otherwise authenticated.
///
/// Note: the source compares the password with `===` (plain equality, not
/// constant-time). This policy keeps plain equality to stay behaviour-identical;
/// a constant-time comparison is a hardening follow-up, not a behaviour
/// preservation (see `README.md`).
pub fn authenticate(
    authorization_header: Option<&str>,
    config: &ShareConfig,
) -> Result<ShareUser, AuthError> {
    let header = match authorization_header {
        Some(h) => h,
        None => return Err(AuthError::Missing),
    };
    let authorization = parse_authorization(header).map_err(|_| AuthError::MalformedHeader)?;
    match authorization {
        Authorization::Basic { username, password } => {
            // `!username && !password` in the source: only the fully-empty
            // pair triggers the "provide a username and password" error.
            if username.is_empty() && password.is_empty() {
                return Err(AuthError::EmptyCredentials);
            }
            if username != SHARE_USERNAME {
                return Err(AuthError::BadCredentials);
            }
            if password != config.token.as_str() {
                return Err(AuthError::BadCredentials);
            }
            Ok(ShareUser { username })
        }
        Authorization::Digest => Err(AuthError::DigestNotSupported),
        Authorization::Bearer => Err(AuthError::Missing),
        Authorization::Unknown(_) => Err(AuthError::MalformedHeader),
    }
}

/// Build the Basic credential a client must send (helper for tests and for
/// future client-side code, e.g. the guest-side tooling).
#[must_use]
pub fn basic_authorization_value(username: &str, password: &str) -> String {
    // Standard base64 of "username:password" (the encode direction is exact;
    // only the decode direction needs Node's leniency).
    const ALPHABET: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut input = format!("{username}:{password}").into_bytes();
    let mut out = String::new();
    while input.len() >= 3 {
        let chunk = [input[0], input[1], input[2]];
        let n = u32::from(chunk[0]) << 16 | u32::from(chunk[1]) << 8 | u32::from(chunk[2]);
        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        out.push(ALPHABET[(n >> 6) as usize & 63] as char);
        out.push(ALPHABET[n as usize & 63] as char);
        input = input[3..].to_vec();
    }
    match input.len() {
        1 => {
            let n = u32::from(input[0]) << 16;
            out.push(ALPHABET[(n >> 18) as usize & 63] as char);
            out.push(ALPHABET[(n >> 12) as usize & 63] as char);
            out.push_str("==");
        }
        2 => {
            let n = u32::from(input[0]) << 16 | u32::from(input[1]) << 8;
            out.push(ALPHABET[(n >> 18) as usize & 63] as char);
            out.push(ALPHABET[(n >> 12) as usize & 63] as char);
            out.push(ALPHABET[(n >> 6) as usize & 63] as char);
            out.push('=');
        }
        _ => {}
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ShareToken;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    fn config() -> ShareConfig {
        ShareConfig::new(8081, ShareToken::parse(TOKEN).expect("token"))
    }

    fn basic(username: &str, password: &str) -> String {
        basic_authorization_value(username, password)
    }

    // ---- encode direction (used to build fixtures) ----

    #[test]
    fn basic_encoding_matches_node() {
        // Verified against Node: Buffer.from("valence:0123…").toString("base64")
        assert_eq!(basic("valence", TOKEN), "dmFsZW5jZTowMTIzNDU2Nzg5YWJjZGVmMDEyMzQ1Njc4OWFiY2RlZg==");
        assert_eq!(basic("Ali Baba", "open sesame"), "QWxpIEJhYmE6b3BlbiBzZXNhbWU=");
        assert_eq!(basic("a", "b"), "YTpi");
        assert_eq!(basic("ab", "c"), "YWI6Yw==");
    }

    // ---- header parsing ----

    #[test]
    fn parse_scheme_is_case_sensitive() {
        assert!(matches!(parse_authorization("Basic abc"), Ok(Authorization::Basic { .. })));
        // strict = true in http-auth-utils: lowercase "basic" is unknown.
        assert!(matches!(parse_authorization("basic abc"), Ok(Authorization::Unknown(s)) if s == "basic abc"));
        assert!(matches!(parse_authorization("DIGEST x"), Ok(Authorization::Unknown(_))));
        assert!(matches!(parse_authorization("Digest x"), Ok(Authorization::Digest)));
        assert!(matches!(parse_authorization("Bearer x"), Ok(Authorization::Bearer)));
        assert!(matches!(parse_authorization("Negotiate x"), Ok(Authorization::Unknown(_))));
    }

    #[test]
    fn parse_basic_empty_rest_is_error() {
        assert_eq!(parse_authorization("Basic "), Err(AuthHeaderError::EmptyBasicCredentials));
    }

    #[test]
    fn parse_basic_lenient_base64() {
        // Node skips invalid characters and stops at '='.
        let (u, p) = match parse_authorization("Basic dmFsZW5jZTp0b2tlb!!!!").expect("ok") {
            Authorization::Basic { username, password } => (username, password),
            other => panic!("expected Basic, got {other:?}"),
        };
        // "dmFsZW5jZTp0b2tlb" → "valence:toke" (the trailing 'b!!!!' is dropped,
        // leaving a half group that is discarded — matches Node exactly).
        assert_eq!(u, "valence");
        assert_eq!(p, "toke");

        // Decoding stops at the first '=': "QQ==QQ==" → "A".
        let (u, p) = match parse_authorization("Basic QQ==QQ==").expect("ok") {
            Authorization::Basic { username, password } => (username, password),
            other => panic!("expected Basic, got {other:?}"),
        };
        assert_eq!((u.as_str(), p.as_str()), ("A", ""));

        // No colon at all: everything is the username, password empty.
        let (u, p) = match parse_authorization("Basic YWJj").expect("ok") {
            Authorization::Basic { username, password } => (username, password),
            other => panic!("expected Basic, got {other:?}"),
        };
        assert_eq!((u.as_str(), p.as_str()), ("abc", ""));

        // Colons inside the password survive (split at first colon only).
        let (u, p) = match parse_authorization(&basic("valence", "a:b:c")).expect("ok") {
            Authorization::Basic { username, password } => (username, password),
            other => panic!("expected Basic, got {other:?}"),
        };
        assert_eq!((u.as_str(), p.as_str()), ("valence", "a:b:c"));
    }

    #[test]
    fn parse_basic_invalid_utf8_is_lossy() {
        // Node's Buffer.toString() replaces invalid UTF-8; we match with lossy.
        // 0xFF is not valid UTF-8 in any encoding.
        let hash = "////"; // decodes to bytes FF FF → lossy replacement chars
        let auth = parse_authorization(&format!("Basic {hash}")).expect("ok");
        assert!(matches!(auth, Authorization::Basic { username, .. } if username.contains('\u{fffd}')));
    }

    // ---- authentication policy ----

    #[test]
    fn authenticate_success() {
        let header = basic("valence", TOKEN);
        let user = authenticate(Some(&header), &config()).expect("authenticated");
        assert_eq!(user.username, "valence");
    }

    #[test]
    fn authenticate_missing_header() {
        assert_eq!(authenticate(None, &config()), Err(AuthError::Missing));
        assert_eq!(AuthError::Missing.status(), 401);
    }

    #[test]
    fn authenticate_wrong_user() {
        // share.test.ts: username "mallory" with the correct token → 401.
        let header = basic("mallory", TOKEN);
        assert_eq!(authenticate(Some(&header), &config()), Err(AuthError::BadCredentials));
    }

    #[test]
    fn authenticate_wrong_token() {
        // share.test.ts: wrong token ("deadbeef" × 4) with user "valence" → 401.
        let wrong = ShareToken::parse(&"deadbeef".repeat(4)).expect("fixture token");
        let cfg = ShareConfig::new(8081, wrong);
        let header = basic("valence", &"deadbeef".repeat(4));
        assert_eq!(authenticate(Some(&header), &cfg), Err(AuthError::BadCredentials));
    }

    #[test]
    fn authenticate_empty_credentials() {
        // base64(":") → username "" and password "" → EmptyCredentials.
        let header = basic("", "");
        assert_eq!(authenticate(Some(&header), &config()), Err(AuthError::EmptyCredentials));
    }

    #[test]
    fn authenticate_empty_username_with_password_is_bad_credentials() {
        // ":token" → username "" (falsy alone does NOT trigger EmptyCredentials,
        // matching `!username && !password`), getUser("") → null → BadCredentials.
        let header = basic("", TOKEN);
        assert_eq!(authenticate(Some(&header), &config()), Err(AuthError::BadCredentials));
    }

    #[test]
    fn authenticate_digest_offered() {
        assert_eq!(
            authenticate(Some("Digest username=\"valence\", realm=\"x\", nonce=\"n\", uri=\"/\", response=\"r\""), &config()),
            Err(AuthError::DigestNotSupported)
        );
    }

    #[test]
    fn authenticate_bearer_falls_through_to_missing() {
        // Recognized by the mechanism list, unhandled by the authenticator →
        // generic "must authenticate" error (source fall-through).
        assert_eq!(authenticate(Some("Bearer sometoken"), &config()), Err(AuthError::Missing));
    }

    #[test]
    fn authenticate_unknown_scheme_fails_closed() {
        // Source: E_UNKNOWN_AUTH_MECHANISM unhandled → 500; policy: 401.
        assert_eq!(authenticate(Some("Foo bar"), &config()), Err(AuthError::MalformedHeader));
        assert_eq!(authenticate(Some("Basic "), &config()), Err(AuthError::MalformedHeader));
    }

    #[test]
    fn authenticate_messages_match_source() {
        assert_eq!(AuthError::Missing.message(), "You must authenticate to access this server.");
        assert_eq!(
            AuthError::DigestNotSupported.message(),
            "Digest authentication is not supported on this server."
        );
        assert_eq!(
            AuthError::EmptyCredentials.message(),
            "You must provide a username and password to access this server."
        );
        assert_eq!(AuthError::BadCredentials.message(), "The provided credentials are not correct.");
    }

    #[test]
    fn www_authenticate_header_matches_source() {
        // authenticator-custom: `Basic realm="ValenceBox Workspace", charset="UTF-8"`
        assert_eq!(WWW_AUTHENTICATE_HEADER, "Basic realm=\"ValenceBox Workspace\", charset=\"UTF-8\"");
    }
}
