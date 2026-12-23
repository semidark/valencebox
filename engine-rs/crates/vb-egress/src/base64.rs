//! Strict base64 (RFC 4648 standard alphabet) encode/decode for the proxy
//! auth path (`Proxy-Authorization: Basic …`, `config.ts` `parseUpstreamProxy`
//! authHeader, `egress-proxy.ts` `authenticate`).
//!
//! Difference from the TS oracle, deliberately: Node's `Buffer.from(x,
//! "base64")` is *tolerant* (skips invalid characters); `decode` here is
//! strict and fails closed on anything outside the alphabet/padding rules.

use alloc::string::String;
use alloc::vec::Vec;

const ALPHABET: [u8; 64] = *b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Encode bytes with the standard alphabet and `=` padding.
pub fn encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[(n >> 6) as usize & 63] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[n as usize & 63] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Decode strict base64. `None` on malformed input: non-alphabet bytes, bad
/// length, or misplaced padding.
pub fn decode(input: &str) -> Option<Vec<u8>> {
    let b = input.as_bytes();
    if !b.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity(b.len() / 4 * 3);
    let mut i = 0;
    while i < b.len() {
        let mut quad = [0u8; 4];
        let mut pad = 0usize;
        for slot in quad.iter_mut() {
            let c = b[i];
            i += 1;
            if c == b'=' {
                // Padding is only legal in the final quantum, last two slots.
                if i > b.len() || !(i == b.len() || i == b.len() - 1) {
                    return None;
                }
                pad += 1;
                if pad > 2 {
                    return None;
                }
                *slot = 0;
            } else {
                if pad > 0 {
                    return None; // data after '=' padding
                }
                *slot = decode_char(c)?;
            }
        }
        let n = ((quad[0] as u32) << 18) | ((quad[1] as u32) << 12) | ((quad[2] as u32) << 6) | (quad[3] as u32);
        out.push((n >> 16) as u8);
        if pad < 2 {
            out.push((n >> 8) as u8);
        }
        if pad < 1 {
            out.push(n as u8);
        }
    }
    Some(out)
}

fn decode_char(c: u8) -> Option<u8> {
    ALPHABET
        .iter()
        .position(|&a| a == c)
        .map(|p| p as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        for s in ["", "f", "fo", "foo", "foob", "fooba", "foobar", "valencebox:secret-token"] {
            let enc = encode(s.as_bytes());
            assert_eq!(decode(&enc).as_deref(), Some(s.as_bytes()));
        }
    }

    #[test]
    fn known_vectors() {
        assert_eq!(encode(b"user:pass"), "dXNlcjpwYXNz");
        assert_eq!(encode(b""), "");
        assert_eq!(encode(b"f"), "Zg==");
        assert_eq!(encode(b"fo"), "Zm8=");
    }

    #[test]
    fn decode_rejects_malformed() {
        assert!(decode("Zg=").is_none()); // wrong length
        assert!(decode("Zg==x").is_none()); // trailing data
        assert!(decode("Z=g=").is_none()); // pad not at end
        assert!(decode("=AAA").is_none()); // leading pad
        assert!(decode("Zg!=").is_none()); // non-alphabet
        assert!(decode("====").is_none()); // >2 pad
    }
}
