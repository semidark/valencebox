// vb-worker — transport-independent worker ownership / lifecycle state model.
//
// This crate models the *observable invariants* of the ValenceBox worker
// lifecycle as a deterministic state machine. It is a **state model, not
// native lifecycle interop**: nothing here spawns processes, binds sockets,
// touches the filesystem, reads the environment, advances a clock, or runs
// async work. Liveness, socket state, process discovery, clock progression
// and stage settle times are *injected observations* the caller supplies; the
// crate decides what the ownership/lifecycle logic does with them.
//
// Oracle mapping (every module names its TS oracle):
//
// | module       | oracle                                                     | contracts                          |
// |--------------|------------------------------------------------------------|------------------------------------|
// | `derive`     | `sandbox/src/core/state.ts` (deriveState/stateLine)        | STATE-03, CD-11                    |
// | `marker`     | `worker-main.ts` boot-generation write, `registry.ts` read | STATE-01, CD-09                    |
// | `qemu`       | `sandbox/src/core/qemu.ts:150-161` child lifetime          | LIFE-01, RS-03                     |
// | `handshake`  | `sandbox/src/core/mux-rpc.ts` + `client.ts` session policy | RPC-01..06, CD-01                  |
// | `shutdown`   | `sandbox/src/core/shutdown.ts` coordinator                 | BOOT-02, CD-13, RS-04              |
// | `instance`   | `sandbox/src/core/vm-instance.ts` phases/classification    | BOOT-02, CD-08, CD-13              |
// | `ownership`  | `sandbox/src/core/worker-main.ts` bootstrap sequence       | OWN-01/02, RPC-05, ADDR-01         |
// | `reconcile`  | `sandbox/src/core/registry.ts` reconcile                   | CD-11, LIFE-01                     |
//
// Hard boundary (ARCHITECTURE.md §3, enforced by the compiler):
//   - `#![no_std]` + alloc-only: std (and therefore std::fs, std::env,
//     std::process, std::net, std::thread, std::time, std::os) is unreachable.
//   - `#![forbid(unsafe_code)]` (RS-07), also enforced at manifest lint level.
//   - Zero third-party dependencies; the only dependency is `vb-model` (path).
//
// Non-goals (deliberately NOT modelled here — they belong to other crates or
// to real native code that this model must not pretend to replace):
//   - actual process spawning, signal delivery, socket binding/probing;
//   - the mux wire framing and RPC line codec (see `vb-rpc`/`vb-mux`);
//   - real time, timers, or async execution (the shutdown coordinator runs on
//     an injected virtual clock — RS-04 deadlines are modelled, not scheduled);
//   - filesystem atomicity (tmp+rename is described, never performed);
//   - QEMU argv/cmdline construction or reconcile's process enumeration
//     (reconcile consumes the *observations* enumeration would produce).
#![no_std]
#![forbid(unsafe_code)]
extern crate alloc;

pub mod derive;
pub mod handshake;
pub mod instance;
pub mod marker;
pub mod ownership;
pub mod qemu;
pub mod reconcile;
pub mod shutdown;

pub use vb_model;