# Direct Rust core and CLI architecture

**Status:** consolidated direct-replacement draft incorporating applicable completed D1/D2/D3 findings; revised-document independent review remains pending. Not implementation approval. Behavioral blueprint and contract authority: `contracts.md`. Replace host core and CLI with Rust; Tauri later; guest frozen.

## 1. Decided boundary and scope

Use the existing detached per-VM worker boundary for one Rust core and a lightweight Rust `vb` CLI. Preserve RPC v1 and exclusive ownership; introduce neither a central daemon nor an in-process GUI engine. The existing Electron shell may remain a thin client with minimal direct-launch integration until separately scoped Tauri work (boundary decision M5-R1: display/IPC transport glue only — no TS engine import or re-implementation after cutover). Do not retain the TS core/CLI as a supported production alternative, add FFI without a demonstrated need, or build engine-selection machinery.

Build small cumulative, testable Rust responsibilities; native tests and deliberate adapters reuse the same libraries as worker/CLI. Existing TS source/tests remain behavioral references. Internal tasks need not ship independently or justify speculative production helpers. A complete worker requires registry/lifecycle, QEMU/QMP, mux, proxy, share and forwards before complete-core acceptance.

The owner resolved migration granularity and direct adoption. There is no production selector, preference file, `--engine`, TS-default period, permanent fallback or staged default flip. D1's module/ownership guidance applies; its old granularity question and D3's selection proposals do not. Backups and careful shutdown protect recoverable data without a cross-engine transition subsystem. Implementation remains separately authorized.

## 2. Runtime shape

```mermaid
flowchart TD
    C["Rust vb CLI and thin Electron client; Tauri later"] --> P["Probe per-VM control endpoint"]
    P -->|"Verified owner"| A["Authenticate and control existing worker"]
    P -->|"Stopped; no uncertain owner"| R["Launch staged Rust worker directly"]
    P -->|"Ownership uncertain"| F["Refuse; no takeover or automatic retry"]
    R --> B["Bind control endpoint as exclusive ownership lock"]
    B --> S["Publish identity; validate setup; arbitrate; install RPC"]
    S --> W["Automatically start VM; supervise per-VM services"]
    W --> Q["Bundled QEMU and frozen guest; no NIC"]
    W --> M["Mux, egress proxy, WebDAV, forwards and lifecycle"]
    A --> W
```

The diagram describes the intended Rust runtime, not an implemented system. A client probe is not the lock; exclusive worker binding arbitrates races. Existing owners are controlled only after verification/authentication, never replaced by client preference. Adoption first stops/verifies baseline owners; any remaining live or uncertain process blocks takeover. Failed startup does not trigger TS fallback.

## 3. Module responsibilities before crate boundaries

Start with the smallest workspace that supports actual consumers. P3's five-crate graph is a proposal, not a fixed requirement. Separate these responsibilities structurally; split crates when it enforces a real dependency boundary:

| Group | Responsibilities | Must not depend on |
| --- | --- | --- |
| Model and wire DTOs | Versioned metadata/RPC DTOs, legacy parser tolerance, domain enums/newtypes, pure state/policy/profile/argument transformations | Filesystem, environment, process spawning, GUI, async runtime |
| Codec/protocol | Mux framing/credit rules, RPC envelope/errors, QMP encoding/decoding; transport-independent fixtures | Proxy/share implementations, GUI |
| Host client/platform | Address derivation, control connection/authentication, explicit roots, existing-owner probes, launch specification and environment sanitation | Unnecessary worker-only proxy/WebDAV/TLS dependencies |
| Worker services | Registry/base/seed I/O, QEMU lifecycle, mux supervision, egress/TLS, share, forwards, workspace coordination and shutdown | Electron/Tauri |
| Worker entry | Bind/ownership sequence, PID/nonce publication, worker method dispatch, startup/exit supervision | GUI and hidden global client selection |
| Rust CLI | Exit-code/verb/SSH behavior and lightweight client API; part of direct replacement | Full worker services merely to connect/control a VM |

Config reads, environment/file secret resolution, CA persistence, base-file hashing and path canonicalization are **I/O**, even when their DTOs/hash algorithms are pure. Separate I/O from transformations; in-memory hashing is compatible with purity. Correct the current spec-to-proxy helper dependency in Rust with an explicit payload/secret boundary. Do not require a preliminary TS refactor or move I/O into an allegedly IO-free model crate.

Before CLI implementation, establish a lightweight client dependency boundary if the initial workspace combines client/worker code. Do not create an elaborate generic service framework or require a fixed crate count without named consumers.

## 4. Ownership and direct launch

1. Resolve explicit resource/image/state/runtime roots using existing precedence and layout rules.
2. Probe/control an existing owner; authenticate before version checking. If ownership is uncertain, refuse.
3. For a stopped VM with no uncertain owner, resolve the staged native worker using explicit roots and platform/architecture checks. Do not change frozen metadata to store an engine preference.
4. Launch the Rust executable directly with required arguments and sanitized environment; preserve bind-first arbitration and identity publication. Worker binding remains authoritative against concurrent clients.
5. Record partial-start failures and tear down owned resources according to their lifetime policy. No automatic TS retry, arbitrary executable discovery or uncertain takeover.

No selection marker or persisted host preference is needed. Before adoption, establish owner shutdown and recoverable state; a new client must not implicitly replace a live baseline worker. After adoption there is one supported core/CLI implementation, with explicit roots and no system-QEMU or native-worker PATH fallback.

Launch contract must map current worker arguments and sanitized environment without exposing host secrets. Rust must use a staged native executable directly, not invoke it through Node or discover an arbitrary executable on PATH. Existing test-only fake-QEMU seams need equivalents isolated from production policy.

### Source-verified startup sequence

Preserve these observable ordering constraints from `sandbox/src/core/worker-main.ts`; do not mechanically reproduce Node's callback structure:

1. Prepare the runtime directory and check an existing PID. Install handling for clients connecting during setup, then bind the exact control address as the ownership lock. On address contention, preserve the live-owner refusal and platform-specific stale rebind behavior (`:220-287`). A bounded Rust setup queue needs explicit admission behavior; the current queue is not proof of boundedness.
2. After binding, generate 16 random bytes encoded as 32 hex characters and publish `worker.pid` through a mode-0600 temporary file and rename. Register endpoint/PID cleanup (`:179-183,289-309`). Windows pipe protection is not provided by POSIX chmod; verify a user-restricted safe wrapper/ACL during implementation. Keep nonce material out of diagnostic logs and markers under the included hygiene disposition.
3. Read metadata/host configuration, check the registered/current base, write boot-generation, then arbitrate under the lock and construct the VM instance (`:318-408`). The baseline marker contains nonce-derived bytes and is written **before** arbitration; it is not successful-spawn evidence or QEMU identity. Remove nonce-derived diagnostic content without silently changing generation/arbitration semantics. Setup failures record config-error and exit before usable RPC (`:409-415`).
4. Register RPC dispatch and connection serving, drain early connections, and install lifecycle/signal handling before the final automatic `instance.start()` call (`:418-562`). The worker auto-starts; it does not wait exclusively for a client `vm.start`. Preserve the authenticated `vm.stop` escape hatch once the RPC surface is available, without promising it is reachable during unfinished setup.

`client.ts:109-138` detaches the **Node worker**, not QEMU. QEMU's separate lifetime policy is defined in `qemu.ts:150-161`: Windows uses a detached child; POSIX retains its existing process-group behavior. Preserve intentional QEMU survival on worker crash without applying a universal detached/unref or kill-on-drop recipe.

## 5. Resource and shutdown contract

| Resource | Owner and required evidence |
| --- | --- |
| Worker control endpoint/PID file | Worker entry; exclusive bind, publication/cleanup ordering, authenticated client and platform protection tests |
| QEMU child and channel endpoints | Per-VM supervisor; normal stop/reap, intentional crash survival, identity-checked post-crash reconcile |
| Mux connection/streams | Bounded supervisor with explicit credit, queued-data, concurrency, restart and liveness policies |
| Proxy/share/forward services | Per-VM owners; every injected stream/socket and background task tracked, bounded, canceled and joined |
| Log/serial/condition storage | Explicit size/rotation/admission limits; redaction and attribution; no claim of comprehensive resource accounting without instrumentation |
| Sync lifecycle | Frozen guest unison service; host coordination must preserve final-sync opportunity and detect/record failures, not create a second writer |

Use staged shutdown within an outer deadline: request guest shutdown/final sync, wait within grace, force required processes, close owned services, and join/reap supervised work. Dropping futures is not sufficient. Preserve external timeout/classification behavior while using typed internal failures. Every connection/map/cache needs an admission/eviction policy and aggregate bounds; per-stream caps alone do not establish total memory safety.

Three acceptance observations are mandatory: normal stop cleanup; QEMU survival immediately after worker crash; completed reconciliation cleanup. Do not confuse them into a universal kill-on-drop rule. Reconcile uses VM-directory/process argv identity, worker liveness, marker presence, staged-binary identity and available UID information, not an authentication-nonce match. Refuse ambiguous/foreign identity. Preserve a readable existing last-exit; write `reaped` only when it cannot be read. Pure state derivation and production process discovery require separate fixtures.

## 6. Data, secrets, and policy

- Host workspace is canonical, but guest edits are not durable there until sync succeeds. Before adoption/recovery, stop and verify owners, allow final sync, back up metadata/disks/workspace and protected CA material, and record uncertainty. No existing host-side unsynced-file detector is available. Retain recoverable guest disks; rebuild/removal is not harmless cleanup. This is data preservation, not a dual-engine rollback subsystem.
- Preserve nonce authentication and port/host policy before all upstream dialing, including plain HTTP, CONNECT, MITM re-encryption, and corporate chaining. Capability-oriented APIs are useful only with a correct policy issuer and instrumented denial tests.
- Preserve existing protected host CA/key material and guest trust continuity. Random new certificates need not be byte-identical. Do not claim secrets cannot persist on the host or cannot be echoed by upstream services.
- Characterize WebDAV methods/authentication/path/symlink behavior with the frozen guest. Rust server substitution is not just a dependency swap; confinement tightening needs explicit compatibility disposition and data-loss tests.
- Preserve useful legacy unknown-field/hash/metadata behavior. Include incremental RPC UTF-8 decoding while retaining the baseline UTF-16-unit cap for valid text; a true-byte cap is a separate consequential decision. Include nonce diagnostic hygiene, bracketed IPv6 CONNECT parsing and explicit cancellation. `contracts.md` records dispositions/regression obligations; none of these fixes is already implemented.
- Leave guest proxy-token relocation to fw_cfg, new guest sync machinery, uncharacterized symlink restrictions, TLS-verification changes and a broad security audit outside direct-replacement scope. Required compatible CA/WebDAV/OS spikes are acceptance work, not permission for scope expansion.

## 7. Platforms and packaging

Keep platform distinctions in named modules: POSIX control sockets versus Windows named pipes; QEMU Windows TCP channels; detached child lifetime and identity discovery; accelerator/CPU/machine selection; path/environment handling and packaged roots. Use OS-native path types internally while specifying each JSON/CLI serialization boundary; non-UTF-8 handling remains an explicit compatibility/spike task.

Stage native worker binaries with build identity/provenance, architecture checks, credential exclusions, and relocation tests. Extend existing asset/import/smoke validators; their current TS worker assumptions do not disappear automatically. No runtime downloads or system-QEMU/native-worker PATH fallback.

Rust CLI/worker runtime must launch without external Node. The existing Electron shell, build and TS reference tests may still need Node/Electron toolchains until separately scoped Tauri/tooling changes. Minimal Electron launch adaptation must not route Rust through the TS worker entry. Signing/SAC, notarization and credential-clean guest distribution remain independent release gates; direct replacement does not imply public-release readiness.

## 8. Dependency decisions and spikes

No dependency is selected by name/version here. Candidate families (async runtime, JSON, HTTP/WebDAV, TLS/X.509, hashing, process/pipe APIs) require official-documentation verification before locking. For each choice, record replaced responsibility, features, licensing/advisories, reproducibility, own/transitive unsafe boundaries, platform support evidence, and release impact.

Required spikes (each with owner, bounded output and a blocking milestone before the implementation its result can invalidate — PLAN.md §8 "Spike timing"): existing CA/key read/trust continuity without a production TLS bypass (blocks M4 egress/TLS design); frozen guest WebDAV method/path compatibility (blocks M4 share substitution); Windows lock/pipe and QEMU process lifetime (blocks M2/M3 win32 shapes); real guest mux interoperability/backpressure (blocks M4 mux supervision); native package relocation/direct launch (blocks M5 packaging). Safe wrapper availability and platform API semantics must be verified, not recalled from memory.

## 9. Architecture readiness

Strategy and service ordering are settled; implementation still needs separate authorization, verified dependency/OS choices, scoped spikes, fixtures and revised-document review. `PLAN.md` defines bounded tasks/acceptance, `contracts.md` records dispositions/source limitations, and `RUST-STANDARDS.md` defines enforcement. Completed review reports are inputs, not approval of this revision or proof of runtime readiness.
