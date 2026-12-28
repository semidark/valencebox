//! Per-stream credit accounting and the stream registry.
//!
//! Flow control (sandbox/docs/mux-protocol.md): per-stream credit window of
//! [`MUX_WINDOW`] (256 KiB). A sender may have at most that many uncredited
//! bytes in flight per stream; the receiver grants credit back
//! ([`credit_frame`](StreamRegistry::credit_frame)) in batches of at least
//! [`MUX_CREDIT_BATCH`] (64 KiB), and only for bytes its **consumer** has
//! actually drained — a stalled consumer holds credit, which blocks the peer.
//! Initial credit is implicit: both sides start every stream with a full
//! window (no handshake frame). Granting stops with the stream's data
//! direction: no CREDIT for a stream that was reset or after the peer's FIN
//! has been received.
//!
//! FIN/RESET no-echo semantics: a side that received RESET must not echo
//! RESET; a side that already sent FIN must not follow a peer hangup with
//! RESET. The registry tracks `fin_sent`/`fin_received`/`reset_sent`/
//! `reset_received` per stream and suppresses echoes accordingly.

use crate::frame::{Frame, FrameType, MAX_FRAME_PAYLOAD};
use std::collections::HashMap;

/// Per-stream credit window (bytes in flight before the sender must wait).
pub const MUX_WINDOW: u32 = 256 * 1024;
/// Receiver grants credit back in batches of at least this size.
pub const MUX_CREDIT_BATCH: u32 = 64 * 1024;
/// Hard cap on a stream's buffered receive bytes: one full credit window
/// plus one maximum-size frame. A peer honoring credit accounting can never
/// exceed the window (grants only cover drained bytes), so anything beyond
/// `MUX_WINDOW + MAX_FRAME_PAYLOAD` is a flow-control violation; the channel
/// resets the offending stream instead of growing the buffer without bound
/// (H-21).
pub const MAX_RECV_BUFFER: usize = (MUX_WINDOW + MAX_FRAME_PAYLOAD) as usize;

/// Per-stream state: send credit, receive side, FIN/RESET flags.
#[derive(Debug)]
pub struct Stream {
    /// Stream id.
    pub id: u32,
    /// Send-side credit remaining (bytes the peer may still send to us
    /// without a new grant).
    send_credit: u32,
    /// Received-but-ungranted byte count (receive-side accounting).
    received: u64,
    /// Bytes already covered by a CREDIT grant.
    granted: u64,
    /// Buffered receive bytes not yet drained by the consumer.
    recv_buffer: Vec<u8>,
    /// Our write side sent FIN.
    fin_sent: bool,
    /// Peer's write side sent FIN.
    fin_received: bool,
    /// We sent RESET.
    reset_sent: bool,
    /// Peer sent RESET (or the daemon restarted): never answer with frames.
    reset_received: bool,
    /// Destroyed without sending RESET (e.g. after OPEN_FAIL).
    quiet_abort: bool,
    /// Stream is fully done (both directions closed or reset); release it.
    released: bool,
}

impl Stream {
    /// New stream with the full implicit initial credit window.
    #[must_use]
    pub const fn new(id: u32) -> Stream {
        Stream {
            id,
            send_credit: MUX_WINDOW,
            received: 0,
            granted: 0,
            recv_buffer: Vec::new(),
            fin_sent: false,
            fin_received: false,
            reset_sent: false,
            reset_received: false,
            quiet_abort: false,
            released: false,
        }
    }

    // ---- send side ----

    /// Send-credit remaining for this stream.
    #[must_use]
    pub const fn send_credit(&self) -> u32 {
        self.send_credit
    }

    /// Whether the write side may emit another DATA frame.
    #[must_use]
    pub const fn can_send(&self) -> bool {
        !self.released && !self.reset_sent && self.send_credit > 0
    }

    /// Consume up to `want` bytes of send credit; returns how many were
    /// actually consumed (<= `want`, <= remaining credit).
    pub fn take_credit(&mut self, want: usize) -> usize {
        let n = want.min(usize::try_from(self.send_credit).unwrap_or(0))
            .min(MAX_FRAME_PAYLOAD as usize);
        self.send_credit -= u32::try_from(n).unwrap_or(0);
        n
    }

    /// Apply a CREDIT grant from the peer.
    pub fn add_credit(&mut self, n: u32) {
        self.send_credit = self.send_credit.saturating_add(n);
    }

    /// Whether our write side is finished (FIN sent).
    #[must_use]
    pub const fn fin_sent(&self) -> bool {
        self.fin_sent
    }

    /// Mark our write side as finished. Caller emits the FIN frame.
    pub const fn set_fin_sent(&mut self) {
        self.fin_sent = true;
    }

    /// Whether a RESET frame must be sent for this stream's teardown.
    /// False when the peer already reset (no echo), we already reset, the
    /// abort is quiet, or both FINs were exchanged (exchange complete).
    #[must_use]
    pub const fn should_send_reset(&self) -> bool {
        !(self.reset_sent
            || self.reset_received
            || self.quiet_abort
            || (self.fin_sent && self.fin_received))
    }

    /// Mark that we sent RESET.
    pub const fn set_reset_sent(&mut self) {
        self.reset_sent = true;
    }

    /// Peer sent RESET (or restarted): do not answer with frames.
    pub const fn mark_peer_reset(&mut self) {
        self.reset_received = true;
    }

    /// Destroy without sending RESET (used when OPEN_FAIL already answered).
    pub const fn abort_quietly(&mut self) {
        self.quiet_abort = true;
    }

    // ---- receive side ----

    /// Deliver a DATA payload to the stream buffer. Returns `false` when the
    /// stream is finished/reset and the data must be dropped.
    pub fn push_received(&mut self, payload: &[u8]) -> bool {
        if self.fin_received || self.reset_received || self.released {
            return false;
        }
        if payload.is_empty() {
            return true;
        }
        self.received += u64::try_from(payload.len()).unwrap_or(0);
        self.recv_buffer.extend_from_slice(payload);
        true
    }

    /// Drain up to `max` bytes for the consumer.
    #[must_use]
    pub fn drain(&mut self, max: usize) -> Vec<u8> {
        let n = max.min(self.recv_buffer.len());
        self.recv_buffer.drain(..n).collect()
    }

    /// Bytes currently buffered for the consumer.
    #[must_use]
    pub fn buffered(&self) -> usize {
        self.recv_buffer.len()
    }

    /// Whether delivering `incoming` more bytes would exceed the hard receive
    /// cap ([`MAX_RECV_BUFFER`]). The channel checks this before
    /// [`Stream::push_received`] and resets the offending stream (H-21).
    #[must_use]
    pub fn recv_overflows(&self, incoming: usize) -> bool {
        self.recv_buffer.len().saturating_add(incoming) > MAX_RECV_BUFFER
    }

    /// Mark the peer's write side as finished (FIN received). Returns
    /// `true` the first time. Granting stops with the data direction: after
    /// FIN no CREDIT is ever emitted for this stream.
    pub fn set_fin_received(&mut self) -> bool {
        if self.fin_received {
            return false;
        }
        self.fin_received = true;
        true
    }

    /// Whether the peer's write side is finished.
    #[must_use]
    pub const fn fin_received(&self) -> bool {
        self.fin_received
    }

    /// Whether the stream has been reset (either direction).
    #[must_use]
    pub const fn is_reset(&self) -> bool {
        self.reset_sent || self.reset_received
    }

    /// Release the stream (both directions done).
    pub const fn release(&mut self) {
        self.released = true;
    }

    /// Whether the stream is released and can leave the registry.
    #[must_use]
    pub const fn released(&self) -> bool {
        self.released
    }

    /// Both FINs exchanged **and** every received byte drained by the
    /// consumer: the stream is complete and both sides release it without
    /// RESET. The empty-buffer requirement (C-06) prevents a `DATA`+`FIN`
    /// batch that arrives after the local FIN from releasing the stream with
    /// the final bytes still buffered; `MuxChannel::stream_read` re-evaluates
    /// release once the consumer drains them.
    #[must_use]
    pub const fn exchange_complete(&self) -> bool {
        self.fin_sent && self.fin_received && self.recv_buffer.is_empty()
    }

    // ---- credit granting (receiver side) ----

    /// Build a CREDIT frame if the accumulated drained amount reached the
    /// batch size and the consumer is keeping up. Mirrors the oracle's
    /// `maybeGrant`: hold credit while `buffered > MUX_WINDOW / 2`
    /// (consumer behind), grant `received - granted - buffered` once the
    /// outstanding drained amount reaches [`MUX_CREDIT_BATCH`]. Never emits
    /// for a stream whose data direction is over.
    #[must_use]
    pub fn credit_frame(&self) -> Option<Frame> {
        if self.fin_received || self.reset_received || self.released {
            return None;
        }
        let outstanding = self.received.saturating_sub(self.granted);
        if outstanding < u64::from(MUX_CREDIT_BATCH) {
            return None;
        }
        if self.recv_buffer.len() > usize::try_from(MUX_WINDOW / 2).unwrap_or(0) {
            return None; // consumer behind; hold credit
        }
        let grant = outstanding - u64::try_from(self.recv_buffer.len()).unwrap_or(0);
        if grant < u64::from(MUX_CREDIT_BATCH) {
            return None;
        }
        let grant_u32 = u32::try_from(grant).unwrap_or(u32::MAX);
        let mut payload = Vec::with_capacity(4);
        payload.extend_from_slice(&grant_u32.to_be_bytes());
        Some(Frame::new(FrameType::Credit.value(), self.id, payload))
    }

    /// Record that a CREDIT grant was emitted for `n` bytes.
    pub fn record_grant(&mut self, n: u32) {
        self.granted += u64::from(n);
    }
}

/// The per-direction stream registry: id allocation, credit accounting,
/// FIN/RESET bookkeeping. Ids are unique per direction and never collide:
/// the host allocates odd ids (1, 3, 5 …), the guest allocates even ids
/// (2, 4, 6 …), each incrementing by 2. Id 0 is reserved for PING/PONG.
#[derive(Debug, Default)]
pub struct StreamRegistry {
    streams: HashMap<u32, Stream>,
    next_id: u32,
    host: bool,
}

impl StreamRegistry {
    /// New registry for the given role. Host allocates odd ids from 1,
    /// guest even ids from 2.
    #[must_use]
    pub fn new(host: bool) -> StreamRegistry {
        StreamRegistry {
            streams: HashMap::new(),
            next_id: if host { 1 } else { 2 },
            host,
        }
    }

    /// Whether this registry allocates for the host role (odd ids).
    #[must_use]
    pub const fn is_host(&self) -> bool {
        self.host
    }

    /// Next id to allocate without consuming it.
    #[must_use]
    pub const fn peek_next_id(&self) -> u32 {
        self.next_id
    }

    /// Allocate the next stream id for this direction and create the stream
    /// with the full implicit initial credit window. Wraps at `2^32` back to
    /// the role's base id (oracle: `(nextId + 2) % 0x100000000 || base`).
    pub fn allocate(&mut self) -> u32 {
        let id = self.next_id;
        let base = if self.host { 1 } else { 2 };
        // Wraps at 2^32 back to the role's base id (oracle:
        // `(nextId + 2) % 0x100000000 || base`). A wrap can land on a
        // still-live id (M-16 low note), so skip ids already registered.
        // Peer-opened ids carry the opposite parity (validated by
        // `MuxChannel::handle_open`), so only this direction's own live
        // streams can collide; sweeping the whole parity space (2^31 ids)
        // would require more live streams than memory allows.
        let mut next = self.next_id.wrapping_add(2);
        loop {
            if next == 0 {
                next = base;
            }
            if !self.streams.contains_key(&next) {
                break;
            }
            next = next.wrapping_add(2);
        }
        self.next_id = next;
        self.streams.insert(id, Stream::new(id));
        id
    }

    /// Register an existing stream (peer-opened).
    pub fn insert(&mut self, stream: Stream) {
        self.streams.insert(stream.id, stream);
    }

    /// Look up a stream.
    #[must_use]
    pub fn get(&self, id: u32) -> Option<&Stream> {
        self.streams.get(&id)
    }

    /// Mutable stream lookup.
    pub fn get_mut(&mut self, id: u32) -> Option<&mut Stream> {
        self.streams.get_mut(&id)
    }

    /// Whether the id is registered.
    #[must_use]
    pub fn contains(&self, id: u32) -> bool {
        self.streams.contains_key(&id)
    }

    /// Number of registered streams.
    #[must_use]
    pub fn len(&self) -> usize {
        self.streams.len()
    }

    /// Whether the registry is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.streams.is_empty()
    }

    /// Remove a stream by id (returns it if present).
    pub fn remove(&mut self, id: u32) -> Option<Stream> {
        self.streams.remove(&id)
    }

    /// Destroy every stream: mark peer-gone (no RESET echoes), reject all
    /// pending opens. Used on repeated HELLO (daemon restart) and channel
    /// close. Mirrors the oracle's `resetAll`.
    pub fn reset_all(&mut self) {
        for stream in self.streams.values_mut() {
            stream.mark_peer_reset();
            stream.release();
        }
        self.streams.clear();
    }

    /// Ids of registered streams in no particular order (diagnostics).
    #[must_use]
    pub fn ids(&self) -> Vec<u32> {
        let mut ids: Vec<u32> = self.streams.keys().copied().collect();
        ids.sort_unstable();
        ids
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_allocates_odd_guest_even() {
        let mut host = StreamRegistry::new(true);
        assert_eq!(host.allocate(), 1);
        assert_eq!(host.allocate(), 3);
        assert_eq!(host.allocate(), 5);
        let mut guest = StreamRegistry::new(false);
        assert_eq!(guest.allocate(), 2);
        assert_eq!(guest.allocate(), 4);
    }

    #[test]
    fn id_allocation_wraps_at_2_pow_32() {
        let mut host = StreamRegistry::new(true);
        host.next_id = 0xFFFF_FFFE;
        assert_eq!(host.allocate(), 0xFFFF_FFFE);
        // 0xFFFF_FFFE + 2 wraps to 0 -> base 1 for host.
        assert_eq!(host.peek_next_id(), 1);
        let mut guest = StreamRegistry::new(false);
        guest.next_id = 0xFFFF_FFFE;
        guest.allocate();
        assert_eq!(guest.peek_next_id(), 2);
    }

    #[test]
    fn id_allocation_wrap_skips_live_ids() {
        // M-16 low note: a wrap onto a still-live id must not reuse it.
        let mut host = StreamRegistry::new(true);
        host.insert(Stream::new(1)); // live stream the wrap lands on
        host.next_id = 0xFFFF_FFFE;
        assert_eq!(host.allocate(), 0xFFFF_FFFE);
        // 0xFFFF_FFFE + 2 wraps to 0 -> base 1, but id 1 is live: skip to 3.
        assert_eq!(host.peek_next_id(), 3);
        assert_eq!(host.allocate(), 3);
        assert_eq!(host.len(), 3);
    }

    #[test]
    fn recv_buffer_is_hard_capped() {
        // H-21: the cap is one full window plus one max-size frame.
        assert_eq!(MAX_RECV_BUFFER, (MUX_WINDOW + MAX_FRAME_PAYLOAD) as usize);
        let mut s = Stream::new(1);
        assert!(!s.recv_overflows(MAX_RECV_BUFFER));
        assert!(s.recv_overflows(MAX_RECV_BUFFER + 1));
        assert!(s.push_received(&vec![0u8; MAX_RECV_BUFFER]));
        assert_eq!(s.buffered(), MAX_RECV_BUFFER);
        assert!(s.recv_overflows(1));
        assert!(!s.recv_overflows(0));
    }

    #[test]
    fn exchange_complete_requires_drained_buffer() {
        // C-06: both FINs are not enough — the consumer must have drained
        // every received byte before the stream may be released.
        let mut s = Stream::new(1);
        s.set_fin_sent();
        s.push_received(b"tail");
        s.set_fin_received();
        assert!(!s.exchange_complete(), "buffered bytes block release");
        assert_eq!(s.drain(64), b"tail");
        assert!(s.exchange_complete());
    }

    #[test]
    fn initial_credit_is_full_window() {
        let mut r = StreamRegistry::new(true);
        let id = r.allocate();
        assert_eq!(r.get(id).unwrap().send_credit(), MUX_WINDOW);
        // Sending the full window exhausts credit.
        let s = r.get_mut(id).unwrap();
        assert_eq!(s.take_credit(MUX_WINDOW as usize + 1000), MUX_WINDOW as usize);
        assert_eq!(s.send_credit(), 0);
        assert!(!s.can_send());
        // Credit from the peer reopens the send side.
        r.get_mut(id).unwrap().add_credit(MUX_CREDIT_BATCH);
        assert_eq!(r.get(id).unwrap().send_credit(), MUX_CREDIT_BATCH);
        assert!(r.get(id).unwrap().can_send());
    }

    #[test]
    fn credit_batch_and_backpressure() {
        let mut r = StreamRegistry::new(true);
        let id = r.allocate();
        // 64 KiB received but consumer drains nothing: buffered > window/2
        // -> no grant (consumer behind, hold credit).
        r.get_mut(id).unwrap().push_received(&vec![0u8; 64 * 1024]);
        assert!(r.get(id).unwrap().credit_frame().is_none());
        // Consumer drains everything: grant fires at batch size.
        let _ = r.get_mut(id).unwrap().drain(64 * 1024);
        let frame = r.get(id).unwrap().credit_frame().unwrap();
        assert_eq!(frame.frame_type, FrameType::Credit.value());
        assert_eq!(frame.payload, MUX_CREDIT_BATCH.to_be_bytes());
    }

    #[test]
    fn no_credit_below_batch() {
        let mut r = StreamRegistry::new(true);
        let id = r.allocate();
        r.get_mut(id).unwrap().push_received(&vec![0u8; 1024]);
        let _ = r.get_mut(id).unwrap().drain(1024);
        assert!(r.get(id).unwrap().credit_frame().is_none());
    }

    #[test]
    fn no_credit_after_fin_or_reset() {
        let mut r = StreamRegistry::new(true);
        let id = r.allocate();
        let s = r.get_mut(id).unwrap();
        s.push_received(&vec![0u8; MUX_CREDIT_BATCH as usize]);
        let _ = s.drain(MUX_CREDIT_BATCH as usize);
        assert!(s.credit_frame().is_some());
        // Peer FIN: data direction over, never grant again.
        let mut r2 = StreamRegistry::new(true);
        let id2 = r2.allocate();
        r2.get_mut(id2).unwrap().set_fin_received();
        r2.get_mut(id2).unwrap().push_received(&[0u8; 1]);
        let _ = r2.get_mut(id2).unwrap().drain(1);
        assert!(r2.get(id2).unwrap().credit_frame().is_none());
    }

    #[test]
    fn reset_no_echo_semantics() {
        let mut s = Stream::new(1);
        // Fresh stream would send RESET on teardown.
        assert!(s.should_send_reset());
        // Peer RESET arrived: never echo.
        s.mark_peer_reset();
        assert!(!s.should_send_reset());
        // We sent RESET already: no second RESET.
        let mut s2 = Stream::new(1);
        s2.set_reset_sent();
        assert!(!s2.should_send_reset());
        // Quiet abort (OPEN_FAIL already answered): no RESET.
        let mut s3 = Stream::new(1);
        s3.abort_quietly();
        assert!(!s3.should_send_reset());
        // Both FINs exchanged: no RESET needed.
        let mut s4 = Stream::new(1);
        s4.set_fin_sent();
        s4.set_fin_received();
        assert!(s4.exchange_complete());
        assert!(!s4.should_send_reset());
    }

    #[test]
    fn reset_all_marks_peer_gone_without_echoes() {
        let mut r = StreamRegistry::new(true);
        r.allocate();
        r.allocate();
        assert_eq!(r.len(), 2);
        r.reset_all();
        assert!(r.is_empty());
    }

    #[test]
    fn data_dropped_after_peer_reset() {
        let mut s = Stream::new(1);
        s.mark_peer_reset();
        assert!(!s.push_received(b"x"));
        assert_eq!(s.buffered(), 0);
    }
}