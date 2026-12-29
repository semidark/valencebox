# vb-qemu-proc

Adapter that runs the **staged QEMU binary as a managed child process**
(M1 engine port). Rust port of the TS oracle's QEMU child lifecycle
(`sandbox/src/core/qemu.ts` `QemuProcess` + worker stop semantics;
`docs/rewrite/worker-entry-design.md` §3 "QEMU child" row: spawn,
kill-group on stop, exit-watch → stopped/failed).

Workspace member of `engine-rs` (listed in the root `members` list; no
standalone `[workspace]` table). Third-party surface (RS-11): `tokio =
"=1.55.0"`.

## What it does

- `QemuChild::spawn(SpawnSpec)` — spawns the **injected** staged binary
  (never `$PATH`) with builder-constructed argv (`vb_qemu::ProcessEnv::build`
  output; argv[0] excluded), a **cleared environment**, `process_group(0)`
  (unix) and `kill_on_drop(true)`.
- `exited()` — await termination → `ExitInfo { code, signal }` (the
  oracle's exit-event shape). Idempotent (cached).
- `force_stop()` — **SIGTERM to the process group** → wait `kill_grace`
  (default 10 s, oracle `stop(timeoutMs = 10_000)` parity) → **SIGKILL to
  the group** → reap. Idempotent.
- `running()` / `pid()` — non-blocking liveness (fuses via `try_wait`, so
  natural exits are observed even uncollected) and the child pid.

## Boundaries / decisions

- **Env policy**: `.env_clear()` + `HOME` passthrough only (when set).
  QEMU is self-contained via argv (images, firmware, serial are explicit
  paths); `HOME` is conventional and harmless; proxy variables can never
  leak (proven by `tests/env_isolation.rs`). **Gap:** the oracle's darwin
  path injects `DYLD_LIBRARY_PATH` for the bundled QEMU libs — this fixed
  policy cannot express that (follow-up if the staged macOS QEMU needs
  it).
- **Process group (unix)**: `process_group(0)` (pgid == child pid) + raw
  `kill(2)` FFI (libc/nix not in the allowed dependency set). The FFI
  wrapper is the crate's single `unsafe` item — a documented **RS-07
  deviation**: the workspace forbids `unsafe_code`, this manifest
  re-declares it as `warn` and confines unsafe to `src/signal.rs`
  (`#[allow(unsafe_code)]`, SAFETY comment).
- **Single-owner handle**: every method takes `&mut self`; no channels or
  reaper task (`tokio::sync` requires the `sync` feature, which is not in
  the allowed set — tokio 1.55.0 gates it in `src/macros/cfg.rs:481`).
  The worker orchestration crate owns one handle per VM and coordinates
  stop/watch from a single task.
- **Drop is a safety net**: `kill_on_drop(true)` — dropping the handle
  SIGKILLs the child. The stop path is `force_stop()` + `exited()`.
- **Runtime context**: `spawn()` must run inside a tokio runtime (Linux
  `rt` uses a pidfd reaper + `PollEvented`, needing the io driver).
- **Windows**: `force_stop()` = `start_kill()` (TerminateProcess) + wait,
  matching the oracle's Node `proc.kill()`. **Gap:** no job objects — a
  QEMU tree with grandchildren is not deterministically killed on win32.

## Tests (`cargo test -q`; no QEMU needed)

Fakes: `/bin/true`, `/bin/false`, `/bin/sh`, `/bin/sleep`.

- `tests/qemu_child.rs` — exit-code capture (0/1/7), signal capture
  (force-stop → SIGTERM 15), SIGKILL escalation past grace (TERM-ignoring
  script → 9, elapsed ≥ grace), idempotent `force_stop`/`exited`,
  `running()` transitions (force-stop + natural exit), pid == `$$`, argv
  passthrough driven by real `vb_qemu` profile fns, `MissingBinary`
  typing, `Stdio::from(File)` plumbing.
- `tests/env_isolation.rs` (own binary — mutates env) — poisoned proxy
  vars never reach the child; `HOME` passed through when set, absent
  when not.
- `tests/process_group.rs` (Linux-only, `/proc`) — a backgrounded
  `sleep 60` inside the child's group is gone after `force_stop`: the
  group kill reaches non-leader members.

## Gaps

- **win32 job objects** (above) — whole-tree kill on Windows is unproven.
- **Process-group test is Linux-only** (`/proc`); the macOS group-kill
  path is the same POSIX `kill(2)` code but is not tested here.
- **`DYLD_LIBRARY_PATH`** (above) — darwin bundled-lib injection is not
  expressible through the fixed env policy.
- **No QMP integration** — this crate owns the process, not the protocol
  (`vb-qmp`/`vb-qmp-io`); the graceful powerdown *before* the SIGTERM
  ladder is the orchestration crate's job (oracle parity: QMP powerdown →
  SIGTERM → SIGKILL).