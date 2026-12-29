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
use alloc::string::String;
use alloc::vec;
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

/// Streaming request-body placeholder rewriter.
///
/// The TS oracle rewrites **headers** only and pipes request bodies raw
/// (`req.pipe`); this native-runtime addition (task-mandated override, see
/// `sandbox/HARDENING.md`) rewrites placeholders in streamed bodies with the
/// same host-scoped semantics as [`rewrite_headers`]:
///
///   - every occurrence of a secret's placeholder is replaced with the real
///     value when the request host is authorized for that secret (allowlist
///     over `secret.hosts`, no deny entries);
///   - a placeholder on an unauthorized host is a `PlaceholderViolation`
///     (fail-closed 403 before forwarding the placeholder — and because
///     matching is streaming, bytes already emitted before the violation are
///     placeholder-free, so no secret material nor placeholder ever reaches
///     the upstream);
///   - the scanner is chunk-boundary safe: a placeholder split across TCP
///     segments is carried over (bounded carry of at most
///     `max_placeholder_len - 1` bytes), nothing is fully buffered;
///   - `finish` emits a trailing partial placeholder prefix literally (EOF
///     ends the stream; nothing more can complete the match).
pub struct StreamingBodyRewriter<'a> {
    secrets: &'a [ResolvedSecret],
    host: &'a str,
    carry: Vec<u8>,
}

impl<'a> StreamingBodyRewriter<'a> {
    /// New rewriter for `host` relative to `secrets`. Zero secrets ⇒
    /// identity passthrough with no scanning.
    pub fn new(secrets: &'a [ResolvedSecret], host: &'a str) -> Self {
        StreamingBodyRewriter {
            secrets,
            host,
            carry: Vec::new(),
        }
    }

    /// Longest placeholder byte length across the configured secrets (the
    /// carry bound: a carried tail is always shorter than this).
    #[must_use]
    pub fn max_placeholder_len(&self) -> usize {
        self.secrets
            .iter()
            .map(|s| s.placeholder.len())
            .max()
            .unwrap_or(0)
    }

    /// Feed one chunk; rewritten bytes are appended to `out`. `Err` on a
    /// placeholder used for an unauthorized host (the violating placeholder
    /// itself is never appended; the caller must abort the request).
    pub fn push(&mut self, chunk: &[u8], out: &mut Vec<u8>) -> Result<(), PlaceholderViolation> {
        // Rebuild the scan window: previously carried tail + this chunk.
        let mut buf: Vec<u8> = core::mem::take(&mut self.carry);
        buf.extend_from_slice(chunk);
        if self.secrets.is_empty() {
            out.extend_from_slice(&buf);
            return Ok(());
        }
        // Scan with a SINGLE flush point: plain bytes accumulate between the
        // `start` watermark and the scan head, and are emitted exactly once —
        // on a placeholder hit (rewritten), on a carried tail, on a
        // violation, or when the window is exhausted. (Flushing from both a
        // per-byte path and a bulk path doubled the emitted prefix.)
        let mut start = 0usize;
        let mut i = 0usize;
        while i < buf.len() {
            let remaining = &buf[i..];
            // 1. Full placeholder match (config order; the first matching
            // secret wins, as in the header rewriter). M-03: an empty
            // placeholder must never match — `starts_with(b"")` would hit
            // at every byte boundary and spin the scanner.
            if let Some(secret) = self
                .secrets
                .iter()
                .find(|s| !s.placeholder.is_empty() && remaining.starts_with(s.placeholder.as_bytes()))
            {
                if !host_allowed(self.host, EgressPolicy::Allowlist, &secret.hosts, &[]) {
                    // Fail closed: flush only the placeholder-free prefix —
                    // the violating placeholder must never leave this
                    // rewriter (and no secret value is ever emitted here).
                    out.extend_from_slice(&buf[start..i]);
                    return Err(PlaceholderViolation {
                        env_names: vec![secret.env.clone()],
                    });
                }
                out.extend_from_slice(&buf[start..i]);
                out.extend_from_slice(secret.value.as_bytes());
                i += secret.placeholder.len();
                start = i;
                continue;
            }
            // 2. Window tail is a strict prefix of some placeholder: carry
            // the tail over (bounded by max_placeholder_len - 1) and wait
            // for the next chunk. `remaining` spans to the window end, so a
            // strict-prefix candidate is by construction a buffer tail.
            // M-03: an empty placeholder is never a candidate (no carry).
            let pending = self.secrets.iter().any(|s| {
                !s.placeholder.is_empty()
                    && remaining.len() < s.placeholder.len()
                    && s.placeholder.as_bytes().starts_with(remaining)
            });
            if pending {
                out.extend_from_slice(&buf[start..i]);
                self.carry.extend_from_slice(remaining);
                return Ok(());
            }
            // 3. Ordinary byte.
            i += 1;
        }
        out.extend_from_slice(&buf[start..]);
        Ok(())
    }

    /// End of body: a carried partial prefix can never complete, emit it
    /// literally (no violation — EOF ends the stream).
    pub fn finish(&mut self, out: &mut Vec<u8>) {
        out.append(&mut self.carry);
    }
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
