# W6 — Sync, infra & code-quality sweep

Route: `llama-cpp/qwen-4-35b#xhigh` · Read-only. Owned: `vb-sync`, `vb-arbitrate`, `vb-hash`, `vb-paths`, `vb-log`, `vb-transform`, `vb-cli`, test trees, `gates/*.md`, READMEs, PLAN.md. (Workspace = **40 members**, not 42.)

## Findings

| ID | Location | Sev | Class | Conf | Description | Recommendation |
|---|---|---|---|---|---|---|
| F-01 | `vb-bin/src/cli.rs:423-440` vs `vb.ts:277-303` | Medium | Parity — **UNDOCUMENTED** | v | `vb ls` lacks the TS “(config changed)” drift marker (no `configGeneration` compare); conditions rendering is at parity. | Add host-gen compare via existing `vb_hash::config_generation_of`; document if deferred. |
| F-02 | `vb-workerd/src/rpc.rs:260-263,438-450` | Medium | Parity (vm.get) | v | `conditions` always empty (gap comment), no `egressStats`; `selfStats` lacks `muxStreams`/`proxyConnections` (TS caps conditions at 32). Ripples into `vb ls` condition lines + UI. | Implement counters; create a central gap doc. |
| F-03 | `vb-workerd/src/main.rs:271-279` | Low-Med | Observability (documented) | v | 30 s stats line prints `muxStreams=n/a proxyConns=n/a` vs real counters. Same root cause as F-02. | Close with F-02. |
| F-04 | `cli.rs:846-851` (rebuild), `733-738` (attach), `818-819` (logs -f), `756-758` (ssh) | Medium | Scope gap (documented) | v | Native `rebuild` refuses; `attach` refused; `logs -f` prints without following; `ssh` prints ProxyCommand but never spawns ssh. All fail-closed + documented. | Track as M7+ scope. |
| F-05 | `vb-proxy/src/mitm.rs:1-34`; `vb-egress-io/src/server.rs:63-66,187`; `vb-egress/src/config.rs:55,158` | Medium | Gap — trait exposed, impl absent | v | MITM API exposed (re-exported, `leaf_outcome`, `MitmConnect`, `submit_mitm_request`), but only `NoMitm` refuses (501 for https before wiring); no CA/leaf-gen crate exists; `enableMitm` parsed but IO layer hardcodes `false`. Fail-closed direction (explicit refusal). | Implement behind the trait or reject `enableMitm:true` at config load. (Master H1.) |
| F-06 | `lock.rs:42-43,105-107`; `vb-rpc-io/src/{server.rs:17,lib.rs:52}` | Medium | Platform gap (documented) | v | win32 named-pipe lock unimplemented (`UnsupportedPlatform`); RPC Unix-socket-only → win32 worker blocked (separate from SAC signing). | win32 spike; document win32 as CLI/registry-only meanwhile. |
| F-07 | `upstream.rs`, `no_proxy.rs`, `config.rs:58`, `service.rs:148` | Info | Parity — pure/service layers CLOSED | v | upstreamNoProxy parse/validate + runtime match + loopback-direct all implemented/tested in the service layer. **Caveat: worker wiring drops it (W2-F2 → PARTIAL).** | Wire it (see master R1). |
| F-08 | `engine-rs/README.md:7` vs 40 crate dirs; `:81-83` vs gates | Low-Med | Doc drift | v | README says “25 crates integrated” (actual 40) and implies M6 gates “remain” (they’re 17/17, twice recorded). | Update; point to gates/m6-results.md. |
| F-09 | `engine-rs/Cargo.toml:4-5` | Low | Doc drift | v | “nothing here pulls a third-party crate” stale: 13 crates pin `tokio =1.55.0`, `vb-hash` uses `sha2 =0.10`. | Update header. |
| F-10 | `Cargo.toml:9-10` | Low | Doc drift | v | “crate-level `forbid(unsafe_code)` … in every member” — 6 members lack the attribute (covered via workspace `[lints]`; `vb-qemu-proc` deliberately `warn` for its kill boundary). | Correct comment; document the exception. |
| F-11 | `vb-qemu-proc`, `vb-mux-svc`, `vb-serial-io` Cargo.tomls | Low | Doc drift | v | Comments claim standalone empty `[workspace]` tables “so the root manifest is NOT modified” — no such tables exist; all are members. | Delete/fix comments. |
| F-12 | `vb-egress-io` (~11 sites) vs `vb-workerd/src/rpc.rs:230-233` | Low | Robustness / consistency | v | Mutex-poison `.expect(...)` panic-propagation inconsistent with `PoisonError::into_inner` elsewhere. | One policy per crate boundary, documented. |
| F-13 | `vb-model/src/json.rs:17`; `vb-rpc/src/json.rs:11` | Low | Tracked debt | v | TODO(deps): hand-rolled JSON pending serde decision. | Decide; remove TODO. |
| F-14 | `vb-share-http/src/response.rs:17,20,24,192`; `lib.rs:65` | Low | Tracked debt | v | TODO(oracle parity) markers. | Close or promote to gate items. |
| F-15 | `vb-workerd/src/rpc.rs:432` | Low | Dead-code smell | m | `let _ = StopReason::UserStop;` artificial import retention. | Remove. |
| F-16 | `gates/m6-results.md:4-5` vs HEAD | Low | Evidence provenance | v | Gate records at `9253545`/`d4a4af1`; HEAD `9a9dd00` docs-only so code content matches, but not re-run at HEAD. **Resolved by W7 re-running at HEAD.** | Note in README. |
| F-17 | `vb-cli/src/exit.rs` + tests | Info | Parity verified | v | Exit-code contract 0–6 matches `vb.ts` EXIT exactly; every code e2e-tested; refusals pinned by `messages.rs` vs `sandbox/test/cli.test.ts`. | None. |
| F-18 | `cli.rs:879,897`; `usage.rs`; `PLAN.md:110` | Info | Documented deviation | v | M6-R1 `--force-after-uncertain-sync` (7th bool flag vs TS 6) documented in help + PLAN; marker tested. | None. |
| F-19 | `vb-client/src/methods.rs:50-55` | Info | Documented deviation | v | Unknown `reason`/`failure` strings → `None` (typed decode) instead of the oracle’s unchecked cast; state stays strict. | None. |
| F-20 | `cli.rs:463-469` | Info | Documented deviation | v | `create` arbitrates before base import (ordering deviation, documented). | None. |

## Gap-status table (verified — see master for reconciled status)

rebuild/attach/logs-ssh refusals = OPEN (in-code); upstreamNoProxy = PARTIAL at wiring (W2-F2 overrides the service-layer closure here); MITM CA = PARTIAL (trait only, knob inert); win32 pipe lock = OPEN; egressStats/conditions = OPEN; stats n/a = OPEN; **NEW: `vb ls` config-changed marker missing = UNDOCUMENTED (F-01)**.

## Unsafe / panic / todo inventory

- **Unsafe:** exactly one real block — `vb-qemu-proc/src/signal.rs:52` `kill(-pid, sig)`, `#[allow(unsafe_code)]`, crate lint `warn`, rationale in `lib.rs:38`/`signal.rs:9-11`. All other hits are comments/docs/tests.
- **`unwrap`/`expect` (~45 production sites):** majority invariant-guarded with explicit justification (verified samples); ~11 mutex-poison panic sites in `vb-egress-io` (F-12); fail-fast startup panics (argv/lock/boot invariants) plausible and spot-checked.
- **`todo!()`/`unimplemented!()`:** zero in production; hits are a test fixture string + a comment.
- **TODO comments:** F-13, F-14 only. No FIXMEs.
- **Dead-code candidate:** F-15. 40 crates: 37 `[lints] workspace = true`, `vb-egress`/`vb-hash` local forbid, `vb-qemu-proc` warn.

## Verified-good

Exit-code contract + refusal pins (F-17); M6-R1 marker lifecycle + override (F-18); typed `VmGetResult` decode is an improvement over the TS cast (F-19); golden provenance honest (node v24.13.1 captures; create goldens byte-captured from the frozen TS CLI; arbitration suite runs on a deterministic MemoryStore).

## Honest unverified

Nothing compiled/run by this agent; no live behavior; 17/17 is a recorded result (W7 re-ran at HEAD); plain-HTTP secret-header rewriting with MITM off (TS behavior) not traced in Rust — flag for follow-up; dead-code/unused-dep detection needs cargo.
