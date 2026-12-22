//! # vb-hash — ValenceBox M1 hash compatibility
//!
//! Byte-exact Rust port of the two hash-input boundaries the M0 corpus freezes
//! (`docs/rewrite/hash-boundary.md`), driven by the 19 captured records under
//! `docs/rewrite/fixtures/records/`:
//!
//! - **Config generation** — `configGenerationOf` (12-hex digest of
//!   `JSON.stringify(stable(host))`), `sandbox/src/core/spec.ts:175-189`.
//!   Pure functions live in [`config`], [`serialize`], [`number`], [`jsstr`]
//!   and [`parse`].
//! - **Base hash** — `computeBaseHash` digest body (64-hex), plus the pure
//!   pieces of the manifest-shortcut (`baseUpgradeHint`) and cheap
//!   self-attestation (`verifyBaseImage`) paths, `sandbox/src/core/registry.ts`.
//!   Pure functions live in [`base`] and [`hash`].
//!
//! ## Contract (`docs/rewrite/hash-boundary.md` §2, §5) — what was reproduced
//!
//! - Two-phase object key enumeration: canonical integer-index keys ascending,
//!   then remaining keys in JS default-sort (UTF-16 code-unit) order
//!   (HASH-C5: `"9","10","02"`).
//! - Arrays never canonicalized (HASH-C6); `undefined` object members omitted
//!   (HASH-C4) vs `undefined` array members → `null` (HASH-C10).
//! - ECMA-262 `Number::toString(10)` formatting: `-0` → `"0"`, `1e21` →
//!   `"1e+21"`, `1e-7` → `"1e-7"`, large integers emitted in full
//!   (HASH-C7d/C12); nonfinites → `null`.
//! - `JSON.stringify` escaping only: `\"` `\\` control shorts, `\u00XX`,
//!   lone surrogates re-escaped, valid surrogate pairs and non-ASCII raw
//!   UTF-8 (HASH-C7/C9).
//! - Base digest domain `valencebox-base-v1\n<arch>\n` + fixed
//!   `root.qcow2, vmlinuz.bin, initramfs.bin` `<dst>\n<sha256>\n` emission
//!   (HASH-B1..B3); manifest independence (HASH-B4); empty files (HASH-B5).
//! - `verifyBaseImage` stays self-attestation-only (C); the upgrade shortcut
//!   stays an order-sensitive string compare (B).
//!
//! ## Why not serde_json / another JSON crate (`README.md` "Dependencies")
//!
//! Verified via Context7: serde_json's `Value` objects are BTreeMaps (sorted
//! keys — wrong enumeration), `1e999` errors with `NumberOutOfRange` instead
//! of parsing to `Infinity`, and float output uses ryu formatting (no `e+21`
//! sign convention). The whole point of this crate is byte-for-byte hash
//! compatibility, so the value model, parser, key ordering, number formatter
//! and serializer are hand-rolled on top of the single well-scoped dependency
//! `sha2` (API `Sha256::new/update/finalize`, verified via Context7).
//!
//! ## Layering (`hash-boundary.md` §6)
//!
//! All functions here are pure/in-memory. File I/O (streaming multi-GB qcow2
//! hashing, manifest loading, path resolution) lives in the engine/worker I/O
//! layer and feeds these functions.
//!
//! ## Residual gaps (`README.md` "Compatibility gaps")
//!
//! - Shortest-round-trip last-digit ties (how V8 vs Rust breaks a tie when
//!   two equal-length digit strings round-trip) are not fixture-covered.
//! - V8 parse-error detail text for unreadable manifests is not reproduced
//!   verbatim (only the reason prefix is contractual).

#![forbid(unsafe_code)]

pub mod base;
pub mod config;
pub mod hash;
pub mod jsstr;
pub mod number;
pub mod parse;
pub mod serialize;
pub mod value;

pub use base::{Arch, BASE_DOMAIN_PREFIX, BASE_FILES};
pub use config::{
    config_generation_of, config_generation_of_json, config_generation_serialized,
    resolve_host_config, resolve_stop_grace_ms, ConfigError, HOST_CONFIG_VERSION,
};
pub use hash::{sha256_hex, sha256_hex_streamed};
pub use jsstr::JsStr;
pub use parse::{parse, ParseError};
pub use serialize::stable_stringify;
pub use value::Value;
