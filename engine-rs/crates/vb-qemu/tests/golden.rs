// Golden + property tests for the vb-qemu argv builder.
//
// The three golden vectors reproduce `sandbox/test/golden-args.unit.ts`
// scenarios byte-for-byte in argv form (same argument ORDER as the TS oracle,
// which is significant for QEMU): x86_64 pc/TCG full, x86_64 microvm/KVM,
// aarch64 virt/HVF. The rest are property tests mirroring the remaining TS
// golden cases and profile/accel/transport invariants.

use vb_qemu::{
    active_accel, build_kernel_cmdline, build_qemu_args, cpu_for, escape_option_value,
    extra_cmdline, fw_cfg_entry, machine_arg, machine_for, machine_for_resolved, resolve_accels,
    select_guest, virtio_suffix, Accel, Arch, GuestProfile, Machine, ProcessEnv, QemuOptions,
    Transport,
};

fn mux_unix() -> Transport {
    Transport::Unix { path: "/tmp/mux.sock".to_string() }
}

fn p_full() -> GuestProfile {
    GuestProfile::x86_64(
        "/images/root.qcow2",
        "/images/ws.qcow2",
        Some("/images/vmlinuz-virt".to_string()),
        Some("/images/initramfs-virt".to_string()),
    )
}

fn assert_vec(expected: &[&str], actual: &[String]) {
    assert_eq!(
        actual.len(),
        expected.len(),
        "arg count: expected {:#?}, got {:#?}",
        expected,
        actual
    );
    for (i, (e, a)) in expected.iter().zip(actual.iter()).enumerate() {
        assert_eq!(e, a, "argv index {i}");
    }
}

fn arg_after<'a>(args: &'a [String], flag: &str) -> Option<&'a String> {
    args.windows(2).find(|w| w[0] == flag).map(|w| &w[1])
}

fn assert_strict_invariants(args: &[String]) {
    let nic = arg_after(args, "-nic");
    assert_eq!(nic.map(String::as_str), Some("none"), "-nic none required");
    assert!(!args.iter().any(|a| a == "-netdev"), "no -netdev (SLIRP deleted): {args:#?}");
    assert!(!args.iter().any(|a| a.contains("hostfwd")), "no hostfwd: {args:#?}");
    assert!(!args.iter().any(|a| a.starts_with("virtio-net")), "no virtio-net device: {args:#?}");
}

// ---- Golden vector 1: x86_64 pc/TCG, full invocation (TS "full x86_64 TCG")

#[test]
fn golden_x86_64_pc_tcg_full() {
    let opts = QemuOptions {
        memory_mb: 2048,
        smp: 4,
        root_image: Some("/images/root.qcow2".to_string()),
        workspace_image: Some("/images/ws.qcow2".to_string()),
        kernel_cmdline: Some("console=ttyS0 root=/dev/vda quiet".to_string()),
        share_port: Some(8081),
        proxy_port: Some(3128),
        proxy_token: Some("abc123def456".to_string()),
        ..QemuOptions::default()
    };
    let args = build_qemu_args(
        &p_full(),
        &opts,
        Machine::Pc,
        Some("tcg,thread=multi"),
        None,
        Some(&mux_unix()),
    );
    assert_vec(
        &[
            "-machine", "pc",
            "-m", "2048",
            "-smp", "4",
            "-no-user-config",
            "-nographic",
            "-no-reboot",
            "-nodefaults",
            "-cpu", "max",
            "-kernel", "/images/vmlinuz-virt",
            "-initrd", "/images/initramfs-virt",
            "-append",
            "console=ttyS0 root=/dev/vda quiet valencebox.proxy_port=3128 valencebox.proxy_token=abc123def456 valencebox.share_port=8081 valencebox.tunnel_loss=poweroff",
            "-blockdev", "driver=file,node-name=vb-root-ovl,filename=/images/root.qcow2",
            "-blockdev", "driver=qcow2,node-name=vb-root,file=vb-root-ovl",
            "-device", "virtio-blk-pci,drive=vb-root,serial=vbroot",
            "-blockdev", "driver=file,node-name=vb-ws-file,filename=/images/ws.qcow2",
            "-blockdev", "driver=qcow2,node-name=vb-ws,file=vb-ws-file",
            "-device", "virtio-blk-pci,drive=vb-ws,serial=vbws",
            "-nic", "none",
            "-device", "virtio-rng-pci",
            "-device", "virtio-balloon-pci,id=vb-balloon,free-page-reporting=on,deflate-on-oom=on,guest-stats-polling-interval=10",
            "-chardev", "socket,id=mux,path=/tmp/mux.sock,server=on,wait=off",
            "-device", "virtio-serial-pci",
            "-device", "virtserialport,chardev=mux,name=mux",
        ],
        &args,
    );
    assert_strict_invariants(&args);
}

// ---- Golden vector 2: x86_64 microvm/KVM (TS "microvm x86_64 KVM")

#[test]
fn golden_x86_64_microvm_kvm() {
    let opts = QemuOptions {
        kernel_cmdline: Some("console=ttyS0 root=/dev/vda quiet".to_string()),
        ..QemuOptions::default()
    };
    let args = build_qemu_args(
        &p_full(),
        &opts,
        Machine::Microvm,
        Some("kvm"),
        None,
        Some(&mux_unix()),
    );
    assert_vec(
        &[
            "-machine", "microvm",
            "-m", "512",
            "-smp", "2",
            "-no-user-config",
            "-nographic",
            "-no-reboot",
            "-nodefaults",
            "-cpu", "host",
            "-kernel", "/images/vmlinuz-virt",
            "-initrd", "/images/initramfs-virt",
            "-append", "reboot=t console=ttyS0 root=/dev/vda quiet valencebox.tunnel_loss=poweroff",
            "-blockdev", "driver=file,node-name=vb-root-ovl,filename=/images/root.qcow2",
            "-blockdev", "driver=qcow2,node-name=vb-root,file=vb-root-ovl",
            "-device", "virtio-blk-device,drive=vb-root,serial=vbroot",
            "-blockdev", "driver=file,node-name=vb-ws-file,filename=/images/ws.qcow2",
            "-blockdev", "driver=qcow2,node-name=vb-ws,file=vb-ws-file",
            "-device", "virtio-blk-device,drive=vb-ws,serial=vbws",
            "-nic", "none",
            "-device", "virtio-rng-device",
            "-device", "virtio-balloon-device,id=vb-balloon,free-page-reporting=on,deflate-on-oom=on,guest-stats-polling-interval=10",
            "-chardev", "socket,id=mux,path=/tmp/mux.sock,server=on,wait=off",
            "-device", "virtio-serial-device",
            "-device", "virtserialport,chardev=mux,name=mux",
        ],
        &args,
    );
    assert_strict_invariants(&args);
}

// ---- Golden vector 3: aarch64 virt/HVF (TS "aarch64 virt HVF")

#[test]
fn golden_aarch64_virt_hvf() {
    let profile = GuestProfile::aarch64(
        "/images/root-arm64.qcow2",
        "/images/ws-arm64.qcow2",
        None,
        None,
    );
    let opts = QemuOptions {
        kernel_cmdline: Some("console=ttyAMA0 root=/dev/vda quiet".to_string()),
        ..QemuOptions::default()
    };
    let args = build_qemu_args(
        &profile,
        &opts,
        Machine::Virt,
        Some("hvf"),
        None,
        Some(&mux_unix()),
    );
    assert_vec(
        &[
            "-machine", "virt,gic-version=3",
            "-m", "512",
            "-smp", "2",
            "-no-user-config",
            "-nographic",
            "-no-reboot",
            "-cpu", "host",
            "-append", "console=ttyAMA0 root=/dev/vda quiet valencebox.tunnel_loss=poweroff",
            "-blockdev", "driver=file,node-name=vb-root-ovl,filename=/images/root-arm64.qcow2",
            "-blockdev", "driver=qcow2,node-name=vb-root,file=vb-root-ovl",
            "-device", "virtio-blk-pci,drive=vb-root,serial=vbroot",
            "-blockdev", "driver=file,node-name=vb-ws-file,filename=/images/ws-arm64.qcow2",
            "-blockdev", "driver=qcow2,node-name=vb-ws,file=vb-ws-file",
            "-device", "virtio-blk-pci,drive=vb-ws,serial=vbws",
            "-nic", "none",
            "-device", "virtio-rng-pci",
            "-device", "virtio-balloon-pci,id=vb-balloon,free-page-reporting=on,deflate-on-oom=on,guest-stats-polling-interval=10",
            "-chardev", "socket,id=mux,path=/tmp/mux.sock,server=on,wait=off",
            "-device", "virtio-serial-pci",
            "-device", "virtserialport,chardev=mux,name=mux",
        ],
        &args,
    );
    // virt skips -nodefaults (the PL011 UART must survive).
    assert!(!args.iter().any(|a| a == "-nodefaults"), "no -nodefaults for virt");
    assert_strict_invariants(&args);
}

// ---- Live-path goldens: pty transport present (oracle ALWAYS allocates it)
//
// `QemuProcess.start()` calls `allocPtyTransport()` unconditionally
// (`qemu.ts:112`) and `buildArgs` emits the block whenever the transport
// exists (`qemu.ts:448-457`), so the live TS argv is ALWAYS
// `-chardev socket,id=pty,…` + `-device virtio-serial${suffix}` +
// `-device virtserialport,chardev=pty,name=pty`, spliced between the
// balloon device and the mux block. The Rust balloon line (Option B shared
// contract, docs/designs/host-memory-overcommit-ballooning.md) is
// `virtio-balloon${suffix},id=vb-balloon,free-page-reporting=on,deflate-on-oom=on,guest-stats-polling-interval=10`;
// the frozen TS oracle's balloon line carries only `free-page-reporting=on`. The virtio-serial
// CONTROLLER is emitted once per block (two `-device virtio-serial*` entries
// when pty and mux are both present — confirmed against a live TS boot argv),
// it is NOT shared. The vectors below mirror the pty=None goldens above with
// the pty block inserted at the oracle's position.

fn pty_unix() -> Transport {
    Transport::Unix { path: "/tmp/pty.sock".to_string() }
}

#[test]
fn golden_x86_64_pc_tcg_with_pty() {
    let opts = QemuOptions {
        memory_mb: 2048,
        smp: 4,
        root_image: Some("/images/root.qcow2".to_string()),
        workspace_image: Some("/images/ws.qcow2".to_string()),
        kernel_cmdline: Some("console=ttyS0 root=/dev/vda quiet".to_string()),
        share_port: Some(8081),
        proxy_port: Some(3128),
        proxy_token: Some("abc123def456".to_string()),
        ..QemuOptions::default()
    };
    let args = build_qemu_args(
        &p_full(),
        &opts,
        Machine::Pc,
        Some("tcg,thread=multi"),
        Some(&pty_unix()),
        Some(&mux_unix()),
    );
    assert_vec(
        &[
            "-machine", "pc",
            "-m", "2048",
            "-smp", "4",
            "-no-user-config",
            "-nographic",
            "-no-reboot",
            "-nodefaults",
            "-cpu", "max",
            "-kernel", "/images/vmlinuz-virt",
            "-initrd", "/images/initramfs-virt",
            "-append",
            "console=ttyS0 root=/dev/vda quiet valencebox.proxy_port=3128 valencebox.proxy_token=abc123def456 valencebox.share_port=8081 valencebox.tunnel_loss=poweroff",
            "-blockdev", "driver=file,node-name=vb-root-ovl,filename=/images/root.qcow2",
            "-blockdev", "driver=qcow2,node-name=vb-root,file=vb-root-ovl",
            "-device", "virtio-blk-pci,drive=vb-root,serial=vbroot",
            "-blockdev", "driver=file,node-name=vb-ws-file,filename=/images/ws.qcow2",
            "-blockdev", "driver=qcow2,node-name=vb-ws,file=vb-ws-file",
            "-device", "virtio-blk-pci,drive=vb-ws,serial=vbws",
            "-nic", "none",
            "-device", "virtio-rng-pci",
            "-device", "virtio-balloon-pci,id=vb-balloon,free-page-reporting=on,deflate-on-oom=on,guest-stats-polling-interval=10",
            "-chardev", "socket,id=pty,path=/tmp/pty.sock,server=on,wait=off",
            "-device", "virtio-serial-pci",
            "-device", "virtserialport,chardev=pty,name=pty",
            "-chardev", "socket,id=mux,path=/tmp/mux.sock,server=on,wait=off",
            "-device", "virtio-serial-pci",
            "-device", "virtserialport,chardev=mux,name=mux",
        ],
        &args,
    );
    assert_strict_invariants(&args);
}

#[test]
fn golden_x86_64_microvm_kvm_with_pty() {
    let opts = QemuOptions {
        kernel_cmdline: Some("console=ttyS0 root=/dev/vda quiet".to_string()),
        ..QemuOptions::default()
    };
    let args = build_qemu_args(
        &p_full(),
        &opts,
        Machine::Microvm,
        Some("kvm"),
        Some(&pty_unix()),
        Some(&mux_unix()),
    );
    assert_vec(
        &[
            "-machine", "microvm",
            "-m", "512",
            "-smp", "2",
            "-no-user-config",
            "-nographic",
            "-no-reboot",
            "-nodefaults",
            "-cpu", "host",
            "-kernel", "/images/vmlinuz-virt",
            "-initrd", "/images/initramfs-virt",
            "-append", "reboot=t console=ttyS0 root=/dev/vda quiet valencebox.tunnel_loss=poweroff",
            "-blockdev", "driver=file,node-name=vb-root-ovl,filename=/images/root.qcow2",
            "-blockdev", "driver=qcow2,node-name=vb-root,file=vb-root-ovl",
            "-device", "virtio-blk-device,drive=vb-root,serial=vbroot",
            "-blockdev", "driver=file,node-name=vb-ws-file,filename=/images/ws.qcow2",
            "-blockdev", "driver=qcow2,node-name=vb-ws,file=vb-ws-file",
            "-device", "virtio-blk-device,drive=vb-ws,serial=vbws",
            "-nic", "none",
            "-device", "virtio-rng-device",
            "-device", "virtio-balloon-device,id=vb-balloon,free-page-reporting=on,deflate-on-oom=on,guest-stats-polling-interval=10",
            "-chardev", "socket,id=pty,path=/tmp/pty.sock,server=on,wait=off",
            "-device", "virtio-serial-device",
            "-device", "virtserialport,chardev=pty,name=pty",
            "-chardev", "socket,id=mux,path=/tmp/mux.sock,server=on,wait=off",
            "-device", "virtio-serial-device",
            "-device", "virtserialport,chardev=mux,name=mux",
        ],
        &args,
    );
    assert_strict_invariants(&args);
}

#[test]
fn golden_aarch64_virt_hvf_with_pty() {
    let profile = GuestProfile::aarch64(
        "/images/root-arm64.qcow2",
        "/images/ws-arm64.qcow2",
        None,
        None,
    );
    let opts = QemuOptions {
        kernel_cmdline: Some("console=ttyAMA0 root=/dev/vda quiet".to_string()),
        ..QemuOptions::default()
    };
    let args = build_qemu_args(
        &profile,
        &opts,
        Machine::Virt,
        Some("hvf"),
        Some(&pty_unix()),
        Some(&mux_unix()),
    );
    assert_vec(
        &[
            "-machine", "virt,gic-version=3",
            "-m", "512",
            "-smp", "2",
            "-no-user-config",
            "-nographic",
            "-no-reboot",
            "-cpu", "host",
            "-append", "console=ttyAMA0 root=/dev/vda quiet valencebox.tunnel_loss=poweroff",
            "-blockdev", "driver=file,node-name=vb-root-ovl,filename=/images/root-arm64.qcow2",
            "-blockdev", "driver=qcow2,node-name=vb-root,file=vb-root-ovl",
            "-device", "virtio-blk-pci,drive=vb-root,serial=vbroot",
            "-blockdev", "driver=file,node-name=vb-ws-file,filename=/images/ws-arm64.qcow2",
            "-blockdev", "driver=qcow2,node-name=vb-ws,file=vb-ws-file",
            "-device", "virtio-blk-pci,drive=vb-ws,serial=vbws",
            "-nic", "none",
            "-device", "virtio-rng-pci",
            "-device", "virtio-balloon-pci,id=vb-balloon,free-page-reporting=on,deflate-on-oom=on,guest-stats-polling-interval=10",
            "-chardev", "socket,id=pty,path=/tmp/pty.sock,server=on,wait=off",
            "-device", "virtio-serial-pci",
            "-device", "virtserialport,chardev=pty,name=pty",
            "-chardev", "socket,id=mux,path=/tmp/mux.sock,server=on,wait=off",
            "-device", "virtio-serial-pci",
            "-device", "virtserialport,chardev=mux,name=mux",
        ],
        &args,
    );
    assert!(!args.iter().any(|a| a == "-nodefaults"), "no -nodefaults for virt");
    assert_strict_invariants(&args);
}

/// win32 shape of the live path: both virtio-serial chardevs are loopback TCP
/// (TS `allocPtyTransport`/`allocMuxTransport` → `getRandomFreePort()`).
#[test]
fn golden_x86_64_pc_tcg_with_pty_tcp_win32_shape() {
    let opts = QemuOptions {
        kernel_cmdline: Some("console=ttyS0 root=/dev/vda quiet".to_string()),
        ..QemuOptions::default()
    };
    let pty = Transport::Tcp { port: "47111".to_string() };
    let mux = Transport::Tcp { port: "47112".to_string() };
    let args = build_qemu_args(&p_full(), &opts, Machine::Pc, Some("tcg,thread=multi"), Some(&pty), Some(&mux));
    // The pty+mux pair is the emitted tail (12 argv entries, oracle order).
    assert!(args.len() >= 12);
    let tail = &args[args.len() - 12..];
    assert_vec(
        &[
            "-chardev",
            "socket,id=pty,host=127.0.0.1,port=47111,server=on,wait=off",
            "-device",
            "virtio-serial-pci",
            "-device",
            "virtserialport,chardev=pty,name=pty",
            "-chardev",
            "socket,id=mux,host=127.0.0.1,port=47112,server=on,wait=off",
            "-device",
            "virtio-serial-pci",
            "-device",
            "virtserialport,chardev=mux,name=mux",
        ],
        tail,
    );
}

/// Structural invariants of the pty+mux pair: one virtio-serial controller per
/// emitted block (pty first), and the pty block never leaks into the None case.
#[test]
fn pty_and_mux_emit_one_controller_each_in_oracle_order() {
    let opts = QemuOptions {
        kernel_cmdline: Some("console=ttyS0 root=/dev/vda quiet".to_string()),
        ..QemuOptions::default()
    };
    for machine in [Machine::Microvm, Machine::Pc, Machine::Virt] {
        let suffix = match machine {
            Machine::Microvm => "device",
            _ => "pci",
        };
        let args = build_qemu_args(
            &p_full(),
            &opts,
            machine,
            None,
            Some(&pty_unix()),
            Some(&mux_unix()),
        );
        let controllers: Vec<usize> = args
            .iter()
            .enumerate()
            .filter(|(_, a)| a.as_str() == format!("virtio-serial-{suffix}"))
            .map(|(i, _)| i)
            .collect();
        assert_eq!(
            controllers.len(),
            2,
            "{machine:?}: pty and mux each emit their own controller: {args:#?}"
        );
        // Order inside each block: chardev, controller, virtserialport
        // (indices are relative to the controller *value*, so the flag
        // entries sit at ±1).
        assert_eq!(args[controllers[0] - 1], "-device");
        assert_eq!(args[controllers[0] - 2], "socket,id=pty,path=/tmp/pty.sock,server=on,wait=off");
        assert_eq!(args[controllers[0] - 3], "-chardev");
        assert_eq!(args[controllers[0] + 2], "virtserialport,chardev=pty,name=pty");
        assert_eq!(args[controllers[1] - 2], "socket,id=mux,path=/tmp/mux.sock,server=on,wait=off");
        assert_eq!(args[controllers[1] + 2], "virtserialport,chardev=mux,name=mux");
        // The pty block sits after the balloon device (oracle splice point).
        let balloon = args
            .iter()
            .position(|a| {
                a == &format!(
                    "virtio-balloon-{suffix},id=vb-balloon,free-page-reporting=on,deflate-on-oom=on,guest-stats-polling-interval=10"
                )
            })
            .expect("balloon device");
        assert!(balloon < controllers[0], "pty block follows the balloon device");
        // pty=None keeps exactly one controller (the mux block) and no pty argv.
        let args = build_qemu_args(&p_full(), &opts, machine, None, None, Some(&mux_unix()));
        assert_eq!(
            args.iter()
                .filter(|a| a.as_str() == format!("virtio-serial-{suffix}"))
                .count(),
            1
        );
        assert!(!args.iter().any(|a| a.contains("pty")), "no pty argv when pty=None");
    }
}

// ---- Accel resolution: tcg fallback always last

#[test]
fn resolve_accels_fallback_ordering() {
    // detected kvm + no override -> [kvm, tcg]
    let v = resolve_accels(None, Some(Accel::Kvm));
    assert_eq!(v.len(), 2);
    assert_eq!(v[0], Accel::Kvm);
    assert_eq!(v[1], Accel::TcgThreaded);
    // no hw available -> [tcg]
    assert_eq!(resolve_accels(None, None), vec![Accel::TcgThreaded]);
    // forced tcg -> [tcg] even when hw is available
    assert_eq!(resolve_accels(Some("tcg"), Some(Accel::Kvm)), vec![Accel::TcgThreaded]);
    // forced kvm, available kvm -> [kvm, tcg]
    assert_eq!(resolve_accels(Some("kvm"), Some(Accel::Kvm)), vec![Accel::Kvm, Accel::TcgThreaded]);
    // forced kvm, unavailable -> [tcg]
    assert_eq!(resolve_accels(Some("kvm"), None), vec![Accel::TcgThreaded]);
    // forced name != available hw -> treated unavailable -> [tcg]
    assert_eq!(resolve_accels(Some("hvf"), Some(Accel::Kvm)), vec![Accel::TcgThreaded]);
    // "auto" behaves like unset: detection path
    assert_eq!(resolve_accels(Some("auto"), Some(Accel::Hvf)), vec![Accel::Hvf, Accel::TcgThreaded]);
    // invariant: every returned list ends with the TCG fallback
    for forced in [None, Some("auto"), Some("kvm"), Some("hvf"), Some("whpx"), Some("tcg")] {
        for hw in [None, Some(Accel::Kvm), Some(Accel::Hvf), Some(Accel::Whpx)] {
            let v = resolve_accels(forced, hw);
            assert_eq!(
                v.last(),
                Some(&Accel::TcgThreaded),
                "tcg must be last: (forced={forced:?}, hw={hw:?})"
            );
        }
    }
    // active_accel picks the first concrete candidate
    let v = resolve_accels(None, Some(Accel::Whpx));
    assert_eq!(active_accel(&v), "whpx");
    assert_eq!(active_accel(&[]), "tcg,thread=multi");
}

// ---- Machine / cpu / suffix selection (guest-profile.ts mapping)

#[test]
fn machine_and_cpu_selection() {
    // machineFor: hw accel -> microvm, tcg -> pc (x86_64); virt always (aarch64)
    assert_eq!(machine_for(Arch::X86_64, "kvm"), Machine::Microvm);
    assert_eq!(machine_for(Arch::X86_64, "whpx"), Machine::Microvm);
    assert_eq!(machine_for(Arch::X86_64, "tcg,thread=multi"), Machine::Pc);
    assert_eq!(machine_for(Arch::Aarch64, "hvf"), Machine::Virt);
    assert_eq!(machine_for(Arch::Aarch64, "tcg,thread=multi"), Machine::Virt);

    // cpuFor: host for hw (incl. WHPX on the pinned QEMU), max for TCG
    assert_eq!(cpu_for(Arch::X86_64, "kvm"), "host");
    assert_eq!(cpu_for(Arch::X86_64, "hvf"), "host");
    assert_eq!(cpu_for(Arch::X86_64, "whpx"), "host");
    assert_eq!(cpu_for(Arch::X86_64, "tcg,thread=multi"), "max");
    assert_eq!(cpu_for(Arch::Aarch64, "hvf"), "host");
    assert_eq!(cpu_for(Arch::Aarch64, "tcg,thread=multi"), "max");

    // machine_arg strings
    assert_eq!(machine_arg(Machine::Microvm, Arch::X86_64), "microvm");
    assert_eq!(machine_arg(Machine::Pc, Arch::X86_64), "pc");
    assert_eq!(machine_arg(Machine::Virt, Arch::Aarch64), "virt,gic-version=3");
    assert_eq!(machine_arg(Machine::Virt, Arch::X86_64), "virt");

    // virtio suffix: MMIO on microvm, PCI elsewhere
    assert_eq!(virtio_suffix(Machine::Microvm), "-device");
    assert_eq!(virtio_suffix(Machine::Pc), "-pci");
    assert_eq!(virtio_suffix(Machine::Virt), "-pci");

    // extra cmdline
    assert_eq!(extra_cmdline(Machine::Microvm), Some("reboot=t"));
    assert_eq!(extra_cmdline(Machine::Pc), None);
    assert_eq!(extra_cmdline(Machine::Virt), None);
}

// ---- select_guest (Apple Silicon auto-arch)

#[test]
fn select_guest_arch_resolution() {
    assert_eq!(select_guest(None, false), Arch::X86_64);
    // Apple Silicon with aarch64 binary + images staged
    assert_eq!(select_guest(None, true), Arch::Aarch64);
    // explicit config always wins
    assert_eq!(select_guest(Some(Arch::Aarch64), false), Arch::Aarch64);
    assert_eq!(select_guest(Some(Arch::X86_64), true), Arch::X86_64);
}

// ---- blockdev + seed graph, by-id serial order (TS case 2b)

#[test]
fn blockdev_base_and_seed_order() {
    let opts = QemuOptions {
        root_image: Some("/vms/dev1/overlay.qcow2".to_string()),
        base_image: Some(
            "/state/bases/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/root.qcow2"
                .to_string(),
        ),
        seed_image: Some("/vms/dev1/seed.img".to_string()),
        workspace_image: Some("/vms/dev1/workspace.qcow2".to_string()),
        kernel_cmdline: Some("console=ttyS0 root=/dev/vda quiet".to_string()),
        ..QemuOptions::default()
    };
    let args = build_qemu_args(&p_full(), &opts, Machine::Pc, None, None, Some(&mux_unix()));
    assert!(!args.iter().any(|a| a == "-drive"), "no legacy -drive");
    assert!(args.iter().any(|a| {
        a == "driver=file,node-name=vb-root-base,filename=/state/bases/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/root.qcow2,read-only=on"
    }));
    assert!(args
        .iter()
        .any(|a| a == "driver=qcow2,node-name=vb-root-backing,file=vb-root-base,read-only=on"));
    assert!(args
        .iter()
        .any(|a| a == "driver=qcow2,node-name=vb-root,file=vb-root-ovl,backing=vb-root-backing"));
    assert!(args
        .iter()
        .any(|a| a == "driver=raw,node-name=vb-seed,file=vb-seed-file,read-only=on"));
    // three virtio-blk devices, guest device order root < workspace < seed
    let devs: Vec<&String> = args.iter().filter(|a| a.starts_with("virtio-blk")).collect();
    assert_eq!(devs.len(), 3);
    assert!(devs[0].contains("drive=vb-root,serial=vbroot"));
    assert!(devs[1].contains("drive=vb-ws,serial=vbws"));
    assert!(devs[2].contains("drive=vb-seed,serial=vbseed"));
    let append = arg_after(&args, "-append").expect("cmdline present");
    assert!(append.contains("valencebox.tunnel_loss=poweroff"));
    assert_strict_invariants(&args);
}

#[test]
fn blockdev_no_base_no_seed() {
    let opts = QemuOptions {
        kernel_cmdline: Some("console=ttyS0 root=/dev/vda quiet".to_string()),
        ..QemuOptions::default()
    };
    let args = build_qemu_args(&p_full(), &opts, Machine::Pc, None, None, Some(&mux_unix()));
    assert!(!args.iter().any(|a| a.contains("vb-root-backing")));
    assert!(args.iter().any(|a| a == "driver=qcow2,node-name=vb-root,file=vb-root-ovl"));
    assert!(!args.iter().any(|a| a.contains("vb-seed")));
}

// ---- mux transport wiring (TS cases 7-11)

#[test]
fn mux_tcp_and_pty_transport_shapes() {
    let opts = QemuOptions::default();
    let mux_tcp = Transport::Tcp { port: "47000".to_string() };
    let args = build_qemu_args(&p_full(), &opts, Machine::Pc, None, Some(&mux_tcp), Some(&mux_tcp));
    assert!(args.iter().any(|a| {
        a == "socket,id=pty,host=127.0.0.1,port=47000,server=on,wait=off"
    }));
    assert!(args
        .iter()
        .any(|a| a == "socket,id=mux,host=127.0.0.1,port=47000,server=on,wait=off"));
    assert!(args.iter().any(|a| a == "virtserialport,chardev=pty,name=pty"));
    assert!(args.iter().any(|a| a == "virtserialport,chardev=mux,name=mux"));

    // unix pty chardev shape
    let pty = Transport::Unix { path: "/tmp/pty.sock".to_string() };
    let args2 = build_qemu_args(&p_full(), &opts, Machine::Pc, None, Some(&pty), Some(&mux_unix()));
    assert!(args2
        .iter()
        .any(|a| a == "socket,id=pty,path=/tmp/pty.sock,server=on,wait=off"));

    // no mux transport -> no mux virtio-serial args
    let args3 = build_qemu_args(&p_full(), &opts, Machine::Pc, None, None, None);
    assert!(!args3.iter().any(|a| a.contains("chardev=mux")));
    assert!(!args3.iter().any(|a| a.contains("virtio-serial")));
    assert_strict_invariants(&args3);
}

#[test]
fn microvm_virtio_serial_device_suffix() {
    let opts = QemuOptions::default();
    let args = build_qemu_args(&p_full(), &opts, Machine::Microvm, None, None, Some(&mux_unix()));
    assert!(args.iter().any(|a| a == "virtio-serial-device"));
    assert!(args.iter().any(|a| a == "virtio-rng-device"));
    assert!(args.iter().any(|a| a == "virtio-balloon-device,id=vb-balloon,free-page-reporting=on,deflate-on-oom=on,guest-stats-polling-interval=10"));
    assert!(args.iter().any(|a| a == "virtio-blk-device,drive=vb-root,serial=vbroot"));
    assert!(args.iter().any(|a| a == "virtio-blk-device,drive=vb-ws,serial=vbws"));
}

// ---- WHPX golden parity (TS case 4c: -cpu host under WHPX)

#[test]
fn pc_whpx_cpu_host() {
    let opts = QemuOptions {
        kernel_cmdline: Some("console=ttyS0 root=/dev/vda quiet".to_string()),
        ..QemuOptions::default()
    };
    let args = build_qemu_args(&p_full(), &opts, Machine::Pc, Some("whpx"), None, Some(&mux_unix()));
    assert_eq!(arg_after(&args, "-cpu").map(String::as_str), Some("host"));
    assert_eq!(arg_after(&args, "-machine").map(String::as_str), Some("pc"));
    assert_strict_invariants(&args);
}

// ---- fw_cfg emission (share config + MITM CA) and cmdline builder

#[test]
fn fw_cfg_and_cmdline_builders() {
    assert_eq!(
        fw_cfg_entry("opt/org.valencebox.config", "/srv/share.json"),
        "name=opt/org.valencebox.config,file=/srv/share.json"
    );
    assert_eq!(
        fw_cfg_entry("opt/org.valencebox.mitm-ca", "/srv/ca.pem"),
        "name=opt/org.valencebox.mitm-ca,file=/srv/ca.pem"
    );

    let opts = QemuOptions {
        kernel_cmdline: Some("root=/dev/vda".to_string()),
        share_config_file: Some("/srv/share.json".to_string()),
        mitm_ca_file: Some("/srv/ca.pem".to_string()),
        share_port: Some(8081),
        proxy_port: Some(3128),
        proxy_token: Some("tok".to_string()),
        proxy_secrets: Some("s1".to_string()),
        ..QemuOptions::default()
    };
    let args = build_qemu_args(&p_full(), &opts, Machine::Pc, None, None, Some(&mux_unix()));
    let fw: Vec<&String> = args
        .windows(2)
        .filter(|w| w[0] == "-fw_cfg")
        .map(|w| &w[1])
        .collect();
    assert_eq!(fw.len(), 2);
    assert_eq!(fw[0], "name=opt/org.valencebox.config,file=/srv/share.json");
    assert_eq!(fw[1], "name=opt/org.valencebox.mitm-ca,file=/srv/ca.pem");
    let append = arg_after(&args, "-append").expect("cmdline present");
    assert!(append.contains("valencebox.proxy_port=3128"));
    assert!(append.contains("valencebox.secrets=s1"));

    // isolated builder: extra cmdline, proxy pair, share port, default loss
    let cmd = build_kernel_cmdline(
        "console=ttyS0 quiet",
        Some("reboot=t"),
        Some(3128),
        Some("tok"),
        None,
        Some(8081),
        "poweroff",
    );
    assert_eq!(
        cmd,
        "reboot=t console=ttyS0 quiet valencebox.proxy_port=3128 valencebox.proxy_token=tok valencebox.share_port=8081 valencebox.tunnel_loss=poweroff"
    );
    // no proxy pair -> no proxy bits; custom tunnel-loss
    let cmd = build_kernel_cmdline("base", None, None, None, None, None, "halt");
    assert_eq!(cmd, "base valencebox.tunnel_loss=halt");
    let cmd = build_kernel_cmdline("base", None, Some(1), Some("t"), Some("s"), None, "p");
    assert_eq!(
        cmd,
        "base valencebox.proxy_port=1 valencebox.proxy_token=t valencebox.secrets=s valencebox.tunnel_loss=p"
    );
}

// ---- ProcessEnv instance preamble (freeze, -accel list, -qmp, -serial, -L)

#[test]
fn process_env_preamble_and_serial_logfile() {
    let profile = GuestProfile::x86_64("/images/root.qcow2", "/images/ws.qcow2", None, None);
    let opts = QemuOptions {
        memory_mb: 1024,
        smp: 2,
        ..QemuOptions::default()
    };
    let env = ProcessEnv {
        freeze: true,
        accels: vec![Accel::Kvm, Accel::TcgThreaded],
        qmp: Transport::Unix { path: "/tmp/qmp.sock".to_string() },
        serial: Transport::Tcp { port: "47001".to_string() },
        serial_logfile: None,
        firmware_dir: "/opt/val/fw".to_string(),
    };
    // resolved accel "kvm" -> profile.machineFor -> microvm
    let machine = Machine::Microvm;
    let args = env.build(&profile, &opts, machine, None, Some(&mux_unix()));
    assert_eq!(args[0], "-S");
    assert_eq!("-accel", &args[1]);
    assert_eq!("kvm", &args[2]);
    assert_eq!("-accel", &args[3]);
    assert_eq!("tcg,thread=multi", &args[4]);
    assert_eq!("-qmp", &args[5]);
    assert_eq!("unix:/tmp/qmp.sock,server,nowait", &args[6]);
    assert_eq!("-serial", &args[7]);
    assert_eq!("tcp:127.0.0.1:47001,server,nowait", &args[8]);
    assert_eq!("-L", &args[9]);
    assert_eq!("/opt/val/fw", &args[10]);
    assert!(args.iter().any(|a| a == "microvm"));
    assert_strict_invariants(&args);

    // serial logfile chardev variant (VALENCEBOX_SERIAL_LOGFILE)
    let env_log = ProcessEnv {
        serial_logfile: Some("/tmp/serial.log".to_string()),
        serial: Transport::Unix { path: "/tmp/serial.sock".to_string() },
        ..env.clone()
    };
    let args = env_log.build(&profile, &opts, Machine::Pc, None, None);
    assert!(args.iter().any(|a| {
        a == "socket,id=serial0,path=/tmp/serial.sock,server,nowait,logfile=/tmp/serial.log"
    }));
    let s = arg_after(&args, "-serial").expect("serial flag present");
    assert_eq!(s, "chardev:serial0");
    assert_strict_invariants(&args);
}

// ---- resolved_accels helper on ProcessEnv + machine_for_resolved

#[test]
fn process_env_resolved_accels_and_machine() {
    let accels = ProcessEnv::resolved_accels(None, Some(Accel::Kvm));
    assert_eq!(accels, vec![Accel::Kvm, Accel::TcgThreaded], "hw first, tcg last");
    assert_eq!(machine_for_resolved(Arch::X86_64, &accels), Machine::Microvm);
    let accels = ProcessEnv::resolved_accels(Some("tcg"), Some(Accel::Kvm));
    assert_eq!(accels, vec![Accel::TcgThreaded]);
    assert_eq!(machine_for_resolved(Arch::X86_64, &accels), Machine::Pc);
}

// ---- H-19: comma escaping in QEMU option strings -------------------------
//
// A path containing ',' must be escaped as ',,' everywhere it is interpolated
// into a comma-separated QEMU option value (-blockdev filename=, -fw_cfg
// file=, -chardev/-qmp/-serial path=, logfile=), otherwise QEMU's option
// parser either breaks the launch or injects extra key/value options.
// The regression below drives a workspace/image/transport path that contains
// ',' through the real builders and asserts (a) the exact escaped argv
// strings and (b) a round-trip: a QEMU-style option parser recovers the
// original path as ONE value.

/// Minimal QEMU option-string reader: splits a comma-separated option string
/// into its logical segments, treating `,,` as one literal comma inside the
/// current segment (the escape QEMU's option parser applies). This is the
/// inverse of `escape_option_value` at the segment level and proves the
/// escaped value survives QEMU's parse as a single value.
fn split_qemu_option(s: &str) -> Vec<String> {
    let mut segments: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c == ',' {
            if it.peek() == Some(&',') {
                it.next(); // consume the escape comma
                cur.push(','); // ',,' -> one literal ','
            } else {
                segments.push(std::mem::take(&mut cur));
            }
        } else {
            cur.push(c);
        }
    }
    segments.push(cur);
    segments
}

/// Extract the value of `key=` from an option string via the QEMU-style
/// segment parse, then unescape it. Returns `None` when the key is absent.
fn qemu_opt_value(opt: &str, key: &str) -> Option<String> {
    let prefix = format!("{key}=");
    split_qemu_option(opt)
        .into_iter()
        .find_map(|seg| seg.strip_prefix(&prefix).map(str::to_string))
}

#[test]
fn escape_option_value_doubles_commas() {
    assert_eq!(escape_option_value("/a/b"), "/a/b");
    assert_eq!(escape_option_value(""), "");
    assert_eq!(escape_option_value(","), ",,");
    assert_eq!(escape_option_value("/vms/dev,1/ws.qcow2"), "/vms/dev,,1/ws.qcow2");
    assert_eq!(escape_option_value(",,,"), ",,,,,,");
    // Round-trip: escaping then the QEMU segment parse recovers the original.
    let original = "/vms/dev,1,2/ws.qcow2";
    let escaped = escape_option_value(original);
    let unescaped = split_qemu_option(&format!("filename={escaped}"))
        .into_iter()
        .find_map(|s| s.strip_prefix("filename=").map(str::to_string))
        .expect("filename segment");
    assert_eq!(unescaped, original);
}

#[test]
fn comma_paths_round_trip_through_argv_builders() {
    // Every interpolated path carries a ',' so an unescaped emission would
    // inject extra key/value options.
    let root = "/vms/dev,1/overlay.qcow2".to_string();
    let ws = "/vms/dev,1/workspace.qcow2".to_string();
    let seed = "/vms/dev,1/seed.img".to_string();
    let base = "/state/bases/dev,1/root.qcow2".to_string();
    let share_cfg = "/srv/share,config.json".to_string();
    let mitm_ca = "/srv/ca,.pem".to_string();
    let mux = Transport::Unix { path: "/tmp/mux,sock".to_string() };
    let pty = Transport::Unix { path: "/tmp/pty,sock".to_string() };

    let opts = QemuOptions {
        root_image: Some(root.clone()),
        workspace_image: Some(ws.clone()),
        seed_image: Some(seed.clone()),
        base_image: Some(base.clone()),
        kernel_cmdline: Some("console=ttyS0 root=/dev/vda quiet".to_string()),
        share_config_file: Some(share_cfg.clone()),
        mitm_ca_file: Some(mitm_ca.clone()),
        ..QemuOptions::default()
    };
    let profile = GuestProfile::x86_64("/images/root.qcow2", "/images/ws.qcow2", None, None);
    let args = build_qemu_args(&profile, &opts, Machine::Pc, None, Some(&pty), Some(&mux));

    // (a) Exact escaped emissions (assert the output strings).
    let blockdevs: Vec<&String> = args
        .windows(2)
        .filter(|w| w[0] == "-blockdev")
        .map(|w| &w[1])
        .collect();
    assert!(
        blockdevs.contains(&&"driver=file,node-name=vb-root-base,filename=/state/bases/dev,,1/root.qcow2,read-only=on".to_string()),
        "root base filename must be comma-escaped: {blockdevs:#?}"
    );
    assert!(
        blockdevs.contains(&&"driver=file,node-name=vb-root-ovl,filename=/vms/dev,,1/overlay.qcow2".to_string()),
        "root overlay filename must be comma-escaped: {blockdevs:#?}"
    );
    assert!(
        blockdevs.contains(&&"driver=file,node-name=vb-ws-file,filename=/vms/dev,,1/workspace.qcow2".to_string()),
        "workspace filename must be comma-escaped: {blockdevs:#?}"
    );
    assert!(
        blockdevs.contains(&&"driver=file,node-name=vb-seed-file,filename=/vms/dev,,1/seed.img,read-only=on".to_string()),
        "seed filename must be comma-escaped: {blockdevs:#?}"
    );
    let fw: Vec<&String> = args
        .windows(2)
        .filter(|w| w[0] == "-fw_cfg")
        .map(|w| &w[1])
        .collect();
    assert!(
        fw.contains(&&"name=opt/org.valencebox.config,file=/srv/share,,config.json".to_string()),
        "fw_cfg file must be comma-escaped: {fw:#?}"
    );
    assert!(
        fw.contains(&&"name=opt/org.valencebox.mitm-ca,file=/srv/ca,,.pem".to_string()),
        "fw_cfg CA file must be comma-escaped: {fw:#?}"
    );
    assert!(
        args.iter().any(|a| a == "socket,id=pty,path=/tmp/pty,,sock,server=on,wait=off"),
        "pty chardev path must be comma-escaped"
    );
    assert!(
        args.iter().any(|a| a == "socket,id=mux,path=/tmp/mux,,sock,server=on,wait=off"),
        "mux chardev path must be comma-escaped"
    );

    // (b) Round-trip: a QEMU-style parse of each emitted option string
    // recovers the original comma-containing path as ONE value.
    let find_blockdev = |node: &str| {
        blockdevs
            .iter()
            .find(|b| b.contains(&format!("node-name={node},")))
            .copied()
    };
    let root_base = find_blockdev("vb-root-base").expect("root base blockdev");
    assert_eq!(
        qemu_opt_value(root_base, "filename").as_deref(),
        Some(base.as_str()),
        "root base path must round-trip as one value"
    );
    let root_ovl = find_blockdev("vb-root-ovl").expect("root ovl blockdev");
    assert_eq!(
        qemu_opt_value(root_ovl, "filename").as_deref(),
        Some(root.as_str()),
        "root overlay path must round-trip as one value"
    );
    let ws_dev = find_blockdev("vb-ws-file").expect("ws blockdev");
    assert_eq!(
        qemu_opt_value(ws_dev, "filename").as_deref(),
        Some(ws.as_str()),
        "workspace path must round-trip as one value"
    );
    let seed_dev = find_blockdev("vb-seed-file").expect("seed blockdev");
    assert_eq!(
        qemu_opt_value(seed_dev, "filename").as_deref(),
        Some(seed.as_str()),
        "seed path must round-trip as one value"
    );
    let cfg_entry = fw
        .iter()
        .find(|e| e.starts_with("name=opt/org.valencebox.config,"))
        .copied()
        .expect("config fw_cfg");
    assert_eq!(
        qemu_opt_value(cfg_entry, "file").as_deref(),
        Some(share_cfg.as_str()),
        "fw_cfg share-config path must round-trip as one value"
    );

    // Chardev round-trip: the mux chardev path parses back to the original.
    let mux_chardev = args
        .iter()
        .find(|a| a.starts_with("socket,id=mux,"))
        .expect("mux chardev");
    assert_eq!(
        qemu_opt_value(mux_chardev, "path").as_deref(),
        Some("/tmp/mux,sock"),
        "mux chardev path must round-trip as one value"
    );
}

#[test]
fn comma_paths_round_trip_through_process_env_qmp_and_serial() {
    // -qmp and -serial socket specs (ProcessEnv preamble) plus the serial
    // logfile chardev must escape comma-containing Unix paths too.
    let profile = GuestProfile::x86_64("/images/root.qcow2", "/images/ws.qcow2", None, None);
    let opts = QemuOptions {
        kernel_cmdline: Some("console=ttyS0 quiet".to_string()),
        ..QemuOptions::default()
    };
    let env = ProcessEnv {
        freeze: false,
        accels: vec![Accel::TcgThreaded],
        qmp: Transport::Unix { path: "/tmp/qmp,sock".to_string() },
        serial: Transport::Unix { path: "/tmp/serial,sock".to_string() },
        serial_logfile: Some("/tmp/serial,log".to_string()),
        firmware_dir: "/opt/val/fw".to_string(),
    };
    let args = env.build(&profile, &opts, Machine::Pc, None, None);

    // (a) Exact escaped emissions.
    let qmp = arg_after(&args, "-qmp").expect("-qmp present");
    assert_eq!(qmp, "unix:/tmp/qmp,,sock,server,nowait");
    let serial_chardev = args
        .iter()
        .find(|a| a.starts_with("socket,id=serial0,"))
        .expect("serial logfile chardev");
    assert_eq!(
        serial_chardev,
        "socket,id=serial0,path=/tmp/serial,,sock,server,nowait,logfile=/tmp/serial,,log"
    );

    // (b) Round-trip via the QEMU-style parser.
    // -qmp value is `unix:<path>,server,nowait`: the path is the segment
    // after `unix:` up to the next unescaped comma.
    let qmp_path = qmp
        .strip_prefix("unix:")
        .and_then(|rest| {
            split_qemu_option(rest)
                .into_iter()
                .next()
                .map(|seg| seg.to_string())
        })
        .expect("qmp unix path segment");
    assert_eq!(qmp_path, "/tmp/qmp,sock", "qmp path must round-trip as one value");
    assert_eq!(
        qemu_opt_value(serial_chardev, "path").as_deref(),
        Some("/tmp/serial,sock"),
        "serial chardev path must round-trip as one value"
    );
    assert_eq!(
        qemu_opt_value(serial_chardev, "logfile").as_deref(),
        Some("/tmp/serial,log"),
        "serial logfile path must round-trip as one value"
    );
}

#[test]
fn comma_paths_tcp_transports_need_no_escaping() {
    // Loopback-TCP transports carry only a numeric port: no path, no comma.
    let tcp = Transport::Tcp { port: "47111".to_string() };
    assert_eq!(tcp.server_nowait(), "tcp:127.0.0.1:47111,server,nowait");
    assert_eq!(
        tcp.virtio_serial_chardev("mux"),
        "socket,id=mux,host=127.0.0.1,port=47111,server=on,wait=off"
    );
}
