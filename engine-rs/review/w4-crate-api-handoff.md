# W4 crate-API handoff — QMP correctness fixes for P15/P16

Date: 2026-12-28 · Author: P07 (qmp-correctness) · Branch: `fix/premerge-qmp-correctness`

Scope fixed here (crate layer only, no `vb-workerd` changes):

- **W4-1** — capability negotiation is now enforced by the session
  (`docs/REVIEW-2026-12-28-pre-merge.md` / `review/findings-w4.md` W4-1).
- **M-11** — unbounded NDJSON line buffer + clean-EOF data loss in the
  transport read path.
- **M-14** — `QmpIo::set_balloon` was ack-only and swallowed QEMU error
  replies (the Option B controller's "no move applied" branch was dead code).

Everything below is the **API contract change** plus the exact consumer
wiring P15 (assembly) and P16 (balloon controller) must apply. The crate
suites are green in isolation; the two consumer suites listed under
"Residuals" are intentionally NOT touched here.

## 1. `vb-qmp::session` — what changed

New public surface (`crates/vb-qmp/src/session.rs`):

| Item | Meaning |
|---|---|
| `NEGOTIATION_COMMAND: &str` | `"qmp_capabilities"` — the only command legal before negotiation. |
| `MAX_LINE_LEN: usize` | 1 MiB cap on the unterminated NDJSON remainder (M-11). |
| `SessionError::NotNegotiated` | `submit` rejection: command sent before the negotiation settled. Message: `"QMP capabilities not negotiated (send qmp_capabilities first)"`. |
| `SessionError::LineOverflow { len, cap }` | teardown error of the M-11 fail-closed path. Message: `"QMP line exceeded {cap} bytes (buffered {len})"`. |
| `QmpSession::negotiated() -> bool` | true once the `qmp_capabilities` reply settled `Ok` on the current transport. Reset by every teardown and every `transport_established` (a new transport requires a new negotiation). |
| `QmpSession::negotiate(timeout_ms)` | convenience `submit(NEGOTIATION_COMMAND, None, timeout_ms)`. |
| `QmpSession::protocol_violation() -> Option<&SessionError>` | sticky violation (currently only `LineOverflow`) that made the session tear itself down inside `feed`. Cleared by the next `transport_established`. |
| `FeedOutcome::negotiated: bool` | the negotiation settled `Ok` this chunk. |
| `FeedOutcome::violation: Option<SessionError>` + `rejected: Vec<Settled>` + `greeting_rejected: bool` | a violation tore the session down mid-`feed`; these carry what the internal teardown rejected (the caller must still close the transport). |

Gate semantics (deliberate, documented deviation from the TS oracle, which
gated `execute` on the socket only):

- `submit(cmd)` with `cmd != qmp_capabilities` before negotiation completes
  → `Err(NotNegotiated)`. Real QEMU enforces exactly this rule on the wire;
  the session now refuses locally instead of sending a command whose
  rejection would be lost (submit is ack-only at the client layer).
- Negotiation completes when the in-flight `qmp_capabilities` command's
  reply settles `Ok`. An **error reply keeps the session unnegotiated**
  (fail-closed). Duplicate `qmp_capabilities` after success is legal
  (idempotent).
- The gate is transport-only, not greeting-gated: `qmp_capabilities` may be
  submitted while the greeting is still pending (mirrors real usage).
- M-11: the cap is checked **after framing** against the unterminated
  remainder, so junk trailing a valid final line is caught in the same
  `feed`. Complete lines are never capped.

## 2. `vb-qmp-io` — what changed

| Item | Meaning |
|---|---|
| `QmpIo::negotiate(timeout_ms) -> Result<(), IoError>` | submits `qmp_capabilities` and resolves when its reply settles: `Ok(())` / `Err(IoError::Qmp)` on an error reply / `Err(IoError::Shutdown)` on teardown. This is the W4-1 primitive for P15. |
| `QmpIo::set_balloon(mb, timeout_ms)` | **signature unchanged, semantics changed**: now settled (M-14). `Ok(())` only on QEMU's success reply; `Err(IoError::Qmp(msg))` when QEMU rejected the command; `Err(IoError::Shutdown)` when a teardown rejected it. Submission-gate errors resolve immediately (see next row). |
| `IoError::NotNegotiated` | new variant: the session's W4-1 gate refused the command at submit time (`submit` / `set_balloon` / `query_balloon` / `guest_stats` all surface it now). |
| `IoError::NotConnected` | unchanged meaning (phase-1 retry or lost connection). |
| `MAX_LINE_LEN`, `NEGOTIATION_COMMAND` | re-exported from `vb_qmp::session`. |
| transport EOF (M-11) | `QmpTransport::read` no longer drops bytes when a clean EOF (`Ok(0)`) lands after data was already drained in the same call: the bytes are delivered first, and only the next read returns `Err("QMP connection closed")`. No consumer change needed — `QmpClient::drain_reads` already feeds each chunk before the next read. |
| run-loop violation teardown (M-11) | after every pump the loop checks `client.session().protocol_violation()`; on a violation it disconnects and ends the stream with `IoEvent::Disconnected`. Outstanding value commands (`query_balloon`/`guest_stats`/settled submits) resolve `IoError::Shutdown`. No consumer change needed beyond treating `Disconnected` as before. |

`IoEvent::Settled`/`Rejected` forwarding is unchanged (settled submits are
additive: the caller gets both the oneshot result and the event).

## 3. P15 wiring — `vb-workerd/src/assembly.rs`

`connect_qmp` currently hand-rolls the negotiation (submit + scan the event
stream for the first settlement, `assembly.rs:955-991`). Replace **lines
961-991** (keep the H4 comment, reworded) with the crate primitive:

```rust
// H4 (review W4-1): negotiate before any command. The session now
// enforces real QEMU's rule locally (every command except
// qmp_capabilities is refused pre-negotiation), and negotiate() is
// settled: it resolves when QEMU's reply lands.
match tokio::time::timeout(Duration::from_secs(5), qmp.negotiate(5_000)).await {
    Err(_) => return Err("qmp: qmp_capabilities negotiate timed out".into()),
    Ok(Ok(())) => {}
    Ok(Err(e)) => return Err(format!("qmp: {e}")),
}
```

Consequences to check in the same change:

- The `Settled` import used only by the deleted settle loop may become
  unused (`use vb_qmp_io::...Settled`).
- The stop-path `qmp.submit("system_powerdown", None, 2_000)`
  (`assembly.rs:771`) now passes the gate because negotiation completed at
  boot; no change needed. If a future path reconnects (fresh transport), it
  must re-negotiate — `negotiated()` resets per transport by design.
- `vb-workerd/tests/assembly.rs` (stop-ordering) drives the fake through
  the real assembly path and already passes unchanged (the fake negotiates
  via assembly).

## 4. P16 wiring — `vb-workerd/src/balloon.rs` (H-12 / M-14 consumer)

`balloon.rs:255-268` already has the correct consumer shape:

- `Ok(())` → apply the move (`current_mb = target_mb`, arm confirm).
- `Err(e)` with `controller_over(&e)` (`Shutdown | NotConnected`) → end.
- other `Err(e)` → log "no move applied", keep `current_mb`.

With settled `set_balloon` this branch is **live**: a QEMU rejection
(`IoError::Qmp`) now lands in the "no move applied" arm instead of the
move being falsely confirmed. Two follow-ups for P16:

1. Decide whether `IoError::NotNegotiated` belongs in `controller_over`
   (`balloon.rs:128-130`). It cannot occur while assembly negotiates at
   boot; if it ever does, the controller currently logs per cycle instead
   of ending. Either add it to the match or leave it as a loud per-cycle
   signal — a deliberate choice, not an oversight left behind here.
2. ~~`vb-workerd/tests/balloon_integration.rs` (7 failing at handoff time):
   its fake peer answers the greeting but never negotiates, so every
   `set_balloon`/`qom-get` now fails the gate.~~ **Closed on this branch**
   (test-only): the harness calls `io.negotiate(2_000)` after
   `await_greeting`, and the recipe's regression landed as
   `rejected_balloon_move_is_retried_not_confirmed` — a `reject_moves`
   peer policy answers `balloon` with an error reply, and the test asserts
   the controller logs "no move applied", records no move, re-issues the
   same target and keeps cycling (the M-14 consumer contract).

## 5. Residuals

| Suite | State | Note |
|---|---|---|
| `vb-qmpclient/tests/client.rs` | **closed on this branch** (12/12) | Test-only change applied as prescribed: `ready_client()` negotiates (submit `qmp_capabilities`, feed its `{"return":{}}` reply, pump), expected ids shifted +1, `submit_during_greeting_pending_is_allowed` now submits `qmp_capabilities` pre-greeting (and asserts ordinary commands stay gate-refused), and `replaced_transport_rejects_old_work_and_reconnects` gained the fresh-transport re-negotiation regression. |
| `vb-workerd/tests/balloon_integration.rs` | **closed on this branch** (9/9) | See §4.2. |
| `vb-qmpclient::QmpClient::set_balloon`/`query_balloon` | ack-only, unchanged | The client-layer helpers stay ack-only (the settled correlation lives in `vb-qmp-io`); no consumer uses them on the worker path. |

## 6. Verification at handoff (real tails in the branch report)

- `cargo test -p vb-qmp -p vb-qmp-io -p vb-workerd-testkit` — green
  (vb-qmp 36, vb-qmp-io 29, testkit 16).
- `cargo clippy -p vb-qmp -p vb-qmp-io -p vb-workerd-testkit --all-targets -- -D warnings` — clean.
- `cargo build --workspace` — clean.
- After the residual closure: `cargo test --workspace` fully green
  (vb-qmpclient 12/12, vb-workerd balloon_integration 9/9 included).
- No real QEMU was run (P07 constraint); all evidence is fake-peer/session
  level, consistent with the finding's "Honest unverified" note.
