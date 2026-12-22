//! Domain primitives for the ValenceBox model: the VM id newtype and the
//! state/policy enums. Pure — no I/O, no async, no third-party crates.
//!
//! TS oracle: `sandbox/src/core/spec.ts` (VM_ID_RE) and
//! `sandbox/src/core/state.ts` (VmState / StopReason / FailureKind).

mod enums;
mod vm_id;

pub use enums::{EgressPolicy, FailureKind, StopReason, VmState};
pub use vm_id::{VmId, VmIdError};
