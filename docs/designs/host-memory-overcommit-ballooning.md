# Host Memory Overcommit: Free Page Reporting (Decision Record)

* **Author:** Nico Thomaier
* **Status:** Decided — Part 1 implemented 2026-12-25
* **Date:** 2026-12-25
* **Related:** `engine-rs/review/REVIEW-2026-12-24.md` (boot-balloon bug `556bede` + controller-gap note `b9b8939`), `sandbox/src/core/arbitration.ts` (overcommit warning), `docs/designs/engine-decoupling-multi-vm.md`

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

### Option B — Host auto-balloon controller (future, not now)

A Proxmox-style policy loop: a host-side owner watches host
`MemAvailable`, inflates idle VMs toward `balloonFloorMb` via each
worker's QMP when the host runs low, and deflates when pressure eases.
Guest usage would come from the balloon stats queue
(`guest-stats-polling-interval` + `guest-stats`, already wired into the
QMP surface).

- True host-level memory manager (can reclaim memory from *many* VMs into
  the host pool), at the cost of: no central daemon exists by design, so
  the policy owner + a new worker RPC verb must be designed; classic
  ballooning plus DEFLATE_ON_OOM can still OOM the guest if the host
  inflates harder than the guest's true working set; more moving parts
  than Option A.

## Decision

**Part 1 (now):** enable `free-page-reporting=on` on the virtio-balloon
device in **both** the TS oracle and the Rust port, so the two keep
byte-parity on the emitted QEMU args. No new config knob in this part —
the property is on unconditionally; a knob can be added later if a
workload ever needs it off. Guests keep full `memMb`; host memory
undercommit improves automatically.

**Part 2 (later, when wanted):** the Option B controller on top, with
`balloonFloorMb` honored as its lower bound (this is why the floor stays
in the spec and the plan structs). The arbitration warning stays until a
controller exists.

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
