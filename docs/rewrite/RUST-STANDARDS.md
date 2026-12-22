# Rust engineering standards

**Status:** proposed acceptance standard for direct Rust core and CLI replacement, not configured tooling or implementation approval. Revised-document independent review remains pending. The guest stays frozen; Tauri is a separate follow-on. Read with `contracts.md`. No Rust dependency version, API, toolchain pin or quality gate is verified merely because it appears in a proposal.

## 1. Principles

Improve resource ownership, failure handling, testability and maintainability rather than translate TS files mechanically. Build small cumulative tasks toward one complete Rust core/CLI; independently shippable module replacements and production dual-engine machinery are not requirements. Preserve useful contracts through wire/domain conversion and independent acceptance while applying inexpensive fixes in `contracts.md`. Prefer concrete modules over speculative frameworks; crate boundaries follow actual ownership and consumers, not the TS file list.

Use three enforcement classes:

- **Static:** compiler, configured lint, formatting, or source/dependency checks. These require actual configuration and can prove only their stated scope.
- **Review:** an explicit design/PR artifact checked by someone other than the author.
- **Runtime:** deterministic tests, fault injection, or measured resource evidence. A future test description is not a passed gate.

## 2. Rules and evidence

| Rule | Required practice | Enforcement and acceptance evidence |
| --- | --- | --- |
| RS-01 Boundary types | Separate wire DTOs from domain types. Validate newly introduced primitives once at an appropriate boundary. Keep tolerant legacy readers tolerant; do not make compatible legacy data unrepresentable merely to simplify Rust types. | Review DTO/domain mapping against `contracts.md`; deterministic accepted/rejected fixtures, including extra fields, numeric edge cases, and hash inputs. |
| RS-02 Minimal design | Introduce traits/generics only for demonstrated consumers or test/platform seams. Keep I/O, filesystem/environment secret resolution, and runtime orchestration out of an allegedly pure types layer. | Review dependency graph, public API consumers, and named rationale; layering checks when implemented. No arbitrary crate-count target. |
| RS-03 Resource ownership | Every child/task/socket/listener/file/helper has a named owner and release policy. No fire-and-forget work without supervision. Document intentional detached-process survival separately. | Ownership inventory and fault tests. Normal stop, worker crash, and post-reconcile cleanup have different assertions; zero QEMU immediately after crash is not a valid universal gate. |
| RS-04 Cancellation/deadlines | Use explicit cancellation and bounded completion/join/reap. Dropping a future is not proof that spawned/blocking work stopped. Every external operation needs a documented deadline or justified lifetime/idle exemption. | Review operation/deadline table; tests for hung work, abort/force paths, idempotent stop, and outer deadline. No blocking executor work or lock held across await without specific justification. |
| RS-05 Bounds/backpressure | Bound buffers, queues, streams, concurrent connections, caches, and remotely keyed maps; define admission/eviction/overflow behavior. Preserve end-to-end mux credit and consumer-drain semantics. | Review cap inventory and aggregate memory model; stalled-peer/credit/restart tests and measured growth. A per-item cap alone does not prove total memory bounded. |
| RS-06 Errors/panics | Use recoverable typed errors for untrusted config/RPC/mux/guest/filesystem input. Preserve load-bearing external codes/text/classification at conversion boundaries. Avoid panic/unwrap/expect on fallible production paths. | Candidate configured lint plus source review and malformed/fault tests. A lint cannot prove all panics absent, nor replace dependency/error-path review. Any exception justified by a provably infallible operation must document the proof and its assumptions. |
| RS-07 Safe host code | Host crates default to forbidding unsafe code. Necessary OS operations use verified safe wrappers where practical. An unavoidable unsafe boundary requires an explicitly approved, narrowly scoped separate crate outside the safe host crates' forbid scope; a module cannot override a crate-level forbid. | Own-code inventory and actual compiler enforcement; separately reviewed safety contracts/tests where authorized. This is not a claim that dependencies contain no unsafe code or are audited. |
| RS-08 Secrets/policy | Redacting secret/authentication types; no values or prefixes in logs/errors/debug output. Authentication and policy/port checks precede upstream dialing on every applicable path. Preserve existing CA/key readability/trust and documented protected persistence. | Review all dial/log paths; instrumented no-dial-on-denial and leak fixtures; TLS/secret-injection tests without a production verification bypass. Rust types alone do not prove non-disclosure or policy ordering. |
| RS-09 Files/data integrity | Keep host workspace canonical, frozen guest sync and compatible disk/metadata. Back up before writes; verify owner shutdown and retain unsynced recoverable guest disks during adoption/recovery. No host unsynced-file detector or lossless-sync guarantee is assumed. Characterize legitimate WebDAV paths before tightening confinement. | Adoption/recovery and mount-loss/disconnect tests, isolated TS reference/Rust fixtures and explicit dispositions. No cross-engine transition subsystem is required. Traversal tests alone are not symlink-confinement proof. |
| RS-10 Platforms/distribution | Isolate real OS behavior, use injected paths, preserve named-pipe versus QEMU-TCP distinction and stage native CLI/worker without download/PATH fallback. Native runtime needs no Node; remaining Electron/build/reference tooling may. Preserve credential exclusions. | Platform tests, direct-launch/provenance/relocation and validator evidence; compile/fixture success is not live VM/package/signing acceptance. No support promise from accelerator selection logic alone. |
| RS-11 Dependencies | Pin the selected toolchain and maintain lockfiles during authorized implementation; committing or pushing requires separate authorization. Justify each direct dependency and its features/runtime purpose; assess licenses, advisories, unsafe/OS surface, and reproducibility. | Candidate formatting/lint/advisory/license/lockfile gates require official documentation, configured policy, and CI verification. No unverified version/API recommendation is an accepted dependency decision. |
| RS-12 Acceptance/review | Keep useful TS reference oracles; reuse assertions through deliberate adapters without a second production runtime. Add deterministic properties/faults and scoped fuzzing where appropriate. Independently review consequential claims and accepted task evidence. | Skip-aware results with actual executable/platform/accelerator and artifacts; no prerequisite skip as PASS. Replace defect expectations only under dispositions. Set benchmark budgets after comparable measurements, not asserted speedups. |

## 3. Required implementation/review artifacts

Each authorized implementation task must provide these artifacts in its review record; creating a PR, commit or push is a separate authorized action:

1. Scope, user-visible effect (or explicitly internal-only validation), contract IDs, and dependencies on already accepted slices.
2. DTO/domain mapping and compatibility disposition for every changed acceptance/error/hash behavior.
3. Resource owner/teardown table, caps/admission policy, deadline/cancellation table, and platform-specific branches touched.
4. Dependency justification and actual configured static checks; list unconfigured/proposed checks separately.
5. Executed test commands, engine/build identity, prerequisites, executed/skipped counts where available, outputs/artifacts, and reviewer findings.
6. Data-preservation/recovery conditions, compatible writable state, sync limitations and residual risks. No TS fallback or engine-toggle guarantee is assumed.

An independently reviewed task may be accepted with its relevant gates satisfied. Small fixture/library tasks are legitimate cumulative progress and need not ship independently. Complete-core adoption requires full applicable worker/services/CLI/package evidence in `PLAN.md`, not a compiler-success milestone or a production helper invented for granularity.

## 4. Waivers

No blanket exception for deadlines, unsafe, secret handling, or compatibility. A proposed waiver records:

| Field | Required content |
| --- | --- |
| Rule and scope | Stable rule ID, affected crate/module/path, and exact bounded exception |
| Rationale | Why compliance is impractical and alternatives rejected |
| Compatibility/security effect | Affected contract IDs, data exposure/loss risk, and platform limits |
| Compensating evidence | Specific tests/review/operational containment, not a promise |
| Approval | Named authorized maintainer/owner decision; the coordinator recommends, not self-grants new authority |
| Lifetime | Review date/expiry and removal condition |

Implementation should maintain a small exception register once waivers exist. Lint suppression needs the same narrow rationale. Expired or unreviewed waivers block acceptance. A waiver cannot override Rust's crate-level `forbid`; change the boundary design through an approved decision instead.

## 5. Measurement and honest claims

Collect comparable TS/Rust measurements on the same hardware and effective configuration for worker startup, proxy setup, mux round trips/throughput, stalled-peer memory, and shutdown stages. Existing `sandbox/test/bench-tunnel.ts` is a baseline candidate; verify its actual measured outputs before attributing metrics to it. Set acceptable regression budgets after baseline collection and maintainer agreement.

Compiler/lint success, passing tests, and independent review improve confidence; they do not establish a security audit, complete memory bound, universal cancellation correctness, lossless sync, or cross-platform live-release readiness. Protected persisted host secrets and intentional orphan survival remain explicit design facts.

## 6. Not yet implemented

Toolchain pinning, workspace lint configuration, dependency policy, Rust CI, parity fixture extraction, fault/property/fuzz harnesses, resource instrumentation, and the skip-aware gate runner are future tasks. These documents do not configure them. Official dependency/tool documentation and actual platform spikes remain acceptance prerequisites where relevant.
