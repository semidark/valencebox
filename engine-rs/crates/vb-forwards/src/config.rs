//! Forward configuration and validation — the typed mirror of the
//! `portForwards` rules validated fail-closed in the TS oracle
//! (`sandbox/src/config.ts`, `validateNetworkConfig`, and the `PortForward`
//! interface).
//!
//! Validation contract (oracle order and texts, see [`ForwardValidationError`]
//! `Display`):
//!   1. protocol must be TCP (`(fwd.protocol ?? "tcp") !== "tcp"` fails
//!      closed — strict mode has no UDP path; the reject message is the same
//!      for any non-TCP protocol value, exactly like the oracle);
//!   2. `guestPort` must be an integer 1-65535;
//!   3. `hostPort` (when present) must be an integer 1-65535;
//!   4. `name` (when present) must match `^[a-z0-9-]{1,64}$` — it names the
//!      forward's Unix socket in the VM runtime dir.
//!
//! The legacy `hostIp` key is accepted but **ignored** (mirrors the P3
//! repoint: `hostPort`/`hostIp` config keys are accepted but unused — strict
//! workers bind no host TCP listener).
//!
//! The oracle validates untyped JSON; this crate is typed, so the range and
//! charset checks live in [`ForwardCandidate::validate`] against `u32`
//! candidates, and the result is a [`ForwardConfig`] whose fields already
//! encode the constraints (ports as `u16`, protocol TCP-only by construction
//! since UDP is rejected, name pre-validated).

use std::fmt;

/// Port range accepted for `guestPort`/`hostPort` (oracle: 1-65535, inclusive).
pub const PORT_MIN: u32 = 1;
pub const PORT_MAX: u32 = 65535;

/// Socket-name charset rule, oracle `^[a-z0-9-]{1,64}$`.
pub const FORWARD_NAME_RE: &str = r"^[a-z0-9-]{1,64}$";
/// Maximum length of a forward name (part of `FORWARD_NAME_RE`).
pub const FORWARD_NAME_MAX_LEN: usize = 64;

/// Forward protocol. Mirrors `protocol?: "tcp" | "udp"` in the oracle.
///
/// `Udp` is representable so the type can express the rule being rejected,
/// but validation **fails closed** on it (strict mode has no UDP path).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum Protocol {
    /// Default protocol (`"tcp"`); the only accepted value.
    #[default]
    Tcp,
    /// `"udp"` — always rejected by validation, never bound.
    Udp,
}

impl Protocol {
    /// The wire/label string form of the protocol.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Protocol::Tcp => "tcp",
            Protocol::Udp => "udp",
        }
    }
}

/// An unvalidated forward from the config surface, mirroring the oracle
/// `PortForward` interface (required `guestPort`, optional `hostPort`,
/// `name`, `protocol`, `label`; `hostIp` accepted-and-ignored).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ForwardCandidate {
    /// Socket name; must match `^[a-z0-9-]{1,64}$` when present.
    pub name: Option<String>,
    /// Guest port to forward to. Range-checked by validation.
    pub guest_port: u32,
    /// Legacy host TCP port; accepted for compatibility, ignored at runtime.
    pub host_port: Option<u32>,
    /// `"tcp"` (default) or `"udp"` (rejected).
    pub protocol: Option<Protocol>,
    /// Legacy host bind address; accepted for compatibility, ignored.
    pub host_ip: Option<String>,
    /// Optional description (surfaced in logs/labels).
    pub label: Option<String>,
}

impl ForwardCandidate {
    /// A minimal TCP forward candidate (name/label/protocol left to defaults).
    #[must_use]
    pub const fn tcp(guest_port: u32) -> ForwardCandidate {
        ForwardCandidate {
            name: None,
            guest_port,
            host_port: None,
            protocol: None,
            host_ip: None,
            label: None,
        }
    }

    /// Validate this candidate, mirroring the oracle reject rules exactly
    /// (order and message texts). On success the returned [`ForwardConfig`]
    /// encodes the constraints in its types.
    pub fn validate(&self) -> Result<ForwardConfig, ForwardValidationError> {
        validate_forward(self)
    }
}

/// A validated forward. Constructing one is the boundary validation: ports
/// are `u16` (in-range by type), `protocol` is TCP-only (UDP was rejected),
/// and `name` (when present) already satisfies the charset rule.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ForwardConfig {
    /// Socket name (`^[a-z0-9-]{1,64}$`), or `None` to derive
    /// (`ssh` for guest port 22, else `fwd-<guestPort>`).
    pub name: Option<String>,
    /// Guest port to forward to (1-65535).
    pub guest_port: u16,
    /// Legacy host TCP port, accepted-and-ignored (no host TCP listener).
    pub host_port: Option<u16>,
    /// Always `Tcp`; `Udp` candidates fail closed at validation.
    pub protocol: Protocol,
    /// Legacy host bind address, accepted-and-ignored.
    pub host_ip: Option<String>,
    /// Optional description.
    pub label: Option<String>,
}

impl ForwardConfig {
    /// Display label for a forward: the configured `label`, else the derived
    /// socket name plus target, `{name}→guest:{guestPort}` — the oracle's
    /// `fwd.label ?? \`${forwardSocketName(fwd)}→guest:${fwd.guestPort}\``.
    #[must_use]
    pub fn label_or_default(&self) -> String {
        match &self.label {
            Some(label) => label.clone(),
            None => format!(
                "{}→guest:{}",
                crate::name::forward_socket_name(self),
                self.guest_port
            ),
        }
    }
}

impl fmt::Display for ForwardConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}{}→guest:{}",
            crate::name::forward_socket_name(self),
            match self.host_port {
                Some(host_port) => format!(" (hostPort {host_port})"),
                None => String::new(),
            },
            self.guest_port
        )
    }
}

/// A forward that failed validation. The `Display` text is the oracle error
/// string verbatim (the rejection rules are part of the observable contract).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ForwardValidationError {
    /// `protocol: "udp"` (or any non-TCP protocol value) — strict mode has no
    /// UDP path. `host_port` is `Some` only when the rule carried one, which
    /// changes the message suffix exactly like the oracle.
    UdpProtocol { guest_port: u32, host_port: Option<u32> },
    /// `guestPort` outside 1-65535.
    GuestPort { got: u32 },
    /// `hostPort` present but outside 1-65535.
    HostPort { got: u32 },
    /// `name` present but not matching `^[a-z0-9-]{1,64}$`.
    Name { got: String },
}

impl fmt::Display for ForwardValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ForwardValidationError::UdpProtocol { guest_port, host_port } => {
                let host_part = match host_port {
                    Some(host_port) => format!(", hostPort {host_port}"),
                    None => String::new(),
                };
                write!(
                    f,
                    "protocol: \"udp\" port forwards are not supported: strict network \
                     containment has no UDP path (guestPort {guest_port}{host_part}). Remove the rule."
                )
            }
            ForwardValidationError::GuestPort { got } => write!(
                f,
                "portForwards: guestPort must be an integer 1-65535 (got {got})."
            ),
            ForwardValidationError::HostPort { got } => write!(
                f,
                "portForwards: hostPort must be an integer 1-65535 when present (got {got})."
            ),
            ForwardValidationError::Name { got } => write!(
                f,
                "portForwards: name must match ^[a-z0-9-]{{1,64}}$ (got {got}); \
                 it names the forward's Unix socket in the VM runtime dir."
            ),
        }
    }
}

impl std::error::Error for ForwardValidationError {}

/// True when `name` matches the oracle `^[a-z0-9-]{1,64}$`.
#[must_use]
pub fn is_valid_forward_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= FORWARD_NAME_MAX_LEN
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Oracle mirror for `validateNetworkConfig`'s per-forward checks, in the
/// oracle's order: protocol → guestPort → hostPort → name. Returns the first
/// failing rule; UDP is rejected fail-closed, never skipped.
pub fn validate_forward(
    candidate: &ForwardCandidate,
) -> Result<ForwardConfig, ForwardValidationError> {
    // 1. `(fwd.protocol ?? "tcp") !== "tcp"` — anything non-TCP fails closed.
    let protocol = candidate.protocol.unwrap_or(Protocol::Tcp);
    if protocol != Protocol::Tcp {
        return Err(ForwardValidationError::UdpProtocol {
            guest_port: candidate.guest_port,
            host_port: candidate.host_port,
        });
    }

    // 2. guestPort must be an integer 1-65535.
    if !(PORT_MIN..=PORT_MAX).contains(&candidate.guest_port) {
        return Err(ForwardValidationError::GuestPort {
            got: candidate.guest_port,
        });
    }

    // 3. hostPort, when present, must be an integer 1-65535.
    if let Some(host_port) = candidate.host_port {
        if !(PORT_MIN..=PORT_MAX).contains(&host_port) {
            return Err(ForwardValidationError::HostPort { got: host_port });
        }
    }

    // 4. name, when present, must match ^[a-z0-9-]{1,64}$.
    if let Some(name) = &candidate.name {
        if !is_valid_forward_name(name) {
            return Err(ForwardValidationError::Name { got: name.clone() });
        }
    }

    Ok(ForwardConfig {
        name: candidate.name.clone(),
        guest_port: u16::try_from(candidate.guest_port)
            .expect("guest_port validated in 1-65535, always fits u16"),
        host_port: candidate.host_port.map(|host_port| {
            u16::try_from(host_port).expect("host_port validated in 1-65535, always fits u16")
        }),
        protocol: Protocol::Tcp,
        host_ip: candidate.host_ip.clone(),
        label: candidate.label.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(guest_port: u32) -> ForwardCandidate {
        ForwardCandidate::tcp(guest_port)
    }

    #[test]
    fn accepts_tcp_defaults_and_boundaries() {
        assert!(candidate(22).validate().is_ok());
        assert!(candidate(1).validate().is_ok());
        assert!(candidate(65535).validate().is_ok());
        // Protocol absent defaults to tcp; protocol "tcp" explicit is accepted.
        let mut c = candidate(8080);
        c.protocol = Some(Protocol::Tcp);
        assert_eq!(c.validate().unwrap().protocol, Protocol::Tcp);
    }

    #[test]
    fn rejects_udp_with_and_without_host_port() {
        let c = ForwardCandidate {
            host_port: Some(5353),
            guest_port: 53,
            protocol: Some(Protocol::Udp),
            ..candidate(53)
        };
        let err = c.validate().unwrap_err().to_string();
        assert_eq!(
            err,
            "protocol: \"udp\" port forwards are not supported: strict network \
             containment has no UDP path (guestPort 53, hostPort 5353). Remove the rule."
        );

        let mut c = candidate(53);
        c.protocol = Some(Protocol::Udp);
        let err = c.validate().unwrap_err().to_string();
        assert_eq!(
            err,
            "protocol: \"udp\" port forwards are not supported: strict network \
             containment has no UDP path (guestPort 53). Remove the rule."
        );
    }

    #[test]
    fn rejects_out_of_range_guest_port() {
        for bad in [0u32, 65536, u32::MAX] {
            let err = candidate(bad).validate().unwrap_err().to_string();
            assert!(
                err.starts_with("portForwards: guestPort must be an integer 1-65535 (got "),
                "{err}"
            );
            assert!(err.ends_with(&format!("(got {bad}).")), "{err}");
        }
    }

    #[test]
    fn rejects_out_of_range_host_port() {
        for bad in [0u32, 65536, u32::MAX] {
            let mut c = candidate(22);
            c.host_port = Some(bad);
            let err = c.validate().unwrap_err().to_string();
            assert!(
                err.starts_with(
                    "portForwards: hostPort must be an integer 1-65535 when present (got "
                ),
                "{err}"
            );
        }
    }

    #[test]
    fn rejects_invalid_names() {
        let long = "a".repeat(FORWARD_NAME_MAX_LEN + 1);
        let bads = ["", "SSH", "ssh_", "ssh.name", "fwd:22", "ä", "with space"];
        for bad in bads.into_iter().chain([long.as_str()]) {
            let mut c = candidate(22);
            c.name = Some(bad.to_string());
            let err = c.validate().unwrap_err().to_string();
            assert!(
                err.starts_with("portForwards: name must match ^[a-z0-9-]{1,64}$ (got "),
                "{err}"
            );
            assert!(
                err.ends_with("; it names the forward's Unix socket in the VM runtime dir."),
                "{err}"
            );
        }
    }

    #[test]
    fn accepts_valid_names_and_ignores_legacy_host_ip() {
        for ok in ["a", "ssh", "fwd-22", "0", "-", "z9-"] {
            assert!(is_valid_forward_name(ok), "{ok}");
            let mut c = candidate(22);
            c.name = Some(ok.to_string());
            assert!(c.validate().is_ok());
        }
        assert!(is_valid_forward_name(&"z".repeat(64)));
        assert!(!is_valid_forward_name(&"z".repeat(65)));

        let mut c = candidate(22);
        c.host_ip = Some("10.0.2.2".into()); // accepted and ignored
        assert_eq!(c.validate().unwrap().host_ip.as_deref(), Some("10.0.2.2"));

        let mut c = candidate(22);
        c.host_port = Some(2222);
        c.label = Some("SSH debug access".into());
        let fwd = c.validate().unwrap();
        assert_eq!(fwd.host_port, Some(2222));
        assert_eq!(fwd.label_or_default(), "SSH debug access");
    }

    #[test]
    fn first_failing_rule_wins_oracle_order() {
        // protocol error precedes the name error.
        let mut c = candidate(22);
        c.protocol = Some(Protocol::Udp);
        c.name = Some("BAD".into());
        assert!(matches!(
            c.validate().unwrap_err(),
            ForwardValidationError::UdpProtocol { .. }
        ));

        // guestPort error precedes the name error.
        let mut c = candidate(0);
        c.name = Some("BAD".into());
        assert!(matches!(
            c.validate().unwrap_err(),
            ForwardValidationError::GuestPort { .. }
        ));

        // hostPort error precedes the name error.
        let mut c = candidate(22);
        c.host_port = Some(0);
        c.name = Some("BAD".into());
        assert!(matches!(
            c.validate().unwrap_err(),
            ForwardValidationError::HostPort { .. }
        ));
    }
}
