# Stage 9 — Implementation Readiness Test

- **Target:** `docs/designs/engine-decoupling-multi-vm.md`, DetailedRange (lines 399–612)
- **Reviewers:** `egm-implementation-readiness` (standard: `implementation-readiness-standard`), `egm-codebase-details` (standard: `implementation-readiness-standard`), `egm-style` (no standard)
- **GoldfishContext:** the 12 approved baseline files (all read in full by each reviewer)
- **Mode:** uninterrupted single-pass (Preset 1)

Finding IDs prefixed per reviewer: `IR-*` (implementation readiness, sequential 1–33), `CD-*` (codebase details), `SY9-*` (style).

**Aggregate:** 10 Blockers, 61 Majors, 33 Nits across the three reviewers (per reviewer: `egm-implementation-readiness` 4/18/11; `egm-style` 3/23/13; `egm-codebase-details` 3/20/9, where the 20 majors are M1–M19 plus M7b). All three independently conclude that the DetailedRange, as written, cannot be implemented without the implementer inventing decisions the plan is supposed to make. The heaviest convergences (detailed in the consolidated report): the P1 "pure `git mv`" commit cannot compile (IR-1, CD-B3); the guest "sustained PING failure" detector does not exist (CD-B1, SY9-M16, Stage 8 S8-4); the boundary test passes while `core/` transitively imports Electron (CD-B2, SY9-M10, IR-27, Stage 8 S8-2); the worker's runtime environment is undefined (IR-3, CD-M1, DC-M2); the qcow2 write lock cannot be held by the app (SY9-B1, CD-M10, IR-6); the shutdown flush inherits the host-wins sync preference and can discard the edits it exists to save (SY9-B3, CD-M4); and the refusal contract has no exit-code table (IR-4).

---

## Reviewer 1 — egm-implementation-readiness (implementation-readiness standard)

**Verdict:** the plan does not pass the Implementation Readiness standard — four blockers and a large set of decisions still delegated to the implementer. Findings target the DetailedRange (lines 399–612).

### Blockers

**IR-1 — Item 8 (lines 442–445) + Verification Plan (line 603): the "pure `git mv`" commit cannot compile.**
`src/main/qemu.ts:6` imports `qemuBinaryPath, firmwareDir, allocSerialTransport, …` from `./asset-paths`, and `src/main/mux-channel.ts:26` imports `VmTransport` from `./asset-paths`. Item 10 (line 452) explicitly keeps `asset-paths.ts` in `src/main/` as the Electron-side module. Moving `qemu.ts`, `vm-manager.ts`, `mux-channel.ts` (all in item 8's list) into `src/core/` with "no content edits" breaks every one of those imports, so `tsc -p .` fails at the end of the P1 rename commit — which violates the standard's "each phase leaves the codebase buildable" rule and the plan's own "rename-only diff in the first commit" check. Compounding it: `asset-paths.ts:1` does `import { app } from "electron"`, so the moved core files still depend on Electron transitively while item 17's boundary test (line 490, "fail if any imports `electron`") passes. *Fix:* state the exact import edits (or move the `VmTransport` type / a core-owned transport factory into `core/`), and make the boundary test transitive.

**IR-2 — Items 22, 27, 29 (lines 517, 542, 552) depend on an explicitly unresolved design decision.**
The document's Open Questions (line 58) leave cloud-init seed delivery undecided (vfat `CIDATA` disk vs `ds=nocloud;` seedfrom on the kernel cmdline), and line 59 defers the boot-time measurement that is supposed to decide it. Yet item 22 must "write cloud-init seed", item 27 must do "cloud-init seed attachment", and item 29 must install cloud-init — three P2 items that cannot be written without making that choice. No item owns the measurement or the decision. Same class of gap for the balloon floor default (line 61): it is an open question needing "a number", no item owns it, and item 11's `HostConfig` field list (line 260) omits any balloon key.

**IR-3 — Items 9, 20, 24, 28: the worker's runtime environment is undefined, and cross-OS parity is a locked decision.**
Workers run under "pinned system Node LTS" (line 159), but the plan never states: (a) which binary and entry file the client spawns (`dist/core/worker-main.js`? resolved from where?); (b) how a plain-Node worker resolves resources — item 9 (line 449) says resolve "via `process.resourcesPath` in production", which is an Electron global and is `undefined` under system Node, so the worker cannot locate QEMU, firmware, images, or `qemu-img`; (c) what `XDG_RUNTIME_DIR` resolves to on macOS and Windows, where the OS does not set it; (d) what `worker.sock` / `ssh.sock` are on Windows (AF_UNIX vs `\\.\pipe\`). Every one of these is an architectural choice the implementer would otherwise have to invent.

**IR-4 — Items 35 and 37 (lines 584, 594): the refusal contract is required by tests but never defined.**
Item 35 says "Exit codes and messages are the refusal contract"; item 37 requires asserting "base mismatch exit code" and "nested-workspace rejection". No exit-code table exists anywhere in the document, so the test cannot be written. Undefined in the same item: the `--egress` value grammar (`allowlist:host1,host2`? a file path?), whether `--user-data` takes a path or inline YAML, the name of the refuse-boot override flag that CUJ 4 promises to print, and how `vb` is invoked at all — a `bin` entry in a `"private": true` package that is never published or packaged (packaging is a non-goal) gives no PATH story for the AI agents the CLI exists for.

### Majors

**IR-5 — Items 1–2 (lines 408, 413) + Verification Plan (line 604): the CI/umbrella spec is not executable.**
The Node pin is unnamed ("Node LTS"); the plan's own rationale says Node 26 + npm 11 break the electron install, so the pin must be a specific version (the spike's Linux leg used v24.13.1) and the `engines` enforcement semantics stated. The umbrella `test` script includes `test:shutdown`, which runs `npm run build && electron test/shutdown.electron.js` — it needs a working electron install (the thing the pin exists to protect) and a display session (`DISPLAY`/Xvfb per `docs/qemu.md`), neither of which item 2 mentions. Also `test:config` (cited in item 1 and line 604) does not exist in `sandbox/package.json` — config tests run inside `test:unit` — and no item creates it. Finally, `test:unit` is a hardcoded `&&` chain of filenames; no item updates it to include the new P1/P2 test files (boundary, state, registry, reconcile), so the tests the plan promises would never run.

**IR-6 — Item 4(b) (line 423): "holding the `root.qcow2` write lock as the cross-process guarantee" names no mechanism.**
Node has no portable qcow2 write-lock primitive, and the design elsewhere rejects `flock` because it does not exist on Windows (line 156). Decide and record: QEMU's own `lock=on` blockdev option, an `O_EXCL` lockfile, or extending the socket-bind lock back to today's single-VM app.

**IR-7 — Items 4(c) and 5 (lines 423, 428): "VM conditions" / "structured error surfaced to the VM status/IPC" is undefined.**
Today `IPC.onStatus` carries `{phase, bootMs, accel, error}` (`src/shared/ipc.ts:2-24`) and `startTcpPortForwards` swallows bind errors at `src/main/port-forwards.ts:45` and is called fire-and-forget after `vm.start()` (`main.ts:404`). Specify the error type/interface, the IPC channel and payload field, and where the bind is awaited so a failure is observable before the VM reports ready.

**IR-8 — Item 3 (line 418) + Verification Plan (line 604): "schema-invalid" and "unknown keys" imply a schema and a validator that are not specified.**
No validation dependency exists in `package.json`; choosing one (or hand-rolling) is a dependency decision the plan must make. It also collides with item 11 dropping `egress.listenPort`: if unknown keys are fatal, existing configs that still set `listenPort` abort the boot. State the deprecation rule (accept-and-warn vs reject) and name the validator.

**IR-9 — Item 22 (line 517): base-image identity is under-specified exactly where the risk lives.**
Unspecified: which files the digest covers (root only, or kernel/initramfs/workspace too), where the digest is cached so boot verification stays cheap (the concepts brief explicitly forbids a 25 GiB rehash per VM per boot), the manifest's exact filename and JSON shape (and its name collision with the QEMU build's existing `MANIFEST.json`), and which verb performs the bundle→`bases/<sha256>/` import. The dev workflow is unaddressed: all three spike legs build images into `sandbox/images/` with no bundle, so `vb create` has no defined base source in dev.

**IR-10 — Items 22 and 31 (lines 517, 521, 562): the workspace disk's cross-platform creation has no named primitive.**
"format workspace disk" and "repopulate from host dir (sparse-preserving)" imply a host-side ext4 writer. `mkfs.ext4 -d` does not exist on macOS or Windows hosts (the current build does it inside Docker; the guest formats `/dev/vdb` on first boot when `blkid` finds nothing). Either state "host creates an empty sparse qcow2, guest formats, unison populates" or name the tool and its Windows story.

**IR-11 — Items 20, 22, 27 (lines 507, 517, 542): the reconcile pass and the identity nonce have no cross-platform mechanism.**
"Enumerate live QEMU processes, nonce-match against VM dirs" names no per-OS enumeration or argv/env read path (Linux `/proc/<pid>/cmdline`+`environ`, macOS `ps -eww -o args=`, Windows Toolhelp32/WMI). "Nonce into QEMU argv/env" does not say which carrier, and putting it on the command line runs against the repo's standing rule that secrets never appear in `ps` (`docs/qemu.md` fw_cfg rationale) — the plan should say why a nonce is safe there, or use a per-VM lockfile that QEMU's own open handle identifies.

**IR-12 — Item 23 (line 522) contradicts the state table (lines 200–207).**
`running` is derived from "worker alive + QEMU alive + mux HELLO recorded", but item 23's declared inputs are (worker pid liveness, nonce-matched QEMU liveness, socket reachability, last-exit file). HELLO is not derivable from those, and "state is never stored" forbids recording it. Define the exact input struct (including whether the worker's `vm.get` RPC output is an input) or add "HELLO observed" to the worker's status RPC.

**IR-13 — Item 21 (line 512): `vm-instance.ts`'s relationship to existing lifecycle owners is undefined.**
Wrap, rename, or replace `VmManager`/`QemuProcess`? Does the worker reuse `shutdown.ts`'s `ShutdownCoordinator` for its "own teardown chain", and what do today's stage deadlines (31 s VM-stop stage, `main.ts:437`) become under a 120 s stop grace? Also neither `vm-instance.ts` nor `arbitration.ts` (item 25) appears in the component-split tree (lines 108–123), so the two "file boundary" sources disagree.

**IR-14 — Items 20, 24, 26 (lines 507, 527, 537): the mux-framed RPC is not a specified protocol.**
`MuxChannel.attachSocket()` exists (`mux-channel.ts:333`), but the plan never defines: which side plays the mux "host" role (that role owns PING/PONG and drops the channel after 30 s without PONG — an idle CLI client would be timed out), the `OPEN` target namespace for RPCs (today's targets are `proxy`, `share`, `tproxy:<h>:<p>`, `fwd:<port>`), which frame carries the JSON request/response and how correlation works, and how the `hello` RPC relates to the mux `HELLO` frame, which already carries a version string. `attachSocket` also throws if a channel is already attached — one socket per channel instance.

**IR-15 — Item 28 (line 547) + the "no TCP listener in strict mode" claim: false on Windows as written.**
QEMU chardev transports are loopback TCP on Windows by design (`asset-paths.ts:102-159`; RESULTS-windows §2 "Chardev transports used loopback TCP (by design)"), so the worker does bind TCP listeners there. The plan needs a Windows transport story. Also undefined: the socket filename for non-SSH forwards (`ssh.sock` etc. — `fwd:3000` → what path?), and the runtime-dir path must fit macOS's 104-byte `sun_path` (F-M1) while the document cites 108 (Linux's limit).

**IR-16 — The `SO_PEERCRED` requirement has no owning item and no portable mechanism.**
The design's Security NFR (line 361) requires an `SO_PEERCRED` uid check on accept; no DetailedRange item (20, 24) mentions it, and Node exposes no portable `SO_PEERCRED`/`LOCAL_PEERCRED` API (Linux `getsockopt`, macOS `LOCAL_PEERCRED`, Windows none) — implementing it means a native addon, which is itself a dependency decision. Decide and record (e.g., "0700 runtime dir + same-uid OS permissions are the boundary; no peer-cred check in v1").

**IR-17 — Per-VM log paths and the shared MITM CA location are undefined.**
Item 24 (line 527) says "stdio to per-VM log files" and the verb matrix has a `logs` column ("dir created"), but the state-dir tree (lines 172–192) contains no logs directory; item 14 (line 475) needs a concrete per-VM proxy log path; and `HostConfig`'s "MITM CA dir" (item 11, line 260) has no default location in the new layout (today it is `userData/mitm-ca`). Name the exact paths so the write allowlist can include them.

**IR-18 — Item 25 (line 532): the arbitration checks are not computable as written.**
The free-disk check "against root+workspace virtual sizes" would refuse almost every laptop — the brief's own words are that 25 GiB virtual root + 10 GiB workspace per VM are sparse. Specify the formula (actual overlay size vs a virtual cap, headroom factor, per-VM vs aggregate across running VMs). The `workspaceDir` gate is stated as an either/or ("allowlist/confirmation") — pick one, name the config key, and define non-interactive behavior (`--yes`?) since AI agents are the primary callers.

**IR-19 — Item 34 (line 577): P2's acceptance anchor is not falsifiable as specified.**
"VM A cannot reach VM B's proxy/share" cannot fail from inside a strict guest: there is no NIC and the peer proxy is a host-loopback/Unix-socket endpoint the guest cannot address at all. "No shared listeners" has no stated probe. Rewrite as host-side assertions (distinct bound socket paths and owning pids per VM; a mux stream opened on VM A's channel cannot be routed to VM B's server objects) so the test can actually fail.

**IR-20 — Items 27 and 30 (lines 542, 557): the guest tunnel-loss contract's parameters are unnamed.**
Which fw_cfg entry name or kernel-cmdline key carries the action, the grace-window default duration, and the "sustained PING failure" threshold (today the guest detects host death via write failures; the host pings every 10 s with a 30 s PONG timeout). `guest-mux/src/main.rs` cannot be written from this text.

**IR-21 — Items 7 and 8 (lines 435–445): `logger.ts` lands in the wrong layer and its migration is unowned.**
Item 7 creates `sandbox/src/main/logger.ts`; the architecture tree puts `logger.ts` under `core/`; item 8's move list omits it — so after P1 the worker's logger lives in the Electron layer. And "the existing fixed-prefix logs migrate onto it in P1" is work with no item and no file list.

**IR-22 — Item 6 (line 433): wrong file named for spike F1.**
The hardcoded `/tmp` is at `sandbox/test/egress-proxy.unit.ts:239` (RESULTS-windows F1), not `sandbox/test/egress-proxy.integration.ts`, which is what the item lists. A Phase-5 write allowlist built from this list would block the actual fix.

### Nits

**IR-23 — Item 29 (line 549): wrong path.** The file is `sandbox/scripts/build-guest.sh`; repo-root `scripts/` holds only `build-qemu.sh`, `build-qemu.ps1`, `qemu.version`, `qemu.sha256`. The section header declares paths repo-root-relative, so this is a real allowlist error.

**IR-24 — Item 13 (line 470):** "overlay create lives here or in registry" is an explicit unmade placement choice; item 22 already puts it in the registry — say so.

**IR-25 — Item 18 (line 495):** mixes P1 and P2 work ("add cases … once P2 lands"); split it so P1's verification is well-defined.

**IR-26 — Item 15 (line 477):** "guest systemd units (Modify)" should name the files: `sandbox/guest/etc/systemd/system/{mount-share,workspace-sync,valencebox-mux}.service`.

**IR-27 — Item 17 (line 490):** the boundary test should also reject any `src/core/**` import of `src/main/**` and cover `require("electron")`, not just `import` — otherwise it passes while the core transitively depends on Electron (see IR-1).

**IR-28 — Verification Plan (line 603):** "P1 proves `git mv` purity" — say how (manual review vs a CI `git diff --find-renames --name-status` assertion).

**IR-29 — Item 9 (line 449):** `qemuImgPath()` must handle the win32 `qemu-img.exe` candidate the way `asset-paths.ts:36-39` does for the system binaries.

**IR-30 — Item 35 (line 584):** `vb ssh` never says where the identity key comes from (today `sandbox/images/vm-debug` with `-o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null` per CONFIG.md) or which user it logs in as; item 29's cloud-init install also doesn't say whether the baked debug key survives.

**IR-31 — Verification Plan (line 606) vs item 32 (line 567):** "every verb × file cell asserted" (49 cells) vs a test scoped to the never-deleted column; align the two.

**IR-32 — Item 3 (line 418):** doesn't say how a fail-closed config error reaches the user in P0; `main.ts:131-137` currently swallows early load failures entirely.

**IR-33 — P2 staging:** the plan doesn't state that during P2 the Electron app keeps the in-process engine path while workers exist alongside it, or how the two avoid colliding on the same base image/workspace/locks until P3 repoints the app.

---

## Reviewer 2 — egm-style (no standard; clarity, precision, claim calibration)

**Summary:** 3 Blockers, 23 Majors, 13 Nits. The Blockers are all cases where an implementer following the text literally produces the wrong behavior: an unholdable lock (SY9-B1), a POSIX-only client contract on a three-platform design (SY9-B2), and a shutdown flush whose sync preference can discard the edits it exists to save (SY9-B3). The dominant Major pattern is claims about existing or tested behavior that outrun the supplied evidence — "verified on all three platforms" (SY9-M6), "the detection exists" (SY9-M16), "undocumented in-repo" (SY9-M18) — and decisions the DetailedRange leaves open that its own items depend on: seed delivery (SY9-M17), overlay-create ownership (SY9-N3), disk-check numbers (SY9-M4), workspace-disk mechanism (SY9-M5), and mux role mapping (SY9-M2).

### Blockers

**SY9-B1 — Item 4(b), line 423: the single-instance lock mechanism defeats itself.**
QEMU takes the qcow2 write lock when it opens the image read-write — that is exactly the failure recorded in `RESULTS-linux.md` L3 ("both use `sandbox/images/root.qcow2` and QEMU's qcow2 write lock makes the app VM die at startup with `Failed to get "write" lock`"). The Electron app cannot *hold* that lock and also boot QEMU on the same image; the two are mutually exclusive. If the intent is "probe-and-release before spawn," that is a TOCTOU — the same pattern the document rejects for `getRandomFreePort()` (line 317). Separately, `requestSingleInstanceLock` only guards Electron-vs-Electron; it does not cover the app-vs-boot-test race L3 actually describes, and it disappears as VM control leaves the main process in P3. *Action: name a lock that is held for the VM's lifetime by whoever owns the image, or state the residual race window explicitly.*

**SY9-B2 — Items 9, 20, 28, 35 (lines 450, 507, 547, 584): the client-facing contract is Linux-shaped on a design whose premise is three-platform parity.**
Every client primitive in the DetailedRange is a POSIX Unix socket under `$XDG_RUNTIME_DIR` with `0700` modes: `worker.sock` as the lock (item 20), per-forward `ssh.sock` (item 28), `nc -U` as the ssh `ProxyCommand` (item 35). None exists as described on Windows; `$XDG_RUNTIME_DIR` is not a macOS convention either. The document is Windows-aware elsewhere ("No `flock` (which does not exist on Windows)," line 156), so this is an omission, not a decision. Required to implement and currently absent: (a) per-platform runtime dir for macOS and Windows; (b) socket type on Windows (named pipe vs `AF_UNIX`) and whether the 108-byte `sun_path` budget (line 188) binds on all three; (c) whether `nc -U` exists in the Windows OpenSSH the spike used (`OpenSSH_for_Windows_9.5p2`); (d) what `0700` and the security section's `SO_PEERCRED` uid check become on Windows. Alternative B (line 288) rejects init-system supervision because "supervision must be one mechanism that behaves identically on Linux, macOS, and Windows" — the socket layer needs that sentence written down.

**SY9-B3 — Item 31, line 562: the shutdown flush does not reverse the documented sync preference.**
The running sync is `unison -batch -auto -prefer /host-workspace -repeat 2`, "host wins conflicts" (`sandbox/docs/qemu.md`, Phase 4), and `HARDENING.md` states that `-prefer /host-workspace` does not prove "preservation of unsynced guest edits." A final push inheriting that preference resolves a guest-edit-vs-host-file conflict in favor of the host — the opposite of a flush, and precisely the loss CUJ 3 promises to prevent. Item 31 says only "final unison push on poweroff, ordered before network teardown." Missing: the `-force`/`-prefer` direction for the flush; how the long-running `workspace-sync.service` unison is stopped first (two unison processes on one tree is the hazard named in Problem 2); and what happens when the flush itself overruns the 120 s grace. This is the plan's only data-loss-sensitive guest component and it is one line long.

### Majors

**SY9-M1 — Item 23, line 522: the state machine's declared inputs cannot produce two of its six states.**
Item 23 lists inputs as "worker pid liveness, nonce-matched QEMU liveness, socket reachability, last-exit file." The Technical Plan table (lines 200–207) derives `starting` from "no mux HELLO yet" and `stopping` from "stop in progress" — both known only inside the worker. Either `vb ls` RPCs every live worker (contradicting item 22's `list` = "enumerate + probe sockets + derive state"), or those two states are unobservable from clients. Align the input list with the table and say which inputs are client-side probes and which come from `vm.get`.

**SY9-M2 — Item 26, line 537: reusing `MuxChannel` leaves the role mapping undefined.**
`mux-protocol.md` fixes roles: host allocates odd stream ids, guest even; `HELLO` is guest→host and a second HELLO makes the host destroy all streams; the host pings every 10 s and drops the channel at 30 s; no OPEN before first HELLO. Item 26 says only "Expose `attachSocket()` as the transport … no new handshake." An implementer must decide whether the `vb`/Electron client is "host" or "guest" for id allocation, whether it sends HELLO, and whether the 10 s/30 s timers apply to a local control connection. Also "no new handshake" reads as a contradiction of the mandatory `PROTOCOL_VERSION` `hello` in items 20 and 24. **CALIBRATE**: "no new *framing* handshake; the version check is an RPC-level `hello`."

**SY9-M3 — Items 20/24, lines 507 and 527: a version-mismatched worker cannot be stopped through the interface that refuses it.**
Mismatch is "a hard error telling the user to restart that VM," but the only way to stop a VM is `vm.stop` on that worker's socket, which the client refuses to speak to. Either permit a minimal pre-handshake `hello`+`stop`, or the message must tell the user to kill the pid. Name the escape hatch in item 20's RPC surface.

**SY9-M4 — Item 25, line 532: the free-disk check is unusable as written, and the confirmation gate sits where it cannot prompt.**
"free-disk check against root+workspace virtual sizes" contradicts the document's own numbers (25 GiB virtual root + 10 GiB workspace per VM, both sparse): four VMs demand ~140 GiB free and every laptop boot refuses. The brief asked for "named numbers"; none appear. State the rule with a number (e.g. free ≥ allocated + a named per-VM growth reserve). Second, a detached worker with stdio redirected to log files (item 24) cannot present a confirmation; the `workspaceDir` allowlist/confirmation gate must be client-side in `vb create`/`vb start`. Split the item into client-side vs worker-side checks.

**SY9-M5 — Item 22, line 517: workspace-disk creation and repopulation have no mechanism.**
(a) "format workspace disk" duplicates the guest's documented behavior — `mount-share.sh` formats `/dev/vdb` "only when `blkid` finds no filesystem" (`HARDENING.md`); say which owns it. (b) "recreate … workspace disk from host dir" names no mechanism; writing files into an offline ext4 qcow2 needs loop-mount/`guestmount`/`virt-copy-in` (root, which Alternative A at line 281 rules out), or it is unnecessary because the host directory is canonical and unison populates `/workspace` on boot. Pick one. (c) "sparse-preserving" is undefined — sparse qcow2 allocation or sparse file contents? As written it carries no testable meaning.

**SY9-M6 — Items 12/13, lines 465 and 470: the platform claim outruns the evidence for a combination that loses its fallback in the same stage.**
Rationale reads "strict is verified on all three platforms (PR #9); the gate is a verification artifact." The spike verified Linux KVM/microvm, Linux pc/TCG, macOS **aarch64/HVF**, and Windows **WHPX/microvm**. It did not verify macOS x86-64 under TCG — `HANDOVER.md` §5.4 lists it as a known trap and `qemu.md` records that macOS x86-64 auto mode maps bare `tcg` to `microvm`, "a current mapping gap, not a verified boot path." Items 12 and 13 delete both the platform gate and the SLIRP fallback, so that combination ships strict-only with no fallback and no fix item. **CALIBRATE** the claim to the verified accelerator/arch combinations, and add an item to fix the macOS x86-64 TCG machine mapping or state the supported-combination matrix in item 19's docs update.

**SY9-M7 — Line 403 vs items 3, 4, 5: the stage label contradicts its own contents.**
"P0 — Safety net (additive, behavior-preserving)" contains a fail-closed config loader that makes previously-bootable configs refuse to start (item 3), a single-instance lock that makes a second app instance refuse (item 4), and a new error surface that changes VM status reporting (item 5). These are deliberate behavior changes. **CALIBRATE** the header to "additive plus three documented fail-closed behavior fixes," or move the fixes to their own stage; as written the label is the wrong acceptance criterion for the stage's own rollback story (line 376, "`git revert` per stage").

**SY9-M8 — Item 6, line 433: the F1 fix names the wrong file.**
`RESULTS-windows.md` F1 is explicit: "`test/egress-proxy.unit.ts:239` writes the fromFile secret fixture to `/tmp/test-secret-…`." Item 6 lists `sandbox/test/egress-proxy.integration.ts` and says "replace the hardcoded `/tmp` in the egress test." An implementer following the item patches the integration test and leaves the actual failure in place. Correct the file list to `egress-proxy.unit.ts`.

**SY9-M9 — Item 19, line 497: the doc-update item omits two files whose content the same stage invalidates.**
Its own rationale is "docs currently describe the deleted fallback as shipped behavior." That rationale applies equally to `sandbox/HARDENING.md` (legacy `0.0.0.0` bind as current behavior, "Legacy SLIRP mode … is NOT egress enforcement," the silent-config-fallback implications) and `sandbox/docs/mitm-plan.md` (legacy mode described as current, `listenHost` default `0.0.0.0`, "the loader silently falls back to empty configuration"). Neither appears in item 19 or item 38, so after P1 and P3 both files still document deleted behavior as shipped. Add them, and enumerate the specific rows that change in `CONFIG.md` (the `enforce` section, the `listenPort`/`listenHost` rows, "UDP forwards keep working only in legacy mode," and the "loader silently falls back" callout at lines 11–16).

**SY9-M10 — Item 17, line 490: the boundary test cannot catch the failure mode the stage creates.**
"Walk every `.ts` file under `src/core/` and fail if any imports `electron`" catches direct static imports only. It misses `require("electron")`, dynamic `import()`, and — the realistic case here — a core file importing a `src/main/` module that imports `electron`. Item 7 creates exactly that hazard by putting `logger.ts` in `src/main/` while the architecture tree (line 115) lists `logger.ts` under `core/`, and item 8's move list (line 445) omits it. Add a second assertion: no file under `core/` may import from `src/main/`. Without it the stated goal "this test *is* the single-package boundary" is not delivered by the test as specified.

**SY9-M11 — Item 7 vs line 115 vs item 8: the logger's home is stated three different ways.**
Item 7 creates `sandbox/src/main/logger.ts`; the component split lists `core/logger.ts`; item 8's `git mv` list does not include it. Also unspecified: where the `[vm:<id>]` id comes from in P0, when only one VM exists. Resolve to one location and state the P0 id source (or make the tag optional until P2).

**SY9-M12 — Items 14, 24, 38: per-VM log paths are load-bearing and never defined.**
The verb matrix has a `logs` column ("dir created," "append"), item 14 introduces "per-VM proxy log file path," item 24 sends worker stdio "to per-VM log files," item 34 asserts "per-VM logs attributable," and item 38 promises to document the state dir layout — yet the state-dir tree (lines 172–192) contains no log path, no MITM CA path, and no per-VM token file. Since that layout is declared the durable, `schemaVersion`'d contract for a future Rust/Go rewrite (line 273), the omission is a contract gap, not a detail. Add the log/CA/token paths to the layout and name them in item 14.

**SY9-M13 — Item 11 (line 460) and item 22 (line 517): resolved secrets are persisted to `meta.json`.**
`VmSpec` holds "egress policy + secrets" and is "stored in `meta.json`," which item 22 writes at create. That permanently writes plaintext credentials into the VM directory — while the security section's credential-hygiene bullet is about *clearing* leftover credential files after a crash, and line 180 defines `meta.json` as "immutable identity." Either store references (`fromEnv`/`fromFile` specifiers, resolved at boot as today) or state the on-disk credential exposure and its mitigation. As written, two items in the same stage work against each other.

**SY9-M14 — Item 28, line 547: socket inversion breaks existing tests that no item updates.**
`test:boot:strict` and `test:boot:strict:portable` both assert "SSH debug access over host-initiated mux forward" with a real `ssh` client against a host TCP port (`HANDOVER.md` §3 item 8; `RESULTS-*.md` matrices). Item 28 removes host TCP listeners in strict mode. The Verification Plan (line 607) updates those suites "for strict-only, no SLIRP cases" but not for the inversion, and item 6 touches the portable test only for P0 spike fixes. Add the update to item 28 or the Verification Plan, or the strict gate goes red in P2 with no owner.

**SY9-M15 — Item 29, line 552: a build-pipeline deliverable with no pipeline.**
"Emit a base-image manifest (version + sha256 digest) next to the image" is required by item 22's refuse-boot check, but: `build-guest.sh` is a declared Non-Goal on Windows (line 48) and carries F2/F3 gaps; item 2's CI explicitly excludes VM-dependent work and builds no images; and nothing packages anything (concepts_brief). Name where the manifest is produced (the brief's own conclusion: guest images built in Linux CI from the release commit) and how it reaches the bundle, or the refuse-boot contract has no input.

**SY9-M16 — Item 30, line 557: "the detection exists" mis-describes existing behavior.**
The item's trigger is "sustained PING failure," but `mux-protocol.md` is explicit that the host pings and "the guest itself detects host death via write failures on the port (exit → systemd restarts it)." There is no guest-side PING timeout to hang an action on, and today's behavior is exit-and-be-restarted by `Restart=always`, which fights a poweroff decision. "Sustained" and "after grace" are unquantified. **CALIBRATE** to the actual mechanism (write failure / port close), define the window and where the timer lives across systemd restarts, and state how the daemon distinguishes "host gone" from "host restarting the chardev."

**SY9-M17 — Item 27, line 542: a P2 implementation item depends on an undecided question with no owner.**
"cloud-init seed attachment" is listed as work, but the Open Questions section (line 58) leaves the delivery mechanism undecided (vfat `CIDATA` disk vs `ds=nocloud` cmdline) pending a boot-time measurement on the 0.9 s HVF / 3.4 s KVM paths. No item in the DetailedRange performs that measurement or records that decision, and the acceptance phrasing "within a small multiple of the recorded baselines" (line 59) is not a number. Add a P2 item that runs the measurement and picks the mechanism, with a stated threshold; otherwise items 27 and 29 cannot be implemented as written.

**SY9-M18 — Item 1, line 408: the pin names no version, and the rationale is contradicted by the baseline.**
"add an `engines` field pinning the supported Node LTS" gives no version; the spike evidence used Node v24.13.1 on Linux and hit the trap on Node 26.12.1 / 26.5.0, so the intended value is inferable but not stated — an implementer must guess. Second, "the toolchain break is undocumented in-repo" is false as written: `docs/spike-strict-portability/RESULTS-windows.md` F4 and `RESULTS-macos.md` F-M3 document it in-repo. **CALIBRATE** to "undocumented in `package.json`/README/CI." Also state that the trap affects the electron *install* (dev workflow), not the worker runtime, which item 24 pins separately.

**SY9-M19 — Item 2, line 413: the CI job has no working directory and no definition of "fast."**
The document states "Paths are relative to the repo root; `sandbox/` is the npm package" (line 401), and the baseline records no root `package.json`. "`npm ci`, `npm run build`" therefore needs `working-directory: sandbox`, which is absent. "run the fast suites" is undefined: item 1's umbrella includes `test:shutdown`, which `qemu.md` describes as running "under a real Electron main process" — not obviously fast, and plausibly display-dependent. Define "fast" as an explicit suite list with no Electron and no VM.

**SY9-M20 — Items 33/34 vs item 2: the tests guarding the corruption paths never gate anything.**
Item 33 spawns "a real worker" (which spawns QEMU) and item 34 is a 4-VM KVM boot test, while item 2 keeps "VM-dependent suites … manual for now." So the socket-bind lock race, the handshake reject, the stop-grace timeout, the orphan reap, and the multi-VM isolation anchor — the items' own rationale is "the lock and crash paths are exactly where corruption lives" — run in no automated gate. The Verification Plan lists them under E2E/Integration without saying which are CI-gated, which are nightly, and which are pre-release manual. Add that mapping; otherwise "P2's acceptance criterion (decision 9)" has no enforcement point.

**SY9-M21 — Item 18, line 495: a deferred test case has no owner.**
"add cases for the read-only base node (`-readonly` / `blockdev readonly=on`) once P2 lands" sits in P1, and no P2 item (32, 33, 34) covers golden-args. The read-only base node is the load-bearing primitive that replaced `snapshot=on` (Alternative H), so its argument coverage cannot be a dangling "once P2 lands." Move the case into item 27's test work.

**SY9-M22 — Item 24, line 527: worker spawn environment sanitization is required by the brief and owned by no item.**
The brief's resolved-decision record requires that "the spawn environment must be sanitized (`WORKSPACE_DIR`, `NODE_TLS_REJECT_UNAUTHORIZED`, inherited secrets)" because the spawned process inherits the client's environment. Item 24 implements the spawn and item 11 moves secret resolution, but nothing sanitizes. This is not theoretical: `HARDENING.md` and `mitm-plan.md` record that upstream TLS verification follows `NODE_TLS_REJECT_UNAUTHORIZED`, so a worker inheriting `=0` from a client shell silently disables verification. Add it to item 24 with the named variables.

**SY9-M23 — Item 14, line 475: "wire in the existing `getStats()` for observability" has no consumer and no acceptance test.**
No item adds a stats field to `vm.get`, a `vb` verb, or a log line, so the change is untestable as written. Also **CALIBRATE** expectations: `HARDENING.md` records that rejected over-limit sockets are never decremented from the counter and that the counters "are not a complete resource-accounting guarantee" — surfacing them as observability without that caveat implies accuracy the source does not provide. Name the surface, or drop the clause from item 14 and file it separately.

### Nits

**SY9-N1 — Item 11, line 460:** "~180 lines of security policy" is an unanchored estimate carried from the brief. Cite the `main.ts` helpers it refers to, or drop the number — it is used as the justification for the item and is not checkable as written.

**SY9-N2 — Items 10, 13, 16, 34 (lines 455, 470, 485, 577):** "the decision ledger," "decisions 5/6," "decision ledger," "decision 9" are dangling references to `concepts_brief.md`'s numbered ledger. One line in the Detailed Plan preamble ("decision numbers refer to the 9-item ledger in `egm-artifacts/concepts_brief.md`") makes them resolvable.

**SY9-N3 — Item 13, line 470:** "overlay create lives here or in registry" is an unmade decision inside an implementation item, and item 22 already decides it (registry `create`). Delete the parenthetical and point to item 22.

**SY9-N4 — Item 17, line 490:** "this test *is* the single-package boundary" and "without it the seam rots" are rhetorical rather than factual. State the invariant and the failure it prevents.

**SY9-N5 — Item 6, line 433:** "cheap known-broken test paths found by the spike" — "cheap" is a subjective judgment about effort and adds nothing. "Spike-identified test defects (F1, F-M1, F-M4)" says the same in fewer words.

**SY9-N6 — Item 8, line 445:** "the seam is the whole point of P1" restates the stage heading. Drop.

**SY9-N7 — Items 21 and 25 (lines 509, 529):** `core/vm-instance.ts` and `core/arbitration.ts` are created here but are absent from the component-split tree at lines 107–123. A fresh reader reconciling the two will not know which is current. Add them to the tree.

**SY9-N8 — Item 24, line 527:** "the spawn-and-connect flow is the auto-spawn replacement with no daemon" collides with the ledger's "no auto-spawn." The design means "no central-daemon auto-spawn"; say that, since item 24 literally implements spawning on client demand.

**SY9-N9 — Item 28, line 547:** "per-forward Unix sockets … `ssh.sock` etc." gives no naming scheme for multiple forwards, and no path-length budget despite the 108-byte `sun_path` constraint the document cites at line 188. Give the pattern (e.g. `fwd-<guestPort>.sock`) and check it against the runtime-dir prefix.

**SY9-N10 — Item 22, line 517:** "enumerate live QEMU processes" names no per-platform mechanism (`/proc/*/cmdline`, `ps`, and the Windows equivalent differ), which is the same cross-platform gap as SY9-B2 and should be called out here since reconcile is the crash-hygiene guarantee.

**SY9-N11 — Item 20, line 507:** `vm.start` is in the worker RPC surface with no defined meaning for a worker whose VM is already running or already `failed`; and `stop --force` (item 35) has no corresponding parameter in item 20's surface. Define both or drop `vm.start` from the worker RPC.

**SY9-N12 — Verification Plan, line 608:** "Measured, not gated: cloud-init boot-time impact on HVF/KVM" names no owner, no artifact, and no threshold. A measurement nobody is assigned to take is not a verification step; tie it to the new item requested in SY9-M17.

**SY9-N13 — Item 37, line 594:** "no VM where avoidable" is an unstated constraint — say what makes a case VM-dependent, or the test author will draw a different line than item 33 did.

---

## Reviewer 3 — egm-codebase-details (implementation-readiness standard)

**Scope note:** claims verified against the working tree; proposed (to-be-created) files are not counted as findings. Standard: zero-decision rule, phasing/checkpoints, exact file boundary list, actionable steps, test plan.

### Blockers

**CD-B1 — Item 30 (line 557): "the detection exists" is false. The guest has no PING-absence detection.**
`guest/guest-mux/src/main.rs` handles `MT_PING` by replying `MT_PONG` (859–861) and **ignores** `MT_PONG` (`MT_PONG => {}`, line 862). There is no timer, no last-PING timestamp, no missed-PING counter anywhere in the daemon. Guest-side death detection is exclusively: `POLLERR|POLLHUP` on the mux fd → "mux port closed (QEMU gone?)" (537–540), and read/write errors (543–546, 564–567, 571–574). The project's own docs agree with the code, not the plan: `sandbox/docs/mux-protocol.md:102–105` ("the guest itself detects host death via write failures on the port") and `sandbox/docs/NET-CONTAINMENT.md:96–97` ("a `PING/PONG` liveness pair lets **the host** detect daemon death"). The host side is the pinger (`mux-channel.ts:19`, `PING_INTERVAL_MS`/`PONG_TIMEOUT_MS` at 55–56).
Consequences the plan does not carry: (a) item 30 is not "the action becomes a contract parameter," it is a new liveness detector **plus** a new power primitive in a deliberately zero-crate binary — `mod sys` declares only `poll`, `shutdown`, `getsockopt` (main.rs:35–80, Cargo.toml has no dependencies); (b) the daemon currently *exits* and relies on `Restart=always`/`RestartSec=1` (`valencebox-mux.service:13–14`), so any "sustained PING failure → poweroff" logic must survive or be moved out of that restart loop; (c) with `server=on,wait=off` (mux-protocol.md:13) it is unverified that the guest even observes an event when the host client disappears — POLLHUP on virtio-serial is the only current signal and it fires on QEMU teardown, not on host-client loss.
*Fix:* rewrite item 30 to name the detector (missed-PONG deadline inside the existing `poll(timeout=100)` loop at line 525), the parameter transport (item 29's cmdline/fw_cfg key names), the poweroff mechanism (`Command::new("/usr/sbin/poweroff")` vs `reboot(2)`), and the `Restart=always` interaction. Add a checkpoint that first *measures* whether the guest can detect host-client disappearance at all. Also correct the same false claim in `egm-artifacts/concepts_brief.md:36`, which is where it entered from.

**CD-B2 — Items 8 + 10 + 17 (442–445, 452–455, 487–490): the boundary test is defeated by a transitive Electron import, and the move list creates a `core → main` inversion.**
Item 8 moves `qemu.ts`, `mux-channel.ts`, `pty-channel.ts`, `http-share.ts` into `src/core/` but item 10 explicitly keeps `asset-paths.ts` in `src/main/` ("Reduce to Electron-side path discovery"). Those four moved files import it today: `qemu.ts:6` (`qemuBinaryPath, firmwareDir, …, allocSerialTransport, allocQmpTransport, allocPtyTransport, allocMuxTransport, VmTransport`), `mux-channel.ts:26` (`VmTransport`), `pty-channel.ts:3` (`VmTransport`), `http-share.ts:9` (`getRandomFreePort`). `asset-paths.ts:1` is `import { app } from "electron"`.
Item 17's test "walks every `.ts` file under `src/core/` and fails if any imports `electron`" — a direct-import scan passes while `core/` transitively pulls Electron into the worker process, i.e. the invariant the plan calls "the whole point of P1" is green while violated. It also leaves `core/` importing from `src/main/`, the exact inversion item 11 sets out to fix elsewhere.
*Fix:* add `sandbox/src/main/asset-paths.ts` to item 8's move list (or split it: pure resolvers + transport allocators → `core/paths.ts`/`core/transports.ts`; Electron-only discovery stays in `main/`), and change item 17 to a transitive check (resolve the import graph from each `src/core/*.ts`, or assert on the emitted `dist/core/*.js` requiring `electron`). Name which of `VmTransport`, `allocSerialTransport/allocQmpTransport/allocPtyTransport/allocMuxTransport`, and `getRandomFreePort` land in `core/`.

**CD-B3 — Item 8 (445) + Verification Plan (603): "pure `git mv` commit (no content edits)" / "rename-only diff in the first commit" cannot compile.**
`main.ts:7–16` imports seven of the eleven moved modules by relative path (`./vm-manager`, `./http-share`, `./egress-proxy`, `./guest-profile`, `./shutdown`, `./workspace`, `./port-forwards`), and the test suite imports them as `../src/main/...`: `golden-args.unit.ts:4–7`, `guest-profile.unit.ts:1`, `mux-channel.unit.ts`, `egress-mux.unit.ts`, `egress-proxy.unit.ts`, `boot.test.ts`, `boot-strict.test.ts`, `boot-strict-portable.test.ts`, `share.test.ts`, `qmp.test.ts`, `shutdown.test.ts`. A rename-only first commit therefore fails `npm run build` (`tsc -p .`) and every suite, contradicting the plan's own gate "must pass at every stage." The importer files are absent from the item's boundary list, so the implementer must decide, mid-commit, which files to edit and whether to leave re-export shims — a decision the plan should make.
*Fix:* state the commit split explicitly (commit 1 = `git mv` + mechanical import-path rewrite in `main.ts` and the named test files, rename-only otherwise; commit 2 = seam injection), list those importer files in item 8, or prescribe temporary `src/main/*.ts` re-export shims and say when they are deleted.

### Majors

**CD-M1 — Item 9 (450): `process.resourcesPath` does not exist under system Node.**
`asset-paths.ts:12–16` returns `process.resourcesPath` when packaged; that global is set by the Electron main process only. Item 20 runs `worker-main.ts` on "system Node LTS" and line 159 rules out `ELECTRON_RUN_AS_NODE`, so in production the worker silently takes the dev branch (`path.resolve(__dirname, "..", "..", "resources")`) and cannot find the staged QEMU/firmware/images. The plan never says how the resource root reaches the worker. Name the mechanism (CLI/client passes `--resources-root`, or it is written into `meta.json`/`HostConfig` at create time) and make `Paths` construction throw when the root is absent rather than falling back.

**CD-M2 — Items 18 (495) and 27 (542): `-readonly` is a global QEMU flag, and `blockdev readonly=on` requires an argument-shape migration that is an unmade decision.**
`qemu.ts:350–363` emits `-drive file=…,if=none,id=…` + `-device virtio-blk-*`. `-readonly` applied globally makes *every* block device read-only, including the writable overlay and `workspace.qcow2`. `blockdev-scratch`/`-blockdev node,read-only=on` requires moving off `-drive` to a `-blockdev`/`node` graph. The plan offers "`-readonly` / `blockdev readonly=on`" as alternatives without choosing — exactly the kind of decision the standard forbids. (Also: qcow2 *backing files* are already opened read-only by QEMU, so state the actual hazard being defended against.) Pick one shape and add it to item 13's argument list.

**CD-M3 — Item 22 (517): "format workspace disk" + "repopulate from host dir (sparse-preserving)" contradicts the code and the doc's own Non-Goal.**
`workspace.qcow2` is created by `sandbox/scripts/build-guest.sh:163–166` and formatted **inside the guest**: `mount-share.sh:11–16` runs `blkid /dev/vdb || mkfs.ext4 -F -q /dev/vdb`. Host-side formatting has no cross-platform primitive here (`mkfs.ext4` absent on macOS/Windows; `guestmount`/`libguestfs` not a dependency), and the plan names no filesystem type, size, tool, or file-injection mechanism. "Repopulate from host dir" also duplicates the unison/WebDAV path that the Non-Goals keep. Either scope item 22 to "create a sized, unformatted qcow2 and let the guest format it (existing behavior)" or specify the host-side formatter + injection path explicitly, and reconcile with the WebDAV/unison Non-Goal.

**CD-M4 — Items 31 (559–562) + 21 (512): the "final unison push" is unspecified and conflicts with the live replica's configuration.**
`workspace-sync.sh:54–63` runs `unison -batch -auto -prefer /host-workspace -repeat 2` and clears `/root/.unison/*` (line 49); `workspace-sync.service:14` `ExecStop=/bin/sh -c 'pkill unison'`. A shutdown-time push issued under `-prefer /host-workspace` resolves conflicts **toward the host**, i.e. it discards the guest edits that CUJ3 exists to preserve. Item 31 gives no flags, no replica profile, no ordering relative to the still-running `-repeat` loop, and no interaction with the `pkill` in `ExecStop`. Specify: the exact unison invocation (or a dedicated `-prefer /workspace` profile), how the loop is stopped before the final push, the timeout that fits item 21's stop grace, and the unit ordering/`DefaultTimeoutStopSec` budget.

**CD-M5 — Item 27 (542): cloud-init `seed.img` collides with the guest's fixed device names.**
The guest hardcodes `/dev/vda` as root (`guest-profile.ts:71,109` kernel cmdline `root=/dev/vda`) and `/dev/vdb` as workspace (`mount-share.sh:11–24`; `docs/qemu.md:50`; `HARDENING.md:16–17`). Adding a third virtio disk (seed) with no stated device order/lookup strategy risks shifting those names and breaking boot or formatting the wrong disk. Specify bus/order (e.g. seed as `virtio-blk` index 2, or attach via a non-blk device) and switch the guest scripts to a stable lookup (`by-id`/label or a fw_cfg-provided name).

**CD-M6 — Item 1 (408) vs Verification Plan (604): the script inventory is wrong and the two lists disagree.**
There is no `test:config` script — `test:unit` is `tsx test/guest-profile.unit.ts && tsx test/golden-args.unit.ts && tsx test/config.unit.ts` (`package.json:12`). `test:shutdown` is **not** a fast suite: `npm run build && tsx test/shutdown.test.ts && electron test/shutdown.electron.js` (`package.json:16`) — it needs the Electron binary that the same item's F4/F-M3 note says fails to install on Node 26, plus a display. Verification Plan line 604 lists a different umbrella set (`test:unit`, `test:egress`, `test:share`, `test:config`) and omits `test:shutdown`. Reconcile the two lists against real script names and state whether Electron-dependent suites are in or out.

**CD-M7 — Items 1 + 2 (408, 413): the Node pin is unnamed, the parenthetical names the *broken* version, and CI has no working directory.**
"an `engines` field pinning the supported Node LTS (Node 26 + npm 11 silently break the `electron` install…)" — Node 26 is the failure, not the pin; the working spike legs ran Node v24.13.1 (`RESULTS-linux.md:29`) / v26.5.0 on Windows (`RESULTS-windows.md:17`, where the electron install problem was worked around). Name the version. `engines` is advisory without `engine-strict=true` (`.npmrc` is not in the plan). Item 2's CI job cannot work as written: there is no root `package.json` (the npm package and `package-lock.json` live in `sandbox/`), so the job needs `working-directory: sandbox` for `npm ci`/`npm run build`. State it.

**CD-M8 — Item 6 (430–433): wrong file for F1, and "the `SCRATCH` mechanism" is not a shared mechanism.**
F1's hardcoded `/tmp` is `test/egress-proxy.unit.ts:239` (`"/tmp/test-secret-" + Math.random()…`) — `RESULTS-windows.md:66–71`. That file is **not** in item 6's list. The listed `egress-proxy.integration.ts` has no `/tmp` literal; it uses `fs.mkdtempSync("mitm-test-")` (line 74), a different CWD-relative bug. `SCRATCH` is a local env read in `boot-strict-portable.test.ts:8–10`, not a reusable helper the egress tests can adopt. F-M1's fix is left as an open choice ("short default or `--short tmpdir`"). Correct the file list to `egress-proxy.unit.ts` (+ name the `mkdtempSync` CWD bug separately), name the shared helper file, and pick one F-M1 fix.

**CD-M9 — Item 3 (415–418): wrong file, and "schema-invalid content throws" presumes a validator that does not exist.**
The fail-open loader is `loadAppConfig` in `main.ts:24–31` (`catch { return {} }`), not `src/config.ts`, which today only exports `validateNetworkConfig` (config.ts:438–463) and types. There is no JSON-schema dependency in `package.json`. The item must name the validation approach (hand-rolled strict key check vs a schema dependency) and say whether the loader moves to `core/` (item 11) or stays in `main.ts` (item 4a) — items 3, 4a and 11 currently disagree about its home.

**CD-M10 — Item 4(b) (423): "holding the `root.qcow2` write lock as the cross-process guarantee" is not implementable as stated.**
QEMU itself takes the qcow2 write lock while running — that is precisely spike L3 (`RESULTS-linux.md:70–73`), so a second *app* process cannot also hold it, and the app cannot hold it across the VM's lifetime without blocking QEMU. On win32 POSIX `flock` is not the mechanism QEMU uses anyway. Name the actual primitive (e.g. Electron `app.requestSingleInstanceLock()` for the GUI plus a state-dir lock file with pid+nonce checked by the registry/worker path — which is item 20's design) and drop the qcow2-lock claim.

**CD-M11 — Item 25 (532): arbitration checks are under-specified and miss two real races.**
(a) Workspace uniqueness on canonical paths ignores the existing `WORKSPACE_DIR` env override (`workspace.ts:8`), which silently defeats the rule for any inherited spawn environment — say whether the override survives the rewrite. (b) "free-disk check … with a refusal contract" and "committed-memory vs host-RAM" name no primitive (no cross-platform statvfs/sysinfo abstraction is in the repo). (c) The shared MITM CA directory is not arbitrated: `ensureMitmCa` (`egress-proxy.ts:252–283`) does check-then-create under `userData/mitm-ca/`, so two workers can mint two different CAs; item 14 makes logs per-VM but leaves the CA shared. Give each check a named mechanism and a per-VM CA path.

**CD-M12 — Items 20/9 + line 244: runtime-dir and "no TCP listener" assumptions are false on two of three platforms.**
`$XDG_RUNTIME_DIR` is a Linux convention — unset on macOS and Windows — and no fallback is named (today the runtime dir is `fs.mkdtemp` per boot, `main.ts:234`). On win32 the QEMU chardevs are **loopback TCP** because named pipes have a chardev read bug in the bundled build (`asset-paths.ts:102–128`; `mux-protocol.md:10–13`; `HANDOVER` §5.4), so item 28's "no TCP listener in strict mode at all" and line 244's "the worker binds no TCP listener" are false on Windows, and `getRandomFreePort()` — which item 13/28 imply is obsolete — is still required for QMP/serial/pty/mux there. Item 35's `ssh` `ProxyCommand='nc -U …'` also assumes a binary that is not shipped on Windows. Name the per-platform runtime-dir fallback, scope the no-TCP claim to unix sockets, and give the win32 ssh recipe (plink/PuTTY `nc` mode, or OpenSSH `-W`).

**CD-M13 — Item 11 (457–460): `HostConfig`'s file location is never stated once Electron is out of the loop.**
"Define versioned, serializable `VmSpec` and `HostConfig` … loaded from `sandbox.config.json`" — today that file's directory comes from `app.getPath("userData")` (`main.ts:423`; `docs/CONFIG.md:7–9`). With a detached worker and a CLI, the plan never says who resolves the path or from what (env var? `--config` flag? state dir?), so CLI and Electron can silently read different files. Also "the CLI would have to duplicate ~180 lines of security policy" is an unsupported figure — the named helpers (`buildProxyConfig`, `resolveNetworkMode`, fw_cfg payload writing, port-forward defaults) total well under that in `main.ts`. Either give the count or drop it.

**CD-M14 — Item 7 (435–438) vs Technical Plan line 115: `logger.ts` has two contradictory homes.**
Item 7 creates `sandbox/src/main/logger.ts`; the Technical Plan's `core/` file list puts `logger.ts` under `src/core/`, and item 8's move list omits it. As written, `core/` would import from `src/main/` — the inversion item 11 exists to remove, and it would also trip item 17's boundary test the moment anything in `core/` uses the logger. Pick `core/logger.ts` (recommended: it is host-independent) and align line 115.

**CD-M15 — Item 12 (462–465): deleting the platform gate leaves three config knobs orphaned.**
`egress.enforce` (`docs/CONFIG.md:82–89`) is the SLIRP/strict switch; `listenHost` and `denylist` are legacy-path surface. Item 12 deletes `strictNetSupportedForPlatform` + `VALENCEBOX_FORCE_STRICT`, and item 11 drops only `egress.listenPort`. State the disposition of `egress.enforce` (delete → strict-only, or keep as a no-op with a warning), `listenHost` (item 14 forces `127.0.0.1`), and `denylist`, and which of them `test:config` cases must cover.

**CD-M16 — Item 34 (574–577): the "egress isolation" assertion is unfalsifiable as written.**
"VM A cannot reach VM B's proxy/share" — both proxies bind host `127.0.0.1` and a strict guest has `-nic none`, i.e. no route to host loopback at all. The test passes for the wrong reason and would still pass if per-VM isolation were completely broken. Define a falsifiable property instead: e.g. VM A's guest must be rejected by VM B's proxy token (407/`Proxy-Authorization` failure) when the streams are deliberately cross-connected in a host-side harness, and `SO_PEERCRED`/token binding asserted on the worker socket. Same for "socket/port isolation": assert distinct socket paths and distinct tokens, not unreachability.

**CD-M7b — Test wiring gap (items 17/32/33/34/37 vs Verification Plan 604/607): six new test files, zero new npm scripts.**
No item adds scripts for `boundary.unit.ts`, `registry.unit.ts`, `state.unit.ts`, `reconcile.unit.ts`, `worker.integration.ts`, `multi-vm-isolation.test.ts`, `cli.test.ts`. Verification Plan line 604 references `test:config` and expects the boundary/state/registry/reconcile tests to run inside `test:unit` — but item 17 does not list `package.json`, and item 1's `test:unit` edit is not scoped to include them. Line 607 names `test:worker.integration` and `test:multi-vm-isolation`, which no item creates, and says `test:boot`/`test:boot:strict` are "updated for strict-only" although `boot.test.ts` and `boot-strict.test.ts` appear in no item (they exercise SLIRP paths item 13 deletes). Add a `package.json` item that enumerates every new/changed script and add the two boot tests to item 18's list.

**CD-M17 — Item 29 (549): wrong path.** The script is `sandbox/scripts/build-guest.sh` (`package.json:23` `"images": "./scripts/build-guest.sh"`, run from `sandbox/`). Repo-root `scripts/` contains only `build-qemu.sh`, `build-qemu.ps1`, `qemu.version`, `qemu.sha256`. Since the item states "Paths are relative to the repo root" (line 401), the wrong path matters for the write allowlist and for anyone locating the file.

**CD-M18 — Item 21 (512): the 120 s stop grace conflicts with timeouts the item never mentions, and "login" has no detector.**
`QemuProcess.stop(timeoutMs = 10_000)` (`qemu.ts:191`) and the `ShutdownCoordinator` "VM stop" stage at 31_000 ms wrapping a 30_000 ms `withTimeout` (`main.ts:435–443`, `shutdown.ts:8`) both fire long before a 120 s guest-shutdown wait. State the new budget for each layer and who owns it. "Boot milestones recorded (spawn → QMP → login → mux HELLO → sync active)" also names no login detector — the only existing mechanism is `VmManager.waitSerial` regex matching (`vm-manager.ts:152–166`) used by the boot tests; name the regex or the QMP event.

**CD-M19 — Undeclared runtime dependency blocks the worker story (items 8/20/24).**
`http-share.ts:1` does `import express from "express"` but `express` is not in `dependencies` — only `@types/express` is in `devDependencies` (`package.json:28–49`); it works today only via hoisting from `nephele`. A per-VM worker running on system Node with a production dependency set is exactly where this breaks. Add `express` to `dependencies` as part of P0/P1 and say so in item 8.

### Nits

**CD-N1 — Item 5 (428):** the bind-failure path is `console.error` (`port-forwards.ts:45`), with `console.warn` at 21 and 41; `console.log` at 47 is the success line. Substance is right; fix the mechanism name.

**CD-N2 — Item 4(c) (423):** misattributes spike L3. L3 is the app-vs-boot-test `root.qcow2` **write-lock** collision (`RESULTS-linux.md:70–73`) — that is (b)'s problem, not a port-forward bind failure. (b) already covers it; drop the citation from (c) or cite the actual port-collision evidence.

**CD-N3 — Item 13 (470):** `qemu.ts` emits no `10.0.2.2` cmdline or fw_cfg entries — fw_cfg carries `opt/org.valencebox.config` and `opt/org.valencebox.mitm-ca` (`qemu.ts:337–342`). The `10.0.2.2` sites are guest-side (`mount-share.sh:36–39,135,153`), which is item 15's list. Also "the runtime `qemu-img` usage point (overlay create lives here or in registry)" is an unmade choice — pick one (registry is where `create` lives per item 22).

**CD-N4 — Item 16 (482–485):** other dead v86-era fields in `shared/ipc.ts` `SandboxStatus` are unnamed (`restored`, `guest`, `net.relayUrl`, `snapshot`, `sync.throughput`), and the renderer `saveSnapshot` call site is not listed (`HARDENING.md:227–228` documents it as dead).

**CD-N5 — Item 18 (492):** rationale for touching `guest-profile.unit.ts` is unstated — `guest-profile.ts` contains no network/SLIRP code; the golden SLIRP `hostfwd` cases (cases 7–12) live in `golden-args.unit.ts`. Either name the change or drop the file.

**CD-N6 — Item 19 (497):** `sandbox/HARDENING.md:77–90` and `sandbox/docs/PLAN.md` also document the legacy SLIRP path and the platform gate as shipped behavior and are not in the list.

**CD-N7 — Items 24 (527) / 35 (581–584):** worker entry resolution is unspecified — `tsx` is a devDependency, so production must be `node dist/core/worker-main.js` (and `tsconfig.json` `rootDir: "src"` → `outDir: "dist"` means the path is `dist/core/worker-main.js`); say which is used when. Item 35 also omits the `bin` target path (`dist/cli/vb.js`) and shebang, and `vb` would be an npm-local bin in a `private: true` package while CUJ1 has users typing `vb` — state the install story.

**CD-N8 — Item 14 (475):** "wire in the existing `getStats()`" is accurate (`egress-proxy.ts:426`, currently never called) but never says where the stats surface — per-VM log line, `vm.get` RPC field, or `vb ls`.

**CD-N9 — Technical Plan `core/` list (109–119)** omits `vm-instance.ts` and `arbitration.ts`, which items 21 and 25 create. Internal inconsistency between the two sections; align the lists.

**Verified-accurate claims (no finding):** `loadAppConfig` fail-open (`main.ts:24–31`); no single-instance lock today; `strictNetSupportedForPlatform`/`VALENCEBOX_FORCE_STRICT` exist (`main.ts:43–52`); `buildProxyConfig`/`resolveNetworkMode`/fw_cfg payload writes live in `main.ts`; `config.ts:2` imports `GuestArch` from `./main/guest-profile` (the inversion item 11 names); `balloonMinMb ?? 2048` (`vm-manager.ts:108`); default workspace `userData/workspace` (`workspace.ts:6–12`); default forward 2222→22 (`main.ts:335–337`); shared `userData/proxy.log` (`main.ts:290`); `mkdtemp` runtime dir per boot (`main.ts:234`); `MuxChannel.attachSocket()` exists (`mux-channel.ts:333`); `getStats()` exists and is uncalled; `SandboxStatus` has `restore`/`hydrating` and a no-op `saveSnapshot` (`shared/ipc.ts:3,43`; `main.ts:220`); no `.github/` (no CI), no root `package.json`, no ESLint config (matches line 605); `npm run build` = `tsc -p . && node scripts/copy-renderer.js` (matches line 603); decision-ledger citations (decisions 5/6, 9) match `concepts_brief.md`.

---

## Stage 9 convergence note

The three reviewers independently converge on the same structural defects, which raises their confidence:

- **P1 "pure `git mv`" commit cannot compile** — IR-1, CD-B3 (and the Verification Plan's "rename-only diff" gate). The move list omits `asset-paths.ts` and every importer.
- **Boundary test is too weak (transitive Electron import)** — CD-B2, SY9-M10, IR-27, and Stage 8 S8-2.
- **Guest "sustained PING failure" detector does not exist** — CD-B1, SY9-M16, IR-20, and Stage 8 S8-4 (which upgraded Stage 5's ZO-N9).
- **Worker runtime environment undefined (`process.resourcesPath`, entry file, runtime dir, socket type)** — IR-3, CD-M1, CD-M12, and Stage 8 S8-3.
- **qcow2 write lock cannot be held by the app** — SY9-B1, CD-M10, IR-6, and the Stage 5 IC-M10 residue.
- **Shutdown flush inherits host-wins preference and can discard guest edits** — SY9-B3, CD-M4, IR-10, and the Stage 5 IC-M4 lineage.
- **Refusal contract has no exit-code table** — IR-4 (with item 37's required assertions unwriteable).
- **`test:config` does not exist / `test:shutdown` is not fast / new test files have no npm scripts** — IR-5, CD-M6, CD-M7b, SY9-M19, and Stage 5 ZO-N4.
- **Windows / cross-platform client contract unspecified** — SY9-B2, CD-M12, IR-3, IR-15, IR-16, and the Stage 7 DC-M5 lineage.
- **Free-disk / arbitration checks unimplementable as written** — IR-18, SY9-M4, CD-M11, and the Stage 7 DC-M8/ST-10 lineage.
- **cloud-init seed delivery undecided but three P2 items depend on it** — IR-2, SY9-M17, CD-M5.
