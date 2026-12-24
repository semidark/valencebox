# W3 — Mux/RPC control plane review

Route: `aihub/deepseek-v4-flash#xhigh` · Read-only. Owned: `vb-mux`, `vb-mux-io`, `vb-mux-svc`, `vb-rpc`, `vb-rpc-io`, `vb-client`, `vb-workerd-testkit`. Oracle: `sandbox/docs/mux-protocol.md`, `mux-channel.ts`, `client.ts`.

## Findings

| ID | Location | Sev | Class | Conf | Description | Recommendation |
|---|---|---|---|---|---|---|
| F1 | `mux_transport.rs:314-317`; `vb-mux/src/channel.rs:879` | Medium | Test gap (time race) | v | Clock-seed fix **present and correct** (seeds epoch ms before the command loop; expiry math sound), but **no regression test** asserts a freshly opened stream survives the first epoch tick. `open_timeout_expires_pending_open` pre-seeds its clock (t=10 s) and never exercises the zeroed-clock first-tick path. Silent-flake class. | Add pump/channel level test with `now_ms == 0` + first tick; and a `MuxConnector`+fake-worker test. |
| F2 | `vb-bin/src/transport.rs:51` | Medium | Test gap (LineWriter) | v | Flush-per-chunk fix present and correct (`write_all + flush` per chunk). Coverage is only fail-closed-without-socket + ProxyCommand print; **no newline-free binary round-trip test** (exactly the SSH KEX case that broke). | cli.rs integration test pumping binary bytes through `_sshbridge`. |
| F3 | `mux_transport.rs:360, 260-262`; `vb-mux-svc/src/pump.rs:68` | Low-Med | Design deviation | v | Control-plane `Cmd` is unbounded (client + svc pump) while `pump.rs:6-9` claims “all queues are bounded (RS-05)”. Write replies `Ok` after buffering into the unbounded per-id `writes` map — a stalled socket grows it unbounded while callers see success. Read waiters also accumulate. | Bound/credit-aware writes, cap pending reads, or document the deviation. |
| F4 | `mux_transport.rs:354-356, 390-403` | Low-Med | Missing timeout | v | `MuxConnector::connect` never reads `connect_timeout_ms`; `connect_std` blocks in `UnixStream::connect` with no deadline. Oracle’s per-attempt connect budget lost. | Wrap connect in a deadline; map to `TransportError::NoResponse`; test with a hung fake socket. |
| F5 | `vb-mux/src/frame.rs` | Info | Parity confirmed | v | Frame layout, types 1–10, 256 KiB frame / 4 MiB accum guards match `mux-protocol.md`; oversize poisons decoder fail-closed. | Keep. |
| F6 | `vb-rpc/src/session.rs`, `vb-cli/src/exit.rs:29`, rpc-io tests | Info | Parity confirmed | v | Nonce→version gating, `vm.stop` escape hatch, protocol-mismatch exit 6, wrong-nonce / bad-request-id / mismatch-keeps-stop-alive / handshake / stream-gate all mirror oracle + tested. | Keep. |
| F7 | `vb-mux/src/stream.rs`, `mux_transport.rs:267-285` | Info | Parity confirmed | v | 256 KiB window / 64 KiB credit; FIN/RESET no-echo; deferred FIN preserves write→FIN order; departed streams read EOF without hang. | Keep. |
| F8 | `vb-mux-io/src/transport.rs`, `vb-mux-svc/src/pump.rs:46-49`, `vb-rpc-io/src/stream.rs` | Info | Bounded queues hold (host side) | m | Data-path queues bounded (QUEUE_SLOTS=4, MAX_PENDING=4×CHUNK); rpc-io bridge credit-bounded on writes. | Revisit only with F3. |
| F9 | `vb-rpc-io/src/connection.rs:259` | Info | Injected-clock edge | Low | Liveness uses `start.elapsed()`; `last_pong=0` safe because first tick is scheduled at interval. | Optional doc note. |

## Named-fix verdicts

- **Open-expiry/clock-seed fix:** PRESENT + correct; **NOT regression-tested** (F1).
- **ssh-bridge flush fix:** PRESENT + correct; **NOT regression-tested with binary data** (F2).

Server-side data-path queue bounds, frame guards, and the RPC control-plane
contract are faithful to the oracle; no protocol-corruption or unbounded
length-header issue found.

## Honest unverified

No live end-to-end lifecycle; FrameDecoder peak memory not measured; JSON parser nesting/DoS beyond the 1 MiB line cap not exercised; win32 named-pipe lock documented-unported (`vb-rpc-io/src/lib.rs:15-17`, `server.rs:15-17`); CLI fake worker does not exercise `attach`/`fwd:<port>` bridging; `bridge.rs:15` notes `fwd:` → `vb-forwards` wiring is “later”.
