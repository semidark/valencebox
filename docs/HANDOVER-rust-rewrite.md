# HANDOVER — TypeScript → Rust rewrite (core first, then GUI)

- **Date:** 2026-12-19
- **Repo state:** worktree `~/.local/share/opencode/worktree/d8dd0c/calm-canyon`, detached HEAD at `3325546` ("docs: handover for the Windows leg of the engine-decoupling gate"). **No code changes made in this session** — this document is the only new file.
- **Status:** decisions locked (below), codebase recon done, detailed plan NOT yet written. The next agent's job is to run the analysis team and produce the full rewrite plan.

## 1. Goal

The product owner wants to retire TypeScript: **rewrite the core engine in Rust first, then replace the Electron app**. Motivation is maintainability/performance preference, not a specific defect. Reference point they cited: OpenCode's Rust desktop rewrite.

## 2. Decisions locked by the product owner (do not re-litigate)

| # | Decision | Choice |
|---|----------|--------|
| 1 | Core language | **Rust** |
| 2 | GUI after core | **Tauri** (reuse current renderer UI, drop bundled Chromium) |
| 3 | Compatibility | **All four promises kept** (see §4): existing VMs keep working, same config format, same `vb` behavior/exit codes, guest image untouched |
| 4 | Strategy | **Incremental / strangler-fig** — swap one module at a time, product stays shippable throughout. No big-bang branch. |
| 5 | Analysis team | **4 subagents on model `qwen-4-35b`** (not available in the session that wrote this doc; it IS available to the pickup agent). Charters in §7. |

## 3. Recon (measured 2026-12-19)

| Area | Files | Lines | Notes |
|---|---|---|---|
| `sandbox/src/core` | 23 | 7,241 | the rewrite target |
| `sandbox/src/cli` (`vb.ts`) | 1 | 679 | |
| `sandbox/src/main` (Electron shell) | 3 | 450 | already a pure client |
| `sandbox/src/renderer` | 2 | 308 | + vendored xterm.js UMD |
| `sandbox/test` | 31 | 7,378 | **the acceptance gate — keep green** |
| `sandbox/guest` | 14 | 1,985 | guest-mux daemon is **already Rust** |

Core modules (`sandbox/src/core/`): `arbitration, client, egress-proxy, guest-profile, http-share, logger, mux-channel, mux-rpc, paths, port-forwards, pty-channel, qemu, qmp, registry, seed, shutdown, spec, state, transports, vm-instance, vm-manager, worker-main, workspace` + `src/config.ts`.

## 4. The compatibility contract (what "we didn't break anything" means)

These are the frozen surfaces the Rust core must reproduce byte-for-byte / behavior-for-behavior:

1. **`worker.sock` RPC** — verbs `vm.hello/get/start/stop` + attach/forwards (`worker-main.ts`, `client.ts`, `mux-rpc.ts`). This is the seam: Electron and `vb` are peers over it. A Rust worker is invisible to both if the protocol holds.
2. **Mux wire protocol** — `sandbox/docs/mux-protocol.md`; host side `mux-channel.ts`, guest side `guest/guest-mux/` (Rust, **stays untouched** per decision 3).
3. **State-dir layout** — `~/.local/share/valencebox`, one dir per VM, `meta.json` = versioned `VmSpec` (`registry.ts`, `spec.ts`). Existing VMs must boot under the new engine.
4. **`sandbox.config.json` schema** — fail-closed validation, exact error behavior (`config.ts`, `docs/CONFIG.md`).
5. **`vb` CLI verbs + exit-code contract** — `docs/vb-cli.md`; includes `__sshbridge` ProxyCommand behavior.
6. **Guest boot contract** — kernel cmdline keys (`valencebox.proxy_port/proxy_token/share_port/secrets`), fw_cfg entries, fixed guest relay ports (proxy 3128, share 8081, tproxy 3129, fake-DNS 53), `-nic none` + virtserialport shape. Golden test: `test/golden-args.unit.ts`.
7. **QEMU invocation** — microvm/pc/virt mapping in `guest-profile.ts`, pinned QEMU under `resources/qemu/<platform>/`.

## 5. Why this is feasible incrementally

- The engine already runs **out of Electron**, one detached worker per VM; Electron and `vb` are socket clients. Rewriting the core needs **zero UI changes** until the Tauri phase.
- Guest side is already Rust and frozen → the mux protocol gives a stable, documented, cross-language test boundary (`test/guest-mux.integration.ts` already drives real daemon ↔ host channel).
- Existing suites map 1:1 to acceptance gates: `test:unit` (incl. golden-args, boundary), `test:egress[:integration]`, `test:share`, `test:cli`, `test:worker.integration`, `test:boot[:strict[:portable]]`, `test:multi-vm-isolation`, `test:qmp`.

## 6. Draft module order (strangler sequence — team must validate/adjust)

Each step ships behind the same `worker.sock` contract; TS and Rust workers can coexist per-VM during migration (the state dir is the registry; the worker binary is chosen at spawn time).

1. `config.ts` + `paths.ts` (pure, fail-closed parsing — easy first win, contract §4.4)
2. `spec.ts` / `state.ts` / `registry.ts` (state-dir truth, `meta.json` compat)
3. `mux-channel.ts` + `mux-rpc.ts` (port the guest-mux framing to host side; validate against `guest-mux.integration`)
4. `egress-proxy.ts` (biggest module; policy + CONNECT + MITM + upstream chaining)
5. `http-share.ts` (WebDAV) + `workspace.ts` (unison orchestration) + `port-forwards.ts`
6. `guest-profile.ts` + `qemu.ts` + `qmp.ts` (golden-args test is the gate)
7. `worker-main.ts` + `client.ts` + `transports.ts` (the cutover: Rust worker binary replaces `dist/core/worker-main.js` via `spawnWorker`)
8. `vb.ts` CLI (exit-code contract test is the gate)
9. Electron shell (`src/main`) — keep as-is until Tauri phase
10. **Tauri phase:** new Rust app reusing `renderer/` assets + xterm vendor; replaces `main.ts`/`preload.ts` IPC with Tauri commands over the same client library.

## 7. Analysis team brief (run 4 subagents on `qwen-4-35b`, then synthesize)

Each agent gets this handover doc + `AGENTS.md` as context. Deliverables are short markdown reports.

1. **Contract auditor** — enumerate every frozen surface in §4 from actual source (RPC verb payloads, mux frame format, `meta.json` fields, config keys + validation errors, exit codes, cmdline/fw_cfg strings). Output: `docs/rewrite/contracts.md` as the normative checklist.
2. **Rust architecture agent** — map each core module to a Rust crate layout (workspace under e.g. `engine-rs/`), pick the stack: tokio, serde, rcgen/rustls (MITM CA/leaf — replaces `selfsigned`/`@peculiar/x509`), WebDAV server choice, QMP client, pty, unison process orchestration. Flag modules with weak Rust ecosystems and mitigations. Output: crate graph + dependency risk table.
3. **Test-strategy / cross-validation agent** — define how the TS suites gate the Rust port: which tests run unchanged against the Rust worker (they speak sockets/CLIs, so most do), golden-file capture for QEMU args and mux frames, dual-run (TS vs Rust worker on same fixtures) harness, boot-gate matrix (`ACCEL`, `GUEST_ARCH`). Output: per-module acceptance criteria + CI plan.
4. **Sequencing/risk agent** — validate §6, define per-step cutover + rollback (state-dir marker for which engine owns a VM), coexistence rules (can a TS-spawned VM be stopped by a Rust worker?), Windows specifics (SAC/Authenticode for new Rust binaries, unix-socket vs loopback-TCP transports), Tauri migration risks (xterm vendor, tray, serial console bridge). Output: sequenced milestone plan with rollback per step.

Synthesis: merge into `docs/rewrite/PLAN.md`.

## 8. Open questions for the team (unresolved here)

- Does `spawnWorker`'s Node-24 pin (`findNodeBinary`, engine-strict) simply disappear when the worker is a native binary? (Expected yes — confirm nothing else needs Node at runtime.)
- MITM parity: `@peculiar/x509` leaf issuance ↔ Rust equivalent performance/behavior; `test:egress:integration` currently needs `NODE_TLS_REJECT_UNAUTHORIZED=0` — port should not inherit that hack.
- WebDAV: adopt an existing Rust server crate vs port `http-share.ts` semantics (auth/CRUD/traversal tests in `test/share.test.ts` are the spec).
- Dual-engine coexistence during migration: same `worker.sock` protocol, but is `meta.json` sufficient to record which binary owns a VM?
- Tauri: reuse `renderer/index.html` + vendored xterm UMD as-is vs light rework; `test:ui` stub contract (`UiStatus`) must survive.

## 9. How to pick up

```sh
cd sandbox && npm install && npm run build && npm test   # baseline green before any change
```

Then: launch the four subagents (§7) on `qwen-4-35b`, synthesize `docs/rewrite/PLAN.md`, and start with step §6.1. Do not touch `sandbox/guest/` (frozen by decision 3).
