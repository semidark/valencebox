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
//! Measuring is amortized O(1) per fed byte (M-10): the UTF-16 unit count
//! accumulates the per-chunk lossy decode exactly like the oracle's JS
//! string append, and the newline scan only ever looks at freshly appended
//! bytes (a `\n` byte is its own ASCII character in every UTF-8 sequence,
//! so the first newline never moves once present).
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
    s.chars().map(|c| if u32::from(c) > 0xFFFF { 2 } else { 1 }).sum()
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
    /// Cumulative UTF-16 units of the **per-chunk** lossy decodes, the
    /// oracle's exact accumulation (`buf += decode(chunk)`; M-10 keeps the
    /// bookkeeping O(1) per chunk instead of re-measuring the whole buffer
    /// on every feed). A codepoint split across a chunk boundary counts as
    /// its replacement chars and is never retroactively fixed when the
    /// continuation bytes arrive — exactly like JS string appends.
    utf16_units: usize,
    /// How many leading bytes have already been scanned for a newline.
    /// Appending can only extend the search window (a `\n` byte is never
    /// part of a multi-byte UTF-8 sequence, so the raw-byte scan matches
    /// the oracle's string search); this turns the O(N²) rescan into an
    /// amortized O(1) per byte.
    scanned: usize,
    /// Latched once a line (or a too-large failure) has been produced; the
    /// oracle's `handled` flag ignores everything after the first outcome.
    handled: bool,
}

impl LineDecoder {
    pub fn new() -> Self {
        Self {
            buf: Vec::new(),
            utf16_units: 0,
            scanned: 0,
            handled: false,
        }
    }

    /// Feed received bytes. Returns [`Feed::Partial`] until a newline
    /// arrives, then [`Feed::Line`] exactly once; further feeds keep
    /// reporting the latched outcome (`Partial` after a line, `TooLarge`
    /// after an overrun) and never grow the buffer.
    pub fn feed(&mut self, bytes: &[u8]) -> Feed {
        if self.handled {
            return Feed::Partial;
        }
        // Cap check first, exactly like the oracle (`buf.length > cap` on
        // the accumulated string, before `indexOf("\n")`). The units are
        // accumulated per chunk (M-10: amortized; see the field docs).
        self.utf16_units = self
            .utf16_units
            .saturating_add(utf16_len(&String::from_utf8_lossy(bytes)));
        if self.utf16_units > MAX_REQUEST_LINE {
            self.handled = true;
            return Feed::TooLarge;
        }
        self.buf.extend_from_slice(bytes);
        // Only freshly appended bytes can contain the first newline; the
        // preceding region was already scanned without finding one (had it
        // contained `\n`, the earlier feed would have latched a line).
        if let Some(rel) = self.buf[self.scanned..].iter().position(|&b| b == b'\n') {
            let nl = self.scanned + rel;
            self.handled = true;
            let line = str::from_utf8(&self.buf[..nl])
                .map(str::to_string)
                .unwrap_or_else(|_| String::from_utf8_lossy(&self.buf[..nl]).into_owned());
            return Feed::Line(line);
        }
        self.scanned = self.buf.len();
        Feed::Partial
    }
}

impl Default for LineDecoder {
    fn default() -> Self {
        Self::new()
    }
}