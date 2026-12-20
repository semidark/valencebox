# Stage 6 — Comprehension Test

- **Target:** `docs/designs/engine-decoupling-multi-vm.md` (FeatureRange: lines 1-398; DetailedRange: lines 399-612)
- **Reviewer:** `egm-comprehension` (direct dispatch; no document standard, no GoldfishContext — tests self-containment)
- **Mode:** uninterrupted single-pass (Preset 1)
- **Note:** the reviewer delivered its reply in two parts; this report is the complete concatenated output, paraphrase sections first.

---

## What this proposes

**FeatureRange (lines 1–398).** ValenceBox today is one Electron app that runs exactly one QEMU VM, with the whole VM lifecycle living inside the Electron main process. The design cuts the engine out of Electron into an Electron-free `core/` inside the same npm package, and gives every running VM its own detached Node worker process that owns that VM's QEMU child, mux tunnel, egress proxy, WebDAV share and workspace sync. Electron and a new `vb` CLI become equal clients that talk to workers over one Unix socket per VM, reusing the existing mux framing plus a `PROTOCOL_VERSION`/build handshake. A VM is a directory under the state dir (`bases/` + `vms/<id>/`), and runtime state is derived at read time from process liveness and socket reachability rather than stored, so there is no registry file that can drift. Networking becomes strict-only (SLIRP, the platform gate, `10.0.2.2`, `0.0.0.0` binds all deleted), disk becomes content-addressed read-only bases plus `qemu-img` overlays, provisioning becomes cloud-init NoCloud, and host arbitration (socket-bind lock, workspace uniqueness, free-disk check, memory-overcommit warning, startup reconcile) is what makes N VMs safe on one host.

**DetailedRange (lines 399–612).** 38 numbered changes in four stages. P0 adds a safety net without changing behavior: umbrella test script, first CI workflow, fail-closed config loading, an app single-instance lock, surfaced port-bind errors, and a tagged logger. P1 is the seam: a pure `git mv` of engine files into `src/core/`, injected `Paths`/`HostConfig`/`Logger`, spec extraction out of `main.ts`, SLIRP deletion, dead IPC surface removal, and an automated `electron`-import boundary test. P2 builds the multi-VM core: `worker-main`, `vm-instance`, `registry`, derived `state`, shared `client`, `arbitration`, per-VM QEMU args, Unix-socket port forwards, guest-image manifest/cloud-init/shutdown-flush, plus unit, worker-integration and 4-VM isolation tests. P3 ships `vb`, repoints Electron at the socket client, and documents the new model. P4 is deferred backlog with no files. A verification plan closes it: build plus `git mv` purity, exhaustive unit coverage of the state machine and verb × file matrix, per-platform boot suites, the 4-VM acceptance test, and a manual CUJ checklist; boot timings are measured, not gated.

## How the existing system works, per this document

One Electron main process owns everything: it starts QEMU, the mux tunnel over virtio-serial, the egress proxy, the WebDAV share and unison workspace sync, so closing the window strands or kills the guest. There is no single-instance lock (two app instances can open the same `root.qcow2` read-write and corrupt it), no per-VM overlays, and socket paths live in a per-boot `mkdtemp`, so nothing external can reconnect. Two network paths exist: the strict path (mux tunnel, Fake-DNS `198.18.0.0/15`, `iptables -t nat OUTPUT REDIRECT` into a tproxy relay, `EgressProxy`) and a legacy SLIRP path that bypasses the proxy and is silently chosen on macOS/Windows; port forwards use host TCP listeners whose default 2222 collides silently in strict mode. Config loading swallows parse errors and boots with open egress; policy is split between `main.ts` and `config.ts` (with `config.ts` importing `GuestArch` back out of the main layer), and asset paths resolve through `__dirname`/`isDev` relative to the Electron main file. Guest-side there is a static Rust `guest-mux` daemon that already detects host death via PING failure, plus `mount-share.sh`/`workspace-sync.sh` with SLIRP branches, a custom `provision.sh`, and one shared `proxy.log`.

## Findings

**1. Blocker — Egress byte path contradicts itself**
Scope: "Networking: strict-only, socket-first" (lines 237–246), process diagram (lines 143, 148–150), DetailedRange items 14 (line 475) and 28 (line 547).
Line 243 says the per-VM `EgressProxy` "binds `127.0.0.1` only". Line 244 says "In strict mode the worker binds no TCP listener at all — `injectConnection` is already the only path guest bytes take". Both are stated as properties of the same worker, and both cannot be true as written: if `injectConnection` is the only path guest bytes take, the proxy has no reason to bind a TCP port; if it binds `127.0.0.1`, the worker does have a TCP listener and the sentence in the next bullet is false. The reader also cannot tell how many host-side listeners exist in total, which is exactly the invariant the section is arguing for. Related ambiguity in the same paragraph: "the guest reaches it via its local mux relay at `127.0.0.1:3128`" does not say whether 3128 is a guest-side port, whether it is fixed across VMs, or how it relates to "the tproxy relay" (line 239) and to `injectConnection`. `injectConnection` and `tproxy relay` are named nowhere else in the document. Fix: one short end-to-end sentence per path (guest process → guest listener → mux → host component → outside), and scope the "no TCP listener" claim to port forwards if that is what it means.

**2. Major — The workspace data path is never described end to end**
Scope: Non-Goals line 54, CUJ 3 (lines 79–81), state dir (line 183), verb matrix (lines 215–225), guest changes (line 266), items 22 (line 517) and 31 (line 562).
The document's main data-preservation guarantee rests on three stores — host `workspaceDir`, guest `/workspace`, and `workspace.qcow2` (`/dev/vdb`) — plus WebDAV and unison, and never states how they relate. Which filesystem is mounted at `/workspace`? Is `workspace.qcow2` the guest side that unison syncs back to the host directory, or a second copy? How is a host *directory* turned into a qcow2 disk ("create/format", "sparse-preserving copy", "repopulate from host directory") — mounted and copied, formatted and rsynced, or copied by the guest on first boot? An implementer cannot write `rebuild` or reason about what `stop` can lose from this document.

**3. Major — Per-VM log file location is never specified**
Scope: Goals line 40, state-dir tree (lines 172–192), verb matrix "logs" column (lines 215–223), Alternative B line 288, item 24 (line 527), item 35 (line 584).
The document promises per-VM log files, a per-VM proxy log, `vb logs -f`, and "stdio to per-VM log files", and the verb matrix has a logs column with "dir created" / "append" semantics. But neither the state-dir tree nor the runtime-dir tree contains a logs path, and no plan item creates one. A fresh reader cannot tell whether logs live under `vms/<id>/`, `$XDG_RUNTIME_DIR/valencebox/<id>/`, or elsewhere, nor whether `rm` deleting "VM dir" deletes them (the matrix implies yes, the tree has nothing to delete).

**4. Major — `vb ls` is described as both read-only and as the thing that kills processes**
Scope: Overview line 11, CUJ 5 (line 93), crash cleanup (line 163), state dir (line 194), state table (line 206), item 22 (line 517).
Line 194 says `vb ls` "enumerates, reads, probes, and derives state — it never writes authoritative runtime state". Line 163 says "any client touching a VM dir (and `vb doctor`) runs the reconcile pass … a QEMU with no live worker is reaped (v1 action: kill)". CUJ 5 confirms `vb ls` reaps. So a listing command mutates the recorded exit reason and terminates processes. Two consequences the document does not resolve: (a) which component writes `state/last-exit` in each crash case, and (b) reaping has no stated grace period, so a `vb ls` run during the guest's tunnel-loss grace window kills a guest that was about to shut down cleanly and flush unison — the exact data loss CUJ 3 promises not to cause.

**5. Major — `vm.list` is polled but is not in the RPC surface**
Scope: VM state machine (line 209), Client contract (line 272), item 20 (line 507).
Line 209 says clients observe transitions by polling `vm.get`/`vm.list`. Line 272 fixes the v1 RPC surface as `hello`, `vm.get`, `vm.start`, `vm.stop`, `vm.rebuild` plus streams, and explicitly says registry verbs (`create`, `ls`, `rm`, `doctor`) are library operations, not RPCs. Item 20's worker RPC list matches line 272, not line 209. Either `vm.list` exists as an RPC or the polling sentence is wrong.

**6. Major — The stop/failure reason vocabulary does not cover the cases the document itself defines**
Scope: CUJ 4 (line 87), CUJ 5 (line 93), crash cleanup (line 163), state table (lines 200–207).
Three gaps in an observable contract that P2 tests will assert: (a) the base-hash-mismatch refusal (CUJ 4) has no home in the enum — `failed` subtypes are `boot-timeout`, `qemu-exit(code)`, `config-error`; (b) line 163 says a crashed worker's VM is marked `stopped(reason: worker-crash)` *or* `orphaned→reaped`, and the reason list contains both `worker-crash` and `reaped`, with no rule for which applies; (c) there is no reason for a guest-initiated shutdown (`poweroff` from inside the guest, which `attach` makes one command away), even though `attach` gives a root shell.

**7. Major — The component split and the detailed plan disagree about the module list**
Scope: Component split tree (lines 107–123), item 7 (lines 435–438), item 8 (line 445), item 21 (lines 509–512), item 25 (lines 529–532).
`core/vm-instance.ts` (item 21) and `core/arbitration.ts` (item 25) are created in P2 but do not appear in the architecture tree that presents itself as the target layout. The tree lists `vm-manager.ts` as a moved core file, and no item says what happens to it once `vm-instance.ts` "owns QEMU child, mux host end, EgressProxy, share, sync, its own teardown chain" — the relationship between the two is never stated. Separately, P0 item 7 creates `sandbox/src/main/logger.ts`, the tree puts `logger.ts` under `core/`, and item 8's `git mv` list does not include it, so no item ever moves the logger into the Electron-free core that workers must run in.

**8. Major — The Node pin instruction is unreadable as written**
Scope: Process model "Runtime" (line 159), item 1 (line 408), item 2 (line 413).
Both places say "pin the supported Node LTS (Node 26 + npm 11 silently break the `electron` install)". A reader cannot tell whether Node 26 is the version to pin or the version to avoid, and this is the value that goes into `engines` and CI. State the concrete pinned version (or range) once and reference it.

**9. Major — Fail-closed config plus a dropped key breaks existing user configs, and config.ts's layer is unstated**
Scope: Goals line 33, Config section (lines 260–261), Disk model "Clean slate" (line 234), item 3 (line 418), item 11 (line 460), Verification Plan `test:config` (line 604).
`HostConfig` is loaded fail-closed from `sandbox.config.json`, `egress.listenPort` is dropped as a knob, and the Verification Plan lists "unknown keys" as a fail-closed test case. Put together: every existing `
`sandbox.config.json` on a real host will contain at least the now-dropped `egress.listenPort`, and after P0 item 3 that file aborts startup instead of booting — which is the intended fail-closed behavior, but the document's declared "clean slate" (lines 234, 375) covers only dirty `root.qcow2` images, never config files. Two things need stating: whether unknown keys abort or warn (the Verification Plan implies abort), and what happens to users whose existing config carries a dropped key. Second gap in the same area: the document never says which layer `config.ts` ends up in. Item 3 modifies `sandbox/src/config.ts`, item 11 puts `HostConfig` in `core/spec.ts`, and line 125 says `config.ts` no longer imports `GuestArch` "from the main layer", which implies `config.ts` is *not* in core — yet workers are Electron-free and must load `HostConfig` from `sandbox.config.json`. The boundary test only forbids `electron` imports under `core/`, so it would not catch a core→`config.ts` dependency; the document has to say who reads the file.

**10. Major — P0's cross-process disk lock is an undefined mechanism**
Scope: item 4 (lines 420–423), "The socket bind is the lock" (line 156), Problem 2 (line 23).
Item 4 says the app must acquire `requestSingleInstanceLock` "plus holding the `root.qcow2` write lock as the cross-process guarantee". Nothing in the document explains how a process holds a qcow2 write lock without a running QEMU (QEMU takes that lock when it opens the image; the app is not holding it today, which is precisely why the corruption hazard exists), nor how this P0 lock later relates to the socket-bind lock that line 156 declares to *be* the lock in P2. As written, an implementer cannot tell what to build in P0 or what to delete in P2.

**11. Major — The SSH UX assumes a tool that may not exist on a required platform, and the socket path limit is stated twice with different numbers**
Scope: Non-Goals line 48, CUJ 2 (line 75), Networking (line 244), Alternative G (line 318), state dir (line 188), item 6 (line 433), item 35 (line 584).
`vb ssh` and the documented recipe depend on `ssh -o ProxyCommand='nc -U …'`. The document rejects systemd (Alternative B) and `flock` (line 156) specifically because they are not available on all three platforms, and states "full cross-OS parity is required" — yet never addresses whether `nc -U` (or any Unix-socket netcat) exists on Windows, which is the same class of objection. Either state the Windows equivalent or scope the SSH UX to Linux/macOS. Separately, line 188 gives the constraint as "sun_path 108-byte limit" while line 433 gives it as "macOS's 104-byte unix-socket `sun_path` limit"; the design constraint that actually governs the short-path requirement is the smaller of the two, so the architecture section states the wrong bound.

**12. Major — `vb stop --force` is introduced with no semantics**
Scope: item 35 (line 584), stop sequence (line 225), verb matrix (lines 215–223).
The document is emphatic that `stop` is data-loss-sensitive and gets an explicit sequence (powerdown → guest flush → grace → kill). The CLI then adds `--force`, which appears nowhere else: not in the verb matrix, not in the CUJs, not in the state table. A reader cannot tell whether it shortens the grace, skips the unison flush, or skips QMP powerdown — and that distinction is the difference between "slow stop" and "guaranteed lost edits". Same class of gap, smaller: `--egress` flag grammar and where egress secrets come from (`fromEnv` is mentioned only in Alternative D, line 299) are never given.

**13. Major — The rollback guarantee is contradicted by the plan's own ordering**
Scope: Rollout & Rollback (line 376), item 36 (lines 586–589), Verification Plan (line 603).
"Any stage can be reverted independently; `git revert` per stage is the rollback story." P3 deletes the in-process engine path from Electron (item 36), and P2 changes the on-disk layout and the state model that P3's client speaks. Reverting P2 after P3 has landed restores call paths that no longer exist, and reverting P3 restores an engine path whose files moved in P1. The honest claim is a revert DAG (P3 before P2, P2 before P1, with a data-layout caveat), not independence.

**14. Nit — P4 is used as a label before it exists, and P4b never appears at all**
Scope: Alternative D (line 300), Future Improvements (lines 391–394), Detailed Plan opener (line 401).
The FeatureRange cites "Deferred to P4" and tags backlog items P4a, P4c, P4d, P4e. P0–P3 are explained in Rollout; P4 is only defined two sections later as "the deferred backlog", and the sub-labels are never enumerated — P4b appears nowhere in the document, which reads as a dropped item.

**15. Nit — Rationale is frequently delegated to bare external identifiers**
Scope: lines 15, 158, 166, 233, 270–274, 341, 384, 433, 470, 485, 577.
The plan justifies decisions by citing "decision 5/6", "decision 9", "the decision ledger", "seven-lens brainstorm review", spike IDs (F1, F2, F3, F4, F-M1, F-M3, F-M4, F9, L3), "PR #8", "PR #9", plus unglossed shorthand: `SCRATCH`, `--short tmpdir`, "v86-era", "SAC-off", "the daemon-outlives-the-bundle problem", and "the insurance items below" (referenced at line 158, defined only two paragraphs later). The Additional Resources list (lines 379–386) does point at the spike and brief documents, so this is a gloss problem, not a dangling-reference problem — but a reader should not have to open the ledger to know what "decision 9" decides. One line each, or a short ID→title table, fixes it.

**16. Nit — `meta.json` is called immutable and then written by two verbs**
Scope: state dir (line 180), verb matrix (lines 221, 223).
"Immutable identity, schemaVersion'd" versus `rebuild` → "instance/generation updated" and `doctor` → "read + repair". Qualify it: immutable after create except the instance/generation fields, with `doctor` permitted to repair named fields.

**17. Nit — `boot-generation` is in the v1 layout but no plan item writes it**
Scope: line 163, line 185, item 22 (line 517).
Line 163 says a boot-generation marker "in the VM dir tells adoptable VMs from legacy ones", and the tree lists the file, but the registry `create` step in item 22 does not write it and the verb matrix has no column for it. Either write it in v1 (which is what line 163 implies) or mark it v2-only in the tree.

**18. Nit — Overlay creation location is left undecided in one item and decided in another**
Scope: item 13 (line 470), item 22 (line 517).
Item 13: "overlay create lives here or in registry". Item 22 assigns `qemu-img create …` to `registry.ts`. Delete the "or".

**19. Nit — P1 is described as behavior-preserving while it removes shipped behavior**
Scope: Rollout (line 376), items 12–15 (lines 462–480).
"P1 is move-and-delete (behavior-preserving plus SLIRP removal)" — but SLIRP is the *shipped default* on macOS and Windows today (line 27), so deleting it changes observable behavior on two of three platforms, including for users who were silently on that path. Worth calling out explicitly in the rollout stage description rather than parenthesizing it.

**20. Nit — The test-suite lists do not agree with each other, and script names do not map to file names**
Scope: item 1 (line 408), item 33 (line 569), Verification Plan (lines 604–607).
Item 1's umbrella runs `test:unit`, `test:egress`, `test:share`, `test:shutdown`, `test:config`; the Verification Plan's umbrella omits `test:shutdown`. `test:worker.integration` (line 607) mixes a colon and a dot where every other script uses colons, and no rule is given for which npm script runs `cli.test.ts`, `registry.unit.ts`, or `multi-vm-isolation.test.ts`. A one-line script→file mapping would make the verification plan executable.

**21. Nit — The balloon-floor open question has no home in the config schema**
Scope: Open Questions (line 61), Host arbitration (line 254), Config (lines 260–261).
The open question asks for a v1 default number, and line 254 repeats it, but neither `HostConfig`'s field list ("accel, default memory/SMP, stop-grace default, base-image dir, MITM CA dir, global egress defaults") nor `VmSpec`'s includes a balloon floor, so an implementer does not know where the knob lands once the number is chosen.

**22. Nit — `doctor`'s repair scope is vague**
Scope: verb matrix (line 223), item 22 (line 517).
`meta.json` under `doctor` is "read + repair", and item 22 lists concrete repairs for the runtime dir (stale sockets, pidfiles, leftover credential files) but nothing concrete for `meta.json`. Name the repairable fields, or drop "repair" from the matrix cell.

---

Note for the orchestrator: both ranges were paraphrasable, so no section is a comprehension Blocker on the persona's own test; the Blocker above is a direct internal contradiction. I also checked that every external pointer the document leans on (`egm-artifacts/concepts_brief.md`, `sandbox/docs/qemu.md`, `NET-CONTAINMENT.md`, `mux-protocol.md`, `CONFIG.md`, `PLAN.md`, `mitm-plan.md`, `sandbox/HARDENING.md`, `docs/spike-strict-portability/` with HANDOVER and three per-platform RESULTS) exists on disk. The gaps are inline-explanation and internal-consistency gaps, not dangling references.
