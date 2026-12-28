//! Mux channel state machine: dispatch, liveness, stream lifecycle.
//!
//! Transport-independent mirror of the host-side `MuxChannel` in
//! `sandbox/src/core/mux-channel.ts`. There is no socket here: bytes go in
//! via [`MuxChannel::feed`] and outgoing frames come back out via
//! [`MuxChannel::drain_out`]. Time is injected via [`MuxChannel::tick`]
//! (no async runtime, no timers) so liveness behavior is deterministic.
//!
//! Liveness (host role): PING every [`PING_INTERVAL_MS`] (10 s), PONG
//! required within [`PONG_TIMEOUT_MS`] (30 s); on timeout the channel drops
//! (all streams die). A repeated HELLO means the peer restarted: all streams
//! are destroyed (quietly — no RESET frames) and the channel is fresh.
//! Before the first HELLO the host must not send OPEN frames.

use crate::frame::{Frame, FrameDecoder, FrameError, FrameType};
use crate::stream::{Stream, StreamRegistry};

/// Host ping interval (oracle: PING_INTERVAL_MS).
pub const PING_INTERVAL_MS: u64 = 10_000;
/// Pong timeout (oracle: PONG_TIMEOUT_MS).
pub const PONG_TIMEOUT_MS: u64 = 30_000;
/// Default open-stream timeout (guest boot under TCG is slow).
pub const OPEN_TIMEOUT_MS: u64 = 180_000;

/// Channel role: host allocates odd stream ids and owns PING/PONG liveness;
/// guest allocates even ids, sends HELLO on start, answers PING with PONG.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// Host side (client of the chardev socket).
    Host,
    /// Guest side (the mux daemon).
    Guest,
}

/// What the channel did — drained by the transport adapter via
/// [`MuxChannel::drain_out`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// A frame to write to the transport.
    Frame(Frame),
    /// Peer accepted our OPEN (stream id + target echo for the caller).
    Opened {
        /// Stream id.
        id: u32,
        /// Target the stream was opened for.
        target: String,
    },
    /// Peer refused our OPEN.
    Refused {
        /// Stream id.
        id: u32,
        /// Refusal reason.
        reason: String,
    },
    /// Peer opened a stream toward us; the handler decided.
    StreamIncoming {
        /// Stream id.
        id: u32,
        /// Target string.
        target: String,
    },
    /// Stream released (both FINs exchanged, or reset).
    StreamDone {
        /// Stream id.
        id: u32,
    },
    /// Liveness timeout: drop the channel and all streams.
    LivenessTimeout,
    /// Protocol error: malformed/oversize frame — drop the channel.
    ProtocolError(&'static str),
    /// Peer restarted (repeated HELLO): all streams were destroyed.
    PeerRestarted,
    /// The channel is ready to open streams (HELLO seen, host role).
    Ready,
}

/// Pending host-side open awaiting OPEN_OK/OPEN_FAIL.
#[derive(Debug)]
struct PendingOpen {
    target: String,
    opened_at_ms: u64,
}

/// The mux channel state machine.
pub struct MuxChannel {
    role: Role,
    registry: StreamRegistry,
    decoder: FrameDecoder,
    out: Vec<Event>,
    hello_seen: bool,
    closed: bool,
    now_ms: u64,
    last_pong_ms: u64,
    last_ping_ms: u64,
    pending_opens: Vec<(u32, PendingOpen)>,
    open_handler: Option<Box<OpenHandler>>,
}

/// Incoming-stream decision: return `Some(reason)` to refuse the target.
type OpenHandler = dyn FnMut(&str) -> Option<String>;

impl std::fmt::Debug for MuxChannel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The open handler is a closure and cannot be inspected.
        f.debug_struct("MuxChannel")
            .field("role", &self.role)
            .field("registry", &self.registry)
            .field("hello_seen", &self.hello_seen)
            .field("closed", &self.closed)
            .field("now_ms", &self.now_ms)
            .field("last_pong_ms", &self.last_pong_ms)
            .field("last_ping_ms", &self.last_ping_ms)
            .field("pending_opens", &self.pending_opens)
            .finish_non_exhaustive()
    }
}

impl MuxChannel {
    /// New channel. The guest role emits its HELLO immediately (the daemon
    /// sends HELLO on every start); the host role becomes ready on the
    /// peer's first HELLO.
    #[must_use]
    pub fn new(role: Role) -> MuxChannel {
        let mut ch = MuxChannel {
            role,
            registry: StreamRegistry::new(role == Role::Host),
            decoder: FrameDecoder::new(),
            out: Vec::new(),
            hello_seen: false,
            closed: false,
            now_ms: 0,
            last_pong_ms: 0,
            last_ping_ms: 0,
            pending_opens: Vec::new(),
            open_handler: None,
        };
        if role == Role::Guest {
            ch.emit(Frame::new(
                FrameType::Hello.value(),
                0,
                b"1".to_vec(),
            ));
        }
        ch
    }

    /// Attach an incoming-stream handler (host or guest). The handler
    /// receives the target string and returns `Some(reason)` to refuse.
    pub fn set_open_handler(&mut self, handler: impl FnMut(&str) -> Option<String> + 'static) {
        self.open_handler = Some(Box::new(handler));
    }

    /// Whether the channel may open streams toward the peer. Host role:
    /// only after the peer's HELLO (frames before that are silently dropped
    /// by QEMU while the guest port is closed). Guest role: ready by
    /// construction.
    #[must_use]
    pub fn ready(&self) -> bool {
        self.hello_seen || self.role == Role::Guest
    }

    /// Whether the channel has been closed (liveness timeout or protocol
    /// error). A closed channel emits nothing further.
    #[must_use]
    pub const fn closed(&self) -> bool {
        self.closed
    }

    /// Current injected time in milliseconds.
    #[must_use]
    pub const fn now_ms(&self) -> u64 {
        self.now_ms
    }

    /// Number of live streams.
    #[must_use]
    pub fn stream_count(&self) -> usize {
        self.registry.len()
    }

    /// Feed transport bytes (possibly fragmented/coalesced). Malformed or
    /// oversized frames close the channel with a [`Event::ProtocolError`].
    pub fn feed(&mut self, bytes: &[u8]) {
        if self.closed {
            return;
        }
        match self.decoder.push(bytes) {
            Ok(frames) => {
                for frame in frames {
                    self.dispatch(frame);
                    if self.closed {
                        break;
                    }
                }
            }
            Err(FrameError::TooLarge(len)) => {
                let msg = if len == 0 {
                    "mux accumulator overflow"
                } else {
                    "mux frame too large"
                };
                self.protocol_error(msg);
            }
            Err(FrameError::Incomplete) | Err(FrameError::BadFraming) => {}
        }
    }

    /// Advance injected time and run liveness checks (host role only pings;
    /// both roles expire pending opens). Deterministic: no real clock.
    pub fn tick(&mut self, now_ms: u64) {
        if self.closed {
            return;
        }
        self.now_ms = now_ms;
        self.expire_pending_opens();
        if self.role == Role::Host && self.hello_seen && !self.closed {
            if now_ms.saturating_sub(self.last_pong_ms) > PONG_TIMEOUT_MS {
                self.liveness_timeout();
                return;
            }
            // Ping on interval: emit a PING whenever we are due.
            // (The adapter drives ticks at >= the ping interval; the oracle
            // fires checkPing on a 10 s timer.)
            self.maybe_ping();
        }
    }

    /// Emit a PING if the interval has elapsed since the last one. The
    /// oracle fires this on a 10 s timer; here the adapter drives ticks and
    /// the channel pings at most once per elapsed interval.
    pub fn maybe_ping(&mut self) {
        if self.closed || self.role != Role::Host || !self.hello_seen {
            return;
        }
        if self.now_ms.saturating_sub(self.last_ping_ms) >= PING_INTERVAL_MS {
            self.last_ping_ms = self.now_ms;
            self.emit(Frame::control(FrameType::Ping.value(), 0));
        }
    }

    /// Deliver data to a stream's receive buffer; returns `false` if the
    /// stream is unknown or finished. A peer that pushes past the hard
    /// receive cap ([`crate::stream::MAX_RECV_BUFFER`]) has violated credit
    /// accounting: the stream is torn down with RESET instead of growing the
    /// buffer without bound (H-21). The channel itself stays alive — other
    /// streams are unaffected.
    pub fn stream_data(&mut self, id: u32, payload: &[u8]) -> bool {
        let overflow = self.registry.get(id).is_some_and(|s| {
            !s.fin_received() && !s.is_reset() && s.recv_overflows(payload.len())
        });
        if overflow {
            self.stream_reset(id);
            return false;
        }
        match self.registry.get_mut(id) {
            Some(s) => s.push_received(payload),
            None => false,
        }
    }

    /// Drain bytes for the consumer of a stream; emits a CREDIT frame when
    /// the drained amount reaches the batch size (backpressure release).
    /// Re-evaluates stream release after a non-empty drain: a `DATA`+`FIN`
    /// batch that arrived after the local FIN defers its `StreamDone` until
    /// the final bytes have been delivered here (C-06).
    pub fn stream_read(&mut self, id: u32, max: usize) -> Vec<u8> {
        let Some(s) = self.registry.get_mut(id) else {
            return Vec::new();
        };
        let drained = s.drain(max);
        if !drained.is_empty() {
            if let Some(frame) = s.credit_frame() {
                let n = u32::from_be_bytes([
                    frame.payload[0],
                    frame.payload[1],
                    frame.payload[2],
                    frame.payload[3],
                ]);
                s.record_grant(n);
                self.emit(frame);
            }
            // C-06: the final buffered bytes were just delivered; the release
            // deferred by `stream_fin`/`handle_fin` is decided here, so
            // `StreamDone` never precedes the bytes it would strand.
            self.maybe_release(id);
        }
        drained
    }

    /// Write data on a stream, honoring send credit and the 256 KiB frame
    /// cap. Returns the number of bytes accepted into DATA frames (the rest
    /// stays with the caller — the send side blocks when credit is
    /// exhausted). Emits FIN-ready state via [`MuxChannel::stream_end`].
    pub fn stream_write(&mut self, id: u32, data: &[u8]) -> usize {
        let can_write = match self.registry.get(id) {
            Some(s) => !s.fin_sent() && !s.is_reset(),
            None => false,
        };
        if !can_write {
            return 0;
        }
        let mut written = 0;
        while written < data.len() {
            let n = self.registry.get_mut(id).map_or(0, |s| s.take_credit(data.len() - written));
            if n == 0 {
                break;
            }
            let frame = Frame::new(
                FrameType::Data.value(),
                id,
                data[written..written + n].to_vec(),
            );
            self.emit(frame);
            written += n;
        }
        written
    }

    /// Half-close our write side: emit FIN (after any queued data — the
    /// caller is expected to have drained `stream_write` first, matching
    /// the oracle's write-queue-then-FIN ordering).
    pub fn stream_fin(&mut self, id: u32) {
        if let Some(s) = self.registry.get_mut(id) {
            if !s.fin_sent() && !s.is_reset() {
                s.set_fin_sent();
                self.emit(Frame::control(FrameType::Fin.value(), id));
                self.maybe_release(id);
            }
        }
    }

    /// Abort a stream locally: send RESET unless no-echo rules forbid it.
    pub fn stream_reset(&mut self, id: u32) {
        let send_reset = match self.registry.get(id) {
            Some(s) => s.should_send_reset(),
            None => return,
        };
        if send_reset {
            if let Some(s) = self.registry.get_mut(id) {
                s.set_reset_sent();
            }
            self.emit(Frame::control(FrameType::Reset.value(), id));
        }
        self.registry.remove(id);
        self.out.push(Event::StreamDone { id });
    }

    /// Open a stream toward the peer (host role requires HELLO first).
    /// Returns the allocated stream id, or `None` when the channel is not
    /// ready / closed.
    pub fn open_stream(&mut self, target: &str) -> Option<u32> {
        if self.closed || !self.ready() {
            return None;
        }
        let id = self.registry.allocate();
        self.pending_opens.push((
            id,
            PendingOpen {
                target: target.to_owned(),
                opened_at_ms: self.now_ms,
            },
        ));
        self.emit(Frame::new(
            FrameType::Open.value(),
            id,
            target.as_bytes().to_vec(),
        ));
        Some(id)
    }

    /// Drain pending events (frames and notifications) for the transport
    /// adapter.
    pub fn drain_out(&mut self) -> Vec<Event> {
        std::mem::take(&mut self.out)
    }

    /// The underlying registry (read access for tests/diagnostics).
    #[must_use]
    pub const fn registry(&self) -> &StreamRegistry {
        &self.registry
    }

    fn emit(&mut self, frame: Frame) {
        if !self.closed {
            self.out.push(Event::Frame(frame));
        }
    }

    fn dispatch(&mut self, frame: Frame) {
        match FrameType::from_u8(frame.frame_type) {
            Some(FrameType::Hello) => self.handle_hello(),
            Some(FrameType::Open) => self.handle_open(frame),
            Some(FrameType::OpenOk) => self.handle_open_ok(frame.stream_id),
            Some(FrameType::OpenFail) => self.handle_open_fail(frame),
            Some(FrameType::Data) => {
                self.stream_data(frame.stream_id, &frame.payload);
            }
            Some(FrameType::Fin) => self.handle_fin(frame.stream_id),
            Some(FrameType::Reset) => self.handle_reset(frame.stream_id),
            Some(FrameType::Credit) => self.handle_credit(frame),
            Some(FrameType::Ping) => {
                // Guest replies to PING with PONG.
                self.emit(Frame::control(FrameType::Pong.value(), frame.stream_id));
            }
            Some(FrameType::Pong) => {
                self.last_pong_ms = self.now_ms;
            }
            // Unknown frame type: ignore for forward compatibility.
            None => {}
        }
    }

    fn handle_hello(&mut self) {
        if self.hello_seen {
            // Guest daemon restarted: every previous stream is dead on the
            // peer side. Destroy quietly (no RESET frames) and start fresh.
            self.registry.reset_all();
            self.pending_opens.clear();
            self.out.push(Event::PeerRestarted);
        }
        self.hello_seen = true;
        self.last_pong_ms = self.now_ms;
        self.last_ping_ms = self.now_ms;
        self.out.push(Event::Ready);
    }

    fn handle_open(&mut self, frame: Frame) {
        let id = frame.stream_id;
        // M-16: id 0 is reserved for PING/PONG and each direction owns one
        // id parity (host allocates odd, guest even — so the peer may only
        // open the opposite parity). A zero or wrong-parity id comes from a
        // broken or hostile peer that would collide with our own future
        // allocations: fail the OPEN without registering anything.
        let own_parity = u32::from(self.registry.is_host());
        if id == 0 || id % 2 == own_parity {
            self.emit(Frame::new(
                FrameType::OpenFail.value(),
                id,
                b"invalid stream id".to_vec(),
            ));
            return;
        }
        if self.registry.contains(id) {
            // Duplicate id for a live stream: refuse with RESET.
            self.emit(Frame::control(FrameType::Reset.value(), id));
            return;
        }
        let target = String::from_utf8_lossy(&frame.payload).into_owned();
        let mut stream = Stream::new(id);
        // The handler decides accept/refuse. Without a handler, refuse.
        let refusal = match self.open_handler.as_mut() {
            Some(h) => h(&target),
            None => Some("no handler registered".to_owned()),
        };
        match refusal {
            Some(reason) => {
                stream.abort_quietly();
                stream.release();
                self.emit(Frame::new(
                    FrameType::OpenFail.value(),
                    id,
                    reason.as_bytes().to_vec(),
                ));
            }
            None => {
                self.registry.insert(stream);
                self.emit(Frame::control(FrameType::OpenOk.value(), id));
                self.out.push(Event::StreamIncoming { id, target });
            }
        }
    }

    fn handle_open_ok(&mut self, id: u32) {
        if let Some(pos) = self.pending_opens.iter().position(|(pid, _)| *pid == id) {
            let (_, pending) = self.pending_opens.remove(pos);
            self.out.push(Event::Opened {
                id,
                target: pending.target,
            });
        }
    }

    fn handle_open_fail(&mut self, frame: Frame) {
        let id = frame.stream_id;
        if let Some(pos) = self.pending_opens.iter().position(|(pid, _)| *pid == id) {
            self.pending_opens.remove(pos);
        }
        if let Some(s) = self.registry.get_mut(id) {
            s.abort_quietly();
            s.release();
        }
        self.registry.remove(id);
        let reason = String::from_utf8_lossy(&frame.payload).into_owned();
        self.out.push(Event::Refused { id, reason });
        self.out.push(Event::StreamDone { id });
    }

    fn handle_fin(&mut self, id: u32) {
        if let Some(s) = self.registry.get_mut(id) {
            s.set_fin_received();
            self.maybe_release(id);
        }
        // A FIN for a stream still awaiting OPEN_OK: fail fast instead of
        // hanging until the open timeout (frames are ordered, so a real
        // OPEN_OK would have arrived first).
        if let Some(pos) = self.pending_opens.iter().position(|(pid, _)| *pid == id) {
            self.pending_opens.remove(pos);
            self.out.push(Event::Refused {
                id,
                reason: "closed by peer before open".to_owned(),
            });
        }
    }

    fn handle_reset(&mut self, id: u32) {
        if let Some(s) = self.registry.get_mut(id) {
            // Peer sent RESET: do not answer with frames.
            s.mark_peer_reset();
            s.release();
        }
        self.registry.remove(id);
        if let Some(pos) = self.pending_opens.iter().position(|(pid, _)| *pid == id) {
            self.pending_opens.remove(pos);
        }
        self.out.push(Event::StreamDone { id });
    }

    fn handle_credit(&mut self, frame: Frame) {
        if frame.payload.len() >= 4 {
            let n = u32::from_be_bytes([
                frame.payload[0],
                frame.payload[1],
                frame.payload[2],
                frame.payload[3],
            ]);
            if let Some(s) = self.registry.get_mut(frame.stream_id) {
                s.add_credit(n);
            }
        }
        // Short CREDIT payloads are ignored (oracle: payload.length >= 4).
    }

    /// Release a stream when the exchange is complete (both FINs and every
    /// received byte drained — C-06) or it was reset; emit StreamDone and
    /// drop it from the registry. A release deferred by buffered bytes is
    /// re-evaluated by [`MuxChannel::stream_read`] after each drain.
    fn maybe_release(&mut self, id: u32) {
        let done = self
            .registry
            .get(id)
            .is_some_and(|s| s.exchange_complete() || s.is_reset());
        if done {
            if let Some(s) = self.registry.get_mut(id) {
                s.release();
            }
            self.registry.remove(id);
            self.out.push(Event::StreamDone { id });
        }
    }

    fn expire_pending_opens(&mut self) {
        let mut expired = Vec::new();
        self.pending_opens.retain(|(id, p)| {
            if self.now_ms.saturating_sub(p.opened_at_ms) > OPEN_TIMEOUT_MS {
                expired.push(*id);
                false
            } else {
                true
            }
        });
        for id in expired {
            if let Some(s) = self.registry.get_mut(id) {
                s.abort_quietly();
                s.release();
            }
            self.registry.remove(id);
            self.out.push(Event::Refused {
                id,
                reason: format!("mux open timeout ({}ms)", OPEN_TIMEOUT_MS),
            });
            self.out.push(Event::StreamDone { id });
        }
    }

    fn liveness_timeout(&mut self) {
        self.closed = true;
        self.registry.reset_all();
        self.pending_opens.clear();
        self.out.clear();
        self.out.push(Event::LivenessTimeout);
    }

    fn protocol_error(&mut self, msg: &'static str) {
        self.closed = true;
        self.registry.reset_all();
        self.pending_opens.clear();
        self.out.clear();
        self.out.push(Event::ProtocolError(msg));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream::{MUX_CREDIT_BATCH, MAX_RECV_BUFFER};
    use crate::MAX_FRAME_PAYLOAD;

    fn host() -> MuxChannel {
        MuxChannel::new(Role::Host)
    }

    fn guest() -> MuxChannel {
        MuxChannel::new(Role::Guest)
    }

    /// Collect Frame events from drained output.
    fn frames(ch: &mut MuxChannel) -> Vec<Frame> {
        ch.drain_out()
            .into_iter()
            .filter_map(|e| match e {
                Event::Frame(f) => Some(f),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn guest_sends_hello_on_start() {
        let mut g = guest();
        let out = frames(&mut g);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].frame_type, FrameType::Hello.value());
        assert_eq!(out[0].payload, b"1");
        assert_eq!(out[0].stream_id, 0);
        // Guest role is ready by construction.
        assert!(g.ready());
    }

    #[test]
    fn host_not_ready_before_hello_and_cannot_open() {
        let mut h = host();
        assert!(!h.ready());
        assert!(h.open_stream("proxy").is_none());
        // Feed a HELLO; host becomes ready and may open.
        let hello = Frame::control(FrameType::Hello.value(), 0).to_bytes();
        h.feed(&hello);
        assert!(h.ready());
        assert!(h.open_stream("proxy").is_some());
    }

    #[test]
    fn repeated_hello_resets_streams_quietly() {
        let mut h = host();
        h.feed(&Frame::control(FrameType::Hello.value(), 0).to_bytes());
        h.drain_out();
        let id = h.open_stream("proxy").unwrap();
        h.drain_out();
        assert_eq!(h.stream_count(), 1);
        // Second HELLO: peer restarted.
        h.feed(&Frame::control(FrameType::Hello.value(), 0).to_bytes());
        let events = h.drain_out();
        assert!(events.contains(&Event::PeerRestarted));
        assert_eq!(h.stream_count(), 0);
        // No RESET frames were emitted (quiet destroy).
        assert!(!events.iter().any(|e| matches!(e, Event::Frame(f) if f.frame_type == FrameType::Reset.value())));
        assert!(id >= 1);
    }

    #[test]
    fn open_ok_completes_pending_open() {
        let mut h = host();
        h.feed(&Frame::control(FrameType::Hello.value(), 0).to_bytes());
        h.drain_out();
        let id = h.open_stream("fwd:22").unwrap();
        let open = frames(&mut h);
        assert_eq!(open[0].frame_type, FrameType::Open.value());
        assert_eq!(open[0].payload, b"fwd:22");
        // Peer accepts.
        h.feed(&Frame::control(FrameType::OpenOk.value(), id).to_bytes());
        let events = h.drain_out();
        assert!(events.contains(&Event::Opened {
            id,
            target: "fwd:22".to_owned()
        }));
    }

    #[test]
    fn open_fail_aborts_quietly() {
        let mut h = host();
        h.feed(&Frame::control(FrameType::Hello.value(), 0).to_bytes());
        h.drain_out();
        let id = h.open_stream("proxy").unwrap();
        h.feed(
            &Frame::new(FrameType::OpenFail.value(), id, b"unknown target".to_vec())
                .to_bytes(),
        );
        let events = h.drain_out();
        assert!(events.contains(&Event::Refused {
            id,
            reason: "unknown target".to_owned()
        }));
        // No RESET echo for the aborted stream.
        assert!(!events.iter().any(|e| matches!(e, Event::Frame(f) if f.frame_type == FrameType::Reset.value())));
        assert_eq!(h.stream_count(), 0);
    }

    #[test]
    fn incoming_open_with_handler() {
        let mut h = host();
        h.feed(&Frame::control(FrameType::Hello.value(), 0).to_bytes());
        h.drain_out();
        h.set_open_handler(|target| {
            if target == "share" {
                None
            } else {
                Some("unknown target".to_owned())
            }
        });
        // Guest (even id) opens "share".
        h.feed(
            &Frame::new(FrameType::Open.value(), 2, b"share".to_vec()).to_bytes(),
        );
        let events = h.drain_out();
        assert!(events.contains(&Event::StreamIncoming {
            id: 2,
            target: "share".to_owned()
        }));
        assert!(events.iter().any(|e| matches!(e, Event::Frame(f)
            if f.frame_type == FrameType::OpenOk.value() && f.stream_id == 2)));
        // Refused target -> OPEN_FAIL, no RESET echo.
        h.feed(
            &Frame::new(FrameType::Open.value(), 4, b"nope".to_vec()).to_bytes(),
        );
        let events = h.drain_out();
        assert!(events.iter().any(|e| matches!(e, Event::Frame(f)
            if f.frame_type == FrameType::OpenFail.value() && f.stream_id == 4)));
        assert!(!events.iter().any(|e| matches!(e, Event::Frame(f) if f.frame_type == FrameType::Reset.value())));
    }

    #[test]
    fn incoming_open_without_handler_is_refused() {
        let mut h = host();
        h.feed(&Frame::control(FrameType::Hello.value(), 0).to_bytes());
        h.drain_out();
        h.feed(
            &Frame::new(FrameType::Open.value(), 2, b"proxy".to_vec()).to_bytes(),
        );
        let events = h.drain_out();
        assert!(events.iter().any(|e| matches!(e, Event::Frame(f)
            if f.frame_type == FrameType::OpenFail.value()
            && f.payload == b"no handler registered")));
    }

    #[test]
    fn incoming_open_duplicate_id_gets_reset() {
        let mut h = host();
        h.feed(&Frame::control(FrameType::Hello.value(), 0).to_bytes());
        h.drain_out();
        h.set_open_handler(|_| None);
        h.feed(
            &Frame::new(FrameType::Open.value(), 2, b"share".to_vec()).to_bytes(),
        );
        h.drain_out();
        assert_eq!(h.stream_count(), 1);
        // Same id again -> RESET, stream stays.
        h.feed(
            &Frame::new(FrameType::Open.value(), 2, b"share".to_vec()).to_bytes(),
        );
        let events = h.drain_out();
        assert!(events.iter().any(|e| matches!(e, Event::Frame(f)
            if f.frame_type == FrameType::Reset.value() && f.stream_id == 2)));
        assert_eq!(h.stream_count(), 1);
    }

    #[test]
    fn ping_pong_liveness_host() {
        let mut h = host();
        h.feed(&Frame::control(FrameType::Hello.value(), 0).to_bytes());
        h.drain_out();
        // Tick past the pong timeout without a PONG -> channel drops.
        h.tick(PONG_TIMEOUT_MS + 1);
        let events = h.drain_out();
        assert!(events.contains(&Event::LivenessTimeout));
        assert!(h.closed());
        assert_eq!(h.stream_count(), 0);
    }

    #[test]
    fn pong_refreshes_liveness() {
        let mut h = host();
        h.feed(&Frame::control(FrameType::Hello.value(), 0).to_bytes());
        h.drain_out();
        h.tick(20_000);
        // PONG arrives; now last_pong = 20 s.
        h.feed(&Frame::control(FrameType::Pong.value(), 0).to_bytes());
        h.drain_out();
        h.tick(20_000 + PONG_TIMEOUT_MS);
        assert!(!h.closed());
        h.tick(20_000 + 2 * PONG_TIMEOUT_MS + 1);
        assert!(h.closed());
    }

    #[test]
    fn guest_answers_ping_with_pong() {
        let mut g = guest();
        g.drain_out(); // discard HELLO
        g.feed(&Frame::control(FrameType::Ping.value(), 0).to_bytes());
        let out = frames(&mut g);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].frame_type, FrameType::Pong.value());
        assert_eq!(out[0].stream_id, 0);
    }

    #[test]
    fn host_pings_on_interval() {
        let mut h = host();
        h.feed(&Frame::control(FrameType::Hello.value(), 0).to_bytes());
        h.drain_out();
        h.tick(PING_INTERVAL_MS);
        let out = frames(&mut h);
        assert!(out.iter().any(|f| f.frame_type == FrameType::Ping.value()));
    }

    #[test]
    fn liveness_timeout_ignores_pre_hello() {
        // Before HELLO the host does not ping and does not time out
        // (guest boot under TCG is slow).
        let mut h = host();
        h.tick(10 * PONG_TIMEOUT_MS);
        assert!(!h.closed());
    }

    #[test]
    fn unknown_frame_type_ignored() {
        let mut h = host();
        h.feed(&Frame::control(FrameType::Hello.value(), 0).to_bytes());
        h.drain_out();
        h.feed(&Frame::new(42, 1, b"junk".to_vec()).to_bytes());
        let events = h.drain_out();
        assert!(events.is_empty());
        assert!(!h.closed());
    }

    #[test]
    fn malformed_oversize_frame_closes_channel() {
        let mut h = host();
        h.feed(&Frame::control(FrameType::Hello.value(), 0).to_bytes());
        h.drain_out();
        let mut bad = Vec::new();
        bad.extend_from_slice(&(MAX_FRAME_PAYLOAD + 1).to_be_bytes());
        bad.push(FrameType::Data.value());
        bad.extend_from_slice(&1u32.to_be_bytes());
        h.feed(&bad);
        let events = h.drain_out();
        assert!(events.iter().any(|e| matches!(e, Event::ProtocolError(_))));
        assert!(h.closed());
    }

    #[test]
    fn data_fin_batch_delivers_final_bytes_before_stream_done() {
        // C-06 regression: the peer answers our FIN with DATA+FIN in one
        // read batch. The final bytes must be delivered via stream_read
        // BEFORE StreamDone, and the stream must not be released while
        // bytes are still buffered.
        let mut h = host();
        h.feed(&Frame::control(FrameType::Hello.value(), 0).to_bytes());
        h.drain_out();
        let id = h.open_stream("proxy").unwrap();
        h.feed(&Frame::control(FrameType::OpenOk.value(), id).to_bytes());
        h.drain_out();
        // We half-close first.
        h.stream_fin(id);
        h.drain_out();
        // Peer answers DATA + FIN in a single feed batch.
        let mut batch = Vec::new();
        batch.extend_from_slice(
            &Frame::new(FrameType::Data.value(), id, b"final-bytes".to_vec()).to_bytes(),
        );
        batch.extend_from_slice(&Frame::control(FrameType::Fin.value(), id).to_bytes());
        h.feed(&batch);
        // Both FINs are in, but bytes are buffered: no release yet.
        let events = h.drain_out();
        assert!(!events.contains(&Event::StreamDone { id }));
        assert_eq!(h.stream_count(), 1);
        // Partial drain: still no release while buffered() > 0.
        let part = h.stream_read(id, 5);
        assert_eq!(part, b"final");
        let events = h.drain_out();
        assert!(!events.contains(&Event::StreamDone { id }));
        assert_eq!(h.stream_count(), 1);
        // The remaining bytes arrive, and only then StreamDone.
        let rest = h.stream_read(id, 64);
        assert_eq!(rest, b"-bytes");
        let events = h.drain_out();
        assert!(events.contains(&Event::StreamDone { id }));
        assert_eq!(h.stream_count(), 0);
    }

    #[test]
    fn local_fin_defers_release_until_buffer_drained() {
        // C-06, other order: peer DATA+FIN arrive first, our local FIN
        // comes while the bytes are still buffered.
        let mut h = host();
        h.feed(&Frame::control(FrameType::Hello.value(), 0).to_bytes());
        h.set_open_handler(|_| None);
        h.feed(&Frame::new(FrameType::Open.value(), 2, b"share".to_vec()).to_bytes());
        h.drain_out();
        h.feed(&Frame::new(FrameType::Data.value(), 2, b"tail".to_vec()).to_bytes());
        h.feed(&Frame::control(FrameType::Fin.value(), 2).to_bytes());
        h.stream_fin(2);
        let events = h.drain_out();
        assert!(!events.contains(&Event::StreamDone { id: 2 }));
        assert_eq!(h.stream_count(), 1);
        assert_eq!(h.stream_read(2, 64), b"tail");
        let events = h.drain_out();
        assert!(events.contains(&Event::StreamDone { id: 2 }));
        assert_eq!(h.stream_count(), 0);
    }

    #[test]
    fn oversized_receive_resets_stream_not_channel() {
        // H-21: a peer ignoring credit accounting cannot grow the receive
        // buffer without bound: at MAX_RECV_BUFFER + 1 the stream is RESET
        // and torn down while the channel stays alive.
        let mut h = host();
        h.feed(&Frame::control(FrameType::Hello.value(), 0).to_bytes());
        h.set_open_handler(|_| None);
        h.feed(&Frame::new(FrameType::Open.value(), 2, b"share".to_vec()).to_bytes());
        h.drain_out();
        let max = MAX_FRAME_PAYLOAD as usize;
        h.feed(&Frame::new(FrameType::Data.value(), 2, vec![0u8; max]).to_bytes());
        h.feed(&Frame::new(FrameType::Data.value(), 2, vec![0u8; max]).to_bytes());
        assert_eq!(h.registry().get(2).unwrap().buffered(), MAX_RECV_BUFFER);
        h.feed(&Frame::new(FrameType::Data.value(), 2, vec![0u8; 1]).to_bytes());
        let events = h.drain_out();
        assert!(events.iter().any(|e| matches!(e, Event::Frame(f)
            if f.frame_type == FrameType::Reset.value() && f.stream_id == 2)));
        assert!(events.contains(&Event::StreamDone { id: 2 }));
        assert_eq!(h.stream_count(), 0);
        assert!(!h.closed());
    }

    #[test]
    fn open_with_reserved_or_wrong_parity_id_is_refused() {
        // M-16: id 0 is reserved for PING/PONG and the peer may only open
        // the opposite parity (host role: even ids).
        let mut h = host();
        h.feed(&Frame::control(FrameType::Hello.value(), 0).to_bytes());
        h.set_open_handler(|_| None);
        h.drain_out();
        // Reserved control id -> OPEN_FAIL, nothing registered.
        h.feed(&Frame::new(FrameType::Open.value(), 0, b"share".to_vec()).to_bytes());
        let events = h.drain_out();
        assert!(events.iter().any(|e| matches!(e, Event::Frame(f)
            if f.frame_type == FrameType::OpenFail.value() && f.stream_id == 0)));
        assert!(!events.iter().any(|e| matches!(e, Event::StreamIncoming { .. })));
        assert_eq!(h.stream_count(), 0);
        // Host-parity (odd) id from the peer -> OPEN_FAIL.
        h.feed(&Frame::new(FrameType::Open.value(), 7, b"share".to_vec()).to_bytes());
        let events = h.drain_out();
        assert!(events.iter().any(|e| matches!(e, Event::Frame(f)
            if f.frame_type == FrameType::OpenFail.value()
                && f.stream_id == 7
                && f.payload == b"invalid stream id")));
        assert_eq!(h.stream_count(), 0);
        // Correct parity is still accepted.
        h.feed(&Frame::new(FrameType::Open.value(), 2, b"share".to_vec()).to_bytes());
        let events = h.drain_out();
        assert!(events.contains(&Event::StreamIncoming {
            id: 2,
            target: "share".to_owned()
        }));
        assert_eq!(h.stream_count(), 1);
    }

    #[test]
    fn guest_refuses_even_open_ids_keeps_odd() {
        // M-16, guest role: host opens odd ids; even ids are foreign.
        let mut g = guest();
        g.drain_out(); // HELLO
        g.set_open_handler(|_| None);
        g.feed(&Frame::new(FrameType::Open.value(), 4, b"fwd:22".to_vec()).to_bytes());
        let events = g.drain_out();
        assert!(events.iter().any(|e| matches!(e, Event::Frame(f)
            if f.frame_type == FrameType::OpenFail.value() && f.stream_id == 4)));
        assert_eq!(g.stream_count(), 0);
        g.feed(&Frame::new(FrameType::Open.value(), 3, b"fwd:22".to_vec()).to_bytes());
        let events = g.drain_out();
        assert!(events.contains(&Event::StreamIncoming {
            id: 3,
            target: "fwd:22".to_owned()
        }));
    }

    #[test]
    fn fin_then_fin_releases_without_reset() {
        let mut h = host();
        h.feed(&Frame::control(FrameType::Hello.value(), 0).to_bytes());
        h.drain_out();
        let id = h.open_stream("proxy").unwrap();
        h.feed(&Frame::control(FrameType::OpenOk.value(), id).to_bytes());
        h.drain_out();
        // We half-close.
        h.stream_fin(id);
        let out = frames(&mut h);
        assert!(out.iter().any(|f| f.frame_type == FrameType::Fin.value() && f.stream_id == id));
        assert_eq!(h.stream_count(), 1); // peer FIN not yet seen
        // Peer FIN: exchange complete -> release, no RESET.
        h.feed(&Frame::control(FrameType::Fin.value(), id).to_bytes());
        let events = h.drain_out();
        assert!(events.contains(&Event::StreamDone { id }));
        assert_eq!(h.stream_count(), 0);
        assert!(!events.iter().any(|e| matches!(e, Event::Frame(f) if f.frame_type == FrameType::Reset.value())));
    }

    #[test]
    fn peer_reset_does_not_echo() {
        let mut h = host();
        h.feed(&Frame::control(FrameType::Hello.value(), 0).to_bytes());
        h.drain_out();
        let id = h.open_stream("proxy").unwrap();
        h.feed(&Frame::control(FrameType::OpenOk.value(), id).to_bytes());
        h.drain_out();
        h.feed(&Frame::control(FrameType::Reset.value(), id).to_bytes());
        let events = h.drain_out();
        assert!(events.contains(&Event::StreamDone { id }));
        assert!(!events.iter().any(|e| matches!(e, Event::Frame(f) if f.frame_type == FrameType::Reset.value())));
        assert_eq!(h.stream_count(), 0);
    }

    #[test]
    fn local_reset_sends_reset_once() {
        let mut h = host();
        h.feed(&Frame::control(FrameType::Hello.value(), 0).to_bytes());
        h.drain_out();
        let id = h.open_stream("proxy").unwrap();
        h.feed(&Frame::control(FrameType::OpenOk.value(), id).to_bytes());
        h.drain_out();
        h.stream_reset(id);
        let out = frames(&mut h);
        assert_eq!(
            out.iter().filter(|f| f.frame_type == FrameType::Reset.value()).count(),
            1
        );
        assert_eq!(h.stream_count(), 0);
    }

    #[test]
    fn open_timeout_expires_pending_open() {
        let mut h = host();
        h.feed(&Frame::control(FrameType::Hello.value(), 0).to_bytes());
        h.drain_out();
        // Baseline: advance to 10 s and keep the channel alive with a PONG.
        h.tick(10_000);
        h.feed(&Frame::control(FrameType::Pong.value(), 0).to_bytes());
        h.drain_out();
        let id = h.open_stream("proxy").unwrap();
        h.drain_out();
        // Without PONGs the channel would drop at 30 s (liveness) before any
        // open timeout could fire, so the peer keeps answering PONGs every
        // 30 s. The open (created at t=10 s) must expire at t=190001 ms
        // while the channel stays alive — mirroring the oracle's independent
        // 180 s pending-open timer.
        for t in (40_000..=190_000).step_by(30_000) {
            h.tick(t);
            h.feed(&Frame::control(FrameType::Pong.value(), 0).to_bytes());
            h.drain_out();
        }
        assert_eq!(h.stream_count(), 1);
        h.tick(190_001);
        let events = h.drain_out();
        assert!(events.iter().any(|e| matches!(e, Event::Refused { id: i, .. } if *i == id)));
        assert_eq!(h.stream_count(), 0);
        assert!(!h.closed());
    }

    #[test]
    fn seeded_clock_open_survives_first_epoch_tick() {
        // Regression guard for the clock-seed fix (review W3 F1): pending
        // opens expire on `now_ms - opened_at_ms > OPEN_TIMEOUT_MS`, so an
        // open recorded while the clock is still zeroed (`opened_at_ms == 0`)
        // would expire on the first epoch-scale tick (epoch_ms - 0 is huge).
        // The transport (vb-bin `mux_transport`) therefore seeds the channel
        // clock to epoch ms *before* the command loop can record an open.
        // This test pins the channel-level contract the seed relies on, in
        // the transport's exact order.
        const EPOCH_MS: u64 = 1_798_070_400_000; // 2026-12-24T00:00:00Z

        // The failure mode the seed prevents: an open made on a zeroed clock
        // dies on the first epoch tick. The guest role isolates the open
        // expiry path from host liveness (which would also kill the channel).
        let mut stale = guest();
        let stale_id = stale.open_stream("proxy").unwrap(); // now_ms == 0
        stale.drain_out();
        stale.tick(EPOCH_MS);
        let events = stale.drain_out();
        assert!(events
            .iter()
            .any(|e| matches!(e, Event::Refused { id, .. } if *id == stale_id)));
        assert_eq!(stale.stream_count(), 0);

        // Seeded order (as the transport runs it): tick to epoch ms before
        // HELLO (no liveness side effects yet), then open, then the first
        // command-loop tick. The freshly opened stream must still be live.
        let mut h = host();
        h.tick(EPOCH_MS); // seed; HELLO not seen -> no liveness/ping yet
        h.feed(&Frame::control(FrameType::Hello.value(), 0).to_bytes());
        h.drain_out();
        let id = h.open_stream("proxy").unwrap(); // opened_at_ms = EPOCH_MS
        h.drain_out();
        h.tick(EPOCH_MS + 1_000); // first tick of the command loop
        let events = h.drain_out();
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, Event::Refused { id: r, .. } if *r == id)),
            "fresh open must not expire on the first epoch tick"
        );
        assert!(!events.iter().any(|e| matches!(e, Event::LivenessTimeout)));
        assert_eq!(h.stream_count(), 1);
        assert!(!h.closed());
    }

    #[test]
    fn fin_before_open_ok_fails_fast() {
        let mut h = host();
        h.feed(&Frame::control(FrameType::Hello.value(), 0).to_bytes());
        h.drain_out();
        let id = h.open_stream("proxy").unwrap();
        h.feed(&Frame::control(FrameType::Fin.value(), id).to_bytes());
        let events = h.drain_out();
        assert!(events.iter().any(|e| matches!(e, Event::Refused { id: i, reason }
            if *i == id && reason == "closed by peer before open")));
    }

    #[test]
    fn data_flows_with_credit_backpressure() {
        let mut h = host();
        h.feed(&Frame::control(FrameType::Hello.value(), 0).to_bytes());
        h.set_open_handler(|_| None);
        h.feed(&Frame::new(FrameType::Open.value(), 2, b"share".to_vec()).to_bytes());
        h.drain_out();
        // 300 KiB of DATA on stream 2: all accepted into the receive buffer.
        // The 256 KiB cap applies per frame, so the sender splits into two
        // sub-window frames (the oracle sends DATA <= 64 KiB in practice).
        h.feed(
            &Frame::new(FrameType::Data.value(), 2, vec![0xAB; 256 * 1024]).to_bytes(),
        );
        h.feed(
            &Frame::new(FrameType::Data.value(), 2, vec![0xAB; 44 * 1024]).to_bytes(),
        );
        assert_eq!(h.registry().get(2).unwrap().buffered(), 300 * 1024);
        // Consumer drains everything -> one 64 KiB-granted CREDIT frame.
        let drained = h.stream_read(2, 300 * 1024);
        assert_eq!(drained.len(), 300 * 1024);
        let out = frames(&mut h);
        let credit: Vec<&Frame> = out
            .iter()
            .filter(|f| f.frame_type == FrameType::Credit.value())
            .collect();
        assert_eq!(credit.len(), 1);
        let grant = u32::from_be_bytes([
            credit[0].payload[0],
            credit[0].payload[1],
            credit[0].payload[2],
            credit[0].payload[3],
        ]);
        // received=300KiB, buffered=0 -> grant = 300KiB (>= batch).
        assert_eq!(grant, 300 * 1024);
    }

    #[test]
    fn stalled_consumer_holds_credit() {
        let mut h = host();
        h.feed(&Frame::control(FrameType::Hello.value(), 0).to_bytes());
        h.set_open_handler(|_| None);
        h.feed(
            &Frame::new(FrameType::Open.value(), 2, b"share".to_vec()).to_bytes(),
        );
        h.drain_out();
        // Feed 128 KiB, drain only 1 KiB: buffered (127 KiB) > window/2
        // (128 KiB)? 127 KiB < 128 KiB -> would grant... use 200 KiB feed,
        // drain 1 KiB -> buffered 199 KiB > 128 KiB -> hold.
        let chunk = vec![1u8; 200 * 1024];
        h.feed(
            &Frame::new(FrameType::Data.value(), 2, chunk).to_bytes(),
        );
        let drained = h.stream_read(2, 1024);
        assert_eq!(drained.len(), 1024);
        let out = frames(&mut h);
        assert!(!out.iter().any(|f| f.frame_type == FrameType::Credit.value()));
    }

    #[test]
    fn send_credit_blocks_and_credit_frame_unblocks() {
        let mut h = host();
        h.feed(&Frame::control(FrameType::Hello.value(), 0).to_bytes());
        h.drain_out();
        let id = h.open_stream("proxy").unwrap();
        h.feed(&Frame::control(FrameType::OpenOk.value(), id).to_bytes());
        h.drain_out();
        // Write 300 KiB: only the 256 KiB window goes out.
        let big = vec![7u8; 300 * 1024];
        let written = h.stream_write(id, &big);
        assert_eq!(written, 256 * 1024);
        let out = frames(&mut h);
        let data: Vec<&Frame> = out
            .iter()
            .filter(|f| f.frame_type == FrameType::Data.value())
            .collect();
        let total: usize = data.iter().map(|f| f.payload.len()).sum();
        assert_eq!(total, 256 * 1024);
        // Peer grants credit -> remaining 44 KiB flush.
        h.feed(
            &Frame::new(
                FrameType::Credit.value(),
                id,
                MUX_CREDIT_BATCH.to_be_bytes().to_vec(),
            )
            .to_bytes(),
        );
        h.drain_out();
        let written2 = h.stream_write(id, &big[256 * 1024..]);
        assert_eq!(written2, 44 * 1024);
    }

    #[test]
    fn short_credit_payload_ignored() {
        let mut h = host();
        h.feed(&Frame::control(FrameType::Hello.value(), 0).to_bytes());
        h.drain_out();
        let id = h.open_stream("proxy").unwrap();
        h.feed(&Frame::control(FrameType::OpenOk.value(), id).to_bytes());
        h.drain_out();
        let before = h.registry().get(id).unwrap().send_credit();
        h.feed(
            &Frame::new(FrameType::Credit.value(), id, vec![0, 1]).to_bytes(),
        );
        h.drain_out();
        assert_eq!(h.registry().get(id).unwrap().send_credit(), before);
    }

    #[test]
    fn data_for_unknown_stream_ignored() {
        let mut h = host();
        h.feed(&Frame::control(FrameType::Hello.value(), 0).to_bytes());
        h.drain_out();
        h.feed(
            &Frame::new(FrameType::Data.value(), 99, b"x".to_vec()).to_bytes(),
        );
        assert!(!h.closed());
        assert_eq!(h.stream_count(), 0);
    }

    #[test]
    fn credit_stops_after_peer_fin() {
        let mut h = host();
        h.feed(&Frame::control(FrameType::Hello.value(), 0).to_bytes());
        h.set_open_handler(|_| None);
        h.feed(
            &Frame::new(FrameType::Open.value(), 2, b"share".to_vec()).to_bytes(),
        );
        h.drain_out();
        let chunk = vec![1u8; MUX_CREDIT_BATCH as usize];
        h.feed(
            &Frame::new(FrameType::Data.value(), 2, chunk).to_bytes(),
        );
        // Peer FINs first; draining afterwards must NOT emit CREDIT.
        h.feed(&Frame::control(FrameType::Fin.value(), 2).to_bytes());
        h.drain_out();
        h.stream_read(2, MUX_CREDIT_BATCH as usize);
        let out = frames(&mut h);
        assert!(!out.iter().any(|f| f.frame_type == FrameType::Credit.value()));
    }
}