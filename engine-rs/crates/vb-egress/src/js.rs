//! JavaScript value-coercion semantics shared by the egress parsers.
//!
//! M-06 (REVIEW-2026-12-28): this is the SINGLE home of the JS-coercion
//! helpers the oracle-faithful `upstream`/`no_proxy` parsers are built on.
//! `vb-config` delegates to this module (its `js.rs` keeps only the
//! `Value`-dependent renderers: `stringify` / `to_display_string` /
//! `base64_encode`), so config-load and worker-boot parse identically.
//!
//! The TS oracle interpolates raw values into error messages, tests values
//! against regexes (which coerce via `ToString`), coerces CIDR bit strings
//! with `Number(...)`, and percent-decodes with `decodeURIComponent`. Those
//! coercions are observable behavior (the exact error text is the contract),
//! so they are reimplemented here:
//!
//!   - [`js_trim`], [`js_lowercase`], [`split_comma_ws`]: string helpers used
//!     by the no_proxy parser (`trim().toLowerCase()`, `split(/[,\s]+/)`).
//!   - [`js_number`]: the oracle's `Number(bitsRaw)` coercion in the CIDR
//!     parser (hex, empty → 0, overflow → ±Infinity, junk → NaN).
//!   - [`js_is_integer`][]: `Number.isInteger`.
//!   - [`hostname_re`]: the oracle's `HOSTNAME_RE`.
//!   - [`decode_uri_component`]: `decodeURIComponent` incl. its `URIError`
//!     ("URI malformed") failure mode.
//!
//! `#![no_std]` + alloc-only like the rest of this crate.

use alloc::string::String;
use alloc::vec::Vec;

/// JS `String.prototype.trim` — strips leading/trailing whitespace
/// (Unicode `White_Space` property, the same class JS `\s` uses for trim).
pub fn js_trim(s: &str) -> &str {
    s.trim_matches(|c: char| c.is_whitespace())
}

/// JS `String.prototype.toLowerCase` (Rust's `to_lowercase` matches JS
/// lowercase for the BMP characters reachable from config strings; locale
/// edge cases like Turkish dotless-i do not apply to JS `toLowerCase`).
pub fn js_lowercase(s: &str) -> String {
    s.to_lowercase()
}

/// JS `Number(s)` coercion of a string (the oracle's `Number(bitsRaw)` in
/// the CIDR parser). Returns `f64::NAN` where JS returns `NaN`.
///
/// Semantics mirrored: surrounding whitespace stripped; `""` → `0`;
/// `Infinity`/`-Infinity` (case-insensitive after sign) → the float
/// infinities; `0x`/`0X` hex integers; otherwise the decimal/exponent
/// grammar `[0-9]*(\.[0-9]*)?([eE][+-]?[0-9]+)?` (at least one digit
/// overall and after `e`), with overflow yielding ±Infinity like JS.
pub fn js_number(s: &str) -> f64 {
    let t = js_trim(s);
    if t.is_empty() {
        return 0.0;
    }
    let (neg, rest) = match t.as_bytes()[0] {
        b'+' => (false, &t[1..]),
        b'-' => (true, &t[1..]),
        _ => (false, t),
    };
    if rest.is_empty() {
        // Number("+") / Number("-") === NaN
        return f64::NAN;
    }
    if rest.eq_ignore_ascii_case("infinity") {
        return if neg { f64::NEG_INFINITY } else { f64::INFINITY };
    }
    if let Some(hex) = rest.strip_prefix("0x").or_else(|| rest.strip_prefix("0X")) {
        if hex.is_empty() || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
            return f64::NAN;
        }
        let mut v = 0.0f64;
        for c in hex.chars() {
            let d = if c.is_ascii_digit() {
                c as u32 - u32::from(b'0')
            } else {
                c.to_ascii_lowercase() as u32 - u32::from(b'a') + 10
            };
            v = v * 16.0 + f64::from(d);
        }
        return if neg { -v } else { v };
    }
    if !js_decimal_grammar(rest) {
        return f64::NAN;
    }
    match t.parse::<f64>() {
        Ok(v) => v,
        // Grammar-valid inputs that Rust rejects are overflow cases; JS
        // yields ±Infinity there (underflow parses as 0, never Err).
        Err(_) => if neg { f64::NEG_INFINITY } else { f64::INFINITY },
    }
}

/// `true` when `s` matches the JS `Number()` decimal/exponent grammar
/// (without sign, which [`js_number`] strips first).
fn js_decimal_grammar(s: &str) -> bool {
    let b = s.as_bytes();
    let mut i = 0;
    let mut saw_int = false;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
        saw_int = true;
    }
    let mut saw_frac = false;
    if i < b.len() && b[i] == b'.' {
        i += 1;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
            saw_frac = true;
        }
    }
    if !saw_int && !saw_frac {
        return false; // "." alone is NaN in JS
    }
    if i < b.len() {
        if !matches!(b[i], b'e' | b'E') {
            return false;
        }
        i += 1;
        if matches!(b.get(i), Some(b'+') | Some(b'-')) {
            i += 1;
        }
        let mut saw_exp = false;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
            saw_exp = true;
        }
        if !saw_exp {
            return false; // "1e" / "1e+" is NaN in JS
        }
    }
    i == b.len()
}

/// `Number.isInteger(v)`: finite with a zero fractional part.
///
/// `core` has no `f64::fract`, so the fractional check is an exactness
/// test: doubles with `|v| >= 2^53` have no fractional part (JS:
/// `Number.isInteger(1e300) === true`), and below that an `i64`
/// round-trip is exact iff the value is an integer (`-0.0` passes, as in
/// JS).
pub fn js_is_integer(v: f64) -> bool {
    if !v.is_finite() {
        return false;
    }
    v.abs() >= 9_007_199_254_740_992.0 || v as i64 as f64 == v
}

/// Split on `/[,\s]+/` — the oracle's `spec.split(/[,\s]+/)` for the
/// no_proxy string form. `\s` is the Unicode whitespace class plus `,`.
///
/// Note (documented edge, ported as-is from the original vb-config helper
/// so both stacks agree): JS `\s` additionally matches U+0085 (NEL) and
/// U+FEFF (BOM), which Rust's `char::is_whitespace` does not; for realistic
/// config strings the two classes coincide.
pub fn split_comma_ws(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for c in s.chars() {
        if c == ',' || c.is_whitespace() {
            if !cur.is_empty() {
                out.push(core::mem::take(&mut cur));
            }
        } else {
            cur.push(c);
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// The oracle's `HOSTNAME_RE`:
/// `/^[a-z0-9]([a-z0-9-]*[a-z0-9])?(\.[a-z0-9]([a-z0-9-]*[a-z0-9])?)*$/`
///
/// Hand-rolled matcher: a hostname is one or more dot-separated labels; each
/// label starts and ends with `[a-z0-9]` and may contain `-` in between.
/// Input is assumed already lowercased (the oracle tests against the
/// lowercased entry after stripping a leading dot).
pub fn hostname_re(s: &str) -> bool {
    // Each dot-separated label must start AND end with [a-z0-9]; '-' is only
    // allowed in between. Empty labels (leading/trailing/consecutive dots, or
    // the empty string itself) fail.
    for label in s.split('.') {
        let mut chars = label.chars();
        let Some(first) = chars.next() else {
            return false; // empty label
        };
        if !is_label_char(first) {
            return false;
        }
        let mut last = first;
        for c in chars {
            if !(is_label_char(c) || c == '-') {
                return false;
            }
            last = c;
        }
        if !is_label_char(last) {
            return false; // label may not end with '-'
        }
    }
    !s.is_empty()
}

fn is_label_char(c: char) -> bool {
    c.is_ascii_lowercase() || c.is_ascii_digit()
}

/// `decodeURIComponent(s)`.
///
/// Decodes `%XX` byte escapes and reassembles UTF-8; returns `None` where
/// JS throws `URIError: URI malformed` (invalid escape, truncated/invalid
/// UTF-8, or an encoded lone surrogate — all of which Rust's UTF-8 validation
/// rejects, matching JS).
pub fn decode_uri_component(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = hex_val(bytes[i + 1])?;
            let lo = hex_val(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn decode_uri_component_semantics() {
        assert_eq!(decode_uri_component("p%40ss").unwrap(), "p@ss");
        assert_eq!(decode_uri_component("t%65st").unwrap(), "test");
        assert_eq!(decode_uri_component("plain").unwrap(), "plain");
        assert!(decode_uri_component("%zz").is_none());
        assert!(decode_uri_component("%").is_none());
        assert!(decode_uri_component("%2").is_none());
        // Encoded lone surrogate -> URI malformed in JS; invalid UTF-8 here.
        assert!(decode_uri_component("%ED%A0%80").is_none());
        // Valid multi-byte UTF-8 via escapes.
        assert_eq!(decode_uri_component("%C3%A9").unwrap(), "\u{e9}");
    }

    #[test]
    fn split_comma_ws_matches_oracle_regex() {
        assert_eq!(split_comma_ws("a, b,c  d"), vec!["a", "b", "c", "d"]);
        assert_eq!(split_comma_ws(",,"), Vec::<String>::new());
        assert_eq!(split_comma_ws("a,b"), vec!["a", "b"]);
        // Empty segments collapse (regex `+`).
        assert_eq!(split_comma_ws("10.0.0.0/8, ::1"), vec!["10.0.0.0/8", "::1"]);
    }

    #[test]
    fn hostname_re_matches_oracle() {
        assert!(hostname_re("a"));
        assert!(hostname_re("localhost"));
        assert!(hostname_re("a-b"));
        assert!(hostname_re("a.b.c"));
        assert!(hostname_re("0.1"));
        assert!(!hostname_re(""));
        assert!(!hostname_re("-a"));
        assert!(!hostname_re("a-"));
        assert!(!hostname_re("a..b"));
        assert!(!hostname_re("."));
        assert!(!hostname_re("a."));
        assert!(!hostname_re(".a"));
        assert!(!hostname_re("a_b"));
        assert!(!hostname_re("A")); // uppercase fails (input assumed lowercased)
        // The oracle routes "1.2.3" here (not an IP literal) and it PASSES the
        // regex — all-numeric dot-separated labels are valid hostnames.
        assert!(hostname_re("1.2.3"));
    }

    #[test]
    fn js_number_matches_number_coercion() {
        // Values captured from Node's Number(...).
        assert_eq!(js_number(""), 0.0); // Number("") === 0
        assert_eq!(js_number(" 8 "), 8.0);
        assert_eq!(js_number("+8"), 8.0);
        assert_eq!(js_number("-8"), -8.0);
        assert_eq!(js_number("0x10"), 16.0);
        assert_eq!(js_number("0X1f"), 31.0);
        assert_eq!(js_number("1e2"), 100.0);
        assert_eq!(js_number("5."), 5.0);
        assert_eq!(js_number(".5"), 0.5);
        assert_eq!(js_number("08"), 8.0);
        assert!(js_number("Infinity").is_infinite());
        assert_eq!(js_number("-Infinity"), f64::NEG_INFINITY);
        assert!(js_number("1e400").is_infinite()); // overflow → ±Infinity
        for bad in ["-", "+", ".", "1e", "1e+", "e5", "1.2.3", "abc", "0x", "0xzz", "1 2"] {
            assert!(js_number(bad).is_nan(), "expected NaN for {bad:?}");
        }
        assert!(js_is_integer(8.0));
        assert!(!js_is_integer(8.5));
        assert!(!js_is_integer(f64::NAN));
        assert!(!js_is_integer(f64::INFINITY));
        assert!(js_is_integer(-0.0)); // Number.isInteger(-0) === true
        // Large integers stay integers (no f64::fract in core; the 2^53
        // branch covers them — Number.isInteger(1e300) === true).
        assert!(js_is_integer(1e300));
        assert!(js_is_integer(9_007_199_254_740_992.0)); // 2^53
        assert!(js_is_integer(-1e300));
        // Non-integers below 2^53 fail the i64 round-trip (2^51 + 0.5 is
        // representable there — ULP 0.5; every double >= 2^53 is an
        // integer, so no fractional counterexample exists above it).
        assert!(!js_is_integer(2_251_799_813_685_248.5));
    }

    #[test]
    fn js_trim_and_lowercase() {
        assert_eq!(js_trim("  a b \t\n"), "a b");
        assert_eq!(js_trim(""), "");
        assert_eq!(js_lowercase("AbC-É"), "abc-é");
    }
}