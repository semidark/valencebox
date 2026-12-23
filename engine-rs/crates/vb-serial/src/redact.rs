// Redaction policy for sensitive tokens in console/log output.
//
// Threat model: the guest legitimately receives egress secret *placeholders*
// (`psbx-sec-<24 hex>`) and the proxy rewrites them into real values only at
// the upstream boundary. But a guest process may echo a resolved secret value
// (or any other sensitive literal — proxy tokens, credentials) to its console,
// and that output is recorded by the host (serial log, UI console). Before
// host-side observation, known sensitive literals are replaced with a fixed
// marker; optionally, placeholder-shaped tokens are masked too.
//
// Convention sharing (not code sharing): the placeholder format
// `psbx-sec-` + 24 lowercase hex is owned by `vb-egress::secrets`
// (`PLACEHOLDER_PREFIX`, `placeholder_from_seed`); this crate mirrors only
// the *shape* for recognition and must not duplicate the egress rewriting
// policy. Keeping the two in sync is a review obligation, noted in both
// crates' docs.
//
// Streaming correctness: console output arrives in chunks, and a sensitive
// literal may straddle a chunk boundary. [`RedactionPolicy::redact_streaming`]
// therefore holds back a bounded tail (carry) of at most
// `max(pattern length) - 1` bytes per chunk, re-scanning it with the next
// chunk. The carry is bounded (RS-05), and the marker is validated to contain
// no control characters so redaction can never corrupt line framing.
//
// Matching is byte-exact on valid UTF-8 input: secret literals are `String`
// (valid UTF-8), the marker is valid UTF-8, and placeholder tokens are ASCII.
// A valid UTF-8 needle cannot match mid-character (UTF-8 self-synchronization),
// so redaction never splits a character.

use alloc::string::{String, ToString};
use alloc::vec::Vec;

/// Placeholder prefix convention shared with `vb-egress::secrets`
/// (`PLACEHOLDER_PREFIX`). Kept in sync by review, not by dependency.
pub const PLACEHOLDER_PREFIX: &str = "psbx-sec-";

/// Hex digits following the placeholder prefix (`placeholder_from_seed`:
/// 12 random bytes → 24 hex chars).
pub const PLACEHOLDER_HEX_LEN: usize = 24;

/// Total placeholder token length in bytes (prefix + hex).
pub const PLACEHOLDER_TOKEN_LEN: usize = PLACEHOLDER_PREFIX.len() + PLACEHOLDER_HEX_LEN;

/// Default replacement marker for every redacted span.
pub const DEFAULT_REDACTION_MARKER: &str = "[redacted]";

/// Which sensitive tokens to redact, and how.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RedactionPolicy {
    /// Literal sensitive values (resolved secret values, tokens). Never
    /// logged or echoed; each must be non-empty (validated).
    secrets: Vec<String>,
    /// Also mask placeholder-shaped tokens (`psbx-sec-` + 24 hex). Off by
    /// default: placeholders are designed to be visible to the guest and
    /// carry no secret material.
    mask_placeholders: bool,
    /// Replacement text for every matched span (no control characters).
    marker: String,
}

impl Default for RedactionPolicy {
    fn default() -> Self {
        Self {
            secrets: Vec::new(),
            mask_placeholders: false,
            marker: DEFAULT_REDACTION_MARKER.to_string(),
        }
    }
}

impl RedactionPolicy {
    /// A policy redacting the given literal secrets with the default marker.
    pub fn new(secrets: Vec<String>) -> Self {
        Self {
            secrets,
            ..Self::default()
        }
    }

    /// Override the replacement marker.
    pub fn with_marker(mut self, marker: impl Into<String>) -> Self {
        self.marker = marker.into();
        self
    }

    /// Enable/disable placeholder-token masking (default off).
    pub fn with_placeholder_masking(mut self, enabled: bool) -> Self {
        self.mask_placeholders = enabled;
        self
    }

    /// The literal secrets in effect.
    pub fn secrets(&self) -> &[String] {
        &self.secrets
    }

    /// The replacement marker in effect.
    pub fn marker(&self) -> &str {
        &self.marker
    }

    /// True when placeholder tokens are masked.
    pub fn masks_placeholders(&self) -> bool {
        self.mask_placeholders
    }

    /// True when nothing can match (no secrets, no masking): redaction is a
    /// passthrough and no carry is needed.
    pub fn is_inactive(&self) -> bool {
        self.secrets.is_empty() && !self.mask_placeholders
    }

    /// Bytes that must be held back between chunks so a literal straddling a
    /// chunk boundary is still caught: `max(pattern length) - 1`, or 0 when
    /// inactive. Bounded regardless of input size.
    pub fn holdback(&self) -> usize {
        if self.is_inactive() {
            return 0;
        }
        let longest_secret = self
            .secrets
            .iter()
            .map(|s| s.len())
            .max()
            .unwrap_or(0);
        let longest = longest_secret.max(if self.mask_placeholders {
            PLACEHOLDER_TOKEN_LEN
        } else {
            0
        });
        longest.saturating_sub(1)
    }

    /// Validate the policy shape (fail-closed, RS-06): non-empty marker
    /// without control characters (the marker must not corrupt line framing
    /// or log structure), and non-empty secret literals (an empty literal
    /// matches everywhere and would redact the entire console).
    pub fn validate(&self) -> Result<(), String> {
        if self.marker.is_empty() {
            return Err("redaction marker must not be empty".to_string());
        }
        if self.marker.chars().any(|c| c.is_control()) {
            return Err(
                "redaction marker must not contain control characters (it would corrupt line framing)"
                    .to_string(),
            );
        }
        for secret in &self.secrets {
            if secret.is_empty() {
                return Err("redaction secret must not be empty (an empty literal matches everywhere)".to_string());
            }
        }
        Ok(())
    }

    /// Redact a whole buffer (adapter convenience; equivalent to
    /// `redact_streaming(&[], input)` followed by `finish`-style flushing of
    /// the carry).
    pub fn redact_bytes(&self, input: &[u8]) -> Vec<u8> {
        if self.is_inactive() {
            return input.to_vec();
        }
        let matches = self.find_matches(input);
        self.apply_matches(input, &matches)
    }

    /// Streaming redaction over chunked input.
    ///
    /// `carry` is the held-back tail from the previous chunk (initially
    /// empty); `input` is the new chunk. Returns `(output, new_carry)`:
    /// `output` contains only bytes that can no longer become part of a
    /// sensitive span (redacted spans replaced by the marker), and `new_carry`
    /// is the bounded tail re-scanned with the next chunk. After the stream
    /// ends, call with an empty input and flush the remaining carry through
    /// [`RedactionPolicy::redact_bytes`] (what `SerialChannel::finish` does).
    pub fn redact_streaming(&self, carry: &[u8], input: &[u8]) -> (Vec<u8>, Vec<u8>) {
        let mut combined = Vec::with_capacity(carry.len() + input.len());
        combined.extend_from_slice(carry);
        combined.extend_from_slice(input);
        if self.is_inactive() {
            return (combined, Vec::new());
        }

        // Any complete match is at most `holdback + 1` bytes long, so a match
        // starting at or after `cut` cannot be complete yet — it (and any
        // partial match at the tail) belongs to the next chunk.
        let cut = combined.len().saturating_sub(self.holdback());
        let matches = self.find_matches(&combined);

        // At most one match can straddle `cut` (two would overlap inside it).
        // Truncate the emitted region before such a match; its bytes go to the
        // carry and are re-scanned with more context next round.
        let mut emit_end = cut;
        for &(start, end) in &matches {
            if start < emit_end && end > cut {
                emit_end = start;
            }
        }

        // Matches fully inside the emitted region are applied; matches beyond
        // it ride in the carry. (Sorted non-overlapping matches make "end <=
        // emit_end" a prefix.)
        let head_matches: Vec<(usize, usize)> = matches
            .iter()
            .copied()
            .filter(|&(_, end)| end <= emit_end)
            .collect();
        let out = self.apply_matches(&combined[..emit_end], &head_matches);
        let new_carry = combined[emit_end..].to_vec();
        (out, new_carry)
    }

    /// All non-overlapping match spans `(start, end)`, sorted by start;
    /// ties at the same start prefer the longer literal (so "aaa" beats "aa"
    /// in "aaa"). Naive scanning is fine for console-sized chunks; no
    /// third-party matcher is pulled in for it.
    fn find_matches(&self, input: &[u8]) -> Vec<(usize, usize)> {
        let mut all: Vec<(usize, usize)> = Vec::new();
        for secret in &self.secrets {
            let pat = secret.as_bytes();
            if pat.is_empty() {
                continue; // validated non-empty; defensive skip
            }
            let mut cursor = 0;
            while cursor + pat.len() <= input.len() {
                match find_sub(&input[cursor..], pat) {
                    Some(rel) => {
                        let start = cursor + rel;
                        all.push((start, start + pat.len()));
                        cursor = start + 1; // overlapping hits of other patterns
                    }
                    None => break,
                }
            }
        }
        if self.mask_placeholders {
            let mut pos = 0;
            while pos + PLACEHOLDER_TOKEN_LEN <= input.len() {
                if is_placeholder_at(input, pos) {
                    all.push((pos, pos + PLACEHOLDER_TOKEN_LEN));
                }
                pos += 1;
            }
        }
        all.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)));
        let mut kept: Vec<(usize, usize)> = Vec::new();
        let mut last_end = 0;
        for (start, end) in all {
            if start >= last_end {
                kept.push((start, end));
                last_end = end;
            }
        }
        kept
    }

    /// Replace each `(start, end)` span (sorted, non-overlapping) with the
    /// marker, copying the untouched bytes verbatim.
    fn apply_matches(&self, input: &[u8], matches: &[(usize, usize)]) -> Vec<u8> {
        let mut out = Vec::with_capacity(input.len());
        let mut pos = 0;
        for &(start, end) in matches {
            out.extend_from_slice(&input[pos..start]);
            out.extend_from_slice(self.marker.as_bytes());
            pos = end;
        }
        out.extend_from_slice(&input[pos..]);
        out
    }
}

/// First occurrence of `pat` in `hay`, or `None`. Naive scan (see
/// `find_matches`).
fn find_sub(hay: &[u8], pat: &[u8]) -> Option<usize> {
    if pat.is_empty() || hay.len() < pat.len() {
        return None;
    }
    (0..=hay.len() - pat.len()).find(|&i| &hay[i..i + pat.len()] == pat)
}

/// True when a placeholder token (`psbx-sec-` + 24 hex digits, either case —
/// generation is lowercase; matching is lenient so stray uppercase still
/// masks) starts at `pos`.
fn is_placeholder_at(input: &[u8], pos: usize) -> bool {
    let end = pos + PLACEHOLDER_TOKEN_LEN;
    if end > input.len() {
        return false;
    }
    if &input[pos..pos + PLACEHOLDER_PREFIX.len()] != PLACEHOLDER_PREFIX.as_bytes() {
        return false;
    }
    input[pos + PLACEHOLDER_PREFIX.len()..end]
        .iter()
        .all(|b| b.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::format;

    fn policy(secrets: &[&str]) -> RedactionPolicy {
        RedactionPolicy::new(secrets.iter().map(|s| s.to_string()).collect())
    }

    #[test]
    fn literal_secret_is_redacted() {
        let p = policy(&["s3cr3t"]);
        assert_eq!(
            p.redact_bytes(b"token=s3cr3t end"),
            b"token=[redacted] end".to_vec()
        );
    }

    #[test]
    fn every_occurrence_is_redacted() {
        let p = policy(&["ab"]);
        assert_eq!(
            p.redact_bytes(b"abXabYab"),
            b"[redacted]X[redacted]Y[redacted]".to_vec()
        );
    }

    #[test]
    fn longest_literal_wins_at_the_same_start() {
        let p = policy(&["aa", "aaa"]);
        assert_eq!(p.redact_bytes(b"aaa"), b"[redacted]".to_vec());
    }

    #[test]
    fn inactive_policy_is_a_passthrough() {
        let p = RedactionPolicy::default();
        assert!(p.is_inactive());
        assert_eq!(p.holdback(), 0);
        assert_eq!(p.redact_bytes(b"anything at all"), b"anything at all".to_vec());
        let (out, carry) = p.redact_streaming(b"par", "tial".as_bytes());
        assert_eq!(out, b"partial".to_vec());
        assert!(carry.is_empty());
    }

    #[test]
    fn placeholder_masking_recognizes_the_shared_format() {
        let p = RedactionPolicy::default().with_placeholder_masking(true);
        let token = format!("{PLACEHOLDER_PREFIX}0123456789abcdef01234567");
        assert_eq!(token.len(), PLACEHOLDER_TOKEN_LEN);
        assert_eq!(
            p.redact_bytes(format!("before {token} after").as_bytes()),
            b"before [redacted] after".to_vec()
        );
        // Too short (23 hex digits): not a placeholder.
        let short = format!("{PLACEHOLDER_PREFIX}0123456789abcdef0123456");
        assert_eq!(
            p.redact_bytes(short.as_bytes()),
            short.as_bytes().to_vec()
        );
    }

    #[test]
    fn placeholder_masking_accepts_uppercase_hex_leniently() {
        let p = RedactionPolicy::default().with_placeholder_masking(true);
        let token = format!("{PLACEHOLDER_PREFIX}ABCDEF0123456789ABCDEF01");
        assert_eq!(
            p.redact_bytes(token.as_bytes()),
            b"[redacted]".to_vec()
        );
    }

    #[test]
    fn secret_split_across_chunks_is_still_redacted() {
        let p = policy(&["SECRET123"]);
        // The literal straddles the chunk boundary; the streaming carry must
        // still redact it once the next chunk completes it.
        let mut out = Vec::new();
        let mut carry = Vec::new();
        for chunk in [b"my SECRET1".as_slice(), b"23 ok".as_slice()] {
            let (o, c) = p.redact_streaming(&carry, chunk);
            out.extend_from_slice(&o);
            carry = c;
        }
        // Stream-end flush (what `SerialChannel::finish` does).
        out.extend_from_slice(&p.redact_bytes(&carry));
        assert_eq!(out, b"my [redacted] ok".to_vec());
    }

    #[test]
    fn streaming_output_flows_promptly_when_nothing_is_sensitive() {
        let p = policy(&["SECRET"]);
        let (out, carry) = p.redact_streaming(b"", b"hello world");
        // Everything except the bounded holdback tail is emitted.
        assert_eq!(out.len() + carry.len(), b"hello world".len());
        assert_eq!(out, b"hello ".to_vec());
        assert_eq!(carry, b"world".to_vec());
        assert!(carry.len() <= p.holdback());
    }

    #[test]
    fn streaming_with_multiple_chunks_never_drops_or_leaks() {
        let p = policy(&["token=abc"]);
        let chunks: [&[u8]; 4] = [b"prefix token", b"=abcd", b"suffix toke", b"n=xyz"];
        let mut carry = Vec::new();
        let mut out = Vec::new();
        for chunk in chunks {
            let (o, c) = p.redact_streaming(&carry, chunk);
            out.extend_from_slice(&o);
            carry = c;
        }
        out.extend_from_slice(&p.redact_bytes(&carry));
        // Stream: "prefix token=abc" + "dsuffix token=xyz"; the secret
        // literal "token=abc" matches once (leaving the stray 'd').
        assert_eq!(out, b"prefix [redacted]dsuffix token=xyz".to_vec());
        // The real secret literal must not appear in the output.
        assert!(!out.windows(9).any(|w| w == b"token=abc"));
    }

    #[test]
    fn validate_rejects_bad_markers_and_empty_secrets() {
        assert!(RedactionPolicy::default().validate().is_ok());
        assert!(RedactionPolicy::default().with_marker("").validate().is_err());
        assert!(
            RedactionPolicy::default()
                .with_marker("red\racted")
                .validate()
                .is_err()
        );
        assert!(
            RedactionPolicy::default()
                .with_marker("red\nacted")
                .validate()
                .is_err()
        );
        assert!(policy(&[""]).validate().is_err());
        assert!(policy(&["ok", ""]).validate().is_err());
    }
}