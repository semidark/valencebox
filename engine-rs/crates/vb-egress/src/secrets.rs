//! Secret / placeholder handling boundaries — pure ports of
//! `egress-proxy.ts`: `resolveSecrets` env-name validation,
//! `generatePlaceholder` (format only — randomness is the caller's),
//! `rewriteHeaders`, `PlaceholderViolation`, `sanitizeResponseHeaders` and
//! `isSecretHost`.
//!
//! Boundary notes (deliberate, see lib.rs):
//!   - Reading `fromFile`/`fromEnv` values is I/O and stays with the config
//!     loader; `config::SecretSpec` validates the pure shape only.
//!   - Placeholder generation needs a CSPRNG; `placeholder_from_seed` renders
//!     the exact `psbx-sec-<24 hex>` format from caller-supplied entropy.

use alloc::collections::BTreeSet;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use core::fmt;

use crate::host::{host_matches_pattern, normalize_host};
use crate::policy::host_allowed;
use vb_model::domain::EgressPolicy;

/// A secret resolved for the proxy at runtime (`config.ts` `ResolvedSecret`):
/// `value` is the real credential, `placeholder` is what the guest sees.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedSecret {
    pub env: String,
    pub value: String,
    pub placeholder: String,
    pub hosts: Vec<String>,
}

/// Thrown (here: returned) when a placeholder appears in a request whose
/// host is not authorized for that secret (`egress-proxy.ts`
/// `rewriteHeaders` → 403 before contacting upstream).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaceholderViolation {
    /// Sorted, de-duplicated env names (as in the TS error).
    pub env_names: Vec<String>,
}

impl fmt::Display for PlaceholderViolation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "secret placeholder(s) not authorized: {}", self.env_names.join(", "))
    }
}

/// Placeholder prefix (`generatePlaceholder`: `psbx-sec-` + 24 hex chars,
/// i.e. 96 bits of caller-supplied entropy).
pub const PLACEHOLDER_PREFIX: &str = "psbx-sec-";

/// Render a placeholder from 12 caller-supplied random bytes (CSPRNG is the
/// caller's responsibility in this pure layer).
pub fn placeholder_from_seed(seed: &[u8; 12]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(PLACEHOLDER_PREFIX.len() + 24);
    out.push_str(PLACEHOLDER_PREFIX);
    for b in seed {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// POSIX env-var name check (`resolveSecrets`: `^[a-zA-Z_][a-zA-Z0-9_]*$`).
pub fn is_valid_env_name(name: &str) -> bool {
    let mut it = name.chars();
    match it.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    it.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Response headers that must never reach the guest through the proxy
/// (`egress-proxy.ts` `STRIPPED_RESPONSE_HEADERS`): they can pin the client
/// against the MITM leaf or force policy the proxy cannot honor.
pub const STRIPPED_RESPONSE_HEADERS: [&str; 4] = [
    "strict-transport-security",
    "public-key-pins",
    "public-key-pins-report-only",
    "expect-ct",
];

/// Strip HSTS / HPKP / Expect-CT from upstream response headers
/// (`sanitizeResponseHeaders`). Input order is preserved.
pub fn sanitize_response_headers(headers: &[(String, String)]) -> Vec<(String, String)> {
    headers
        .iter()
        .filter(|(name, _)| !STRIPPED_RESPONSE_HEADERS.contains(&name.to_ascii_lowercase().as_str()))
        .cloned()
        .collect()
}

/// Rewrite request headers, replacing any placeholder with the real secret
/// value — but ONLY for hosts authorized by that secret's host list
/// (`rewriteHeaders`, evaluated as an allowlist with no deny entries):
///   - `Proxy-Authorization` / `Proxy-Connection` are stripped (client-sent
///     proxy headers must not reach the upstream);
///   - a placeholder used for an unauthorized host is a
///     `PlaceholderViolation` (sorted env names) — reject before contacting
///     upstream, never forward the guest's placeholder.
pub fn rewrite_headers(
    headers: &[(String, String)],
    secrets: &[ResolvedSecret],
    host: &str,
) -> Result<Vec<(String, String)>, PlaceholderViolation> {
    let mut rewritten: Vec<(String, String)> = Vec::with_capacity(headers.len());
    let mut unauthorized: BTreeSet<String> = BTreeSet::new();

    for (name, value) in headers {
        // Strip client-sent Proxy-* headers (consumed here, never forwarded).
        let lower = name.to_ascii_lowercase();
        if lower == "proxy-authorization" || lower == "proxy-connection" {
            continue;
        }

        let mut new_value = value.clone();
        for secret in secrets {
            if !secret.placeholder.is_empty() && new_value.contains(&secret.placeholder) {
                if host_allowed(host, EgressPolicy::Allowlist, &secret.hosts, &[]) {
                    new_value = new_value.replace(&secret.placeholder, &secret.value);
                } else {
                    unauthorized.insert(secret.env.clone());
                }
            }
        }
        rewritten.push((name.clone(), new_value));
    }

    if !unauthorized.is_empty() {
        return Err(PlaceholderViolation {
            env_names: unauthorized.into_iter().collect(),
        });
    }
    Ok(rewritten)
}

/// True when the host is covered by any secret's host patterns
/// (`egress-proxy.ts` `isSecretHost` — decides whether a CONNECT needs MITM).
pub fn is_secret_host(host: &str, secrets: &[ResolvedSecret]) -> bool {
    let normalized = normalize_host(host);
    secrets.iter().any(|secret| {
        secret
            .hosts
            .iter()
            .any(|pattern| host_matches_pattern(&normalized, pattern))
    })
}

/// Validate the pure shape of a secret spec before I/O resolution happens
/// elsewhere (`resolveSecrets` preconditions): env name charset, at least one
/// source selector, and the resolution priority the TS oracle applies
/// (inline `value` wins, then `fromFile`, then `fromEnv`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecretSpecShape {
    pub env: String,
    pub has_value: bool,
    pub has_from_file: bool,
    pub has_from_env: bool,
    pub hosts: usize,
}

/// Validate a secret spec shape; `Err` carries the failure reason string
/// (mirrors the TS `resolveSecrets` throws, without the I/O-dependent parts).
pub fn validate_secret_spec_shape(spec: &SecretSpecShape) -> Result<(), String> {
    if !is_valid_env_name(&spec.env) {
        return Err(alloc::format!("egress secret: invalid environment variable name '{}'", spec.env));
    }
    if !spec.has_value && !spec.has_from_file && !spec.has_from_env {
        return Err(alloc::format!(
            "egress secret '{}': must specify 'value', 'fromFile', or 'fromEnv'",
            spec.env
        ));
    }
    Ok(())
}

/// The secret env name exposed to the guest once a source is resolved
/// (convenience passthrough; the TS oracle uses `spec.env` verbatim).
pub fn guest_env_name(spec: &SecretSpecShape) -> &str {
    &spec.env
}
