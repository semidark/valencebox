//! §2 identity nonce: 16 random bytes as 32 lowercase hex chars
//! (`crypto.randomBytes(16).toString("hex")`). Host-side only — pidfile and
//! RPC auth material, never in QEMU argv where `ps` would leak it.
//!
//! Entropy source: `/dev/urandom` (POSIX). win32 needs a CryptGenRandom /
//! bcrypt replacement — documented gap pending the win32 spike
//! (`docs/rewrite/spike-dependencies.md` §10); on win32 this returns an error
//! rather than weakening the nonce.

use std::io::Read;

/// Generate a fresh worker nonce (32 lowercase hex chars, `is_valid_nonce`
/// shape per `vb_worker::ownership`).
pub fn new_nonce() -> std::io::Result<String> {
    let mut bytes = [0u8; 16];
    let mut f = std::fs::File::open("/dev/urandom")?;
    f.read_exact(&mut bytes)?;
    let mut out = String::with_capacity(32);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    Ok(out)
}

/// Draw 12 CSPRNG bytes for MITM secret placeholders (the oracle's
/// `generatePlaceholder` uses `crypto.randomBytes(12)`; same `/dev/urandom`
/// entropy source and win32 caveat as [`new_nonce`]).
pub fn new_seed() -> std::io::Result<[u8; 12]> {
    let mut bytes = [0u8; 12];
    let mut f = std::fs::File::open("/dev/urandom")?;
    f.read_exact(&mut bytes)?;
    Ok(bytes)
}
