// Line discipline: CR/LF framing, partial-line buffering, bounded line width
// with an explicit overflow policy, and EOF flush semantics.
//
// The TS oracles do no line buffering (main.ts forwards raw chunks to the
// renderer's terminal emulator), so this is new pure-model territory per
// ARCHITECTURE.md §5 ("explicit size ... limits" for serial/log storage).
// Framing rules (pinned by tests):
//   - `\n` terminates a line; a preceding `\r` is the CRLF pair and is
//     stripped from the line content.
//   - A lone `\r` (not followed by `\n`) is line *content*, not a terminator:
//     progress-style output (`50%\r75%\r`) stays on one line. A `\r` at the
//     end of a chunk is buffered until the next byte disambiguates it.
//   - A line reaching `max_line_bytes` without a terminator triggers the
//     configured policy *before* the next content byte is appended:
//     `Drop` discards the partial line (observable as `LineOutcome::
//     Overflow`), `ForceSplit` emits it as a line and starts a new one.
//   - EOF (`finish`) flushes a non-empty partial line (stripping one
//     trailing `\r`) and nothing else; an empty buffer emits no line.
//
// Bytes, not `String`: guest serial output is untrusted bytes and may be
// invalid UTF-8 (RS-06 — never panic on untrusted input). Consumers decode.

use alloc::vec;
use alloc::vec::Vec;

use crate::config::LineConfig;
use crate::config::LineOverflow;

/// The result of feeding bytes (or of an EOF flush) to a [`LineDiscipline`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LineOutcome {
    /// A complete framed line (terminator consumed, CRLF normalized).
    /// `seq` is a monotonic per-discipline line number (attribution,
    /// ARCHITECTURE.md §5).
    Line { seq: u64, bytes: Vec<u8> },
    /// A partial line reached `max_line_bytes` under the [`LineOverflow::Drop`]
    /// policy and was discarded; `dropped_bytes` is the discarded width.
    Overflow { dropped_bytes: usize },
}

/// Incremental console line framer with a bounded pending buffer.
///
/// One discipline per serial console; the adapter owns the feed cadence.
#[derive(Clone, Debug)]
pub struct LineDiscipline {
    config: LineConfig,
    /// Pending partial line; bounded by `max_line_bytes` plus at most one
    /// transient `\r` awaiting `\n` disambiguation.
    buf: Vec<u8>,
    next_seq: u64,
    overflow_count: u64,
}

impl LineDiscipline {
    /// Create a discipline with the given width/overflow config.
    pub fn new(config: LineConfig) -> Self {
        Self {
            config,
            buf: Vec::new(),
            next_seq: 0,
            overflow_count: 0,
        }
    }

    /// The configured width cap and overflow policy.
    pub fn config(&self) -> &LineConfig {
        &self.config
    }

    /// Feed guest serial bytes; returns the lines completed by this feed
    /// (in order). Incomplete input is buffered until a `\n`, the width
    /// policy fires, or [`LineDiscipline::finish`] flushes it.
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<LineOutcome> {
        let mut outcomes = Vec::new();
        for &b in bytes {
            if b == b'\n' {
                outcomes.push(self.emit_line());
                continue;
            }
            if self.buf.len() >= self.config.max_line_bytes {
                match self.config.overflow {
                    LineOverflow::Drop => {
                        let dropped = core::mem::take(&mut self.buf).len();
                        self.overflow_count += 1;
                        outcomes.push(LineOutcome::Overflow { dropped_bytes: dropped });
                    }
                    LineOverflow::ForceSplit => {
                        let bytes = core::mem::take(&mut self.buf);
                        let seq = self.next_seq;
                        self.next_seq += 1;
                        outcomes.push(LineOutcome::Line { seq, bytes });
                    }
                }
            }
            self.buf.push(b);
        }
        outcomes
    }

    /// EOF: flush a non-empty partial line (one trailing `\r` stripped) and
    /// return it. Call once when the guest stream ends; afterwards the
    /// discipline is empty and further calls yield nothing.
    pub fn finish(&mut self) -> Vec<LineOutcome> {
        if self.buf.is_empty() {
            return Vec::new();
        }
        vec![self.emit_line()]
    }

    /// Monotonic lines emitted so far (attribution counter).
    pub fn lines_emitted(&self) -> u64 {
        self.next_seq
    }

    /// Number of width-overflow drops so far (attribution counter).
    pub fn overflow_count(&self) -> u64 {
        self.overflow_count
    }

    /// Bytes currently held in the partial-line buffer (bound check for
    /// consumers: `<= max_line_bytes + 1`).
    pub fn pending_len(&self) -> usize {
        self.buf.len()
    }

    /// Take the pending buffer as a line, stripping one trailing `\r`
    /// (CRLF normalization; also applied to the EOF flush, where a trailing
    /// `\r` is almost certainly a lost-CRLF artifact).
    fn emit_line(&mut self) -> LineOutcome {
        let mut bytes = core::mem::take(&mut self.buf);
        if bytes.last() == Some(&b'\r') {
            bytes.pop();
        }
        let seq = self.next_seq;
        self.next_seq += 1;
        LineOutcome::Line { seq, bytes }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(max: usize, overflow: LineOverflow) -> LineConfig {
        LineConfig { max_line_bytes: max, overflow }
    }

    fn lines(outcomes: &[LineOutcome]) -> Vec<Vec<u8>> {
        outcomes
            .iter()
            .map(|o| match o {
                LineOutcome::Line { bytes, .. } => bytes.clone(),
                other => panic!("expected Line, got {other:?}"),
            })
            .collect()
    }

    #[test]
    fn lf_framing() {
        let mut d = LineDiscipline::new(cfg(64, LineOverflow::Drop));
        assert_eq!(lines(&d.feed(b"hello\n")), vec![b"hello".to_vec()]);
        assert_eq!(lines(&d.feed(b"world\n")), vec![b"world".to_vec()]);
    }

    #[test]
    fn crlf_strips_the_cr() {
        let mut d = LineDiscipline::new(cfg(64, LineOverflow::Drop));
        assert_eq!(lines(&d.feed(b"hello\r\n")), vec![b"hello".to_vec()]);
    }

    #[test]
    fn cr_at_chunk_end_buffers_until_disambiguated() {
        // Split write: the `\r` must not commit the line before the `\n`
        // proves it was CRLF (otherwise a stray empty line would follow).
        let mut d = LineDiscipline::new(cfg(64, LineOverflow::Drop));
        assert!(d.feed(b"abc\r").is_empty());
        assert_eq!(lines(&d.feed(b"\n")), vec![b"abc".to_vec()]);
    }

    #[test]
    fn cr_then_other_byte_is_content() {
        let mut d = LineDiscipline::new(cfg(64, LineOverflow::Drop));
        assert!(d.feed(b"abc\r").is_empty());
        assert_eq!(lines(&d.feed(b"x\n")), vec![b"abc\rx".to_vec()]);
    }

    #[test]
    fn partial_line_across_split_writes() {
        let mut d = LineDiscipline::new(cfg(64, LineOverflow::Drop));
        assert!(d.feed(b"hel").is_empty());
        assert!(d.feed(b"lo\r").is_empty());
        assert!(d.feed(b" wo").is_empty());
        // The mid-stream lone `\r` (followed by content, not `\n`) is part of
        // the line, not a terminator.
        assert_eq!(lines(&d.feed(b"rld\n")), vec![b"hello\r world".to_vec()]);
    }

    #[test]
    fn lone_cr_stays_on_one_line() {
        // Progress-style output: `\r` without `\n` is content.
        let mut d = LineDiscipline::new(cfg(64, LineOverflow::Drop));
        assert_eq!(lines(&d.feed(b"50%\r75%\r100%\n")), vec![b"50%\r75%\r100%".to_vec()]);
    }

    #[test]
    fn empty_lines_are_preserved() {
        let mut d = LineDiscipline::new(cfg(64, LineOverflow::Drop));
        assert_eq!(lines(&d.feed(b"a\n\nb\n")), vec![b"a".to_vec(), Vec::new(), b"b".to_vec()]);
    }

    #[test]
    fn width_overflow_drop() {
        let mut d = LineDiscipline::new(cfg(4, LineOverflow::Drop));
        let out = d.feed(b"abcdefg\n");
        assert_eq!(
            out,
            vec![
                LineOutcome::Overflow { dropped_bytes: 4 },
                LineOutcome::Line { seq: 0, bytes: b"efg".to_vec() },
            ]
        );
        assert_eq!(d.overflow_count(), 1);
    }

    #[test]
    fn width_overflow_force_split() {
        let mut d = LineDiscipline::new(cfg(4, LineOverflow::ForceSplit));
        let out = d.feed(b"abcdef\n");
        assert_eq!(
            out,
            vec![
                LineOutcome::Line { seq: 0, bytes: b"abcd".to_vec() },
                LineOutcome::Line { seq: 1, bytes: b"ef".to_vec() },
            ]
        );
        assert_eq!(d.overflow_count(), 0);
    }

    #[test]
    fn width_exactly_max_terminated_is_not_an_overflow() {
        let mut d = LineDiscipline::new(cfg(4, LineOverflow::Drop));
        assert_eq!(lines(&d.feed(b"abcd\n")), vec![b"abcd".to_vec()]);
    }

    #[test]
    fn eof_flushes_partial_line() {
        let mut d = LineDiscipline::new(cfg(64, LineOverflow::Drop));
        assert!(d.feed(b"partial").is_empty());
        assert_eq!(lines(&d.finish()), vec![b"partial".to_vec()]);
    }

    #[test]
    fn eof_strips_one_trailing_cr() {
        let mut d = LineDiscipline::new(cfg(64, LineOverflow::Drop));
        assert!(d.feed(b"x\r").is_empty());
        assert_eq!(lines(&d.finish()), vec![b"x".to_vec()]);
    }

    #[test]
    fn eof_with_empty_buffer_emits_no_line() {
        let mut d = LineDiscipline::new(cfg(64, LineOverflow::Drop));
        assert!(!d.feed(b"done\n").is_empty());
        assert!(d.finish().is_empty());
    }

    #[test]
    fn seq_is_monotonic_and_counters_track() {
        let mut d = LineDiscipline::new(cfg(4, LineOverflow::Drop));
        let out = d.feed(b"ab\ncdefg\nh");
        let seqs: Vec<u64> = out
            .iter()
            .filter_map(|o| match o {
                LineOutcome::Line { seq, .. } => Some(*seq),
                LineOutcome::Overflow { .. } => None,
            })
            .collect();
        assert_eq!(seqs, vec![0, 1]);
        assert_eq!(d.lines_emitted(), 2);
        assert_eq!(d.finish(), vec![LineOutcome::Line { seq: 2, bytes: b"h".to_vec() }]);
        assert_eq!(d.pending_len(), 0);
    }

    #[test]
    fn pending_buffer_stays_bounded_under_runaway_input() {
        let mut d = LineDiscipline::new(cfg(16, LineOverflow::Drop));
        d.feed(&[b'x'; 1024]);
        assert!(d.pending_len() <= 16 + 1);
    }
}