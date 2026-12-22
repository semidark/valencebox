//! SHA-256 primitives: the pure in-memory hashing the hash boundary needs
//! (`docs/rewrite/hash-boundary.md` §6: file I/O does **not** live here — callers
//! stream file bytes into the engine/worker I/O layer and feed the pure pieces).

use sha2::{Digest, Sha256};

const HEX: &[u8; 16] = b"0123456789abcdef";

fn to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

/// Lowercase hex SHA-256 of an in-memory byte slice.
pub fn sha256_hex(data: &[u8]) -> String {
    to_hex(&Sha256::digest(data))
}

/// Streaming update form for callers that chunk input (e.g. the 1 MiB reads
/// of `registry.ts:61-75`). Returns the final lowercase hex.
pub fn sha256_hex_streamed(chunks: impl Iterator<Item = impl AsRef<[u8]>>) -> String {
    let mut hasher = Sha256::new();
    for chunk in chunks {
        hasher.update(chunk.as_ref());
    }
    to_hex(&hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_input_is_known_vector() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex_streamed(std::iter::empty::<&[u8]>()),
            sha256_hex(b"")
        );
    }

    #[test]
    fn abc_vector() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn chunked_matches_oneshot() {
        let data = b"valencebox-base-v1\nx86_64\n";
        assert_eq!(sha256_hex(data), sha256_hex_streamed(data.chunks(3)));
    }
}
