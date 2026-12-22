//! Share configuration boundary: token, credentials constants, the fw_cfg
//! payload shared with the guest, and the adapter resource modes.
//!
//! Sources:
//! - `sandbox/src/core/http-share.ts`: `ShareConfig { port, token }`; the
//!   token is `randomBytes(16).toString("hex")` (32 lowercase hex chars);
//!   the authenticator only knows username `valence` with realm
//!   `"ValenceBox Workspace"`; the filesystem adapter is built with
//!   `properties: "disallow"`, `locks: "disallow"`.
//! - `sandbox/src/core/spec.ts`: `shareConfigPayload(port, token)` →
//!   `JSON.stringify({ port, token })` — the `opt/org.valencebox.config`
//!   fw_cfg payload.
//! - `sandbox/guest/usr/local/libexec/mount-share.sh`: the guest reads that
//!   payload with `sed` (extremely tolerant) and writes
//!   `/etc/davfs2/secrets` as `http://127.0.0.1:<port>/ valence <token>`.
//!
//! The host never trusts the guest's view: this module re-reads the payload
//! strictly (fail-closed typed errors) for diagnostics/CLI use. The guest's
//! `sed` tolerance is *not* mirrored here — the host's own config is the
//! canonical one.
use std::fmt;

use vb_model::json::{self, Value};

/// The only username the share authenticator knows
/// (`http-share.ts`: `getUser` returns a user only for `"valence"`).
pub const SHARE_USERNAME: &str = "valence";

/// The Basic-auth realm advertised in `WWW-Authenticate`
/// (`http-share.ts`: `realm: "ValenceBox Workspace"`).
pub const SHARE_AUTH_REALM: &str = "ValenceBox Workspace";

/// Token length in hex chars: `randomBytes(16).toString("hex")` → 32.
pub const TOKEN_HEX_LEN: usize = 32;

/// The share token: machine-generated, never user-configured.
///
/// Validation is strict and source-derived: exactly 32 lowercase hex chars
/// (Node's `Buffer.toString("hex")` output is always lowercase, and the value
/// is compared verbatim against the Basic password by the authenticator).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShareToken(String);

impl ShareToken {
    /// Validate a candidate token. Recoverable typed error (RS-06 style).
    pub fn parse(candidate: &str) -> Result<Self, ShareConfigError> {
        let bytes = candidate.as_bytes();
        if bytes.len() != TOKEN_HEX_LEN {
            return Err(ShareConfigError::InvalidTokenLength { got: bytes.len() });
        }
        for (i, b) in bytes.iter().enumerate() {
            if !b.is_ascii_hexdigit() || b.is_ascii_uppercase() {
                return Err(ShareConfigError::InvalidTokenChar { index: i });
            }
        }
        Ok(Self(candidate.to_string()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ShareToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Never print the token itself; logs must not leak share credentials.
        f.write_str("<share-token redacted>")
    }
}

/// Why a share configuration (or its fw_cfg payload) was rejected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShareConfigError {
    /// Token is not exactly [`TOKEN_HEX_LEN`] chars.
    InvalidTokenLength { got: usize },
    /// Token contains a non-lowercase-hex char at this index.
    InvalidTokenChar { index: usize },
    /// fw_cfg payload `port` missing, non-numeric, non-integer, or out of
    /// `1..=u16::MAX` (0 means "OS-assigned" in the TS runtime and is not a
    /// valid bind target here).
    InvalidPort { reason: PortReason },
    /// fw_cfg payload `token` missing or not a JSON string.
    InvalidTokenField,
    /// Payload is not a JSON object.
    NotAnObject,
    /// Payload is not valid JSON (tolerant-reader failure, fail-closed).
    MalformedJson(json::Error),
}

/// Which part of `port` was wrong.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PortReason {
    Missing,
    NotANumber,
    NotAnInteger,
    OutOfRange,
}

impl fmt::Display for ShareConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ShareConfigError::InvalidTokenLength { got } => write!(
                f,
                "share token must be exactly {TOKEN_HEX_LEN} lowercase hex chars, got {got}"
            ),
            ShareConfigError::InvalidTokenChar { index } => {
                write!(f, "share token char {index} is not lowercase hex")
            }
            ShareConfigError::InvalidPort { reason } => write!(f, "share payload port invalid: {reason:?}"),
            ShareConfigError::InvalidTokenField => write!(f, "share payload token missing or not a string"),
            ShareConfigError::NotAnObject => write!(f, "share payload is not a JSON object"),
            ShareConfigError::MalformedJson(e) => write!(f, "share payload is not valid JSON: {e:?}"),
        }
    }
}

impl std::error::Error for ShareConfigError {}

/// The share's runtime configuration (host side).
///
/// Mirrors `http-share.ts`'s `ShareConfig` plus the token/username/realm
/// constants the authenticator needs. `port` here is the mux share relay port
/// the guest connects to (in strict mode the share is reached through the
/// guest loopback relay, never a host TCP listener).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShareConfig {
    /// Share relay port (guest-side `127.0.0.1:<port>`).
    pub port: u16,
    /// Basic-auth password.
    pub token: ShareToken,
}

impl ShareConfig {
    #[must_use]
    pub fn new(port: u16, token: ShareToken) -> Self {
        Self { port, token }
    }

    /// The fw_cfg `opt/org.valencebox.config` payload, byte-identical to
    /// `spec.ts`'s `shareConfigPayload`: `JSON.stringify({ port, token })`
    /// (insertion order `port` then `token`).
    #[must_use]
    pub fn fw_cfg_payload(&self) -> String {
        format!(
            "{{\"port\":{},\"token\":\"{}\"}}",
            self.port,
            json::json_escape(self.token.as_str())
        )
    }

    /// Strictly re-read a fw_cfg payload. Tolerant in the JS-reader sense
    /// (extra keys dropped, duplicate keys resolve to the last value — both
    /// `vb_model::json` semantics), fail-closed on everything else.
    ///
    /// The *guest* reads this payload with `sed` and tolerates far more
    /// garbage than this; that tolerance is deliberate on the guest (it has
    /// no JSON parser) and is not mirrored host-side.
    pub fn from_fw_cfg_payload(payload: &str) -> Result<Self, ShareConfigError> {
        let value = json::parse(payload).map_err(ShareConfigError::MalformedJson)?;
        if !matches!(value, Value::Obj(_)) {
            return Err(ShareConfigError::NotAnObject);
        }
        let port_raw = value.get("port").ok_or(ShareConfigError::InvalidPort { reason: PortReason::Missing })?;
        let port_f = port_raw.as_f64().ok_or(ShareConfigError::InvalidPort { reason: PortReason::NotANumber })?;
        if port_f.fract() != 0.0 {
            return Err(ShareConfigError::InvalidPort { reason: PortReason::NotAnInteger });
        }
        if !(1.0..=u16::MAX as f64).contains(&port_f) {
            return Err(ShareConfigError::InvalidPort { reason: PortReason::OutOfRange });
        }
        let port = port_f as u16;
        let token_raw = value.get("token").ok_or(ShareConfigError::InvalidTokenField)?;
        let token_str = token_raw.as_str().ok_or(ShareConfigError::InvalidTokenField)?;
        let token = ShareToken::parse(token_str)?;
        Ok(Self { port, token })
    }
}

/// How the (future) WebDAV adapter stores dead properties and locks.
///
/// `http-share.ts` hardcodes `"disallow"` for both: the adapter default
/// (`"meta-files"`) would store `.nephelemeta` sidecars *inside the user's
/// real host repo*, leaking them into git. Honest refusal is tolerated
/// because the guest's davfs2 keeps unix attributes locally (`use_locks 0`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResourceMode {
    /// Refuse all property writes / lock operations for this resource mode.
    Disallow,
    /// Store metadata in sidecar files inside the served tree (adapter
    /// default — deliberately NOT used by the product).
    MetaFiles,
}

/// The adapter resource policy the product pins.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShareAdapterPolicy {
    /// Dead-property storage mode.
    pub properties: ResourceMode,
    /// Lock storage mode.
    pub locks: ResourceMode,
}

impl Default for ShareAdapterPolicy {
    fn default() -> Self {
        // http-share.ts: `properties: "disallow", locks: "disallow"`.
        Self { properties: ResourceMode::Disallow, locks: ResourceMode::Disallow }
    }
}

impl ShareAdapterPolicy {
    /// DAV compliance classes the adapter advertises for lock support
    /// (`Adapter.getComplianceClasses`). With `locks: disallow` the source
    /// returns `[]` — class `"2"` (Class 2 locks) is never advertised, so
    /// PROPFIND omits lock discovery and the frozen guest (davfs2
    /// `use_locks 0`) never issues LOCK/UNLOCK.
    #[must_use]
    pub fn lock_compliance_classes(&self) -> &'static [&'static str] {
        if self.locks == ResourceMode::Disallow {
            &[]
        } else {
            &["2"]
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token(s: &str) -> ShareToken {
        ShareToken::parse(s).expect("valid token")
    }

    const T32: &str = "0123456789abcdef0123456789abcdef";

    #[test]
    fn token_accepts_32_lowercase_hex() {
        assert_eq!(token(T32).as_str(), T32);
    }

    #[test]
    fn token_rejects_wrong_length() {
        assert_eq!(
            ShareToken::parse(&T32[..31]),
            Err(ShareConfigError::InvalidTokenLength { got: 31 })
        );
        assert_eq!(
            ShareToken::parse(&format!("{T32}a")),
            Err(ShareConfigError::InvalidTokenLength { got: 33 })
        );
        assert_eq!(ShareToken::parse(""), Err(ShareConfigError::InvalidTokenLength { got: 0 }));
    }

    #[test]
    fn token_rejects_non_hex_and_uppercase() {
        // Node's randomBytes().toString("hex") is always lowercase; an
        // uppercase token can never come from the source, so it is rejected
        // rather than silently accepted.
        let mut upper = T32.to_string();
        upper.replace_range(0..1, "A");
        assert!(matches!(ShareToken::parse(&upper), Err(ShareConfigError::InvalidTokenChar { index: 0 })));
        assert!(matches!(ShareToken::parse("z123456789abcdef0123456789abcdef"),
                         Err(ShareConfigError::InvalidTokenChar { index: 0 })));
    }

    #[test]
    fn token_display_is_redacted() {
        // Logs must never leak the share credential.
        assert_eq!(token(T32).to_string(), "<share-token redacted>");
    }

    #[test]
    fn fw_cfg_payload_matches_json_stringify() {
        // spec.ts: JSON.stringify({ port, token }) — key order port, token.
        let cfg = ShareConfig::new(8081, token(T32));
        assert_eq!(cfg.fw_cfg_payload(), format!("{{\"port\":8081,\"token\":\"{T32}\"}}"));
    }

    #[test]
    fn fw_cfg_payload_round_trips() {
        let cfg = ShareConfig::new(49152, token(T32));
        let parsed = ShareConfig::from_fw_cfg_payload(&cfg.fw_cfg_payload()).expect("round-trip");
        assert_eq!(parsed, cfg);
    }

    #[test]
    fn fw_cfg_payload_drops_extra_keys() {
        // Tolerant in the JS-reader sense (vb_model::json drops unknown keys).
        let payload = format!("{{\"extra\":true,\"port\":1234,\"token\":\"{T32}\"}}");
        let cfg = ShareConfig::from_fw_cfg_payload(&payload).expect("extra keys dropped");
        assert_eq!(cfg.port, 1234);
    }

    #[test]
    fn fw_cfg_payload_duplicate_keys_last_wins() {
        let payload = format!("{{\"port\":1,\"port\":2,\"token\":\"{T32}\"}}");
        let cfg = ShareConfig::from_fw_cfg_payload(&payload).expect("parses");
        assert_eq!(cfg.port, 2); // JSON.parse semantics: last occurrence wins.
    }

    #[test]
    fn fw_cfg_payload_rejects_bad_shapes() {
        assert_eq!(
            ShareConfig::from_fw_cfg_payload("{\"port\":80}"),
            Err(ShareConfigError::InvalidTokenField)
        );
        assert_eq!(
            ShareConfig::from_fw_cfg_payload(&format!("{{\"token\":\"{T32}\"}}")),
            Err(ShareConfigError::InvalidPort { reason: PortReason::Missing })
        );
        assert_eq!(
            ShareConfig::from_fw_cfg_payload(&format!("{{\"port\":\"x\",\"token\":\"{T32}\"}}")),
            Err(ShareConfigError::InvalidPort { reason: PortReason::NotANumber })
        );
        assert_eq!(
            ShareConfig::from_fw_cfg_payload(&format!("{{\"port\":80.5,\"token\":\"{T32}\"}}")),
            Err(ShareConfigError::InvalidPort { reason: PortReason::NotAnInteger })
        );
        assert_eq!(
            ShareConfig::from_fw_cfg_payload(&format!("{{\"port\":0,\"token\":\"{T32}\"}}")),
            Err(ShareConfigError::InvalidPort { reason: PortReason::OutOfRange })
        );
        assert_eq!(
            ShareConfig::from_fw_cfg_payload(&format!("{{\"port\":70000,\"token\":\"{T32}\"}}")),
            Err(ShareConfigError::InvalidPort { reason: PortReason::OutOfRange })
        );
        assert_eq!(
            ShareConfig::from_fw_cfg_payload(&format!("{{\"port\":80,\"token\":null}}")),
            Err(ShareConfigError::InvalidTokenField)
        );
        assert_eq!(ShareConfig::from_fw_cfg_payload("[1,2]"), Err(ShareConfigError::NotAnObject));
        assert!(matches!(
            ShareConfig::from_fw_cfg_payload("not json"),
            Err(ShareConfigError::MalformedJson(_))
        ));
        assert!(matches!(
            ShareConfig::from_fw_cfg_payload(&format!("{{\"port\":80,\"token\":\"ZZ\"}}")),
            Err(ShareConfigError::InvalidTokenLength { got: 2 })
        ));
    }

    #[test]
    fn adapter_policy_pins_disallow() {
        let policy = ShareAdapterPolicy::default();
        assert_eq!(policy.properties, ResourceMode::Disallow);
        assert_eq!(policy.locks, ResourceMode::Disallow);
        // Adapter.getComplianceClasses returns [] under locks: disallow.
        assert!(policy.lock_compliance_classes().is_empty());
    }
}
