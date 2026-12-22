//! JS string model: UTF-16 code units.
//!
//! `configGenerationOf` hashes `JSON.stringify(stable(host))` where the string
//! is a *JavaScript string*: UTF-16 code units. That matters for two parts of
//! the contract (`docs/rewrite/hash-boundary.md` §2.6, fixtures HASH-C7/C9):
//!
//! - **Key ordering** uses JavaScript's default `Array.prototype.sort`,
//!   i.e. UTF-16 code-unit lexicographic order — not code-point order. A
//!   supplementary-plane key like `"𝔱"` = U+1D531 = code units `D835 DD31`
//!   sorts *after* any BMP key whose first code unit is `< D835`.
//! - **Lone surrogates** (e.g. `"\ud800"`) survive a `JSON.parse` of a JSON
//!   file that contains the `\ud800` escape, and `JSON.stringify` re-escapes
//!   them to the literal 6-ASCII-byte sequence `\ud800`. A Rust `String`
//!   cannot even represent such a value, so the value model carries strings as
//!   `Vec<u16>` instead.
//!
//! Valid surrogate pairs stay raw (encoded as 4-byte UTF-8 when written out).
//! Control characters < U+20 are escaped by the serializer (`serialize.rs`).

/// A JavaScript string: a sequence of UTF-16 code units.
///
/// The units are kept exactly as JavaScript stores them, including lone
/// surrogates. Construction from valid UTF-8 (via `from_utf8`) and from raw
/// code units (via `from_utf16`) are the two supported entry points.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct JsStr {
    units: Vec<u16>,
}

impl JsStr {
    /// Build from valid UTF-8 (encodes each code point to 1 or 2 code units).
    pub fn from_utf8(s: &str) -> Self {
        let mut units = Vec::with_capacity(s.len());
        for ch in s.chars() {
            let mut buf = [0u16; 2];
            let n = encode_utf16(ch, &mut buf);
            units.extend_from_slice(&buf[..n]);
        }
        JsStr { units }
    }

    /// Build directly from UTF-16 code units (may include lone surrogates).
    pub fn from_utf16(units: &[u16]) -> Self {
        JsStr {
            units: units.to_vec(),
        }
    }

    /// Borrow the code units.
    pub fn units(&self) -> &[u16] {
        &self.units
    }

    /// Convert to UTF-8; lone surrogates become U+FFFD (display-only, the
    /// serializer never uses this — escaping is done unit-by-unit in
    /// `emit_escaped`).
    pub fn to_utf8_lossy(&self) -> String {
        let mut out = String::with_capacity(self.units.len());
        let mut i = 0;
        while i < self.units.len() {
            let u = self.units[i];
            if (0xD800..=0xDBFF).contains(&u) {
                if let Some(lo) = self.units.get(i + 1) {
                    if (0xDC00..=0xDFFF).contains(lo) {
                        let c =
                            0x10000 + ((u32::from(u) - 0xD800) << 10) + (u32::from(*lo) - 0xDC00);
                        out.push(char::from_u32(c).unwrap_or('\u{FFFD}'));
                        i += 2;
                        continue;
                    }
                }
                out.push('\u{FFFD}');
                i += 1;
            } else if (0xDC00..=0xDFFF).contains(&u) {
                out.push('\u{FFFD}');
                i += 1;
            } else {
                out.push(char::from_u32(u32::from(u)).unwrap_or('\u{FFFD}'));
                i += 1;
            }
        }
        out
    }

    /// JS default-sort comparator over the code units (part of
    /// `Object.keys(v).sort()` equivalence).
    pub fn js_cmp(&self, other: &JsStr) -> std::cmp::Ordering {
        self.units.cmp(&other.units)
    }

    pub fn is_empty(&self) -> bool {
        self.units.is_empty()
    }

    /// Write the value as a JSON string literal (with quotes) using the exact
    /// escaping JSON.stringify applies, appending to `out`.
    pub fn emit_quoted(&self, out: &mut Vec<u8>) {
        out.push(b'"');
        let mut i = 0;
        while i < self.units.len() {
            let u = self.units[i];
            match escape_unit(u) {
                Escaped::Literal => {
                    push_char_utf8(u, out);
                    i += 1;
                }
                Escaped::Short(ascii) => {
                    out.push(b'\\');
                    out.push(ascii);
                    i += 1;
                }
                Escaped::HighSurrogate => {
                    // Valid pair (high followed by low) stays raw; lone high
                    // surrogate re-escapes (HASH-C7c).
                    if let Some(lo) = self.units.get(i + 1) {
                        if (0xDC00..=0xDFFF).contains(lo) {
                            push_pair_utf8(u, *lo, out);
                            i += 2;
                            continue;
                        }
                    }
                    out.extend_from_slice(b"\\u");
                    push_hex4(u, out);
                    i += 1;
                }
                Escaped::LowSurrogate | Escaped::Control => {
                    out.extend_from_slice(b"\\u");
                    push_hex4(u, out);
                    i += 1;
                }
            }
        }
        out.push(b'"');
    }

    /// Append the value with nothing around it (used by tests).
    pub fn as_raw_escaped(&self) -> String {
        let mut out = Vec::new();
        self.emit_quoted(&mut out);
        String::from_utf8(out).expect("serialized output is always valid UTF-8")
    }
}

/// Whether the unit itself requires escaping.
enum Escaped {
    /// Printable ASCII or BMP non-control code point: emit as UTF-8.
    Literal,
    /// The short escapes `\b \t \n \f \r` and `\" \\`.
    Short(u8),
    /// High surrogate: valid pairs are emitted raw; lone ones re-escape.
    HighSurrogate,
    /// Lone low surrogate.
    LowSurrogate,
    /// Control char below U+20 (not covered by `Short`).
    Control,
}

fn escape_unit(u: u16) -> Escaped {
    match u {
        0x22 => Escaped::Short(b'"'),
        0x5C => Escaped::Short(b'\\'),
        0x08 => Escaped::Short(b'b'),
        0x09 => Escaped::Short(b't'),
        0x0A => Escaped::Short(b'n'),
        0x0C => Escaped::Short(b'f'),
        0x0D => Escaped::Short(b'r'),
        0x00..=0x1F => Escaped::Control,
        0xD800..=0xDBFF => Escaped::HighSurrogate,
        0xDC00..=0xDFFF => Escaped::LowSurrogate,
        _ => Escaped::Literal,
    }
}

fn push_char_utf8(u: u16, out: &mut Vec<u8>) {
    let c = char::from_u32(u32::from(u)).expect("BMP non-surrogate unit");
    let mut buf = [0u8; 4];
    let n = c.encode_utf8(&mut buf).len();
    out.extend_from_slice(&buf[..n]);
}

fn push_pair_utf8(hi: u16, lo: u16, out: &mut Vec<u8>) {
    let c = 0x10000 + ((u32::from(hi) - 0xD800) << 10) + (u32::from(lo) - 0xDC00);
    let c = char::from_u32(c).expect("valid surrogate pair scalar");
    let mut buf = [0u8; 4];
    let n = c.encode_utf8(&mut buf).len();
    out.extend_from_slice(&buf[..n]);
}

fn push_hex4(u: u16, out: &mut Vec<u8>) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    out.push(HEX[((u >> 12) & 0xF) as usize]);
    out.push(HEX[((u >> 8) & 0xF) as usize]);
    out.push(HEX[((u >> 4) & 0xF) as usize]);
    out.push(HEX[(u & 0xF) as usize]);
}

fn encode_utf16(ch: char, out: &mut [u16]) -> usize {
    let v = ch as u32;
    if v < 0x10000 {
        out[0] = v as u16;
        1
    } else {
        let v = v - 0x10000;
        out[0] = 0xD800 | ((v >> 10) as u16);
        out[1] = 0xDC00 | ((v & 0x3FF) as u16);
        2
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn surrogate_pair_raw_utf8() {
        let s = JsStr::from_utf8("𝔱");
        let mut out = Vec::new();
        s.emit_quoted(&mut out);
        assert_eq!(String::from_utf8(out).unwrap(), "\"𝔱\"");
        assert_eq!(s.units(), &[0xD835, 0xDD31]);
    }

    #[test]
    fn lone_surrogate_escapes() {
        let s = JsStr::from_utf16(&[0xD800]);
        let mut out = Vec::new();
        s.emit_quoted(&mut out);
        assert_eq!(String::from_utf8(out).unwrap(), "\"\\ud800\"");
    }

    #[test]
    fn control_chars_escape() {
        let s = JsStr::from_utf8("a\nb\0\x01");
        let mut out = Vec::new();
        s.emit_quoted(&mut out);
        assert_eq!(String::from_utf8(out).unwrap(), "\"a\\nb\\u0000\\u0001\"");
    }

    #[test]
    fn quotes_and_backslash() {
        let s = JsStr::from_utf8("a\"b\\c");
        let mut out = Vec::new();
        s.emit_quoted(&mut out);
        assert_eq!(String::from_utf8(out).unwrap(), "\"a\\\"b\\\\c\"");
    }

    #[test]
    fn js_sort_orders_supplementary_after_bmp() {
        let a = JsStr::from_utf8("a");
        let t = JsStr::from_utf8("𝔱");
        assert!(a.js_cmp(&t) == std::cmp::Ordering::Less);
    }
}
