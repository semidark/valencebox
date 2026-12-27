# PARITY MATRIX — TS oracle (`sandbox/`) vs Rust engine (`engine-rs/`)

**Date:** 2026-12-24 · **Type:** definition-of-done gate artifact (READ-ONLY audit)
**Method:** working tree (not git HEAD) — includes uncommitted in-flight work
(rebuild/attach/logs/ssh in the Rust CLI, the `vb ls` drift marker, the share
`OPTIONS` fix, and the chunked-body MITM parser). TS oracle =
`sandbox/src/cli/vb.ts` (799 lines, fully read) + `sandbox/src/config.ts`
(fully read); Rust = `engine-rs/crates/vb-cli`, `vb-bin`, `vb-egress`,
`vb-config`, `vb-share-http`, `vb-egress-io`.
**Caveat:** `engine-rs/review/REVIEW-2026-12-24.md` + `findings-w*.md` are a
same-day snapshot; three findings recorded there are superseded by the working
tree (noted inline at §6).

## Legend

| Status | Meaning |
| --- | --- |
| IMPL | Implemented in Rust with oracle-equivalent behavior; citations both sides |
| DEV | Implemented, but a recorded behavioral deviation exists (see §5 `D-nn`) |
| MISS | Verb/flag/knob absent Rust-side |
| N/A | Not CLI-parity scope (e.g. Electron-shell-only knob) |

## 1. Verb × flag matrix

Dispatch (TS): `sandbox/src/cli/vb.ts:759-778`; unknown verb → exit 1 (`vb.ts:775`).
Parser (Rust): `engine-rs/crates/vb-cli/src/command.rs` (`ParsedCommand::parse`).
Globals both sides: `--state-dir`, `--config` (TS `makePaths` `vb.ts:162`; Rust
`GlobalArgs` `command.rs:50-67`). TS bool flags + shorthands: `vb.ts:70`
(`yes, follow, repair, allow-base-mismatch, allow-unclean, force`), `-f`→follow,
`-y`→yes (`vb.ts:97-100`).

| Verb | Flags (verified) | TS oracle | Rust | Status |
| --- | --- | --- | --- | --- |
| `ls` | (globals) | `vb.ts:267-319`; reconcile-on-touch; drift marker `" (config changed)"` `vb.ts:279-303` | `vb-bin/src/cli.rs:433-474`; columns `cli.rs:192-214`; drift marker `cli.rs:189-209` (`configGeneration` compare) | IMPL — drift marker **now at parity** (supersedes review M8, see §6) |
| `create` | `--guest`, `--mem`, `--cpus`, `--egress`, `--workspace`, `--user-data`, `--workspace-mb`, `--yes` | `vb.ts:321-368` (workspace `:337`, base import `:338`, arbitration `:339-351`, mkdir-after-arbitration `:352-354`, `--workspace-mb` `:363`) | `cli.rs:476-658`; flags `command.rs:103-116`; confirm `cli.rs:483-486`; arbitration-before-import `cli.rs:487-493`; memory warning `cli.rs:579-587` | DEV (D-09, D-10, D-11) |
| `start` | `--allow-base-mismatch`, `--allow-unclean` | `vb.ts:370-452`; base gate `:376-390`; dirty-overlay gate `:402-407` | `cli.rs:660-760`; base gate + gap comment `cli.rs:669-670` | DEV (D-12) |
| `stop` | (globals) | `vb.ts:454-487` (no-op contract `:463`); `gracefulStop` `:496-522` | `cli.rs:762-817`; `stop_and_verify` `cli.rs:268-307`; persisted-spec grace (M6-R1) | DEV (D-08) |
| `attach` | (id) | `vb.ts:524-546`; `setRawMode` `vb.ts:530` | `cli.rs:819-890`; `RawTerminal`/stty `cli.rs:1235-1281` | DEV (D-03) |
| `ssh` | `--` passthrough | `vb.ts:572-607`; passthrough `vb.ts:599`; key-problem wording `:557-570` | `cli.rs:892-958`; `ssh_args` `cli.rs:921+`; passthrough `command.rs:143-147,242-245` (test `:390-395`); dev-only key wording `cli.rs:898-907` | DEV (D-13) |
| `__sshbridge` | `<id> <forward>` | `vb.ts:613-625` | `command.rs:150-154` (`SshBridgeCommand`) | IMPL |
| `logs` | `<file>`, `-f`/`--follow` | `vb.ts:627-664`; list mode `:634-637`; SIGINT→`EXIT.OK` `:656-663` | `cli.rs:970-1031`; `LogsCommand` `command.rs:157-163`; exit-130 comment `cli.rs:1014-1017` | DEV (D-02) — **no `--tail` in either impl** (parity) |
| `rebuild` | `--yes`, `--force`, **`--force-after-uncertain-sync`** (Rust-only) | `vb.ts:666-691` | `cli.rs:1033-1108`; flag `command.rs:166-175` | DEV (D-08) |
| `rm` | `--yes`, `--force`, **`--force-after-uncertain-sync`** (Rust-only) | `vb.ts:693-715` | `cli.rs:1110-1161`; flag `command.rs:177-187` | DEV (D-08) |
| `doctor` | `--repair` | `vb.ts:717-729` | `cli.rs:1163-1212`; `DoctorCommand` `command.rs:189-194` | IMPL |
| `help` / `--help` | — | `vb.ts:731-757`; alias in dispatch `:759-778` | `vb-cli/src/usage.rs` (usage text pinned to `ExitCode` so it "cannot drift", `usage.rs:15`) | IMPL |

Rust-only CLI surface: `--force-after-uncertain-sync` on rebuild/rm
(`command.rs:166-187`; M6-R1, `docs/rewrite/PLAN.md:110`). Parse-time vm-id /
forward-name validation is Rust hardening with unchanged exit codes
(`command.rs:10-12`, verbatim: *"Deliberate fail-closed hardening (vs. the TS
CLI, which defers): vm ids and forward names are validated HERE"*).

## 2. Exit-code contract

| Code | TS (`vb.ts:44-52`) | Rust |
| --- | --- | --- |
| 0 | `OK` (ok / no-op) | `vb-cli/src/exit.rs` `ExitCode` mirror — IMPL |
| 1 | `GENERIC` (also unknown verb, `vb.ts:775`) | IMPL |
| 2 | `BASE_MISMATCH` | IMPL |
| 3 | `DISK_FLOOR` | IMPL |
| 4 | `WORKSPACE_CONFLICT` | IMPL |
| 5 | `ALREADY_RUNNING` | IMPL |
| 6 | `PROTOCOL_MISMATCH` | IMPL |

Sole documented exit-code deviation: `logs -f` under SIGINT → shell 130
(Rust) vs 0 (TS) — D-02.

## 3. Config knobs (`sandbox.config.json`)

TS schema: `sandbox/src/config.ts`; validation `validateNetworkConfig`
`config.ts:532-586`. Rust: `vb-config/src/{load,validate,defaults}.rs` +
`vb-egress/src/config.rs`; oracle-mirroring validator with CD-04 note
(`vb-config/src/validate.rs:1-22`).

| Knob | TS | Rust | Status |
| --- | --- | --- | --- |
| `guest` | `config.ts` (GuestArch); `selectGuest` used `vb.ts:326-333` | `vb-config`; `command.rs:26` | IMPL |
| `accel` | `config.ts` | `vb-config` | IMPL |
| `workspaceDir` | `config.ts:386` → `core/spec.ts:200` (`workspaceDir: cfg.workspaceDir`) | consumed in spec serialization `vb-bin/src/spec.rs:102-103` (not in the `vb-config` loader) | IMPL |
| `memMb`, `smp`, `balloonFloorMb` | `config.ts` | `vb-config/src/defaults.rs` + `validate.rs` | IMPL |
| `stopGraceMs` (1000–600000) | `config.ts` | `vb-config` | IMPL (source-of-truth change on stop/rebuild/rm — D-08) |
| `gpuEnabled` | `config.ts:412` → **Electron only** (`main/main.ts:80`) | no consumer in `engine-rs` | N/A (shell scope) |
| `swapCtrlCmd` | `config.ts:440` → **Electron only** (`main.ts:161`, `renderer.ts:236-238`) | no consumer in `engine-rs` | N/A (shell scope) |
| `egress` (13 keys, below) | `config.ts` | `vb-egress/src/config.rs` | IMPL + D-15 |
| `portForwards` | `config.ts`; `protocol:"udp"` rejected | `vb-config/src/validate.rs:5-9` (udp always an error) | IMPL |
| Dropped knobs `egress.listenPort/listHost/enforce`, `balloonMinMb` | rejected with removal messages | rejected with removal messages (`vb-egress/src/config.rs:106-112`, `validate.rs:5-9`) | IMPL (parity, fail-closed) |

Egress keys (all 13 present both sides; Rust `KNOWN_KEYS`
`vb-egress/src/config.rs:79`): `policy`, `allowHosts`, `denyHosts`,
`allowPorts`, `allowAll`, `enableMitm`, `secrets` (`env`/`value`/`fromFile`/
`fromEnv`/`hosts`), `caCertFile`, `maxConnections`, `rateLimitPerMin`,
`upstreamProxy`, `upstreamNoProxy`, `guestCaFile`.

## 4. Sub-system rows (outside the verb table)

| Sub-system | TS | Rust | Status |
| --- | --- | --- | --- |
| Egress proxy (CONNECT/plain, policy, auth, injection) | `sandbox/src/core/egress-proxy.ts` | `vb-egress-io` / worker wiring | IMPL (unit/integration suites both sides) |
| MITM TLS interception | `egress-proxy.ts` (`selfsigned`+`@peculiar/x509`) | `vb-egress-io/src/certs.rs` + `mitm.rs` | DEV — D-01, D-06 |
| WebDAV share | `sandbox/src/share/http-share.ts` (nephele) | `vb-share-http`, `vb-share-fs` | DEV — D-07 |
| win32 runtime | boot-verified per `docs/spike-strict-portability/RESULTS-windows.md` | **not runtime-verified** | DEV — D-04 |

## 5. Recorded deviations (verbatim sources)

**D-01 — RESOLVED (2026-12-24, chunked-body task).** Chunked guest request
bodies are now streamed: `ChunkedBodyParser` (`vb-egress-io/src/mitm.rs`)
de-frames incrementally (bounded carry, never whole-body), feeds the
`StreamingBodyRewriter`, and re-frames chunked upstream byte-identically to the
CL path — matching the oracle (`egress-proxy.ts:1319` `handleMitmRequest`,
`req.pipe` at 1429). 501 remains only for *malformed* framing (fail-closed).
Proven by `mitm_chunked_body_rewrites_placeholder_split_across_chunks` +
`mitm_refuses_malformed_chunked_request_body`. Residual minor deviations:
bare-LF chunk lines and non-chunked TE codings are stricter than the
llhttp-lenient oracle.

**D-02 — `vb logs -f`: SIGINT exits 130 (Rust) vs 0 (TS).**
Rust: `vb-bin/src/cli.rs:1014-1017` — *"No signal-handling crate is permitted
here, so the DEFAULT SIGINT disposition (terminate; shell exit code 130) is the
accepted exit path — a deliberate deviation from the oracle's clean
`return EXIT.OK`."* TS: `vb.ts:656-663` SIGINT → resolve → `EXIT.OK`.

**D-03 — `attach` raw mode via `stty` subprocess (Rust) vs `setRawMode` (TS).**
Rust: `cli.rs:1235-1249` — *"No libc and no unsafe: the terminal is
reconfigured through `stty` subprocesses — the saved state (`stty -g`) is
applied as `raw -echo` and restored on drop."* TS: `vb.ts:530`
`process.stdin.setRawMode`. Non-TTY stdin keeps cooked mode both sides.

**D-04 — win32: compile-verified, not runtime-verified; boot wiring in flight.**
Recorded evidence: win32 named-pipe lock unimplemented
(`UnsupportedPlatform`) — `vb-workerd/src/lock.rs:42-43,105-107`,
`vb-rpc-io/src/server.rs:17` (`REVIEW-2026-12-24.md:194`; `findings-w6.md:14`
F-06); `start_forwards` binds `UnixListener` unconditionally
(`findings-w2.md:22` F10, `assembly.rs:725-761`); worker spawn not
detached/`windowsHide` (`findings-w4.md:15` W4-7, `vb-bin/src/spawn.rs:38-48`);
*"win32/macOS untested"* (`findings-w2.md:31`); gates manifest explicitly
excludes *"macOS/Windows platform gates"* (`engine-rs/gates/README.md:284`);
win32 pipe/RPC gaps listed OPEN in `EVIDENCE-2026-12-24-h3.md:185`.
**Honesty note:** the literal phrases "compile-verified" and a win32
"boot wiring in flight" note do **not** appear anywhere in the repo (grepped);
the above is the closest recorded evidence. TS win32 is boot-verified against
the pinned QEMU (`docs/spike-strict-portability/RESULTS-windows.md`, incl. the
SAC unsigned-QEMU blocker, F9).

**D-05 — aws-lc-sys build prerequisite (MSVC note).**
**Honesty note:** no verbatim "aws-lc-sys MSVC cross-compile" note exists in
`docs/spike-mitm-ca-trust/RESULTS.md` (read fully) or elsewhere (repo-wide
grep: "MSVC" appears only in `scripts/build-qemu.ps1`, unrelated). Closest
recorded evidence: `docs/rewrite/spike-dependencies.md` §6.1 — *"aws-lc-sys
compiles C at build time (pre-generated bindings, no CMake for non-FIPS) — a
C/C++ compiler becomes a build prerequisite on all three platforms; this is
the main reproducibility cost and belongs in the §10 build matrix"*; plus
pre-generated bindings for x86_64/aarch64 Linux/macOS/Windows (non-FIPS).
Lockfile facts: `engine-rs/Cargo.lock:62` (`aws-lc-sys`), `:109` + `:213`
(`find-msvc-tools`, the MSVC-toolchain-detection build-dep aws-lc-sys pulls
in on Windows targets).

**D-06 — MITM: "implemented, not security-audited" (both implementations).**
`sandbox/HARDENING.md:136-149` — *"since the 2026-12 MITM port, every
capability below is also implemented in the native Rust runtime
(`engine-rs/`), **without a security audit**"* … *"These are implementation
observations, not an audit and not a guest-trust proof."*
`docs/spike-mitm-ca-trust/RESULTS.md:163-165` — *"the MITM design remains
unaudited (`sandbox/HARDENING.md`)"*. Do not represent MITM as audited.

**D-07 — `OPTIONS *`: Rust 400 (fail-closed policy) vs oracle 404.**
`engine-rs/crates/vb-share-http/src/response.rs:32-35` — *"`OPTIONS *` stays
the policy's fail-closed 400 (the oracle's express 404s it — no route matches
`*` — and advertises nothing there; davfs2 only sends origin-form)."* Regular
`OPTIONS` is at parity (`response.rs:21-31`: 200 + `DAV: 1, 3`, auth-exempt).

**D-08 — Destructive-op sync gates stricter than TS (M6-R1).**
Design authority: `docs/rewrite/PLAN.md:110` — *"After a failed, timed-out,
unreachable or otherwise uncertain shutdown/sync, destructive verbs REFUSE and
preserve the VM dir … an explicit, separately authorized override (e.g. a
documented `--force-after-uncertain-sync`-style flag plus confirmation) is
required … client waits must use the VM's persisted spec grace (meta.json
spec.stopGraceMs), not only the current host config value."* Rust:
`command.rs:172-174,184-186` (flag docs), `cli.rs` rebuild `1033-1108` /
remove `1110-1161` / stop `762-817` (`stop_and_verify` `268-307`,
`record_uncertain`). TS baseline: `gracefulStop` `vb.ts:496-522` "failed +
continue" shortcut, which PLAN.md explicitly supersedes. Also changes grace
source-of-truth vs TS (persisted spec vs current host config).

**D-09 — `create` ordering: arbitration before base import (Rust) vs after (TS).**
`vb-bin/src/cli.rs:487-493` — *"Workspace arbitration (exit 4) runs before the
base import so a refused create never touches the base store. (The TS oracle
imports the base first and arbitrates after — the arbitration outcome and
messages are identical; documented deviation.)"* TS: `vb.ts:338-339`
(`importBase` then `runArbitration`).

**D-10 — RESOLVED (2026-12-24, create-gate task).** Rust `create` now uses the
oracle's arbitration workspace gate (`vb_arbitrate::gate_workspace_dir`,
`checks.rs:182-215`) instead of an unconditional confirm: default / under
`<stateDir>/workspaces` creates proceed silently; a user dir outside the
allowlist prompts (`ask_yes_no`, oracle `vb.ts:209-214`), `--yes` skips, and a
non-TTY fails closed with the byte-identical message. Proven by
`vb-bin/tests/create_confirm.rs` (7 tests). Residual: stdin-EOF declines (oracle
would hang) — a fail-closed deviation; TTY prompt leg matches by construction
(no pty harness).

**D-11 — Rust `create` prints the memory-overcommit warning; oracle never does.**
`cli.rs:579-587` — *"Oracle `verbStart` surfaces warnings as stderr
`warning: …` lines; the oracle create computes the same warning inside
`runArbitration` but never prints it — surfacing it here is the parity the
review asked for."*

**D-12 — `start` base-upgrade hint is a gap (Rust).**
`cli.rs:669-670` — *"The upgrade hint (image rescan) is a gap; the
existence/attestation half runs through the store."* TS: `vb.ts:376-390`.

**D-13 — `ssh` debug-key problem wording: Rust dev-only; TS has packaged + dev variants.**
Rust: `cli.rs:898-907` (dev-only wording). TS: `vb.ts:557-570`
(`sshDebugKeyProblem`, packaged vs dev).

**D-14 — Parse-time id/name validation (Rust hardening).**
`command.rs:10-12` (quoted in §1): vm ids and forward names validated at parse
so a path-traversal id never reaches a socket path; *"Exit codes are
unchanged."* TS defers validation to later stages.

**D-15 — REVERSED: Rust rejects unknown `egress` keys; TS tolerates them.**
Rust: `vb-egress/src/config.rs:113-122` — *"egress.{other} is not a recognized
config key (fail-closed: a typo'd knob must not boot with less containment)"*
(`KNOWN_KEYS` 13 entries, `config.rs:79`). TS tolerates unknown keys:
`vb-config/src/validate.rs:11-13` — *"Note (CD-04): the oracle does NOT
blanket-reject unknown keys — accepted inputs are preserved; only the specific
removed knobs and malformed fields below are rejected."* (AGENTS.md agrees:
"Unknown keys are **not** blanket-rejected" in TS; the Rust worker is stricter
by design.) Consequence: a config with a typo'd egress key boots on TS but is
refused on Rust.

**D-16 — Absolute-form `https://` targets on the plain-forward path: Rust
fails closed with 501; TS dials the upstream with TLS.**
Rust: `vb-egress-io/src/session.rs:219-223` — 501 *"https:// forwarding not
implemented"* (fail-closed rather than forwarding in the clear). TS:
`egress-proxy.ts:957-959` (`forwardRequest` sets `useTls` for `https:`
targets). Practical exposure is small — standard proxy clients use CONNECT
for https through an http proxy (the guest's `https_proxy` path is CONNECT)
— so recorded rather than fixed. Found in the 2026-12-24 integration-pass
refusal sweep.

**D-17 — REVERSED (leniency): Rust `vb ls` tolerates a corrupt `meta.json`
(`"spec": null`); the TS oracle crashes listing it.**
TS: `vb.ts:301` dereferences `spec.configGeneration` unguarded → unhandled
rejection on a corrupt entry. Rust: `cli.rs:212` treats the missing spec as
no-drift and lists the entry. Discovered by the 2026-12-24 foreign-scan
triage (fixture observation); Rust's behavior is strictly more robust.

## 6. Summary counts

- **Verbs:** 12/12 implemented Rust-side (`ls`, `create`, `start`, `stop`,
  `attach`, `ssh`, `__sshbridge`, `logs`, `rebuild`, `rm`, `doctor`,
  `help`/`--help`). **Verb-level missing: 0.** Verb rows with deviations: 9
  (all but `ls`, `doctor`, `help`).
- **Flags:** every TS flag ported (incl. `--` passthrough, `-f`/`-y`); 1
  Rust-only flag (`--force-after-uncertain-sync`). No TS flag missing.
- **Config knobs:** 11 top-level TS knobs — 9 IMPL, 2 N/A (Electron-shell
  scope: `gpuEnabled`, `swapCtrlCmd`); egress 13/13 keys + 4 dropped-knob
  rejection behaviors at parity; 1 reversed strictness deviation (D-15).
- **Recorded deviations: 17** (D-01…D-17), **2 resolved during the session**
  (D-01 chunked MITM bodies, D-10 create confirmation gate — both fixed and
  test-proven 2026-12-24). Remaining 15: behavioral 6 (D-02, D-03, D-07,
  D-11, D-12, D-16), stricter-than-oracle 4 (D-08, D-09, D-14, D-15),
  reversed leniency 1 (D-17), wording 1 (D-13), platform/verification 1
  (D-04), build-dependency note 1 (D-05), security-labeling 1 (D-06).
- **Superseded review findings (working tree moved past the snapshot):**
  1. `vb ls` "(config changed)" drift marker — recorded MISSING
     (`REVIEW-2026-12-24.md:60,197,277` M8; `findings-w6.md:9` F-01), now
     implemented (`cli.rs:189-209`).
  2. rebuild/attach/logs/ssh refusals "OPEN" (`findings-w6.md:32`) — the
     verbs and gates are implemented in the working tree (D-02/D-03/D-08
     describe remaining behavioral deltas only).
  3. Share `OPTIONS` — "uncommitted OPTIONS fix" already in tree
     (`EVIDENCE-2026-12-24-h2-native.md:3`), parity documented at
     `response.rs:21-35` (residual `OPTIONS *` delta = D-07).

## 7. SURPRISES

1. **The review folder is stale in three places** (§6): the drift marker,
   rebuild/attach/logs/ssh, and OPTIONS are all further along than
   `findings-w6.md`/`REVIEW` recorded. Any gate that reads those files will
   under-report parity.
2. **Rust `create` prompts unconditionally** (D-10) — a user-visible change
   vs the oracle for scripted creates lacking `--yes`; the oracle only prompts
   for workspaces outside its safe-prefix allowlist.
3. **Rust `create` prints a warning the oracle computes and swallows** (D-11)
   — an intentional, code-commented parity fix, but still an output diff.
4. **Stop-grace source-of-truth moved** (D-08/M6-R1): Rust waits use the
   *persisted* `meta.json` spec grace, TS the current host config — behavior
   diverges exactly when config is edited between `create` and `stop`.
5. **No `--tail` on `logs` in either implementation** — parity, contrary to
   an earlier working assumption; TS `verbLogs` (`vb.ts:627-664`) is
   follow-or-dump only.
6. **Two required-deviation phrasings have no verbatim source:** "win32
   compile-verified-not-runtime" (closest: `findings-w2.md:31` "win32/macOS
   untested" + gates-manifest exclusion) and "aws-lc-sys MSVC cross-compile"
   (closest: `spike-dependencies.md` §6.1 C-compiler/build-matrix note +
   `Cargo.lock` `find-msvc-tools`). Recorded honestly in D-04/D-05 rather
   than quoted as if verbatim.
7. **The reversed deviation (D-15) is a boot-blocker class difference:** a
   typo'd egress key that TS ignores makes the Rust worker refuse to start —
   deliberate, but the only knob where Rust is strictly stricter at config
   load.
8. **The chunked-body 501 fix is half-landed** (D-01): the incremental
   de-framer exists in `mitm.rs` while the fail-closed 501 arm is still the
   live driver behavior — a mid-refactor snapshot, not a settled state.
   *(Resolved later the same day: the 501 arm is gone for well-formed
   chunked bodies; see D-01.)*
---

## Post-closure appendix (2026-12-25): shared feature — free page reporting

Not a deviation: a product decision applied to BOTH implementations
(recorded in `docs/designs/host-memory-overcommit-ballooning.md`). The
virtio-balloon device line now emits `free-page-reporting=on` on both sides
(`sandbox/src/core/qemu.ts:447`, `engine-rs/crates/vb-qemu/src/args.rs:327`),
so the emitted QEMU args stay byte-identical everywhere. The old bare
`virtio-balloon{pci|device}` golden entries were updated in both fixtures.
All other parity rows unchanged; gates re-run green (sandbox `test:unit`,
`cargo test --workspace` exit 0, clippy `-D warnings`).

---

## Doctrine appendix (2026-12-25): oracle freeze — new features are Rust-only

This matrix is a **historical record** of the TS-parity work — not a backlog
and not a forward obligation. Product decision
(`docs/rewrite/oracle-freeze-build-decoupling.md`, workstream A2): the TS
implementation under `sandbox/` is frozen as a read-only behavioral reference;
new features are **Rust-only by product decision** and intentionally NOT
implemented in TS. Parity obligations apply only to verbs historically shipped
in TS (the rows above); existing parity rows are unaffected by this appendix.

Recorded example — the Option B balloon controller
(`docs/designs/host-memory-overcommit-ballooning.md` §Option B) is Rust-only:
the `balloon` config block, the `vb-balloon` policy crate, the
`deflate-on-oom` + `guest-stats-polling-interval` + `id=vb-balloon` device
properties, and the worker-side controller exist only in `engine-rs/`. The TS
balloon device line (`sandbox/src/core/qemu.ts:447`) and the TS golden
fixtures remain unchanged.

---

## Rust-only appendix (2026-12-27): Option B balloon controller — intentionally no TS counterpart

The Option B host-memory balloon controller (`docs/designs/host-memory-overcommit-ballooning.md` §Option B) is implemented and **Rust-only by product decision**: a worker-embedded, host-pressure-driven inflate/deflate policy loop driving its VM's QMP balloon. Per the oracle freeze (`docs/rewrite/oracle-freeze-build-decoupling.md`) the TS oracle intentionally has no counterpart and none will be added — this row is not a parity gap and is not a backlog item.

Rust-side locations: `balloon` config block with fail-closed validation (`crates/vb-config/src/balloon.rs`), pure policy crate (`crates/vb-balloon`), QMP `guest_stats` + balloon command surface (`crates/vb-qmp-io`), worker controller task, default-on (`crates/vb-workerd/src/balloon.rs`, spawned in `crates/vb-workerd/src/main.rs`), integration suite (`crates/vb-workerd/tests/balloon_integration.rs`).

What stays shared: the virtio-balloon device line's `free-page-reporting=on` (the 2026-12-25 shared-feature appendix above) is unchanged on both sides. **Honesty note on divergence:** the emitted device line is no longer byte-identical across implementations. The Rust line now carries three controller-era properties TS does not — `id=vb-balloon`, `deflate-on-oom=on`, `guest-stats-polling-interval=10` (`engine-rs/crates/vb-qemu/src/args.rs:340-342`) — while the oracle keeps the bare `virtio-balloon{suffix},free-page-reporting=on` (`sandbox/src/core/qemu.ts:451`, frozen). The claim of byte-parity in the 2026-12-25 appendix held only for that shared property and no longer holds for the full line.
