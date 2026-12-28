# HANDOVER — TypeScript → Rust rewrite (core first, then GUI)

> **Superseded — archived 2026-12-28.** The rewrite planned here has since
> been implemented and merged: the Rust product lives in `engine-rs/` and the
> live plan is `docs/rewrite/PLAN.md`. Kept for provenance only; the repo
> state below describes 2026-12-22 (author's worktree paths included), not
> today.

- **Created:** 2026-12-19; **baseline refreshed:** 2026-12-22.
- **Repo state:** worktree `/home/semidark/Projects/valencebox-plan-rust-rewrite`, branch `plan/rust-rewrite`. Fetched `origin/main` at `1f70bc5` ("Merge pull request #17 from semidark/fix/release-win-zip-transport") was merged without conflicts in `b069f1f`. Before this refresh, the branch had one plan commit and lacked 41 commits from main. Original recon was against `3325546`; those measurements and contracts are superseded below.
- **Backup:** branch `backup/plan-rust-rewrite-before-main-20261222` preserves the pre-merge plan tip `cefa417`. The merge preserves published history; no rebase or force-push was used.
- **Status:** owner decisions remain locked; current-main drift reviewed; detailed rewrite plan NOT yet written. This refresh changes documentation only beyond the upstream merge. No Rust implementation or analysis subagents were started.

## 1. Goal

The product owner wants to retire TypeScript: **rewrite the core engine in Rust first, then replace the Electron app**. Motivation is maintainability/performance preference, not a specific defect. Reference point they cited: OpenCode's Rust desktop rewrite.

## 2. Decisions locked by the product owner (do not re-litigate)

| # | Decision | Choice |
|---|----------|--------|
| 1 | Core language | **Rust** |
| 2 | GUI after core | **Tauri** (reuse current renderer UI, drop bundled Chromium) |
| 3 | Compatibility | **All four promises kept** (see §4): existing VMs keep working under current-main rules, same config format, same `vb` behavior/exit codes, guest image untouched by the rewrite. The guest fixes already merged from main are part of the refreshed baseline. |
| 4 | Strategy | **Incremental / strangler-fig** — swap one module at a time, product stays shippable throughout. No big-bang branch. |
| 5 | Analysis team | **4 subagents on model `qwen-4-35b`**. Verify the exact available model ID before launching; availability is not established by this document. Charters in §7. |

## 3. Recon (measured 2026-12-22 after merging current main)

| Area | Files | Lines | Notes |
|---|---|---|---|
| `sandbox/src/core` | 24 | 8,259 | the rewrite target; now includes `sock.ts` |
| `sandbox/src/cli` (`vb.ts`) | 1 | 799 | |
| `sandbox/src/main` (Electron shell) | 3 | 481 | already a pure client |
| `sandbox/src/renderer` | 2 | 325 | + vendored xterm.js UMD |
| `sandbox/test` | 37 | 9,758 | **the acceptance gate — keep green; account for skips** |
| `sandbox/guest` | 14 | 2,228 | guest-mux daemon is **already Rust**; freeze this refreshed baseline |

Counts cover readable text files recursively, excluding binary files. Additional targets outside these areas: `sandbox/src/config.ts` and `sandbox/src/runtime-layout.ts`.

Core modules (`sandbox/src/core/`): `arbitration, client, egress-proxy, guest-profile, http-share, logger, mux-channel, mux-rpc, paths, port-forwards, pty-channel, qemu, qmp, registry, seed, shutdown, sock, spec, state, transports, vm-instance, vm-manager, worker-main, workspace` + `src/config.ts` + `src/runtime-layout.ts`.

## 4. The compatibility contract (what "we didn't break anything" means)

These are the frozen surfaces the Rust core must reproduce byte-for-byte / behavior-for-behavior:

1. **Authenticated worker control RPC** — verbs `vm.hello/get/start/stop` + attach/forwards (`worker-main.ts`, `client.ts`, `mux-rpc.ts`). Every production worker requires the nonce from `worker.pid` in `vm.hello`, on all platforms. Preserve `auth-required` errors, authentication before version checking, and the stop escape hatch after an authenticated version mismatch. The pidfile records `pid`, `nonce`, `startedAt`, and `protocolVersion`; the nonce is host-only and must never enter QEMU argv. Electron and `vb` are peers over this seam.
2. **Mux wire protocol** — `sandbox/docs/mux-protocol.md`; host side `mux-channel.ts`, guest side `guest/guest-mux/` (Rust, **stays untouched** per decision 3).
3. **State-dir layout and base lifecycle** — `~/.local/share/valencebox`, one dir per VM, `meta.json` = versioned VM metadata/spec (`registry.ts`, `spec.ts`). Preserve base hashes, generations, boot-generation markers, and last-exit behavior. Existing VMs remain usable under the current rules: a stale or invalid base refuses boot unless `--allow-base-mismatch` is explicit; `vb rebuild` adopts the current base when import succeeds, updates `baseHash`, regenerates the seed/generation, and discards guest overlay/workspace caches without modifying the canonical host workspace. Current code falls back to the registered base when current-base import fails; the selected base still undergoes integrity checking.
4. **`sandbox.config.json` schema** — fail-closed validation, exact error behavior (`config.ts`, `docs/CONFIG.md`).
5. **`vb` CLI verbs + exit-code contract** — `docs/vb-cli.md`; includes stale-base refusal at exit 2, rebuild/override guidance, `__sshbridge` ProxyCommand behavior, and actionable SSH refusal before spawning subprocesses when the debug key is absent. Packaged installations never ship the `vm-debug` private key; release SSH provisioning remains unimplemented.
6. **Guest boot contract** — kernel cmdline keys (`valencebox.proxy_port/proxy_token/share_port/secrets`), fw_cfg entries, fixed guest relay ports (proxy 3128, share 8081, tproxy 3129, fake-DNS 53), `-nic none` + virtserialport shape, and the added `noresume` argument. Golden test: `test/golden-args.unit.ts`. Freeze the guest including main's cloud-init/apt fixes, terminal/locale/machine-id hygiene, and the 2 s davfs2 readdir heartbeat needed for continuing host-to-guest sync.
7. **QEMU invocation and process lifecycle** — microvm/pc/virt mapping in `guest-profile.ts`, pinned QEMU under `resources/qemu/<platform>/`, WHPX `-cpu host`, accelerator detection, and platform-specific child lifetime/orphan reconciliation. Do not turn the known bare-TCG mapping gap or assumed HVF availability into a promise of working fallback.
8. **Control addressing and lock semantics** — `sock.ts`: POSIX uses `<runtimeDir>/<name>.sock`; Windows uses `\\.\pipe\valencebox-<scope>-<name>`, where scope is the first 16 hex characters of SHA-256 of the lowercased runtime directory. Preserve worker/forward address derivation, exclusive ownership, and platform-specific stale-lock cleanup/rebind behavior. Windows control named pipes are distinct from QEMU's loopback-TCP channel transports.
9. **Packaged runtime layout** — `runtime-layout.ts`: package metadata marker `valenceboxRuntimeLayout: 1` selects sibling QEMU/images roots under the platform resources directory; absence selects development defaults and unsupported values fail closed. CLI precedence stays flag > environment > layout default. Preserve relocation to paths containing spaces, external mutable state, staged-resource-only resolution, and asset/credential allowlists.

### 4.1 Main drift that matters to the rewrite

- **Windows control/lifecycle:** named control pipes, pidfile-nonce authentication, PATH casing support, detached Windows QEMU children, command-line parsing for orphan discovery, WHPX probing/CPU selection, and post-connect channel error handling.
- **Guest baseline:** cloud-init apt suite preservation plus `lsb-release`, SSH PAM/UTF-8 locale, xterm terminal settings, per-VM machine-id hygiene, and the davfs2/unison cache-coherence heartbeat. These were upstream fixes, not permission to change the guest during the rewrite.
- **Base upgrade lifecycle:** stale-base boot refusal exists at both CLI and worker boundaries; rebuild adopts a current base when possible and re-runs default provisioning with a fresh generation.
- **Packaging/CI:** native Linux x64, Windows x64, and macOS arm64 directory packages; explicit runtime layout; pinned install/build toolchain; package validators/smoke fixtures; and Windows zip transport wrapping in the release workflow.
- **Security claims:** carry forward the bounded claims in `sandbox/docs/THREAT-MODEL.md`, `sandbox/HARDENING.md`, `SECURITY.md`, and `CODE_SIGNING.md`. Passing tests is not a security audit. Windows signing/SAC, macOS notarization, and credential-clean guest distribution remain open release concerns.

## 5. Why this is feasible incrementally

- The engine already runs **out of Electron**, one detached worker per VM; Electron and `vb` are socket clients. Rewriting the core needs **zero UI changes** until the Tauri phase.
- Guest side is already Rust and frozen → the mux protocol gives a stable, documented, cross-language test boundary (`test/guest-mux.integration.ts` already drives real daemon ↔ host channel).
- Existing suites supply acceptance behavior: `test:typecheck`, `test:unit` (incl. golden-args, boundary), `test:egress[:integration]`, `test:share`, `test:cli`, `test:package`, `test:worker.integration`, `test:boot[:strict[:portable]]`, `test:multi-vm-isolation`, `test:qmp`, and `test:ui`. Do not assume they run unchanged: many import TS modules or hardcode the Node worker entry. The team must separate reusable protocol/CLI assertions from harness adaptations.
- `npm test` now runs typecheck plus unit, egress, share, CLI, and package suites. A successful umbrella exit is not full coverage when staged QEMU assets are missing. Package fixtures are not live packaged lifecycle tests.

## 6. Draft module order (strangler sequence — team must validate/adjust)

The target cutover seam is the same authenticated worker control contract. TS/Rust coexistence across different VMs is a proposal, not implemented behavior; only one worker may own a VM at a time. Module-by-module shipping needs a concrete integration boundary while TS still owns the worker. The team must design that boundary, binary selection, rollback, and cross-version client compatibility before claiming each port can ship independently.

1. `config.ts` + `paths.ts` + `runtime-layout.ts` (fail-closed parsing and explicit resource/layout precedence, contracts §4.4 and §4.9)
2. `spec.ts` / `state.ts` / `registry.ts` (state-dir truth, `meta.json` compat, stale-base refusal and rebuild behavior)
3. `sock.ts` + `mux-channel.ts` + `mux-rpc.ts` (control addressing, authentication/handshake and framing; validate against RPC tests and `guest-mux.integration`)
4. `egress-proxy.ts` (biggest module; policy + CONNECT + MITM + upstream chaining)
5. `http-share.ts` (WebDAV) + `workspace.ts` (unison orchestration) + `port-forwards.ts`
6. `guest-profile.ts` + `qemu.ts` + `qmp.ts` (golden-args test is the gate)
7. `worker-main.ts` + `client.ts` + `transports.ts` (the cutover: native worker selection, authenticated control/lock compatibility, child lifetime and orphan-reap gates; preserve Node 24 for remaining TS clients/workers)
8. `vb.ts` CLI (exit-code, SSH refusal, resource precedence and packaged CLI gates)
9. Electron shell (`src/main`) — keep as-is until Tauri phase
10. **Tauri phase:** new Rust app reusing `renderer/` assets + xterm vendor; replaces `main.ts`/`preload.ts` IPC with Tauri commands over the same client library.

## 7. Analysis team brief (run 4 subagents on `qwen-4-35b`, then synthesize)

Each agent gets this handover doc + current `AGENTS.md` as context. Also include `sandbox/docs/packaging.md`, `docs/release-pipeline.md`, `sandbox/docs/THREAT-MODEL.md`, `sandbox/HARDENING.md`, and the current source/tests. Deliverables are short markdown reports. This baseline-refresh task does not launch the team.

1. **Contract auditor** — enumerate every frozen surface in §4 from actual source (RPC payloads/authentication/errors, control address derivation, mux frames, metadata/pidfile fields, config/layout validation, exit codes, base upgrades/rebuilds, SSH refusals, cmdline/fw_cfg strings). Output: `docs/rewrite/contracts.md` as the normative checklist.
2. **Rust architecture agent** — map each core module to a Rust crate layout (workspace under e.g. `engine-rs/`), pick the stack: tokio, serde, rcgen/rustls (MITM CA/leaf — replaces `selfsigned`/`@peculiar/x509`), WebDAV server choice, QMP client, pty, unison process orchestration. Flag modules with weak Rust ecosystems and mitigations. Output: crate graph + dependency risk table.
3. **Test-strategy / cross-validation agent** — classify unchanged protocol assertions versus TS-import/worker-entry harness adaptations; define golden captures for QEMU args and mux frames, isolated TS/Rust fixture comparisons, authenticated-client compatibility, base-upgrade and package-layout gates, and boot matrix (`ACCEL`, `GUEST_ARCH`). Distinguish executed, skipped, fixture-only, and live packaged coverage. Output: per-module acceptance criteria + CI plan preserving current fast and release gates.
4. **Sequencing/risk agent** — validate §6, define shippable integration boundaries, per-step cutover + rollback, and ownership/binary-selection rules without casually changing the frozen metadata schema. A different engine must not take over a running VM; clients should control its existing owner through the compatible protocol. Cover Windows named control pipes versus QEMU TCP transports, nonce auth, orphan reaping, SAC/Authenticode, macOS signing/HVF, package relocation, and Tauri renderer/serial/tray risks. Output: sequenced milestone plan with rollback per step.

Synthesis: merge into `docs/rewrite/PLAN.md`.

## 8. Open questions for the team (unresolved here)

- When can the external Node-24 requirement disappear? A native worker alone does not remove it while the TS CLI, Electron client/spawn path, or TS fallback worker still needs Node. Define runtime versus build/test requirements at every milestone.
- MITM parity: `@peculiar/x509` leaf issuance ↔ Rust equivalent performance/behavior; `test:egress:integration` currently needs `NODE_TLS_REJECT_UNAUTHORIZED=0` — port should not inherit that hack.
- WebDAV: adopt an existing Rust server crate vs port `http-share.ts` semantics (auth/CRUD/traversal tests in `test/share.test.ts` are the spec).
- Dual-engine coexistence during migration: how is the worker binary selected for stopped VMs without breaking metadata, exclusive ownership, pidfile nonce authentication, or rollback? What bridge makes intermediate module ports independently shippable?
- Tauri: reuse `renderer/index.html` + vendored xterm UMD as-is vs light rework; `test:ui` stub contract (`UiStatus`) must survive.

## 9. How to pick up

```sh
cd sandbox && npm ci && npm run build && npm test
```

For a cache-only install, `npm ci --offline --no-audit --no-fund` succeeded in this worktree. Do not replace missing staged QEMU with a system binary to make tests pass.

### 9.1 Baseline validation (2026-12-22, Linux, Node 24.13.1 / npm 11.8.0)

- **PASS:** `npm run build` and umbrella `npm test`; executed typecheck, guest profiles/golden arguments, config/state/seed, authenticated mux RPC, port forwards, engine-boundary checks, egress/mux, WebDAV, and package-layout/asset/builder/smoke-fixture/SSH-refusal assertions.
- **Initial run had skips; resolved by staging assets:** copied independent Linux QEMU/firmware files and the x86-64 root/kernel/initramfs/manifest from `/home/semidark/Projects/valencebox/sandbox`. Build scripts, QEMU pin/checksums, and guest input files matched this branch. Source and copied manifest digests verified; QEMU is the pinned 11.1.4 build, and the guest manifest is `ubuntu24.04-2026.12.21`. No rebuild was necessary. Main's used workspace disks, backups, and experiment files were not copied; a fresh 10 GiB virtual workspace qcow2 was created. The development SSH keypair was copied for source boot tests only, with private-key mode 0600; it remains ignored and must never be packaged.
- **PASS after staging, without the earlier skips:** full `npm test`, including registry, reconcile, arbitration, client lifecycle, and CLI assertions for stale-base refusal/rebuild; `npm run package:check` passed all 23 Linux/x86-64 staged-input checks.
- **PASS live strict boot:** `GUEST_ARCH=x86_64 ACCEL=kvm npm run test:boot:strict:portable` used microvm/KVM and reached login in 8.2 s. It verified no NIC except loopback, active mux/share/sync services, bidirectional workspace sync, explicit and transparent proxy paths, Fake-DNS, denied-host policy, SSH over mux, and unchanged root/workspace base digests after shutdown.
- **PASS QMP:** `npm run test:qmp` verified prelaunch query-status and process stop. Although invoked with `ACCEL=tcg`, its log selected KVM with a pc machine; this result is not evidence of a TCG run or guest boot.
- **PASS worker integration:** real detached workers against fake QEMU verified exclusive lock races, authenticated/version-mismatch control behavior, grace-timeout kill, mid-boot QEMU failure, and orphan reconciliation.
- **PASS four-VM Linux/KVM isolation:** `npm run test:multi-vm-isolation` verified distinct overlays/workspaces, cross-token proxy/share rejection, separate sockets/listeners, per-VM log attribution, contention gates, and survival of the other three VMs after one worker crashed and its QEMU was reaped.
- **Still unverified in this refresh:** actual TCG guest boot, macOS/Windows runtime gates, UI lifecycle, live relocated packages, signing/notarization, credential-clean distribution images, and security-audit claims. Staged assets and the development key are gitignored; only this handover is a tracked working-tree edit.

`.github/workflows/ci.yml` installs the lockfile toolchain, builds, and runs the umbrella tests. `.github/workflows/release.yml` separately builds guest images and native per-platform packages, validates staged/package assets, and runs packaged import/CLI smoke gates before publication. Keep boot and live packaged lifecycle gates manual under current repo policy; source portable boots do not substitute for relocated package acceptance. This refresh did not execute remote CI or the release pipeline.

Next: the missing-asset Linux baseline gaps are closed. Verify the requested model, launch the four analysis agents (§7) when proceeding to rewrite planning, and synthesize `docs/rewrite/PLAN.md`. Keep the remaining platform/package acceptance gates explicit rather than treating Linux source tests as substitutes. Do not touch `sandbox/guest/` (the current-main baseline is frozen by decision 3).
