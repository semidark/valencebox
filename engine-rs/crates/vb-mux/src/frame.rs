//! Frame codec for the mux wire protocol.
//!
//! Frame layout (sandbox/docs/mux-protocol.md):
//!
//! ```text
//! +--------------+--------+--------------+---------+
//! | u32BE length | u8 type| u32BE stream | payload |
//! +--------------+--------+--------------+---------+
//! ```
//!
//! `length` is the payload length in bytes (0 for control frames). Frames are
//! packed back-to-back with no padding. A receiver that sees `length` above
//! [`MAX_FRAME_PAYLOAD`] (256 KiB) or garbage framing MUST drop the
//! connection — the stream is unrecoverable.

/// Fixed frame header size: u32BE length + u8 type + u32BE stream id.
pub const FRAME_HEADER_SIZE: usize = 9;
/// Sanity cap for a single frame payload. DATA frames are sent smaller.
pub const MAX_FRAME_PAYLOAD: u32 = 256 * 1024;
/// Accumulation cap before declaring the peer protocol-broken.
pub const MAX_ACCUM: usize = 4 * 1024 * 1024;

/// Mux frame types (values are part of the wire protocol).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum FrameType {
    /// Version string payload; guest → host, on every daemon start.
    Hello = 1,
    /// Target string (UTF-8); either direction.
    Open = 2,
    /// Empty; receiver → opener.
    OpenOk = 3,
    /// Reason (UTF-8); receiver → opener.
    OpenFail = 4,
    /// Raw bytes; either direction.
    Data = 5,
    /// Empty; half-close of sender's write side.
    Fin = 6,
    /// Empty; abort the stream.
    Reset = 7,
    /// u32BE credit grant; either direction.
    Credit = 8,
    /// Empty; host → guest.
    Ping = 9,
    /// Empty; guest → host.
    Pong = 10,
}

impl FrameType {
    /// Numeric wire value.
    #[must_use]
    pub const fn value(self) -> u8 {
        self as u8
    }

    /// Map a wire value to a known type; unknown values are `None` (the
    /// channel ignores them for forward compatibility).
    #[must_use]
    pub const fn from_u8(value: u8) -> Option<FrameType> {
        match value {
            1 => Some(FrameType::Hello),
            2 => Some(FrameType::Open),
            3 => Some(FrameType::OpenOk),
            4 => Some(FrameType::OpenFail),
            5 => Some(FrameType::Data),
            6 => Some(FrameType::Fin),
            7 => Some(FrameType::Reset),
            8 => Some(FrameType::Credit),
            9 => Some(FrameType::Ping),
            10 => Some(FrameType::Pong),
            _ => None,
        }
    }
}

/// A decoded mux frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    /// Frame type (unknown wire values are preserved verbatim).
    pub frame_type: u8,
    /// Stream id (0 for PING/PONG).
    pub stream_id: u32,
    /// Frame payload.
    pub payload: Vec<u8>,
}

impl Frame {
    /// Build a frame.
    #[must_use]
    pub const fn new(frame_type: u8, stream_id: u32, payload: Vec<u8>) -> Frame {
        Frame {
            frame_type,
            stream_id,
            payload,
        }
    }

    /// Build a control frame with no payload.
    #[must_use]
    pub const fn control(frame_type: u8, stream_id: u32) -> Frame {
        Frame::new(frame_type, stream_id, Vec::new())
    }

    /// Encode as wire bytes (header + payload), appended to `out`.
    pub fn encode(&self, out: &mut Vec<u8>) {
        let len = u32::try_from(self.payload.len())
            .unwrap_or(u32::MAX); // caller guarantees <= MAX_FRAME_PAYLOAD
        out.reserve(FRAME_HEADER_SIZE + self.payload.len());
        out.extend_from_slice(&len.to_be_bytes());
        out.push(self.frame_type);
        out.extend_from_slice(&self.stream_id.to_be_bytes());
        out.extend_from_slice(&self.payload);
    }

    /// Encode as a standalone wire buffer.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.encode(&mut out);
        out
    }

    /// Decode one frame from `buf` at offset 0.
    ///
    /// # Errors
    ///
    /// - [`FrameError::Incomplete`] when `buf` holds fewer than a full frame.
    /// - [`FrameError::TooLarge`] when the declared payload exceeds
    ///   [`MAX_FRAME_PAYLOAD`] (connection must be dropped).
    /// - [`FrameError::BadFraming`] when the buffer cannot hold a full header.
    pub fn decode(buf: &[u8]) -> Result<(Frame, usize), FrameError> {
        if buf.len() < FRAME_HEADER_SIZE {
            return Err(FrameError::Incomplete);
        }
        let len = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]);
        if len > MAX_FRAME_PAYLOAD {
            return Err(FrameError::TooLarge(len));
        }
        let frame_type = buf[4];
        let stream_id =
            u32::from_be_bytes([buf[5], buf[6], buf[7], buf[8]]);
        let total = FRAME_HEADER_SIZE + usize::try_from(len).unwrap_or(usize::MAX);
        if buf.len() < total {
            return Err(FrameError::Incomplete);
        }
        let payload = buf[FRAME_HEADER_SIZE..total].to_vec();
        Ok((
            Frame::new(frame_type, stream_id, payload),
            total,
        ))
    }
}

/// Errors from incremental frame decoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameError {
    /// Not enough bytes buffered yet for a complete frame.
    Incomplete,
    /// Declared payload exceeds [`MAX_FRAME_PAYLOAD`]; unrecoverable.
    TooLarge(u32),
    /// Buffer shorter than a header with nothing to wait for.
    BadFraming,
}

/// Incremental decoder that tolerates fragmented and coalesced buffers.
///
/// Feed arbitrary chunks via [`push`](FrameDecoder::push); it yields complete
/// frames as they arrive and keeps any partial trailing frame buffered. An
/// oversized length declaration is reported immediately (and latches
/// [`poisoned`](FrameDecoder::poisoned) — further pushes are rejected).
#[derive(Debug, Default)]
pub struct FrameDecoder {
    buf: Vec<u8>,
    poisoned: bool,
}

impl FrameDecoder {
    /// Create an empty decoder.
    #[must_use]
    pub const fn new() -> FrameDecoder {
        FrameDecoder {
            buf: Vec::new(),
            poisoned: false,
        }
    }

    /// Whether the decoder has latched a fatal error (oversize frame).
    #[must_use]
    pub const fn poisoned(&self) -> bool {
        self.poisoned
    }

    /// Buffered-but-unconsumed bytes.
    #[must_use]
    pub fn buffered(&self) -> usize {
        self.buf.len()
    }

    /// Feed a chunk of transport bytes; decode all complete frames.
    ///
    /// # Errors
    ///
    /// [`FrameError::TooLarge`] when a frame declares an oversized payload
    /// (fatal; the decoder latches poisoned). [`FrameError::Incomplete`] is
    /// never returned here — it is the caller's signal to feed more bytes.
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<Frame>, FrameError> {
        if self.poisoned {
            return Err(FrameError::TooLarge(0));
        }
        self.buf.extend_from_slice(chunk);
        if self.buf.len() > MAX_ACCUM {
            // Accumulator overflow: peer is protocol-broken.
            self.buf.clear();
            self.poisoned = true;
            return Err(FrameError::TooLarge(0));
        }
        let mut frames = Vec::new();
        loop {
            match Frame::decode(&self.buf) {
                Ok((frame, used)) => {
                    self.buf.drain(..used);
                    frames.push(frame);
                }
                Err(FrameError::TooLarge(len)) => {
                    self.buf.clear();
                    self.poisoned = true;
                    return Err(FrameError::TooLarge(len));
                }
                Err(FrameError::Incomplete) | Err(FrameError::BadFraming) => break,
            }
        }
        Ok(frames)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_roundtrip() {
        let f = Frame::new(
            FrameType::Data.value(),
            0x0102_0304,
            b"hello mux".to_vec(),
        );
        let bytes = f.to_bytes();
        let (decoded, used) = Frame::decode(&bytes).unwrap();
        assert_eq!(decoded, f);
        assert_eq!(used, bytes.len());
    }

    #[test]
    fn control_frame_has_zero_length() {
        let f = Frame::control(FrameType::Ping.value(), 0);
        let bytes = f.to_bytes();
        assert_eq!(bytes.len(), FRAME_HEADER_SIZE);
        assert_eq!(&bytes[0..4], &[0, 0, 0, 0]);
        assert_eq!(bytes[4], FrameType::Ping.value());
    }

    #[test]
    fn decode_fragmented_buffer_is_incomplete() {
        let f = Frame::new(FrameType::Data.value(), 7, vec![0xAA; 100]);
        let bytes = f.to_bytes();
        for n in 1..bytes.len() {
            assert!(matches!(
                Frame::decode(&bytes[..n]),
                Err(FrameError::Incomplete)
            ));
        }
    }

    #[test]
    fn decode_oversize_length_is_fatal() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&MAX_FRAME_PAYLOAD.saturating_add(1).to_be_bytes());
        bytes.push(FrameType::Data.value());
        bytes.extend_from_slice(&1u32.to_be_bytes());
        assert_eq!(
            Frame::decode(&bytes),
            Err(FrameError::TooLarge(MAX_FRAME_PAYLOAD + 1))
        );
    }

    #[test]
    fn decoder_handles_fragmented_and_coalesced_buffers() {
        let a = Frame::control(FrameType::Hello.value(), 0).to_bytes();
        let b = Frame::new(FrameType::Data.value(), 2, vec![1, 2, 3]).to_bytes();
        let mut d = FrameDecoder::new();

        // Coalesced: both frames in one push.
        let mut both = a.clone();
        both.extend_from_slice(&b);
        let frames = d.push(&both).unwrap();
        assert_eq!(frames.len(), 2);

        // Fragmented: one byte at a time.
        let mut d2 = FrameDecoder::new();
        let mut got = Vec::new();
        for byte in &both {
            got.extend(d2.push(&[*byte]).unwrap());
        }
        assert_eq!(got, frames);
        assert_eq!(d2.buffered(), 0);
    }

    #[test]
    fn decoder_oversize_latches_poisoned() {
        let mut d = FrameDecoder::new();
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&(MAX_FRAME_PAYLOAD + 1).to_be_bytes());
        bytes.push(FrameType::Data.value());
        bytes.extend_from_slice(&0u32.to_be_bytes());
        assert!(matches!(d.push(&bytes), Err(FrameError::TooLarge(_))));
        assert!(d.poisoned());
        // Further pushes are rejected without touching state.
        assert!(matches!(d.push(b"junk"), Err(FrameError::TooLarge(_))));
    }

    #[test]
    fn decoder_accumulator_overflow_is_fatal() {
        let mut d = FrameDecoder::new();
        // Header claiming the max payload, then feed past MAX_ACCUM total.
        let mut hdr = Vec::new();
        hdr.extend_from_slice(&MAX_FRAME_PAYLOAD.to_be_bytes());
        hdr.push(FrameType::Data.value());
        hdr.extend_from_slice(&9u32.to_be_bytes());
        d.push(&hdr).unwrap();
        let chunk = vec![0u8; MAX_ACCUM];
        assert!(matches!(
            d.push(&chunk),
            Err(FrameError::TooLarge(_))
        ));
        assert!(d.poisoned());
    }

    #[test]
    fn unknown_frame_type_preserved_verbatim() {
        let f = Frame::new(99, 5, vec![9]);
        let (decoded, _) = Frame::decode(&f.to_bytes()).unwrap();
        assert_eq!(decoded.frame_type, 99);
        assert!(FrameType::from_u8(99).is_none());
    }
}