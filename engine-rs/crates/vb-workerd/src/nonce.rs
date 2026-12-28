//! §2 identity nonce: 16 random bytes as 32 lowercase hex chars
//! (`crypto.randomBytes(16).toString("hex")`). Host-side only — pidfile and
//! RPC auth material, never in QEMU argv where `ps` would leak it.
//!
//! Entropy source: the OS CSPRNG via the `getrandom` crate (C-11,
//! `docs/REVIEW-2026-12-28-pre-merge.md`): Linux `getrandom(2)`/
//! `/dev/urandom`, macOS `arc4random_buf`, Windows 10+ `ProcessPrng`. The
//! previous unconditional `/dev/urandom` open killed vb-workerd at startup on
//! win32 (exit 1 before the lock); the signatures are unchanged so no caller
//! moved (`main.rs`, `assembly.rs`, `tests/lock.rs`).

use std::io;

/// Generate a fresh worker nonce (32 lowercase hex chars, `is_valid_nonce`
/// shape per `vb_worker::ownership`).
pub fn new_nonce() -> io::Result<String> {
    let mut bytes = [0u8; 16];
    fill_csprng(&mut bytes)?;
    let mut out = String::with_capacity(32);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    Ok(out)
}

/// Draw 12 CSPRNG bytes for MITM secret placeholders (the oracle's
/// `generatePlaceholder` uses `crypto.randomBytes(12)`; same OS-CSPRNG
/// source as [`new_nonce`], C-11).
pub fn new_seed() -> io::Result<[u8; 12]> {
    let mut bytes = [0u8; 12];
    fill_csprng(&mut bytes)?;
    Ok(bytes)
}

/// One OS-CSPRNG draw. `getrandom::Error` is a raw-OS-error wrapper; the
/// io error text carries it so a failed worker startup still logs the cause.
fn fill_csprng(dest: &mut [u8]) -> io::Result<()> {
    getrandom::fill(dest).map_err(|e| io::Error::other(format!("OS CSPRNG fill failed: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nonce_is_32_lowercase_hex_chars() {
        // C-11 regression: the draw must work on every platform (the old
        // `/dev/urandom` open was a startup kill on win32) and keep the
        // `vb_worker::ownership::is_valid_nonce` shape.
        for _ in 0..16 {
            let n = new_nonce().expect("CSPRNG draw");
            assert_eq!(n.len(), 32, "16 bytes as hex: {n}");
            assert!(
                n.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
                "lowercase hex only: {n}"
            );
            assert!(vb_worker::ownership::is_valid_nonce(&n));
        }
    }

    #[test]
    fn nonce_draws_do_not_repeat() {
        // Entropy sanity: 64 draws over 512 bits must not collide (a broken
        // CSPRNG — zeroed/static buffer — fails here immediately).
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        for _ in 0..64 {
            assert!(seen.insert(new_nonce().expect("CSPRNG draw")));
        }
    }

    #[test]
    fn seed_is_12_bytes_and_varies() {
        let a = new_seed().expect("CSPRNG draw");
        let b = new_seed().expect("CSPRNG draw");
        assert_eq!(a.len(), 12);
        assert_ne!(a, b, "two draws must differ");
        let mut seen: std::collections::HashSet<[u8; 12]> = std::collections::HashSet::new();
        for _ in 0..64 {
            assert!(seen.insert(new_seed().expect("CSPRNG draw")));
        }
    }
}