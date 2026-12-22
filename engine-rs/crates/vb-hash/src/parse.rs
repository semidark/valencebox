//! Minimal JSON parser producing `Value`, with the few V8-tolerant behaviors
//! that the captured fixtures pin (docs/rewrite/hash-boundary.md §2.6, §4.3):
//!
//! - `1e999` parses to `+Infinity` (V8 `JSON.parse("1e999") === Infinity`;
//!   verified that Rust `str::parse::<f64>()` does the same on overflow) —
//!   the serializer then renders it as `null` (HASH-C12).
//! - `-0` / `-0e5` keep the sign bit (`-0.0`), rendered as `"0"` (HASH-C7d).
//! - `\ud800` style escapes keep lone surrogates as raw code units (HASH-C7c);
//!   a high surrogate immediately followed by `\uXXXX` with a low surrogate
//!   forms one supplementary code point.
//!
//! Everything else follows RFC 8259 strictly (fail-closed on malformed input,
//! mirroring the TS `JSON.parse` throw during fail-closed config load):
//! object keys must be strings, duplicate keys collapse last-wins, raw
//! control characters < 0x20 are invalid inside strings, numbers must match
//! the JSON number grammar (no leading zeros, no bare `.5`/`5.`).

use crate::jsstr::JsStr;
use crate::value::Value;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    pub message: String,
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for ParseError {}

/// Parse a JSON document (whitespace allowed around the root value).
pub fn parse(text: &str) -> Result<Value, ParseError> {
    let mut p = Parser {
        bytes: text.as_bytes(),
        pos: 0,
    };
    p.skip_ws();
    let v = p.parse_value()?;
    p.skip_ws();
    if p.pos != p.bytes.len() {
        return Err(p.err("trailing characters after JSON value"));
    }
    Ok(v)
}

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn err(&self, msg: &str) -> ParseError {
        ParseError {
            message: format!("{} at byte {}", msg, self.pos),
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn bump(&mut self) -> Option<u8> {
        let b = self.peek();
        if b.is_some() {
            self.pos += 1;
        }
        b
    }

    fn skip_ws(&mut self) {
        while let Some(b) = self.peek() {
            match b {
                b' ' | b'\t' | b'\n' | b'\r' => self.pos += 1,
                _ => break,
            }
        }
    }

    fn expect(&mut self, want: u8, what: &str) -> Result<(), ParseError> {
        if self.bump() == Some(want) {
            Ok(())
        } else {
            Err(self.err(&format!("expected {}", what)))
        }
    }

    fn parse_value(&mut self) -> Result<Value, ParseError> {
        match self.peek() {
            Some(b'{') => self.parse_object(),
            Some(b'[') => self.parse_array(),
            Some(b'"') => Ok(Value::Str(self.parse_string()?)),
            Some(b't') => {
                self.expect_word(b"true")?;
                Ok(Value::Bool(true))
            }
            Some(b'f') => {
                self.expect_word(b"false")?;
                Ok(Value::Bool(false))
            }
            Some(b'n') => {
                self.expect_word(b"null")?;
                Ok(Value::Null)
            }
            Some(b'-' | b'0'..=b'9') => self.parse_number(),
            Some(_) => Err(self.err("unexpected character")),
            None => Err(self.err("unexpected end of input")),
        }
    }

    fn expect_word(&mut self, word: &[u8]) -> Result<(), ParseError> {
        if self.bytes[self.pos..].starts_with(word) {
            self.pos += word.len();
            Ok(())
        } else {
            Err(self.err(&format!(
                "expected {}",
                std::str::from_utf8(word).unwrap_or("literal")
            )))
        }
    }

    fn parse_object(&mut self) -> Result<Value, ParseError> {
        self.expect(b'{', "'{'")?;
        let mut members: Vec<(JsStr, Value)> = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(Value::Object(members));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err(self.err("expected string key"));
            }
            let key = self.parse_string()?;
            self.skip_ws();
            self.expect(b':', "':'")?;
            self.skip_ws();
            let value = self.parse_value()?;
            // JS object semantics: a duplicate key keeps its first position
            // but the last value wins.
            if let Some(existing) = members
                .iter_mut()
                .find(|(k, _)| k.js_cmp(&key) == std::cmp::Ordering::Equal)
            {
                existing.1 = value;
            } else {
                members.push((key, value));
            }
            self.skip_ws();
            match self.bump() {
                Some(b',') => continue,
                Some(b'}') => return Ok(Value::Object(members)),
                _ => return Err(self.err("expected ',' or '}'")),
            }
        }
    }

    fn parse_array(&mut self) -> Result<Value, ParseError> {
        self.expect(b'[', "'['")?;
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(Value::Array(items));
        }
        loop {
            self.skip_ws();
            items.push(self.parse_value()?);
            self.skip_ws();
            match self.bump() {
                Some(b',') => continue,
                Some(b']') => return Ok(Value::Array(items)),
                _ => return Err(self.err("expected ',' or ']'")),
            }
        }
    }

    fn parse_string(&mut self) -> Result<JsStr, ParseError> {
        self.expect(b'"', "'\"'")?;
        let mut units: Vec<u16> = Vec::new();
        loop {
            let b = match self.bump() {
                Some(b) => b,
                None => return Err(self.err("unterminated string")),
            };
            match b {
                b'"' => return Ok(JsStr::from_utf16(&units)),
                b'\\' => {
                    let esc = match self.bump() {
                        Some(e) => e,
                        None => return Err(self.err("unterminated escape")),
                    };
                    match esc {
                        b'"' => units.push(0x22),
                        b'\\' => units.push(0x5C),
                        b'/' => units.push(0x2F),
                        b'b' => units.push(0x08),
                        b'f' => units.push(0x0C),
                        b'n' => units.push(0x0A),
                        b'r' => units.push(0x0D),
                        b't' => units.push(0x09),
                        b'u' => {
                            let u = self.parse_hex4()?;
                            // High surrogate immediately followed by \uXXXX:
                            // combine into a surrogate pair (V8 string-literal
                            // semantics).
                            if (0xD800..=0xDBFF).contains(&u)
                                && self.peek() == Some(b'\\')
                                && self.bytes.get(self.pos + 1) == Some(&b'u')
                            {
                                // Peek ahead: only consume if the second
                                // escape is actually a low surrogate.
                                let save = self.pos;
                                self.pos += 2; // past \u
                                if let Ok(lo) = self.parse_hex4() {
                                    if (0xDC00..=0xDFFF).contains(&lo) {
                                        units.push(u);
                                        units.push(lo);
                                        continue;
                                    }
                                }
                                self.pos = save;
                            }
                            units.push(u);
                        }
                        _ => return Err(self.err("invalid escape sequence")),
                    }
                }
                b if b < 0x20 => return Err(self.err("control character in string")),
                b if b < 0x80 => units.push(u16::from(b)),
                // Multi-byte UTF-8 sequences are decoded to code points.
                _ => {
                    let start = self.pos - 1;
                    let len = utf8_len(b).ok_or_else(|| self.err("invalid UTF-8 leading byte"))?;
                    if self.pos - 1 + len > self.bytes.len() {
                        return Err(self.err("truncated UTF-8 sequence"));
                    }
                    let seq = &self.bytes[start..start + len];
                    self.pos = start + len;
                    let cp = decode_utf8(seq).ok_or_else(|| self.err("invalid UTF-8 sequence"))?;
                    let mut buf = [0u16; 2];
                    push_utf16(cp, &mut buf, &mut units);
                }
            }
        }
    }

    fn parse_hex4(&mut self) -> Result<u16, ParseError> {
        let mut v: u16 = 0;
        for _ in 0..4 {
            let b = match self.bump() {
                Some(b) => b,
                None => return Err(self.err("truncated \\u escape")),
            };
            let d = match b {
                b'0'..=b'9' => b - b'0',
                b'a'..=b'f' => b - b'a' + 10,
                b'A'..=b'F' => b - b'A' + 10,
                _ => return Err(self.err("invalid hex digit in \\u escape")),
            };
            v = v.wrapping_mul(16).wrapping_add(u16::from(d));
        }
        Ok(v)
    }

    fn parse_number(&mut self) -> Result<Value, ParseError> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        // Integer part.
        match self.peek() {
            Some(b'0') => {
                self.pos += 1;
            }
            Some(b'1'..=b'9') => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return Err(self.err("invalid number")),
        }
        // Fraction.
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(self.err("invalid number: missing fraction digits"));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        // Exponent.
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(self.err("invalid number: missing exponent digits"));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        let text = std::str::from_utf8(&self.bytes[start..self.pos])
            .expect("ASCII digits are valid UTF-8");
        let negative = text.starts_with('-');
        let n: f64 = match text.parse() {
            Ok(n) => n,
            // Only reachable when the exponent overflows i32 — V8's JSON.parse
            // clamps instead: huge positive exponent -> +-Infinity, huge
            // negative exponent -> +-0.
            Err(_) => match mantissa_exponent_sign(text) {
                Some(-1) => 0.0,
                Some(1) => {
                    if negative {
                        f64::NEG_INFINITY
                    } else {
                        f64::INFINITY
                    }
                }
                _ => return Err(self.err("number out of range")),
            },
        };
        Ok(Value::Number(n))
    }
}

/// Direction of a *clamped* numeric result for an exponent that doesn't fit in
/// an `i32`: `Some(-1)` underflow to ±0, `Some(1)` overflow to ±Infinity,
/// `None` when the token is not exponent-form (should not happen for a
/// grammar-valid positive check).
fn mantissa_exponent_sign(text: &str) -> Option<i32> {
    let e = text.rfind(['e', 'E'])?;
    let exp = &text[e + 1..];
    let negative_exp = exp.strip_prefix('-').is_some();
    let digits = exp
        .strip_prefix('-')
        .or_else(|| exp.strip_prefix('+'))
        .unwrap_or(exp);
    match digits.parse::<i64>() {
        Ok(0) => Some(-1), // -0 exponent behaves like underflow for JSON.parse
        Ok(v) if v > 0 => Some(1),
        Ok(_) => Some(-1),
        // Exponent far larger than any i64: direction wins.
        Err(_) => {
            if negative_exp {
                Some(-1)
            } else {
                Some(1)
            }
        }
    }
}

fn utf8_len(b: u8) -> Option<usize> {
    match b {
        0xC0..=0xDF => Some(2),
        0xE0..=0xEF => Some(3),
        0xF0..=0xF7 => Some(4),
        _ => None,
    }
}

fn decode_utf8(seq: &[u8]) -> Option<u32> {
    let b0 = *seq.first()?;
    let cp = match seq.len() {
        2 => u32::from(b0 & 0x1F) << 6 | continuation(seq[1])?,
        3 => {
            let v = u32::from(b0 & 0x0F) << 12 | continuation(seq[1])? << 6 | continuation(seq[2])?;
            validate_scalar(b0, 3, v)?;
            v
        }
        4 => {
            let v = u32::from(b0 & 0x07) << 18
                | continuation(seq[1])? << 12
                | continuation(seq[2])? << 6
                | continuation(seq[3])?;
            validate_scalar(b0, 4, v)?;
            v
        }
        _ => return None,
    };
    Some(cp)
}

fn continuation(b: u8) -> Option<u32> {
    if (0x80..=0xBF).contains(&b) {
        Some(u32::from(b & 0x3F))
    } else {
        None
    }
}

fn validate_scalar(lead: u8, len: usize, cp: u32) -> Option<u32> {
    let overlong = match len {
        3 => lead == 0xE0 && cp < 0x0800,
        4 => lead == 0xF0 && cp < 0x10000,
        _ => false,
    };
    if overlong || cp > 0x10FFFF || (0xD800..=0xDFFF).contains(&cp) {
        None
    } else {
        Some(cp)
    }
}

fn push_utf16(cp: u32, _buf: &mut [u16; 2], units: &mut Vec<u16>) {
    if cp < 0x10000 {
        units.push(cp as u16);
    } else {
        let v = cp - 0x10000;
        units.push(0xD800 | ((v >> 10) as u16));
        units.push(0xDC00 | ((v & 0x3FF) as u16));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn num(text: &str) -> f64 {
        match parse(text).unwrap() {
            Value::Number(n) => n,
            other => panic!("expected number, got {:?}", other),
        }
    }

    #[test]
    fn overflow_to_infinity_like_v8() {
        assert!(num("1e999").is_infinite());
        assert_eq!(num("-0"), -0.0);
        assert!(num("-0").is_sign_negative());
        assert_eq!(num("1e-7"), 1e-7);
        assert!(num("1e-999") == 0.0);
    }

    #[test]
    fn lone_surrogate_escape_kept() {
        match parse(r#"{"s":"\ud800"}"#).unwrap() {
            Value::Object(members) => {
                assert_eq!(members[0].0.units(), &[0x73]); // key "s"
                match &members[0].1 {
                    Value::Str(s) => assert_eq!(s.units(), &[0xD800]),
                    other => panic!("unexpected value {:?}", other),
                }
            }
            other => panic!("unexpected {:?}", other),
        }
    }

    #[test]
    fn duplicate_key_last_wins() {
        let v = parse(r#"{"a":1,"a":2}"#).unwrap();
        assert_eq!(v.get("a"), Some(&Value::Number(2.0)));
    }

    #[test]
    fn malformed_inputs_fail() {
        for bad in [
            "",
            "{",
            "[1,]",
            "01",
            ".5",
            "5.",
            "{\"a\" 1}",
            "\"\x01\"",
            "tru",
            "{}x",
        ] {
            assert!(parse(bad).is_err(), "expected error for {:?}", bad);
        }
    }

    #[test]
    fn unicode_surrogate_pair_escape_combined() {
        match parse(r#"{"s":"\ud835\udd31"}"#).unwrap() {
            Value::Object(members) => {
                assert_eq!(members[0].0.units(), &[0x73]); // key "s"
                match &members[0].1 {
                    Value::Str(s) => assert_eq!(s.units(), &[0xD835, 0xDD31]), // "𝔱"
                    other => panic!("unexpected value {:?}", other),
                }
            }
            other => panic!("unexpected {:?}", other),
        }
    }
}
