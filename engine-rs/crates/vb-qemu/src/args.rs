//! Deterministic QEMU argv construction — mirror of the static
//! `QemuProcess.buildArgs` plus the instance-level preamble of
//! `QemuProcess.buildArgs` (freeze flag, `-accel` list, `-qmp`, `-serial`,
//! `-L firmwareDir`) from `sandbox/src/core/qemu.ts`.
//!
//! Pure: `build_qemu_args` mirrors the static TS method 1:1 (including
//! argument order), and `build_process_args` reproduces the instance-level
//! preamble that precedes it. The two are split exactly like the TS oracle so
//! golden vectors for the static layer stay independent of transport
//! allocation.

use crate::alloc::format;
use crate::alloc::string::{String, ToString};
use crate::alloc::vec;
use crate::alloc::vec::Vec;
use crate::profile::{
    active_accel, cpu_for, extra_cmdline, machine_arg, virtio_suffix, Accel, Arch, Machine,
};
use crate::profile::resolve_accels;
use crate::transport::Transport;

/// Default kernel-cmdline appended bits for `tunnel_loss` (TS
/// `opts.tunnelLoss ?? "poweroff"`).
pub const DEFAULT_TUNNEL_LOSS: &str = "poweroff";

/// Guest-profile defaults/callable mirror of the TS `GuestProfile` object.
#[derive(Clone, Debug)]
pub struct GuestProfile {
    pub arch: Arch,
    /// Profile-level kernel cmdline (e.g. the Ubuntu 24.04 console=/root=
    /// string the TS `x86_64Profile.kernelCmdline` carries). Used only as a
    /// caller-facing default; the arg builder emits cmdlines from
    /// `QemuOptions::kernel_cmdline`.
    pub kernel_cmdline: &'static str,
    pub root_image: Option<String>,
    pub workspace_image: Option<String>,
    pub kernel: Option<String>,
    pub initrd: Option<String>,
}

impl GuestProfile {
    /// `x86_64Profile()` from guest-profile.ts: Ubuntu 24.04 console=ttyS0.
    pub fn x86_64(
        root_image: impl Into<String>,
        workspace_image: impl Into<String>,
        kernel: Option<String>,
        initrd: Option<String>,
    ) -> GuestProfile {
        GuestProfile {
            arch: Arch::X86_64,
            kernel_cmdline: "console=ttyS0 root=/dev/disk/by-id/virtio-vbroot rootwait \
                             rootfstype=ext4 rw quiet systemd.show_status=0 \
                             systemd.log_level=err systemd.journald.forward_to_console=0 \
                             noresume",
            root_image: Some(root_image.into()),
            workspace_image: Some(workspace_image.into()),
            kernel,
            initrd,
        }
    }

    /// `aarch64Profile()` from guest-profile.ts: ARM serial console ttyAMA0.
    pub fn aarch64(
        root_image: impl Into<String>,
        workspace_image: impl Into<String>,
        kernel: Option<String>,
        initrd: Option<String>,
    ) -> GuestProfile {
        GuestProfile {
            arch: Arch::Aarch64,
            kernel_cmdline: "console=ttyAMA0 root=/dev/disk/by-id/virtio-vbroot rootwait \
                             rootfstype=ext4 rw quiet systemd.show_status=0 \
                             systemd.log_level=err systemd.journald.forward_to_console=0 \
                             noresume",
            root_image: Some(root_image.into()),
            workspace_image: Some(workspace_image.into()),
            kernel,
            initrd,
        }
    }

    /// Mirror of `GuestProfile.machineFor(accel)`.
    pub fn machine_for(&self, accel: &str) -> Machine {
        crate::profile::machine_for(self.arch, accel)
    }

    /// Mirror of `GuestProfile.cpuFor(accel)`.
    pub fn cpu_for(&self, accel: &str) -> &'static str {
        crate::profile::cpu_for(self.arch, accel)
    }

    /// Mirror of `GuestProfile.virtioSuffix(machine)`.
    pub fn virtio_suffix(&self, machine: Machine) -> &'static str {
        crate::profile::virtio_suffix(machine)
    }
}

/// Everything the arg builder needs that the *caller* resolved beforehand
/// (paths, kernel command line, relay ports, transports). Field names follow
/// the TS `QemuOptions`; paths are injected, never discovered.
#[derive(Clone, Debug)]
pub struct QemuOptions {
    pub memory_mb: u32,
    pub smp: u32,
    pub kernel: Option<String>,
    pub initrd: Option<String>,
    pub kernel_cmdline: Option<String>,
    pub root_image: Option<String>,
    pub workspace_image: Option<String>,
    pub base_image: Option<String>,
    pub seed_image: Option<String>,
    pub share_port: Option<u32>,
    pub proxy_port: Option<u32>,
    pub proxy_token: Option<String>,
    pub proxy_secrets: Option<String>,
    pub share_config_file: Option<String>,
    pub mitm_ca_file: Option<String>,
    pub tunnel_loss: Option<String>,
}

impl Default for QemuOptions {
    /// Matches the TS golden-test `buildOpts` defaults (memoryMB: 512,
    /// smp: 2) so empty invocation passes behave like the oracle.
    fn default() -> Self {
        QemuOptions {
            memory_mb: 512,
            smp: 2,
            kernel: None,
            initrd: None,
            kernel_cmdline: None,
            root_image: None,
            workspace_image: None,
            base_image: None,
            seed_image: None,
            share_port: None,
            proxy_port: None,
            proxy_token: None,
            proxy_secrets: None,
            share_config_file: None,
            mitm_ca_file: None,
            tunnel_loss: None,
        }
    }
}

/// QEMU option-value escaping (H-19). Inside a comma-separated QEMU option
/// value (`-blockdev`, `-fw_cfg`, `-chardev`, `-qmp`, `-serial`, …) a literal
/// `,` must be **doubled** (`,,`) so the option parser treats it as one
/// comma in the value instead of a key/value separator. Every interpolated
/// *path* is run through this before being spliced into an option string, so
/// a workspace/image path containing `,` cannot break the launch or inject
/// extra options. Plain argv values that QEMU takes verbatim (`-kernel`,
/// `-initrd`, `-L`, `-append`, `-machine`) are NOT option-parsed and are
/// therefore left untouched.
pub fn escape_option_value(value: &str) -> String {
    value.replace(',', ",,")
}

/// fw_cfg entry value: `name=<opt/org.valencebox.*>,file=<path>` (TS pushes
/// `-fw_cfg` followed by this string). The `file` path is comma-escaped
/// (H-19): fw_cfg values are comma-separated option strings.
pub fn fw_cfg_entry(name: &str, file: &str) -> String {
    format!("name={name},file={}", escape_option_value(file))
}

/// Kernel cmdline assembly, mirroring the TS `-append` block:
///
/// 1. machine extra cmdline first (`reboot=t` on microvm),
/// 2. the caller's base cmdline,
/// 3. `valencebox.proxy_port`/`proxy_token` (+`secrets`) when both port and
///    token are present (proxy config rides the cmdline; share config rides
///    fw_cfg),
/// 4. `valencebox.share_port` (guest mux relay port),
/// 5. `valencebox.tunnel_loss=<action>` always (`poweroff` default).
pub fn build_kernel_cmdline(
    base: &str,
    extra: Option<&str>,
    proxy_port: Option<u32>,
    proxy_token: Option<&str>,
    proxy_secrets: Option<&str>,
    share_port: Option<u32>,
    tunnel_loss: &str,
) -> String {
    let mut cmdline = String::new();
    if let Some(extra) = extra {
        cmdline.push_str(extra);
        cmdline.push(' ');
    }
    cmdline.push_str(base);
    if let (Some(port), Some(token)) = (proxy_port, proxy_token) {
        cmdline.push_str(&format!(" valencebox.proxy_port={port} valencebox.proxy_token={token}"));
        if let Some(secrets) = proxy_secrets {
            cmdline.push_str(&format!(" valencebox.secrets={secrets}"));
        }
    }
    if let Some(port) = share_port {
        cmdline.push_str(&format!(" valencebox.share_port={port}"));
    }
    cmdline.push_str(&format!(" valencebox.tunnel_loss={tunnel_loss}"));
    cmdline
}

/// Static-layer build — exact mirror of the TS static `QemuProcess.buildArgs(
/// opts, machineType, resolvedAccel, ptyTransport, muxTransport)`. `resolved`
/// is `Some(accel)` in the golden vectors; when `None` the forced fallback
/// `tcg,thread=multi` is used for `cpu_for`. Ordering is significant and
/// golden-tested.
pub fn build_qemu_args(
    profile: &GuestProfile,
    opts: &QemuOptions,
    machine: Machine,
    resolved: Option<&str>,
    pty: Option<&Transport>,
    mux: Option<&Transport>,
) -> Vec<String> {
    let arch = profile.arch;
    let accel = resolved.unwrap_or("tcg,thread=multi");
    let mut args: Vec<String> = vec![
        "-machine".into(),
        machine_arg(machine, arch).to_string(),
        "-m".into(),
        opts.memory_mb.to_string(),
        "-smp".into(),
        opts.smp.to_string(),
        "-no-user-config".into(),
        "-nographic".into(),
        "-no-reboot".into(),
    ];
    // -nodefaults is safe for pc and microvm (built-in serial devices survive)
    // but strips the PL011 UART from -machine virt (aarch64). Skip it for virt.
    if machine != Machine::Virt {
        args.push("-nodefaults".into());
    }
    args.push("-cpu".into());
    args.push(cpu_for(arch, accel).to_string());

    let kernel = opts.kernel.clone().or_else(|| profile.kernel.clone());
    if let Some(k) = kernel {
        args.push("-kernel".into());
        args.push(k);
    }
    let initrd = opts.initrd.clone().or_else(|| profile.initrd.clone());
    if let Some(i) = initrd {
        args.push("-initrd".into());
        args.push(i);
    }
    if let Some(base) = &opts.kernel_cmdline {
        let cmdline = build_kernel_cmdline(
            base,
            extra_cmdline(machine),
            opts.proxy_port,
            opts.proxy_token.as_deref(),
            opts.proxy_secrets.as_deref(),
            opts.share_port,
            opts.tunnel_loss.as_deref().unwrap_or(DEFAULT_TUNNEL_LOSS),
        );
        args.push("-append".into());
        args.push(cmdline);
    }

    // fw_cfg entries: sensitive guest boot config outside the visible cmdline.
    if let Some(cfg) = &opts.share_config_file {
        args.push("-fw_cfg".into());
        args.push(fw_cfg_entry("opt/org.valencebox.config", cfg));
    }
    if let Some(ca) = &opts.mitm_ca_file {
        args.push("-fw_cfg".into());
        args.push(fw_cfg_entry("opt/org.valencebox.mitm-ca", ca));
    }

    let suffix = virtio_suffix(machine);
    let blk = format!("virtio-blk{suffix}");

    // Block graph via -blockdev. Device ORDER is guest device order:
    // root=/dev/vda, workspace=/dev/vdb, seed=/dev/vdc (seed attaches last so
    // the fixed names never shift). Every disk carries a virtio serial= so the
    // guest resolves via /dev/disk/by-id/virtio-<serial>.
    let root_img = opts.root_image.clone().or_else(|| profile.root_image.clone());
    if let Some(root) = root_img {
        if let Some(base) = &opts.base_image {
            // Explicit read-only base node under the writable overlay.
            args.push("-blockdev".into());
            args.push(format!(
                "driver=file,node-name=vb-root-base,filename={},read-only=on",
                escape_option_value(base)
            ));
            args.push("-blockdev".into());
            args.push(
                "driver=qcow2,node-name=vb-root-backing,file=vb-root-base,read-only=on".into(),
            );
        }
        args.push("-blockdev".into());
        args.push(format!(
            "driver=file,node-name=vb-root-ovl,filename={}",
            escape_option_value(&root)
        ));
        args.push("-blockdev".into());
        if opts.base_image.is_some() {
            args.push(
                "driver=qcow2,node-name=vb-root,file=vb-root-ovl,backing=vb-root-backing".into(),
            );
        } else {
            args.push("driver=qcow2,node-name=vb-root,file=vb-root-ovl".into());
        }
        args.push("-device".into());
        args.push(format!("{blk},drive=vb-root,serial=vbroot"));
    }

    let ws_img = opts
        .workspace_image
        .clone()
        .or_else(|| profile.workspace_image.clone());
    if let Some(ws) = ws_img {
        args.push("-blockdev".into());
        args.push(format!(
            "driver=file,node-name=vb-ws-file,filename={}",
            escape_option_value(&ws)
        ));
        args.push("-blockdev".into());
        args.push("driver=qcow2,node-name=vb-ws,file=vb-ws-file".into());
        args.push("-device".into());
        args.push(format!("{blk},drive=vb-ws,serial=vbws"));
    }

    // Cloud-init seed: raw CIDATA volume, read-only, virtio-blk index 2.
    if let Some(seed) = &opts.seed_image {
        args.push("-blockdev".into());
        args.push(format!(
            "driver=file,node-name=vb-seed-file,filename={},read-only=on",
            escape_option_value(seed)
        ));
        args.push("-blockdev".into());
        args.push(
            "driver=raw,node-name=vb-seed,file=vb-seed-file,read-only=on".into(),
        );
        args.push("-device".into());
        args.push(format!("{blk},drive=vb-seed,serial=vbseed"));
    }

    // Strict network containment is the only emitted shape: no NIC at all.
    // `-nic none` is mandatory on virt (which skips -nodefaults) and explicit
    // everywhere else. Port forwards are host-side mux listeners, never QEMU
    // args (no -netdev / hostfwd anywhere).
    args.push("-nic".into());
    args.push("none".into());
    args.push("-device".into());
    args.push(format!("virtio-rng{suffix}"));
    args.push("-device".into());
    // Balloon device (design §Option B "Shared contract",
    // docs/designs/host-memory-overcommit-ballooning.md). Properties:
    // - `free-page-reporting=on`: the guest hands QEMU the pages it no longer
    //   uses, QEMU discards them, and the host RSS of an idle VM shrinks
    //   without any controller. Guest MemTotal is unchanged (the guest never
    //   gives up memory it needs → no OOM mode).
    // - `id=vb-balloon`: stable QOM name; the controller reads guest usage via
    //   `qom-get /machine/peripheral/vb-balloon guest-stats` (fallback path
    //   `vb-balloon` in vb-qmp-io).
    // - `deflate-on-oom=on`: safety valve — a cornered guest deflates the
    //   balloon (steals pages back) instead of being OOM-killed.
    // - `guest-stats-polling-interval=10`: the guest updates the balloon stats
    //   queue every 10 s, which the worker reads per controller cycle.
    args.push(format!(
        "virtio-balloon{suffix},id=vb-balloon,free-page-reporting=on,deflate-on-oom=on,guest-stats-polling-interval=10"
    ));

    // PTY channel via virtio-serial / virtserialport.
    if let Some(pty_tr) = pty {
        args.push("-chardev".into());
        args.push(pty_tr.virtio_serial_chardev("pty"));
        args.push("-device".into());
        args.push(format!("virtio-serial{suffix}"));
        args.push("-device".into());
        args.push("virtserialport,chardev=pty,name=pty".into());
    }

    // Mux tunnel via a second virtio-serial port (the only guest↔host path).
    if let Some(mux_tr) = mux {
        args.push("-chardev".into());
        args.push(mux_tr.virtio_serial_chardev("mux"));
        args.push("-device".into());
        args.push(format!("virtio-serial{suffix}"));
        args.push("-device".into());
        args.push("virtserialport,chardev=mux,name=mux".into());
    }

    args
}

/// Preamble allocated per-VM inside the worker: the TS instance-level
/// `buildArgs` head (freeze, `-accel` list, `-qmp`, `-serial`, `-L
/// firmwareDir`). The caller supplies the resolved accel list and the
/// allocated transports; `accelerator_candidates`/`select_guest`/
/// `resolve_accels` compose the list from config + detected availability.
#[derive(Clone, Debug)]
pub struct ProcessEnv {
    pub freeze: bool,
    pub accels: Vec<Accel>,
    pub qmp: Transport,
    pub serial: Transport,
    /// `VALENCEBOX_SERIAL_LOGFILE` injection: when set (TS env read), serial
    /// is emitted as a logfile chardev pair instead of a bare `-serial`.
    pub serial_logfile: Option<String>,
    pub firmware_dir: String,
}

impl ProcessEnv {
    /// Resolve the deterministic accelerator candidate list from config +
    /// detected availability (TS `resolveAccels`). This is the vector that
    /// feeds `accels`; `tcg,thread=multi` is always last.
    pub fn resolved_accels(
        config_accel: Option<&str>,
        available_hw: Option<Accel>,
    ) -> Vec<Accel> {
        resolve_accels(config_accel, available_hw)
    }

    /// Build the full argv vector in the exact TS emission order.
    pub fn build(
        &self,
        profile: &GuestProfile,
        opts: &QemuOptions,
        machine: Machine,
        pty: Option<&Transport>,
        mux: Option<&Transport>,
    ) -> Vec<String> {
        let resolved = active_accel(&self.accels);
        let mut args: Vec<String> = Vec::new();

        if self.freeze {
            args.push("-S".into());
        }
        for a in &self.accels {
            args.push("-accel".into());
            args.push(a.as_str().into());
        }

        // QMP transport.
        args.push("-qmp".into());
        args.push(self.qmp.server_nowait());

        // Serial transport (+ optional logfile chardev).
        if let (Some(log), Transport::Unix { path }) = (&self.serial_logfile, &self.serial) {
            args.push("-chardev".into());
            args.push(format!(
                "socket,id=serial0,path={},server,nowait,logfile={}",
                escape_option_value(path),
                escape_option_value(log)
            ));
            args.push("-serial".into());
            args.push("chardev:serial0".into());
        } else {
            args.push("-serial".into());
            args.push(self.serial.server_nowait());
        }

        args.push("-L".into());
        args.push(self.firmware_dir.clone());

        args.extend(build_qemu_args(
            profile,
            opts,
            machine,
            Some(resolved),
            pty,
            mux,
        ));
        args
    }
}
