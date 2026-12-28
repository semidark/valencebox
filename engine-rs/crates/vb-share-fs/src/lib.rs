//! ValenceBox **real-filesystem `ShareStore` adapter** — the host workspace
//! directory behind `vb-sharefs`'s `ShareStore` trait.
//!
//! `vb-sharefs` ships the deterministic store model (trait + `MemStore`) and
//! documents "a real workspace-directory adapter is a future milestone (it
//! maps each segment to one host path component and fails closed on symlinks
//! instead of following them)" (`vb_sharefs::store` module docs). This crate
//! is that milestone: [`DiskStore`] is a `std::fs`-backed implementation with
//! no tokio and no third-party dependencies — the share server drives it
//! under its own mutex, so blocking synchronous fs calls are the intended
//! shape (ARCHITECTURE.md §5 resource contract; RUST-STANDARDS RS-05: reads
//! are bounded by file size, listings by directory size).
//!
//! # Containment (the oracle's security property)
//!
//! `sandbox/test/share.test.ts` asserts "nothing is written outside the
//! root" for encoded traversal. [`DiskStore`] keeps that property with two
//! layers:
//!
//! 1. **Root-anchored resolution.** Every [`StorePath`] segment becomes
//!    exactly one host path component. Segments are re-validated at the
//!    adapter boundary (rejecting empty, `.`, `..`, and segments containing
//!    `/`, `\`, or NUL with [`StoreError::Forbidden`]) — manually seeded
//!    segments are `StorePath`'s documented caller-contract, but a real fs
//!    adapter must not trust that contract, so the check lives here.
//! 2. **Fail-closed symlinks.** Every component — including the target — is
//!    inspected with `std::fs::symlink_metadata` (never `metadata`, which
//!    follows links); the first symlink in the chain refuses the operation
//!    with [`StoreError::Symlink`]. This is the deliberate, documented
//!    deviation from the source adapter's `followLinks: true` default (which
//!    *follows* in-tree links and can reach outside the workspace root),
//!    per `vb-sharefs`'s service-layer symlink/traversal-refusal policy.
//!
//! # Error mapping
//!
//! Structural outcomes map exactly onto `vb_sharefs`'s `StoreError`
//! taxonomy — the same one `MemStore` produces, so `ShareFs`'s status
//! mapping (409 `ParentMissing`, 403 `ParentNotCollection`/`Symlink`/
//! `Forbidden`, 405 `Exists`/`WrongKind`, 404 `NotFound`) is unchanged:
//! MKCOL collision → `Exists`, missing parent → `ParentMissing`,
//! non-collection parent → `ParentNotCollection`, read/list over the wrong
//! kind → `WrongKind`, root write/delete → `Forbidden`.
//!
//! # Deliberate limits (gaps, all documented in `disk`)
//!
//! - **No streaming reads.** `ShareStore::read` returns `Vec<u8>`, so a read
//!   buffers the whole file; byte-range/streaming GET is a transport-layer
//!   concern (and a future trait extension), not this adapter's.
//! - **Symlink checks are metadata-level.** A hostile *concurrent* host-side
//!   swap between the `symlink_metadata` walk and the final `open` is not
//!   covered (full protection needs `openat2`/`RESOLVE_NO_SYMLINKS` on
//!   Linux); the workspace is a live host directory, so external mutation is
//!   always possible.
//! - **Unexpected I/O failures (EACCES/ENOSPC/…) map to `StoreError::Forbidden`**
//!   — the taxonomy has no I/O variant, and fail-closed refusal beats a
//!   dishonest 404/405.
//! - **Windows path semantics are covered by `#[cfg(windows)]` tests only**
//!   (case-insensitive identity fallback, reparse-point classification,
//!   reserved-name/ADS refusal, read-only replace — all compiled in but run
//!   only on a native Windows runner); Linux CI exercises the crate on unix,
//!   where symlink-refusal and hardlink-identity tests are `#[cfg(unix)]`,
//!   and macOS must verify the case-only-rename path end to end.
//! - **Atomic writes do not `fsync`.** Temp-file + `rename` in the same
//!   directory is atomic for visibility (the oracle's `writeFileAtomic`
//!   guarantee level); crash durability of the contents is not claimed.
//!   Interrupted writes leave `.vb-sharefs-tmp-*` litter that listings filter
//!   out.
#![forbid(unsafe_code)]

pub mod disk;

pub use disk::{DiskStore, TMP_PREFIX};