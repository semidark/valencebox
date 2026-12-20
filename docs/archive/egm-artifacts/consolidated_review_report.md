# Consolidated Goldfish Review Report — Engine Decoupling & Multi-VM

- **Target:** `docs/designs/engine-decoupling-multi-vm.md` (612 lines; FeatureRange 1–398, DetailedRange 399–612)
- **Pipeline:** EGM Goldfish Review, Preset 1 (Consolidated report, uninterrupted full flow), Stages 5→6→7→8→9
- **Stage reports:** `zoom_out_report.md` (S5), `comprehension_report.md` (S6), `critic_report.md` (S7), `intermediate_zoom_out_report.md` (S8), `implementation_readiness_report.md` (S9)
- **GoldfishContext:** the 12 human-approved baseline files

## How to read this

Raw findings from all five stages are deduplicated into consolidated action items (`C01…`). Each item carries the highest severity it earned across stages **after** the Stage 8 re-grades (see the Re-grades section). The Traceability Matrix at the end maps every raw finding ID to its consolidated item, so nothing is dropped.

**Raw-finding volume:** Stage 5 = 43 (ZO 19 / IC 24), Stage 6 = 22, Stage 7 = 102 (DC 30 / ST 28 / SY 44), Stage 8 = 10, Stage 9 = 94 (IR 33 / SY9 39 / CD 22). Total ≈ 271 raw findings, consolidated into the items below.

**Headline verdict:** the design is a strong, unusually honest draft whose *feature* layer (problem framing, goals/non-goals, 13-alternative Alternatives) clears the bar, but whose *implementation* layer does not yet pass the Implementation Readiness standard. The DetailedRange cannot be built without the implementer inventing decisions the plan is supposed to make, and several load-bearing claims about existing/tested behavior are false as written. The dominant cross-stage failure pattern is **Linux-shaped contracts on a design whose central justification is three-OS parity**, and **claims that outrun the supplied spike evidence**.

---

## 🔴 Blockers (must resolve before implementation starts)

**C01 — The P1 "pure `git mv`" commit cannot compile.** The move list omits `asset-paths.ts` (which `qemu.ts`/`mux-channel.ts`/`pty-channel.ts`/`http-share.ts` import and which itself imports `electron`), and omits every importer (`main.ts` + ~11 test files). A rename-only first commit fails `tsc -p .`. *Fix:* state the commit split (git-mv + mechanical import rewrite in `main.ts` and named tests; rename-only otherwise), or prescribe temporary re-export shims and their deletion point. → IR-1, CD-B3

**C02 — The boundary test passes while `core/` transitively imports Electron.** Item 17 scans only direct `import "electron"`; it misses `require`, dynamic `import()`, and the real case — a `core/` file importing a `src/main/` module that imports `electron`. The move list creates exactly that `core → main` inversion. *Fix:* make the check transitive (resolve the import graph / assert on emitted `dist/core/*.js`), add "no `core/**` import of `src/main/**`", and extend scope to `cli/`. → CD-B2, SY9-M10, IR-27, S8-2, SY-N12

**C03 — The guest tunnel-loss "PING failure" detector does not exist; the power-off action is net-new guest code.** `guest-mux` replies to `MT_PING`, ignores `MT_PONG`, and has no missed-PING timer; guest death detection is `POLLERR/POLLHUP`/write-failure → exit → `Restart=always`. Item 30 is not "the action becomes a parameter"; it is a new liveness detector + a new power primitive in a zero-crate binary, fighting the restart loop. *Fix:* rewrite item 30 to name the detector (missed-PONG deadline in the `poll(timeout=100)` loop), the parameter transport, the poweroff mechanism, and the `Restart=always` interaction; add a checkpoint that first measures whether the guest can even observe host-client disappearance. Correct the same false claim in `concepts_brief.md:36`. → CD-B1, SY9-M16, IR-20, DC-B2, SY-M3, S8-4, ZO-N9 *(upgraded from Nit by S8-4)*

**C04 — The qcow2 write lock cannot be held by the app.** QEMU takes the qcow2 write lock when it opens the image read-write (spike L3); the app cannot hold it and also boot QEMU on the same image, and "probe-and-release" is the same TOCTOU the doc rejects for `getRandomFreePort()`. `requestSingleInstanceLock` only guards Electron-vs-Electron and disappears in P3. *Fix:* name a lock held for the VM's lifetime by the image owner (state-dir lockfile with pid+nonce, per item 20's design), or state the residual race window. → SY9-B1, CD-M10, IR-6, IC-M10, comp#10

**C05 — The shutdown flush inherits the host-wins sync preference and can discard the edits it exists to save.** The live replica runs `unison -prefer /host-workspace`; a final push under that preference resolves guest-edit-vs-host conflicts toward the host — the opposite of a flush (CUJ 3's whole point). Item 31 is one line and omits the `-force`/`-prefer` direction, how the running `-repeat` loop is stopped first (two unison processes on one tree is Problem 2), and the 120 s overrun behavior. *Fix:* specify a dedicated `-prefer /workspace` flush profile, the loop-stop ordering, the timeout budget, and the overrun contract. → SY9-B3, CD-M4, IR-10, IC-M4, S8-5

**C06 — The worker's runtime environment is undefined.** Under system Node, `process.resourcesPath` is `undefined`, so the worker silently takes the dev branch and cannot find QEMU/firmware/images/`qemu-img`; the entry file (`dist/core/worker-main.js`?), the macOS/Windows `XDG_RUNTIME_DIR` fallback, and the Windows socket type (`AF_UNIX` vs `\\.\pipe\`) are all unstated. *Fix:* define the full spawn contract (resource root, state dir, runtime dir, HostConfig path, PROTOCOL_VERSION via argv/spec file) and make `Paths` throw when the root is absent. → IR-3, CD-M1, CD-M12, DC-M2, S8-3

**C07 — The refusal contract has no exit-code table.** Item 35 says "exit codes and messages are the refusal contract" and item 37 requires asserting "base mismatch exit code" / "nested-workspace rejection", but no exit-code table exists, so the tests cannot be written. Also undefined: `--egress` value grammar, `--user-data` form, the refuse-boot override flag name, and how `vb` is even invoked (a `bin` in a `private:true` never-packaged package gives no PATH story). *Fix:* add an exit-code table and the CLI invocation story. → IR-4

**C08 — cloud-init seed delivery is an explicitly undecided question that three P2 items depend on.** Open Questions (line 58) leave vfat `CIDATA` vs `ds=nocloud` undecided pending a boot-time measurement no item owns; items 22/27/29 cannot be written without the choice. Same class for the balloon-floor default (line 61). *Fix:* add a P2 item that runs the measurement and picks the mechanism with a stated threshold; add the balloon key to `HostConfig`. → IR-2, SY9-M17, CD-M5, ZO-M4, DC-N7, comp#21

**C09 — The socket-bind lock is not a lock without stale-socket recovery, and reconcile can kill a healthy or starting VM.** A crashed worker leaves the socket file, so `bind()` returns `EADDRINUSE`; recovery (unlink-then-rebind) is racy across two clients → two workers each think they hold the lock → two QEMU on one overlay. Reconcile run by a read-only `vb ls` can match a live QEMU between spawn and pidfile/nonce write and reap it. *Fix:* specify the lock protocol (O_EXCL lockfile with pid+generation as authoritative; re-verify nonce after bind) and guard reconcile (skip VMs with a live `worker.sock`, require a boot-generation marker before reaping, verify uid+staged-binary-path before any kill; separate report from reap). → DC-B3, SY-M11, IC-B1, DC-M11, ST-4, DC-M10

**C10 — "No TCP listener in strict mode at all" is false as written.** The per-VM proxy/share bind `127.0.0.1` loopback TCP in strict mode (shipped behavior), and on Windows the QEMU chardevs are loopback TCP by design (named-pipe chardev read bug). The claim also breaks the "socket inversion removes the `getRandomFreePort()` TOCTOU" argument. *Fix:* decide whether the loopback listeners are deleted (say so; note the lost debug listener) or kept (rewrite to "no *forwarding* TCP listeners; loopback proxy/share/QMP/serial/mux remain"), and scope the claim to unix sockets. → DC-B1, SY-B1, CD-M12, IC-M8, comp#1

**C11 — The client-facing contract is Linux-shaped on a three-platform design.** Every client primitive is a POSIX Unix socket under `$XDG_RUNTIME_DIR` with `0700` modes and `SO_PEERCRED`; none exists as described on Windows, and `$XDG_RUNTIME_DIR` is not a macOS convention. Node has no portable `SO_PEERCRED`/`LOCAL_PEERCRED`. *Fix:* add a per-platform table (state dir, runtime dir, socket type, peer-credential mechanism, longest socket path) or declare Windows runtime out of scope in Non-Goals and remove the Windows-parity claims from the process-model rationale. → SY9-B2, CD-M12, IR-15, IR-16, DC-M5, ST-3, SY-M12, SY-M21, ZO-M3, IC-B3, S8-6, comp#11

**C12 — `rebuild` and grace-timeout kills are ungated data-loss paths.** `rebuild` deletes/recreates the workspace disk while host-canonical is "a sync preference, not a durability guarantee"; unsynced guest edits are not proven on the host. A grace-timeout kill can land mid-unison-write. `rm` (destroys less) confirms; `rebuild` (destroys more) does not. *Fix:* `rebuild` runs the same flush as `stop` (or refuses on a running VM without `--force`), requires confirmation, and states what is lost in the matrix; define the host-dir guarantee after a grace-timeout kill. → ZO-B1, IC-M5, DC-M12, CD-M4

**C13 — The state machine is not implementable as written.** "State is never stored" is contradicted by stored `last-exit` reason and the HELLO observation; `doctor` writes `meta.json` (declared immutable); `stopped(boot-failure)` and `failed(boot-timeout/qemu-exit)` overlap with no precedence rule; `orphaned` has two outcomes with no rule; `starting`/`stopping` are unobservable from the declared client-side inputs. *Fix:* narrow the invariant to "no *authoritative* runtime state stored; stored records are hints reconcile may overwrite"; remove `boot-failure` from `stopped`; define transitions (not just states) and which inputs are client probes vs `vm.get` fields. → ST-1, SY-M8, S8-1, IR-12, SY9-M1, ST-6, SY-M9, comp#4, comp#6

**C14 — The egress byte-path description contradicts itself.** The document describes the guest egress path in two mutually exclusive ways (direct vs injected). *Fix:* state one canonical byte path per mode and cross-reference it everywhere. → comp#1

**C15 — Cross-VM arbitration is TOCTOU; the shared-workspace hazard survives, now reachable from the CLI.** Workspace-uniqueness checks run outside any lock, and the `WORKSPACE_DIR` env override silently defeats the rule for an inherited spawn environment. *Fix:* arbitrate on canonical paths under the per-VM lock, decide whether the `WORKSPACE_DIR` fallback survives (recommend deleting it; `meta.json` VmSpec authoritative). → IC-B2, DC-M1, CD-M11(a)

---

## 🟡 Majors

### Admission control & sizing

**C16 — The free-disk / committed-memory admission checks are unimplementable as written.** "Free vs root+workspace virtual sizes" would refuse almost every laptop (25 GiB virtual root + 10 GiB workspace per VM, both sparse); "committed memory exceeds host RAM" never defines "committed" and depends on the still-open balloon floor. No named numbers, no primitive (no cross-platform statvfs/sysinfo). *Fix:* low-watermark policy with a named floor + per-VM growth reserve derived from actual overlay size (`qemu-img info`); define "committed"; name the mechanism and refusal exit code. → DC-M8, ST-10, SY-M16, IR-18, SY9-M4, CD-M11(b)

**C17 — The boot-time acceptance anchor is measured on the 512 MB test fixture, not the app config.** The quoted baselines (0.9 s HVF / 3.4 s KVM / 28.5 s TCG / 34.5–59.4 s WHPX) came from the spike at 512 MB/1 vCPU; the app default is 4096 MB/2 vCPU (~10 s production boots). "A small multiple" is not testable; the WHPX range's cause was never isolated. *Fix:* name arch/machine/RAM/cold-warm per number, separate fixture from production baselines, state the multiple or drop the clause. → ZO-M7, ST-13, SY-M7, IC-M12

**C18 — The balloon-floor open question has no home in the config schema.** *Fix:* add the key to `HostConfig` and state the bound/criterion. → comp#21, ST-10, IR-2

### Platform & portability

**C19 — `vb ssh` depends on `nc -U`, which does not exist on Windows (and is not default on macOS).** Deleting the TCP forward removes the only SSH path that worked on Windows. *Fix:* have `vb` implement the bridge itself (`ProxyCommand="vb __sshbridge <id> <sock>"`), or declare Windows SSH out of scope for v1. → ZO-M6, DC-M6, SY-M21, IC-N2

**C20 — The reconcile primitive is specified only in Linux terms.** "Enumerate live QEMU processes, nonce-match" names no per-OS enumeration/argv-read path; putting the nonce in argv conflicts with the repo rule that secrets never appear in `ps`. *Fix:* name per-OS enumeration and the nonce carrier (or a per-VM lockfile QEMU's open handle identifies). → IR-11, SY9-N10, DC-M11, S8-6

### Toolchain, CI & tests

**C21 — The CI/umbrella test spec is not executable.** `test:config` does not exist (config tests run inside `test:unit`); `test:shutdown` builds and launches Electron (not a "fast suite", needs a display); the CI job has no `working-directory: sandbox`; six new test files get no npm scripts; `test:unit` is a hardcoded `&&` chain no item updates. *Fix:* reconcile the two script lists against real names, define "fast" as an explicit no-Electron/no-VM suite list, add a `package.json` item enumerating every new/changed script, add the two boot tests to item 18. → ZO-N4, IR-5, CD-M6, CD-M7b, SY9-M19, comp#20

**C22 — The Node pin is unnamed and the rationale names the *broken* version.** "Node LTS" gives no version; Node 26 is the failure, not the pin (working legs ran v24.13.1); `engines` is advisory without `engine-strict`; "undocumented in-repo" is false (RESULTS-windows F4 / RESULTS-macos F-M3 document it). *Fix:* name the version, state enforcement, scope the claim to `package.json`/README/CI, and separate the worker-runtime pin from the electron-install pin. → IR-5, CD-M7, SY9-M18, comp#8, ST-26, DC-M4

**C23 — The tests guarding the corruption paths gate nothing.** Worker-lifecycle and 4-VM isolation tests (the lock race, handshake reject, stop-grace, orphan reap, multi-VM isolation) are VM-dependent and run in no automated gate; the Verification Plan doesn't say which are CI-gated vs nightly vs manual. *Fix:* add the CI/nightly/manual mapping. → SY9-M20, DC-M16

### Structure, contracts & internal consistency

**C24 — `logger.ts` has three contradictory homes.** Item 7 creates `src/main/logger.ts`; the architecture tree lists `core/logger.ts`; item 8's move list omits it — so after P1 the worker's logger lives in the Electron layer and would trip the boundary test. *Fix:* pick `core/logger.ts`, align line 115 and item 8, state the P0 `[vm:<id>]` source. → IR-21, CD-M14, SY9-M11, ZO-N3, comp#7

**C25 — Per-VM log paths, the MITM CA path, and the per-VM token file are absent from the state-dir layout** that is declared the durable, `schemaVersion`'d contract for a future rewrite. *Fix:* add the log/CA/token paths and name them in item 14; give the CA a per-VM path (shared `ensureMitmCa` lets two workers mint two CAs). → IR-17, SY9-M12, CD-M11(c), ST-5, comp#3, IC-M7

**C26 — Resolved secrets are persisted in plaintext to `meta.json`.** `VmSpec` holds "egress policy + secrets" and is written at create, contradicting the credential-hygiene goal and `meta.json`'s "immutable identity". *Fix:* store `fromEnv`/`fromFile` references resolved at boot (as today), or state the on-disk exposure and mitigation. → SY9-M13, IC-M6

**C27 — The mux-framed RPC is not a specified protocol.** Which side plays mux "host" (owns PING/PONG, drops the channel at 30 s — an idle CLI client would be timed out), the `OPEN` target namespace for RPCs, frame/correlation, and the `hello` RPC vs mux `HELLO` name collision are all undefined; `attachSocket` allows one socket per channel. *Fix:* specify role assignment, RPC target namespace, correlation, and rename the app-level handshake message. → IR-14, SY9-M2, DC-N6, SY-N5, comp#5

**C28 — A version-mismatched worker cannot be stopped through the interface that refuses it.** The only stop path is `vm.stop` on the refused socket. *Fix:* permit a minimal pre-handshake `hello`+`stop`, or tell the user to kill the pid; add `restart` or say `stop` then `start`. → SY9-M3, IC-M9, DC-N5

**C29 — Workspace-disk creation/repopulation has no named mechanism.** "format workspace disk" duplicates the guest's `blkid || mkfs.ext4` behavior; "repopulate from host dir (sparse-preserving)" implies a host-side ext4 writer that doesn't exist on macOS/Windows and duplicates the unison path the Non-Goals keep. *Fix:* scope to "create a sized unformatted qcow2; guest formats; unison populates", or name the tool + Windows story; define "sparse-preserving". → SY9-M5, CD-M3, IR-10, comp#2

**C30 — Base-image identity/manifest is under-specified.** Digest scope, cheap boot-time verification cache (the brief forbids a 25 GiB rehash per boot), manifest filename/shape (and its collision with the QEMU build's `MANIFEST.json`), the import verb, and the dev base source are all unstated; import is not atomic and the digest is integrity, not authenticity. *Fix:* specify all of the above; copy-to-temp + atomic rename; state digest is integrity-only. → IR-9, SY9-M15, DC-M7, ST-25, ZO-N10

**C31 — The read-only base node is an unmade argument-shape decision.** `-readonly` is global (would make the overlay and workspace read-only too); `blockdev readonly=on` requires migrating off `-drive`. The plan offers both without choosing. *Fix:* pick one shape and add it to item 13's argument list; state the actual hazard (qcow2 backing files are already read-only). → CD-M2, SY9-M21

**C32 — The 120 s stop grace conflicts with existing timeouts and "login" has no detector.** `QemuProcess.stop(10 s)` and the `ShutdownCoordinator` 31 s/30 s stages fire long before 120 s; "boot milestones … login" names no detector (only `waitSerial` regex exists). *Fix:* state the new budget per layer and the login detector (regex or QMP event). → CD-M18, IR-13, IC-M3

**C33 — The cloud-init seed disk can shift the guest's fixed device names.** The guest hardcodes `/dev/vda` (root) and `/dev/vdb` (workspace); a third virtio disk risks renumbering. *Fix:* specify bus/order and switch guest scripts to a stable lookup (`by-id`/label or fw_cfg-provided name). → CD-M5, SY-B2

**C34 — `HostConfig`'s file location is undefined once Electron is out of the loop.** Today it comes from `app.getPath("userData")`; with a detached worker + CLI, nothing says who resolves it, so CLI and Electron can read different files. The "~180 lines of security policy" duplication figure is unsupported. *Fix:* name the config path resolution/precedence in `Paths`; give or drop the count. → CD-M13, SY-M14, comp#9

**C35 — The spawn-environment sanitization required by the approved brief was dropped.** A worker inheriting `NODE_TLS_REJECT_UNAUTHORIZED=0` silently disables upstream TLS verification; `WORKSPACE_DIR` inheritance can mount a different host dir than `meta.json` records. *Fix:* add the sanitized-spawn-environment requirement naming the variables and the resolution rule. → DC-M3, SY-M13, SY9-M22

**C36 — A system-Node runtime dependency contradicts the premise used to reject libvirt/Multipass, and an undeclared dependency blocks the worker.** Alternative A was rejected for needing no system install, yet every worker needs a pinned system Node; `express` is imported by `http-share.ts` but is not in `dependencies` (works only via hoisting). *Fix:* name the pin and reconcile Alternative A's rationale; add `express` to `dependencies` in P0/P1. → DC-M4, CD-M19

**C37 — The egress-policy display omits real policy space.** `denylist` has no rendering and `allowAll:true` displays "allowlist(N hosts)" while enforcing no host filtering — the exact "claims more isolation than enforced" bug the feature exists to fix. *Fix:* derive the display from the effective resolved policy, including `denylist(M)` and an explicit `OPEN (allowAll)` marker. → DC-M13, SY-M15

**C38 — Known credential gaps are silently dropped from the new security posture.** Proxy/share tokens on the guest kernel cmdline are world-readable in the guest (a documented follow-up the rewrite is the natural moment to close); the shared MITM CA has no file-mode/rotation story; cloud-init user-data carries keys and is not confidential from the guest. *Fix:* carry the cmdline gap into scope or list it as an accepted residual; state `0600` for the CA key and its location. → DC-M14, ST-11, IC-N4

**C39 — A shared read-only base makes any baked credential universal.** One content-addressed base serves every VM/install, so the bundled SSH debug keypair is shared across all of them. *Fix:* hard rule — base images contain no credentials; keys/users provisioned per VM via cloud-init `user-data`; state where the private key lives and its mode. → DC-M15

**C40 — The acceptance anchor does not test the two claims that justify the architecture.** Per-VM processes are justified by tail-latency isolation and no-init-system by cross-OS parity, but the 4-VM/KVM anchor asserts only disk/egress/socket isolation, and the supervision mechanisms (lock, stale-socket recovery, reconcile reap, guest contract) are tested on neither macOS nor Windows. *Fix:* add a contention assertion and a VM-free worker-lifecycle test in the portable suite. → DC-M16, IR-19, CD-M16

**C41 — Unclean host shutdown is missing from the failure model.** Host reboot/power loss leaves the guest unflushed, no `last-exit` reason, and a dirty qcow2 overlay that may need `qemu-img check`; no repair path exists. *Fix:* add the failure mode, the recorded reason, and a `qemu-img check`/repair action in `doctor`. → DC-M9

**C42 — `rm -rf` on a running VM leaves an orphan reconcile cannot see.** Deleting the dir removes `meta.json`/pidfile; the live QEMU matches no VM dir, so reconcile has no branch for it — an invisible process holding RAM and an unlinked qcow2. *Fix:* add the "unmatched QEMU, no VM dir" branch (`foreign-qemu` report/kill), make `vb rm` refuse on a running VM unless `--force`. → DC-M10, ST-4

**C43 — Alternative C's rejection rationale contradicts the adopted contract.** C is rejected because "a supervisor crash is not user intent to stop", but the locked contract is that a worker crash *does* stop its VM. *Fix:* restate C's rejection as "no cross-OS primitive exists in Node; reconcile + guest-grace achieves the same reap with one mechanism, at the cost of laziness". → DC-M17

### Standards & documentation hygiene

**C44 — No consolidated `Risks & Mitigations` section.** Risks are scattered as asides with no register a reviewer can sign off (wedged-guest RAM leak, hand-deleted VM dir, overlay growth, no memory caps). *Fix:* add an H2 with failure mode → impact → mitigation → residual. → ST-2, DC-N10

**C45 — Alternations attribution violates the standard.** Six of thirteen alternatives cite "Rejected by author (2026-12-15)" with no resolvable link; process narration stands in for rationale. *Fix:* lead each rejection with the concrete trade-off; cite the `concepts_brief.md` section or PR; demote attribution to a footnote. → ST-8, ST-19, DC-N10

**C46 — Two load-bearing choices have no recorded alternative.** Directory-as-truth (vs a single mutable `registry.json`) and the control-plane transport (the obvious local HTTP/JSON endpoint per VM — which works identically on Windows and needs no `SO_PEERCRED` — is not considered). *Fix:* record and reject the competitors with reasons. → ST-9

**C47 — The `sun_path` budget is stated as 108; the binding constraint is 104 (macOS).** *Fix:* use 104, state per platform, add a longest-derived-path test. → DC-N1, ST-12, ZO-N5, comp#11

**C48 — VM `id` validation is unspecified** although the id is a path component under `vms/` and inside the socket path. *Fix:* specify charset (e.g. `[a-z0-9._-]{1,32}`), reject `.`/`..`/separators, account for it in the 104-byte budget. → DC-N2

**C49 — Daemon-era language survives the no-daemon decision**, leaving the reconcile trigger undefined ("startup reconcile" has no referent). *Fix:* rename to "worker"; state once, normatively, when reconcile runs (any client touching a VM dir + `vb doctor`). → ST-14, SY-N1, comp#14

**C50 — The client-contract list does not match its own usages.** `vm.list` is polled but not in the RPC surface; `vm.create`/`vm.rebuild` are written like RPCs though registry verbs are declared library operations. *Fix:* assign each to one owner (RPC vs library call). → ST-15, SY-N6, SY-N7, comp#5

**C51 — The verb × file matrix is not total and has misplaced cells.** `rebuild`'s host-workspace cell holds seed-regeneration text; no columns for `boot-generation` or `state/last-exit`. *Fix:* make the matrix total over the declared files; move the seed text to the `seed.img` column. → ST-18, SY-M10

**C52 — Present tense is used for both shipped behavior and target design** ("Legacy SLIRP is deleted entirely … now the only path" — false today). *Fix:* future/modal voice for target state, or a standing convention note. → SY-M20

**C53 — Several Problem-section claims overstate the evidence.** "Two app instances corrupt it" (the spike reproduced a lock *refusal*, not corruption); "silent fallback" (the fallback emits a console warning); the Problem either-or asserts two mutually exclusive current behaviors. *Fix:* CALIBRATE each to the reproduced/documented behavior and cite it. → SY-M4, SY-M5, SY-M6

**C54 — The persistence contract is stated absolutely in the headline but best-effort in the body.** "Nothing survives the worker dying" vs "resource hygiene, not a security boundary — a wedged guest is a RAM leak" and reconcile running only opportunistically. *Fix:* CALIBRATE line 13 to name the mechanism and its limit in one sentence. → SY-M2, SY-M18

**C55 — The Windows SAC release blocker is characterized as a dev-mode doc note.** RESULTS-windows F9: SAC blocks unsigned bundled QEMU **on launch** for end users; no per-app bypass. *Fix:* CALIBRATE to "SAC blocks unsigned bundled QEMU for end users; sign the staged tree or document a SAC-off requirement". → SY-M19

**C56 — "Read-only shadow viewing may be included if cheap" is an undecided maybe-feature inside locked v1 scope**, carried in three sections with no owner or criterion. *Fix:* decide (single attach; shadow viewing deferred to P4) or state the criterion and decider. → ST-21, SY-M22, ZO-N11

**C57 — The success measure was quietly downgraded from "capacity" to "isolation"** (re-scoped by Stage 8 as a locked-decision residue). *Fix:* state at least one measurable success criterion of the feature's own (e.g. an unattended sandbox survives N hours and M host-side client restarts). → IC-M1, ZO-M4

**C58 — P2 bundles three independent risk classes, breaking the per-stage rollback story**, and "any stage reverts independently" is false (reverting P1 after P2 resurrects network paths P2 no longer emits). *Fix:* split P2's risk classes; state the revert rule as reverse order with named coupling points. → IC-M2, ZO-N6, comp#13

**C59 — Idle reclamation silently vanished from the supervision contract** (Stage 8 withdrew the "false compromise" label but the gap stands). *Fix:* state whether idle reclamation is in scope or explicitly deferred. → ZO-M2 *(re-graded by S8)*

**C60 — Observability minimums are under-scoped.** The never-called `getStats()`, recorded boot milestones, an operation id threaded CLI→engine→log, and `chmodSocket`-failure-as-condition appear nowhere; `getStats()` counters are explicitly "not a complete resource-accounting guarantee". *Fix:* name the surface (log line / `vm.get` field / `vb ls`) and carry the caveat, or drop the clause. → ST-23, IC-N3, SY9-M23, CD-N8

**C61 — Config-surface deletions are not fully enumerated.** Strict-only makes UDP forwards unconditionally invalid; dropping `egress.listenPort` also removes `listenHost` and the documented debug listener; `egress.enforce`/`denylist` disposition is unstated. *Fix:* enumerate each knob's disposition and the `test:config` cases that must cover it. → ST-24, CD-M15

**C62 — The P0 "additive, behavior-preserving" label is false of its own contents.** Fail-closed config, the single-instance lock, and bind-failure-as-condition are deliberate behavior changes. *Fix:* relabel "additive plus three documented fail-closed behavior fixes" and align the rollback acceptance criterion. → SY9-M7, SY-M17, comp#19

**C63 — The `express` runtime dependency and worker entry resolution are unspecified.** Production worker must be `node dist/core/worker-main.js` (tsx is a devDependency); `vb` is an npm-local bin in a `private:true` package with no install story for the AI agents it targets. *Fix:* state the entry path and the `vb` install story. → CD-N7, CD-M19

---

## 🟢 Nits (grouped)

**C64 — Wording & claim-calibration.** Present-tense for target design; jargon/size words ("falsifiable", "SLAs", "thin", "honest", "loudly"); uncited capability claims ("already tested", "protocol parity", "no external users", "measured" for an observation); absolutes that overstate ("starve another VM's mux", "makes reclamation impossible", "verified against the pinned build" stated done-and-not-done). *Fix:* replace each with the concrete property or the verifiable basis. → SY-N2, SY-N3, SY-N4, SY-N13, SY-N15, SY-N16, SY-N19, SY-M20

**C65 — Dangling / unresolvable references.** Decision-ledger numbers, spike finding IDs (F1/F-M1/…/L3), `concepts_brief.md` path, and "by brainstorm review" are cited without a resolvable target. *Fix:* one preamble line mapping decision numbers to `concepts_brief.md`; cite the RESULTS file at first spike-ID use; give PR #8/#9 as links. → comp#15, ST-20, SY-N14, SY9-N2

**C66 — State/enum & matrix completeness.** `boot-generation` in the layout but no item writes it; overlay-create location undecided in one item and decided in another; `doctor` repair scope vague; "49 cells" vs a column-scoped test; component tree crams files onto one line; ragged ASCII diagram; invariants restated 3–4× with no normative home. *Fix:* make the matrix/tree total; name the single writer of each stored field; state each invariant once. → comp#17, comp#18, comp#22, IR-24, IR-31, SY9-N3, ST-17, ST-28, ZO-N1, DC-N4

**C67 — Wrong-path / wrong-file / wrong-mechanism nits.** `build-guest.sh` is under `sandbox/scripts/` not repo-root `scripts/`; `qemuImgPath()` needs the win32 `qemu-img.exe` candidate; guest systemd unit files should be named; the bind-failure path is `console.error` not `console.log`; spike L3 is misattributed to a port-bind; `10.0.2.2` sites are guest-side not `qemu.ts`; other dead v86-era `SandboxStatus` fields and the renderer `saveSnapshot` call site are unnamed. *Fix:* correct each path/file/mechanism. → IR-23, IR-26, IR-29, CD-N1, CD-N2, CD-N3, CD-N4, CD-N5, CD-N6, SY-N9, SY-N10, SY-N11

**C68 — Handshake / identity / reclaim residuals.** The handshake carries protocol+build version but not resource-bundle/QEMU-version identity (QEMU drift goes uncaught); seed staleness is invisible until `rebuild`; overlay compaction is deferred leaving only destructive reclaim (document a `qemu-img convert -c` recipe in `doctor`); worker self-stats (RSS/fd/streams) are absent so the overcommit warning is not actionable. *Fix:* add bundle identity to the handshake; add a seed-vs-user-data staleness flag; document the non-destructive reclaim recipe; add worker stats. → IC-N6, IC-N8, IC-N7, IC-N9

**C69 — CLI / UX nits.** `vb ssh` never says where the identity key comes from or which user it logs in as (and whether the baked debug key survives cloud-init); `vb rm`'s interactive confirmation is hostile to the stated primary user (AI agents) — needs a `--yes`/non-interactive path; `P4` is used as a label before it exists and `P4b` never appears; `vb stop --force` is introduced with no semantics. *Fix:* specify the ssh key/user, add non-interactive confirmation, define `--force`/`--yes`, fix the stage labels. → IR-30, S8-10, comp#12, comp#14, SY9-N8

**C70 — Doc-update scope.** Item 19/38 omit `HARDENING.md`, `mitm-plan.md`, and `PLAN.md`, which document the deleted SLIRP fallback / platform gate as shipped behavior; the socket-inversion change breaks `test:boot:strict`/`test:boot:strict:portable` SSH assertions that no item updates; P2 staging doesn't say how the in-process engine path and workers avoid colliding on the same base/workspace/locks until P3. *Fix:* add those files to the doc-update item; add the boot-test update to item 28/Verification Plan; state the P2 coexistence rule. → SY9-M9, SY9-M14, IR-33, CD-N6

**C71 — Misc residuals.** The QEMU process is unconfined (a deferred containment backstop) — state it as residual risk and note the worker as its natural home; relative backing paths need verification against pinned QEMU 11.1.4 (moving the state dir breaks overlays); roughly a third of the file is ticket-level while staging/rollback claims are made at that altitude; the Alternatives section omits an option the approved baseline actually weighed. *Fix:* add the residual-risk sentence; add the pinned-build verification note; raise the altitude of the staging/rollback section; record the omitted alternative. → DC-N9, DC-N8, S8-8, S8-9

**C72 — Other small residuals.** `config generation` drift reporting has no v1 action behind it (live reload is a Non-Goal); seven version/identity tokens while four contract inputs are still open, with the cost of freezing two durable contracts pre-1.0 never stated; v86-era runtime deps still declared in `package.json` (`wisp-js`, `blakejs`, `ws`) are never mentioned; `meta.json` "immutable identity" conflicts with verbs that write it; `vb` living in the Electron package means installing the CLI pulls Electron (dev-only until packaging exists); the shared MITM CA has no rotation/revocation story; `express`/worker-entry resolution (see C63). *Fix:* state each disposition or drop the token. → ZO-N2, ZO-N7, ZO-N8, comp#16, IC-N1, IC-N5, IC-N4, SY-N8

---

## Traceability Matrix

Every raw finding ID maps to exactly one consolidated item. Stage-8 re-grades are applied (see next section).

### Stage 5 — `zoom_out_report.md`

| Raw | → | Raw | → | Raw | → |
|---|---|---|---|---|---|
| ZO-B1 | C12 | ZO-M1 | C73 | ZO-M2 | C59 |
| ZO-M3 | C11 | ZO-M4 | C08/C57 | ZO-M5 | C73 |
| ZO-M6 | C19 | ZO-M7 | C17 | ZO-N1 | C66 |
| ZO-N2 | C72 | ZO-N3 | C24 | ZO-N4 | C21 |
| ZO-N5 | C47 | ZO-N6 | C58 | ZO-N7 | C72 |
| ZO-N8 | C72 | ZO-N9 | C03 | ZO-N10 | C30 |
| ZO-N11 | C56 | IC-B1 | C09 | IC-B2 | C15 |
| IC-B3 | C11 | IC-M1 | C57 | IC-M2 | C58 |
| IC-M3 | C32 | IC-M4 | C05 | IC-M5 | C12 |
| IC-M6 | C26 | IC-M7 | C25 | IC-M8 | C10 |
| IC-M9 | C28 | IC-M10 | C04 | IC-M11 | C73 |
| IC-M12 | C17 | IC-N1 | C72 | IC-N2 | C19 |
| IC-N3 | C60 | IC-N4 | C72 | IC-N5 | C72 |
| IC-N6 | C68 | IC-N7 | C68 | IC-N8 | C68 |
| IC-N9 | C60 | | | | |

### Stage 6 — `comprehension_report.md`

| Raw | → | Raw | → | Raw | → |
|---|---|---|---|---|---|
| comp#1 | C14 | comp#2 | C29 | comp#3 | C25 |
| comp#4 | C09 | comp#5 | C50 | comp#6 | C13 |
| comp#7 | C24 | comp#8 | C22 | comp#9 | C34 |
| comp#10 | C04 | comp#11 | C19/C47 | comp#12 | C69 |
| comp#13 | C58 | comp#14 | C49 | comp#15 | C65 |
| comp#16 | C72 | comp#17 | C66 | comp#18 | C66 |
| comp#19 | C62 | comp#20 | C21 | comp#21 | C08/C18 |
| comp#22 | C66 | | | | |

### Stage 7 — `critic_report.md`

| Raw | → | Raw | → | Raw | → |
|---|---|---|---|---|---|
| DC-B1 | C10 | DC-B2 | C03 | DC-B3 | C09 |
| DC-M1 | C15 | DC-M2 | C06 | DC-M3 | C35 |
| DC-M4 | C36/C22 | DC-M5 | C11 | DC-M6 | C19 |
| DC-M7 | C30 | DC-M8 | C16 | DC-M9 | C41 |
| DC-M10 | C42 | DC-M11 | C09 | DC-M12 | C12 |
| DC-M13 | C37 | DC-M14 | C38 | DC-M15 | C39 |
| DC-M16 | C40 | DC-M17 | C43 | DC-N1 | C47 |
| DC-N2 | C48 | DC-N3 | C13 | DC-N4 | C66 |
| DC-N5 | C28 | DC-N6 | C27 | DC-N7 | C08 |
| DC-N8 | C71 | DC-N9 | C71 | DC-N10 | C44/C45 |
| ST-1 | C13 | ST-2 | C44 | ST-3 | C11 |
| ST-4 | C42 | ST-5 | C25 | ST-6 | C13 |
| ST-7 | C32 | ST-8 | C45 | ST-9 | C46 |
| ST-10 | C16 | ST-11 | C38 | ST-12 | C47 |
| ST-13 | C17 | ST-14 | C49 | ST-15 | C50 |
| ST-16 | C51 | ST-17 | C66 | ST-18 | C51 |
| ST-19 | C45 | ST-20 | C65 | ST-21 | C56 |
| ST-22 | C64 | ST-23 | C60 | ST-24 | C61 |
| ST-25 | C30 | ST-26 | C22 | ST-27 | C66 |
| ST-28 | C66 | SY-B1 | C10 | SY-B2 | C33 |
| SY-M2 | C54 | SY-M3 | C03 | SY-M4 | C53 |
| SY-M5 | C53 | SY-M6 | C53 | SY-M7 | C17 |
| SY-M8 | C13 | SY-M9 | C13 | SY-M10 | C51 |
| SY-M11 | C09 | SY-M12 | C11 | SY-M13 | C35 |
| SY-M14 | C34 | SY-M15 | C37 | SY-M16 | C16 |
| SY-M17 | C62 | SY-M18 | C54 | SY-M19 | C55 |
| SY-M20 | C52 | SY-M21 | C19 | SY-M22 | C56 |
| SY-N1 | C49 | SY-N2 | C64 | SY-N3 | C64 |
| SY-N4 | C64 | SY-N5 | C27 | SY-N6 | C50 |
| SY-N7 | C50 | SY-N8 | C72 | SY-N9 | C67 |
| SY-N10 | C67 | SY-N11 | C67 | SY-N12 | C02 |
| SY-N13 | C64 | SY-N14 | C65 | SY-N15 | C64 |
| SY-N16 | C64 | SY-N17 | C30 | SY-N18 | C16 |
| SY-N19 | C64 | SY-N20 | C47 | SY-N21 | C66 |

### Stage 8 — `intermediate_zoom_out_report.md`

| Raw | → | Raw | → |
|---|---|---|---|
| S8-1 | C13 | S8-2 | C02 |
| S8-3 | C06 | S8-4 | C03 |
| S8-5 | C05 | S8-6 | C11/C20 |
| S8-7 | C08/C30 | S8-8 | C71 |
| S8-9 | C71 | S8-10 | C69 |

### Stage 9 — `implementation_readiness_report.md`

| Raw | → | Raw | → | Raw | → |
|---|---|---|---|---|---|
| IR-1 | C01 | IR-2 | C08 | IR-3 | C06 |
| IR-4 | C07 | IR-5 | C21/C22 | IR-6 | C04 |
| IR-7 | C73 | IR-8 | C73 | IR-9 | C30 |
| IR-10 | C29 | IR-11 | C20 | IR-12 | C13 |
| IR-13 | C32 | IR-14 | C27 | IR-15 | C10/C11 |
| IR-16 | C11 | IR-17 | C25 | IR-18 | C16 |
| IR-19 | C40 | IR-20 | C03 | IR-21 | C24 |
| IR-22 | C21 | IR-23 | C67 | IR-24 | C66 |
| IR-25 | C73 | IR-26 | C67 | IR-27 | C02 |
| IR-28 | C01 | IR-29 | C67 | IR-30 | C69 |
| IR-31 | C66 | IR-32 | C73 | IR-33 | C70 |
| SY9-B1 | C04 | SY9-B2 | C11 | SY9-B3 | C05 |
| SY9-M1 | C13 | SY9-M2 | C27 | SY9-M3 | C28 |
| SY9-M4 | C16 | SY9-M5 | C29 | SY9-M6 | C11 |
| SY9-M7 | C62 | SY9-M8 | C21 | SY9-M9 | C70 |
| SY9-M10 | C02 | SY9-M11 | C24 | SY9-M12 | C25 |
| SY9-M13 | C26 | SY9-M14 | C70 | SY9-M15 | C30 |
| SY9-M16 | C03 | SY9-M17 | C08 | SY9-M18 | C22 |
| SY9-M19 | C21 | SY9-M20 | C23 | SY9-M21 | C31 |
| SY9-M22 | C35 | SY9-M23 | C60 | SY9-N1 | C72 |
| SY9-N2 | C65 | SY9-N3 | C66 | SY9-N4 | C64 |
| SY9-N5 | C64 | SY9-N6 | C64 | SY9-N7 | C24 |
| SY9-N8 | C69 | SY9-N9 | C19 | SY9-N10 | C20 |
| SY9-N11 | C69 | SY9-N12 | C08 | SY9-N13 | C73 |
| CD-B1 | C03 | CD-B2 | C02 | CD-B3 | C01 |
| CD-M1 | C06 | CD-M2 | C31 | CD-M3 | C29 |
| CD-M4 | C05 | CD-M5 | C33 | CD-M6 | C21 |
| CD-M7 | C22 | CD-M7b | C21 | CD-M8 | C21 |
| CD-M9 | C73 | CD-M10 | C04 | CD-M11 | C16/C15 |
| CD-M12 | C11 | CD-M13 | C34 | CD-M14 | C24 |
| CD-M15 | C61 | CD-M16 | C40 | CD-M17 | C21 |
| CD-M18 | C32 | CD-M19 | C36 | CD-N1 | C67 |
| CD-N2 | C67 | CD-N3 | C66 | CD-N4 | C67 |
| CD-N5 | C67 | CD-N6 | C70 | CD-N7 | C63 |
| CD-N8 | C60 | CD-N9 | C24 | | |

**C73 — Late-stage readiness residuals (catch-all).** Items surfaced by Stage 9 that need a decision but fold into no earlier theme: the socket-inversion silently kills host-visible forwarded ports and its security rationale is a category slip (ZO-M1); the new stop sequence duplicates an existing tested coordinator that the same phase moves into `core/` (ZO-M5); per-VM workers are justified by a fixable defect and their cost is unpriced (IC-M11); "VM conditions"/structured-error surfacing is undefined (IR-7); the config validator (schema vs hand-rolled) is unspecified and collides with dropping `listenPort` (IR-8, CD-M9); item 18 mixes P1/P2 work (IR-25); the fail-closed config error has no user-facing path in P0 (IR-32); the free-disk/`workspaceDir` gate needs a non-interactive mode (SY9-N13); the doc-update item's scope (SY9-M9). *Fix:* each needs a one-line decision recorded in the DetailedRange. → ZO-M1, ZO-M5, IC-M11, IR-7, IR-8, IR-25, IR-32, CD-M9, SY9-N13

---

## Stage 8 severity re-grades applied

Stage 8 (intermediate zoom-out) re-examined Stage 5 findings against the full document and re-graded several. This consolidated report uses the **post-Stage-8** severities:

- **ZO-N9 → Major (C03).** The guest tunnel-loss detection imprecision was upgraded by S8-4: it is not a wording nit but a load-bearing mechanism that does not exist (the power-off action is net-new guest code fighting `Restart=always`).
- **ZO-M2 "false compromise" label withdrawn (C59).** S8 withdrew the "false compromise" framing for idle reclamation, but the underlying gap (idle reclamation silently absent from the supervision contract) stands as a Major.
- **IC-B1 headline downgraded; two halves stand (C09).** S8 downgraded the "reconcile can kill a healthy VM" headline as stated, but the two concrete halves — reconcile is unlocked, and the boot-in-progress reap race — stand and are carried in C09.
- **ZO-M4 / IC-M1 re-scoped as locked-decision residues (C08, C57).** The cloud-init cost/mechanism critique and the capacity→isolation success-measure critique were re-scoped: they target decisions the human locked in `concepts_brief.md`, so they are recorded as residues (the decision stands; the *unpriced cost* and *missing measurable criterion* are what remain actionable).
- **ZO-M5 reuse advice corrected (C73).** S8 corrected the "reuse the existing coordinator" advice: the coordinator moves into `core/` in the same phase, so the reuse note is retained but reframed.
- **ZO-M4/IC-M1, ZO-M5** are otherwise carried unchanged.

---

## Recommended resolution order

1. **Resolve the 15 Blockers (C01–C15) first** — they are gates: C01/C02 block P1 from compiling and being verified; C03/C05/C12 are data-loss and net-new-guest-code correctness; C04/C09 are the lock/crash-correctness core; C06/C07/C08/C11 are undefined contracts the implementer cannot invent; C10/C13/C14/C15 are false-or-contradictory claims that would ship as-is.
2. **Then the Majors that gate testability** — C21/C22/C23 (CI/scripts/pins), C16/C17 (admission + acceptance anchors), C40 (the anchor must test the claims).
3. **Then the contract-completeness Majors** — C24–C43.
4. **Then standards/hygiene Majors and all Nits** — C44–C73, batched.

A practical next step is to run **egm-resolve** on the DetailedRange (Stage 9 findings) to classify each as PROPOSE FIX / CONTEST / ESCALATE / DECLINE and apply approved edits, since the Blockers cluster tightly and most have a concrete named fix.

