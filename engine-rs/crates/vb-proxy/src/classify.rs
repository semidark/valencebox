//! First-bytes classification for transparent (tproxy) streams — the pure
//! part of `egress-proxy.ts` `looksLikePlainHttp` and the `dispatchTunnel`
//! `0x16` TLS sniff, fed to the machine's peek phase. No socket, no timer:
//! the peek *window* is a machine deadline driven by `tick`.

/// How the first chunk of a transparent stream looks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PeekClass {
    /// Origin/absolute-form HTTP request (`egress-proxy.ts`
    /// `looksLikePlainHttp` regex). Dispatch to the HTTP forward path.
    PlainHttp,
    /// First byte `0x16` (TLS `ContentType::handshake`). Only meaningful for
    /// MITM dispatch; otherwise treated as a raw tunnel (`dispatchTunnel`).
    PossiblyTls,
    /// Anything else, or an empty peek (server-speaks-first protocol) — raw
    /// tunnel.
    Raw,
}

/// `looksLikePlainHttp`: `^[A-Z]{3,16} (\/|https?:\/\/|\*)` over the Latin-1
/// view of the first up-to-32 bytes.
fn looks_like_plain_http(buf: &[u8]) -> bool {
    if buf.len() < 5 {
        return false;
    }
    let head = &buf[..buf.len().min(32)];
    if !head[0].is_ascii_uppercase() {
        return false;
    }
    // Method token: 3..=16 ASCII uppercase letters.
    let mut i = 1;
    while i < head.len() && head[i].is_ascii_uppercase() && i < 16 {
        i += 1;
    }
    if !(3..=16).contains(&i) {
        return false;
    }
    if i >= head.len() || head[i] != b' ' {
        return false;
    }
    let rest = &head[i + 1..];
    !rest.is_empty() && (rest[0] == b'/' || rest[0] == b'*' || rest.starts_with(b"http://") || rest.starts_with(b"https://"))
}

/// Classify the first client chunk of a transparent stream
/// (`dispatchTunnel`/`onFirstChunk` in `egress-proxy.ts`).
pub fn classify_first_bytes(buf: &[u8]) -> PeekClass {
    if looks_like_plain_http(buf) {
        return PeekClass::PlainHttp;
    }
    if buf.first() == Some(&0x16) {
        return PeekClass::PossiblyTls;
    }
    PeekClass::Raw
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_http_forms() {
        assert_eq!(classify_first_bytes(b"GET / HTTP/1.1\r\n"), PeekClass::PlainHttp);
        assert_eq!(classify_first_bytes(b"POST http://example.com/x HTTP/1.1\r\n"), PeekClass::PlainHttp);
        assert_eq!(classify_first_bytes(b"HEAD https://example.com"), PeekClass::PlainHttp);
        assert_eq!(classify_first_bytes(b"OPTIONS * HTTP/1.1"), PeekClass::PlainHttp);
    }

    #[test]
    fn too_short_or_bad_method() {
        assert_eq!(classify_first_bytes(b"GE"), PeekClass::Raw);
        assert_eq!(classify_first_bytes(b"geT / HTTP/1.1"), PeekClass::Raw);
        assert_eq!(classify_first_bytes(b"VERYLONGMETHODNAME /x"), PeekClass::Raw); // > 16 letters
        assert_eq!(classify_first_bytes(b"G1T /x"), PeekClass::Raw); // digits break the method token
        assert_eq!(classify_first_bytes(b"GETX/ HTTP/1.1"), PeekClass::Raw); // no space after token
    }

    #[test]
    fn tls_and_raw() {
        assert_eq!(classify_first_bytes(&[0x16, 0x03, 0x01, 0x00]), PeekClass::PossiblyTls);
        assert_eq!(classify_first_bytes(b"\x00\x00\x00\x16\x0f"), PeekClass::Raw);
        assert_eq!(classify_first_bytes(b""), PeekClass::Raw);
        assert_eq!(classify_first_bytes(b"\r\n"), PeekClass::Raw);
    }
}
