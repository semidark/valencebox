//! Host/port policy evaluation — the pure decision core of
//! `egress-proxy.ts` (`hostAllowed`, the `allowPorts` checks in
//! `handleRequest`/`handleConnect`/`injectTransparentConnection`) and the
//! runtime policy shape from `spec.ts` `buildProxyConfig`.

use alloc::string::String;
use alloc::vec::Vec;

use crate::host::{host_matches_pattern, normalize_host};
use vb_model::domain::EgressPolicy;

/// Check whether a host is allowed under the given policy
/// (`egress-proxy.ts` `hostAllowed`):
///   - `none` → always allowed;
///   - deny list first and takes priority over everything;
///   - `denylist` → allowed unless denied;
///   - `allowlist` → must match at least one allow pattern.
///
/// The host is normalized (lowercase, trailing dot / `:port` stripped) before
/// matching, exactly like the TS oracle.
pub fn host_allowed(
    host: &str,
    policy: EgressPolicy,
    allow_hosts: &[String],
    deny_hosts: &[String],
) -> bool {
    if policy == EgressPolicy::None {
        return true;
    }
    let normalized = normalize_host(host);
    for pattern in deny_hosts {
        if host_matches_pattern(&normalized, pattern) {
            return false;
        }
    }
    if policy == EgressPolicy::Denylist {
        return true;
    }
    // Allowlist mode: must match at least one allow pattern.
    allow_hosts
        .iter()
        .any(|pattern| host_matches_pattern(&normalized, pattern))
}

/// Port policy (`egress-proxy.ts`: `allowPorts.length > 0 && !includes(port)`).
/// An empty list means "no port restriction"; otherwise the port must be
/// listed. Note `allow_all` does NOT bypass this check in the TS oracle.
pub fn port_allowed(allow_ports: &[u16], port: u16) -> bool {
    allow_ports.is_empty() || allow_ports.contains(&port)
}

/// The pure host/port/auth policy state a decision needs — the subset of
/// `EgressRuntimeConfig` (`config.ts`) that drives `decide_request`, minus
/// everything I/O-shaped (CA files, secrets, MITM cert paths).
///
/// `auth_token` empty means "no auth configured" (the TS oracle generates a
/// random token per boot in `spec.ts`; generation is the caller's job).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EgressPolicyConfig {
    pub policy: EgressPolicy,
    pub allow_hosts: Vec<String>,
    pub deny_hosts: Vec<String>,
    /// Empty = no restriction (TS: `[]` means unrestricted; the config
    /// default is `[80, 443]` — applied by `config::EgressConfigInput`).
    pub allow_ports: Vec<u16>,
    /// Bypasses host filtering only (never the port check).
    pub allow_all: bool,
    pub auth_token: String,
}

impl EgressPolicyConfig {
    /// Policy config with no auth token (auth gating disabled).
    pub fn new(policy: EgressPolicy) -> Self {
        EgressPolicyConfig {
            policy,
            allow_hosts: Vec::new(),
            deny_hosts: Vec::new(),
            allow_ports: Vec::new(),
            allow_all: false,
            auth_token: String::new(),
        }
    }

    /// Host decision for one request target (normalized-host semantics).
    pub fn host_ok(&self, host: &str) -> bool {
        self.allow_all || host_allowed(host, self.policy, &self.allow_hosts, &self.deny_hosts)
    }

    /// Port decision for one request target.
    pub fn port_ok(&self, port: u16) -> bool {
        port_allowed(&self.allow_ports, port)
    }
}
