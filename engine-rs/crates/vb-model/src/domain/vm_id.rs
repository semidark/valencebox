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
    if !(1..=32).contains(&raw.len()) {
        return false;
    }
    if raw == "." || raw == ".." {
        return false;
    }
    raw.bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'_' || b == b'-')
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
}
