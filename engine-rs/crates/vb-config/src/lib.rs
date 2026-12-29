//! vb-config — M1 config slice (PLAN.md M1): a dependency-free Rust mirror
//! of the TS oracle's config surface.
//!
//! Covers `sandbox/src/config.ts` (config LOADING + VALIDATION, lines
//! ~463-586 plus the upstream-chaining parsers) and the host-config default
//! resolution from `sandbox/src/core/spec.ts` (`resolveHostConfig`,
//! `resolveStopGraceMs`).
//!
//! Pure: parsing/validation of strings only. No fs or environment access —
//! file loading and env reads are injected by later adapters (see [`load`]'s
//! `contents: Option` / `read_file` seams; missing file = empty config).
//!
//! Module map:
//!   - [`load`]: fail-closed load + source precedence
//!     (`--config` flag > `VALENCEBOX_CONFIG` env > statedir default).
//!   - [`validate`]: fail-closed network-config validation (dropped knobs,
//!     balloon rename, UDP forwards, port ranges, forward names).
//!   - [`balloon`]: `balloon` controller-block parsing + fail-closed
//!     validation (Rust-only Option B feature; no oracle counterpart).
//!   - [`upstream`]: upstream proxy chaining — a thin facade over the
//!     SINGLE oracle-faithful parser stack in `vb-egress` (M-06,
//!     REVIEW-2026-12-28: config-load must accept exactly what the worker
//!     boot path accepts): `parseUpstreamProxy` / `parseUpstreamNoProxy` /
//!     `matchesUpstreamNoProxy`.
//!   - [`defaults`]: HostConfig resolution + defaults.
//!   - [`js`], [`jsonpos`], [`error`]: the JS-coercion (Value-level
//!     renderers; string-level helpers live in `vb_egress::js`) and
//!     JSON-position helpers and error types they build on.
//!
//! Exact oracle error texts are the contract; documented divergences (WHATWG
//! URL subset, TypeError→ConfigError, V8 wording) are listed per module.

pub mod balloon;
pub mod defaults;
pub mod error;
pub mod js;
pub mod jsonpos;
pub mod load;
pub mod upstream;
pub mod validate;

pub use balloon::{resolve_balloon, validate_balloon};
pub use error::{ConfigError, ConfigLoadError};