//! The VM id newtype, enforcing the charset rules from `spec.ts`:
//!
//! ```text
//! VM_ID_RE = /^[a-z0-9._-]{1,32}$/  and id !== "." and id !== ".."
//! ```
//!
//! VM ids are path components and socket-name parts, so the charset is strict
//! (no separators, no `.`/`..` traversal) and bounded to 32 chars.

use alloc::string::{String, ToString};

/// An error from constructing a [`VmId`]; carries the offending raw id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VmIdError {
    raw: String,
}

impl core::fmt::Display for VmIdError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "invalid vm id '{}' (expected [a-z0-9._-]{{1,32}}, no '.'/'..')",
            self.raw
        )
    }
}

/// A validated VM id. Constructing one is the boundary validation (RS-01);
/// construction cannot fail downstream, so callers hold a type that is safe to
/// use as a path component / socket-name part.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct VmId(String);

impl VmId {
    /// Validate `raw` and return a `VmId`, or a [`VmIdError`].
    ///
    /// Mirrors `assertVmId` semantics (`spec.ts`): the regex
    /// `^[a-z0-9._-]{1,32}$` plus an explicit rejection of the literals `.`
    /// and `..` (they match the charset but are not valid path components).
    /// Unlike TS's panic-on-invalid, this is a recoverable typed error
    /// (RS-06), so untrusted input fails closed instead of panicking.
    pub fn new(raw: &str) -> Result<VmId, VmIdError> {
        if !is_valid(raw) {
            return Err(VmIdError {
                raw: raw.to_string(),
            });
        }
        Ok(VmId(raw.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl core::fmt::Display for VmId {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Pure check shared by [`VmId::new`] (and usable for table-driven tests).
pub fn is_valid(raw: &str) -> bool {
    is_valid_on(raw, cfg!(windows))
}

/// [`is_valid`] with the platform injected (M-24 test seam): the charset
/// and `.`/`..` rules are the oracle's on every platform; the Windows
/// reserved-device-name / trailing-dot rules apply only where the name
/// would alias a Windows device or get rewritten by the path layer.
fn is_valid_on(raw: &str, windows: bool) -> bool {
    if !(1..=32).contains(&raw.len()) {
        return false;
    }
    if raw == "." || raw == ".." {
        return false;
    }
    if !raw
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'_' || b == b'-')
    {
        return false;
    }
    !(windows && is_windows_reserved(raw))
}

/// Windows device/path aliases that must not be accepted as VM ids (M-24):
/// the reserved device names `CON`, `PRN`, `AUX`, `NUL`, `COM1`–`COM9`,
/// `LPT1`–`LPT9` — matched case-insensitively on the base name (the part
/// before the first `.`, because `con.txt` is still the CON device) — and
/// any name ending in `.` (Windows strips trailing dots from paths, so
/// `vm.` would silently become `vm`). The frozen oracle accepts all of
/// these everywhere (`spec.ts` `VM_ID_RE` only checks the charset plus
/// `.`/`..`); the rejection is Windows-only because that is where the
/// name stops being a valid path component.
fn is_windows_reserved(raw: &str) -> bool {
    if raw.ends_with('.') {
        return true;
    }
    let stem = raw.split('.').next().unwrap_or(raw);
    let stem = stem.as_bytes();
    const RESERVED: [&[u8]; 4] = [b"con", b"prn", b"aux", b"nul"];
    RESERVED
        .iter()
        .any(|name| stem.eq_ignore_ascii_case(name))
        || (stem.len() == 4
            && (stem.starts_with(b"com") || stem.starts_with(b"lpt"))
            && (b'1'..=b'9').contains(&stem[3]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_ids() {
        for id in [
            "a",
            "vm-1",
            "first_vm.2",
            "x".repeat(32).as_str(),
            "0",
            "_",
            "-",
        ] {
            assert!(is_valid(id), "expected valid: {id:?}");
            assert_eq!(VmId::new(id).unwrap().as_str(), id);
        }
    }

    #[test]
    fn invalid_ids() {
        for id in ["", ".", "..", "a/b", "a b", "a\x007", "A1", "ä", "x".repeat(33).as_str()] {
            assert!(!is_valid(id), "expected invalid: {id:?}");
            assert!(VmId::new(id).is_err(), "expected error for: {id:?}");
        }
    }

    #[test]
    fn error_message_matches_oracle_shape() {
        assert_eq!(
            VmId::new("..").unwrap_err().to_string(),
            "invalid vm id '..' (expected [a-z0-9._-]{1,32}, no '.'/'..')"
        );
    }

    #[test]
    fn windows_device_names_and_trailing_dots_rejected_on_windows_only() {
        // M-24: the frozen oracle (spec.ts VM_ID_RE) accepts all of these
        // everywhere; Windows must reject them because they alias devices
        // or get rewritten by the path layer.
        let reserved = [
            "con",
            "prn",
            "aux",
            "nul",
            "com1",
            "com5",
            "com9",
            "lpt1",
            "lpt5",
            "lpt9",
            // Base-name rule: `con.txt` is still the CON device.
            "con.txt",
            "nul.log",
            "aux.tmp",
            "com1.bak",
            "lpt9.dat",
            // Trailing-dot forms (Windows strips the dot silently).
            "vm.",
            "a.",
        ];
        for id in reserved {
            assert!(!is_valid_on(id, true), "windows must reject {id:?}");
            assert!(is_valid_on(id, false), "posix keeps {id:?} (oracle parity)");
        }
        // The 32-char bound still applies to the trailing-dot form.
        let mut long_trailing_dot = "x".repeat(31);
        long_trailing_dot.push('.');
        assert_eq!(long_trailing_dot.len(), 32);
        assert!(!is_valid_on(&long_trailing_dot, true));
        assert!(is_valid_on(&long_trailing_dot, false));
    }

    #[test]
    fn normal_ids_unaffected_by_the_windows_rules() {
        for id in [
            "vm-1",
            "first_vm.2",
            "a.com",
            // Base name is `vm` — a valid Windows file name.
            "vm.con",
            // Only com1-9 / lpt1-9 are reserved.
            "com10",
            "com0",
            "lpt0",
            // Longer names are not device aliases.
            "consoles",
            "auxiliary",
            "prn-1",
            "x".repeat(32).as_str(),
        ] {
            assert!(is_valid_on(id, true), "windows must accept {id:?}");
            assert!(is_valid_on(id, false), "posix must accept {id:?}");
        }
    }
}
