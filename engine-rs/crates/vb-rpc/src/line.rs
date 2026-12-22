//! NDJSON line decoder with the TS oracle's UTF-16-unit line cap.
//!
//! `mux-rpc.ts` accumulates the request into a JS string and fails the
//! stream once `buf.length > MAX_REQUEST_LINE`. JS string length counts
//! UTF-16 code units, so the cap is *not* a byte cap: one emoji (U+1F600)
//! counts as 2. This decoder buffers raw bytes, measures the decoded
//! content in UTF-16 code units, and mirrors the oracle's ordering:
//! the cap is checked **before** scanning for the newline, so a buffer
//! over the cap fails even if a newline eventually arrives.
//!
//! One RPC stream carries exactly one request line (write + half-close,
//! single response line); after a line is emitted the decoder is spent,
//! mirroring the oracle's `handled` latch.

use std::str;

/// Cap on a single request/response line, in UTF-16 code units
/// (`MAX_REQUEST_LINE = 1024 * 1024` in the TS oracle).
pub const MAX_REQUEST_LINE: usize = 1024 * 1024;

/// Length of `s` in UTF-16 code units (JS `String.prototype.length`).
pub fn utf16_len(s: &str) -> usize {
    s.chars().map(|c| u32::from(c) > 0xFFFF) .sum::<usize>() + s.chars().count()
}

/// What [`LineDecoder::feed`] produced for the fed bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Feed {
    /// No newline yet; keep buffering.
    Partial,
    /// A complete line (without its trailing `\n`). Bytes before the first
    /// newline, decoded lossily (the oracle decodes each chunk as UTF-8
    /// before appending). The decoder is now spent.
    Line(String),
    /// Buffered content exceeds [`MAX_REQUEST_LINE`] UTF-16 code units.
    /// Mirrors the oracle's `stream.destroy(new Error("rpc request too large"))`.
    TooLarge,
}

pub struct LineDecoder {
    buf: Vec<u8>,
    /// Latched once a line (or a too-large failure) has been produced; the
    /// oracle's `handled` flag ignores everything after the first outcome.
    handled: bool,
}

impl LineDecoder {
    pub fn new() -> Self {
        Self { buf: Vec::new(), handled: false }
    }

    /// Feed received bytes. Returns [`Feed::Partial`] until a newline
    /// arrives, then [`Feed::Line`] exactly once; further feeds keep
    /// reporting the latched outcome (`Partial` after a line, `TooLarge`
    /// after an overrun) and never grow the buffer.
    pub fn feed(&mut self, bytes: &[u8]) -> Feed {
        if self.handled {
            return Feed::Partial;
        }
        self.buf.extend_from_slice(bytes);
        // Cap check first, exactly like the oracle (`buf.length > cap` on
        // the accumulated string, before `indexOf("\n")`). Measuring the
        // lossy decode of the whole buffer keeps the semantics chunk-order
        // independent and deterministic.
        let decoded = String::from_utf8_lossy(&self.buf);
        if utf16_len(&decoded) > MAX_REQUEST_LINE {
            self.handled = true;
            return Feed::TooLarge;
        }
        if let Some(nl) = self.buf.iter().position(|&b| b == b'\n') {
            self.handled = true;
            let line = str::from_utf8(&self.buf[..nl])
                .map(str::to_string)
                .unwrap_or_else(|_| String::from_utf8_lossy(&self.buf[..nl]).into_owned());
            return Feed::Line(line);
        }
        Feed::Partial
    }
}

impl Default for LineDecoder {
    fn default() -> Self {
        Self::new()
    }
}