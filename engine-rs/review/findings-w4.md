# W4 — QEMU/serial transports & worker lifecycle review

Route: `frmwrk01/qwen3.8-flash-next#xhigh` · Read-only. Owned: `vb-qmp`, `vb-qmp-io`, `vb-qmpclient`, `vb-serial`, `vb-serial-io`, `vb-worker`, `vb-qemu-proc`. Oracles: `sandbox/src/core/vm-instance.ts` (doStop), `sandbox/src/core/{qemu,qmp,client,registry}.ts`, `sandbox/test/qmp.test.ts`.

## Findings

| ID | Location | Sev | Class | Conf | Description | Recommendation |
|---|---|---|---|---|---|---|
| W4-1 | `assembly.rs:648-676` | **High** | QMP correctness / stop fallback | v | Worker **never sends `qmp_capabilities`** after the greeting (oracle negotiates at `qemu.ts:219`). Real QEMU rejects every command pre-negotiation → `balloon` (`:673`) and the stop-path `system_powerdown` fallback (`:510`) are **always rejected silently** (submit is ack-only, rejections dropped by event drain). Mux-unavailable stops burn the full grace and SIGKILL → guest flush skipped → M6-R1 uncertainty. All fakes answer regardless → no test catches it. | Submit + settle `qmp_capabilities` before the QMP milestone; make the fake reject non-negotiated commands. |
| W4-2 | `vb-registry/src/registry.rs:315-318`, `vb-registry-fs/src/lib.rs:197-213,321-324` | **High** | Worker force-kill lifecycle | v | `destroy --force` sends one fire-and-forget SIGTERM and immediately deletes the VM dir. Oracle: SIGTERM → wait ≤15 s → SIGKILL → delete. Rust can unlink overlay under a live QEMU, drop `last-exit` into a deleted dir, and strand an unmatchable QEMU (reconcile reports it `foreign`, never kills it) → **leaked process + disk**. | `kill_worker`: wait for death (bounded), escalate SIGKILL, then return. |
| W4-3 | `vb-registry-fs/src/lib.rs:326-328` | Medium | Orphan reap | v | Reap uses SIGTERM; oracle reaps with **SIGKILL** (`registry.ts:842`), no escalation. | SIGKILL (or TERM→wait→KILL). |
| W4-4 | `vb-workerd/src/main.rs:183-191` | Medium | Stop responsiveness | v | Stop during boot is deferred: select loop swallows `stop.wait()` and keeps awaiting `start` (up to `BOOT_TIMEOUT` = 240 s). Client records spurious stop-uncertainty though the worker eventually stops cleanly. | Break boot wait on stop. |
| W4-5 | `assembly.rs:506-515` | Low | Stop-fallback fidelity | m | QMP fallback waits only for the ack (`QmpIo::submit` ack-only) vs oracle’s full reply ≤2 s; a rejection is indistinguishable from success (masked W4-1). | Correlate settle by session id; surface rejection. |
| W4-6 | `vb-bin/src/spawn.rs:31-36` | Low | Oracle parity | v | Worker log is `<runtime>/worker.log` default mode vs oracle’s `<vm-dir>/logs/worker.log` 0600. | Match path + 0600. |
| W4-7 | `vb-bin/src/spawn.rs:38-48` | Low | win32 | m | Worker spawn not detached/`windowsHide`; moot while win32 lock refuses. | Track with win32 spike. |
| W4-8 | `vb-qemu-proc/src/child.rs:141` vs `vb-worker/src/qemu.rs:10-18` | Low | LIFE-01 nuance | m | `kill_on_drop(true)` kills QEMU on worker **panic** (unwind drops the supervisor), deviating from “worker death leaves QEMU for reconcile”. SIGKILL still orphans correctly; outcome safe, but `reaped` path won’t see panics. | Document or drop `kill_on_drop`. |
| W4-9 | `vb-workerd/src/lock.rs:152-170` | Info | Lock TOCTOU | Low | POSIX stale path EADDRINUSE + probe → unlink + rebind; live-but-overloaded listener could be unlinked. Oracle parity. | None. |
| W4-10 | `assembly.rs:420-431` | Info | Login edge | Low | Login check per Data chunk; a `login:` straddling two chunks could be missed; framed `Line` events + `Lagged` retries make it safe in practice. | Optional rolling tail. |

## Stop-ordering verdict

The ordering itself is **faithful** to `doStop`: mux shutdown stream first (3 s, tunnel-gated), QMP fallback only when the stream failed (never co-signaled; anti-race asserted at `vb-workerd/tests/assembly.rs:257-261`), then wait-exit → force → 5 s, reason classification + idempotence parity. **But** the fallback leg is broken against real QEMU (W4-1) and stop-during-boot is deferred (W4-4), so the data-preservation guarantee holds only on the mux-primary path.

## Honest unverified

W4-1 impact based on the QMP protocol contract + oracle handshake (no QEMU run); guest-side shutdown-flush not observed; gate claims taken at face value (resolved by W7); tokio drop semantics from docs; `vb-mux*` internals and `vb-worker/src/handshake.rs`/`derive.rs` not fully audited.
