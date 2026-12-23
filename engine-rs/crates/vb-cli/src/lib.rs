// vb-cli — the pure `vb` CLI layer (design item 35/37).
//
// This crate owns the *decision surface* of the `vb` command-line client
// without performing any I/O:
//
//   - the hand-rolled argv parser mirroring `Args` in `sandbox/src/cli/vb.ts`
//     (verb-everywhere placement, `--flag=value` / `--flag value` / bool
//     flags, `--` passthrough, `-f`/`-y` shorthands);
//   - the [`Verb`] enum and the [`ParsedCommand`] typed command model
//     (argv → command, with fail-closed validation of vm ids, forward names,
//     numeric flags and the `--egress` grammar);
//   - the exit-code contract ([`ExitCode`], `vb.ts` `EXIT`) and the refusal
//     message builders (`messages`) that pin the exact strings asserted by
//     `sandbox/test/cli.test.ts`;
//   - the [`VmCommand`] trait — the intent model a real client (registry +
//     worker-socket + child-spawn adapter) implements in a later work item,
//     plus [`dispatch`] mapping a parsed command to the trait call;
//   - pure helpers asserted by the oracle tests: help text, `egressSummary`
//     and `parseEgressFlag`, and the ssh ProxyCommand string builder.
//
// Hard boundary (ARCHITECTURE.md §3, compiler-enforced):
//   - `#![no_std]` + alloc-only: std (and therefore std::fs, std::env,
//     std::process, std::net, std::io, std::os, the clock) is unreachable
//     from this crate. No file, environment, process, socket or TTY access —
//     those are injected through [`VmCommand`] by the real client.
//   - `#![forbid(unsafe_code)]` (RS-07), also enforced at manifest lint
//     level.
//
// Deliberate divergences from the TS oracle (fail-closed, documented in the
// affected modules): the CLI validates vm ids / forward names at PARSE time
// instead of deferring to registry/socket-path construction, and the typed
// command model requires integral values for `--mem`/`--cpus`/
// `--workspace-mb`. Exit codes are unchanged (tests assert 0/1/2/4 at the
// contract level; 3/5/6 are encoded by the refusal builders).
#![no_std]
#![forbid(unsafe_code)]
extern crate alloc;

pub mod args;
pub mod command;
pub mod dispatch;
pub mod egress;
pub mod exit;
pub mod messages;
pub mod ssh;
pub mod usage;
pub mod validate;
pub mod verb;

pub use vb_model;
