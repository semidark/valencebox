//! Pure, test-consumed state/policy/egress transformations (M1).
//!
//! This crate depends only on `vb-model`. Its purpose is to enforce a real
//! dependency boundary — and a data boundary — in the direction the plan
//! requires: transforms take already-validated domain types (never raw wire),
//! and no I/O, environment access, process spawning, GUI, or async runtime is
//! reachable here. Everything is a deterministic pure function, so the native
//! worker and CLI can share the exact same code the tests exercise.
//!
//! Hashing (`configGenerationOf`, `computeBaseHash`, …) is deliberately NOT
//! implemented here; that is the ownable output of a different work item and
//! must remain a separate library with its own fixtures.
#![forbid(unsafe_code)]

pub mod egress;
pub mod start_block;
pub mod state;
