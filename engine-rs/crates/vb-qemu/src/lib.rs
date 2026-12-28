// ValenceBox QEMU command-line/argument builder (vb-qemu).
//
// Transport-independent mirror of the TS oracles:
//   - sandbox/src/core/qemu.ts        — `buildArgs` (instance preamble +
//                                        static construction), `-nic none`
//                                        containment shape, mux
//                                        chardev/virtserialport, virtio-blk
//                                        `-blockdev` graph with by-id serials,
//                                        direct kernel boot, `-fw_cfg` entries,
//                                        `reboot=t` on microvm;
//   - sandbox/src/core/guest-profile.ts — machine selection (microvm x86-64 +
//                                        HW accel, pc i440fx x86-64 + TCG,
//                                        virt aarch64), `cpu_for` (host/max),
//                                        `virtio_suffix` (-device/-pci),
//                                        `select_guest` (Apple Silicon);
//   - sandbox/src/core/transports.ts    — transport allocation *shapes* (Unix
//                                        socket vs loopback TCP), rendered to
//                                        chardev/socket strings.
//
// Hard boundary: `#![no_std]` + alloc-only, `#![forbid(unsafe_code)]` — no
// process spawning, filesystem, environment, socket binding, clock or async
// runtime is reachable from this crate. Host probes (e.g. `/dev/kvm`
// accessibility and the WHPX `-incoming defer` probe) are injected facts; the
// accelerator candidate list is resolved from those facts by plain functions
// (`resolve_accels`), preserving the "`tcg,thread=multi` appended last"
// invariant of the TS `resolveAccels`.
//
// Keys: `build_qemu_args` reproduces the static TS `buildArgs` argv vector
// (golden-tested per profiled scenario); `ProcessEnv::build` prepends the
// instance-level preamble (`-S`, `-accel` list, `-qmp`, `-serial`, `-L`).
// Owns no process; the caller spawns.
#![no_std]
#![forbid(unsafe_code)]
extern crate alloc;

pub mod args;
pub mod profile;
pub mod transport;

pub use args::{
    build_kernel_cmdline, build_qemu_args, escape_option_value, fw_cfg_entry, GuestProfile,
    ProcessEnv, QemuOptions,
};
pub use profile::{
    active_accel, cpu_for, extra_cmdline, machine_arg, machine_for, machine_for_resolved,
    resolve_accels, select_guest, virtio_suffix, Accel, Arch, Machine,
};
pub use transport::Transport;
