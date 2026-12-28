//! Guest arch, accelerator and machine-type selection — mirror of
//! `sandbox/src/core/guest-profile.ts` plus the accel resolution of
//! `QemuProcess.resolveAccels` in `sandbox/src/core/qemu.ts`.
//!
//! Pure and injectable: the availability of a hardware accelerator is an
//! *input* (the host probe — `/dev/kvm` access, HVF host arch, WHPX probe —
//! lives in the caller; nothing here touches the filesystem or spawns a
//! process). The single invariant of the TS oracle is preserved verbatim:
//! `tcg,thread=multi` is always appended **last** in the candidate list.
//!
//! C-18: the Windows WHPX probe now exists caller-side (the worker's
//! `detect_hw_accel` ports the oracle's `checkWhpx` — staged QEMU +
//! `-accel whpx -incoming defer`, parked at timeout = available), so a
//! Windows host with the Windows Hypervisor Platform enabled resolves
//! `Some(Accel::Whpx)` instead of being silently forced to TCG; a forced
//! `"whpx"` config commits exactly when the probe detected it (this crate's
//! `resolve_accels` rule, unchanged and golden-tested).

use crate::alloc::vec;
use crate::alloc::vec::Vec;

/// Guest architecture (the TS `GuestArch` from `sandbox/src/config.ts`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arch {
    X86_64,
    Aarch64,
}

/// QEMU accelerators as emitted on the command line. `TcgThreaded` is the
/// only always-available member and is always the final fallback candidate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Accel {
    Kvm,
    Hvf,
    Whpx,
    TcgThreaded,
}

impl Accel {
    /// QEMU `-accel` argument value (exact string from the TS oracles).
    pub fn as_str(self) -> &'static str {
        match self {
            Accel::Kvm => "kvm",
            Accel::Hvf => "hvf",
            Accel::Whpx => "whpx",
            Accel::TcgThreaded => "tcg,thread=multi",
        }
    }
}

/// QEMU machine type (the TS `"microvm" | "pc" | "virt"` union).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Machine {
    Microvm,
    Pc,
    Virt,
}

/// Mirror of `GuestProfile.machineFor(accel)` in the TS oracle:
/// x86-64 selects microvm for every hardware accelerator, `pc` (i440fx) under
/// the TCG fallback; aarch64 is always `virt`.
pub fn machine_for(arch: Arch, accel: &str) -> Machine {
    match arch {
        Arch::X86_64 => {
            if accel == "tcg,thread=multi" {
                Machine::Pc
            } else {
                Machine::Microvm
            }
        }
        Arch::Aarch64 => Machine::Virt,
    }
}

/// `-machine` argument value: `virt` on aarch64 carries `gic-version=3` so the
/// PL011 UART survives (the `-nodefaults` skip is `args.rs`'s concern).
pub fn machine_arg(machine: Machine, arch: Arch) -> &'static str {
    match (machine, arch) {
        (Machine::Virt, Arch::Aarch64) => "virt,gic-version=3",
        (Machine::Virt, Arch::X86_64) => "virt",
        (Machine::Pc, _) => "pc",
        (Machine::Microvm, _) => "microvm",
    }
}

/// Mirror of `GuestProfile.cpuFor(accel)`: hardware accelerators expose the
/// native ISA (`host`), TCG uses `max`. WHPX included per the TS comment —
/// the pinned QEMU 11.1.4 accepts `-cpu host` under WHPX.
pub fn cpu_for(arch: Arch, accel: &str) -> &'static str {
    match arch {
        Arch::X86_64 => {
            if matches!(accel, "kvm" | "hvf" | "whpx") {
                "host"
            } else {
                "max"
            }
        }
        Arch::Aarch64 => {
            if accel == "hvf" {
                "host"
            } else {
                "max"
            }
        }
    }
}

/// Mirror of `GuestProfile.virtioSuffix(machine)`: microvm uses MMIO
/// (`virtio-*-device`), pc and virt use the PCI bus (`virtio-*-pci`).
pub fn virtio_suffix(machine: Machine) -> &'static str {
    if machine == Machine::Microvm {
        "-device"
    } else {
        "-pci"
    }
}

/// Mirror of `GuestProfile.extraCmdline(machine)`: microvm needs `reboot=t`.
pub fn extra_cmdline(machine: Machine) -> Option<&'static str> {
    if machine == Machine::Microvm {
        Some("reboot=t")
    } else {
        None
    }
}

/// Mirror of `QemuProcess.resolveAccels(override, availability)`.
///
/// `override_accel` is the config value (`"auto"` behaves like unset —
/// detection; `"tcg"` forces the pure fallback). `available_hw` is the
/// *detected* available hardware accelerator or `None`. Every returned list
/// ends in `tcg,thread=multi`.
pub fn resolve_accels(
    override_accel: Option<&str>,
    available_hw: Option<Accel>,
) -> Vec<Accel> {
    match override_accel {
        // "auto" (and unset) mean detection: available hardware first, TCG
        // fallback appended last.
        None | Some("auto") => {
            let mut accels: Vec<Accel> = Vec::new();
            if let Some(hw) = available_hw {
                accels.push(hw);
            }
            accels.push(Accel::TcgThreaded);
            accels
        }
        Some("tcg") => vec![Accel::TcgThreaded],
        // A forced name (e.g. "kvm"/"hvf"/"whpx") commits only when it is the
        // *detected* available accelerator; otherwise it degrades to the TCG
        // fallback.
        Some(forced) => {
            if let Some(hw) = available_hw {
                if hw.as_str() == forced {
                    return vec![hw, Accel::TcgThreaded];
                }
            }
            vec![Accel::TcgThreaded]
        }
    }
}

/// Effective accelerator for `cpu_for`/machine selection: the first concrete
/// candidate, defaulting to the forced TCG fallback.
pub fn active_accel(accels: &[Accel]) -> &str {
    accels.first().map(|a| a.as_str()).unwrap_or("tcg,thread=multi")
}

/// Mirror of `selectGuest` (`sandbox/src/core/guest-profile.ts`): an explicit
/// config guest wins; otherwise Apple Silicon auto-selects aarch64 when both
/// the qemu-system-aarch64 binary and arm64 guest images are staged (injected
/// as the `apple_silicon_with_aarch64_assets` flag — resolving that requires
/// the host platform plus an fs probe, both outside this pure crate).
pub fn select_guest(
    config_guest: Option<Arch>,
    apple_silicon_with_aarch64_assets: bool,
) -> Arch {
    match config_guest {
        Some(arch) => arch,
        None if apple_silicon_with_aarch64_assets => Arch::Aarch64,
        None => Arch::X86_64,
    }
}

/// Convenience for tests/callers: resolve the machine from a resolved accel
/// list, exactly as the instance-level TS `buildArgs` does.
pub fn machine_for_resolved(profile_arch: Arch, accels: &[Accel]) -> Machine {
    machine_for(profile_arch, active_accel(accels))
}
