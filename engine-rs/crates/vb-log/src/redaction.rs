//! Redaction policy — token-list matching with placeholder conventions.
//!
//! ARCHITECTURE.md §5 requires "redaction" for log storage; §6 /
//! `contracts.md` CD-09 add nonce diagnostic hygiene: **no nonce-derived
//! bytes in logs/errors/diagnostic markers**. Two rule kinds cover both:
//!
//! - [`RedactionRule::Literal`] — an exact token (secret value, API key) is
//!   replaced wherever it appears, *including embedded/partial matches*
//!   (substring containment, not word boundaries — a 4-char key inside a
//!   longer string is still a leak).
//! - [`RedactionRule::HexNonce`] — any maximal run of ≥ 32 hex characters
//!   (the worker nonce is 16 random bytes = 32 hex chars, ARCHITECTURE.md
//!   §6 step 2) is replaced wholesale.
//!
//! Placeholder convention: `<redacted>` / `<redacted-nonce>` by default —
//! deliberately distinct from the vb-egress guest placeholder format
//! (`psbx-sec-<24 hex>`, which marks *guest-visible* substituted values) so
//! redaction markers in diagnostic output are never mistaken for live
//! guest placeholders. This crate stays standalone: no dependency on
//! vb-egress.
//!
//! Matching is a single left-to-right pass: at each position the first rule
//! (in policy order) that matches is applied and scanning resumes *after*
//! the replacement, so a placeholder can never be re-matched by a later
//! rule (no chained-substitution surprises).

use alloc::{format, string::String, vec, vec::Vec};

use crate::entry::LogEntry;

/// Default placeholder for literal-token redaction.
pub const DEFAULT_LITERAL_PLACEHOLDER: &str = "<redacted>";
/// Default placeholder for nonce-hygiene redaction (CD-09).
pub const DEFAULT_NONCE_PLACEHOLDER: &str = "<redacted-nonce>";

/// One redaction rule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RedactionRule {
    /// Replace every occurrence of `token` with `placeholder`.
    /// `token` must be non-empty (fail-closed at policy construction).
    Literal { token: String, placeholder: String },
    /// Replace every maximal run of ≥ 32 hex characters with `placeholder`
    /// (worker-nonce hygiene, ARCHITECTURE.md §6 / contracts.md CD-09).
    HexNonce { placeholder: String },
}

impl RedactionRule {
    /// A literal rule with the default placeholder.
    pub fn literal(token: impl Into<String>) -> RedactionRule {
        RedactionRule::Literal {
            token: token.into(),
            placeholder: String::from(DEFAULT_LITERAL_PLACEHOLDER),
        }
    }

    /// A literal rule with a caller-chosen placeholder.
    pub fn literal_with(token: impl Into<String>, placeholder: impl Into<String>) -> RedactionRule {
        RedactionRule::Literal {
            token: token.into(),
            placeholder: placeholder.into(),
        }
    }

    /// A nonce rule with the default placeholder.
    pub fn hex_nonce() -> RedactionRule {
        RedactionRule::HexNonce {
            placeholder: String::from(DEFAULT_NONCE_PLACEHOLDER),
        }
    }

    /// A nonce rule with a caller-chosen placeholder.
    pub fn hex_nonce_with(placeholder: impl Into<String>) -> RedactionRule {
        RedactionRule::HexNonce { placeholder: placeholder.into() }
    }

    fn placeholder(&self) -> &str {
        match self {
            RedactionRule::Literal { placeholder, .. } => placeholder,
            RedactionRule::HexNonce { placeholder } => placeholder,
        }
    }
}

/// Outcome of applying a [`RedactionPolicy`] to one string.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Redacted {
    /// The rewritten text.
    pub text: String,
    /// True when at least one replacement happened (drives `LogEntry.redacted`).
    pub changed: bool,
    /// Number of replacements performed (summed across rules).
    pub replacements: usize,
    /// Indices (into the policy's rule list) of rules that fired, in first-
    /// firing order, de-duplicated. Attribution for diagnostics — never the
    /// token itself.
    pub rules_fired: Vec<usize>,
}

/// An ordered list of redaction rules. Fail-closed construction: empty or
/// whitespace-only tokens are rejected so a degenerate rule can never match
/// everything.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RedactionPolicy {
    rules: Vec<RedactionRule>,
}

impl RedactionPolicy {
    /// Build a policy; `Err` names the first invalid rule.
    pub fn new(rules: Vec<RedactionRule>) -> Result<RedactionPolicy, String> {
        for (i, rule) in rules.iter().enumerate() {
            if let RedactionRule::Literal { token, .. } = rule {
                if token.is_empty() {
                    return Err(format!("redaction rule {i}: literal token must be non-empty"));
                }
                if token.trim().is_empty() {
                    return Err(format!("redaction rule {i}: literal token must not be whitespace-only"));
                }
            }
        }
        Ok(RedactionPolicy { rules })
    }

    /// Preset implementing CD-09 nonce hygiene alone: 32+ hex runs removed.
    pub fn nonce_hygiene() -> RedactionPolicy {
        // Preset construction is infallible: the only rule is HexNonce.
        RedactionPolicy { rules: vec![RedactionRule::hex_nonce()] }
    }

    /// Number of rules in the policy.
    pub fn rule_count(&self) -> usize {
        self.rules.len()
    }

    /// Apply every rule in one deterministic left-to-right pass.
    pub fn apply(&self, input: &str) -> Redacted {
        let bytes = input.as_bytes();
        let mut out = String::with_capacity(input.len());
        let mut replacements = 0usize;
        let mut rules_fired: Vec<usize> = Vec::new();
        let mut i = 0usize;

        while i < bytes.len() {
            // First matching rule in policy order wins at this position.
            let mut matched: Option<(usize, usize)> = None; // (rule index, match length)
            for (idx, rule) in self.rules.iter().enumerate() {
                match rule {
                    RedactionRule::Literal { token, .. } => {
                        if input[i..].starts_with(token.as_str()) {
                            matched = Some((idx, token.len()));
                            break;
                        }
                    }
                    RedactionRule::HexNonce { .. } => {
                        // Fire only at the *start* of a maximal hex run that
                        // is at least 32 chars long.
                        let run_start = i == 0 || !bytes[i - 1].is_ascii_hexdigit();
                        if run_start {
                            let mut end = i;
                            while end < bytes.len() && bytes[end].is_ascii_hexdigit() {
                                end += 1;
                            }
                            if end - i >= 32 {
                                matched = Some((idx, end - i));
                                break;
                            }
                        }
                        // Otherwise no rule matched here; fall through to
                        // single-char emission below.
                    }
                }
            }

            match matched {
                Some((idx, len)) => {
                    out.push_str(self.rules[idx].placeholder());
                    replacements += 1;
                    if !rules_fired.contains(&idx) {
                        rules_fired.push(idx);
                    }
                    i += len;
                }
                None => {
                    // Emit one UTF-8 char and advance by its width (i is
                    // always a char boundary: matches are whole ASCII runs
                    // or whole UTF-8 chars).
                    let c = input[i..].chars().next().expect("i is a char boundary");
                    out.push(c);
                    i += c.len_utf8();
                }
            }
        }

        Redacted {
            text: out,
            changed: replacements > 0,
            replacements,
            rules_fired,
        }
    }

    /// Redact a log entry: returns a new entry whose `message` is rewritten
    /// and whose `redacted` flag records the change (value semantics — the
    /// input entry is untouched).
    pub fn redact_entry(&self, entry: &LogEntry) -> LogEntry {
        let out = self.apply(&entry.message);
        LogEntry {
            message: out.text,
            redacted: entry.redacted || out.changed,
            ..entry.clone()
        }
    }
}

#[cfg(test)]
mod tests {
    use alloc::{string::ToString, vec};

    use super::*;
    use crate::level::LogLevel;

    fn policy(rules: Vec<RedactionRule>) -> RedactionPolicy {
        RedactionPolicy::new(rules).expect("valid test policy")
    }

    #[test]
    fn literal_rejects_empty_and_whitespace_tokens() {
        assert!(RedactionPolicy::new(vec![RedactionRule::literal("")]).is_err());
        assert!(RedactionPolicy::new(vec![RedactionRule::literal("   ")]).is_err());
        assert!(RedactionPolicy::new(vec![]).is_ok());
    }

    #[test]
    fn literal_replaces_whole_and_embedded_occurrences() {
        let p = policy(vec![RedactionRule::literal("s3cr3t")]);
        // Whole token.
        let r = p.apply("token=s3cr3t");
        assert_eq!(r.text, "token=<redacted>");
        assert!(r.changed);
        // Embedded / partial match inside a longer word.
        let r = p.apply("xxs3cr3tyy and s3cr3t s3cr3t");
        assert_eq!(r.text, "xx<redacted>yy and <redacted> <redacted>");
        assert_eq!(r.replacements, 3);
    }

    #[test]
    fn literal_custom_placeholder_and_no_match_leaves_text_untouched() {
        let p = policy(vec![RedactionRule::literal_with("abc", "[K]")]);
        let r = p.apply("nothing here");
        assert_eq!(r.text, "nothing here");
        assert!(!r.changed);
        assert_eq!(r.replacements, 0);
        assert!(r.rules_fired.is_empty());
        let r = p.apply("abc-abc");
        assert_eq!(r.text, "[K]-[K]");
    }

    #[test]
    fn nonce_hygiene_replaces_32_hex_runs_only() {
        let p = RedactionPolicy::nonce_hygiene();
        // Exactly the worker nonce shape: 16 bytes → 32 hex chars.
        let nonce = "0123456789abcdef0123456789abcdef";
        let r = p.apply(&format!("worker pid 42 nonce={nonce} done"));
        assert_eq!(r.text, "worker pid 42 nonce=<redacted-nonce> done");
        // 31 hex chars: too short, untouched.
        let short = "0123456789abcdef0123456789abcde"; // 31
        assert_eq!(short.len(), 31);
        let r = p.apply(short);
        assert!(!r.changed);
        // 33 hex chars: one maximal run, replaced wholesale.
        let long = format!("{nonce}f");
        let r = p.apply(&long);
        assert_eq!(r.text, "<redacted-nonce>");
        assert_eq!(r.replacements, 1);
    }

    #[test]
    fn nonce_runs_are_maximal_not_suffix_matched() {
        let p = RedactionPolicy::nonce_hygiene();
        // A 32-hex run embedded between non-hex chars: the run itself is
        // replaced (it is still nonce material in a diagnostic).
        let nonce = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let r = p.apply(&format!("z{nonce}z"));
        assert_eq!(r.text, "z<redacted-nonce>z");
        // Two adjacent 32-hex runs form one 64-char maximal run: replaced
        // as a single span, not two.
        let r = p.apply(&format!("{nonce}{nonce}"));
        assert_eq!(r.text, "<redacted-nonce>");
        assert_eq!(r.replacements, 1);
    }

    #[test]
    fn rules_apply_in_policy_order_first_match_wins() {
        let p = policy(vec![
            RedactionRule::literal_with("deadbeef", "[E]"),
            RedactionRule::hex_nonce(),
        ]);
        // "deadbeef" is shorter than 32 hex chars: the literal rule fires.
        let r = p.apply("deadbeef");
        assert_eq!(r.text, "[E]");
        // A 32-hex nonce starting with deadbeef: the literal matches the
        // prefix first (policy order); the residual 24 hex chars contain no
        // further "deadbeef" and are too short for the nonce rule.
        let nonce = "deadbeef0123456789abcdef01234567";
        assert_eq!(nonce.len(), 32);
        let r = p.apply(nonce);
        assert_eq!(r.text, "[E]0123456789abcdef01234567");
    }

    #[test]
    fn placeholders_are_never_re_matched_by_later_rules() {
        // Token equals the default placeholder: a single pass must not loop
        // or double-replace.
        let p = policy(vec![RedactionRule::literal("<redacted>")]);
        let r = p.apply("<redacted>");
        assert_eq!(r.text, "<redacted>");
        assert_eq!(r.replacements, 1);
    }

    #[test]
    fn rules_fired_records_indices_once() {
        let p = policy(vec![
            RedactionRule::literal_with("aaa", "[A]"),
            RedactionRule::literal_with("bbb", "[B]"),
        ]);
        let r = p.apply("aaa bbb aaa");
        assert_eq!(r.rules_fired, vec![0, 1]);
        assert_eq!(r.replacements, 3);
    }

    #[test]
    fn redact_entry_sets_flag_and_preserves_attribution() {
        let p = policy(vec![RedactionRule::literal("hunter2")]);
        let entry = LogEntry::new(7, LogLevel::Info, "egress-proxy", "auth hunter2 ok").with_vm_id("v9");
        let out = p.redact_entry(&entry);
        assert!(out.redacted);
        assert_eq!(out.message, "auth <redacted> ok");
        assert_eq!(out.subsystem, "egress-proxy");
        assert_eq!(out.vm_id, Some("v9".to_string()));
        // Already-redacted entries keep the flag even with no new match.
        let pre = entry.clone().with_redacted();
        assert!(p.redact_entry(&pre).redacted);
        // Original entry untouched (value semantics).
        assert!(!entry.redacted);
        assert_eq!(entry.message, "auth hunter2 ok");
    }

    #[test]
    fn unicode_messages_advance_by_char_width() {
        let p = policy(vec![RedactionRule::literal("héllo")]);
        let r = p.apply("héllo wörld");
        assert_eq!(r.text, "<redacted> wörld");
        let r = p.apply("öé");
        assert_eq!(r.text, "öé");
        assert!(!r.changed);
    }
}