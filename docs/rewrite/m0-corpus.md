# M0 corpus contract

**Status:** M0 evidence and dispositions specification (authorized 2026-12-22,
"tonight's sensible scope": fixtures, corpora, boundary specs — no VM starts,
no guest changes, no staged-resource writes). Read with `PLAN.md` §2/§3/§8,
`contracts.md` §2/§4, `ARCHITECTURE.md`, `RUST-STANDARDS.md`. This document is
a **specification**, not a capture run record or implementation approval.

Purpose: define, for every load-bearing contract surface, (1) the concrete TS
sources/tests that pin it and (2) the exact value-bearing **corpus records** M0
must capture from the TS oracle during the authorized capture run (kept
separate from Rust results). Where a value cannot be derived from source alone,
this document lists it with an exact **unresolved-capture** procedure; values
are never invented.

Read-only discipline: this author made **no** writes to `sandbox/src`,
`sandbox/test`, `PLAN.md`, `contracts.md`, `ARCHITECTURE.md`,
`RUST-STANDARDS.md`, or the handover, and ran no TS tests/builds or mutating
git commands. All sources/Tests cited below were read and grepped for this
inventory.

---

## 1. Authority and capture discipline

- `PLAN.md` §2 M0: "Capture TS serialization/digest vectors, protocol/config/CLI
  corpora, scenario manifests, effective baseline settings, and comparable
  measurements." Acceptance: "Isolated reproducible fixtures; unresolved values
  are not invented."
- `PLAN.md` §3: "Record TS reference captures and Rust results separately; this
  is comparison tooling, not production dual-engine support."
- `PLAN.md` §8 M0-authorization row: "fixtures, contracts corpus, boundaries,
  hash-input specs, minimal Rust workspace and test-consumed model/transform
  libraries **under `engine-rs/`** ... no VM start, no guest changes, no
  staged-resource writes. Committing and pushing still require separate
  authorization." (The `engine-rs/` workspace is other members' scope; this
  member produces only fixtures + the two allowed paths.)
- `contracts.md` §4: "Normalize only explicitly nondeterministic data such as
  timestamps, PIDs, nonces, and randomized certificate bytes. Do not normalize
  away externally meaningful field presence, error codes, ordering, or hash
  inputs."
- `RUST-STANDARDS.md` RS-12 / RS-01: keep useful TS reference oracles; reuse
  assertions through deliberate adapters; tolerant legacy readers stay
  tolerant; hash inputs and accepted/rejected fixtures are deterministic.

Rules enforced throughout:

1. **Source-first.** Where an expectation is a literal in `sandbox/src/**` or a
   test in `sandbox/test/**`, the record is `sourceDerived` and can be asserted
   statically (no runtime). Prefer captures from source/test files over
   plain assert lists.
2. **Oracle-captured.** Values that depend on SHA-256 of specific bytes, V8
   `JSON.stringify` serialization, `qemu-img` output, effective accelerator
   discovery, or the real guest daemon are `unresolvedUntilCapture`: they are
   captured during the authorized run, never invented.
3. **Isolation.** Every capture uses its own copied state dir, writable disks,
   host workspace, and port/runtime roots; never two writers on the same
   canonical directory (`PLAN.md` §3).
4. **Normalization registry (§5).** Only listed fields are normalized; field
   presence, error codes, ordering, and hash inputs are never normalized away.
5. **No dual engine.** Rust results and TS captures are recorded separately as
   comparison tooling, never as a supported fallback.

---

## 2. Load-bearing surfaces → oracle map

Every contract in `contracts.md` §2/§4 and `PLAN.md` §3 mapped to the concrete
sources/tests that pin it. Line ranges are from `sandbox/` at THIS worktree;
re-verify ranges against the checked baseline on capture.

| Surface (contract IDs) | Concrete oracle sources | Pin-test scripts (`sandbox/package.json`) | Corpus group (§3) |
|---|---|---|---|
| Config precedence/defaults, fail-closed rejection, unknown-key tolerance (CFG-01, CFG-02, CD-04, CD-05) | `src/config.ts:463-586` (`loadAppConfigFile`, `loadAppConfigFromPath`, `resolveAppConfig`, `validateNetworkConfig`); `src/core/spec.ts:154-165` (`resolveHostConfig` defaults, `resolveStopGraceMs:133-142`) | `test:unit` (`config.unit.ts`), `test:cli` | C-CFG |
| Config-generation hash: stable sort, undefined-omit, array order, JSON UTF-8 → sha256 → 12 hex (CD-05, contracts §4 "Config generation") | `src/core/spec.ts:175-189` (`configGenerationOf` stable/JSON.stringify/computeHash) | `test:unit` (`config.unit.ts`, `golden-args` indirect) | C-HASH |
| Base hash: domain prefix + normalized-name/order + per-file sha256, 64 hex (STATE-02, contracts §4 "Base hash", HASH-B1..B3) | `src/core/registry.ts:47-93` (`archSuffix` `-arm64`, `baseFiles`, `sha256File`, `computeBaseHash`); `verifyBaseImage:157-172`; `baseUpgradeHint:118-145` | `test:unit` (`registry.unit.ts`) | C-HASH |
| State directory layout, `meta.json`, versions, VM IDs, boot-generation, units (STATE-01, STATE-03, CD-07, CD-09) | `src/core/spec.ts:95-126` (`META_SCHEMA_VERSION`, `VM_ID_RE`, `VmMeta`); `src/core/worker-main.ts:348-352` (boot-generation write); `src/core/registry.ts` (BOOT_NEVER/create/rebuild) | `test:unit` (`registry.unit.ts`, `state.unit.ts`) | C-STATE |
| Last-exit codec: kinds/reasons/failures, tolerant parse (STATE-04, CD-06) | `src/core/state.ts:26-50` (lists), `56-58` (`LastExit`), `145-180` (`formatLastExit`/`parseLastExit`); `worker-main.ts:194-209` (`recordConfigError`) | `test:unit` (`state.unit.ts`), `test:cli` | C-STATE |
| Pure state derivation table + `stateLine` (STATE-03, CD-11) | `src/core/state.ts:115-143` (`deriveState`, `isWorkerState`, `isTerminalState`), `90-94` (`stateLine`) | `test:unit` (`state.unit.ts`) | C-STATE |
| RPC v1 handshake, auth-before-version, six codes, dispatch, hello result, UTF-16 cap (RPC-01..06, CD-01, CD-03, CD-09) | `src/core/mux-rpc.ts:37-104` (PROTOCOL_VERSION=1, codes, RpcError), `152` (MAX_REQUEST_LINE), `237-315` (handleRequest order), `190-197` (mismatch text), `335-380` (client); `src/core/worker-main.ts:447-467` (registry: vm.get/vm.start/vm.stop; bare stop → unknown-method) | `test:unit` (`mux-rpc.unit.ts`), `test:worker.integration`, `test:qmp` | C-RPC |
| Worker pidfile fields + publication ordering (RPC-05, OWN-02, CD-09) | `src/core/worker-main.ts:172-184` (`PidFile`, `writePidFile` temp+rename mode 0600), `289-309` (nonce 16B→32 hex, cleanup) | `test:worker.integration`, `test:multi-vm-isolation`, `test:unit` (`registry.unit.ts`) | C-PIDFILE |
| Mux framing/credit/restart/liveness (MUX-01..03, CD-09) | `src/core/mux-channel.ts:40-66` (constants), `90-278` (credit/backpressure), `288-678` (dispatch/hello/ping) | `test:egress` (`mux-channel.unit.ts`, `mux-rpc.unit.ts`), `test:guest-mux` | C-MUX |
| Control addresses (ADDR-01, ADDR-02) | `src/core/sock.ts:21-25` (`controlSocket`: `.sock` vs `\\.\pipe\valencebox-<sha256-16>\-<name>`); `core/transports.ts`, `core/port-forwards.ts` | `test:unit`, package suites | C-PIDFILE (address) |
| QEMU argv/cmdline/fw_cfg, relays, `noresume`, strict `-nic none`, effective accel (BOOT-01, BOOT-02, NET-01, CD) | `src/core/qemu.ts:284-471` (`buildArgs`), `474-542` (`checkAccel`/`checkWhpx`); `src/core/guest-profile.ts:56-123` (machine/cpu/extraCmdline/kernelCmdline incl `noresume`); `src/core/spec.ts:42-43` (GUEST_PROXY_RELAY_PORT=3128, GUEST_SHARE_RELAY_PORT=8081); `src/config.ts` (GuestArch) | `test:unit` (`golden-args.unit.ts`, `guest-profile.unit.ts`), `test:qmp`, `test:boot*` | C-QEMU |
| Cloud-init seed disk: NoCloud CIDATA FAT16 byte layout (BOOT-01, STATE-01 writable-disk/seed conventions) | `src/core/seed.ts:33-222` (`defaultSeedFiles`, `buildSeedImage`, `shortName`, `lfnEntries`) | `test:unit` (`seed.unit.ts`) | C-QEMU (seed) |
| Package layout marker, explicit roots, relocation, credential exclusions (PKG-01, OWN-M5 partial) | `src/runtime-layout.ts:31-111` (RUNTIME_LAYOUT_MARKER/`_VERSION`, dev vs packaged); `src/cli/vb.ts:557-584` (sshDebugKeyProblem — vm-debug never packaged); `src/core/paths.ts` | `test:package` (`runtime-layout.unit.ts`, `package-assets.unit.js`, `package-builder.unit.js`, `packaged-smoke.unit.js`), `test:ssh:refusal` | C-PKG |
| CLI verbs, exit codes 0–6, no-op/refusal, workspace/disk/base arbitration, SSH refusal, dirty-overlay gate (CLI-01, CLI-02, LIFE-01, NET-R1 via PLAN §8) | `src/cli/vb.ts:44-52` (`EXIT`), `267-777` (verbs/help), `780-798` (exitCodeFor); `src/core/arbitration.ts:31-246` (FREE_DISK_FLOOR_BYTES, workspace conflict exit 4, disk exit 3); `src/core/registry.ts:398-409` (`uncleanStartBlock`); `src/core/registry.ts:891-979` (doctor/overlayCheck/qemu-img check) | `test:cli` (`cli.test.ts`), `test:unit` (`arbitration.unit.ts`, `registry.unit.ts`, `reconcile.unit.ts`, `port-forwards.unit.ts`, `client.unit.ts`), `test:ssh:refusal`, `test:package` | C-CLI |
| Egress/strict containment: proxy auth/port-host-policy ordering/placeholders/chaining/no-proxy, CA trust (NET-01, NET-02, CD-12, CD-14) | `src/core/egress-proxy.ts`; `src/config.ts` (`validateNetworkConfig`, upstream parsing); `src/core/spec.ts` (`buildProxyConfig`) | `test:egress` (`egress-proxy.unit.ts`, `egress-mux.unit.ts`), `test:egress:integration`, `test:boot:strict*` | C-EGRESS |
| WebDAV share auth/CRUD/property/sync-exclusion (SHARE-01, CD-10) | `src/core/http-share.ts`; frozen guest `usr/local/libexec/` mount/sync scripts | `test:share` (`share.test.ts`) | C-SHARE |
| Worker manager no-op / engine-boundary (OWN-01, OWN-M5) | `src/core/client.ts` (`spawnWorker`, `findNodeBinary`, `sanitizeWorkerEnv`); `src/core/vm-manager.ts`; `src/main/main.ts` imports | `test:unit` (`boundary.unit.ts`, `client.unit.ts`), `test:ui`, `test:package` | C-PIDFILE / C-PKG |
| Benchmarks / measurements (PLAN §3, RUST-STANDARDS §5) | `test/bench-tunnel.ts` (verify actual outputs before attributing) | `test:bench` | C-BENCH (measurement manifest) |

`test:unit` also includes `guest-profile.unit.ts`, `mux-rpc.unit.ts`, `seed.unit.ts`,
`registry.unit.ts`, `reconcile.unit.ts`, `arbitration.unit.ts`, `port-forwards.unit.ts`,
`client.unit.ts`, `boundary.unit.ts`.

---

## 3. Corpus record groups (M0 capture set)

Each row is one record group; the **oracle source** column names the authoritative
source/test to capture from. Group ID is the schema `group`. Full per-record
schema is in `docs/rewrite/fixtures/schema/corpus-record.schema.json`; captured
records land in `docs/rewrite/fixtures/records/`.

### C-CFG — config load/precedence/rejections
Scenario: give `loadAppConfigFromPath`/`resolveAppConfig`/`validateNetworkConfig`
concrete inputs and capture the error text + precedence. Oracle:
`src/config.ts:463-586`.
- `cfg-missing-defaults`: missing file → `{}` → defaults (`memMb 4096`, `smp 2`,
  `stopGraceMs 120000`, `balloonFloorMb 512`, `egress {}`) — source-derived
  (`spec.ts:155-165`, `29-35`).
- `cfg-invalid-json`: error text includes `: invalid JSON` and `position N`.
- `cfg-nonobject`: "config must be a JSON object (got …)".
- `cfg-egress-nonobject`: `"egress" must be an object`.
- `cfg-forwards-nonarray`: `"portForwards" must be an array`.
- `cfg-dropped-egress-knob` (listenPort/listenHost/enforce): exact removal text.
- `cfg-balloon-rename`: balloonMinMb → balloonFloorMb text.
- `cfg-udp-forward-reject`: `protocol: "udp"` rejection including guestPort text.
- `cfg-guestport-range` / `cfg-hostport-range` / `cfg-fwd-name`:
  1–65535 ints, name `^[a-z0-9-]{1,64}$` texts.
- `cfg-upstream-proxy-error` / `cfg-upstream-noproxy-error`: eager parse failure.
- `cfg-precedence`: `--config` > `VALENCEBOX_CONFIG` > `<state-dir>` (source-derived).
- `cfg-unknown-top-field` (CD-05): unknown top-level field tolerated, omitted from
  resolved `HostConfig`; egress extension field retained (feeds C-HASH).
Invariants: exact actionable message suffixes; precedence order; fail-closed
(never silent `{}` on a present-but-mangled config).

### C-HASH — serialization/digest vectors
Scenario: fixed host-config inputs and fixed base-file bytes; capture the digest.
Oracle: `src/core/spec.ts:175-189` (`configGenerationOf`), `src/core/registry.ts:47-177`
(`computeBaseHash`, `verifyBaseImage`, `baseUpgradeHint`). Implements
`contracts.md` §4 HASH-C1..C7, HASH-B1..B3.
- `hash-c1-keyorder`: reordered ordinary object keys → same 12-hex config digest.
- `hash-c2-unknown-omitted`: unknown top-level field → unchanged digest.
- `hash-c3-egress-extension`: retained egress extension field → **capture** new digest.
- `hash-c4-undefined-null`: undefined object field omitted vs null retained (capture
  serialized input bytes).
- `hash-c5-int-index`: integer-index keys `9`, `10` vs non-index `02` pin JS
  enumeration order (capture serialized bytes + digest).
- `hash-c6-array-order`: reordered host-list arrays preserve order (digest differs).
- `hash-c7-unicode`: Unicode/supplementary keys, escaping, numeric repr (capture
  exact serialized bytes + digest).
- `hash-b1-arch-domain`: same file bytes, x86_64 vs aarch64 → differing 64-hex
  base digest (domain prefix `valencebox-base-v1\n<arch>\n`).
- `hash-b2-byte-flip`: flip/restore one file byte → digest changes/restores.
- `hash-b3-name-order`: swap distinct file contents across normalized destinations
  pins `dst\nsha256\n` order.
- `hash-verify-path`: `verifyBaseImage` cheap self-attestation (no full rehash);
  reason strings for non-sha256 hex / missing root / manifest mismd/unreadable.
- `hash-upgrade-shortcut`: `baseUpgradeHint` manifest-shortcut when both manifests
  equal; fallback to `computeBaseHash`; `prev→cur` summary format (characterize
  reordered maps / unavailable source — `registry.ts:118-145`).
Invariants: 12-hex config digest; 64-hex base digest; no domain separator in
config gen; deterministic (no timestamps). `assertKind: byte-exact` for digests.

### C-STATE — metadata / last-exit / state table
Oracle: `src/core/state.ts`, `src/core/spec.ts:95-126`, `src/core/worker-main.ts:348-352`.
- `state-lastexit-stopped`: `{kind:"stopped", reason, at}` each of the six STOP_REASONS.
- `state-lastexit-failed`: `{kind:"failed", failure, exitCode?, at}` each FAILURE_KIND.
- `state-parse-tolerant` (CD-06): extra fields ignored; unknown kind/reason/failure
  → undefined; `at` need only be a string (non-date ok); fractional exit code
  accepted; numeric exit code not restricted to nonnegative.
- `state-derive-table`: the `deriveState` edges (`state.ts:115-133`) via StateInputs.
- `state-stateline`: `stopped(<reason>)`, `failed(<failure>[ code=<n>])`, bare enum.
- `meta-identity`: `meta.json` fields incl. `schemaVersion:1`, `generation`,
  `baseHash`, `workspaceMb`; `VM_ID_RE` accept/reject; `assertVmId`.
- `boot-generation-marker` (CD-09): capture current `${generation}:boot-<nonce8hex>\n`
  format, then specify the hygiene fix (no nonce-derived bytes) preserving
  generation/arbitration meaning.
Invariants: STOP_REASONS/FAILURE_KINDS membership; field presence; `formatLastExit` =
`JSON.stringify`; `stateLine` exact renderings. Normalize: `at` timestamps (mask).

### C-RPC — RPC auth/mismatch/dispatch/error corpus
Oracle: `src/core/mux-rpc.ts`, `src/core/worker-main.ts:447-467`.
- `rpc-hello-ok`: `vm.hello` → `{protocolVersion:1, buildVersion, pid}`.
- `rpc-hello-auth-required`: unauthenticated (no/non-matching nonce) → `auth-required`
  BEFORE version disclosure; failed auth does not poison next valid auth.
- `rpc-version-mismatch`: `protocol-mismatch`; message text carries
  `kill pid <digits>` (RPC-06 parser regression fixture).
- `rpc-codes`: the six codes `protocol-mismatch`, `handshake-required`,
  `auth-required`, `unknown-method`, `bad-request`, `method-error`.
- `rpc-stop-exit` (CD-01): *production* registry registers `vm.get`/`vm.start`/`vm.stop`;
  bare `stop` reaches `unknown-method` (fixture alias not production).
- `rpc-auth-stop`: authenticated `vm.stop` answered pre-handshake and post-mismatch.
- `rpc-id-correlation`: request/response id match; one request line / one response
  line per `rpc` stream.
- `rpc-cap-unicode` (CD-03): request/response cap is 1,048,576 **UTF-16 code
  units**; add ASCII/supplementary/fragmented fixtures; malformed-byte handling
  characterization; incremental UTF-8 decode fix validated.
- `rpc-malformed`: non-object / missing id/method → `bad-request`; oversized line →
  stream failed.
- `rpc-nonce-host-only` (CD-09): nonce present in pidfile, absent from QEMU argv
  and from logs/markers (no-leak fixtures); timing-safe compare.
Normalize: `pid`, `buildVersion`.

### C-MUX — mux framing/credit/restart/liveness
Oracle: `src/core/mux-channel.ts`.
- `mux-frame-header`: `[u32BE payloadLen][u8 type][u32BE streamId]`, 9-byte header;
  byte-exact frame for a known payload (assertKind: byte-exact).
- `mux-types`: types 1–10 = HELLO OPEN OPEN_OK OPEN_FAIL DATA FIN RESET CREDIT
  PING PONG.
- `mux-window-credit`: window 262144, credit batch 65536, consumer-drain semantics.
- `mux-max-payload`: 262144 max payload; accumulator overflow cap 4 MiB → channel fail.
- `mux-stream-parity`: host odd / guest even ids.
- `mux-hello-restart` (MUX-02/03): HELLO payload ASCII `1`; repeated HELLO resets
  all streams (peer restart).
- `mux-liveness`: host PING every 10 s, PONG within 30 s; no general stream idle
  timeout; OPEN timeout 180 s default.
- `mux-targets`: `rpc`, `attach`, `fwd:<1..65535>`; OPEN_FAIL on no handler.
- `mux-guest-interop` (MUX-02): real frozen guest daemon (Rust) interop/backpressure
  trace — unresolvedUntilCapture (needs guest-mux build; `test:guest-mux`).
Normalize: timestamps/log interleaving; PING/PONG byte-timing (not frozen). Keep
reset/FIN/parity semantics.

### C-QEMU — QEMU argv/cmdline/fw_cfg (incl. relays, noresume, seed)
Oracle: `src/core/qemu.ts:284-471`, `src/core/guest-profile.ts:56-123`,
`src/core/spec.ts:42-43`, `src/core/seed.ts`.
- `qemu-argv-golden`: the `golden-args.unit.ts` vectors (minimal/full/blockdev+seed/
  no-base/no-kernel/microvm/mux unix+tcp) as literal arg arrays; assert strict
  invariants (`-nic none`, no `-netdev`, no `hostfwd`, no `virtio-net`).
- `qemu-cmdline-keys`: `valencebox.proxy_port`, `valencebox.proxy_token`,
  `valencebox.secrets`, `valencebox.share_port`, `valencebox.tunnel_loss=poweroff`,
  plus `noresume` in each profile's `kernelCmdline`; `reboot=t` under microvm.
- `qemu-relay-ports`: GUEST_PROXY_RELAY_PORT=3128, GUEST_SHARE_RELAY_PORT=8081
  (source-derived).
- `qemu-fwcfg`: `opt/org.valencebox.config`, `opt/org.valencebox.mitm-ca` fw_cfg
  entries (placed here not cmdline).
- `qemu-block-graph`: node names `vb-root-base/backing/ovl/root`, `vb-ws-file/ws`,
  `vb-seed-file/seed`; serials `vbroot`/`vbws`/`vbseed`; by-id root link; device
  order vda/vdb/vdc; `-no-user-config -nographic -no-reboot`; `-nodefaults`
  except `virt`; cpu `host`/`max`; `virt,gic-version=3`; machine microvm/pc/virt.
- `qemu-accel-effective` (PLAN §3/§4, CD §7): record requested vs **effective**
  accel (kvm/hvf/whpx/tcg, thread=multi fallback) — unresolvedUntilCapture
  (host-dependent; `qemu.test` requested TCG but logged KVM is not TCG evidence).
- `seed-cidata` (BOOT-01): NoCloud-CIDATA FAT16 byte layout for a fixed file set;
  `meta-data` instance-id `valencebox-<id>-<generation>`; label; 512-sectors;
  normalize the 4 random volume-serial bytes at 0x27.
Invariants (golden args): argument POSITION and byte content are frozen (order-
sensitive, byte-exact) except temp socket paths already literalized in the tests.

### C-PIDFILE — pidfile / publication / addresses upstream
Oracle: `src/core/worker-main.ts:172-309`, `src/core/sock.ts:21-25`,
`src/core/client.ts:109-139`, `src/core/egress-proxy.ts` (nonce host-only).
- `pidfile-shape`: `worker.pid` = `{pid, nonce, startedAt, protocolVersion}`;
  nonce 16 random bytes → 32 hex; mode 0600 temp file + rename; cleanup on exit.
- `pidfile-probe`: existing live pid → refuse; stale pid → reap; bind-first
  arbitration (OWN-02, ARCHITECTURE §4 sequence 1).
- `address-posix`: `controlSocket(runtimeDir, name)` = `<runtimeDir>/<name>.sock`.
- `address-win32`: `\\.\pipe\valencebox-<sha256(lower(runtimeDir))[0:16]>-<name>`
  (capture the derivation as a fixture from `sock.ts`).
- `worker-launch-argv`: detached worker argv order
  `--vm-id --state-dir --runtime-dir --resource-root --images-root --host-config
  --protocol-version --op [--allow-base-mismatch]` (from `client.ts:113-126`);
  stdio appended to `<vm-dir>/logs/worker.log`.
- `save-worker-env`: `sanitizeWorkerEnv` drops host secrets before QEMU argv
  (nonce never in argv) — CD-09.
Normalize: pid, startedAt timestamp, nonce (mask). Address hash is deterministic
(recompute, do not mask).

### C-PKG — packaging layout / marker / credential exclusion / Node no longer required
Oracle: `src/runtime-layout.ts`, `src/cli/vb.ts:557-584`, `src/core/paths.ts`.
- `pkg-marker`: `valenceboxRuntimeLayout: 1`; dev layout when marker absent;
  unsupported marker → fail-closed `RuntimeLayoutError` text.
- `pkg-layout-roots`: dev `<pkgRoot>/resources` + `<pkgRoot>/images`; packaged
  `resources/app/…` with `qemu/` + `images/` as siblings of the package root.
- `pkg-relocation-spaces`: relocated package path with spaces resolves correctly.
- `pkg-credential-exclusion`: `vm-debug` key NEVER bundled; `sshDebugKeyProblem`
  packaged vs source text; packaged SSH requires `--images-root`/env shim.
- `pkg-native-no-node`: native CLI/worker staged with provenance + direct launch;
  no PATH fallback; Node remains only for Electron/build/reference tooling
  (PKG-01, OWN-M5, PLAN §8 M5-R1).
Invariants: marker value; allowlist (no dev key); explicit-roots precedence.

### C-CLI — verbs / exit codes / refusals / dirty-overlay gate
Oracle: `src/cli/vb.ts`, `src/core/arbitration.ts`, `src/core/registry.ts:398-409,891-979`.
- `cli-exit-codes`: 0 ok/no-op · 1 generic · 2 base-hash mismatch · 3 free-disk
  floor · 4 workspace conflict/nested · 5 already running · 6 protocol mismatch
  (byte-exact integers from `vb.ts:44-52`).
- `cli-verbs`: ls/create/start/stop/attach/ssh/logs/rebuild/rm/doctor/`__sshbridge`;
  `help`; unknown verb → exit 1 + `error: unknown verb`.
- `cli-stop-noop`: stopping a stopped VM succeeds (exit 0) — no-op contract.
- `cli-base-mismatch`: exit 2 + guidance (`--allow-base-mismatch`, `vb rebuild`);
  worker-side same check for every client path.
- `cli-workspace-conflict`: exit 4 equal/nested canonical message.
- `cli-disk-floor`: exit 3 `10 GiB` `FREE_DISK_FLOOR_BYTES` + overlay growth reserve.
- `cli-dirty-overlay` (CLI-02 / NET-R1): after last-exit `host-shutdown`/`unknown`
  AND overlay not clean, `vb start` refuses unless `vb doctor --repair` fixed it
  (`qemu-img check -r all`) or `--allow-unclean`; message text from
  `uncleanStartBlock:398-409`. Scope: baseline is CLI-only; Rust must enforce for
  every client path (worker + Electron) and record the scope change.
- `cli-ssh-refusal`: `vb ssh` refuses BEFORE spawning when `vm-debug` absent;
  ProxyCommand bridge quoting (POSIX single-quote vs win32 double-quote).
- `cli-confirm-failclosed`: confirmation declines on non-TTY without `--yes`.
Normalize: `qemu-img check` stdout → `clean: true|false` + bounded output tail;
foreign PIDs.

### C-EGRESS / C-SHARE — proxy & share auth/policy (worker services; M4 block)
Oracle: `src/core/egress-proxy.ts`, `src/config.ts`, `src/core/http-share.ts`,
`test/egress-proxy*.ts`, `test/share.test.ts`.
- `egress-policy-before-dial`: allow/deny/host + port policy evaluated before any
  dial (incl. plain HTTP, CONNECT, MITM re-encrypt, corporate chain).
- `egress-secret-placeholder`: placeholder rewriting in headers, body passthrough.
- `egress-auth-token`: per-session token auth; policy-none keeps auth+port checks.
- `egress-chain-noproxy`: `upstreamProxy` CONNECT chaining + `upstreamNoProxy`
  direct-dial exceptions; loopback always direct.
- `egress-ca-trust` (NET-02): existing CA/key remains readable; `guestCaFile`
  delivered via fw_cfg; guest continuity.
- `egress-ipv6-connect` (CD-12): bracketed IPv6 authority parsing fix.
- `egress-pervm-accounting` (CD-14): proxy rate/accounting scope per worker.
- `share-auth-crud`: share token auth, frozen-guest WebDAV ops, sync exclusions
  (`node_modules`, `.git`, `.DS_Store`, `lost+found`), canonical workspace.
Normalize: randomized CA/cert bytes, generated ports/tokens. Invariants: policy
ordering, method presence, no production TLS-verification bypass.

### C-BENCH — measurement manifest (PLAN §3, RUST-STANDARDS §5)
Oracle: `test/bench-tunnel.ts` (verify actual measured outputs before attributing).
Scenario manifest record: run ID, baseline commit/dirty, engine executable/entry
digest, tool/runtime versions, platform/arch, requested vs effective settings,
prerequisite outcomes. Comparable TS/Rust measurements for worker startup, proxy
setup, mux round-trips/throughput, stalled-peer memory, shutdown stages on the
same hardware/effective config.

---

## 4. Fixture adapter contract

Concrete files: `docs/rewrite/m0-corpus.md` (this), `docs/rewrite/fixtures/`
(`README.md`, `schema/corpus-record.schema.json`, `records/`, `*.fixture.json`).

- **Layout:** all M0 corpora live under `docs/rewrite/fixtures/`. Captured values
  go in `records/<group-slug>-<scenario-slug>.json`, each conforming to
  `schema/corpus-record.schema.json`. Spec-only templates live at the fixtures
  root as `*.fixture.json`.
- **Naming:** `group` matches a C-* group above; `recordId` is kebab-case
  `group-scenario`; file name mirrors `recordId` with `.json` and a `records/`
  prefix for captures.
- **Schema:** each record is one JSON object with `group`, `recordId`,
  `contractIds[]`, `oracleSource[]` (`{path, lines}`), `scenario{title,input}`,
  `expected` (null when unresolved), `invariants[]`, `nondeterminism[]`,
  `unresolvedUntilCapture?`, `assertKind`, `disposition?`, `notes?`. See schema
  for `additionalProperties:false` so fields are not quietly dropped.
- **Prefer source/test captures over plain-assert lists:** every `expected` value
  names its `oracleSource` `file:lines`. Static literals (constants, error text,
  exit codes, argparse vectors) are asserted directly from source; only
  digest/serialization/runtime values are marked `unresolvedUntilCapture`.
- **Capture-run procedure** (authorized separately, `PLAN.md` §3): run the named
  TS suites/builds in an isolated copy, record engine entry digest + effective
  settings per PLAN §4 report fields, write records under `records/` with a
  manifest, preserve logs before disposable scratch cleanup.

---

## 5. Normalization registry (approved nondeterminism only)

| Field | Normalization | Applies to |
|---|---|---|
| `at` (last-exit / meta created / startedAt) | mask (real value discarded) | C-STATE, C-PIDFILE |
| `pid` (worker / QEMU) | mask | C-RPC, C-PIDFILE, C-CLI |
| `nonce` (16B → 32 hex) | mask; PRESENCE and 32-hex shape frozen | C-RPC, C-PIDFILE |
| `-arm64` suffix only in src name, never dst | preserved (semantic) | C-HASH |
| PING/PONG byte timing & interleaving | not captured | C-MUX |
| Randomized CA/cert bytes, generated ports/tokens | mask; readability/trust continuity preserved | C-EGRESS, C-SHARE |
| Seed volume-serial (4 random bytes @0x27) | mask | C-QEMU |
| `qemu-img check` stdout | bounded tail; `clean:true|false` preserved | C-CLI, C-STATE |
| Config `generation` string bytes (once value set) | masked | C-STATE |
| Unknown-kind/extra-field in tolerant readers | NOT normalized (preserved) | C-STATE, C-RPC, C-HASH (inputs) |

Never normalized: error codes, field presence, ordering, hash input bytes,
first-12/64-hex digest values, `-nic none`, exit codes 0–6.

---

## 6. Unresolved-capture list (must come from the TS oracle, procedure given)

Values that cannot be derived from source alone; each is captured during the
authorized run. **Do not invent any of these.**

1. **Config-generation digests (12 hex)** for HASH-C1..C7 inputs. Procedure: for
   each `scenario.input` HostConfig, call `configGenerationOf` (`spec.ts:175-189`)
   under Node 24 and record the 12-hex digest AND the exact serialized string fed
   to SHA-256 (stringify the stable() result) — the serialized bytes pin V8
   `JSON.stringify` ordering/escaping (integer-index keys, lone surrogates,
   nonfinite reachability) that Rust must reproduce exactly.
2. **Base-hash digests (64 hex)** for HASH-B1..B3. Procedure: write the fixed
   base-file bytes to temp files, call `computeBaseHash` (`registry.ts:81-93`) per
   arch, record `hash` + `files` map. Also record individual file SHA-256 via
   `sha256File` ordering (chunked 1 MiB read) to pin the file-hash step.
3. **V8 serialization edge bytes** for `undefined`-omit vs `null`-retain,
   integer-index enumeration, and Unicode/supplementary escaping. Procedure:
   capture `JSON.stringify(stable(obj))` output bytes (not just the digest) under
   the orphan-link/target Node.
4. **Effective accelerator discovery.** Procedure: resolve `QemuProcess.checkAccel`
   / `resolveAccels` (`qemu.ts:474-593`) on the capture host for each arch;
   record requested vs effective name and whether TCG fallback was used. Mark
   unknown if prereqs unavailable (PLAN §4 BLOCKED, not N/A).
5. **Real guest mux interop / credit/restart/backpressure traces** (MUX-02/03).
   Procedure: run `npm run test:guest-mux` with the guest daemon built; record
   interop scenarios. Cargo-test success alone is not wire interop evidence.
6. **`qemu-img check` output** for clean vs dirty overlays (CLI-02). Procedure:
   run `checkOverlay` (`registry.ts:970-977`) against a known-clean and a
   corrupted overlay; capture `clean` booleans and bounded output tail. Depends on
   staged `qemu-img`.
7. **`vm.get` status/condition shape** (RPC-04 / worker integration). Procedure:
   capture the `VmGetResult.status` + `conditions` object from a real/worker
   integration run (`worker.integration.ts`) so Rust reproduces field names.
8. **`buildVersion` reported by `vm.hello`.** Procedure: read
   `sandbox/package.json` `version` (`vb.ts:200-206`) at capture time; record it.
   (Derivable now = `0.1.1`, but confirm from the oracle.)
9. **Non-finite / lone-surrogate reachability** in `configGenerationOf`
   (CD-03/CD-05, contracts §4 "nonfinite values... characterize reachability").
   Procedure: probe whether such values can reach `resolveHostConfig` from
   file-loaded JSON; if unreachable, record that disposition rather than a value.
10. **Measurement baselines** (C-BENCH). Procedure: run `test/bench-tunnel.ts`,
    verify its actual measured outputs before attributing them; set budgets after
    collection and maintainer agreement.

---

## 7. What this member verified (scope and blockers)

Verified by reading/grepping sources and tests in this worktree (no execution):

- Extracted constants/values from `config.ts`, `spec.ts`, `registry.ts`,
  `state.ts`, `seed.ts`, `mux-channel.ts`, `mux-rpc.ts`, `sock.ts`,
  `guest-profile.ts`, `qemu.ts`, `worker-main.ts`, `client.ts`,
  `arbitration.ts`, `runtime-layout.ts`, `vb.ts`, `package.json`.
- Confirmed exit-code table (`vb.ts:44-52`), six RPC codes, PROTOCOL_VERSION=1,
  mux constants (window/credit/batch/ping/pong/max payload), relay ports 3128/8081,
  pidfile fields, controlSocket (POSIX vs win32 pipe), RUNTIME_LAYOUT marker,
  config error texts, `noresume`/cmdline/fw_cfg keys, block-graph node names +
  serials, base-hash/domain construction, last-exit codec, `uncleanStartBlock`.
- Mapped every §2 contract row to pinned sources/tests (table above).

**Blockers / non-goals for this member:** the `engine-rs/` crate workspace is
other members' scope (per PLAN §8 M0 authorization) and is NOT created here. The
computable digest vectors require the authorized TS capture run (this session is
read-only). No VM start, guest change, staged-resource write, build, or test was
executed; none was authorized here. Historical suite names are baseline
`sandbox/package.json` commands, not evidence the Rust boundary accepts them today
(`PLAN.md` §3).

---

## 8. Files created by this member

- `docs/rewrite/m0-corpus.md` (this contract document).
- `docs/rewrite/fixtures/README.md` — adapter summary + layout.
- `docs/rewrite/fixtures/schema/corpus-record.schema.json` — corpus record JSON Schema.
- `docs/rewrite/fixtures/records/` — empty until the authorized capture run
  (this member wrote no captured records; none invented).
