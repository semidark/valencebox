# Goldfish Annotated Review Report

**Target:** `/home/semidark/Projects/valencebox/docs/designs/engine-decoupling-multi-vm.md` (`1-612`)
**Findings source:** `egm-artifacts/consolidated_review_report.md` (73 consolidated items C01–C73, deduplicated from ≈271 raw Goldfish findings across Stages 5–9)
**Status:** resolved (2026-12-16)

## How to read this

Each consolidated item is given exactly one category: **PROPOSE FIX** (valid; a concrete edit is defined), **CONTEST** (critique inaccurate, with checkable evidence), **ESCALATE** (needs the author's decision/knowledge not derivable from the readable files), or **DECLINE** (Nit — recorded, not auto-fixed). The reviewers verified their claims against the working tree, so the large majority are PROPOSE FIX. Line numbers refer to the target document.

**Tally:** PROPOSE FIX 61 · CONTEST 0 · ESCALATE 3 · DECLINE 9.

No finding is CONTEST: the Stage 5–9 reviewers read the actual source (`sandbox/src/**`, `sandbox/test/**`, `guest-mux`, spike RESULTS) and the claims are code-verified; contesting them would require evidence that contradicts the tree, which does not exist. Three items are ESCALATE because they require an author product decision (a number or an include/defer call) that no readable file settles.

---

## 🔴 Blockers

### [C01] `egm-implementation-readiness` / `egm-codebase-details` — Severity: Blocker
* **Affected Scope:** (docs/designs/engine-decoupling-multi-vm.md#L442-L445) item 8; (…#L603) Verification Plan
* **Discrepancy:** The P1 "pure `git mv` (no content edits)" commit cannot compile: `qemu.ts`/`mux-channel.ts`/`pty-channel.ts`/`http-share.ts` import `asset-paths.ts`, which item 10 keeps in `src/main/` and which imports `electron`; `main.ts` and ~11 test files import the moved modules by path.
* **Rationale:** A rename-only first commit fails `tsc -p .`, violating the plan's own "must pass at every stage" gate.
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** Verified: `main.ts:7-16` imports seven moved modules; `asset-paths.ts:1` imports `electron`.
* ***Proposed Edit:***
    * Location: item 8 (line 445) and Verification Plan (line 603)
    * Change: Replace "pure `git mv` commit (no content edits)" with: "commit 1 = `git mv` of the listed files **plus** mechanical import-path rewrites in `main.ts` and the importing test files (`golden-args.unit.ts`, `guest-profile.unit.ts`, `mux-channel.unit.ts`, `egress-mux.unit.ts`, `egress-proxy.unit.ts`, `boot*.test.ts`, `share.test.ts`, `qmp.test.ts`, `shutdown.test.ts`); rename-only otherwise. `asset-paths.ts` is split: pure resolvers + transport allocators (`VmTransport`, `alloc*Transport`, `getRandomFreePort`) move to `core/paths.ts`/`core/transports.ts`; Electron-only discovery stays in `main/`." Update line 603 to "rename-only diff in the first commit except mechanical import rewrites."

### [C02] `egm-codebase-details` / `egm-style` — Severity: Blocker
* **Affected Scope:** (…#L487-L490) item 17
* **Discrepancy:** The boundary test scans only direct `import "electron"`; it misses `require`, dynamic `import()`, and a `core/` file importing a `src/main/` module that imports `electron` — the exact inversion item 8 creates.
* **Rationale:** The test passes green while the invariant it exists to enforce is violated.
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** Direct-import scan is provably insufficient given C01's transitive dependency.
* ***Proposed Edit:***
    * Location: item 17 (line 490)
    * Change: "Walk every `.ts` under `src/core/` and `src/cli/`; fail if any imports `electron` **directly or transitively** (resolve the import graph, or assert the emitted `dist/core/*.js` never `require`s `electron`), and fail if any `core/**` file imports from `src/main/**`."

### [C03] `egm-codebase-details` / `egm-style` — Severity: Blocker
* **Affected Scope:** (…#L554-L557) item 30; (…#L164) crash cleanup; (…#L267) guest changes; (…#L93) CUJ 5
* **Discrepancy:** "the detection exists" is false. `guest-mux` replies to `MT_PING`, ignores `MT_PONG`, and has no missed-PING timer; guest death detection is `POLLERR/POLLHUP`/write-failure → exit → `Restart=always`. The power-off action is net-new guest code in a zero-crate binary.
* **Rationale:** Item 30 is not "the action becomes a parameter"; it is a new liveness detector + power primitive fighting the restart loop.
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** Verified against `guest-mux/src/main.rs` and `mux-protocol.md` (host pings; guest detects via write failures).
* ***Proposed Edit:***
    * Location: item 30 (line 557), line 164, line 267, CUJ 5 (line 93)
    * Change: Rewrite item 30 to: "Add a missed-PONG deadline inside the existing `poll(timeout=100)` loop; on sustained loss (name the window, e.g. 3× PING interval) execute the configured action (`poweroff` via `/usr/sbin/poweroff` or `reboot(2)`); reconcile with `Restart=always` (the detector must survive or move out of the restart loop). Add a checkpoint that first measures whether the guest observes host-client disappearance at all (`server=on,wait=off` POLLHUP is unverified for host-client loss)." Correct line 164/267/CUJ 5 to "the guest detects host-side loss via write failure / missed PONG; the power-off action is added in P2." Also correct `concepts_brief.md:36`.

### [C04] `egm-style` / `egm-codebase-details` — Severity: Blocker
* **Affected Scope:** (…#L423) item 4(b); (…#L156)
* **Discrepancy:** "holding the `root.qcow2` write lock as the cross-process guarantee" is unimplementable: QEMU takes that lock when it opens the image rw (spike L3); the app cannot hold it and also boot QEMU. `requestSingleInstanceLock` only guards Electron-vs-Electron and disappears in P3.
* **Rationale:** The named mechanism defeats itself.
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** Verified: spike `RESULTS-linux.md` L3 is exactly this lock collision.
* ***Proposed Edit:***
    * Location: item 4(b) (line 423)
    * Change: Replace "plus holding the `root.qcow2` write lock as the cross-process guarantee" with "plus a state-dir lockfile (pid + boot generation, `O_EXCL`) checked by the registry/worker path; the app does **not** hold QEMU's qcow2 write lock (QEMU owns it while running). State the residual race window between probe and spawn."

### [C05] `egm-style` / `egm-codebase-details` — Severity: Blocker
* **Affected Scope:** (…#L559-L562) item 31; (…#L219,L225) stop verb
* **Discrepancy:** The shutdown flush inherits `unison -prefer /host-workspace` (host wins), so a final push resolves guest-edit-vs-host conflicts toward the host — discarding the edits CUJ 3 exists to save. No `-force`/`-prefer` direction, no stop-ordering for the running `-repeat` loop, no overrun contract.
* **Rationale:** The plan's only data-loss-sensitive guest component is one line and can lose data.
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** Verified: `workspace-sync.sh` runs `-prefer /host-workspace -repeat 2`; `workspace-sync.service` `ExecStop=pkill unison`.
* ***Proposed Edit:***
    * Location: item 31 (line 562)
    * Change: "New `shutdown-flush.service` runs a dedicated unison profile with `-prefer /workspace` (guest wins) and `-force`, after `workspace-sync.service` is stopped (avoid two unison on one tree), ordered before network teardown, within the stop-grace budget; define behavior when the flush overruns the grace."

### [C06] `egm-implementation-readiness` / `egm-codebase-details` — Severity: Blocker
* **Affected Scope:** (…#L447-L450) item 9; (…#L504-L507) item 20; (…#L159)
* **Discrepancy:** The worker's runtime environment is undefined: `process.resourcesPath` is `undefined` under system Node; the entry file, the macOS/Windows `XDG_RUNTIME_DIR` fallback, and the Windows socket type are unstated.
* **Rationale:** A plain-Node worker cannot locate QEMU/firmware/images/`qemu-img` as specified.
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** Verified: `asset-paths.ts` uses `process.resourcesPath` (Electron-only).
* ***Proposed Edit:***
    * Location: item 9 (line 450) and item 20 (line 507)
    * Change: Add to item 20: "the client passes the resource root, state dir, runtime dir, `HostConfig` path, and `PROTOCOL_VERSION` to the worker explicitly via argv (e.g. `--resources-root`), since `process.resourcesPath` is undefined under system Node; the worker entry is `node dist/core/worker-main.js`; `Paths` construction throws when the resource root is absent." Add to item 9 the per-platform runtime-dir fallback and Windows socket type (`AF_UNIX` vs `\\.\pipe\`).

### [C07] `egm-implementation-readiness` — Severity: Blocker
* **Affected Scope:** (…#L581-L584) item 35; (…#L591-L594) item 37
* **Discrepancy:** "Exit codes and messages are the refusal contract" but no exit-code table exists, so item 37's required assertions ("base mismatch exit code", "nested-workspace rejection") cannot be written. `--egress` grammar, `--user-data` form, the override flag name, and the `vb` invocation/PATH story are undefined.
* **Rationale:** The refusal contract is required by tests but never defined.
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** No exit-code table appears anywhere in the document.
* ***Proposed Edit:***
    * Location: item 35 (line 584)
    * Change: Add an exit-code table (e.g. `0` ok, `1` generic, `2` base-hash mismatch, `3` disk-low, `4` workspace conflict/nested, `5` already-running, `6` protocol-version mismatch), the `--egress` grammar (`allowlist:h1,h2` | `none`), `--user-data <path>`, the override flag name (`--allow-base-mismatch`), and the `vb` install/PATH story (npm `bin` + a note that `vb` is dev-only until packaging exists).

### [C08] `egm-implementation-readiness` / `egm-codebase-details` — Severity: Blocker
* **Affected Scope:** (…#L58) Open Questions; (…#L517,L542,L549) items 22/27/29
* **Discrepancy:** cloud-init seed delivery is an explicitly undecided Open Question, yet items 22/27/29 depend on it; no item owns the measurement or the decision. Same for the balloon-floor default.
* **Rationale:** Three P2 items cannot be written without the choice.
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** The dependency is real; the fix is to add the owning decision item (the decision value itself is gated on a measurement).
* ***Proposed Edit:***
    * Location: P2 (insert before item 27)
    * Change: Add "#### 27a. Cloud-init seed decision (Measurement + decision): measure boot-time impact of vfat `CIDATA` vs `ds=nocloud` on the HVF/KVM paths; record the chosen mechanism and a stated threshold; gate items 22/27/29 on it. Add the balloon-floor default key to `HostConfig` with a chosen number."

### [C09] `egm-design` / `egm-style` — Severity: Blocker
* **Affected Scope:** (…#L156) lock; (…#L163) reconcile; (…#L227) locking claim
* **Discrepancy:** The socket-bind lock has no stale-socket recovery (a crashed worker leaves the file → `EADDRINUSE` with nobody listening; unlink-then-rebind is racy), and reconcile run by a read-only `vb ls` can reap a live QEMU between spawn and pidfile/nonce write.
* **Rationale:** Two workers can each believe they hold the lock → two QEMU on one overlay; a status command can kill a starting VM.
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** Verified gap; the design dropped the stale-socket cleanup the brief required.
* ***Proposed Edit:***
    * Location: line 156 and line 163
    * Change: Add to line 156: "the authoritative lock is an `O_EXCL` lockfile (pid + boot generation); after a failed liveness ping, verify the peer pid/nonce from the lockfile before unlinking, and re-verify after bind (bind → connect → compare nonce → back off on mismatch)." Add to line 163: "reconcile skips VMs whose `worker.sock` bind is live and requires a boot-generation marker before reaping; before any kill verify same-uid + staged-QEMU path + nonce matches a currently-unowned VM dir; `ls` reports, `doctor`/`start` reap."

### [C10] `egm-design` / `egm-style` — Severity: Blocker
* **Affected Scope:** (…#L243-L244) networking
* **Discrepancy:** "In strict mode the worker binds no TCP listener at all" is false: the per-VM proxy/share bind `127.0.0.1` loopback TCP (shipped), and on Windows the QEMU chardevs are loopback TCP by design.
* **Rationale:** A security claim stated as already-true is false; it also breaks the "removes `getRandomFreePort()` TOCTOU" argument.
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** Verified: `CONFIG.md` documents the loopback debug listener; `asset-paths.ts`/`RESULTS-windows` confirm loopback-TCP chardevs on Windows.
* ***Proposed Edit:***
    * Location: line 244
    * Change: Replace "In strict mode the worker binds no TCP listener at all" with "In strict mode the worker binds no *forwarding* TCP listener; the per-VM proxy/share loopback `127.0.0.1` listeners remain (debug surface), and on Windows the QEMU chardev transports are loopback TCP (named-pipe chardev bug). `getRandomFreePort()` is still required for QMP/serial/pty/mux on Windows."

### [C11] `egm-style` / `egm-codebase-details` — Severity: Blocker
* **Affected Scope:** (…#L156,L188,L361,L547,L584) client contract
* **Discrepancy:** Every client primitive is a POSIX Unix socket under `$XDG_RUNTIME_DIR` with `0700` modes and `SO_PEERCRED`; none exists as described on Windows, `$XDG_RUNTIME_DIR` is not a macOS convention, and Node has no portable `SO_PEERCRED`.
* **Rationale:** A Linux-shaped contract on a design whose central justification is three-OS parity.
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** Verified: `$XDG_RUNTIME_DIR` unset on macOS/Windows; `SO_PEERCRED` Linux-only.
* ***Proposed Edit:***
    * Location: after line 188 (state-dir section) and line 361 (security)
    * Change: Add a per-platform table (state dir, runtime dir, socket type, peer-credential mechanism, longest socket path) or add a Non-Goal line "Windows runtime of the control plane is out of scope for v1" and remove the Windows-parity claims from the process-model rationale. Replace "SO_PEERCRED uid check" with "peer-credential uid check (platform-specific socket option; none on Windows — same-uid dir permissions are the boundary in v1)."

### [C12] `egm-zoom-out` / `egm-inventive-catalyst` / `egm-design` — Severity: Blocker
* **Affected Scope:** (…#L221,L225) rebuild; (…#L87) CUJ 4
* **Discrepancy:** `rebuild` deletes/recreates the workspace disk while host-canonical is "a sync preference, not a durability guarantee"; unsynced guest edits are not proven on the host. A grace-timeout kill can land mid-unison-write. `rm` confirms; `rebuild` (destroys more) does not.
* **Rationale:** Ungated data-loss path.
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** Verified: `HARDENING.md` records `-prefer` does not prove preservation of unsynced guest edits.
* ***Proposed Edit:***
    * Location: line 225 (stop/rebuild paragraph)
    * Change: Add: "`rebuild` runs the same shutdown flush as `stop` before deleting the workspace disk (or refuses on a running VM without `--force`), requires confirmation, and states what is lost; on a grace-timeout kill the host-dir consistency guarantee is defined and surfaced in `vb stop` output."

### [C13] `egm-structural` / `egm-style` — Severity: Blocker
* **Affected Scope:** (…#L170,L194,L198-L207,L223) state model
* **Discrepancy:** "State is never stored" is contradicted by stored `last-exit` reason and the HELLO observation; `doctor` writes `meta.json` (declared immutable); `stopped(boot-failure)` and `failed(boot-timeout/qemu-exit)` overlap with no precedence; `starting`/`stopping` are unobservable from the declared client-side inputs.
* **Rationale:** The state machine is declared the durable contract but is not implementable as written.
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** Verified internal contradiction between line 170/198 and the table at 200–207.
* ***Proposed Edit:***
    * Location: line 170, line 198, table rows 205/207
    * Change: Narrow line 170 to "no *authoritative* runtime state is stored; `last-exit` and HELLO-observed are audit hints reconcile may overwrite." Remove `boot-failure` from `stopped` (line 205). Add to line 198: "`starting`/`stopping` are observed via the worker's `vm.get` RPC (HELLO-observed and stop-in-progress are worker-side), not client probes." Change `doctor`'s `meta.json` cell (line 223) from "read + repair" to "read" (or name what is repairable).

### [C14] `egm-comprehension` — Severity: Blocker
* **Affected Scope:** (…#L244) networking
* **Discrepancy:** The egress byte-path is described two ways (direct vs injected); "injectConnection is already the only path guest bytes take" omits the second injection entry point `injectTransparentConnection` (tproxy/Fake-DNS).
* **Rationale:** A fresh reader cannot tell the single canonical byte path.
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** Verified: two injection entry points exist in `egress-proxy.ts`.
* ***Proposed Edit:***
    * Location: line 244
    * Change: "…`injectConnection` and `injectTransparentConnection` (tproxy/Fake-DNS) are the only paths guest bytes take…" and state one canonical byte path per mode.

### [C15] `egm-inventive-catalyst` / `egm-design` — Severity: Blocker
* **Affected Scope:** (…#L252) arbitration; (…#L362) workspaceDir guardrail
* **Discrepancy:** Workspace-uniqueness runs outside any lock (TOCTOU), and the `WORKSPACE_DIR` env override silently defeats the rule for an inherited spawn environment.
* **Rationale:** The shared-workspace hazard survives, now reachable from the CLI.
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** Verified: `workspace.ts` honors a `WORKSPACE_DIR` env fallback.
* ***Proposed Edit:***
    * Location: line 252
    * Change: "Workspace uniqueness is checked under the per-VM lock on canonical paths; the `WORKSPACE_DIR` env fallback is removed — `meta.json`'s `VmSpec.workspaceDir` is authoritative."

---

## 🟡 Majors

### [C16] `egm-design`/`egm-structural`/`egm-style`/`egm-implementation-readiness` — Severity: Major
* **Affected Scope:** (…#L253-L254) arbitration; (…#L39) goals
* **Discrepancy:** Free-disk check "root+workspace virtual sizes vs free disk" would refuse almost every laptop (25 GiB + 10 GiB sparse per VM); "committed memory exceeds host RAM" never defines "committed"; no named numbers or cross-platform primitive.
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** The brief required named numbers; none appear.
* ***Proposed Edit:*** Location: line 253. Change: "refuse when free < a named floor (e.g. 10 GiB) plus a per-VM growth reserve derived from current overlay actual size via `qemu-img info`; define 'committed' as Σ(memMb) − balloon floor; name the statvfs/sysinfo abstraction and the refusal exit code."

### [C17] `egm-zoom-out`/`egm-structural`/`egm-style` — Severity: Major
* **Affected Scope:** (…#L49,L59,L370,L608) boot baselines
* **Discrepancy:** The quoted baselines (0.9 s HVF / 3.4 s KVM / 28.5 s TCG / 34.5–59.4 s WHPX) were measured on the 512 MB/1 vCPU test fixture, not the 4096 MB/2 vCPU app default; "a small multiple" is not testable; the WHPX range's cause was never isolated.
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** Verified: `RESULTS-macos.md` records production boots ~10 s; fixture sizing ≠ app default.
* ***Proposed Edit:*** Location: lines 49/370. Change: annotate each baseline with arch/machine/RAM and "fixture sizing"; add "production-sized baselines to be re-measured; acceptance multiple stated as N×" or drop the acceptance clause.

### [C18] `egm-structural`/`egm-comprehension` — Severity: Major
* **Affected Scope:** (…#L61) balloon floor
* **Discrepancy:** The balloon-floor default "needs a number" but has no home in the config schema and no value.
* ***AI Suggestion:*** ESCALATE
* ***Justification:*** The value is a product/tuning decision the author must set (the cooperative-balloon tuning is deferred to the pressure phase); no readable file settles the v1 default. Give to the author.
* ***Proposed Edit:*** none (author to supply the number; then add the `HostConfig` key).

### [C19] `egm-zoom-out`/`egm-design`/`egm-style` — Severity: Major
* **Affected Scope:** (…#L75) CUJ 2; (…#L244) networking; (…#L584) item 35
* **Discrepancy:** `vb ssh` depends on `nc -U`, which does not exist on Windows and is not default on macOS; deleting the TCP forward removes the only SSH path that worked on Windows.
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** Verified: spike Windows SSH used `ssh -p 2222` over TCP; `nc` absent on Windows.
* ***Proposed Edit:*** Location: line 244/584. Change: "have `vb` implement the bridge (`ProxyCommand="vb __sshbridge <id> ssh.sock"`), or declare Windows SSH out of scope for v1."

### [C20] `egm-implementation-readiness` — Severity: Major
* **Affected Scope:** (…#L163) reconcile
* **Discrepancy:** "Enumerate live QEMU processes, nonce-match" names no per-OS enumeration/argv-read path; putting the nonce in argv conflicts with the rule that secrets never appear in `ps`.
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** No cross-platform enumeration primitive is named.
* ***Proposed Edit:*** Location: line 163. Change: name per-OS enumeration (`/proc/<pid>/cmdline`, `ps -eww -o args=`, Toolhelp32/WMI) and the nonce carrier (a per-VM lockfile QEMU's open handle identifies, not argv).

### [C21] `egm-implementation-readiness`/`egm-codebase-details` — Severity: Major
* **Affected Scope:** (…#L408) item 1; (…#L413) item 2; (…#L604) Verification Plan
* **Discrepancy:** `test:config` does not exist (config tests run inside `test:unit`); `test:shutdown` builds and launches Electron (not "fast", needs a display); the CI job has no `working-directory: sandbox`; six new test files get no npm scripts; `test:unit` is a hardcoded `&&` chain no item updates.
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** Verified against `sandbox/package.json`.
* ***Proposed Edit:*** Location: items 1/2 + Verification Plan. Change: drop `test:config`; define "fast" as an explicit no-Electron/no-VM suite list; add `working-directory: sandbox`; add a `package.json` item enumerating every new/changed script (`boundary.unit.ts`, `registry.unit.ts`, `state.unit.ts`, `reconcile.unit.ts`, `worker.integration.ts`, `multi-vm-isolation.test.ts`, `cli.test.ts`) and wire them into `test:unit`/new scripts.

### [C22] `egm-implementation-readiness`/`egm-codebase-details` — Severity: Major
* **Affected Scope:** (…#L159) runtime; (…#L408) item 1
* **Discrepancy:** The Node pin is unnamed; Node 26 is the *broken* version (working legs ran v24.13.1); `engines` is advisory without `engine-strict`; "undocumented in-repo" is false (RESULTS-windows F4 / RESULTS-macos F-M3 document it).
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** Verified: spike legs ran Node v24.13.1; the break is documented in-repo.
* ***Proposed Edit:*** Location: line 159/408. Change: name the pin (Node 24 LTS), state `engine-strict=true`, scope the claim to "undocumented in `package.json`/README/CI", and separate the worker-runtime pin from the electron-install pin.

### [C23] `egm-style` — Severity: Major
* **Affected Scope:** (…#L572,L577) items 33/34; (…#L413) item 2
* **Discrepancy:** The worker-lifecycle and 4-VM isolation tests (the lock race, handshake reject, stop-grace, orphan reap) are VM-dependent and run in no automated gate; the Verification Plan doesn't map CI vs nightly vs manual.
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** P2's acceptance criterion has no enforcement point.
* ***Proposed Edit:*** Location: Verification Plan (line 607). Change: add a mapping "worker.integration + multi-vm-isolation: nightly + pre-release manual; boundary/state/registry/reconcile: CI."

### [C24] `egm-implementation-readiness`/`egm-codebase-details` — Severity: Major
* **Affected Scope:** (…#L115) tree; (…#L435-L438) item 7; (…#L445) item 8
* **Discrepancy:** `logger.ts` has three homes (item 7 `src/main/`, tree `core/`, item 8 omits it) — after P1 the worker's logger lives in the Electron layer and would trip the boundary test.
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** Internal contradiction; `core/` importing `main/logger` breaks the invariant.
* ***Proposed Edit:*** Location: item 7 (line 435). Change: create `sandbox/src/core/logger.ts`; align line 115 and add it to item 8's move list; state the P0 `[vm:<id>]` id source (or make the tag optional until P2).

### [C25] `egm-implementation-readiness`/`egm-style`/`egm-structural` — Severity: Major
* **Affected Scope:** (…#L172-L192) state layout; (…#L475) item 14
* **Discrepancy:** Per-VM log paths, the MITM CA path, and the per-VM token file are absent from the state-dir layout declared durable and `schemaVersion`'d; the shared `ensureMitmCa` lets two workers mint two CAs.
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** The write allowlist cannot include paths the layout omits.
* ***Proposed Edit:*** Location: layout (line 186). Change: add `logs/` (per-VM worker + proxy logs), `mitm-ca/` (per-VM CA path), and the per-VM token file to the layout; name them in item 14.

### [C26] `egm-style`/`egm-inventive-catalyst` — Severity: Major
* **Affected Scope:** (…#L460) item 11; (…#L180) meta.json
* **Discrepancy:** `VmSpec` holds "egress policy + secrets" and is written to `meta.json` at create — plaintext credentials on disk, contradicting credential hygiene and `meta.json`'s "immutable identity".
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** Two items in the same stage work against each other.
* ***Proposed Edit:*** Location: line 460. Change: "store `fromEnv`/`fromFile` references in `meta.json`, resolved at boot (as today); do not persist resolved secret values."

### [C27] `egm-implementation-readiness`/`egm-style` — Severity: Major
* **Affected Scope:** (…#L534-L537) item 26; (…#L272) client contract
* **Discrepancy:** The mux-framed RPC is not a specified protocol: which side plays mux "host" (owns PING/PONG, drops the channel at 30 s — an idle CLI client would be timed out), the `OPEN` target namespace, frame/correlation, and the `hello` RPC vs mux `HELLO` name collision are undefined.
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** `attachSocket` allows one socket per channel; role semantics are load-bearing.
* ***Proposed Edit:*** Location: item 26 (line 537). Change: specify role assignment (client = mux guest role or a dedicated control role exempt from the 30 s drop), the RPC `OPEN` target namespace, request/response correlation, and rename the app-level `hello` to avoid colliding with `MT_HELLO`.

### [C28] `egm-style`/`egm-inventive-catalyst` — Severity: Major
* **Affected Scope:** (…#L166) handshake; (…#L507) item 20
* **Discrepancy:** A version-mismatched worker cannot be stopped through the interface that refuses it (the only stop path is `vm.stop` on the refused socket); "restart that VM" names no verb.
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** The mismatch remedy is unreachable.
* ***Proposed Edit:*** Location: line 166. Change: "permit a minimal pre-handshake `hello`+`stop`, or the message tells the user to kill the pid; add a `restart` verb or say `stop` then `start`."

### [C29] `egm-style`/`egm-codebase-details` — Severity: Major
* **Affected Scope:** (…#L517) item 22; (…#L217) create row
* **Discrepancy:** "format workspace disk" duplicates the guest's `blkid || mkfs.ext4` behavior; "repopulate from host dir (sparse-preserving)" implies a host-side ext4 writer absent on macOS/Windows and duplicates the unison path the Non-Goals keep.
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** No cross-platform host formatter exists; contradicts the WebDAV/unison Non-Goal.
* ***Proposed Edit:*** Location: item 22 (line 517). Change: "create a sized, unformatted workspace qcow2; the guest formats on first boot; unison populates `/workspace`. Define 'sparse-preserving' or drop it."

### [C30] `egm-implementation-readiness`/`egm-style`/`egm-design` — Severity: Major
* **Affected Scope:** (…#L177,L231) base manifest; (…#L552) item 29
* **Discrepancy:** Base-image identity is under-specified: digest scope, cheap boot-time verification cache (the brief forbids a 25 GiB rehash per boot), manifest filename/shape (collides with the QEMU build's `MANIFEST.json`), the import verb, the dev base source; import is not atomic and the digest is integrity, not authenticity.
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** The refuse-boot contract has no defined input.
* ***Proposed Edit:*** Location: line 231. Change: "import = copy-to-temp + atomic rename + existence check; digest covers root+kernel+initramfs; verification caches the digest per base dir; rename to `base-manifest.json` to avoid the `MANIFEST.json` collision; state the digest is integrity-only (no signing in v1); dev base source = `sandbox/images/`."

### [C31] `egm-codebase-details`/`egm-style` — Severity: Major
* **Affected Scope:** (…#L232) disk model; (…#L495) item 18
* **Discrepancy:** `-readonly` is a global QEMU flag (would make the overlay and workspace read-only too); `blockdev readonly=on` requires migrating off `-drive`. The plan offers both without choosing.
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** An unmade argument-shape decision the standard forbids.
* ***Proposed Edit:*** Location: line 232. Change: pick `-blockdev node,read-only=on` (per-node) and state the `-drive`→`-blockdev` migration; note qcow2 backing files are already read-only and name the actual hazard.

### [C32] `egm-codebase-details`/`egm-inventive-catalyst` — Severity: Major
* **Affected Scope:** (…#L512) item 21; (…#L219) stop row
* **Discrepancy:** The 120 s stop grace conflicts with existing timeouts (`QemuProcess.stop(10 s)`, `ShutdownCoordinator` 31 s/30 s stages); "boot milestones … login" names no detector.
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** Verified: existing timeouts fire long before 120 s.
* ***Proposed Edit:*** Location: item 21 (line 512). Change: state the new per-layer timeout budget and the login detector (`waitSerial` regex or a QMP event).

### [C33] `egm-codebase-details`/`egm-style` — Severity: Major
* **Affected Scope:** (…#L542) item 27
* **Discrepancy:** The cloud-init seed disk can shift the guest's fixed device names (`/dev/vda` root, `/dev/vdb` workspace).
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** Verified: guest scripts hardcode `/dev/vda`/`/dev/vdb`.
* ***Proposed Edit:*** Location: item 27 (line 542). Change: "attach the seed as virtio-blk index 2 (or a non-blk device) and switch guest root/workspace lookups to `by-id`/label or a fw_cfg-provided name."

### [C34] `egm-codebase-details`/`egm-style` — Severity: Major
* **Affected Scope:** (…#L457-L460) item 11; (…#L260) HostConfig
* **Discrepancy:** `HostConfig`'s file location is undefined once Electron is out of the loop (today `app.getPath("userData")`); CLI and Electron can read different files. The "~180 lines of security policy" figure is unsupported.
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** `Paths` lists no config dir.
* ***Proposed Edit:*** Location: item 11 (line 460). Change: name the config path resolution/precedence in `Paths` (env var / `--config` / state dir) and whether the Electron user-data location remains a compatibility default; give or drop the "~180 lines" count.

### [C35] `egm-design`/`egm-style`/`egm-style` — Severity: Major
* **Affected Scope:** (…#L527) item 24; (…#L261) VmSpec
* **Discrepancy:** The spawn-environment sanitization required by the approved brief was dropped; a worker inheriting `NODE_TLS_REJECT_UNAUTHORIZED=0` silently disables upstream TLS verification; `WORKSPACE_DIR` inheritance can mount a different host dir than `meta.json` records.
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** Verified: `HARDENING.md`/`mitm-plan.md` record TLS follows `NODE_TLS_REJECT_UNAUTHORIZED`.
* ***Proposed Edit:*** Location: item 24 (line 527). Change: "the worker is spawned with a sanitized environment (strip `WORKSPACE_DIR`, `NODE_TLS_REJECT_UNAUTHORIZED`, inherited secret vars); `meta.json` VmSpec is authoritative over any env fallback."

### [C36] `egm-design`/`egm-codebase-details` — Severity: Major
* **Affected Scope:** (…#L281) Alternative A; (…#L445) item 8
* **Discrepancy:** A system-Node runtime dependency contradicts the premise used to reject libvirt/Multipass ("nothing requires a system install"); `express` is imported by `http-share.ts` but is not in `dependencies` (works only via hoisting).
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** Verified: `express` is only a transitive/`@types` dep.
* ***Proposed Edit:*** Location: line 281 + item 8. Change: reconcile Alternative A's rationale to "no *root*/system-managed VM stack"; add `express` to `dependencies` in P0/P1 and note it in item 8.

### [C37] `egm-design`/`egm-style` — Severity: Major
* **Affected Scope:** (…#L38,L245) egress display
* **Discrepancy:** The egress display `allowlist(N hosts)` / `OPEN (policy none)` omits `denylist` and renders `allowAll:true` as "allowlist(N hosts)" while enforcing no host filtering.
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** Reproduces the "claims more isolation than enforced" bug the feature exists to fix.
* ***Proposed Edit:*** Location: line 245. Change: derive the display from the effective resolved policy: `allowlist(N)`, `denylist(M)`, `OPEN (policy none)`, and an explicit `OPEN (allowAll)` marker.

### [C38] `egm-design`/`egm-structural` — Severity: Major
* **Affected Scope:** (…#L360-L364) security
* **Discrepancy:** Known credential gaps are dropped: proxy/share tokens on the guest kernel cmdline are world-readable in the guest (a documented follow-up the rewrite is the moment to close); the shared MITM CA has no file-mode/rotation story; cloud-init user-data is not confidential from the guest.
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** Verified: `NET-CONTAINMENT.md` records the cmdline-token follow-up.
* ***Proposed Edit:*** Location: security section (line 364). Change: carry the cmdline-token gap into scope (the mux handshake now exists) or list it as an accepted residual; state `0600` for the CA key and its location; state the seed is not confidential from the guest.

### [C39] `egm-design` — Severity: Major
* **Affected Scope:** (…#L175,L231) shared base
* **Discrepancy:** A shared read-only base makes any baked credential universal (the bundled SSH debug keypair is shared across every VM/install).
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** One content-addressed base serves all VMs.
* ***Proposed Edit:*** Location: line 231. Change: "hard rule — base images contain no credentials; SSH keys/users are provisioned per VM via cloud-init `user-data`; state where the private key lives and its mode."

### [C40] `egm-design`/`egm-implementation-readiness`/`egm-codebase-details` — Severity: Major
* **Affected Scope:** (…#L41,L577) acceptance anchor
* **Discrepancy:** The 4-VM/KVM anchor asserts only disk/egress/socket isolation; it does not test the tail-latency claim (the reason for per-VM processes) nor the supervision mechanisms (lock, stale-socket recovery, reconcile reap, guest contract), which exist because of macOS/Windows yet are tested on neither. "VM A cannot reach VM B's proxy/share" is unfalsifiable from a `-nic none` guest.
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** The anchor passes for the wrong reason.
* ***Proposed Edit:*** Location: item 34 (line 577). Change: rewrite egress-isolation as a host-side assertion (VM A's stream rejected by VM B's token, 407, when cross-connected in a harness; distinct socket paths + tokens); add a contention assertion and a VM-free worker-lifecycle test in the portable suite.

### [C41] `egm-design` — Severity: Major
* **Affected Scope:** (…#L161-L164) crash cleanup
* **Discrepancy:** Unclean host shutdown (reboot/power loss) is missing from the failure model: the guest never runs its flush, no `last-exit` reason, and the qcow2 overlay is left dirty (may need `qemu-img check`); no repair path exists.
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** The most likely real failure for unattended sandboxes is uncovered.
* ***Proposed Edit:*** Location: crash cleanup (line 164). Change: add host reboot/power-loss to failure modes; record reason `host-shutdown`/`unknown`; add `qemu-img check` + a documented repair action to `doctor`; state whether `start` auto-repairs or refuses.

### [C42] `egm-design`/`egm-structural` — Severity: Major
* **Affected Scope:** (…#L11,L163) directory-as-truth
* **Discrepancy:** `rm -rf` on a running VM leaves an orphan reconcile cannot see (the live QEMU matches no VM dir).
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** Directory-as-truth invites hand-deletion; reconcile has no branch for it.
* ***Proposed Edit:*** Location: line 163. Change: add the "unmatched QEMU, no VM dir" branch (`foreign-qemu` report/kill); make `vb rm` refuse on a running VM unless `--force`; document manual deletion of a running VM's dir as unsupported.

### [C43] `egm-design` — Severity: Major
* **Affected Scope:** (…#L293-L294) Alternative C
* **Discrepancy:** Alternative C is rejected because "a supervisor crash is not user intent to stop", but the locked contract is that a worker crash *does* stop its VM.
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** The rejection rationale contradicts the adopted contract.
* ***Proposed Edit:*** Location: line 294. Change: restate C's rejection as "no cross-OS primitive exists in Node (`PR_SET_PDEATHSIG` absent, Windows job objects per-OS); reconcile + guest-grace achieves the same reap with one mechanism, at the cost of laziness."

### [C44] `egm-structural` — Severity: Major
* **Affected Scope:** (…#L356) NFRs
* **Discrepancy:** No consolidated `Risks & Mitigations` section; risks are scattered as asides with no register a reviewer can sign off.
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** The feature-spec standard requires a risk register.
* ***Proposed Edit:*** Location: after line 397. Change: add `## Risks & Mitigations` (H2) with failure mode → impact → mitigation → residual (wedged-guest RAM leak, hand-deleted VM dir, overlay growth, no memory caps).

### [C45] `egm-structural` — Severity: Major
* **Affected Scope:** (…#L282,L288,L300,L306,L312,L336,L342,L348) Alternatives
* **Discrepancy:** Six of thirteen alternatives cite "Rejected by author (2026-12-15)" with no resolvable link; process narration stands in for rationale.
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** The standard forbids attributing a rejection to a maintainer without a link.
* ***Proposed Edit:*** Location: Alternatives section. Change: lead each rejection with the concrete trade-off; cite the `concepts_brief.md` section or PR; demote attribution to a footnote with a resolvable link.

### [C46] `egm-structural` — Severity: Major
* **Affected Scope:** (…#L296,L326) Alternatives D/I
* **Discrepancy:** Two load-bearing choices have no recorded alternative: directory-as-truth (vs a single mutable `registry.json`) and the control-plane transport (the obvious local HTTP/JSON endpoint per VM — which works on Windows and needs no `SO_PEERCRED` — is not considered).
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** The standard requires recorded alternatives for load-bearing choices.
* ***Proposed Edit:*** Location: Alternatives. Change: add and reject "mutable `registry.json`" and "local HTTP/JSON control endpoint per VM" with reasons.

### [C47] `egm-design`/`egm-structural` — Severity: Major
* **Affected Scope:** (…#L188) layout
* **Discrepancy:** The `sun_path` budget is stated as 108; the binding constraint is 104 (macOS, spike F-M1).
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** The runtime-dir layout is designed around this budget; the number must be right.
* ***Proposed Edit:*** Location: line 188. Change: "sun_path 104-byte limit (macOS); 108 on Linux" and add a longest-derived-path test.

### [C48] `egm-design` — Severity: Major
* **Affected Scope:** (…#L178) vms/<id>
* **Discrepancy:** VM `id` validation is unspecified although the id is a path component under `vms/` and inside the socket path.
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** Path-traversal / socket-length risk.
* ***Proposed Edit:*** Location: line 178. Change: "id charset `[a-z0-9._-]{1,32}`, reject `.`/`..`/separators; account for it in the 104-byte budget."

### [C49] `egm-structural`/`egm-style` — Severity: Major
* **Affected Scope:** (…#L161-L163) reconcile trigger
* **Discrepancy:** Daemon-era language ("startup reconcile", "daemon-outlives-the-bundle") survives the no-daemon decision, leaving the reconcile trigger undefined ("startup" has no referent).
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** A fresh reader cannot tell whether reconcile runs before `vb start` or only opportunistically.
* ***Proposed Edit:*** Location: line 161-166. Change: rename "daemon" → "worker"; state once, normatively, that reconcile runs when any client touches a VM dir and on `vb doctor`.

### [C50] `egm-structural`/`egm-style` — Severity: Major
* **Affected Scope:** (…#L209,L272) client contract
* **Discrepancy:** `vm.list` is polled but not in the RPC surface; `vm.create`/`vm.rebuild` are written like RPCs though registry verbs are declared library operations.
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** The contract list contradicts its own usages.
* ***Proposed Edit:*** Location: line 272. Change: assign each to one owner — `vm.list` as an RPC or library call; `create`/`rebuild` as library operations (drop the `vm.` prefix) or add them to the RPC surface.

### [C51] `egm-structural`/`egm-style` — Severity: Major
* **Affected Scope:** (…#L215-L223) verb matrix
* **Discrepancy:** The verb × file matrix is not total (no columns for `boot-generation` or `state/last-exit`) and has a misplaced cell (`rebuild`'s host-workspace cell holds seed-regeneration text).
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** The matrix is declared the executable contract (item 32); a misplaced cell becomes a wrong assertion.
* ***Proposed Edit:*** Location: line 221. Change: move the seed text to the `seed.img` column (host-workspace cell = "read only; never deleted"); add `boot-generation` and `state/last-exit` columns.

### [C52] `egm-style` — Severity: Major
* **Affected Scope:** (…#L239) networking
* **Discrepancy:** Present tense is used for target design ("Legacy SLIRP is deleted entirely … now the only path" — false today).
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** A reader cannot tell what exists vs what is planned.
* ***Proposed Edit:*** Location: line 239 (and Technical Plan generally). Change: use future/modal voice for target state, or add a standing convention note "the Technical Plan describes the target state."

### [C53] `egm-style` — Severity: Major
* **Affected Scope:** (…#L21,L23,L27) Problem
* **Discrepancy:** Overstatements: "two app instances corrupt it" (the spike reproduced a lock *refusal*, not corruption); "silent fallback" (the fallback emits a console warning); the Problem either-or asserts two mutually exclusive current behaviors.
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** Verified against `RESULTS-linux.md` L3 and `CONFIG.md`.
* ***Proposed Edit:*** Location: lines 21/23/27. Change: CALIBRATE each to the reproduced/documented behavior and cite it (e.g. "the second QEMU dies at startup with `Failed to get "write" lock`"; "falls back to legacy SLIRP with only a console warning").

### [C54] `egm-style` — Severity: Major
* **Affected Scope:** (…#L13) persistence contract; (…#L164)
* **Discrepancy:** The headline persistence contract is absolute ("nothing survives the worker dying") but the body says it is best-effort (wedged guest = RAM leak; reconcile opportunistic).
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** Absolute vs best-effort contradiction.
* ***Proposed Edit:*** Location: line 13. Change: CALIBRATE to name the mechanism and its limit in one sentence ("a worker crash stops its VM via the guest tunnel-loss contract; a wedged guest that ignores it is a bounded RAM leak until reconcile next touches the dir").

### [C55] `egm-style` — Severity: Major
* **Affected Scope:** (…#L48) Non-Goals
* **Discrepancy:** The Windows SAC release blocker is characterized as a dev-mode doc note; `RESULTS-windows.md` F9 says SAC blocks unsigned bundled QEMU **on launch** for end users, no per-app bypass.
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** It is a product-shipping constraint, not a dev note.
* ***Proposed Edit:*** Location: line 48. Change: "SAC blocks unsigned bundled QEMU for end users; either sign the staged tree or document a SAC-off requirement for users (F9)."

### [C56] `egm-structural`/`egm-style` — Severity: Major
* **Affected Scope:** (…#L51,L60) shadow attach
* **Discrepancy:** "Read-only shadow viewing may be included if cheap" is an undecided maybe-feature inside locked v1 scope, carried in three sections with no owner or criterion.
* ***AI Suggestion:*** ESCALATE
* ***Justification:*** Include-or-defer is an author product decision; no readable file settles "cheap enough."
* ***Proposed Edit:*** none (author to decide: single attach with shadow deferred to P4, or a named criterion + owner).

### [C57] `egm-inventive-catalyst` — Severity: Major
* **Affected Scope:** (…#L38,L41) success measure
* **Discrepancy:** The success measure was quietly downgraded from "capacity" to "isolation"; with all budgets deferred the feature has no measurable success criterion of its own.
* ***AI Suggestion:*** ESCALATE
* ***Justification:*** The human locked isolation over capacity in `concepts_brief.md`; stating a new measurable success criterion is an author decision.
* ***Proposed Edit:*** none (author to state ≥1 measurable success criterion, e.g. "an unattended sandbox survives N hours and M host-side client restarts").

### [C58] `egm-inventive-catalyst`/`egm-zoom-out` — Severity: Major
* **Affected Scope:** (…#L376) rollback
* **Discrepancy:** P2 bundles three independent risk classes, breaking the per-stage rollback story; "any stage reverts independently" is false (reverting P1 after P2 resurrects network paths P2 no longer emits).
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** Verified internal contradiction with the rollback claim.
* ***Proposed Edit:*** Location: line 376. Change: split P2's risk classes; state the revert rule as reverse order with named coupling points.

### [C59] `egm-zoom-out` — Severity: Major
* **Affected Scope:** (…#L286-L288) supervision contract
* **Discrepancy:** Idle reclamation silently vanished from the supervision contract (Stage 8 withdrew the "false compromise" label but the gap stands).
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** Alternative B listed `RuntimeMaxSec` idle-exit as a replaced mechanism; the replacement omits it.
* ***Proposed Edit:*** Location: line 288. Change: state whether idle reclamation is in scope or explicitly deferred (with the cost).

### [C60] `egm-structural`/`egm-inventive-catalyst`/`egm-style` — Severity: Major
* **Affected Scope:** (…#L40) observability; (…#L475) item 14
* **Discrepancy:** Observability minimums are under-scoped: the never-called `getStats()`, recorded boot milestones, an operation id threaded CLI→engine→log, and `chmodSocket`-failure-as-condition appear nowhere; `getStats()` counters are "not a complete resource-accounting guarantee".
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** Surfacing counters without the caveat implies accuracy the source disclaims.
* ***Proposed Edit:*** Location: line 40. Change: name the stats surface (log line / `vm.get` field / `vb ls`), add the operation-id requirement, and carry the "not a complete accounting guarantee" caveat.

### [C61] `egm-structural`/`egm-codebase-details` — Severity: Major
* **Affected Scope:** (…#L261) config deletions
* **Discrepancy:** Config-surface deletions are not fully enumerated: strict-only makes UDP forwards unconditionally invalid; dropping `egress.listenPort` also removes `listenHost` and the debug listener; `egress.enforce`/`denylist` disposition is unstated.
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** Orphaned config knobs.
* ***Proposed Edit:*** Location: line 261. Change: enumerate each knob's disposition (UDP → config error; `listenHost` removed; `enforce` deleted → strict-only; `denylist` kept/removed) and the `test:config` cases covering them.

### [C62] `egm-style` — Severity: Major
* **Affected Scope:** (…#L403,L376) P0 label
* **Discrepancy:** The P0 "additive, behavior-preserving" label is false of its own contents (fail-closed config, single-instance lock, bind-failure-as-condition are behavior changes).
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** The label is the wrong acceptance criterion for the stage's rollback story.
* ***Proposed Edit:*** Location: line 403. Change: "P0 — Safety net (additive plus three documented fail-closed behavior fixes)".

### [C63] `egm-codebase-details` — Severity: Major
* **Affected Scope:** (…#L504-L507) item 20; (…#L581-L584) item 35
* **Discrepancy:** Worker entry resolution is unspecified (`tsx` is a devDependency; production must be `node dist/core/worker-main.js`); `vb` is an npm-local bin in a `private:true` package with no install story for the AI agents it targets.
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** Verified against `package.json`/`tsconfig.json`.
* ***Proposed Edit:*** Location: item 20/35. Change: state the production worker entry (`node dist/core/worker-main.js`) and the `vb` install story (npm `bin` + dev-only-until-packaging note).

---

## 🟢 Nits

Per the resolve rules, Nits are recorded but not auto-fixed: each bundles several small wording/scope corrections whose value is individual and editorial; batch-applying them risks churn without review. All nine are **DECLINE** (recorded here for the author's optional pass).

### [C64] `egm-style` — Severity: Nit
* **Affected Scope:** throughout (wording)
* **Discrepancy:** Present-tense for target design; jargon/size words ("falsifiable", "SLAs", "thin", "honest", "loudly"); uncited capability claims ("already tested", "protocol parity", "no external users"); absolutes that overstate ("starve another VM's mux", "makes reclamation impossible").
* ***AI Suggestion:*** DECLINE
* ***Justification:*** Nit; overlaps C52/C53 (which do fix the load-bearing instances). Remaining instances are stylistic.

### [C65] `egm-structural`/`egm-style` — Severity: Nit
* **Affected Scope:** preamble; spike-ID citations
* **Discrepancy:** Decision-ledger numbers, spike finding IDs (F1/F-M1/…/L3), `concepts_brief.md` path, and "by brainstorm review" are cited without a resolvable target.
* ***AI Suggestion:*** DECLINE
* ***Justification:*** Nit; fix is a one-line preamble mapping — author's editorial call.

### [C66] `egm-structural`/`egm-codebase-details` — Severity: Nit
* **Affected Scope:** state layout; verb matrix; component tree
* **Discrepancy:** `boot-generation` in the layout but no item writes it; overlay-create location undecided in one item and decided in another; `doctor` repair scope vague; "49 cells" vs a column-scoped test; invariants restated 3–4× with no normative home.
* ***AI Suggestion:*** DECLINE
* ***Justification:*** Nit; partially subsumed by C13 and C51 (which fix the contradictions); the rest is completeness polish.

### [C67] `egm-codebase-details` — Severity: Nit
* **Affected Scope:** file/path references throughout the Technical Plan
* **Discrepancy:** `build-guest.sh` is under `sandbox/scripts/` not repo-root `scripts/`; `qemuImgPath()` needs the win32 `qemu-img.exe` candidate; guest systemd unit files should be named; the bind-failure path is `console.error` not `console.log`; spike L3 misattributed to a port-bind; `10.0.2.2` sites are guest-side not `qemu.ts`; other dead v86-era fields unnamed.
* ***AI Suggestion:*** DECLINE
* ***Justification:*** Nit; each is a one-word correction the author can apply in a single pass.

### [C68] `egm-inventive-catalyst` — Severity: Nit
* **Affected Scope:** handshake; seed staleness; overlay reclaim; worker stats
* **Discrepancy:** Handshake carries protocol+build version but not resource-bundle/QEMU-version identity; seed staleness invisible until `rebuild`; overlay compaction deferred leaving only destructive reclaim (no `qemu-img convert -c` recipe in `doctor`); worker self-stats absent so the overcommit warning is not actionable.
* ***AI Suggestion:*** DECLINE
* ***Justification:*** Nit; each is a small feature addition, not a defect in the current text.

### [C69] `egm-implementation-readiness` — Severity: Nit
* **Affected Scope:** `vb ssh`/`vb rm`/`vb stop --force`; stage labels
* **Discrepancy:** `vb ssh` never says where the identity key comes from or which user it logs in as; `vb rm`'s interactive confirmation is hostile to AI agents (needs `--yes`); `P4` used as a label before it exists and `P4b` never appears; `vb stop --force` introduced with no semantics.
* ***AI Suggestion:*** DECLINE
* ***Justification:*** Nit; CLI affordance details, partially adjacent to C19 (SSH path) which is fixed.

### [C70] `egm-structural`/`egm-style` — Severity: Nit
* **Affected Scope:** items 19/28/38; Verification Plan; P2 staging
* **Discrepancy:** Doc-update items omit `HARDENING.md`, `mitm-plan.md`, `PLAN.md`; the socket-inversion breaks `test:boot:strict`/`test:boot:strict:portable` SSH assertions no item updates; P2 staging doesn't state how the in-process engine path and workers avoid colliding on the same base/workspace/locks until P3.
* ***AI Suggestion:*** DECLINE
* ***Justification:*** Nit; scope-completeness additions to items that are already being edited under C01/C21.

### [C71] `egm-design`/`egm-structural` — Severity: Nit
* **Affected Scope:** failure model; staging/rollback altitude; Alternatives
* **Discrepancy:** QEMU process unconfined (deferred containment backstop) not stated as residual risk; relative backing paths need verification against pinned QEMU 11.1.4; roughly a third of the file is ticket-level while staging/rollback claims are made at that altitude; the Alternatives section omits an option the approved baseline weighed.
* ***AI Suggestion:*** DECLINE
* ***Justification:*** Nit; the residual-risk sentence fits naturally into the C44 risk register if that fix is accepted.

### [C72] `egm-zoom-out`/`egm-comprehension` — Severity: Nit
* **Affected Scope:** config generation; version tokens; `package.json`; MITM CA
* **Discrepancy:** `config generation` drift reporting has no v1 action behind it; seven version/identity tokens while four contract inputs are still open; v86-era runtime deps (`wisp-js`, `blakejs`, `ws`) still declared and never mentioned; `meta.json` "immutable identity" conflicts with verbs that write it; shared MITM CA has no rotation/revocation story.
* ***AI Suggestion:*** DECLINE
* ***Justification:*** Nit; the `express`/worker-entry part is fixed under C63; the rest are dispositions the author can state or drop at will.

---

## ⚪ Catch-all

### [C73] Stage-9 residuals — Severity: Major (aggregated)
* **Affected Scope:** socket inversion (ZO-M1); stop-sequence duplication (ZO-M5); worker cost (IC-M11); "VM conditions" (IR-7); config validator (IR-8/CD-M9); item 18 P1/P2 mix (IR-25); fail-closed user-facing path (IR-32); non-interactive gate mode (SY9-N13); doc-update scope (SY9-M9)
* **Discrepancy:** Late-stage readiness items that fold into no earlier theme: the socket-inversion silently kills host-visible forwarded ports and its security rationale is a category slip; the new stop sequence duplicates the existing tested `ShutdownCoordinator` that the same phase moves into `core/`; per-VM workers' cost is unpriced against the fixable defect that justifies them; "VM conditions"/structured-error surfacing is undefined; the config validator (schema vs hand-rolled) is unspecified and collides with dropping `listenPort`; item 18 mixes P1/P2 work; the fail-closed config error has no user-facing path in P0; the free-disk/`workspaceDir` gate needs a non-interactive mode.
* ***AI Suggestion:*** PROPOSE FIX
* ***Justification:*** Each residual is a real gap in the plan's implementability; the consolidated report's own remedy ("each needs a one-line decision recorded in the DetailedRange") is a concrete, bounded edit set.
* ***Proposed Edit:***
    * Location: Distributed across items 8/11/18/21/35 and the Verification Plan.
    * Change: add one line per residual: (a) item 8 — state that host-visible port forwards are removed by the inversion and name the replacement (`vb` bridge, see C19); (b) item 21 — the new stop sequence *is* `ShutdownCoordinator` moved to `core/`, not a second coordinator; (c) process-model rationale — price the worker (RSS per idle worker, measured on the fixture); (d) client contract — define "VM conditions" as the structured `vm.get` status fields or drop the term; (e) item 11 — name the validator (hand-rolled `validateNetworkConfig` extended, not a schema lib) and its handling of dropped `listenPort`; (f) item 18 — split: golden-args regeneration = P1, read-only-base cases = P2; (g) item 4 — the P0 fail-closed config error surfaces as a dialog + log line naming the file and the parse error; (h) item 35 — free-disk/`workspaceDir` gates take `--yes` and fail non-interactively when stdin is not a TTY; (i) item 19 — doc scope per C70.

---

## Final Tally

| Category | Count | Items |
|---|---|---|
| PROPOSE FIX | 61 | C01–C17, C19–C55, C58–C63, C73 |
| CONTEST | 0 | — |
| ESCALATE | 3 | C18, C56, C57 |
| DECLINE | 9 | C64–C72 |
| **Total** | **73** | |

---

## Resolution Log (2026-12-16)

Gate decision (author): **auto-accept all 61 PROPOSE FIX items**; the three ESCALATE items were resolved by the author at the gate and applied:

* **C18** — balloon floor: configurable `HostConfig.balloonFloorMb`, default **512 MB** (applied to Open Questions, Host arbitration, Config section, item 11, Future Improvements).
* **C56** — read-only shadow attach: **deferred to P4** (applied to Non-Goals, Open Questions bullet removed, Future Improvements).
* **C57** — success criterion: Goals success measure **anchored to the existing item 34 acceptance anchor** (4-VM KVM isolation test, incl. worker-crash reap), no new product decision.

Final counts: **applied 64** (61 PROPOSE FIX + 3 author-resolved ESCALATE) · **contested 0** · **declined 9** (Nits C64–C72, recorded only) · **unaddressed 0**.

All proposed edits were applied to the target document; markdown coherence re-verified (headings, verb-matrix table, item numbering with the inserted item 26a, no stale `nc -U`/`vm.rebuild`/`test:config`/`sun_path 108` references).
