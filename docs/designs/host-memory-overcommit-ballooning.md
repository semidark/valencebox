# Host Memory Overcommit: Free Page Reporting (Decision Record)

* **Author:** Nico Thomaier
* **Status:** Part 1 implemented 2026-12-25; Option B controller implemented + live-verified 2026-12-27 (Rust-only, default-on)
* **Date:** 2026-12-25
* **Related:** `engine-rs/review/REVIEW-2026-12-24.md` (boot-balloon bug `556bede` + controller-gap note `b9b8939`), `sandbox/src/core/arbitration.ts` (overcommit warning), `docs/designs/engine-decoupling-multi-vm.md`, `docs/rewrite/oracle-freeze-build-decoupling.md` (Rust-only doctrine)

## Background

ValenceBox VMs already ship the virtio-balloon device as a bare
`-device virtio-balloon{pci|device}` (TS `sandbox/src/core/qemu.ts:447`,
Rust `engine-rs/crates/vb-qemu/src/args.rs:327`), and QEMU exposes the QMP
`balloon` lever. Host memory overcommit is *permitted* — the start-path
arbitration (`arbitration.ts:147-156`) computes committed memory as
Σ(memMb − balloonFloorMb) and warns "ballooning is cooperative and
unenforced — expect swap/thrash" — but nothing on the host side ever moves
the balloon. There is no controller.

Two facts discovered while fixing the boot-balloon bug (`556bede`):

1. The QMP `balloon` value is the memory the **guest keeps**
   (`num_pages = ram_size − value` in `virtio_balloon_to_target`), not the
   amount reclaimed. A clueless controller can therefore easily do the
   wrong thing.
2. The design intent always anticipated host-driven reclamation: the
   `balloonMinMb → balloonFloorMb` rename (default 512) exists "so dynamic
   reclamation is possible", and arbitration treats `memMb − floor` as the
   elastic share. But no controller was ever built in the TS oracle or the
   Rust port. `VmInstance.setBalloon` has zero callers.

## The Options

### Option A — Free page reporting (chosen, part 1)

Enable QEMU's `free-page-reporting=on` property on the virtio-balloon
device in both implementations. The guest kernel (Ubuntu 24.04, 6.8)
continuously hands QEMU the list of pages the guest no longer uses;
QEMU discards them (madvise) — the host RSS of an idle VM shrinks on its
own and regrows instantly when the guest touches the pages again.

- **Controller-less**: no daemon, no host free-memory target, no RPC.
- **Safe**: the guest never gives up pages it needs, so the OOM-kill
  failure mode of classic ballooning cannot occur. Guest `MemTotal` is
  unaffected (the guest still believes it has `memMb`); only host-side
  backing shrinks.
- **Cheap**: one device property on each side + golden-arg test updates.
- **Caveats**: returned pages are zeroed on their way back (expected for
  private memory); page discards are inhibited during migration/background
  snapshots (we do neither legacy snapshotting nor live migration);
  requires guest kernel ≥ 5.9 for the reporting virtqueue (fine).
- **Effect on the product**: overcommit becomes *enforced at the pages
  level* without a policy loop — idle VMs stop holding host RAM they do
  not need, which is the "machines shrink and grow" behavior the user
  remembers from Proxmox-class VMMs, minus the active controller.

### Option B — Host auto-balloon controller (chosen, part 2, Rust-only)

A Proxmox-style policy loop, but **worker-embedded**: every `vb-workerd`
worker owns its VM's single-client QMP chardev, reads host memory pressure
in-process, reads the guest's balloon stats, and drives its own balloon.
No daemon, no new IPC, no new trust surface; the worker already owns the
only path that can move the balloon.

- **Rust-only by product decision** (oracle freeze, `docs/rewrite/oracle-freeze-build-decoupling.md`): the TS oracle does NOT implement this feature; the parity matrix gains a dated appendix.
- **Default-enabled** per user decision; per-VM bound stays `balloonFloorMb` (target ∈ [floor, memMb]).
- **Signals:** host pressure = `/proc/meminfo` `MemAvailable/MemTotal`; guest usage = QEMU balloon stats queue (`guest-stats-polling-interval=10` on the device line, read per cycle via `qom-get guest-stats`), cross-checked with `query-balloon` `actual`. **`MemTotal` is dynamic under inflation in this stack** (boot-balloon evidence): guest stats are the usage signal, `actual` is the guest's current total.
- **Safety:** guest reserve (never reclaim below `used + reserve`), step ≤ `stepMb`/cycle, hysteresis band (no flapping), never inflate without a fresh stats sample, nothing persisted across QEMU restart (balloon resets to full memory).
- **Companion safety valve:** `deflate-on-oom=on` device property — a cornered guest steals pages back instead of OOM-killing.
- **Costs/limits:** classic ballooning can still OOM the guest if the guest genuinely needs more than it reports — mitigated by the reserve + step limits; no cross-VM fairness (documented later extension).

#### Shared contract (coordinators' integration API — implement exactly this)

**Config** (new `balloon` block, `vb-config`; guest size / floor come from the spec as today):

```jsonc
"balloon": { "enabled": true, "pollMs": 15000, "stepMb": 256,
             "hostLowWatermarkPct": 25, "hostHighWatermarkPct": 10,
             "guestReserveMb": 256, "logAdjustments": true }
```

- Defaults as shown; fail-closed validation: object required when present
  (absent = defaults), unknown keys inside the block = error, wrong types =
  error, `pollMs`/`stepMb`/`guestReserveMb` must be ≥ 1,
  `hostLowWatermarkPct` ∈ 1..=100, `hostHighWatermarkPct` ∈ 0..=99 and
  strictly `low > high` (else error).
- `enabled: false` → controller task does not start; the device-line
  properties stay on unconditionally (stats are cheap and diagnostic).

**New crate `vb-balloon`** (pure policy, no IO — workspace member; the
worker depends on it):

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BalloonConfig {
    pub enabled: bool,
    pub poll_ms: u64,
    pub step_mb: u64,
    pub host_low_watermark_pct: u32,   // pressure ≥ this → give everything back
    pub host_high_watermark_pct: u32,  // pressure ≤ this → reclaim
    pub guest_reserve_mb: u64,
    pub log_adjustments: bool,
}

pub struct HostSample { pub mem_total_kb: u64, pub mem_available_kb: u64 }
pub struct GuestSample { pub actual_mb: u64, pub available_mb: u64 } // actual = query-balloon

pub enum BalloonAction { Hold, MoveTo { target_mb: u64 } }

/// Deterministic. `host`/`guest` None → Hold (never inflate blind).
pub fn next_target(
    cfg: &BalloonConfig, floor_mb: u64, mem_mb: u64, current_mb: u64,
    host: Option<&HostSample>, guest: Option<&GuestSample>,
) -> BalloonAction;
```

Policy rules (all enforced in the pure function, property-tested):
1. `host`/`guest` None → Hold. Host read failure and missing/freshness-failed
   guest stats both enter through this.
2. `pressure = mem_available / mem_total`.
3. Desired: `pressure >= low/100` → `mem_mb` (deflate fully); `pressure <=
   high/100` → `clamp(saturating_sub(actual, available) + reserve, floor, mem_mb)`
   (used + reserve, never below floor, never above mem); else → `current`
   (hysteresis band, no cooldown timer — the band + step limit is the
   anti-flap mechanism).
4. `stepped = move_towards(current, desired, step_mb)`; return
   `MoveTo(stepped)` iff `stepped != current`, else `Hold`.
5. Invariants for property tests: `floor <= target <= mem_mb`; any MoveTo is
   within `step_mb` of current; while reclaiming, `target >= used + reserve`
   (modulo the `floor` clamp, which only raises it); monotone rising
   pressure never *raises* the target — equivalently never decreases the
   reclaim amount (`mem_mb − target`); holds strictly from the two canonical
   states (boot full-memory, steady reclaim); the only pointwise exception
   is a safe deflate when `current` sits below `used + reserve` while
   pressure crosses out of the reclaim zone. Bursting/noise stays bounded.

**Device line** (`vb-qemu/src/args.rs`, Rust-only; TS line untouched):
`virtio-balloon{suffix},id=vb-balloon,free-page-reporting=on,deflate-on-oom=on,guest-stats-polling-interval=10`
→ golden fixture updates at all balloon sites.

**QMP surface** (`vb-qmp-io/src/io.rs`): add `guest_stats(timeout_ms)` —
`qom-get` on `/machine/peripheral/vb-balloon` property `guest-stats`
(fallback path `vb-balloon`), returning `(last_update_ms, available_mb)`;
plus keep `set_balloon`/`query_balloon`. Real QEMU reply shape
(`docs/interop/virtio-balloon-stats.rst` at the pinned QEMU): top-level
`last-update` — host wall-clock **seconds** since the epoch, 0 while the
guest has never polled (multiply by 1000 for the ms-based freshness math) —
and the stat keys nested under `stats`, whose `stat-available-memory` value
is in **bytes** (→ whole MB, floor). (An earlier draft of this contract
named top-level `stat-last-update`/`stat-available` in KiB — wrong: no QEMU
version emits those names, and the parser built from it failed every cycle
against real QEMU.) Sample counts as "fresh" iff `last-update` within
3 × polling interval and `stats.stat-available-memory` present.

**Controller task** (`vb-workerd`): spawned like `stats_task`, interval
`pollMs`; per cycle: read host pressure (`/proc/meminfo` on unix;
`#[cfg(windows)]` → None → Hold with a logged warning — win32 verification
is banked), `guest_stats()` + `query_balloon` (actual) with bounded retries;
run `next_target` with `current_mb` = last applied target (initial = `mem_mb`,
balloon unset at boot); on MoveTo call `set_balloon`; confirm via
`query-balloon` next cycle (tolerance ≥ 16 MB — QEMU page rounding), log +
self-heal on mismatch (bounded retries, else Hold). Adjustments logged
(reason, pressure %, actual, available, target) when `logAdjustments`.
`floor_mb` = spec `balloonFloorMb`. Host pressure source behind a small
trait so integration tests inject samples.

**Integration tests** (after the above lands): worker-level with the existing
fake-QEMU pattern — scripted `qom-get`/`balloon` responses + injected pressure
samples; assert the `set_balloon` sequence, hold paths (no stats, stale
stats, host read failure), and task death with the worker. One real scratch-VM
boot smoke: stats arrive fresh, floor-honoring inflate/deflate round-trip with
guest MemTotal moving. Disposable scratch only.

## Decision

**Part 1 (now):** enable `free-page-reporting=on` on the virtio-balloon
device in **both** the TS oracle and the Rust port, so the two keep
byte-parity on the emitted QEMU args. No new config knob in this part —
the property is on unconditionally; a knob can be added later if a
workload ever needs it off. Guests keep full `memMb`; host memory
undercommit improves automatically.

**Part 2 (implemented, 2026-12-27, Rust-only):** the Option B controller
per the §Option B spec above — worker-embedded, default-enabled, with
`balloonFloorMb` honored as its lower bound (this is why the floor stays
in the spec and the plan structs). The arbitration warning is revised once
the controller lands (noted in the review appendix).

## Implementation

- TS: `sandbox/src/core/qemu.ts:447` → `-device virtio-balloon{suffix},free-page-reporting=on`
- Rust: `engine-rs/crates/vb-qemu/src/args.rs:327` → `format!("virtio-balloon{suffix},free-page-reporting=on")`
- Golden-arg fixtures updated on both sides (`sandbox/test/golden-args.unit.ts`,
  `engine-rs/crates/vb-qemu/tests/golden.rs`).
- Verification: golden/unit suites on both sides, full `cargo test --workspace`,
  then a live boot check that (a) the device line is applied and the guest
  negotiates `VIRTIO_BALLOON_F_REPORTING` (bit 5) and (b) host QEMU RSS of an
  idle VM drops after the guest touches and frees memory.

## Verification (live, 2026-12-25, Linux/KVM scratch VM `fpr`)

- QEMU argv carries `-device virtio-balloon-device,free-page-reporting=on`.
- Guest `features` shows bit 5 set (VIRTIO_BALLOON_F_REPORTING negotiated);
  guest `MemTotal` stays 4009944 kB (full `memMb` of 4 GiB).
- Host QEMU RSS cycle: idle **497 MB** → guest touched 1.8 GiB in tmpfs →
  **2293 MB** → guest deleted the file → back to **497 MB within ~15 s**.
  Idle, untouched guest memory is returned to the host automatically; touched
  memory is reported as soon as the guest frees it.
- Gates: sandbox `test:unit` (incl. golden-args) exit 0; `cargo test
  --workspace` exit 0 (134 suites); clippy `--workspace --all-targets -D
  warnings` clean.

## Verification (Option B, live, 2026-12-27, Linux/KVM scratch VMs `ball1`/`ball2`)

Host `frmwrk01` (Fedora 43, AMD Strix Halo, 128 GB unified RAM, KVM accel).
Staged assets built in-worktree with the pinned toolchain: QEMU **11.1.4**
(`scripts/qemu.version`, tarball sha256 verified, `MANIFEST.json`
`builtAt 2026-12-27T15:09:28Z` — built via the podman-docker shim, `docker`
hardcoded in `scripts/build-qemu.sh`/`build-guest.sh` without edits) +
Ubuntu 24.04 amd64 guest images (`root.qcow2`, `vmlinuz.bin`,
`initramfs.bin`, `vm-debug` key, `base-manifest.json`).

Driven via CONFIG only (no host load): both VMs
`memMb 4096`, `balloonFloorMb 1536`, `stepMb 4096`, `guestReserveMb 64`,
`logAdjustments true`; host pressure sat at ~20-22 % throughout
(`MemAvailable/MemTotal` on the idle-ish host).

- **Fresh stats:** neither worker.log shows a single `stats stale` /
  `stats unavailable` / `host pressure unavailable` line — every move ran on
  a fresh `guest-stats` sample (QEMU `guest-stats-polling-interval=10`).
- **Inflate leg** (`ball1`, watermarks `hostLow=100`/`hostHigh=99` →
  pressure ≤ high → reclaim toward used+reserve). Worker log:
  ```
  balloon: controller start (poll 120000ms, floor 1536MiB, mem 4096MiB)
  balloon move: inflate: reclaim guest used + reserve (pressure 22%, actual 4096MiB, available 3658MiB, target 1536MiB)
  balloon move: step toward target (pressure 20%, actual 2377MiB, available 0MiB, target 2441MiB)
  balloon move: inflate: reclaim guest used + reserve (pressure 21%, actual 2441MiB, available 548MiB, target 1957MiB)
  balloon move: step toward target (pressure 21%, actual 1957MiB, available 59MiB, target 1962MiB)
  balloon move: inflate: reclaim guest used + reserve (pressure 21%, actual 1968MiB, available 67MiB, target 1965MiB)
  balloon move: inflate: reclaim guest used + reserve (pressure 22%, actual 1965MiB, available 1575MiB, target 1536MiB)
  ```
- **Round trip:** QMP `actual` (the controller's guest-total signal) moved
  **4096 → 2377 → 2441 → 1957 → 1962 → 1968 → 1965 → 1536 MiB** — inflate and
  deflate in both directions. The 2377→2441 step is the guardrail: the guest
  reported 0 available under a 1.5 GiB shmem load, so `used + reserve`
  raised the target back toward `mem`. That cycle also exercised the
  confirmation machinery: the armed 1536 target went unconformed against
  `actual 2377` (> 16 MiB tolerance) and was re-armed while the policy
  re-derived the target from the fresh sample — the bounded
  confirmation/mismatch path the design specifies. Guest-visible memory
  moved with it: the same `free -m` read showed `Mem: 3915 total, 3856 used`
  with `MemAvailable` dipped to **59-67 MB** at the deepest inflation (from
  3.6-3.8 GB idle), and recovered once the shmem load was freed.
- **Floor honoring:** every `balloon move` target is ≥ 1536 MiB; the clamp
  binds exactly — cycle 1 (idle guest: used+reserve ≈ 500 MiB) and the final
  cycle both land on **1536 = balloonFloorMb**, never below.
- **Deflate leg / watermark flip** (`ball2`, watermarks flipped to
  `hostLow=1`/`hostHigh=0` → pressure ≥ low → give everything back; fresh
  boot, balloon at `mem`): the guest allocated **2.5 GiB shmem**; across
  5+ cycles after the load the controller logged only
  `balloon: controller start (poll 15000ms, floor 1536MiB, mem 4096MiB)` and
  **zero** `balloon move` lines — target stayed `mem`, guest `MemTotal`
  constant **4009944 kB**, `MemAvailable` 1.16 GB. Same-class guest load
  that `ball1`'s reclaim band squeezed to the floor.
- **MemTotal observability (negative result, documented):** `/proc/meminfo`
  `MemTotal` stayed **4009944 kB** (full `memMb`) across all live moves on
  both VMs — live virtio-balloon moves squeeze `MemFree`/`MemAvailable`, not
  `MemTotal`. A guest-visible `MemTotal` drop is only reachable via a
  **boot-time** balloon set (the 556bede boot-balloon evidence) — the
  finished controller is stats-gated ("never inflate without a fresh stats
  sample") and cannot move before the guest kernel has sized its memory, so
  this smoke reports `MemTotal` as intentionally static under controller
  moves, with the QMP `actual`/guest `MemAvailable` as the moving signals.
- **Engine behavior observed (not a balloon defect):** QEMU is launched with
  `-no-reboot` by design; a guest-initiated `reboot` tears the VM down
  (`pty: chardev closed (child exited)` → `balloon: QMP gone (QMP run loop
  stopped) — controller ends`), and the worker then keeps the VM in
  `starting` state until `vb stop`. The controller's teardown path and the
  absence of further moves after QMP loss were both observed as designed.
- No engine code changed in this round: the smoke ran the merged tree tip
  (44c08a1, `docs(balloon): close the QmpIo drop-deadlock follow-up`), so no
  cargo/clippy gate re-run was required.

## Follow-ups

- **QmpIo drop-deadlock on panic** (found by the Option B integration suite) —
  **fixed 2026-12-27**: the run loop now runs on its own named thread
  (`vb-qmp-io`), the house pattern of `vb-mux-io`/`vb-egress-io`, so dropping
  the caller's runtime never waits for it and the drop-order cycle cannot
  form. The "exit on channel close" half was already true — the real cycle was
  field-drop order: `Runtime::drop` blocked on the blocking-pool task while
  the last command sender sat, unreachable, in the same struct (observed as a
  25-min hung test binary with threads parked in `accept()`). Regression
  suite: `vb-qmp-io/tests/drop_teardown.rs` (verified to fail against the
  pre-fix code). The Drop guard in `vb-workerd/tests/balloon_integration.rs`
  stays as clean-shutdown hygiene.
- **win32 host pressure**: controller Holds with a logged warning on Windows
  (`NoHostPressure`); real `GlobalMemoryStatusEx` source + hardware
  verification banked with the other win32 items.
