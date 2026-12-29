//! vb-log — bounded log/redaction policy model for ValenceBox.
//!
//! Pure port of the storage/attribution requirements in
//! `docs/rewrite/ARCHITECTURE.md` §5 ("Log/serial/condition storage:
//! explicit size/rotation/admission limits; redaction and attribution") and
//! §6 / `docs/rewrite/contracts.md` CD-09 (nonce diagnostic hygiene: keep
//! nonce material out of diagnostic logs and markers). The legacy tagged
//! logger this models is `sandbox/src/core/logger.ts` (`[vm:<id>][subsystem]`
//! attribution, `debug|info|warn|error` severity ordering, default level).
//!
//! ## Boundary (deliberate)
//!
//! - **No fs, no clock, no process.** Timestamps are injected by callers;
//!   ring buffers and rotation decisions are computed, never performed.
//!   Real file rotation, sinks and serial-console capture live in the
//!   worker I/O layer and consume these rules.
//! - **No claim of comprehensive resource accounting.** Per ARCHITECTURE.md
//!   §5 the model bounds *entries and bytes it is given*; without
//!   instrumentation it does not prove a global memory ceiling.
//! - Zero third-party dependencies; `#![forbid(unsafe_code)]` (RS-07).
//!
//! ## Modules
//!
//! - [`level`] — severity ordering and threshold filtering (logger.ts).
//! - [`entry`] — `LogEntry` (injected timestamp, subsystem attribution,
//!   redacted flag) and its byte-size accounting.
//! - [`redaction`] — token-list redaction policy with placeholder
//!   conventions, embedded/partial matching, and 32-hex nonce hygiene
//!   (CD-09). Placeholder format echoes the vb-egress `psbx-sec-`
//!   convention without depending on that crate.
//! - [`ring`] — `RingBuffer` with capacity, total-byte cap, and
//!   drop-oldest / drop-newest admission policies.
//! - [`rotation`] — when a log file should rotate, computed from size caps.
//! - [`subsystem`] — hierarchical subsystem filtering (`mux` vs `mux.qmp`).

#![forbid(unsafe_code)]

// The crate is std-hosted but written alloc-only in style (Vec/String/
// format!) so the policy model never reaches for std-only facilities and
// stays portable to a no_std worker host later.
extern crate alloc;

pub mod entry;
pub mod level;
pub mod redaction;
pub mod ring;
pub mod rotation;
pub mod subsystem;

pub use entry::{ByteSized, LogEntry};
pub use level::LogLevel;
pub use redaction::{RedactionPolicy, RedactionRule, Redacted};
pub use ring::{Admission, AdmissionReason, EvictionPolicy, RingBuffer};
pub use rotation::{RotationDecision, RotationPolicy, RotationReason};