//! Minimal dependency-free JSON value model, parser and serializer.
//!
//! Same deliberate stopgap pattern as `vb-model`'s `json.rs`: the RPC wire
//! format is NDJSON, and the TS oracle uses `JSON.parse` / `JSON.stringify`.
//! This implements a strict subset of the RFC 8259 grammar with JS
//! `JSON.parse` tolerances (ordered object fields, last duplicate key wins,
//! extra fields ignored) plus a `JSON.stringify`-shaped serializer for the
//! value shapes the RPC contract produces (ids, booleans, strings, nested
//! params/results).
//!
//! TODO(deps): replace with `serde_json` when the dependency spike lands.

use std::fmt::Write as _;

/// A parsed JSON value. Numbers are `f64`, matching what the TS oracle sees.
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
    /// Object field lookup; last duplicate wins, mirroring JS `JSON.parse`.
    pub fn get(&self, key: &str) -> Option<&Value> {
        match self {
            Value::Obj(fields) => fields.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::Str(s) => Some(s),
            _ => None,
        }
    }

    /// Mirrors `typeof x === "number"`.
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Value::Number(n) => Some(*n),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Value::Bool(b) => Some(*b),
            _ => None,
        }
    }

    /// `String(x)` for the shapes this crate round-trips; used to render the
    /// client-supplied protocol version inside mismatch messages.
    pub fn js_string(&self) -> String {
        match self {
            Value::Null => "null".to_string(),
            Value::Bool(true) => "true".to_string(),
            Value::Bool(false) => "false".to_string(),
            Value::Number(n) => format_number(*n),
            Value::Str(s) => s.clone(),
            other => other.to_json(),
        }
    }

    /// Serialize with `JSON.stringify`-compatible formatting (compact, no
    /// spaces; integer-valued numbers print without a decimal point).
    pub fn to_json(&self) -> String {
        let mut out = String::new();
        self.write_json(&mut out);
        out
    }

    fn write_json(&self, out: &mut String) {
        match self {
            Value::Null => out.push_str("null"),
            Value::Bool(true) => out.push_str("true"),
            Value::Bool(false) => out.push_str("false"),
            Value::Number(n) => {
                let _ = write!(out, "{}", format_number(*n));
            }
            Value::Str(s) => {
                out.push('"');
                escape_into(out, s);
                out.push('"');
            }
            Value::Arr(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    item.write_json(out);
                }
                out.push(']');
            }
            Value::Obj(fields) => {
                out.push('{');
                for (i, (k, v)) in fields.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push('"');
                    escape_into(out, k);
                    out.push_str("\":");
                    v.write_json(out);
                }
                out.push('}');
            }
        }
    }
}

/// Format an `f64` the way `JSON.stringify` formats finite numbers: integer
/// magnitudes within 2^53 print without a decimal point (so `1.0` renders as
/// `1`, matching the TS wire ids), everything else uses Rust's shortest
/// round-trip display. Exotic float formatting is not load-bearing here.
pub fn format_number(n: f64) -> String {
    if n == 0.0 {
        // JSON.stringify(-0.0) === "0".
        return String::from("0");
    }
    if n.is_finite() {
        let i = n as i64;
        if i as f64 == n && n.abs() < 9_007_199_254_740_992.0 {
            return i.to_string();
        }
    }
    n.to_string()
}

fn escape_into(out: &mut String, s: &str) {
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
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
}

/// Parse a complete JSON document. Malformed input is an error; the RPC
/// layer collapses any parse failure to `bad-request` (mirroring the TS
/// `try`/`catch`), so the individual variants are informational only.
pub fn parse(input: &str) -> Result<Value, ParseError> {
    let bytes = input.as_bytes();
    let mut p = Parser { b: bytes, i: 0 };
    let v = p.value()?;
    p.ws();
    if p.i != bytes.len() {
        return Err(ParseError::TrailingInput);
    }
    Ok(v)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParseError {
    Unclosed,
    InvalidSyntax,
    ExpectedColon,
    ExpectedComma,
    InvalidNumber,
    InvalidEscape,
    InvalidUnicode,
    Utf8,
    TrailingInput,
}

struct Parser<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }

    fn ws(&mut self) {
        while matches!(self.peek(), Some(b' ') | Some(b'\t') | Some(b'\n') | Some(b'\r')) {
            self.i += 1;
        }
    }

    fn value(&mut self) -> Result<Value, ParseError> {
        self.ws();
        match self.peek() {
            None => Err(ParseError::Unclosed),
            Some(b'{') => self.object(),
            Some(b'[') => self.array(),
            Some(b'"') => Ok(Value::Str(self.string()?)),
            Some(b't') => self.literal(b"true", Value::Bool(true)),
            Some(b'f') => self.literal(b"false", Value::Bool(false)),
            Some(b'n') => self.literal(b"null", Value::Null),
            Some(c) if c == b'-' || c.is_ascii_digit() => self.number(),
            Some(_) => Err(ParseError::InvalidSyntax),
        }
    }

    fn literal(&mut self, lit: &[u8], v: Value) -> Result<Value, ParseError> {
        if self.b[self.i..].len() >= lit.len() && &self.b[self.i..self.i + lit.len()] == lit {
            self.i += lit.len();
            Ok(v)
        } else {
            Err(ParseError::InvalidSyntax)
        }
    }

    fn object(&mut self) -> Result<Value, ParseError> {
        self.i += 1;
        self.ws();
        if self.peek() == Some(b'}') {
            self.i += 1;
            return Ok(Value::Obj(Vec::new()));
        }
        let mut fields = Vec::new();
        loop {
            self.ws();
            if self.peek() != Some(b'"') {
                return Err(ParseError::ExpectedColon);
            }
            let key = self.string()?;
            self.ws();
            if self.peek() != Some(b':') {
                return Err(ParseError::ExpectedColon);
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
                _ => return Err(ParseError::ExpectedComma),
            }
        }
        Ok(Value::Obj(fields))
    }

    fn array(&mut self) -> Result<Value, ParseError> {
        self.i += 1;
        let mut items = Vec::new();
        self.ws();
        if self.peek() == Some(b']') {
            self.i += 1;
            return Ok(Value::Arr(items));
        }
        loop {
            items.push(self.value()?);
            self.ws();
            match self.peek() {
                Some(b',') => self.i += 1,
                Some(b']') => {
                    self.i += 1;
                    break;
                }
                _ => return Err(ParseError::ExpectedComma),
            }
        }
        Ok(Value::Arr(items))
    }

    fn string(&mut self) -> Result<String, ParseError> {
        self.i += 1;
        let mut out = String::new();
        loop {
            match self.peek() {
                None => return Err(ParseError::Unclosed),
                Some(b'"') => {
                    self.i += 1;
                    return Ok(out);
                }
                Some(b'\\') => {
                    self.i += 1;
                    self.escape(&mut out)?;
                }
                Some(b) if b < 0x20 => return Err(ParseError::InvalidSyntax),
                Some(b) if b < 0x80 => {
                    out.push(b as char);
                    self.i += 1;
                }
                Some(_) => {
                    let len = utf8_lead_len(self.peek().unwrap());
                    let end = self.i + len;
                    if end > self.b.len() {
                        return Err(ParseError::Utf8);
                    }
                    let ch = core::str::from_utf8(&self.b[self.i..end])
                        .map_err(|_| ParseError::Utf8)?
                        .chars()
                        .next()
                        .ok_or(ParseError::Utf8)?;
                    out.push(ch);
                    self.i = end;
                }
            }
        }
    }

    fn escape(&mut self, out: &mut String) -> Result<(), ParseError> {
        match self.peek() {
            None => Err(ParseError::Unclosed),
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
                    0xD800..=0xDBFF => {
                        let save = self.i;
                        match self.low_surrogate() {
                            Some(low) => {
                                let scalar =
                                    0x1_0000 + (((cp as u32 - 0xD800) << 10) + (low as u32 - 0xDC00));
                                out.push(char::from_u32(scalar).ok_or(ParseError::InvalidUnicode)?);
                                Ok(())
                            }
                            None => {
                                self.i = save;
                                Err(ParseError::InvalidUnicode)
                            }
                        }
                    }
                    0xDC00..=0xDFFF => Err(ParseError::InvalidUnicode),
                    _ => {
                        out.push(char::from_u32(cp.into()).ok_or(ParseError::InvalidUnicode)?);
                        Ok(())
                    }
                }
            }
            Some(_) => Err(ParseError::InvalidEscape),
        }
    }

    fn hex4(&mut self) -> Result<u16, ParseError> {
        let mut v: u16 = 0;
        for _ in 0..4 {
            let c = self.peek().ok_or(ParseError::InvalidUnicode)?;
            let d = match c {
                b'0'..=b'9' => c - b'0',
                b'a'..=b'f' => c - b'a' + 10,
                b'A'..=b'F' => c - b'A' + 10,
                _ => return Err(ParseError::InvalidUnicode),
            };
            v = (v << 4) | d as u16;
            self.i += 1;
        }
        Ok(v)
    }

    fn low_surrogate(&mut self) -> Option<u16> {
        if self.peek() != Some(b'\\') {
            return None;
        }
        if self.b.get(self.i + 1) != Some(&b'u') {
            return None;
        }
        self.i += 2;
        let code = self.hex4().ok()?;
        if (0xDC00..=0xDFFF).contains(&code) { Some(code) } else { None }
    }

    fn number(&mut self) -> Result<Value, ParseError> {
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
            _ => return Err(ParseError::InvalidNumber),
        }
        if self.peek() == Some(b'.') {
            self.i += 1;
            if !self.peek().is_some_and(|c| c.is_ascii_digit()) {
                return Err(ParseError::InvalidNumber);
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
                return Err(ParseError::InvalidNumber);
            }
            while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                self.i += 1;
            }
        }
        let sub = core::str::from_utf8(&self.b[start..self.i]).map_err(|_| ParseError::InvalidNumber)?;
        let n: f64 = sub.parse().map_err(|_| ParseError::InvalidNumber)?;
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