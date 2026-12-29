//! Validation rules for CLI inputs and the config-level port-forward model.
//!
//! Oracles:
//!   - vm id charset: `spec.ts` `VM_ID_RE` (`^[a-z0-9._-]{1,32}$`, no `.`/`..`),
//!     enforced by the `vb-model` `VmId` newtype — this crate drives it at
//!     parse time (fail-closed EARLIER than the TS CLI, which defers to
//!     registry/socket-path code; same message, same exit 1);
//!   - forward-name charset: `config.ts` `portForwards.name` /
//!     `^[a-z0-9-]{1,64}$` (the name is a Unix socket file component in the
//!     VM runtime dir);
//!   - port ranges + TCP-only: `config.ts` `validateNetworkConfig`
//!     (fail-closed shape checks with exact error strings);
//!   - workspace conflict kind: `arbitration.ts` `workspaceConflict`
//!     (`equal`/`nested`, used to refuse exit-4 creates). This layer is
//!     platform-neutral: both `/` and `\` count as path separators so the
//!     decision does not need `std::path` (the real client feeds canonical
//!     paths).

use alloc::format;
use alloc::string::{String, ToString};

use crate::exit::CliError;
use vb_model::domain::{VmId, VmIdError};

/// Validate a raw id token into a [`VmId`], mapping the model's error to a
/// generic (exit 1) [`CliError`] with the exact `assertVmId` wording.
pub fn parse_vm_id(raw: &str) -> Result<VmId, CliError> {
    VmId::new(raw).map_err(|e: VmIdError| CliError::generic(format!("{e}")))
}

/// A validated port-forward socket name (`config.ts`: `^[a-z0-9-]{1,64}$`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ForwardName(String);

impl ForwardName {
    pub fn new(raw: &str) -> Result<ForwardName, CliError> {
        if is_valid_forward_name(raw) {
            Ok(ForwardName(raw.to_string()))
        } else {
            Err(CliError::generic(format!(
                "invalid forward name '{raw}' (expected ^[a-z0-9-]{{1,64}}$); it names the forward's Unix socket in the VM runtime dir"
            )))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl core::fmt::Display for ForwardName {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Charset check shared by [`ForwardName::new`] and the config-model
/// validator (bytes are ASCII lowercase/digit/`-`, length 1..=64).
pub fn is_valid_forward_name(raw: &str) -> bool {
    (1..=64).contains(&raw.len())
        && raw
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// A TCP-only port forward, validated with the exact `config.ts`
/// `validateNetworkConfig` error strings. The CLI itself takes no port
/// forwards on argv (they live in `sandbox.config.json`), but the rules are
/// part of the CLI's config surface and the `__sshbridge` forward-name
/// contract.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PortForward {
    /// Legacy host listener port (`hostPort`); unused by the strict
    /// socket-inversion path but validated when present (1-65535).
    pub host_port: Option<u16>,
    /// Guest port to forward to (1-65535).
    pub guest_port: u16,
    /// Forward socket name (`name`); defaults exist at config resolution
    /// (`ssh` for guestPort 22, else `fwd-<port>`).
    pub name: Option<ForwardName>,
    pub label: Option<String>,
}

impl PortForward {
    /// Validate raw config values. Mirrors `validateNetworkConfig`'s per-rule
    /// errors verbatim, fail-closed. `protocol` must be `"tcp"` (the strict
    /// containment has no UDP path).
    pub fn validate(
        guest_port: i64,
        host_port: Option<i64>,
        name: Option<&str>,
        label: Option<String>,
        protocol: &str,
    ) -> Result<PortForward, CliError> {
        if protocol != "tcp" {
            let host = host_port.map(|h| format!(", hostPort {h}")).unwrap_or_default();
            return Err(CliError::generic(format!(
                "protocol: \"udp\" port forwards are not supported: strict network containment has no UDP path (guestPort {guest_port}{host}). Remove the rule."
            )));
        }
        let g = u16::try_from(guest_port).map_err(|_| {
            CliError::generic(format!("portForwards: guestPort must be an integer 1-65535 (got {guest_port})."))
        })?;
        if g == 0 {
            return Err(CliError::generic(format!("portForwards: guestPort must be an integer 1-65535 (got {guest_port}).")));
        }
        let h = match host_port {
            None => None,
            Some(hp) => {
                let hp = u16::try_from(hp).map_err(|_| {
                    CliError::generic(format!(
                        "portForwards: hostPort must be an integer 1-65535 when present (got {hp})."
                    ))
                })?;
                if hp == 0 {
                    return Err(CliError::generic(format!(
                        "portForwards: hostPort must be an integer 1-65535 when present (got {hp})."
                    )));
                }
                Some(hp)
            }
        };
        let n = match name {
            None => None,
            Some(raw) => {
                if !is_valid_forward_name(raw) {
                    return Err(CliError::generic(format!(
                        "portForwards: name must match ^[a-z0-9-]{{1,64}}$ (got \"{raw}\"); it names the forward's Unix socket in the VM runtime dir."
                    )));
                }
                Some(ForwardName(raw.to_string()))
            }
        };
        Ok(PortForward {
            host_port: h,
            guest_port: g,
            name: n,
            label,
        })
    }
}

/// The kind of overlap between two workspace paths (`arbitration.ts`
/// `workspaceConflict`): identical, or one nests/contains the other.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictKind {
    Equal,
    Nested,
}

/// Platform-neutral equal/nested workspace detection. `a` and `b` are
/// expected to be canonicalized by the caller; both `/` and `\` are treated
/// as separators so the pure layer needs no `std::path`.
pub fn workspace_conflict_kind(a: &str, b: &str, sep: char) -> Option<ConflictKind> {
    if a == b {
        return Some(ConflictKind::Equal);
    }
    if a.starts_with(&format!("{b}{sep}")) || b.starts_with(&format!("{a}{sep}")) {
        return Some(ConflictKind::Nested);
    }
    None
}

/// `workspace_conflict_kind` over both possible separators (win32 `\`,
/// POSIX `/`) — a superset check that never misses a conflict the platform
/// would report.
pub fn workspace_conflict_kind_any(a: &str, b: &str) -> Option<ConflictKind> {
    if a == b {
        return Some(ConflictKind::Equal);
    }
    for sep in ['/', '\\'] {
        if a.starts_with(&format!("{b}{sep}")) || b.starts_with(&format!("{a}{sep}")) {
            return Some(ConflictKind::Nested);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::exit::ExitCode;

    #[test]
    fn vm_id_validation_matches_oracle() {
        assert!(parse_vm_id("web-1").is_ok());
        assert!(parse_vm_id("web.dev_2").is_ok());
        let err = parse_vm_id("../evil").unwrap_err();
        assert_eq!(err.code, ExitCode::Generic);
        assert_eq!(
            err.message,
            "invalid vm id '../evil' (expected [a-z0-9._-]{1,32}, no '.'/'..')"
        );
        let e2 = parse_vm_id("..").unwrap_err();
        assert_eq!(e2.message, "invalid vm id '..' (expected [a-z0-9._-]{1,32}, no '.'/'..')");
        assert!(parse_vm_id("A1").is_err());
        assert!(parse_vm_id("").is_err());
        assert!(parse_vm_id(&"x".repeat(33)).is_err());
        assert!(parse_vm_id(&"x".repeat(32)).is_ok());
    }

    #[test]
    fn forward_name_charset() {
        assert!(ForwardName::new("ssh").is_ok());
        assert!(ForwardName::new("fwd-8080").is_ok());
        assert!(ForwardName::new("a-b-c").is_ok());
        assert!(ForwardName::new("SSH").is_err());
        assert!(ForwardName::new("ssh.sock").is_err());
        assert!(ForwardName::new("").is_err());
        assert!(ForwardName::new("../up").is_err());
        assert!(ForwardName::new(&"x".repeat(64)).is_ok());
        assert!(ForwardName::new(&"x".repeat(65)).is_err());
        assert_eq!(ForwardName::new("bad name").unwrap_err().code, ExitCode::Generic);
    }

    #[test]
    fn port_forward_validation_matches_config_errors() {
        let ok = PortForward::validate(22, Some(2222), Some("ssh"), None, "tcp").unwrap();
        assert_eq!(ok.guest_port, 22);
        assert_eq!(ok.host_port, Some(2222));
        assert_eq!(ok.name.unwrap().as_str(), "ssh");

        // TCP-only, strict containment has no UDP path.
        let err = PortForward::validate(22, Some(2222), None, None, "udp").unwrap_err();
        assert!(
            err.message.contains("protocol: \"udp\" port forwards are not supported"),
            "{}",
            err.message
        );
        assert!(err.message.contains("guestPort 22, hostPort 2222"), "{}", err.message);

        // guestPort range + integer.
        let err = PortForward::validate(0, None, None, None, "tcp").unwrap_err();
        assert_eq!(err.message, "portForwards: guestPort must be an integer 1-65535 (got 0).");
        assert!(PortForward::validate(70000, None, None, None, "tcp").is_err());

        // hostPort range when present.
        let err = PortForward::validate(22, Some(0), None, None, "tcp").unwrap_err();
        assert_eq!(
            err.message,
            "portForwards: hostPort must be an integer 1-65535 when present (got 0)."
        );

        // name charset.
        let err = PortForward::validate(22, None, Some("ssh.name"), None, "tcp").unwrap_err();
        assert_eq!(
            err.message,
            "portForwards: name must match ^[a-z0-9-]{1,64}$ (got \"ssh.name\"); it names the forward's Unix socket in the VM runtime dir."
        );
    }

    #[test]
    fn workspace_conflict_kind_cases() {
        assert_eq!(workspace_conflict_kind_any("/a/ws", "/a/ws"), Some(ConflictKind::Equal));
        assert_eq!(
            workspace_conflict_kind_any("/a/ws", "/a/ws/nested"),
            Some(ConflictKind::Nested)
        );
        assert_eq!(
            workspace_conflict_kind_any("/a/ws/nested", "/a/ws"),
            Some(ConflictKind::Nested)
        );
        assert_eq!(workspace_conflict_kind_any("/a", "/a/ws"), Some(ConflictKind::Nested));
        assert_eq!(workspace_conflict_kind_any("/a/ws", "/b/ws"), None);
        // Win32 separators.
        assert_eq!(
            workspace_conflict_kind_any("C:\\ws", "C:\\ws\\other"),
            Some(ConflictKind::Nested)
        );
        // Equal is always detected even though no separator is involved.
        assert_eq!(workspace_conflict_kind("x", "xy", '/'), None);
        assert_eq!(workspace_conflict_kind("x", "x", '/'), Some(ConflictKind::Equal));
    }
}
