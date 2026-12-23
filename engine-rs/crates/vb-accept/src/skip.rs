//! Skip-phrase recognition (PLAN.md §4: "Recognize actual skip phrases, not
//! only `SKIP:`") and zero-marker-success detection.
//!
//! The observed suite wordings from the PLAN.md §4 table are the default
//! patterns:
//!
//! - `SKIP:` — `test:multi-vm-isolation` prints `SKIP:` and returns 0 when
//!   Linux/KVM/assets/build prerequisites are missing.
//! - `SKIPPING` — `test:worker.integration` prints `SKIPPING worker
//!   integration tests` and exits 0 when staged `qemu-img` is missing.
//! - `SKIPPED` — generic uppercase skip wording other runners emit.
//! - `SKIP` — bare-word fallback so phrasings like `skip: ...` or
//!   `skipped (missing asset)` are still recognized.
//!
//! Matching is case-insensitive substring matching per output line. When
//! several patterns match one line (e.g. `SKIP` inside `SKIP:`), the
//! longest — most specific — pattern is recorded, so one line yields at
//! most one [`SkipHit`].
//!
//! The zero-marker case (exit 0 without any named scenario evidence) is
//! detected separately by [`SkipVerdict::classify`]: "A single checkmark is
//! not sufficient" (PLAN.md §4) and the fixture list requires tests to prove
//! rejection of zero-marker successes.

/// Default skip patterns, matched case-insensitively as substrings.
pub const DEFAULT_SKIP_PATTERNS: [&str; 4] = ["SKIP:", "SKIPPING", "SKIPPED", "SKIP"];

/// One recognized skip occurrence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkipHit {
    /// The pattern that matched (original casing from the pattern list).
    pub pattern: String,
    /// 1-based line number in the captured output.
    pub line: usize,
    /// The full matched line (trimmed).
    pub text: String,
}

/// Skip-phrase recognizer over captured suite output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkipRecognition {
    patterns: Vec<(String, String)>, // (original, lowercased)
}

impl Default for SkipRecognition {
    fn default() -> Self {
        Self::standard()
    }
}

impl SkipRecognition {
    /// Recognizer with the PLAN-observed default patterns.
    pub fn standard() -> Self {
        Self::with_patterns(DEFAULT_SKIP_PATTERNS)
    }

    /// Recognizer with an explicit pattern list (e.g. an approved suite
    /// manifest contributes additional wordings). Patterns are stored
    /// case-insensitively; the original casing is kept for provenance.
    pub fn with_patterns<I, S>(patterns: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        Self {
            patterns: patterns
                .into_iter()
                .map(|p| {
                    let original = p.as_ref().to_string();
                    let lowered = original.to_lowercase();
                    (original, lowered)
                })
                .collect(),
        }
    }

    /// Recognize every skip occurrence in captured output.
    ///
    /// Returns one [`SkipHit`] per matching line (longest matching pattern
    /// wins), in line order. Empty output yields no hits.
    pub fn recognize(&self, output: &str) -> Vec<SkipHit> {
        let mut hits = Vec::new();
        for (index, raw_line) in output.split('\n').enumerate() {
            let line = raw_line.trim_end_matches('\r');
            let lowered = line.to_lowercase();
            let mut best: Option<&(String, String)> = None;
            for candidate in &self.patterns {
                let matches = lowered.contains(candidate.1.as_str());
                let better = matches
                    && best.is_none_or(|current| candidate.1.len() > current.1.len());
                if better {
                    best = Some(candidate);
                }
            }
            if let Some((original, _)) = best {
                hits.push(SkipHit {
                    pattern: original.clone(),
                    line: index + 1,
                    text: line.trim().to_string(),
                });
            }
        }
        hits
    }

    /// Classify a run's output + exit status + evidence count into a verdict.
    ///
    /// Precedence: a recognized skip phrase wins over the zero-marker
    /// detection (the phrase explains the missing evidence); otherwise, exit
    /// status 0 with zero named scenario evidence is a zero-marker success.
    pub fn classify(
        &self,
        output: &str,
        exit_code: Option<i32>,
        evidence_count: usize,
    ) -> SkipVerdict {
        let hits = self.recognize(output);
        if !hits.is_empty() {
            return SkipVerdict::SkippedByPhrase { hits };
        }
        if exit_code == Some(0) && evidence_count == 0 {
            return SkipVerdict::ZeroMarkerSuccess;
        }
        SkipVerdict::NoSkip
    }
}

/// Outcome of skip classification for one run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkipVerdict {
    /// No skip phrase recognized; not a zero-marker success.
    NoSkip,
    /// At least one actual skip phrase was recognized (the suite skipped
    /// something and may still have exited 0 — exit status alone is not
    /// evidence for a required gate).
    SkippedByPhrase { hits: Vec<SkipHit> },
    /// The command exited 0 without producing any named scenario evidence.
    /// "A single checkmark is not sufficient": this must never PASS.
    ZeroMarkerSuccess,
}

impl SkipVerdict {
    /// Whether the verdict indicates a skip of some kind.
    pub fn skipped(self) -> bool {
        matches!(
            self,
            SkipVerdict::SkippedByPhrase { .. } | SkipVerdict::ZeroMarkerSuccess
        )
    }

    /// Recognized skip phrases, as `pattern: line: text` lines.
    pub fn hit_descriptions(&self) -> Vec<String> {
        match self {
            SkipVerdict::SkippedByPhrase { hits } => hits
                .iter()
                .map(|h| format!("{}:{}: {}", h.pattern, h.line, h.text))
                .collect(),
            SkipVerdict::ZeroMarkerSuccess => vec![
                "zero-marker success: exit 0 without any named scenario evidence".to_string(),
            ],
            SkipVerdict::NoSkip => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_skip_colon_wording() {
        let rec = SkipRecognition::standard();
        let hits = rec.recognize("SKIP: missing KVM capability for isolation suite");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].pattern, "SKIP:");
        assert_eq!(hits[0].line, 1);
    }

    #[test]
    fn recognizes_skipping_worker_wording() {
        let rec = SkipRecognition::standard();
        let hits = rec.recognize("SKIPPING worker integration tests");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].pattern, "SKIPPING");
    }

    #[test]
    fn recognizes_lowercase_and_generic_forms() {
        let rec = SkipRecognition::standard();
        assert!(rec.recognize("skip: staged qemu-img absent").iter().any(|h| h.pattern == "SKIP:"));
        assert!(rec.recognize("test guest-mux SKIPPED (guest executable absent)")
            .iter()
            .any(|h| h.pattern == "SKIPPED"));
        assert!(rec.recognize("skip (missing asset)").iter().any(|h| h.pattern == "SKIP"));
    }

    #[test]
    fn multiple_hits_in_one_output_are_all_recorded() {
        let rec = SkipRecognition::standard();
        let output = "ok\nSKIP: first\nSKIPPING second\n";
        let hits = rec.recognize(output);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].line, 2);
        assert_eq!(hits[1].line, 3);
    }

    #[test]
    fn clean_output_has_no_hits() {
        let rec = SkipRecognition::standard();
        assert!(rec.recognize("test result: ok. 12 passed; 0 failed\n").is_empty());
        assert!(rec.recognize("").is_empty());
    }

    #[test]
    fn classify_zero_marker_success() {
        let rec = SkipRecognition::standard();
        assert_eq!(
            rec.classify("test result: ok. 0 passed; 0 failed", Some(0), 0),
            SkipVerdict::ZeroMarkerSuccess
        );
    }

    #[test]
    fn classify_skip_phrase_beats_zero_marker() {
        let rec = SkipRecognition::standard();
        match rec.classify("SKIP: prerequisites missing", Some(0), 0) {
            SkipVerdict::SkippedByPhrase { hits } => assert_eq!(hits.len(), 1),
            other => panic!("expected SkippedByPhrase, got {other:?}"),
        }
    }

    #[test]
    fn classify_no_skip_when_evidence_present() {
        let rec = SkipRecognition::standard();
        assert_eq!(rec.classify("12 passed", Some(0), 3), SkipVerdict::NoSkip);
        // Nonzero exit with no evidence is not a zero-marker success;
        // decide() handles the nonzero exit as FAIL.
        assert_eq!(rec.classify("boom", Some(2), 0), SkipVerdict::NoSkip);
    }

    #[test]
    fn classify_missing_exit_code_is_not_zero_marker() {
        let rec = SkipRecognition::standard();
        assert_eq!(rec.classify("nothing", None, 0), SkipVerdict::NoSkip);
    }

    #[test]
    fn custom_patterns_extend_recognition() {
        let rec = SkipRecognition::with_patterns(["TODO-GATE", "not implemented"]);
        assert!(rec.recognize("TODO-GATE: boot matrix").iter().any(|h| h.pattern == "TODO-GATE"));
        assert!(rec.recognize("not implemented yet").iter().any(|h| h.pattern == "not implemented"));
        // Default patterns are gone once custom patterns are given.
        assert!(rec.recognize("SKIP: something").is_empty());
    }

    #[test]
    fn hit_descriptions_are_provenance_ready() {
        let rec = SkipRecognition::standard();
        let verdict = rec.classify("SKIPPING worker integration tests", Some(0), 0);
        let descriptions = verdict.hit_descriptions();
        assert_eq!(descriptions.len(), 1);
        assert!(descriptions[0].starts_with("SKIPPING:1:"));
    }
}
