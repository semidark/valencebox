//! Minimal dependency-free JSON value model and parser.
//!
//! This exists because M1 must be zero-dependency (dependency selection is a
//! deferred spike, ARCHITECTURE.md §8), yet the wire-DTO readers need tolerant
//! JSON parsing to mirror the TS `JSON.parse` behavior described in
//! `contracts.md` CD-06 / STATE-04. It implements a strict subset of the RFC
//! 8259 grammar sufficient for the DTOs in this crate and returns `Result`
//! rather than panicking on malformed input (it is intended to feed fail-closed
//! tolerant readers).
//!
//! Objects are stored as ordered `(String, Value)` pairs. Order is preserved
//! and looks-are-by-linear-scan, which matches JavaScript object *semantics*
//! (integer-index key ordering matters for config-generation hashing later —
//! see `contracts.md` HASH-C5). No key deduplication is performed (the last
//! duplicate wins for lookups, mirroring JS `JSON.parse`).
//!
//! TODO(deps): `serde_json` + `serde` are the obvious candidates for real
//! parsing/serialization before M2. They are NOT added here because dependency
//! selection is deferred to a verified official-doc spike (ARCHITECTURE.md §8).
//! This hand-rolled parser is a deliberate, tested stopgap and should be
//! replaced when that spike selects a crate.

use alloc::string::{String, ToString};
use alloc::vec::Vec;

/// Maximum container nesting depth (objects + arrays) the parser accepts.
///
/// M-05 (REVIEW-2026-12-28): the recursive-descent parser below would
/// stack-overflow on deeply nested input; no real config is anywhere near
/// this deep (the vb-webdav XML parser uses the same cap,
/// `xml/parse.rs` `MAX_NESTING`). Shared with the `vb-config` position
/// scanner (`jsonpos.rs`) so both stop at the same depth.
pub const MAX_DEPTH: usize = 128;

/// A parsed JSON value. Numbers are kept as `f64` (matching how the TS oracle
/// surface sees them via `JSON.parse`; see CD-06 for why exit codes may be
/// fractional and are not restricted to integers).
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Number(f64),
    Str(String),
    Arr(Vec<Value>),
    /// Ordered key/value pairs, insertion order preserved.
    Obj(Vec<(String, Value)>),
}

impl Value {
    /// Look up an object field by key. Returns `None` for non-objects or a
    /// missing key (mirrors `rec[k] === undefined` in the TS readers). For a
    /// duplicate key, the last occurrence wins, matching JS `JSON.parse`.
    pub fn get(&self, key: &str) -> Option<&Value> {
        match self {
            Value::Obj(fields) => {
                fields.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v)
            }
            _ => None,
        }
    }

    /// `self` as an `&str` if this is a string.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::Str(s) => Some(s),
            _ => None,
        }
    }

    /// `self` as an `f64` if this is a number. Mirrors `typeof x === "number"`.
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Value::Number(n) => Some(*n),
            _ => None,
        }
    }

    /// `self` as a `bool` if this is a boolean.
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Value::Bool(b) => Some(*b),
            _ => None,
        }
    }
}

/// Failure modes of the minimal parser. These are internal; tolerant readers
/// collapse any error to "no value / fail-closed", matching the TS `catch`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Ran out of input where a value was required.
    Unclosed,
    /// A structural token was unexpected (bad literal, bad control char, …).
    InvalidSyntax,
    /// Object key, `,` / `:` placement, or array separator was wrong.
    ExpectedColon,
    ExpectedComma,
    /// A number did not match the JSON grammar or was not representable.
    ///
    /// M-05: numbers whose magnitude overflows `f64` (e.g. `1e999`, which
    /// Rust's float parse saturates to ±Infinity) are rejected here — a
    /// non-finite `Value` serializes as invalid JSON (`"inf"`) and poisons
    /// integer checks. Documented divergence: V8's `JSON.parse` accepts
    /// `1e999` as `Infinity`.
    InvalidNumber,
    /// Container nesting exceeded [`MAX_DEPTH`] (M-05: unbounded-recursion
    /// guard — the recursive-descent parser would stack-overflow).
    NestingTooDeep,
    /// A string escape was invalid.
    InvalidEscape,
    /// A `\uXXXX` escape was not a valid Unicode scalar (e.g. lone surrogate).
    InvalidUnicode,
    /// Multi-byte UTF-8 inside a string could not be decoded.
    Utf8,
    /// Non-whitespace data followed the top-level value.
    TrailingInput,
}

/// Parse a complete JSON document into a [`Value`].
///
/// Strict enough to reject malformed input (so fail-closed tolerant readers
/// behave like the TS `JSON.parse` `try`/`catch`), tolerant in the JS sense:
/// object key order is preserved, duplicate keys resolve to the last value,
/// and extra/noise fields are simply ignored by downstream readers.
pub fn parse(input: &str) -> Result<Value, Error> {
    let mut p = Parser { b: input.as_bytes(), i: 0, depth: 0 };
    let v = p.value()?;
    p.ws();
    if p.i != p.b.len() {
        return Err(Error::TrailingInput);
    }
    Ok(v)
}

/// Escape a string for JSON output the way `JSON.stringify` does (quotes,
/// backslash, control characters). Used by the `last-exit` formatter.
pub fn json_escape(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000C}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => {
                out.push_str(&alloc::format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

/// Format an `f64` the way `JSON.stringify` formats a finite JSON number.
///
/// Integer-valued magnitudes that fit in `i64` are printed without a decimal
/// point (so `1.0` renders as `1`, matching JS); other finite values fall back
/// to Rust's shortest round-trip `Display`. This is good enough for the exit
/// codes and counters this crate serializes; exotic float formatting is not a
/// load-bearing contract here.
pub fn json_number(n: f64) -> String {
    if n == 0.0 {
        // JSON.stringify(-0.0) === "0".
        return String::from("0");
    }
    if !n.is_finite() {
        // M-05 (REVIEW-2026-12-28): JSON.stringify(Infinity | -Infinity |
        // NaN) === "null" — never the invalid JSON `"inf"`/`"NaN"`. The
        // parser rejects non-finite literals outright now; this is defense
        // in depth for programmatically constructed values.
        return String::from("null");
    }
    let i = n as i64;
    // Only integer-valued magnitudes within signed-64 round-trip cleanly.
    if i as f64 == n && n.abs() < 9_007_199_254_740_992.0 {
        return i.to_string();
    }
    n.to_string()
}

struct Parser<'a> {
    b: &'a [u8],
    i: usize,
    /// Current container nesting depth (M-05 recursion guard).
    depth: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }

    /// M-05 recursion guard: enters one container level, failing when
    /// [`MAX_DEPTH`] is exceeded. Callers pair this with a decrement on the
    /// success path; error paths abort the whole parse, so no decrement is
    /// needed there.
    fn enter_container(&mut self) -> Result<(), Error> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            Err(Error::NestingTooDeep)
        } else {
            Ok(())
        }
    }

    fn ws(&mut self) {
        while matches!(self.peek(), Some(b' ') | Some(b'\t') | Some(b'\n') | Some(b'\r')) {
            self.i += 1;
        }
    }

    fn value(&mut self) -> Result<Value, Error> {
        self.ws();
        match self.peek() {
            None => Err(Error::Unclosed),
            Some(b'{') => self.object(),
            Some(b'[') => self.array(),
            Some(b'"') => Ok(Value::Str(self.string()?)),
            Some(b't') => self.literal(b"true", Value::Bool(true)),
            Some(b'f') => self.literal(b"false", Value::Bool(false)),
            Some(b'n') => self.literal(b"null", Value::Null),
            Some(c) if c == b'-' || c.is_ascii_digit() => self.number(),
            Some(_) => Err(Error::InvalidSyntax),
        }
    }

    fn literal(&mut self, lit: &[u8], v: Value) -> Result<Value, Error> {
        if self.b[self.i..].len() >= lit.len() && &self.b[self.i..self.i + lit.len()] == lit {
            self.i += lit.len();
            Ok(v)
        } else {
            Err(Error::InvalidSyntax)
        }
    }

    fn object(&mut self) -> Result<Value, Error> {
        self.enter_container()?;
        self.i += 1; // consume '{'
        self.ws();
        if self.peek() == Some(b'}') {
            self.i += 1;
            self.depth -= 1;
            return Ok(Value::Obj(Vec::new()));
        }
        let mut fields = Vec::new();
        loop {
            self.ws();
            if self.peek() != Some(b'"') {
                return Err(Error::ExpectedColon);
            }
            let key = self.string()?;
            self.ws();
            if self.peek() != Some(b':') {
                return Err(Error::ExpectedColon);
            }
            self.i += 1;
            let val = self.value()?;
            fields.push((key, val));
            self.ws();
            match self.peek() {
                Some(b',') => self.i += 1,
                Some(b'}') => {
                    self.i += 1;
                    break;
                }
                _ => return Err(Error::ExpectedComma),
            }
        }
        self.depth -= 1;
        Ok(Value::Obj(fields))
    }

    fn array(&mut self) -> Result<Value, Error> {
        self.enter_container()?;
        self.i += 1; // consume '['
        self.ws();
        if self.peek() == Some(b']') {
            self.i += 1;
            self.depth -= 1;
            return Ok(Value::Arr(Vec::new()));
        }
        let mut items = Vec::new();
        loop {
            items.push(self.value()?);
            self.ws();
            match self.peek() {
                Some(b',') => self.i += 1,
                Some(b']') => {
                    self.i += 1;
                    break;
                }
                _ => return Err(Error::ExpectedComma),
            }
        }
        self.depth -= 1;
        Ok(Value::Arr(items))
    }

    /// Parse a string starting at the opening `"`.
    fn string(&mut self) -> Result<String, Error> {
        self.i += 1; // consume opening quote; caller guarantees it is `"`.
        let mut out = String::new();
        loop {
            match self.peek() {
                None => return Err(Error::Unclosed),
                Some(b'"') => {
                    self.i += 1;
                    return Ok(out);
                }
                Some(b'\\') => {
                    self.i += 1;
                    self.escape(&mut out)?;
                }
                Some(b) if b < 0x20 => return Err(Error::InvalidSyntax),
                Some(b) if b < 0x80 => {
                    out.push(b as char);
                    self.i += 1;
                }
                Some(_) => {
                    // Multi-byte UTF-8 sequence inside a string. Input is a
                    // `&str`, so the bytes are valid UTF-8; decode one scalar.
                    let len = utf8_lead_len(self.peek().unwrap());
                    let end = self.i + len;
                    if end > self.b.len() {
                        return Err(Error::Utf8);
                    }
                    let ch = core::str::from_utf8(&self.b[self.i..end])
                        .map_err(|_| Error::Utf8)?
                        .chars()
                        .next()
                        .ok_or(Error::Utf8)?;
                    out.push(ch);
                    self.i = end;
                }
            }
        }
    }

    fn escape(&mut self, out: &mut String) -> Result<(), Error> {
        match self.peek() {
            None => Err(Error::Unclosed),
            Some(b'"') => {
                out.push('"');
                self.i += 1;
                Ok(())
            }
            Some(b'\\') => {
                out.push('\\');
                self.i += 1;
                Ok(())
            }
            Some(b'/') => {
                out.push('/');
                self.i += 1;
                Ok(())
            }
            Some(b'b') => {
                out.push('\u{0008}');
                self.i += 1;
                Ok(())
            }
            Some(b'f') => {
                out.push('\u{000C}');
                self.i += 1;
                Ok(())
            }
            Some(b'n') => {
                out.push('\n');
                self.i += 1;
                Ok(())
            }
            Some(b'r') => {
                out.push('\r');
                self.i += 1;
                Ok(())
            }
            Some(b't') => {
                out.push('\t');
                self.i += 1;
                Ok(())
            }
            Some(b'u') => {
                self.i += 1;
                let cp = self.hex4()?;
                match cp {
                    // High surrogate: must be followed by \uXXXX low surrogate.
                    0xD800..=0xDBFF => {
                        let save = self.i;
                        match self.low_surrogate() {
                            Some(low) => {
                                let scalar = 0x1_0000 + (((cp as u32 - 0xD800) << 10) + (low as u32 - 0xDC00));
                                out.push(char::from_u32(scalar).ok_or(Error::InvalidUnicode)?);
                                Ok(())
                            }
                            None => {
                                self.i = save;
                                Err(Error::InvalidUnicode)
                            }
                        }
                    }
                    0xDC00..=0xDFFF => Err(Error::InvalidUnicode),
                    _ => {
                        out.push(char::from_u32(cp as u32).ok_or(Error::InvalidUnicode)?);
                        Ok(())
                    }
                }
            }
            Some(_) => Err(Error::InvalidEscape),
        }
    }

    fn hex4(&mut self) -> Result<u16, Error> {
        let mut v: u16 = 0;
        for _ in 0..4 {
            let c = self.peek().ok_or(Error::InvalidUnicode)?;
            let d = match c {
                b'0'..=b'9' => c - b'0',
                b'a'..=b'f' => c - b'a' + 10,
                b'A'..=b'F' => c - b'A' + 10,
                _ => return Err(Error::InvalidUnicode),
            };
            v = (v << 4) | (d as u16);
            self.i += 1;
        }
        Ok(v)
    }

    /// After a `\uXXXX` high surrogate, try to consume `\uXXXX` low surrogate.
    fn low_surrogate(&mut self) -> Option<u16> {
        if self.peek() != Some(b'\\') {
            return None;
        }
        self.i += 1;
        if self.peek() != Some(b'u') {
            return None;
        }
        self.i += 1;
        let code = self.hex4().ok()?;
        if (0xDC00..=0xDFFF).contains(&code) {
            Some(code)
        } else {
            None
        }
    }

    fn number(&mut self) -> Result<Value, Error> {
        let start = self.i;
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
            _ => return Err(Error::InvalidNumber),
        }
        if self.peek() == Some(b'.') {
            self.i += 1;
            if !self.peek().is_some_and(|c| c.is_ascii_digit()) {
                return Err(Error::InvalidNumber);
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
                return Err(Error::InvalidNumber);
            }
            while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                self.i += 1;
            }
        }
        let sub = core::str::from_utf8(&self.b[start..self.i]).map_err(|_| Error::InvalidNumber)?;
        let n: f64 = sub.parse().map_err(|_| Error::InvalidNumber)?;
        if !n.is_finite() {
            // M-05 (REVIEW-2026-12-28): Rust's float parse saturates
            // "1e999" to ±Infinity (V8's JSON.parse keeps Infinity); a
            // non-finite Value would serialize as invalid JSON ("inf") and
            // poison integer checks, so fail closed instead. Documented
            // divergence — see Error::InvalidNumber.
            return Err(Error::InvalidNumber);
        }
        Ok(Value::Number(n))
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
