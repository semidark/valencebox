//! JSON syntax-error position scanner.
//!
//! The oracle surfaces V8's `SyntaxError` position (`… in JSON at position N`)
//! because "the user needs the exact spot in the file, not just 'invalid
//! JSON'" (`sandbox/src/config.ts:482-485`). The [`vb_model`] parser used here
//! has no offsets, so this module walks the *same grammar* (mirroring
//! `vb-model`'s `json.rs` parser rule-for-rule) while tracking a byte offset,
//! returning the offset of the first grammar violation.
//!
//! Documented divergences from V8:
//!   - V8 only includes "at position N" for *some* error classes (e.g. its
//!     "Unexpected token 'x'" errors carry no position in Node 24); this
//!     scanner reports a position for every violation. The oracle's loader
//!     extracts the position with `/position (\d+)/` if present, so the
//!     observable contract — a position when one is known — is preserved as a
//!     superset.
//!   - V8 positions are UTF-16 code-unit offsets; this scanner reports UTF-8
//!     byte offsets. They coincide for ASCII input (the realistic case for
//!     config files); non-ASCII inputs before the error may differ.
//!   - The error *detail text* comes from `vb_model::json::Error` (mapped to
//!     messages in `load.rs`), not V8's wording.

/// Walk `input` with the `vb-model` JSON grammar and return the byte offset of
/// the first violation, or `None` if the whole document is grammatical (in
/// which case the caller should not have gotten a parse error at all — treat
/// as "no position known").
pub fn json_error_offset(input: &str) -> Option<usize> {
    let b = input.as_bytes();
    let mut p = Scanner { b, i: 0 };
    match p.value() {
        Ok(()) => {
            p.ws();
            if p.i != p.b.len() {
                // TrailingInput: position at the first offending byte.
                Some(p.i)
            } else {
                None
            }
        }
        Err(pos) => Some(pos),
    }
}

struct Scanner<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> Scanner<'a> {
    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }

    fn ws(&mut self) {
        while matches!(self.peek(), Some(b' ') | Some(b'\t') | Some(b'\n') | Some(b'\r')) {
            self.i += 1;
        }
    }

    /// Returns `Ok(())` on a complete value, `Err(offset)` at the first
    /// violating byte.
    fn value(&mut self) -> Result<(), usize> {
        self.ws();
        match self.peek() {
            None => Err(self.i),
            Some(b'{') => self.object(),
            Some(b'[') => self.array(),
            Some(b'"') => self.string(),
            Some(b't') => self.literal(b"true"),
            Some(b'f') => self.literal(b"false"),
            Some(b'n') => self.literal(b"null"),
            Some(c) if c == b'-' || c.is_ascii_digit() => self.number(),
            Some(_) => Err(self.i),
        }
    }

    fn literal(&mut self, lit: &[u8]) -> Result<(), usize> {
        let at = self.i;
        if self.b[self.i..].len() >= lit.len() && &self.b[at..at + lit.len()] == lit {
            self.i += lit.len();
            Ok(())
        } else {
            Err(at)
        }
    }

    fn object(&mut self) -> Result<(), usize> {
        self.i += 1; // consume '{'
        self.ws();
        if self.peek() == Some(b'}') {
            self.i += 1;
            return Ok(());
        }
        loop {
            self.ws();
            if self.peek() != Some(b'"') {
                return Err(self.i);
            }
            self.string()?;
            self.ws();
            if self.peek() != Some(b':') {
                return Err(self.i);
            }
            self.i += 1;
            self.value()?;
            self.ws();
            match self.peek() {
                Some(b',') => self.i += 1,
                Some(b'}') => {
                    self.i += 1;
                    return Ok(());
                }
                _ => return Err(self.i),
            }
        }
    }

    fn array(&mut self) -> Result<(), usize> {
        self.i += 1; // consume '['
        self.ws();
        if self.peek() == Some(b']') {
            self.i += 1;
            return Ok(());
        }
        loop {
            self.value()?;
            self.ws();
            match self.peek() {
                Some(b',') => self.i += 1,
                Some(b']') => {
                    self.i += 1;
                    return Ok(());
                }
                _ => return Err(self.i),
            }
        }
    }

    /// Parse a string starting at the opening `"` (caller guarantees it).
    fn string(&mut self) -> Result<(), usize> {
        self.i += 1; // consume opening quote
        loop {
            match self.peek() {
                None => return Err(self.i),
                Some(b'"') => {
                    self.i += 1;
                    return Ok(());
                }
                Some(b'\\') => {
                    self.i += 1;
                    self.escape()?;
                }
                Some(b) if b < 0x20 => return Err(self.i),
                Some(_) => {
                    // Skip one UTF-8 scalar (input is a valid &str).
                    let len = utf8_lead_len(self.peek().unwrap());
                    self.i += len;
                }
            }
        }
    }

    fn escape(&mut self) -> Result<(), usize> {
        match self.peek() {
            None => Err(self.i),
            Some(b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't') => {
                self.i += 1;
                Ok(())
            }
            Some(b'u') => {
                self.i += 1;
                let cp = self.hex4()?;
                // High surrogate: a following \uXXXX low surrogate is required
                // (matches vb-model; lone/unpaired surrogates are errors).
                if (0xD800..=0xDBFF).contains(&cp) {
                    let save = self.i;
                    if self.low_surrogate().is_none() {
                        self.i = save;
                        return Err(save);
                    }
                } else if (0xDC00..=0xDFFF).contains(&cp) {
                    return Err(self.i);
                }
                Ok(())
            }
            Some(_) => Err(self.i),
        }
    }

    fn hex4(&mut self) -> Result<u16, usize> {
        let mut v: u16 = 0;
        for _ in 0..4 {
            let c = match self.peek() {
                Some(c) => c,
                None => return Err(self.i),
            };
            let d = match c {
                b'0'..=b'9' => c - b'0',
                b'a'..=b'f' => c - b'a' + 10,
                b'A'..=b'F' => c - b'A' + 10,
                _ => return Err(self.i),
            };
            v = (v << 4) | (d as u16);
            self.i += 1;
        }
        Ok(v)
    }

    fn low_surrogate(&mut self) -> Option<()> {
        if self.peek()? != b'\\' {
            return None;
        }
        self.i += 1;
        if self.peek()? != b'u' {
            return None;
        }
        self.i += 1;
        let code = self.hex4().ok()?;
        if (0xDC00..=0xDFFF).contains(&code) {
            Some(())
        } else {
            None
        }
    }

    fn number(&mut self) -> Result<(), usize> {
        if self.peek() == Some(b'-') {
            self.i += 1;
        }
        match self.peek() {
            Some(b'0') => self.i += 1,
            Some(c) if (b'1'..=b'9').contains(&c) => {
                while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                    self.i += 1;
                }
            }
            _ => return Err(self.i),
        }
        if self.peek() == Some(b'.') {
            self.i += 1;
            if !self.peek().is_some_and(|c| c.is_ascii_digit()) {
                return Err(self.i);
            }
            while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                self.i += 1;
            }
        }
        if matches!(self.peek(), Some(b'e') | Some(b'E')) {
            self.i += 1;
            if matches!(self.peek(), Some(b'+') | Some(b'-')) {
                self.i += 1;
            }
            if !self.peek().is_some_and(|c| c.is_ascii_digit()) {
                return Err(self.i);
            }
            while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                self.i += 1;
            }
        }
        Ok(())
    }
}

fn utf8_lead_len(lead: u8) -> usize {
    match lead {
        0x00..=0x7F => 1,
        0xC2..=0xDF => 2,
        0xE0..=0xEF => 3,
        _ => 4,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corpus_case_trailing_space_position_is_len() {
        // docs/rewrite/m0-corpus.md cfg-invalid-json shape: unclosed object
        // with trailing whitespace. V8 (Node 24) reports position 37 = len.
        let input = "{ \"egress\": {\"policy\": \"allowlist\" } ";
        assert_eq!(json_error_offset(input), Some(37));
    }

    #[test]
    fn positions_for_common_violations() {
        assert_eq!(json_error_offset("{"), Some(1));
        assert_eq!(json_error_offset("[1,]"), Some(3));
        assert_eq!(json_error_offset("{\"a\" 1}"), Some(5));
        // V8 reports "Unexpected token '}'" with NO position for this class;
        // the scanner reports the malformed literal's start offset (documented
        // superset — see module docs).
        assert_eq!(json_error_offset("{\"a\": tru}"), Some(6));
        assert_eq!(json_error_offset("{} x"), Some(3));
        // V8: "Expected double-quoted property name in JSON at position 8".
        assert_eq!(json_error_offset("{\"a\": 1,}"), Some(8));
        assert_eq!(json_error_offset("\"unterminated"), Some(13));
        // V8: "Bad escaped character in JSON at position 5".
        assert_eq!(json_error_offset("\"bad\\escape\""), Some(5));
        assert_eq!(json_error_offset("01"), Some(1));
        assert_eq!(json_error_offset("-"), Some(1));
        assert_eq!(json_error_offset("1."), Some(2));
    }

    #[test]
    fn valid_documents_have_no_error() {
        assert_eq!(json_error_offset("{}"), None);
        assert_eq!(json_error_offset("  {\"a\": [1, 2.5, null, true]}  "), None);
        assert_eq!(json_error_offset("\"\\uD83D\\uDE00\""), None);
    }

    #[test]
    fn unpaired_surrogate_is_an_error() {
        // vb-model rejects lone surrogates (V8 accepts them — documented
        // divergence); the scanner must agree. Position 7 is where the
        // required low-surrogate escape is missing (right after \uD83D).
        assert!(json_error_offset("\"\\uD83D\"").is_some());
        assert_eq!(json_error_offset("\"\\uD83D\""), Some(7));
        assert!(json_error_offset("\"\\uDE00\"").is_some());
    }
}