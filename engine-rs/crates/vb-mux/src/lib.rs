//! vb-mux — transport-independent mux protocol codec + flow/liveness state
//! machine.
//!
//! Rust mirror of the TypeScript oracle `sandbox/src/core/mux-channel.ts`
//! and the wire protocol in `sandbox/docs/mux-protocol.md`: the framed,
//! multiplexed virtio-serial tunnel between the host and the guest
//! `valencebox-mux` daemon.
//!
//! Scope of this crate (state machine + codec only):
//!
//! - [`frame`]: wire framing (u32BE payloadLen + u8 type + u32BE streamId +
//!   payload), incremental decode over fragmented/coalesced buffers, and the
//!   oversize/accumulation failure rules.
//! - [`stream`]: per-stream credit window (256 KiB initial, 64 KiB grant
//!   batches), in-flight accounting, consumer-driven backpressure, and the
//!   FIN/RESET no-echo rules; per-direction id allocation (host odd from 1,
//!   guest even from 2, control id 0).
//! - [`channel`]: dispatch, HELLO/restart semantics, host PING/PONG
//!   liveness with **injected time** (`MuxChannel::tick`) — no async
//!   runtime, no real clock, fully deterministic tests.
//!
//! Deliberately NOT here (separate work items): the socket/chardev adapter
//! that feeds [`MuxChannel::feed`] and drains [`MuxChannel::drain_out`],
//! interop testing against the frozen guest daemon, and the worker control
//! transport reuse (`mux-rpc`).
#![forbid(unsafe_code)]

pub mod channel;
pub mod frame;
pub mod stream;

pub use channel::{
    Event, MuxChannel, Role, PING_INTERVAL_MS, PONG_TIMEOUT_MS, OPEN_TIMEOUT_MS,
};
pub use frame::{
    Frame, FrameDecoder, FrameError, FrameType, FRAME_HEADER_SIZE, MAX_ACCUM,
    MAX_FRAME_PAYLOAD,
};
pub use stream::{Stream, StreamRegistry, MUX_CREDIT_BATCH, MUX_WINDOW, MAX_RECV_BUFFER};