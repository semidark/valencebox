# Stage 5 — Initial Zoom Out Review

- **Target:** `docs/designs/engine-decoupling-multi-vm.md` (full file, lines 1–612)
- **Reviewers:** `egm-zoom-out` (standard: `zoom-out-standard`), `egm-inventive-catalyst` (Mode: REVIEW)
- **GoldfishContext:** concepts_brief.md, qemu.md, NET-CONTAINMENT.md, mux-protocol.md, CONFIG.md, PLAN.md, mitm-plan.md, HARDENING.md, spike HANDOVER + RESULTS-linux/macos/windows
- **Mode:** uninterrupted single-pass (Preset 1)

Finding IDs are prefixed per reviewer (`ZO-*`, `IC-*`) for traceability into the consolidated report.

---

## Reviewer 1 — egm-zoom-out

### Context sufficiency: PASS

What and why are stated up front and traceable: the four root problems (Overview / The Problem, lines 9–29) are each independently corroborated by the supplied baseline (no single-instance lock, policy living in `main.ts`, no CLI, SLIRP bypass, hostile defaults). No review-blocking context gap.

### Blockers

**ZO-B1 — "The host directory is the surviving source of truth" is false for the paths the sync deliberately excludes, and `rebuild` deletes what holds them.**
- *Scope:* Verb × file matrix (211–227), CUJ 4 (83–88), Disk model (234–235), Non-Goals (54), item 22 (514–517).
- The safety invariant "the host `workspaceDir` is never deleted by any verb" pins the invariant on the wrong side: the sync bridge explicitly never syncs `.git` and `node_modules` (CONFIG.md line 70; qemu.md Phase 4 exclusion list), so guest-committed history and installed dependencies live only on the workspace qcow2 — which `rebuild` deletes and reformats. Because refuse-boot on base-hash mismatch (line 232) makes `rebuild` a **forced** step after every guest-image update, every user is pushed through the one verb that silently discards sandbox-committed history. The design calls `stop` data-loss-sensitive (225) and stays silent for `rebuild`. HARDENING.md also records no end-to-end durability test for the sync bridge.
- *Fix (one of):* narrow the exclusion set and sync `.git`; or have `rebuild` detect guest-only state (`.git` on the workspace disk but absent on the host) and refuse without `--force`; or stop calling the host directory the source of truth and state per-verb what is lost, as already promised for `stop`.

### Majors

**ZO-M1 — False compromise: socket inversion silently kills host-visible forwarded ports, and its security rationale is a category slip.**
- *Scope:* Networking "No host TCP port pool" (244); Goals (39); Alternative G (314–318); item 28 (544–547).
- The only justification offered is the SSH collision class. But CONFIG.md documents a second, unrelated use: `{ "hostPort": 8080, "guestPort": 3000, "label": "dev server" }` and `hostIp: "0.0.0.0"` exposing to the network. After the change "the worker binds no TCP listener at all," so a guest dev server is unreachable from a host browser, curl, or any LAN client — `nc -U` is an SSH-only escape hatch. The framing "the old loopback TCP listeners were pure attack surface that strict mode exists to eliminate" is wrong in kind: strict mode's non-negotiable is about *guest egress*; a host-inbound forward listener is not a path around `EgressProxy`. Either scope the removal to the SSH/debug default and keep an explicit opt-in host listener, or list "exposing guest services to host/LAN" as a Non-Goal with the cost written down.

**ZO-M2 — False compromise: idle reclamation silently vanished from the supervision contract.**
- *Scope:* Alternative B (284–288), Alternative D (299), Host arbitration (254), Non-Goals (43–54), Future Improvements (388–397).
- The approved baseline makes idle exit one of the four properties the single cross-OS supervision mechanism must provide (concepts_brief.md: "start-on-demand, no-orphaned-children, logging, and idle exit are the same code on every platform"; "Idle VMs cost approximately zero"). The design rejects the daemon partly by listing "a global idle timer" as a *con*, then ships no replacement at any layer. N idle VMs cost their full committed RAM forever; the only memory control is a start-time warning (254). Dropping a requirement because the rejected alternative implemented it badly is a leak, and it is not in Non-Goals, so a reader cannot see it was considered.

**ZO-M3 — The load-bearing primitive is specified only in Linux/XDG terms, on a design whose central argument is three-OS parity.**
- *Scope:* State dir (168–192), "The socket bind is the lock" (156), Goals (36), Alternative B rejection (288).
- Everything hangs on `~/.local/share/valencebox/` ("XDG-data-respecting") and `$XDG_RUNTIME_DIR/valencebox/<id>/worker.sock`. `XDG_RUNTIME_DIR` is not set by default on macOS or Windows; the existing product already resolves three platform-specific locations (CONFIG.md 7–9). The design rejects `flock` "which does not exist on Windows" — careful about cross-platform primitives in one place, silent about a more central one in another. If AF_UNIX is unavailable or flaky on the pinned Windows target, the lock, the client contract, and the port-forward inversion all lose their substrate simultaneously, with no fallback in the document. Belongs in Open Questions (56–61) with a P0/P1 verification item; the state/runtime dir table needs per-platform rows.

**ZO-M4 — cloud-init is a net-new guest subsystem carrying the whole upgrade story, with its mechanism undecided and its cost unmeasured, while a smaller version of the same contract already exists in the codebase.**
- *Scope:* Guest image changes (263–268), Open Questions (58–59), Alternative L (344–348), item 29 (549–552).
- There is no provisioning mechanism today — `sandbox/guest/` has three `libexec` scripts and four systemd units, no `provision.sh`, no cloud-init. This is an added subsystem, and it is load-bearing: refuse-boot + "rebuild reclaims space" only works because "cloud-init re-runs on the fresh overlay." The design itself records the fragility (datasources must be disabled so `-nic none` never stalls cloud-init; seed delivery undecided; boot cost to be measured later) — for a guest that direct-kernel-boots in 0.9 s. The project already has a proven delivery channel for exactly this payload shape: fw_cfg entries read by a `Type=oneshot` systemd unit (`mount-share.service`). A versioned `user-data` script delivered that way, plus one oneshot unit and a stored `instance-id`, satisfies "reproducible guest state" and "rebuild ≠ reboot" without adding cloud-init. Alternative L rejects a *custom* format on learnability grounds, fair for user-facing config, but the fw_cfg+oneshot shape is never weighed, and the boot-cost measurement is an open question rather than a gate.

**ZO-M5 — The new stop sequence duplicates an existing, tested coordinator that the same phase moves into `core/`.**
- *Scope:* item 21 (509–512), item 8 (442–445), stop sequence (225), item 31 (559–562).
- `sandbox/src/main/shutdown.ts` already implements staged shutdown with per-stage timeouts, one-shot semantics, a force-stop watchdog, and a reusable `withTimeout` helper — and item 8 `git mv`s it into `core/`. The design then specifies a fresh stop sequence inside `vm-instance.ts` without naming `ShutdownCoordinator` as its implementation. For the one verb the document calls data-loss-sensitive, "reuse the tested coordinator parameterized with the per-VM stop grace" is less code and less risk than a second teardown chain. Same pattern for `vm-instance.ts` vs. the moved `vm-manager.ts`: the plan never says VmInstance composes VmManager.

**ZO-M6 — `vb ssh` depends on `nc -U`, which does not exist on one of the three target platforms.**
- *Scope:* CUJ 2 (75), Networking (244), item 35 (581–584), item 38 (596–599).
- BSD netcat's `-U` is not shipped on Windows (GNU netcat has no `-U` either). The design claims three-platform strict mode and a v1 CLI, and promises to document "SSH `ProxyCommand` recipes," without noticing the external dependency. Zero-cost fix: make `vb` itself the ProxyCommand (`vb proxy <id> ssh.sock`).

**ZO-M7 — The falsifiable boot-time acceptance is anchored to a test-fixture baseline, not the production configuration.**
- *Scope:* Non-Goals (49), Open Questions (59), NFR Performance (370), Verification "Measured, not gated" (608).
- The cited "0.9 s HVF, 3.4 s KVM" baselines come from the spike's 512 MB / 1 vCPU test config; RESULTS-macos.md §3 states the production app boots the same image at 4 GB / 2 SMP in ~10 s on that machine. A "small multiple of 0.9 s" is unmeasurable against the shipped config, so the one gate on the new guest dependency will pass vacuously or fail spuriously. Record both numbers.

### Nits

- **ZO-N1** — `boot-generation` marker duplicates `schemaVersion` and serves a deferred (v2, unverified) adoption feature (185, 163, 390).
- **ZO-N2** — `config generation` drift reporting has no action behind it in v1: live reload is a Non-Goal, so the only response to drift is `rebuild` (53, 261).
- **ZO-N3** — Architecture tree and implementation plan disagree about files: `core/logger.ts` in the tree but item 7 creates `src/main/logger.ts` and item 8's `git mv` list never moves it; `vm-instance.ts` and `arbitration.ts` are absent from the tree (107–123 vs. items 7, 21, 25).
- **ZO-N4** — P0's umbrella test script names scripts that don't fit: `test:config` does not exist (config tests run inside `test:unit`), and `test:shutdown` builds and launches Electron, so it is not a "fast suite" (408, 604 vs. package.json).
- **ZO-N5** — `sun_path` limit cited as 108 bytes (188); the limit that broke the spike on macOS is 104 (F-M1). This is the constraint the runtime-dir layout is designed around.
- **ZO-N6** — "Any stage can be reverted independently" (376) overstates: reverting P1 after P2 lands resurrects network paths P2's per-VM argument builder no longer emits.
- **ZO-N7** — Seven version/identity tokens (`PROTOCOL_VERSION`, `schemaVersion`, build version, config generation, boot-generation, `instance-id`, identity nonce) while four inputs to those contracts are still open questions; the cost of freezing two durable contracts pre-1.0 is never stated (36, 56–61, 377).
- **ZO-N8** — "The new contract inherits no dead surface" (209) is incomplete: v86-era runtime dependencies still declared in `package.json` (`@mercuryworkshop/wisp-js`, `blakejs`, `ws`) are never mentioned, though qemu.md Phase 9 lists them for deletion.
- **ZO-N9** — Guest tunnel-loss detection described imprecisely (164, 267, item 30): the design says the guest detects host death "via PING failure"; mux-protocol.md says the guest replies to PING and detects host death via **write failures on the port** (PING is host→guest). CUJ 5 depends on getting this right.
- **ZO-N10** — Base import doesn't say the copy is sparse/reflink-aware (231): a naive copy of a 25 GiB-virtual root per base version is a disk cliff, and the free-disk check measures after the copy has already happened.
- **ZO-N11** — "Read-only shadow viewing may be included if cheap" is an undecided maybe-feature inside locked v1 scope (51, 60).

### False compromises detected (Reviewer 1)

1. **ZO-M1 (socket inversion):** real tension between attack-surface/collision reduction and exposing guest services to host/LAN; resolved by keeping only the SSH argument, never naming the sacrificed capability, and mislabeling the sacrificed listeners as a strict-mode containment hole.
2. **ZO-M2 (idle exit):** real tension between one cross-OS supervision mechanism and per-OS init systems; the acknowledged costs are memory caps and logging, but the silently dropped side is idle reclamation, which the approved baseline explicitly required and which the "start and walk away" workflow makes more expensive.

### What holds up (do not re-litigate)

Twelve-entry Alternatives section with explicit rejection reasons, including the libvirt/Multipass rejection the brief demanded (278–282); directory-as-truth with state derived at read time (168–194); refuse-don't-warn on base-hash mismatch (232) and rejection of `snapshot=on` (320–324); deleting SLIRP rather than keeping a bypass (239, Alternative F); `events.subscribe` and the host port pool explicitly kept out of v1 (209, Alternative G); single package plus automated `electron`-import boundary test instead of a monorepo (274, Alternative J); the same-uid trust model stated plainly (360); one falsifiable multi-VM acceptance anchor instead of a budget spreadsheet (41, 574–577). Reuse claims checked against code: `MuxChannel.attachSocket()` exists and provides framing, credit flow control, half-close and reset, so Alternative I's rejection is sound.

### Altitude note

The Technical Plan (101–274) sits at the right altitude. The Detailed Implementation Plan (399–599) is where the document gets granular: item 1 is an `engines` field, item 6 is three test-hygiene fixes. These are real, correctly-scoped P0 work, but they are issue-tracker tickets, not design content (~40 lines). The design and the P0 ticket list could be separated without loss.

---

## Reviewer 2 — egm-inventive-catalyst (Mode: REVIEW)

**Contradiction-existence check:** genuine technical contradictions exist, and several are named and honestly priced by the author. Already balanced — do not re-litigate: the per-VM-worker process model (Alternative E rejection is well-evidenced), directory-as-truth over a mutable registry, refuse-on-base-hash-mismatch (Alternative M), read-only base node over `snapshot=on` (H), socket inversion over a host port pool (G), reuse of mux framing (I), cloud-init over a bespoke format (L), and deleting SLIRP (F). The Alternatives section is the strongest part of the document. The findings below are where the design accepts a trade-off as a law when it is fixable, unpriced, or already solved by a mechanism the design itself introduces.

### Blockers

**IC-B1 — Reconcile-on-read can kill a healthy VM, and reconcile itself is unlocked.**
- *Scope:* "Crash cleanup without an init system" (163); VM state machine (198, 206); `vb ls` semantics (194); item 22 `registry.reconcile` (517).
- The design makes every client read a destructive operation: "Any client touching a VM dir (and `vb doctor`) runs the reconcile pass… a QEMU with no live worker is reaped (v1 action: kill)" (163), and state is derived from worker pid liveness, QEMU pid liveness, **socket reachability** (198). The design's own load-bearing measurement is that one synchronous host call starves the mux tunnel for ~10 s (157). A worker starved for 10 s fails a socket probe while its pid is alive. Under the derivation rules as written, a concurrent `vb ls` sees "no live worker + QEMU alive with nonce" → `orphaned` → **kills a running VM**. `vb ls` is the polling primitive for AI agents (209), so this is the loop an agent runs while waiting for a TCG boot (60 s+). Separately, reconcile is host-global but the only lock is per-VM (227), so two clients can reconcile simultaneously and race on the same reap.
- *Fix:* (a) make reap a *worker-absence* decision keyed solely on pidfile liveness plus nonce match, never on socket reachability; socket-unreachable-with-live-pid is `starting`/`busy`, never `orphaned`. (b) Make `vb ls` purely observational (it *reports* `orphaned`, it does not kill); reaping becomes an explicit verb (`vb doctor --reap`) or a per-VM self-check inside the next successful start. The design already ships a safer version of this mechanism — the guest tunnel-loss contract powers the guest off after its grace window — so client-side reap-on-read is the redundant and dangerous half of the two crash-cleanup mechanisms. Pid-liveness-only derivation can be fooled by pid reuse; the identity nonce in QEMU argv/env must be mandatory, not best-effort.

**IC-B2 — Cross-VM arbitration is TOCTOU: the shared-workspace hazard survives, now reachable from the CLI.**
- *Scope:* Host arbitration (250–254); Goals (39); item 25 (532); locking claim (227).
- The socket-bind lock eliminates *same-VM* races ("start-vs-start, start-vs-rebuild, rebuild/destroy-during-boot," 227) — every race in that list is per-VM. But the hazards arbitration prevents are **host-global**: workspace uniqueness, free disk, committed memory (252–254), checked "in the starting worker (plus checks in `vb create`/`vb start` before spawn)" (250). Two concurrent `vb create/start` for *different* VMs pointing at the same (or nested) workspace both pass the check, then both boot — two unison processes on one tree, problem statement #4 verbatim (27). Same for the free-disk and memory checks: both see "enough."
- *Fix:* add a **host-scoped arbitration lock** using the primitive the design already invented: bind `$XDG_RUNTIME_DIR/valencebox/host.sock` for the duration of arbitration only, then release before the worker starts serving. This is a bind-and-release mutex, not a daemon, and does not violate the no-central-broker non-goal (45). Alternatively lock the *resource*: a lock socket named after the canonical workspace path (hashed short name), so the lock travels with the contended thing. Concurrent starts serialize briefly; a client that dies mid-arbitration releases the socket-bound lock automatically.

**IC-B3 — The durable on-disk/socket contract is undefined on two of three platforms.**
- *Scope:* State dir layout (172–192); Goals (36); "Client contract and repo boundary" (273); Security "Socket hardening" (361); item 9 (449).
- The design declares exactly two durable contracts — the `schemaVersion`'d on-disk layout and the per-VM socket wire contract (273) — but the runtime dir is specified only as `$XDG_RUNTIME_DIR/valencebox/<id>/` (188). **`XDG_RUNTIME_DIR` does not exist on macOS or Windows.** `SO_PEERCRED` (361) is Unix-only. The design cites a "108-byte" `sun_path` limit (188) while the spike's F-M1 proves the binding limit is macOS's **104 bytes** and that the default macOS temp path breaks QEMU at startup outright. P0 item 6 fixes the *test's* `SCRATCH` default; nothing fixes the *product's* runtime-dir resolution. The contract everything depends on — "a VM's network identity is a socket path inside its directory" — is unspecified on 2 of 3 platforms and demonstrably hostile on the third. This is where "one mechanism that behaves identically on Linux, macOS, and Windows" (the reason Alternative B was rejected) is not delivered.
- *Fix:* make `Paths.runtimeDir()` an explicit, tested, per-platform decision in P1 (item 9): Linux `$XDG_RUNTIME_DIR`; macOS a short root such as `/tmp/vb-<uid>` created `0700` with `O_EXCL` semantics; Windows either AF_UNIX under a deliberately short root or named pipes with the chardev bug scoped out. Add a boundary test asserting the *longest possible* resolved socket path is ≤ 100 bytes on every platform. State in the security section which hardening bullets are Unix-only. Short paths under `/tmp` make the `0700` + create-exclusive discipline mandatory (symlink/swap attacks).

### Majors

**IC-M1 — The success measure was quietly downgraded from "capacity" to "isolation."**
- *Scope:* Goals (41); Non-Goals (49); Open Questions (61); Performance (367–371); item 34 (577).
- The brief required, before Phase 2, a named machine, VM count, memory floor, boot-time budget, and keystroke-latency budget per platform, "or the success measure is not testable." The design keeps the claim ("several isolated environments run on one laptop") and one falsifiable anchor — 4 VMs asserting *isolation* — while deferring every capacity number to a later pressure phase and leaving the balloon floor open with no number. Isolation and capacity are different claims; passing the isolation test does not establish the headline promise, and the downgrade is not recorded as a decision.
- *Fix:* keep the deferral, but make it costed and bounded: name the reference machine for the 4-VM acceptance test (RAM and disk of the Linux/KVM dev box), and have item 34 *print* the capacity facts it already observes — host free RAM before/after 4 boots, per-worker RSS, per-VM overlay growth, one keystroke round-trip through `attach`. Extend "measured, not gated" to memory and latency so the pressure phase inherits numbers. Give the balloon-floor open question a placeholder default with written justification — it decides whether the overcommit warning (254) is honest or theater. Commit the acceptance-test output alongside the run so logged numbers become part of the record.

**IC-M2 — P2 bundles three independent risk classes, which breaks the rollback story.**
- *Scope:* Rollout & Rollback (376); P2 items 20–34 (504–577).
- P2 contains the process-model change (items 20–25), the disk-model change (item 22), the guest-image change (items 29–31), and the acceptance test (34). These have no dependency in the direction that matters: disk model and guest image are testable single-VM and in-process; the worker split is testable with the old disk model. Bundling means a worker-split revert also reverts the guest image, and a cloud-init boot-time regression blocks the process split. The stated rollback property ("any stage can be reverted independently") is false for the largest stage.
- *Fix:* split P2 into **P2a — disk model + guest image** (content-addressed bases, `build-guest.sh` manifest, `qemu-img` overlays, cloud-init, shutdown-flush unit, tunnel-loss parameter), still single-VM and in-process, and **P2b — process split** (worker, registry, state, client, arbitration, sockets). P2a changes the guest image, which invalidates the spike-verified images and requires re-running `test:boot:strict:portable` on all three platforms before P2b starts — as an explicit gate, since the spike notes the gate silently uses whatever is in `images/`.

**IC-M3 — The stop-grace data contract depends on a guest unit whose ordering is wrong for strict mode.**
- *Scope:* CUJ 3 (81); stop sequence (225); item 31 (562); verb matrix `stop`/`rebuild` rows (219, 221).
- The "stop without losing workspace edits" guarantee rests on a guest systemd unit "ordered before network teardown" (562). In strict mode there **is no network teardown** — the guest's only path out is `valencebox-mux` on `lo`. If systemd stops `valencebox-mux.service` before the flush unit runs, the final unison push has no transport and the flush silently does nothing while the host reports a clean stop. The design also never states that the worker must keep the WebDAV share and mux host end alive until QEMU exits; the flush target is davfs-backed `/host-workspace` served by the worker's own HTTP server, so early share teardown turns the flush into a no-op.
- *Fix:* specify ordering explicitly: `shutdown-flush.service` gets `After=workspace.mount valencebox-mux.service`, `Before=umount.target`, and a `TimeoutStartSec` inside the host's stop grace. State as an invariant that the worker keeps share + mux + proxy alive until QEMU exits or grace expires, and surface the flush unit's exit status (it is the only evidence the flush ran). Add the boot-level CUJ 3 test: write a marker into `/workspace`, `vb stop`, assert the marker exists on the host — the highest-value test in the plan, currently absent from the Verification Plan (607). The 120 s grace default is a guess and belongs in Open Questions.

**IC-M4 — The stop guarantee collides with the documented unison conflict policy.**
- *Scope:* CUJ 3 (81); Non-Goals (54); verb matrix (219); item 31.
- CUJ 3 promises "on a clean stop, `~/proj` contains the guest's last edits." The baseline sync is `unison -batch -auto -prefer /host-workspace` with **host wins on conflict** (qemu.md Phase 4; HARDENING: "Host-canonical is a sync preference, not a durability guarantee"). If the user edited the same file on the host while the agent edited it in the guest, the final push delivers the host version, silently. Arbitration only prevents shared/nested workspaces *across VMs*; it does nothing about a human editing the repo on the host while a VM runs — precisely the multi-VM use case this design enables. The design declares the bridge out of scope "only insofar as `stop` and `rebuild` must not lose data" (54) — then states a stop guarantee the bridge cannot deliver.
- *Fix:* either state the conflict case explicitly in the verb matrix and in `vb stop`'s "what can be lost" documentation (nearly free, honest minimum), or make the flush conflict-aware: quiesce the host side during the flush window and report conflicts as a VM condition rather than resolving them silently host-side.

**IC-M5 — `rebuild` destroys the same disk that `stop` treats as data-loss-sensitive, with no flush.**
- *Scope:* Verb × file matrix (215–225); item 22 (517); CUJ 4 (87).
- `stop` gets an explicit flush because it is data-loss-sensitive (225). `rebuild` then "delete + recreate"s the workspace disk (221) with no flush step, while `destroy` at least "stop if needed" (517). A `rebuild` on a running VM discards unflushed `/workspace` edits — the exact bytes `stop` exists to protect. "The host directory is the surviving source of truth" only holds if the host directory is *current*, which is what the flush establishes.
- *Fix:* make `rebuild` run the full `stop` sequence (including the flush) before deleting anything; say so in the matrix row. A fast discard needs an explicit `--force`, not an implicit default.

**IC-M6 — Resolved secrets are persisted into the VM identity file.**
- *Scope:* `VmSpec` (261); Security "Credential hygiene" (364); state dir layout (180–186); item 22 (517).
- `VmSpec` is described as "per-VM resolved config — … egress policy **+ secrets** … stored in `meta.json`" (261). That writes resolved credential values into a long-lived file in the state dir, contradicting the design's own requirement that startup reconciliation "clears leftover credential files… after a crash" (364) — the file is no longer a transient leftover, it is the registry. It also collides with `meta.json` being "immutable identity" (180) and with the brief's warning about environment-inheritance of `fromEnv` secrets. The same exposure exists for cloud-init `user-data`, which agents will predictably fill with secrets and which is stored in `meta.json` and baked into `seed.img` (184).
- *Fix:* store the secret *source reference* (`fromEnv` name / `fromFile` path) in `meta.json` and re-resolve at each start (resolution already moved to create/start time). If resolved values must be persisted, use a separate `0600` file with a documented lifecycle, excluded from `vb ls`/`vm.get`. Add a test asserting no resolved secret value appears in `meta.json`, `seed.img`, or RPC responses. Re-resolution means start can fail on a missing source — that must be a clear refusal naming the source. `seed.img` will still contain user-authored user-data verbatim; document that.

**IC-M7 — Long-lived workers introduce unbounded host-side log growth, and nothing rotates them.**
- *Scope:* Overview (11); Non-Goals (49); Performance (371); Security (361); item 7 (435); item 24 (527).
- Sandboxes outlive the window indefinitely, and the design accepts "self-managed log files" (288), but logs are only specced as per-VM files with worker stdio redirected into them. The prior art truncated `proxy.log` at startup above 10 MB (mitm-plan) — a startup-time check that never fires for a process running for weeks. Combined with the boot-time-only disk check and overlays that never shrink (235), there are three unbounded host-disk growth vectors and one boot-time-only admission gate. The named failure mode — "the guest dies mid-run on a full host disk" (371) — applies equally to the host partition filling from logs.
- *Fix:* put rotation in `core/logger.ts` (P0 item 7): size-bounded per-VM logs with a small retained-file count, applied to worker stdio, QEMU stderr, and the per-VM proxy log. Have `vb doctor` report per-VM disk usage (overlay virtual + actual, workspace disk, log bytes). Check free disk against a watermark with headroom rather than zero, and have the worker poll host free space and raise a VM condition before the partition fills.

**IC-M8 — The security section claims no TCP listener in strict mode; on Windows that is false.**
- *Scope:* Networking (244); Security & Privacy (358–365); Alternative G (317).
- "In strict mode the worker binds no TCP listener at all" (244) is true of *guest port forwards* but false of the worker's own QEMU control transports: on Windows, serial, QMP, and PTY chardevs are loopback TCP because named pipes have a read bug in the bundled build (mux-protocol Transport; NET-CONTAINMENT M1). The brief names the consequence — "which makes QMP unauthenticated network endpoints." Deleting SLIRP and the port pool removes the guest-facing listeners and leaves the control-plane listeners exactly where they were, and the security section neither removes nor acknowledges them.
- *Fix:* scope the sentence to "no guest-facing TCP listener; forwards are Unix sockets over the mux," and add a security-section bullet on the Windows loopback-TCP QMP/serial/PTY transports: what protects them today (loopback, same-uid), what would improve them (firewall rule scoped to loopback, or revisiting named pipes against the pinned 11.1.4, since the documented bug was against 9.2.4), and that this is a known platform asymmetry rather than parity.

**IC-M9 — The version handshake turns a protocol mismatch into an unmanageable running VM.**
- *Scope:* "Version handshake" (166); item 24 (527); Rollout (377).
- "A mismatch is a hard error telling the user to restart that VM" (166). The requirement is *don't be silent*; the chosen remedy is *don't be operable*. After any app update that bumps `PROTOCOL_VERSION`, every running VM becomes uncontrollable — no `stop`, no `logs`, no `attach` — contradicting the product promise that sandboxes outlive the app, and manufacturing the `worker-crash` stop reason the design promises to report cleanly. Note the asymmetry with the disk model: refuse-to-boot is correct there because a stale base returns *wrong bytes silently*; a control-protocol mismatch returns no bytes at all, so the same severity is not justified by the same evidence.
- *Fix:* carry a compatibility range (min/max `PROTOCOL_VERSION`) in the handshake and, on out-of-range, degrade to a documented minimal control subset — `vm.get`, `logs`, `stop` — while refusing state-mutating verbs. Pre-1.0 this could be scoped to "same major, warn on minor," which is nearly free.

**IC-M10 — The P0 single-instance fix names a mechanism that does not exist.**
- *Scope:* P0 item 4 (423); Problem statement 2 (23); spike L3.
- Item 4 proposes "Electron `requestSingleInstanceLock` plus holding the `root.qcow2` write lock as the cross-process guarantee." Node has no qcow2 write-lock primitive; QEMU holds that lock only while it runs, and the hazard the spike reproduced (L3) is **app vs. boot test** — two different programs, neither of which is Electron, so `requestSingleInstanceLock` cannot cover it either. P0 ships a fix for the wrong process pair with an unavailable mechanism while Problem 2 calls this "a live hazard today."
- *Fix:* use the lock idiom the design already invented, one phase early: a lockfile or lock socket next to the image, created exclusively (`wx` / bind), containing pid + nonce, released on exit, with stale detection — taken by the app, the boot tests, and (later) the worker. Cross-platform (no `flock`, consistent with line 156's reasoning), covers app-vs-test, and is the same primitive P2 will need.

**IC-M11 — Per-VM workers are justified by a fixable defect, and their cost is unpriced.**
- *Scope:* "Per-VM event-loop isolation" (157); Alternative E (305); Performance (367–371).
- The central process-model argument is "the repo's own measurements show one synchronous host call can starve the mux tunnel for ~10 s." The baseline attributes that stall to a specific cause — a synchronous `execFile*` call on the host freezes the event loop (NET-CONTAINMENT, Gaps). That is a defect with a known fix, presented as a standing law of Node. The worker split itself is independently justified (blast radius, per-VM teardown, crash isolation, rewrite seam) — the false compromise is attributing the decision to an immovable constraint while never pricing what it now pays (N Node runtimes, N heaps, N MITM leaf caches, N proxy buffers, N process spawns) and never committing to fixing the underlying defect.
- *Fix:* restate the justification honestly (isolation and blast radius are the reasons; the stall is an aggravating example); add a lint or test forbidding synchronous `fs`/`child_process` calls in worker hot paths; have the 4-VM acceptance test record per-worker RSS so the cost of N runtimes becomes a number.

**IC-M12 — cloud-init's boot cost is measured, but the retry budgets it invalidates are not.**
- *Scope:* Open Questions (58–59); Guest image changes (265); item 29 (552); Verification (608).
- The baseline documents a *timeout coupling* the new boot cost directly threatens: the host PTY channel retries "60 attempts, 1s interval = 60 s total — covers TCG slow boot," and the guest PTY daemon only opens its port after `multi-user.target` (qemu.md). Recorded slow-path boots are already at the edge: 28.5 s TCG, 34.5–59.4 s WHPX. Add cloud-init and the WHPX path can cross the 60 s window, producing the documented failure class ("PTY daemon inactive", "connect EAGAIN") on a platform the design now claims to support.
- *Fix:* add to the acceptance list: "PTY/serial connect retry budgets and `LOGIN_TIMEOUT`/`SYNC_TIMEOUT` re-verified with cloud-init present on the slowest measured platform (WHPX and TCG)." Prefer deriving the retry budget from the recorded per-platform boot baseline over a hardcoded 60 s; keep an absolute ceiling so a derived budget cannot mask a genuinely hung guest.

### Nits

- **IC-N1** — `meta.json` is "immutable identity" but `vb doctor` "read + repair"s it (180, 223). Name what is repairable (a torn atomic write?) or drop the repair cell.
- **IC-N2** — `vb ssh` depends on `nc -U`, which does not exist on Windows (75, 584). Have `vb` emit a ProxyCommand invoking `vb` itself as a stdio↔socket bridge (`vb __sshbridge <id>`). (Same defect as ZO-M6.)
- **IC-N3** — The operation id from the brief was dropped: the brief asked for "a request/operation id threaded CLI → daemon → log… cheap now and expensive later"; the observability list (40, item 7) omits it. Nearly free with a 6-method RPC surface (272).
- **IC-N4** — The shared MITM CA has no rotation or revocation story (363): nothing about expiry, rotation, or compromise; `rebuild` does not obviously rotate it.
- **IC-N5** — `vb` lives in the same package as Electron, so installing the CLI pulls Electron (Alternative J, 336; item 35, 581). "No second consumer exists" is true for code but not for distribution: `vb` is a second artifact. One line acknowledging `vb` is dev-only until packaging exists.
- **IC-N6** — The handshake carries protocol and build version but not resource-bundle identity (166): a `vb` from a dev checkout can drive a worker from a packaged app with a different QEMU build and firmware set; the base hash catches image drift, nothing catches QEMU drift. Add the resolved QEMU version / manifest digest to the handshake.
- **IC-N7** — Overlay compaction is deferred, leaving only a destructive reclaim (235). Document the manual `qemu-img convert -c` recipe in `vb doctor` output as a non-destructive option before the deferred verb exists.
- **IC-N8** — Seed staleness is invisible (217–218): `create` writes `seed.img` and `start` never regenerates it, so editing user-data silently does nothing until `rebuild`. The "config generation" mechanism (261) is the same idea; add a seed-vs-user-data staleness flag.
- **IC-N9** — Worker self-stats are absent (40, item 21): with no enforced memory caps (254), add worker RSS/fd/stream counts to `vm.get` so the overcommit warning is actionable.

### Closing note (Reviewer 2)

The smallest system that satisfies the document's own claims is close to what is already drawn. The pieces that would move it from "designed" to "self-evident" are subtractive: make reads non-destructive and let the guest contract do the reaping (IC-B1); reuse the socket-bind lock at host scope instead of inventing nothing (IC-B2); specify the runtime dir per platform instead of implying it (IC-B3); split P2 so the rollback claim is true (IC-M2); and make `rebuild` inherit `stop`'s flush (IC-M5). None of these add a subsystem — they remove a hazard the design currently routes around with prose.

---

## Stage 5 synthesis summary

- **Blockers:** ZO-B1 (rebuild discards guest-only state the sync never carries); IC-B1 (reconcile-on-read can kill a healthy VM; reconcile unlocked); IC-B2 (cross-VM arbitration TOCTOU); IC-B3 (durable contract undefined on macOS/Windows).
- **False compromises flagged:** ZO-M1 (host-visible forwards silently deleted), ZO-M2 (idle reclamation vanished), IC-B1/B2/B3, IC-M1 (capacity downgraded to isolation), IC-M3/M4/M5 (stop/rebuild data contracts vs. bridge reality), IC-M9 (handshake hard-refusal), IC-M11 (worker justification), IC-M8 (Windows TCP claim overbroad).
- **Cross-reviewer convergences:** platform gap (ZO-M3 ≈ IC-B3); rebuild data loss (ZO-B1 ≈ IC-M5); `nc -U` dependency (ZO-M6 ≈ IC-N2); rollback claim overstated (ZO-N6 ≈ IC-M2); baseline mis-anchoring (ZO-M7 ≈ IC-M12).
- **Explicitly balanced, do not re-litigate:** Alternatives A–M rejections, directory-as-truth, refuse-on-mismatch, SLIRP deletion, mux framing reuse, single-package boundary test, same-uid trust statement.
