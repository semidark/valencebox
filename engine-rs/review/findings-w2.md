# W2 — Egress & containment security review

Route: `aihub/deepseek-v4-flash#xhigh` · Read-only. Owned: `vb-workerd`, `vb-egress`, `vb-egress-io`, `vb-proxy`, `vb-config`, `vb-forwards`. Oracles: `sandbox/src/core/egress-proxy.ts`, `config.ts`, `vm-instance.ts`, `port-forwards.ts`, `sandbox/docs/CONFIG.md`.

## Clean-confirmed baseline

`-nic none` on microvm/pc/virt (unconditional); mux-only guest path; UDP/ICMP impossible; proxy binds 127.0.0.1 only; auth→host→port decision order; constant-time token auth; `allowAll` bypasses host filtering only; `allowPorts: []` = unrestricted; default `[80,443]` only when key absent; fail-closed config load (stricter than TS for unknown egress keys; dropped knobs rejected); guest steering via cmdline + fw_cfg (`mount-share.sh` unchanged, `no_proxy=127.0.0.1,localhost,::1`).

## Findings

| ID | Location | Sev | Class | Conf | Description | Recommendation |
|---|---|---|---|---|---|---|
| F1 | `vb-egress-io/src/server.rs:186-187`, `vb-workerd/src/main.rs:620-624`, `session.rs:300-304` | **High** | Dead feature / silent knob | v | `enableMitm: true`, `secrets`, guest-CA-independent MITM CA are **silently inert**: driver hardcodes `secrets: Vec::new()`, `enable_mitm: false`, `NoMitm` leaf provider; `proxy_secrets: None`. MITM machine exists in pure layer but no TLS path, no CA generation. | Wire behind the same keys, or reject `enableMitm:true`/nonempty `secrets` at config load. |
| F2 | `vb-workerd/src/assembly.rs:604-608` (`no_proxy_entries: Vec::new()`); parse `vb-egress/src/config.rs:177`, `no_proxy.rs:173-263` | Medium | Silently-dropped knob | v | `upstreamNoProxy` fully implemented in pure/service layers but **dropped at the wiring point** — user entries ignored; with `upstreamProxy` set, intended direct-dial exemptions chain through the corp proxy. | Pass the resolved no_proxy set into the service. (See master R1 — PARTIAL.) |
| F3 | `assembly.rs:725-761` vs `vb-forwards/src/registry.rs:7-9,136` | Medium | Fail-closed parity | m | Duplicate forward socket names not rejected (raw `UnixListener` bind, first-wins) — oracle throws deterministically. | Route through registry duplicate check before binding. |
| F4 | `vb-workerd/src/main.rs:510` | Medium | Fail-closed parity | v | Any non-`tcp` protocol value other than literal `udp` (e.g. `"sctp"`) silently coerced to TCP; oracle rejects everything not `"tcp"`. | Reject all non-`"tcp"` values. |
| F5 | `vb-workerd/src/main.rs:502-505` | Low | Fail-closed parity | v | `guestPort`/`hostPort` truncated via `as u32` — `22.5` silently becomes 22; oracle requires integers. | Range-check/narrow after integer validation. |
| F6 | `assembly.rs:747` | Low | Resilience | m | Per-connection forward task awaits mux `ready.wait_for` with no deadline. | Mirror oracle open deadline (~30 s). |
| F7 | `vb-workerd/src/main.rs:520-525` | Low | Fail-closed parity | v | Invalid `stopGraceMs` falls back silently via `.ok()`. | Propagate error. |
| F8 | `sandbox/HARDENING.md:124-160` | Medium | Stale doc | v | HARDENING.md still asserts MITM/secret rewriting/CA reuse “implemented” — none exist in the Rust runtime (F1). | Re-scope to the Rust runtime or mark not-implemented. |
| F9 | repo `AGENTS.md` unknown-keys claim | Low | Doc | v | Unknown-key rejection is scoped to `egress`/`portForwards` sub-objects only; top-level unknown keys ignored (matches oracle) — AGENTS.md overstates. | Reword. |
| F10 | `assembly.rs:725-761`, `vb-forwards/src/name.rs:21` | Info | Portability | m | `start_forwards` binds `UnixListener` unconditionally; win32 named-pipe mapping unused → win32 forwards would fail. | `#[cfg(windows)]` transport or fail closed. |
| F11 | `vb-config/src/validate.rs` (dead) vs live validators | Info | Architecture | v | `validate_network_config` is tests-only; validation semantics can drift from `vb-egress`/`vb-forwards` (e.g. TS numeric `name` coercion not reproduced). | Nail coercion semantics in one live validator; delete/gate the dead one. |

## UpstreamNoProxy verdict

Implement in 2 of 3 layers; **dropped in the worker dialect layer** — wiring fix, not a design gap (master R1).

## Honest unverified

No live boot exercised; F3 bind-collision surface not executed; win32/macOS untested; no live run with a real upstream proxy; rate-limiter verified structurally only.
