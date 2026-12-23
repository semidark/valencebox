//! Share configuration: the fw_cfg JSON payload, the derived credentials, and
//! the adapter policy constants the product pins.
//!
//! Source:
//! - `sandbox/src/core/http-share.ts` `parseShareConfig`: the fw_cfg
//!   `valencebox.share` payload is `JSON.stringify({ port, token })`; parsing
//!   is strict (both fields required, `port` an integer, `token` 32 lowercase
//!   hex chars), any deviation is an `Error`.
//! - `startShareServer`: the nephele custom authenticator is wired as
//!   `username: "valence", password: token`, realm
//!   `"ValenceBox Workspace"`, `digest: false`.
//! - The adapter is pinned `{ properties: "disallow", locks: "disallow" }`,
//!   i.e. the nephele default for both; no DAV lock or property management is
//!   ever advertised. `sandbox/guest/Dockerfile`'s davfs2 config confirms the
//!   guest side: `use_locks 0`, `use_expect100 0`.
use std::fmt;

use vb_model::json::{Value, json_escape};

/// The fixed WebDAV username (source: `http-share.ts` authenticator config).
pub const SHARE_USERNAME: &str = "valence";

/// The fixed digest-auth realm (source: `http-share.ts` authenticator config).
pub const SHARE_AUTH_REALM: &str = "ValenceBox Workspace";

/// Token format: `randomBytes(16).toString("hex")` → 32 lowercase hex chars.
pub const TOKEN_HEX_LEN: usize = 32;

/// A validated share token.
#[derive(Clone, PartialEq, Eq)]
pub struct ShareToken(String);

impl ShareToken {
    /// Strict validation: exactly [`TOKEN_HEX_LEN`] lowercase hex characters.
    ///
    /// The source's check is `/^[a-f0-9]{32}$/` — uppercase hex is rejected,
    /// so a token is only ever produced by the host-side generator; a guest
    /// can never invent one.
    pub fn parse(raw: &str) -> Result<Self, ShareConfigError> {
        let ok = raw.len() == TOKEN_HEX_LEN
            && raw.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase());
        if ok {
            Ok(Self(raw.to_string()))
        } else {
            Err(ShareConfigError::InvalidToken)
        }
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for ShareToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ShareToken(<redacted>)")
    }
}

/// The `valencebox.share` fw_cfg payload, validated.
///
/// Key order in the payload is `{ "port": <n>, "token": "<hex>" }` (the exact
/// `JSON.stringify` shape the host writes); parsing tolerates key order but
/// nothing else.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShareConfig {
    pub port: u16,
    pub token: ShareToken,
}

impl ShareConfig {
    /// Construct from validated parts (used by tests and by the future
    /// worker/service layer after [`parse_share_payload`]).
    #[must_use]
    pub const fn new(port: u16, token: ShareToken) -> Self {
        Self { port, token }
    }

    /// The password half of the Basic credential.
    #[must_use]
    pub fn password(&self) -> &str {
        self.token.as_str()
    }

    /// The `WWW-Authenticate` challenge the server answers 401s with
    /// (nephele auth-utils format; `charset="UTF-8"` because the realm is
    /// ASCII but the header template includes it).
    #[must_use]
    pub fn www_authenticate(&self) -> String {
        format!(r#"Basic realm="{SHARE_AUTH_REALM}", charset="UTF-8""#)
    }

    /// Serialize back to the payload shape (round-trip test).
    #[must_use]
    pub fn to_payload_json(&self) -> String {
        format!(
            "{{\"port\":{},\"token\":\"{}\"}}",
            self.port,
            json_escape(self.token.as_str())
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShareConfigError {
    /// Payload was not a JSON object.
    NotAnObject,
    /// `port` missing, non-integer, or out of u16 range.
    InvalidPort,
    /// `token` missing, not a 32-char lowercase-hex string.
    InvalidToken,
    /// Unknown key present (fail-closed; the host writer is exact).
    UnknownKey(String),
}

impl fmt::Display for ShareConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAnObject => f.write_str("share payload is not a JSON object"),
            Self::InvalidPort => f.write_str("share payload port is not a valid integer"),
            Self::InvalidToken => f.write_str("share payload token is not 32 lowercase hex characters"),
            Self::UnknownKey(k) => write!(f, "unknown share payload key: {k}"),
        }
    }
}

impl std::error::Error for ShareConfigError {}

/// Parse a `valencebox.share` fw_cfg payload (strict, fail-closed).
pub fn parse_share_payload(payload: &str) -> Result<ShareConfig, ShareConfigError> {
    let value = vb_model::json::parse(payload).map_err(|_| ShareConfigError::NotAnObject)?;
    let fields = match value {
        Value::Obj(fields) => fields,
        _ => return Err(ShareConfigError::NotAnObject),
    };

    // Unknown keys are refused (fail-closed; the writer is exact).
    for (key, _) in &fields {
        if key != "port" && key != "token" {
            return Err(ShareConfigError::UnknownKey(key.clone()));
        }
    }

    let port_field = fields.iter().find(|(k, _)| k == "port").map(|(_, v)| v);
    let port_value = port_field.ok_or(ShareConfigError::InvalidPort)?;
    let port_f = port_value.as_f64().ok_or(ShareConfigError::InvalidPort)?;
    let port = if port_f.fract() == 0.0
        && port_f >= 0.0
        && port_f <= u16::MAX as f64
        && (port_f as u64) as f64 == port_f
    {
        port_f as u16
    } else {
        return Err(ShareConfigError::InvalidPort);
    };

    let token_field = fields.iter().find(|(k, _)| k == "token").map(|(_, v)| v);
    let token_value = token_field.ok_or(ShareConfigError::InvalidToken)?;
    let raw_token = token_value.as_str().ok_or(ShareConfigError::InvalidToken)?;
    let token = ShareToken::parse(raw_token)?;

    Ok(ShareConfig { port, token })
}

/// The adapter policy the product pins (source: `http-share.ts`
/// `createShareServer`: `properties: "disallow"`, `locks: "disallow"` — both
/// are also the nephele `Adapter` defaults).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdapterSetting {
    /// The feature is answered with 501 Method Not Implemented by the
    /// adapter (`properties: "disallow"`), or 403 where the method is
    /// otherwise routed (`locks: "disallow"` → LOCK/UNLOCK refuse).
    Disallow,
}

/// Frozen adapter policy summary, for docs and future service-layer parity
/// checks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShareAdapterPolicy {
    /// PROPPATCH → `501` (property management disabled).
    pub properties: AdapterSetting,
    /// LOCK/UNLOCK are routed but never persisted (`locks: "disallow"` →
    /// `saveMetadataFile` silently drops them) and no DAV compliance class is
    /// advertised (`getComplianceClasses` → `[]`); the guest runs `use_locks 0`.
    pub locks: AdapterSetting,
}

impl ShareAdapterPolicy {
    /// The pinned policy.
    #[must_use]
    pub const fn product() -> Self {
        Self {
            properties: AdapterSetting::Disallow,
            locks: AdapterSetting::Disallow,
        }
    }
}

/// A resource mode for the future CRUD layer (mirrors `share.test.ts`'s
/// exercised surface; the policy crate itself performs no IO).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResourceMode {
    /// Read-only listing/reading of the share root and its descendants.
    ReadOnly,
    /// Full CRUD as exercised by `share.test.ts` (GET/PUT/DELETE + 207
    /// PROPFIND bodies).
    ReadWrite,
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    #[test]
    fn parses_host_payload_shape() {
        let payload = format!(r#"{{"port":8384,"token":"{TOKEN}"}}"#);
        let cfg = parse_share_payload(&payload).expect("valid");
        assert_eq!(cfg.port, 8384);
        assert_eq!(cfg.password(), TOKEN);
    }

    #[test]
    fn rejects_bad_payloads() {
        // Not an object.
        assert_eq!(parse_share_payload("[]"), Err(ShareConfigError::NotAnObject));
        assert_eq!(parse_share_payload("42"), Err(ShareConfigError::NotAnObject));
        // Missing fields (port is validated first, then token).
        assert_eq!(parse_share_payload(r#"{"port":80}"#), Err(ShareConfigError::InvalidToken));
        assert_eq!(parse_share_payload(r#"{"token":"a"}"#), Err(ShareConfigError::InvalidPort));
        // Bad port.
        assert_eq!(
            parse_share_payload(r#"{"port":"80","token":"a"}"#),
            Err(ShareConfigError::InvalidPort)
        );
        assert_eq!(
            parse_share_payload(r#"{"port":70000,"token":"a"}"#),
            Err(ShareConfigError::InvalidPort)
        );
        assert_eq!(
            parse_share_payload(r#"{"port":80.5,"token":"a"}"#),
            Err(ShareConfigError::InvalidPort)
        );
        // Bad token.
        assert_eq!(
            parse_share_payload(r#"{"port":80,"token":"XYZ"}"#),
            Err(ShareConfigError::InvalidToken)
        );
        assert_eq!(
            parse_share_payload(&format!(r#"{{"port":80,"token":"{}"}}"#, TOKEN.to_uppercase())),
            Err(ShareConfigError::InvalidToken) // uppercase rejected
        );
    }

    #[test]
    fn unknown_keys_are_rejected() {
        assert_eq!(
            parse_share_payload(r#"{"port":80,"token":"a","host":"x"}"#),
            Err(ShareConfigError::UnknownKey("host".to_string()))
        );
    }

    #[test]
    fn round_trip_payload() {
        let payload = format!(r#"{{"port":8384,"token":"{TOKEN}"}}"#);
        let cfg = parse_share_payload(&payload).expect("valid");
        assert_eq!(cfg.to_payload_json(), payload);
    }

    #[test]
    fn credential_constants_match_source() {
        assert_eq!(SHARE_USERNAME, "valence");
        assert_eq!(SHARE_AUTH_REALM, "ValenceBox Workspace");
        let cfg = parse_share_payload(&format!(r#"{{"port":1,"token":"{TOKEN}"}}"#)).expect("valid");
        assert_eq!(cfg.www_authenticate(), r#"Basic realm="ValenceBox Workspace", charset="UTF-8""#);
    }

    #[test]
    fn product_policy_is_disallow_disallow() {
        let policy = ShareAdapterPolicy::product();
        assert_eq!(policy.properties, AdapterSetting::Disallow);
        assert_eq!(policy.locks, AdapterSetting::Disallow);
    }

    #[test]
    fn token_debug_redacts() {
        let token = ShareToken::parse(TOKEN).expect("valid");
        let debug = format!("{token:?}");
        assert!(!debug.contains(TOKEN));
        assert!(debug.contains("redacted"));
    }
}