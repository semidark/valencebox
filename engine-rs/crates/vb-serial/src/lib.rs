// vb-serial — transport-independent serial-console channel model (host side
// of the serial attach/console bridge).
//
// Pure model only: this crate owns the *decisions* — line framing, bounded
// attach admission, typed console events, console/log redaction — and no I/O
// of any kind. It owns no sockets, no TTY/PTY, no filesystem, no clock and no
// process handling. The production adapter (worker mux `attach` stream /
// chardev plumbing, UI bridge) is a separate concern: it pushes guest bytes
// in via `SerialChannel::feed`, drains the returned `SerialEvent`s, and
// forwards host input through the injected `ByteSink` trait.
//
// Oracle mapping (behavioral references, not mechanical ports):
//   - `sandbox/src/core/transports.ts` — the serial chardev shapes this model
//     eventually feeds (`-chardev socket,...,server,nowait` / `-serial
//     unix:...` / `-serial tcp:127.0.0.1:...`); the transport *allocation*
//     itself is platform I/O and stays outside this crate.
//   - `sandbox/src/core/mux-rpc.ts` + `worker-main.ts` — the `attach` OPEN
//     target: single-attach v1 (`attachActive`), a second concurrent attach is
//     refused, detach on stream close. `AttachRegistry` models exactly this
//     admission (default capacity 1, duplicate-name refusal).
//   - `sandbox/src/main/main.ts` — the Electron serial console bridge
//     (attach stream data → window, window input → stream); the UI adapter
//     that will consume `SerialEvent`s is out of scope here.
//   - `docs/rewrite/ARCHITECTURE.md` §5 — log/serial storage needs explicit
//     size/admission limits, redaction and attribution: `SerialChannelConfig`
//     bounds the line buffer (width overflow policy) and attach sessions,
//     `redact` masks sensitive tokens, and framed lines carry a monotonic
//     sequence number for attribution.
//
// Hard constraints (enforced at compile time, mirroring vb-model/vb-egress):
//   - `#![no_std]` + alloc-only: no `std`, therefore no fs/env/net/process.
//   - `#![forbid(unsafe_code)]` (RS-07), also declared in Cargo.toml.
//   - Zero third-party dependencies.
//
// Known gaps (deliberately out of scope for this crate):
//   - No real PTY/socket/chardev adapter and no mux `attach` stream wiring
//     (those consume this model; see PLAN M4 worker services).
//   - No UI bridge (the Electron/Tauri console widget stays a client).
//   - No serial *log file* storage: `Line` events are the log unit; writing
//     them anywhere is the adapter's bounded responsibility (RS-05 aggregate
//     bounds are per-consumer here).
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod attach;
pub mod channel;
pub mod config;
pub mod events;
pub mod line;
pub mod redact;

pub use attach::{AttachConfig, AttachError, AttachId, AttachRegistry, AttachSessionInfo};
pub use channel::SerialChannel;
pub use config::{LineConfig, LineOverflow, SerialChannelConfig};
pub use events::{ByteSink, SerialEvent};
pub use line::{LineDiscipline, LineOutcome};
pub use redact::{RedactionPolicy, DEFAULT_REDACTION_MARKER, PLACEHOLDER_PREFIX, PLACEHOLDER_TOKEN_LEN};