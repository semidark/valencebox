//! Share configuration loading from the fw_cfg boundary.
//!
//! The host writes the `valencebox.share` fw_cfg payload
//! (`JSON.stringify({ port, token })` — `sandbox/src/core/spec.ts`
//! `shareConfigPayload`); the guest's `mount-share.sh` reads it. This server
//! is the host side of that boundary: it loads the same payload shape and
//! binds the listener the product pins — `127.0.0.1` only
//! (`sandbox/src/core/http-share.ts`: `server.listen(this.port, "127.0.0.1")`).
//!
//! # Seam note (vb-config)
//!
//! The task brief anticipated the `{port, token}` fw_cfg types living in
//! `vb-config`; they do not yet — the share payload parser is owned by
//! [`vb_share::config::parse_share_payload`] (strict, fail-closed: both
//! fields required, integer port, 32 lowercase-hex token, unknown keys
//! rejected). This module wraps that owner and adds the loopback-address
//! shape; if a future `vb-config` share module supersedes it, this is the
//! single call site to repoint.
use vb_share::config::{ShareConfig, ShareConfigError, parse_share_payload};

/// Load and validate a `valencebox.share` fw_cfg payload.
///
/// Strict and fail-closed (delegated to [`parse_share_payload`]): a malformed
/// payload is an error, never a defaulted config.
pub fn load_share_config(payload: &str) -> Result<ShareConfig, ShareConfigError> {
    parse_share_payload(payload)
}

/// The bind address the product pins: loopback only, OS-assigned or fw_cfg
/// port. The share is never exposed beyond the host (strict containment:
/// guests reach it through the mux tunnel, never directly).
#[must_use]
pub fn loopback_bind_address(port: u16) -> String {
    format!("127.0.0.1:{port}")
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    #[test]
    fn loads_host_payload_shape() {
        let cfg = load_share_config(&format!(r#"{{"port":8384,"token":"{TOKEN}"}}"#)).expect("valid");
        assert_eq!(cfg.port, 8384);
        assert_eq!(cfg.password(), TOKEN);
    }

    #[test]
    fn malformed_payloads_are_errors() {
        assert!(load_share_config("not json").is_err());
        assert!(load_share_config(r#"{"port":80}"#).is_err());
        assert!(load_share_config(&format!(r#"{{"port":80,"token":"{}"}}"#, TOKEN.to_uppercase())).is_err());
    }

    #[test]
    fn bind_address_is_loopback_only() {
        assert_eq!(loopback_bind_address(8384), "127.0.0.1:8384");
    }
}