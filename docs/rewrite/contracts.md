# Rust rewrite compatibility contracts

**Status:** consolidated direct-replacement contract draft; revised-document independent review and fixtures remain pending. Not implementation approval. Behavioral blueprint: v0.1.1 at `b069f1f3aa42b3179278b1134f46866e27181486` on `plan/rust-rewrite`, incorporating main `1f70bc5`. The guest is frozen. The handover remains unchanged as historical evidence; its gradual-migration requirements are superseded.

## 1. Authority and scope

Directly replace the JS/TS host core and CLI with Rust, with Tauri separately afterward. Preserve useful VM usability, config behavior, CLI exit/refusal contracts and the frozen guest, not every accidental JS defect. Source takes precedence over stale comments. The disposition register includes inexpensive host fixes and separates consequential changes/deferred work. There is no production engine selector, TS-default interval or permanent fallback.

This draft incorporates P1's source/test audit, P4's corrections, V1's targeted verification, and coordinator source checks. Evidence labels distinguish what is known:

- **Source:** implementation inspected; not proof of a successful runtime run.
- **Assertion:** a relevant test exists; not proof it passed in this planning continuation.
- **Historical run:** the handover records an earlier baseline run.
- **Pending fixture/decision:** evidence or compatibility disposition still required.

Existing TS source/tests remain reference oracles, not a second supported runtime. Direct imports and hardcoded worker entries require adapters. Do not reduce useful assertions to obtain parity; replace defect-specific expectations only under explicit dispositions. Compare reference/Rust behavior using isolated state directories, writable disks and host workspaces; never run competing writers against the same VM.

## 2. Load-bearing contracts

| ID | Contract | Evidence / acceptance target |
| --- | --- | --- |
| OWN-01 | One detached worker owns each VM. Electron and CLI are clients, not an in-process engine or central daemon. Quitting a client does not stop its VM. | `sandbox/src/core/worker-main.ts`, `client.ts`, `sandbox/src/main/main.ts`; worker/isolation suites |
| OWN-M5 | Electron shell boundary (PLAN.md M5-R1): at M5 the shell keeps only display/IPC transport glue; enumeration, reconcile, config resolution, arbitration, state derivation and start/stop/attach gating run in Rust. The TS shell must not import or re-implement engine behavior (Registry, runArbitration, resolveHostConfig, deriveState, verifyBaseImage) after cutover. | `sandbox/src/main/main.ts` imports (all six engine modules); M5 boundary fixtures; package smoke |
| OWN-02 | Bind the worker control address before claiming ownership or modifying VM resources. Probe and refuse a live owner; do not steal an uncertain lock. Preserve platform-specific stale-owner handling. | `worker-main.ts`; `sandbox/test/worker.integration.ts` |
| RPC-01 | RPC protocol version is 1. `vm.hello` returns protocol version, build version, and PID. RPC requests/responses correlate IDs, with one request/response line per RPC stream. | `sandbox/src/core/mux-rpc.ts`; `sandbox/test/mux-rpc.unit.ts` |
| RPC-02 | Production nonce authentication precedes version disclosure. Unauthenticated calls, including stop, fail with `auth-required`. A failed authentication must not poison later valid authentication. | `mux-rpc.ts:260-290`; worker integration |
| RPC-03 | An authenticated version-mismatched client can call `vm.stop`. Preserve the six error codes: `protocol-mismatch`, `handshake-required`, `auth-required`, `unknown-method`, `bad-request`, `method-error`. | `mux-rpc.ts`; `worker-main.ts:447-460` |
| RPC-04 | Production dispatch registers `vm.get`, `vm.start`, and `vm.stop`; hello is handled separately. Start/stop return `starting`/`stopping`. Single attach remains v1 behavior. | `worker-main.ts:447-467`; worker integration |
| RPC-05 | `worker.pid` records PID, nonce, start time, and protocol version. The nonce is 16 random bytes encoded as 32 hex characters; publication uses a temporary file and rename after binding. Keep authentication material host-only and out of QEMU argv. Preserve existing file protection and Windows control security requirements without treating POSIX chmod as a Windows ACL. | `worker-main.ts:179-183,289-309`, `client.ts`, worker integration |
| RPC-06 | Preserve actionable mismatch guidance and the `pid <digits>` text used by the TS client parser. Not every message or log byte is frozen. | `mux-rpc.ts:190-197`, `client.ts:236-238`; add a parser regression fixture |
| MUX-01 | Frame header is payload length (u32 big-endian), type (u8), stream ID (u32 big-endian). Preserve types 1–10, maximum 256 KiB frame payload, stream ID parity, reset/FIN semantics, and connection failure on invalid framing. | `sandbox/docs/mux-protocol.md`; `mux-channel.ts`; mux suites |
| MUX-02 | Channel HELLO payload is ASCII `1`; this is separate from RPC authentication/version negotiation. Repeated HELLO resets streams as a peer restart. | `mux-channel.ts`; real frozen guest-daemon interoperability |
| MUX-03 | Preserve the 256 KiB per-stream credit window, 64 KiB credit batches tied to consumer drain, HELLO-before-OPEN behavior, host ping/PONG liveness, and absence of a general stream idle timeout. | `mux-channel.ts`; mux channel/RPC tests |
| ADDR-01 | POSIX control addresses are `<runtimeDir>/<name>.sock`. Windows control addresses are named pipes scoped by the first 16 hex characters of SHA-256 of the lowercased runtime directory. | `sandbox/src/core/sock.ts:21-25`; all production control callers |
| ADDR-02 | Windows QEMU serial/QMP/PTY/mux channels use loopback TCP; these are not worker-control sockets. Named forwards remain control addresses bridged over mux, not guest-facing host TCP listeners. | `transports.ts`, `port-forwards.ts`, `sock.ts` |
| CFG-01 | Missing config means defaults; unreadable/invalid JSON, invalid root shape, malformed egress block, or non-array forwards fail with actionable errors. Preserve flag > environment > state-directory config precedence. | `sandbox/src/config.ts:463-519`; config/CLI tests |
| CFG-02 | Reject the existing removed egress knobs and balloon rename; preserve forward protocol/port/name checks and upstream configuration validation. Unknown-key behavior is surface-specific; see section 3. | `config.ts:532-586` |
| STATE-01 | Preserve state-directory layout, existing version markers, VM IDs, registered bases/hashes, generations, writable disk/seed conventions and metadata readers. Preserve boot-generation semantics except explicit removal of nonce-derived diagnostic bytes. Do not replace `schemaVersion` with a generic `version` key. | `sandbox/src/core/spec.ts`, `registry.ts`, `seed.ts`, `worker-main.ts`; CD-09 |
| STATE-02 | Preserve base-hash domain separation and input ordering. Stale/invalid bases refuse boot without explicit override. Rebuild/current-base adoption and registered-base fallback follow current rules. Host workspace is not deleted by rebuild. | `registry.ts`; registry/reconcile/CLI tests |
| STATE-03 | Pure state derivation prioritizes supplied live facts; production discovery is separate. `Registry.status()` currently supplies `qemuAlive: false`. Reconcile checks VM-directory/process identity and liveness, not nonce matching; distinguish never-started, recorded failure/stop and crash without inventing discovery guarantees. | `state.ts`, `registry.ts`; state/reconcile suites; CD-11 |
| STATE-04 | Last-exit writes use temporary-file/rename semantics. Preserve accepted stop/failure kinds and parser tolerance separately from internal typed errors. | `state.ts:145-180`, `vm-instance.ts`; section 3 |
| BOOT-01 | Preserve guest architecture/machine selection, staged QEMU/image resolution, virtio disks/serials, seed disk, cmdline/fw_cfg keys, fixed guest relays, `noresume`, and strict `-nic none` shape. No system-QEMU fallback. | guest profile/golden args, `qemu.ts`, `paths.ts`, frozen guest scripts |
| BOOT-02 | Boot readiness requires guest mux HELLO and serial login in either order. Preserve stop-through-mux and final-sync opportunity, QMP fallback, deadlines, and grace-timeout outcome. | `vm-instance.ts`; boot/worker suites |
| LIFE-01 | Normal stop, worker crash, and post-reconciliation cleanup are different contracts. QEMU intentionally survives worker crash until reconciliation; foreign processes are not killed. | `qemu.ts`, `registry.ts`; worker/isolation/reconcile suites |
| NET-01 | No guest NIC/SLIRP bypass: guest egress is mediated over mux by the host proxy. Preserve authentication, port/host-policy ordering, placeholders, chaining/no-proxy behavior, and policy-none semantics. | `egress-proxy.ts`; egress unit/integration and strict boot |
| NET-02 | Existing CA/key material must remain readable and preserve guest trust continuity. Newly randomized cryptographic bytes need not be identical. Protected host secret persistence exists; do not promise all secrets are memory-only. | `egress-proxy.ts`, `config.ts`, `sandbox/HARDENING.md` |
| SHARE-01 | Preserve share authentication, WebDAV operations required by the frozen guest, injected-stream access, property/lock restrictions, workspace canonicality, and sync exclusions. Existing tests do not prove general symlink confinement. | `http-share.ts`, share tests, frozen guest sync scripts |
| CLI-01 | Preserve verbs, no-op/refusal behavior, exit codes 0–6, workspace/disk arbitration, base guidance, and SSH refusal before spawning when credentials are absent. | `sandbox/src/cli/vb.ts`; CLI/SSH-refusal suites |
| CLI-02 | Dirty-overlay start gating (see PLAN.md NET-R1): after an unclean host shutdown (`host-shutdown`/`unknown` last-exit), `vb start` refuses unless the overlay passes `qemu-img check` (i.e. `vb doctor --repair`) or the user passes `--allow-unclean`. Baseline scope is CLI-only (`vb.ts` start); the Electron start path lacks the check. The Rust worker/CLI must enforce the refusal for every client path and record the scope change. | `vb.ts:398-407`, `registry.ts` (overlayCheck/uncleanStartBlock); CLI and worker suites |
| PKG-01 | Preserve runtime-layout marker 1, explicit roots, precedence, relocated paths with spaces, external mutable state, asset allowlists and no bundled development private key. Stage native CLI/worker with provenance/direct launch; adapt obsolete TS entry assumptions without weakening validators. Native runtime needs no Node; remaining Electron/build/reference tooling may. | `sandbox/src/runtime-layout.ts`; package tests/docs |

Startup-order fixtures must distinguish bound endpoint, published identity, completed setup, installed RPC/lifecycle handlers, and automatic VM start. The baseline writes boot-generation before arbitration; neither the marker nor successful endpoint connection proves a running guest. See `ARCHITECTURE.md` section 4 for the inspected sequence. Preserve failed-setup behavior separately from the authenticated stop escape hatch of a ready RPC server.

## 3. Corrections and disposition register

| ID | Observed behavior | Direct-replacement disposition |
| --- | --- | --- |
| CD-01 | Both `stop` and `vm.stop` bypass handshake/mismatch gating after authentication, but production registers only `vm.stop`. Bare `stop` reaches `unknown-method`; unit fixtures register an extra alias. | Preserve production `vm.stop` escape hatch. Do not claim a production alias exists. Adding one is an explicit change, not parity evidence. |
| CD-02 | `Paths.socketType()` describes Windows control TCP but has no production callers. Operational control addresses come from `controlSocket()`, which returns named pipes. | **Preserve real behavior; omit stale abstraction.** Named pipes are normative; no need to reproduce an unused misleading helper. |
| CD-03 | RPC request/response limits are 1,048,576 JS UTF-16 code units, not UTF-8 bytes. Each received chunk is decoded independently; split multibyte input may be corrupted. | **Include inexpensive decoding fix.** Decode UTF-8 incrementally for valid fragmented text; retain UTF-16-unit accounting/cap. Add ASCII, supplementary-character and fragmented request/response fixtures. Specify malformed-byte handling with characterization. A new true-byte cap is deferred pending explicit compatibility/resource disposition. |
| CD-04 | Application-config loader/validator do not generally reject unknown keys, despite docs saying they do. Specific removed knobs and malformed fields are rejected. | **Preserve accepted inputs.** Blanket strict validation is not included; correct documentation instead of breaking valid configs. Do not call current config fully runtime-schema-validated. |
| CD-05 | Unknown top-level fields are generally omitted from resolved HostConfig. The entire egress object is retained, recursively hashed by `configGenerationOf`, and cloned into VmSpec. Unknown nested egress fields may therefore change generation/persist. | Separate input acceptance, effective runtime behavior, persistence, and hash inputs. Capture extension-field hash fixtures before porting. Do not normalize these fields away by accident. |
| CD-06 | Last-exit ignores/drops extra fields but rejects unknown kind/reason/failure values. `at` needs only to be a string; numeric exit codes are not restricted to nonnegative integers. | Keep tolerant wire DTO parsing distinct from validated domain types. Fixtures must include extra fields, unknown variants, non-date strings, and fractional exit codes. |
| CD-07 | Metadata readers check selected fields/version markers, not an exhaustive runtime schema. | Do not apply blanket unknown-field rejection or stricter numeric/path validation to existing metadata without a compatibility decision. |
| CD-08 | Failure classification sometimes buckets non-QEMU post-spawn failures as boot-timeout. | **Improve internals, preserve persisted categories initially.** Typed errors/actionable diagnostics are included; external classification changes require a separate justified disposition. |
| CD-09 | Nonce prefixes appear in worker logs and boot-generation. Older hardening connection-accounting text conflicts with close-decrement registration before rejection. | **Include inexpensive hygiene fix.** No nonce-derived bytes in logs/errors/diagnostic markers. Retain protected nonce publication/authentication and generation meaning; capture marker parsing before changing representation. Add no-leak fixtures. Diagnostic nonce bytes do not authenticate QEMU identity. Use current source for accounting. |
| CD-10 | Symlink/traversal behavior is not comprehensively tested. Host canonicality does not prove completed sync; no host-side unsynced-file detector exists. | **Characterize; defer unproven tightening.** Preserve legitimate frozen-guest WebDAV paths. Test mount loss/recovery and retain recoverable guest disks. New symlink prohibitions, host unsynced detection or guest sync redesign are not automatically included. |
| CD-11 | Reconcile matches VM-directory paths in process argv, checks worker liveness, marker presence, staged-binary identity and available UID. It preserves readable last-exit and writes `reaped` only when that read fails. `Registry.status()` supplies `qemuAlive: false`. | **Preserve identity caution and exit hints.** Separate pure-state fixtures from production discovery. Refuse foreign/PID-reuse/inconclusive identity; do not substitute nonce matching or universal `reaped` writes. |
| CD-12 | Current CONNECT parsing mishandles bracketed IPv6 authorities. | **Include inexpensive parser fix.** Parse bracketed IPv6 host/port correctly; test malformed authorities and ensure host/port policy still runs before dialing. No broad policy redesign is implied. |
| CD-13 | Rust task/resource lifetimes need explicit cancellation; preserving callback structure does not supply it. | **Include supervision/cancellation.** Bound stop/join/reap, make stop idempotent, track service tasks and preserve intentional QEMU survival on worker crash. Fault-test hung/disconnected peers without a generic framework. |
| CD-14 | Strict-mode proxy rate/accounting scope is per VM worker, not a global host guarantee. | **Clarify and bound per VM.** Inventory aggregate per-VM limits and instrument denial/accounting. A cross-VM host quota service is deferred. |
| CD-15 | Proxy-token relocation from guest cmdline to fw_cfg needs verified frozen-guest support. Current MITM is implemented but not audited; valid protected CA/key material and upstream verification behavior are load-bearing. | **Defer guest/security expansion.** Keep the frozen guest and compatible token-delivery contract; preserve existing valid CA/key trust. No production TLS-verification bypass, broad verification-policy change or completed-security-audit claim. Escalate incompatibility found by the required CA/TLS spike. |

Included fixes are planning dispositions, not implemented results or blanket permission to change behavior. Complete regression fixtures during authorized implementation. Do not reproduce unrelated defects for byte-perfect translation; escalate consequential discoveries with scope, compatibility and data-risk evidence. Costly scope expansion stays deferred.

## 4. Fixture and verification requirements

Before accepting a port, capture/replay load-bearing values from the TS baseline:

1. QEMU argv/cmdline/fw_cfg vectors across relevant architectures, accelerators, and machines.
2. Mux frames, credit/restart/liveness traces, and real frozen-daemon interoperability.
3. RPC authentication/mismatch/dispatch/error corpus, including production bare-stop behavior and Unicode limits.
4. Metadata, last-exit, base hash, generation, and config-generation extension-field fixtures.
5. Configuration removals, precedence/defaults, tolerated extra fields, and actionable error categories. V8-specific parse messages are not automatically byte-frozen.
6. CLI refusal/output/exit contracts; proxy/share authentication and policy responses; package-layout/credential exclusions.

Normalize only explicitly nondeterministic data such as timestamps, PIDs, nonces, and randomized certificate bytes. Do not normalize away externally meaningful field presence, error codes, ordering, or hash inputs.

Current executable suite names are defined by `sandbox/package.json`. Rust adapters and a skip-aware required-gate runner are planned, not implemented. A skipped prerequisite is not a passing required gate. Historical Linux results do not establish current Rust, TCG, macOS/Windows, relocated-package, signing, or security-audit acceptance.

### Hash compatibility fixtures (M0 specification)

These are fixture requirements, not captured vectors or executed tests. Generate exact expected digests later from the TS oracle; do not invent digest values or assume a Rust serializer reproduces JavaScript serialization.

**Config generation:** `sandbox/src/core/spec.ts:155-188` resolves HostConfig, recursively preserves array order, rebuilds objects using sorted keys while omitting undefined object values, serializes with `JSON.stringify`, hashes the resulting UTF-8 bytes with SHA-256, and keeps the first 12 hex characters. There is no domain separator. The entire egress object is retained, so extension fields can participate.

Capture JavaScript-specific serialization semantics: UTF-16 key sorting followed by JavaScript object enumeration (including integer-index keys), omitted undefined versus retained null, array order, numeric formatting, Unicode escaping and supplementary/lone-surrogate cases. These semantics require oracle fixtures rather than assumptions about Rust map ordering. Nonfinite values are a direct-runtime boundary case, not valid JSON literals; characterize their reachability separately from file-loaded configuration.

**Base hash:** `sandbox/src/core/registry.ts:52-93` hashes each file's full bytes, then hashes `valencebox-base-v1\n<arch>\n` followed, in fixed order, by `<normalized destination>\n<file SHA-256 hex>\n` for `root.qcow2`, `vmlinuz.bin`, and `initramfs.bin`. The result is the full 64-character hex digest. Aarch64 source names have the arm64 suffix, but normalized destination names do not. Timestamps are not hash inputs.

| Fixture | Required assertion / capture |
| --- | --- |
| HASH-C1 | Reordered ordinary object insertion with identical resolved values produces the same config digest. |
| HASH-C2 | An unknown top-level config field omitted by HostConfig resolution leaves its digest unchanged. |
| HASH-C3 | An additional retained egress extension field changes the serialized input; capture the resulting digest from TS. |
| HASH-C4 | An undefined object field is omitted; null is retained. Capture both cases without treating undefined as a JSON literal. |
| HASH-C5 | Integer-index keys such as `9` and `10`, plus non-index `02`, pin final JavaScript enumeration, not merely lexical sorting. |
| HASH-C6 | Reordered host-list arrays pin preserved array order; do not sort them for canonicalization. |
| HASH-C7 | Unicode/supplementary keys, escaping, and numeric representations pin the exact TS hash-input serialization. |
| HASH-B1 | Identical file content under different guest architectures pins the architecture domain prefix. |
| HASH-B2 | Changing and restoring one file byte changes and restores the base digest. |
| HASH-B3 | Swapping distinct file contents between normalized destinations pins name/order association. |

Require captured serialization and digest vectors, not only same/different relationships: distinct inputs are not a mathematical guarantee against hash collisions. Digest compatibility does not require every unrelated metadata JSON file to have identical formatting.

`verifyBaseImage` performs cheap path/manifest self-attestation, not full content rehashing (`registry.ts:157-172`). Preserve that distinction in integrity claims. `baseUpgradeHint` can shortcut using serialized manifest file maps before attempting a content hash (`registry.ts:118-144`); characterize reordered maps and unavailable source files rather than assuming the shortcut is always semantically irrelevant.

## 5. Unresolved readiness gates

- Confirm remaining audited surfaces with fixtures and targeted independent review; this draft is not exhaustive runtime validation.
- Execute included decoding/nonce/IPv6/cancellation dispositions with regression fixtures. True-byte bounds, blanket schema strictness and uncharacterized path tightening are not silently included.
- Preserve existing owner control, bind-first arbitration and refusal of uncertain identity; direct staged Rust launch needs no engine-selection contract.
- Verify writable-disk/metadata continuity and safe adoption/recovery; attempt final sync, preserve backups and retain recoverable unsynced disks without claiming lossless sync.
- Verify dependencies/OS spikes and applicable native CLI/worker/package/boot evidence during separately authorized implementation. Signing/credential-clean public distribution and security audit are independent claims, not completed planning gates.
