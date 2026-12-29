// ValenceBox model and wire-DTO layer (M1).
//
// This crate mirrors the responsibility group "Model and wire DTOs" from
// ARCHITECTURE.md §3:
//   - Versioned metadata / wire DTOs and the legacy-parser tolerance of
//     `last-exit` (RS-01, CD-06);
//   - domain newtypes and enums (VM id charset per `spec.ts` VM_ID_RE,
//     StopReason / FailureKind, state kinds);
//   - a minimal dependency-free JSON value model and parser so the wire DTO
//     readers are tolerant (accept extra fields) without relying on a JSON
//     dependency.
//
// Hard constraints (enforced):
//   - `#![no_std]` + alloc-only: this layer cannot touch the filesystem,
//     environment, process spawning, GUI, or an async runtime. That is the
//     real, compile-enforced boundary the plan requires — not just a rule
//     stated in prose.
//   - `#![forbid(unsafe_code)]` also enforced at the workspace lint level
//     (RS-07). No unsafe anywhere in host code.
//   - Zero third-party dependencies in this crate.
#![no_std]
#![forbid(unsafe_code)]
extern crate alloc;

pub mod domain;
pub mod dto;
pub mod json;
