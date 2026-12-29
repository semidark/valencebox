# Direct Rust core and CLI replacement plan

**Status:** consolidated direct-replacement planning draft; revised-document independent review and runtime acceptance remain pending. **Implementation is not authorized by this document.** Behavioral blueprint: ValenceBox v0.1.1 at `b069f1f3aa42b3179278b1134f46866e27181486`. The existing handover edit is preserved as historical evidence; its gradual-migration requirements are superseded by the owner's direct-replacement decision. Read `contracts.md`, `RUST-STANDARDS.md`, and `ARCHITECTURE.md` together.

## 1. Outcome and hard constraints

Replace the JS/TS host core and CLI directly with Rust, then scope Tauri separately. Optimize for delivery speed, quality, maintainability, and simplicity for the sole user/tester. Preserve useful VM/config/CLI behavior, one detached owner per VM, strict mux-only containment, bundled QEMU/images, canonical host workspace, and the frozen guest. Preserve load-bearing contracts, not every accidental JavaScript defect.

The replacement strategy is decided: small testable engineering tasks build one complete Rust core and CLI. They need not be independently shippable replacements. There is no production engine selector, preference file, `--engine`, TS-default interval, permanent TS fallback, mixed-engine rollout, or default-flip programme. Existing TS code/tests are specification and acceptance references, not a second supported runtime. Minimal Electron launch/client adaptation may keep the existing UI usable until Tauri; it must not retain the TS engine or CLI. No implementation, dependency changes, commits, or pushes follow automatically from planning.

## 2. Sequenced work and go/no-go gates

Assign an author/owner and an independent reviewer at implementation kickoff. Accept cumulative engineering work against its actual dependencies without requiring public releases between tasks. Complete-core adoption requires applicable acceptance gates; compilation or a fixture adapter alone is not product readiness.

| Milestone | Deliverable and dependency | Scope | Acceptance / preservation |
| --- | --- | --- | --- |
| M0: evidence and dispositions | Capture TS serialization/digest vectors, protocol/config/CLI corpora, scenario manifests, effective baseline settings, and comparable measurements | Specification work | Isolated reproducible fixtures; unresolved values are not invented. Back up user data before authorized writes. |
| M1: Rust model and boundaries | Verify toolchain/dependencies; establish minimal workspace, DTO/domain mapping and pure state/policy/profile/argument/hash transformations; depends on relevant M0 fixtures | Internal cumulative implementation | Actual compiler/lint configuration and malformed-input/golden-value tests. Correct the spec-to-proxy dependency in Rust without an unnecessary preliminary TS refactor. |
| M2: protocols and lightweight client | Mux/RPC/QMP codecs, platform addresses, authentication and direct-launch client contract; depends on M1 | Internal cumulative implementation | Real frozen-daemon interoperability, Unicode/bounds disposition, credit/restart/liveness, dispatch/mismatch and named-pipe fixtures. No engine selection. |
| M3: worker and state foundation | Registry/base/seed I/O, bind/publication/arbitration, QEMU ownership/lifecycle/reconcile and shutdown supervision; depends on M1/M2 | Incomplete worker, test-only use | Fake-QEMU races, startup failure stages, metadata/disks, golden arguments/QMP and normal-stop/crash/reconcile observations. No complete boot claim. |
| M4: worker services | Egress/auth/policy/TLS/chaining, WebDAV, frozen-sync coordination, forwards, serial/conditions and aggregate bounds; depends on M3 | Complete services before core acceptance | Native egress/share/fault tests, CA/trust continuity, compatible paths, policy-before-dial, cancellation/backpressure and recoverable-data evidence. No production TLS bypass. |
| M5: Rust CLI and existing-UI boundary | Native verbs/exit/refusal/SSH behavior, direct staged launch, packaging/validator adaptations and minimal Electron integration; client work depends on M2, live acceptance on M3/M4 | Finishes replacement surface | Native CLI black-box tests and lightweight dependency boundary. No Node wrapper for the Rust worker or TS-core fallback. UI stubs/imports are distinct from live lifecycle. Electron integration follows the M5-R1 boundary decision: the shell keeps only display/IPC transport glue over the native CLI/client; it never imports the TS engine (see §8). |
| M6: complete-core acceptance and direct adoption | Applicable native worker/CLI/isolation/strict-boot/package gates and safe adoption procedure; depends on M0–M5 | Rust core and CLI replace the old implementation | Stop/verify existing owners; attempt final sync; back up metadata, disks, workspace and protected CA material. Refuse uncertain ownership; retain unsynced recoverable disks. Adopt directly after applicable gates and authorization, not through engine switching. |
| Later: Tauri | Separately scoped GUI replacement after the Rust core/CLI; not a prerequisite for M6 | Separate follow-on | Fresh scope/authorization and GUI security, distribution and live-lifecycle acceptance. No Tauri implementation is authorized here. |

Work may proceed independently only where dependencies and write ownership are genuinely disjoint. CLI client/fixture work can begin after M2 while worker services develop; complete-core acceptance cannot precede M4/M5. Prefer concrete responsibilities and actual test consumers over speculative abstractions or helper executables created merely to claim migration granularity.

Use cumulative Rust libraries consumed by native tests and deliberate adapters to reusable TS assertions; tests and worker must exercise the same implementation. Do not maintain duplicate Rust implementations or new production TS helper seams. M3 tests the startup sequence in `ARCHITECTURE.md`: bind, publish identity, validate setup/write marker/arbitrate, install RPC/lifecycle, then automatically start. Failed setup may precede usable RPC.

## 3. Existing oracles and planned adapters

Current script names below are baseline `sandbox/package.json` commands. **They currently exercise TS paths; listing them is not evidence that they accept Rust today.** Adapt entry/launch seams without reducing useful assertions. Record TS reference captures and Rust results separately; this is comparison tooling, not production dual-engine support.

| Area | Existing oracle | Required adaptation/evidence |
| --- | --- | --- |
| Pure config/state/profile/seed/registry/arbitration | `npm run test:unit` | TS imports remain comparison oracles; shared isolated corpora and Rust boundary fixtures, including tolerant fields/hash inputs |
| RPC/mux and guest daemon | `test:unit`, `test:egress`, `npm run test:guest-mux` | Native transport peer/codec adapters; verify real guest executable/interoperability rather than infer it from Cargo test success |
| Egress/share | `npm run test:egress`, `npm run test:egress:integration`, `npm run test:share` | Native service lifecycle adapter; preserve policy/auth/HTTP assertions; replace insecure test trust assumptions with explicit trusted fixtures |
| Worker/isolation | `npm run test:worker.integration`, `npm run test:multi-vm-isolation` | Parameterize hardcoded Node entry and fake-QEMU seams. Preserve races, crash/reap, isolation, and cross-token assertions |
| QEMU/boot | `npm run test:qmp`, `npm run test:boot`, `npm run test:boot:strict:portable` | Native worker/driver setup; record effective architecture/accelerator, not just requested env; real strict guest assertions remain |
| CLI/SSH | `npm run test:cli`, `npm run test:ssh:refusal` | Native CLI black-box adapter; distinguish TS helper imports from reusable subprocess assertions |
| Package/UI boundaries | `npm run test:package`, `npm run package:check`, `npm run package:verify`, `npm run test:package:smoke`, `npm run test:ui` | Extend staging/layout/import checks for native binary. Stub UI/import tests are not live VM/package or security acceptance |

`test:package` already includes the SSH-refusal assertions also invoked by `test:ssh:refusal`. Record both command executions when used, but identify overlapping scenarios so coverage totals do not count the same assertions as distinct evidence.

Use separate copies of state, writable disks, host workspaces and port/runtime roots. Normalize only approved nondeterminism; never compare two writers against the same canonical directory. Property/fuzz/fault harnesses are planned, not configured, and library APIs/tool versions require official verification.

## 4. Skip-aware required-gate specification

The runner is **not implemented**. Existing suites differ in skip/failure behavior:

| Command | Observed prerequisite behavior | Acceptance treatment |
| --- | --- | --- |
| `test:worker.integration` | Missing staged `qemu-img` can print `SKIPPING worker integration tests` and exit 0; worker entry absence fails. Uses fake QEMU; KVM is not its prerequisite. | Required worker gate cannot pass from exit status alone. Recognize its actual skip wording. |
| `test:multi-vm-isolation` | Linux/KVM/assets/build prerequisites can print `SKIP:` and return 0. | Required Linux/KVM isolation gate blocks on missing prerequisites. Other platforms need approved applicable isolation evidence, not a fictitious run of this suite. |
| `test:guest-mux` | Cargo tests precede TS interoperability; integration can skip if expected guest executable is absent. | Confirm actual executable and complete interop scenarios. Cargo-test success alone is not wire-interoperability evidence. |
| `test:qmp` | Missing staged QEMU fails; requested accelerator may differ from effective accelerator. | QMP prelaunch/stop does not establish a TCG guest boot. Record effective selection or unknown coverage. |
| `test:boot:strict:portable` | Chosen arch/accel needs staged assets and host capability; no skip branch was found in targeted review. | Capture real guest assertions and effective config; selected-platform required boot cannot become N/A because prerequisites are unavailable. |
| `test:egress:integration` | Needs test certificate tooling; failures are nonzero. Existing TS fixture may require test-only TLS override. | Required native gate uses explicit trusted fixtures, not the production verification override. |

### Report fields and disposition

Record run ID, baseline commit/dirty state, engine executable/entry digest, actual tool/runtime versions, platform/architecture, command, requested settings, **effective** settings or explicitly unknown, prerequisite checks, named scenario/terminal evidence, skip/error output, artifact locations and final disposition.

- **PASS:** relevant prerequisites established, exit 0, expected named scenario/terminal evidence complete, no required scenarios skipped. A single checkmark is not sufficient.
- **FAIL:** nonzero exit, missing/incomplete expected execution evidence, or failed assertions, even after some successes.
- **BLOCKED:** a required prerequisite or effective-configuration evidence is missing; never count as PASS.
- **N/A:** excluded by an approved milestone/platform applicability rule, not by absent Cargo/QEMU/KVM/tooling or missing assets.

Derive scenario expectations from source or an approved captured baseline manifest; do not invent counts. Recognize actual skip phrases, not only `SKIP:`. Existing markers can be a bridge, but adapters may need structured evidence and pre-cleanup log capture. Preserve logs deliberately before disposable scratch cleanup; do not promise already-deleted artifacts are recoverable.

Future fixture tests must prove rejection of zero-marker successes, incomplete scenarios, partial successes followed by failure, all actual skip forms, unknown effective accelerators, and unsafe scratch/evidence handling. Suite output is data, not permission to relax requiredness.

## 5. Fault and data-preservation matrix

Required scoped cases: authenticated mismatch stop; refused duplicate owner; inconclusive liveness; malformed/fragmented RPC/mux input; HELLO restart/credit deadlock/stalled peers; denied policy with zero dial; upstream disconnect/TLS/secret echo boundaries; share mount loss and legitimate path behavior; mid-boot QEMU death; worker crash with surviving QEMU; foreign/PID-reuse ambiguity; normal grace/force stop; reconcile cleanup; adoption/recovery with completed sync and with unsynced edits.

Data preservation is a procedure, not an engine toggle: establish no live competing owner, metadata/disk compatibility, guest shutdown/sync outcome and recoverability. The baseline has no host-side unsynced-file detector. Timeout kills, crashes/reaping, rebuild and removal can lose unsynced guest edits. If sync is uncertain, retain guest disks and block destructive cleanup; do not promise lossless sync. Recovery uses protected backups and compatible preserved state, not elaborate cross-engine rollback machinery. No destructive recovery action is implicitly authorized.

## 6. Platform/release acceptance

Add actual Rust fast checks and adapt existing acceptance assertions during implementation. At direct adoption, retire obsolete TS-core/CLI execution paths and gate assumptions while preserving useful independent regression coverage. Node remains needed for the existing Electron shell/build and TS reference tooling where applicable, not as the native CLI/worker runtime. Boot and live relocated-package acceptance remain manual under current repository policy unless that policy is explicitly changed.

- Linux: relevant microvm/KVM and pc/TCG paths, fake-worker lifecycle, four-VM isolation, live native package relocation and CLI/UI-worker lifecycle.
- macOS: relevant aarch64/HVF and supported fallback evidence; native sockets/process behavior, package/signing/notarization and live lifecycle. Historical portability results are not new Rust acceptance.
- Windows: named control pipes distinct from QEMU TCP channels, WHPX/process lifetime, relocated native package and signing/SAC requirements. No current release claim without those gates.

Compilation, golden arguments, import smoke, and UI stubs are separate from actual boot, native relocated-package lifecycle, credential-clean distribution, and security audit. Record unsupported/unverified combinations explicitly rather than invent platform coverage.

## 7. Baseline and current planning verification

Historical handover evidence records full Linux `npm test` after asset staging, package checks, strict microvm/KVM boot, worker integration and four-VM isolation. Its QMP run requested TCG but logged KVM; it is not TCG boot evidence. Current Rust runtime, actual TCG boot, current macOS/Windows acceptance, relocated-package/UI lifecycle, signing/clean credentials and security audit are not established by those runs.

This revision is documentation-only. No Rust tests, builds, VMs, dependency installs, commits or pushes are established by it. The pre-edit documents and handover were verified against `/tmp/opencode/valencebox-direct-revision-6r6vzesr`; the handover SHA-256 is `0d4dc923bf62f6fa5867fdb3622e9eef2d0376925a79d0f0ee5f78b3c2da6bb3`.

Paths under `/tmp/opencode/` are temporary session backups, not durable project references. The repository documents and Git baseline are the project record; these new drafts and the existing handover edit remain uncommitted. Preserve them through an explicitly authorized durable save before relying on them beyond this session.

Document verification: the direct-replacement drafts passed UTF-8, final-newline, trailing-whitespace and Markdown fence-balance checks, plus a relative-link existence check. The architecture diagram received Mermaid status `OK`; its saved source matched the validator-returned source exactly. A terminology scan and coordinator cross-document review found no remaining positive requirement for TS opt-in, production engine selection or a later default flip. The handover remains byte-identical to its verified backup, `git diff --check` passed for tracked changes, and HEAD remains unchanged. These are scoped document checks, not exhaustive semantic validation, independent approval, runtime acceptance or a security audit. Earlier independent reviews applied to pre-revision drafts; independent review of this revision remains pending.

The generation/base-hash fixture specification is complete and integrated into `contracts.md`. The coordinator inspected the config-generation and base-hash recipes. Exact TS digest vectors and JavaScript serialization edge cases remain future M0 captures; no hash code or tests were executed. Cheap manifest verification is explicitly distinguished from full content rehashing, and manifest-shortcut behavior still needs characterization.

D1/D2/D3 reports are complete; no assignments remain outstanding. Retain applicable findings: minimal responsibility-based modules and test-consumed libraries (D1), authentication/ownership/cancellation and recoverable-data limitations (D2), direct launch/provenance/relocation/permissions/validator/signing requirements (D3). Discard obsolete migration-unit, preference-file, `--engine`, mixed-engine and default-flip proposals. Correct overbroad nonce-identity/config/message claims against `contracts.md`. These reports do not independently approve the revised documents; a fresh scoped review remains future work.

## 8. Decisions before implementation kickoff

| Decision | Recommendation / authority |
| --- | --- |
| Replacement strategy | Resolved: direct Rust core and CLI, bounded internal tasks, Tauri later. Do not reopen migration granularity or engine selection. |
| M5-R1 — Electron shell boundary | The shell (Electron main/preload/renderer) keeps only display and IPC transport glue over the native CLI and client. Enumeration, reconcile, config resolution, arbitration, state derivation and start/stop/attach gating run in Rust (worker or native CLI), not in the TS shell or a TS engine import. Runtime enforcement must not live behind UI logic. Electron may shell out to the staged native CLI/worker and pipe bytes (serial), but must not re-implement or import engine behavior. |
| M6-R1 — Destructive-op data preservation | Before any rebuild/rm proceeds, the client must establish that no uncertain or failed stop path preserved unsynced guest edits only by accident. After a failed, timed-out, unreachable or otherwise uncertain shutdown/sync, destructive verbs REFUSE and preserve the VM dir (retain recoverable disks), recording the uncertainty; an explicit, separately authorized override (e.g. a documented `--force-after-uncertain-sync`-style flag plus confirmation) is required to proceed. This supersedes the baseline "gracefulStop returns on failed + continue" shortcut (`vb.ts` gracefulStop/verbRebuild/verbRm) and the registry's fixed 15 s killWorker fallback for these verbs. Effective grace: client waits must use the VM's persisted spec grace (meta.json spec.stopGraceMs), not only the current host config value. |
| NET-R1 — Dirty-overlay start gating | Enforce the unclean-shutdown/dirty-overlay refusal for EVERY client start path, not only `vb start`. Baseline scope is CLI-only (`vb.ts` start: `host-shutdown`/`unknown` + failed `qemu-img check` refuse with `vb doctor --repair` guidance, `--allow-unclean` escape hatch); the Electron start path lacks the check, and the worker/daemon start path relies on client-side gating. Record the baseline scope as a documented gap and close it in Rust: the native worker start must refuse (or the native CLI must be the only gate) consistently for all clients. |
| Spike timing | Each required spike (CA/trust continuity, frozen-guest WebDAV, Windows lock/pipe + QEMU lifetime, mux interop/backpressure, package relocation/direct launch) gets an owner, bounded output and a blocking milestone BEFORE the implementation whose design it can invalidate: CA/WebDAV before M4 service work, Windows before M2/M3 win32 shapes, mux before M4, relocation before M5. Spikes are acceptance work, not permission for scope expansion. |
| Inexpensive fixes versus scope expansion | `contracts.md` section 3 records included host fixes, preserved semantics, characterization gates and deferred guest/security work. Escalate only consequential deviations not already covered by scope. |
| Toolchain/dependencies and OS boundaries | Verify official documentation and targeted spikes during separately authorized implementation; names/versions/APIs are not selected by this draft. |
| Acceptance scope and release claims | Establish required platform/boot/package evidence for the intended adoption scope; explicitly record unverified combinations. Signing/notarization/SAC and credential-clean public distribution remain independent blockers. |
| Implementation and durable save | The owner authorized the **direct replacement through M6** (2026-12-22 evening, autonomous mandate; supersedes the earlier M0/M1-only row): capture and execute the M0 oracle corpus, select verified dependencies, implement and gate M1–M6 autonomously, and commit at green milestones on the `plan/rust-rewrite` worktree branch. Disposable-VM acceptance runs (boot gates, qemu-img, guest-mux interop, fake-QEMU races) are authorized; live registry VMs and the guest image stay untouched. **Electron integration is out of scope for now** (M5-R1 glue deferred); the native `vb` CLI/worker is the acceptance surface. Destructive verbs, Tauri, and public-release claims remain gated as before; no pushes without a separate owner OK. |

Coordinator may refine module names, dependency directions, evidence structure and typed internal errors within this scope. Remaining evidence gaps are bounded engineering/review tasks, not reasons to restore a transition programme. Do not claim implementation or release readiness from this planning document, and do not start implementation automatically.
