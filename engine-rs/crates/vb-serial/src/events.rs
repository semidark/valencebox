// Typed console events and the injected host→guest byte sink.
//
// The event enum is the crate's only observable surface: adapters (worker mux
// `attach` stream, UI bridge, serial log recorder) consume `SerialEvent`s
// returned from `SerialChannel` operations. Events are *returned*, not queued
// inside the model — delivery buffering and its bounds belong to the consumer
// (RS-05: aggregate bounds are per-consumer; the model itself stays bounded
// by construction because output is proportional to input).

use alloc::string::String;
use alloc::vec::Vec;

use crate::attach::AttachId;

/// One observable console/channel event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SerialEvent {
    /// Redacted guest console output chunk (what the live console shows).
    /// May lag slightly across feed boundaries: the redaction carry holds
    /// back at most `max(pattern length) - 1` bytes so a sensitive literal
    /// straddling a chunk boundary is still redacted.
    Data(Vec<u8>),
    /// A framed complete line (redacted, CRLF-normalized), with a monotonic
    /// sequence number for log attribution (ARCHITECTURE.md §5).
    Line { seq: u64, bytes: Vec<u8> },
    /// A partial line reached the width cap under `LineOverflow::Drop` and
    /// `dropped_bytes` were discarded (never silent; the only lossy policy).
    LineOverflow { dropped_bytes: usize },
    /// An attach session was admitted on this serial console.
    Attached { id: AttachId, name: String },
    /// An attach session was detached.
    Detached { id: AttachId },
    /// The guest serial stream reached EOF. Emitted after the redaction carry
    /// and any partial line have been flushed, so consumers see every byte
    /// before the terminal event.
    Eof,
}

/// Host→guest byte sink: the injected transport seam for console *input*
/// (keypresses, pasted text). Production implements this over the mux
/// `attach` stream / QEMU serial chardev; tests implement it with a recorder.
///
/// The model never owns a socket, TTY or pipe (RS-02): writing input is the
/// adapter's job; the channel only forwards it.
pub trait ByteSink {
    /// Write one input chunk to the guest serial. `Err` carries the reason
    /// (transport-level; the channel adds no policy of its own).
    fn write_bytes(&mut self, bytes: &[u8]) -> Result<(), String>;
}