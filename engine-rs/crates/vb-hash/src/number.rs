//! ECMA-262 `Number::toString(10)` done with the exact bytes V8 produces.
//!
//! The captured fixtures (HASH-C7d, HASH-C12) freeze V8's serialization of
//! `1e21` → `"1e+21"`, `1e-7` → `"1e-7"`, `-0` → `"0"` and
//! `12345678901234567890` → `"12345678901234567000"`. A plain Rust
//! `format!("{}", f)` does **not** match (no `+` sign, different decimal/
//! exponent thresholds), and neither does `serde_json` (ryu output, verified
//! incompatible via Context7).
//!
//! Strategy: `{:e}` (the lower-case exponential formatter) prints the
//! *shortest round-trip* significand digits — the same digits V8 picks, since
//! both solve "shortest decimal that uniquely identifies the double". We then
//! apply the ECMA-262 thresholds on top:
//!
//! ```text
//! digits s (k of them), exponent n (10^(n-1) <= v < 10^n):
//!   k <= n <= 21   => s followed by (n-k) zeros
//!   0 < n <= 21    => point after n digits
//!   -6 < n <= 0    => "0." + (-n) zeros + s
//!   else           => d[0][.d[1..]]e(+|-)(n-1)
//! ```
//!
//! Residual gap: for a tiny set of values there are *two* shortest digit
//! strings of the same length that both round-trip; V8 and Rust could in
//! principle pick different last digits there. None of the captured fixtures
//! hit that case; see README "Compatibility gaps".

/// Number to string per ECMA-262 `Number::toString(10)`.
///
/// Precondition: `v` is finite. Nonfinites are serialized as `null` by the
/// serializer (`JSON.stringify` semantics), which is what hashing needs;
/// callers must handle them before calling this function.
pub fn number_to_string(v: f64) -> String {
    debug_assert!(v.is_finite());

    let negative = v.is_sign_negative();
    let v = v.abs();

    if v == 0.0 {
        // ECMA-262 Number::toString: both +0 and -0 render as "0".
        return "0".to_string();
    }

    // Shortest-digits source of truth.
    let (digits, exp) = parse_exp_form(&format!("{:e}", v));

    let k = digits.len() as i32;
    let n = exp + 1; // decimal exponent of the leading digit

    let mut out = String::with_capacity((k + 8) as usize);
    if negative {
        out.push('-');
    }

    if (1..=21).contains(&n) {
        if k <= n {
            // k <= n <= 21: digits + (n - k) zeros.
            out.push_str(&digits);
            for _ in 0..(n - k) {
                out.push('0');
            }
        } else {
            // 0 < n <= 21, k > n: point after digits[..n].
            let (head, tail) = digits.split_at(n as usize);
            out.push_str(head);
            out.push('.');
            out.push_str(tail);
        }
    } else if (-5..=0).contains(&n) {
        // -6 < n <= 0: "0." + (-n) zeros + digits.
        out.push_str("0.");
        for _ in 0..(-n) {
            out.push('0');
        }
        out.push_str(&digits);
    } else {
        // Exponential.
        out.push_str(&digits[..1]);
        if k > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        let e = n - 1;
        out.push('e');
        if e < 0 {
            out.push('-');
        } else {
            out.push('+');
        }
        out.push_str(&e.unsigned_abs().to_string());
    }

    out
}

/// Parse `{:e}` output like `3.14e0`, `1e-7`, `1.2345678901234567e19`.
///
/// Returns (digits-without-dot, exponent). `{:e}` in short mode never emits
/// trailing zeros in the significand, so no zero-stripping is needed.
fn parse_exp_form(s: &str) -> (String, i32) {
    let e = s
        .rfind('e')
        .expect("shortest exponential form always contains 'e'");
    let mantissa = &s[..e];
    let exp: i32 = s[e + 1..]
        .parse()
        .expect("exponent is a signed decimal integer");
    let digits = mantissa.replace('.', "");
    (digits, exp)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: f64) -> String {
        number_to_string(v)
    }

    #[test]
    // 3.14 in this fixture suite is a *hash-input byte* (HASH-C7d), not a PI
    // approximation; lint scoped to the fn because the deny fires inside the
    // assert_eq! macro expansion.
    #[allow(clippy::approx_constant)]
    fn v8_golden_values() {
        assert_eq!(s(4096.0), "4096");
        assert_eq!(s(3.14), "3.14");
        assert_eq!(s(1e21), "1e+21");
        assert_eq!(s(1e-7), "1e-7");
        assert_eq!(s(0.0), "0");
        assert_eq!(s(-0.0), "0"); // ECMA renders both zero signs as "0"
        assert_eq!(s(12345678901234567890.0), "12345678901234567000");
        assert_eq!(s(2.0), "2");
        assert_eq!(s(0.1), "0.1");
        assert_eq!(s(512.0), "512");
        assert_eq!(s(120000.0), "120000");
        assert_eq!(s(1e-6), "0.000001");
        assert_eq!(s(1e-5), "0.00001");
        assert_eq!(s(2.5e30), "2.5e+30");
        assert_eq!(s(123.456), "123.456");
        assert_eq!(s(10.5), "10.5");
        assert_eq!(s(999.0), "999");
        assert_eq!(s(1.5e-6), "0.0000015");
        assert_eq!(s(1e20), "100000000000000000000");
        assert_eq!(s(-5.0), "-5");
    }

    #[test]
    fn smallest_largest_practical() {
        assert_eq!(s(f64::from_bits(1)), "5e-324"); // smallest positive subnormal
        assert_eq!(s(f64::MAX), "1.7976931348623157e+308");
    }
}
