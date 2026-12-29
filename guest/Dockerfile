# ── Stage 0: build the mux tunnel daemon (strict network mode) ──
# Static musl binary, zero external crates (no network needed at build time).
# Speaks docs/mux-protocol.md over /dev/virtio-ports/mux; bridges guest
# loopback relays to the host proxy/share and serves host-initiated fwd dials.
FROM rust:1-alpine AS muxbuild
WORKDIR /src
COPY guest-mux/ ./
RUN cargo build --release --offline

# ── Single-stage: Ubuntu guest rootfs (x86-64 or arm64) ──
# Produces a bootable rootfs for QEMU pc/microvm (x86-64) or virt (aarch64)
# with virtio-blk root, workspace qcow2 mount, WebDAV host share, bidir sync.
FROM ubuntu:24.04

# TARGETARCH is auto-populated by docker buildx (amd64 | arm64).
ARG TARGETARCH

ENV HOSTNAME=sandbox

# Prevent dpkg from trying to ask interactive questions when building
ENV DEBIAN_FRONTEND=noninteractive

# Base system: kernel, initramfs, systemd, networking
RUN apt-get update && apt-get install -y --no-install-recommends \
    linux-image-virtual \
    initramfs-tools \
    systemd \
    systemd-sysv \
    dbus \
    openssh-server \
    openssh-client \
    apt-utils \
    curl \
    ripgrep \
    python3 \
    vim-tiny \
    iproute2 \
    iptables \
    ca-certificates && \
    apt-get clean && rm -rf /var/lib/apt/lists/*

# davfs2, unison, rsync, inotify-tools for workspace share + sync
RUN apt-get update && apt-get install -y --no-install-recommends \
    davfs2 \
    unison \
    e2fsprogs && \
    apt-get clean && rm -rf /var/lib/apt/lists/*

# cloud-init (design item 29): consumes the per-VM cloud-init seed (CIDATA
# volume on virtio-blk index 2, item 26a) via the NoCloud datasource ONLY.
# Strict containment has no NIC, so every network metadata datasource (Ec2,
# OpenStack, ConfigDrive, ...) is dead weight that only slows boot; None is
# the fallback so a seed-less boot stays fast and clean. NoCloud discovers
# the seed by the CIDATA label on any block device — the fixed device order
# (root=vda, ws=vdb, seed=vdc, item 27) makes discovery deterministic.
# apt_preserve_sources_list keeps the base image's apt sources (correct
# `noble` suites baked into ubuntu.sources) untouched: cloud-init's
# sources.list.ubuntu.deb822.tmpl renders `Suites:` from util.lsb_release(),
# which returns the literal string "UNAVAILABLE" for every field when the
# lsb-release binary is missing (this minimal image does not ship it) —
# without the guard, first boot overwrites every suite with UNAVAILABLE and
# all Release fetches 404 through the egress proxy. lsb-release is installed
# alongside as a second layer: if cloud-init is ever asked to render the
# template (user-data apt config, guard loss), util.lsb_release() then
# returns noble and the rendered suites are correct rather than UNAVAILABLE.
# manage_etc_hosts keeps
# /etc/hosts mapping the per-VM hostname: cloud-init renames the guest from
# the seed, but the baked /etc/hosts only knows `localhost sandbox`, so
# self-resolution of the hostname (java getLocalHost, ansible, ...) fails.
RUN apt-get update && apt-get install -y --no-install-recommends cloud-init lsb-release && \
    apt-get clean && rm -rf /var/lib/apt/lists/* && \
    printf 'datasource_list: [ NoCloud, None ]\napt_preserve_sources_list: true\nmanage_etc_hosts: localhost\n' > /etc/cloud/cloud.cfg.d/90_valencebox.cfg

# Extra kernel modules. Two in-tree modules the base linux-virtual metapackage
# omits live in linux-modules-extra, and the version-locked install forces a
# matching set when the kernel upgrades (apt refuses a mismatch):
# - rtc-pl031: RTC for -machine virt (aarch64). QEMU's virt machine exposes a
#   PL031 RTC seeded with host UTC; without it the guest boots at the kernel
#   build epoch and the clock is wildly wrong. x86-64 (pc/microvm) uses the
#   built-in rtc_cmos, so this one only matters on arm64.
# - qemu_fw_cfg: fw_cfg sysfs glue, required on ALL architectures.
#   mount-share.sh reads the WebDAV share config and valencebox-egress.sh
#   reads the MITM CA from -fw_cfg
#   entries via /sys/firmware/qemu_fw_cfg/by_name. On x86-64 microvm the ACPI
#   device (QEMU0002) is present, but without this module the sysfs tree never
#   appears and the share config is silently lost.
# The subsequent strip step trims the bulk we pulled in.
RUN KREL=$(ls /lib/modules | head -1); \
    apt-get update && \
    apt-get install -y --no-install-recommends "linux-modules-extra-${KREL}" && \
    apt-get clean && rm -rf /var/lib/apt/lists/*

# Explicit initramfs module list. Docker containers have no virtio devices,
# so initramfs-tools auto-detection finds nothing — we must list them here.
# virtio_mmio is needed for -machine microvm (non-PCI transport);
# virtio_blk/ virtio_net are built-in on x86_64 but listed for safety;
# rtc_pl031 provides host-clock time on aarch64 virt (harmless no-op on x86_64,
# where it simply won't load); qemu_fw_cfg is baked in (from
# linux-modules-extra) so the fw_cfg sysfs tree exists even if /lib/modules
# in root.qcow2 drifts from the booted kernel — without it mount-share.sh
# silently loses the share config and MITM CA; port/token passed via kernel cmdline.
RUN printf '%s\n' \
    virtio_blk \
    virtio_net \
    virtio_mmio \
    ext4 \
    virtio_console \
    virtio_rng \
    virtio_balloon \
    rtc_pl031 \
    qemu_fw_cfg \
    > /etc/initramfs-tools/modules

# MODULES=list keeps only the modules named above in the initramfs. The default
# (MODULES=most) bundles ~2300 modules — harmless on the base linux-virtual set,
# but balloons the initramfs to ~48 MB once linux-modules-extra is installed for
# rtc-pl031. Our device set is fixed (virtio + ext4 + rtc), so `list` is correct
# and shrinks the initramfs back to a few MB.
RUN sed -i 's/^MODULES=.*/MODULES=list/' /etc/initramfs-tools/initramfs.conf

# Rebuild initramfs with the explicit module list baked in
RUN KREL=$(ls /lib/modules | head -1) && \
    mkinitramfs -o /boot/initrd.img-"$KREL" "$KREL"

# Bake `unminimize` into the base (durable product fix; the mytestvm-provision
# seed used to run `yes | unminimize` per VM at first boot, ~7 minutes each
# time — see test/mytestvm-provision/README.md). The ubuntu:24.04 docker image
# is `ubuntu-oci:minimized`: a dpkg path-exclude silently drops
# /usr/share/man, /usr/share/doc (except copyright/changelog) and locale
# data for every package installed since, and `man` is diverted off.
# `unminimize` lifts the excludes, upgrades installed packages, and
# reinstalls everything with missing docs/man/translations — once here,
# instead of once per VM.
#
# The kernel set is apt-mark held first: unminimize's bare `apt-get upgrade`
# otherwise upgrades linux-image-<krel>-* in place — new kernel + initramfs
# postinst (the bulk of the ~7 min) and a second dead kernel. Dead because
# the VM boots the vmlinuz/initramfs that build-guest.sh extracts from this
# image (direct kernel boot; /boot is emptied in the qcow2 pipeline) and
# /lib/modules must keep matching the booted kernel. The hold persists into
# every VM by design: a guest kernel upgrade could never be booted and would
# only drift /lib/modules away from it.
#
# force-confdef/confold: the upgrade rewrites conffiles we own or customize
# (sshd_config, initramfs.conf); keep ours. Placed after the initramfs
# rebuild so an initramfs-tools upgrade regenerates the initrd with the
# MODULES=list config above, and the qemu_fw_cfg gate below still validates
# the final initrd. The trailing checks fail the build when unminimize did
# not fully complete: it renames the excludes file to excludes.dpkg-tmp up
# front and deletes it only after verifying every doc was restored, and it
# undoes the man diversion.
RUN dpkg -l | awk '/^ii +linux-(image|modules|tools)/{print $2}' | xargs -r apt-mark hold && \
    printf 'Dpkg::Options {\n  "--force-confdef";\n  "--force-confold";\n};\n' > /etc/apt/apt.conf.d/99valencebox-unminimize && \
    yes | unminimize && \
    test ! -e /etc/dpkg/dpkg.cfg.d/excludes && \
    test ! -e /etc/dpkg/dpkg.cfg.d/excludes.dpkg-tmp && \
    [ "$(dpkg-divert --truename /usr/bin/man)" = "/usr/bin/man" ] && \
    rm -f /etc/apt/apt.conf.d/99valencebox-unminimize /etc/update-motd.d/60-unminimize && \
    apt-get clean && rm -rf /var/lib/apt/lists/*

# Fail the build if qemu_fw_cfg did not make it into the initramfs — a silent
# miss here loses the WebDAV share config and MITM CA at every VM boot.
RUN KREL=$(ls /lib/modules | head -1) && \
    lsinitramfs /boot/initrd.img-"$KREL" | grep -q 'qemu_fw_cfg'

# Strip irrelevant kernel modules (microvm/pc: no sound, GPU, USB, wireless)
RUN KREL=$(ls /lib/modules | head -1) && \
    cd /lib/modules/$KREL/kernel && \
    rm -rf sound \
           drivers/gpu drivers/media drivers/usb drivers/bluetooth \
           drivers/staging drivers/infiniband drivers/isdn drivers/pcmcia \
           drivers/parport drivers/char/lp* drivers/thunderbolt \
           drivers/net/wireless drivers/net/wwan drivers/net/can \
           drivers/net/dsa \
           drivers/hid drivers/input/joystick drivers/input/touchscreen \
           drivers/input/tablet drivers/iio drivers/leds drivers/mmc \
           drivers/mtd drivers/w1 drivers/watchdog drivers/xen \
           drivers/video net/bluetooth net/wireless net/mac80211 \
           net/nfc net/6lowpan net/ieee802154 net/qrtr net/rfkill \
           drivers/char/agp drivers/char/ipmi drivers/char/hw_random \
           drivers/char/tpm drivers/char/mwave drivers/char/drm \
           drivers/gpio drivers/platform drivers/soc \
           drivers/scsi/aic7xxx drivers/scsi/aic79xx drivers/scsi/megaraid \
           drivers/scsi/mpt3sas drivers/scsi/hpsa drivers/scsi/qla2xxx \
           drivers/scsi/lpfc drivers/scsi/be2iscsi drivers/scsi/csiostor \
           drivers/scsi/bfa drivers/scsi/bnx2fc drivers/scsi/qedi \
           drivers/scsi/qedf drivers/scsi/fnic drivers/scsi/isci \
           fs/nfs fs/nfsd fs/cifs fs/ceph fs/smb_client fs/ksmbd \
           fs/btrfs fs/xfs fs/f2fs fs/reiserfs fs/jfs fs/hfs fs/hfsplus \
           fs/ocfs2 fs/ocfs2_dlm fs/isofs fs/udf fs/exfat fs/gfs2 && \
    depmod $KREL

# Create mount points for workspace disk mount and WebDAV mount-share
RUN mkdir -p /workspace /host-workspace

# davfs2 config: no locking, no Expect:100, short timeouts, cache on root fs.
# NOTE: davfs2 has no "[DEFAULT]" section — options are global only when they
# appear before any [mountpoint] section. A literal [DEFAULT] header made every
# option below it apply to a mount point named "DEFAULT", so the defaults
# (dir_refresh 60, delay_upload 10) silently won. dir_refresh/file_refresh 1
# make unison see host changes promptly; delay_upload 0 pushes guest edits back
# without the 10s hold.
RUN mkdir -p /etc/davfs2 && \
    printf 'use_locks 0\nuse_expect100 0\nconnect_timeout 10\nread_timeout 30\ngui_optimize 1\ndir_refresh 1\nfile_refresh 1\ndelay_upload 0\ncache_dir /var/cache/davfs2\ncache_size 50\n' > /etc/davfs2/davfs2.conf && \
    chmod 0644 /etc/davfs2/davfs2.conf && chown 0:0 /etc/davfs2 /etc/davfs2/davfs2.conf

# Serial console: systemd serial-getty generator creates
# serial-getty@<device>.service based on console=<device> on the kernel cmdline.
# We create drop-ins for both ttyS0 (x86_64 pc/microvm) and ttyAMA0 (aarch64
# virt) so auto-login works regardless of which console is active. agetty
# positional args are `baud_rate[,...] port [term]` — the baud list comes
# first, then %I (systemd instance name = the tty device).
# TERM=xterm-256color, not vt100: the console is consumed by xterm.js (the UI
# terminal) and modern host terminals, never a real VT100; vt100 forces TUI
# apps (btop, htop, ...) into monochrome/ASCII fallback. ncurses-base ships
# the xterm-256color terminfo, so the guest resolves it locally.
RUN mkdir -p /etc/systemd/system/serial-getty@ttyS0.service.d && \
    printf '[Service]\nExecStart=\nExecStart=-/sbin/agetty -a root --keep-baud 115200,57600,38400,9600 %%I xterm-256color\nType=idle\n' \
    > /etc/systemd/system/serial-getty@ttyS0.service.d/autologin.conf && \
    mkdir -p /etc/systemd/system/serial-getty@ttyAMA0.service.d && \
    printf '[Service]\nExecStart=\nExecStart=-/sbin/agetty -a root --keep-baud 115200,57600,38400,9600 %%I xterm-256color\nType=idle\n' \
    > /etc/systemd/system/serial-getty@ttyAMA0.service.d/autologin.conf

# Mask unneeded systemd units that could stall in a VM with no hardware.
# systemd-timesyncd is masked: the guest gets correct wall-clock time from the
# QEMU-provided RTC at boot (rtc_cmos on x86-64 pc, rtc-pl031 on aarch64 virt),
# both seeded from the host clock. No NTP/network dependency for time.
RUN systemctl mask \
    bluetooth.service \
    wpa_supplicant.service \
    serial-getty@hvc0.service \
    systemd-timesyncd.service \
    systemd-resolved.service \
    systemd-networkd-wait-online.service \
    fstrim.timer

# /etc/hosts and hostname are set in build-guest.sh after docker export
# (Docker overlayfs prevents in-place editing of /etc/hosts in the base image).
RUN echo sandbox > /etc/hostname

# Container-image hygiene: never ship a machine-id. systemd generates one per
# VM on first boot (into the overlay), so each VM gets a unique id; a
# baked-in id would be shared by every VM built from this base.
RUN rm -f /etc/machine-id /var/lib/dbus/machine-id

# motd
RUN printf '\nsandbox login ready (Ubuntu 24.04)\n' > /etc/motd

# NOTE: No /workspace entry in /etc/fstab. mount-share.service manages the
# workspace disk lifecycle — it formats the raw qcow2 on first boot (blkid
# guard), then mounts it explicitly. If fstab mounted workspace.mount, systemd
# would fail permanently on first boot when the disk has no filesystem.

# SSH: host keys regenerated at build time (ed25519-only server key), fast
# ciphers, root key auth.
# Every shipped host key file is deleted and `ssh-keygen -A` regenerates the
# full set deterministically. This is the durable fix for the base defect the
# mytestvm-provision seed worked around per VM ("0-byte ssh_host_*_key, sshd:
# no hostkeys available"): the base can no longer ship an empty key, so the
# seed's key step is a guarded no-op against this base (and still repairs
# older bases). sshd itself serves only the ed25519 key (HostKey below).
# authorized_keys is injected at build time (build-guest.sh) so the same
# keypair works for host SSH access without manual setup.
# UsePAM yes is load-bearing, not decoration: sshd's compiled default is no,
# and without PAM the session never runs pam_env, so LANG from
# /etc/default/locale (-> /etc/locale.conf, LANG=C.UTF-8 shipped by the base
# image) never reaches ssh sessions — TUI apps refuse to start (btop:
# "No UTF-8 locale detected"). Console logins get it through login's PAM
# stack; sshd has to opt in the same way.
RUN rm -f /etc/ssh/ssh_host_*_key /etc/ssh/ssh_host_*_key.pub && \
    ssh-keygen -A && \
    printf 'HostKey /etc/ssh/ssh_host_ed25519_key\nUsePAM yes\nPasswordAuthentication no\nPermitRootLogin prohibit-password\nClientAliveInterval 30\nCiphers chacha20-poly1305@openssh.com\nKexAlgorithms curve25519-sha256\nMACs umac-64-etm@openssh.com\nSubsystem sftp internal-sftp\n' > /etc/ssh/sshd_config

# debconf: preseed the Noninteractive frontend. The image ships neither
# `dialog` nor perl's Term::ReadLine, so debconf's default frontend chain
# (Dialog -> Readline -> Teletype) prints init warnings on every
# debconf-touching postinst, and Teletype can block on a prompt nobody
# answers. Noninteractive answers defaults silently.
RUN echo 'debconf debconf/frontend select Noninteractive' | debconf-set-selections

# No DHCP client: strict containment boots with -nic none (no eth0 ever
# exists), resolv.conf is managed by valencebox-egress.sh (Fake-DNS at
# 127.0.0.1), cloud-init uses the NoCloud datasource only, and
# systemd-networkd-wait-online is masked. dhcpcd5 install + enable (predecessor
# of the SLIRP-era guest) ran against zero interfaces and was dead weight.
# (Removed 2026-12-28; verified unused: no unit/script in guest/ references
# dhcpcd besides this line.)

# Enable SSH
RUN systemctl enable ssh

# Copy systemd unit files for mount-share, workspace-sync, pty-daemon, mux,
# the shutdown flush (item 31: guest-wins final sync, ordered after the
# sync loop stops and before the tunnel/mounts go away), and the base egress
# preparation + readiness pair (egress must be provably usable before
# cloud-init's bootcmd/packages/final stages run; the cloud-init.service
# drop-in gates the network stage, and cloud-config/cloud-final follow it
# transitively).
COPY etc/systemd/system/mount-share.service /etc/systemd/system/mount-share.service
COPY etc/systemd/system/workspace-sync.service /etc/systemd/system/workspace-sync.service
COPY etc/systemd/system/shutdown-flush.service /etc/systemd/system/shutdown-flush.service
COPY etc/systemd/system/pty-daemon.service /etc/systemd/system/pty-daemon.service
COPY etc/systemd/system/valencebox-mux.service /etc/systemd/system/valencebox-mux.service
COPY etc/systemd/system/valencebox-egress.service /etc/systemd/system/valencebox-egress.service
COPY etc/systemd/system/valencebox-egress-ready.service /etc/systemd/system/valencebox-egress-ready.service
COPY etc/systemd/system/cloud-init.service.d/valencebox-egress.conf /etc/systemd/system/cloud-init.service.d/valencebox-egress.conf
RUN systemctl enable mount-share && systemctl enable workspace-sync && systemctl enable shutdown-flush && systemctl enable pty-daemon && systemctl enable valencebox-mux && systemctl enable valencebox-egress && systemctl enable valencebox-egress-ready

# Copy helper scripts
COPY usr/local/libexec/mount-share.sh /usr/local/libexec/mount-share.sh
COPY usr/local/libexec/valencebox-egress.sh /usr/local/libexec/valencebox-egress.sh
COPY usr/local/libexec/valencebox-egress-ready.sh /usr/local/libexec/valencebox-egress-ready.sh
COPY usr/local/libexec/workspace-sync.sh /usr/local/libexec/workspace-sync.sh
COPY usr/local/libexec/shutdown-flush.sh /usr/local/libexec/shutdown-flush.sh
COPY usr/local/libexec/pty-daemon.py /usr/local/libexec/pty-daemon.py
RUN chmod +x /usr/local/libexec/mount-share.sh /usr/local/libexec/valencebox-egress.sh /usr/local/libexec/valencebox-egress-ready.sh /usr/local/libexec/workspace-sync.sh /usr/local/libexec/shutdown-flush.sh /usr/local/libexec/pty-daemon.py

# Mux tunnel daemon (static musl, no runtime deps)
COPY --from=muxbuild /src/target/release/valencebox-mux /usr/local/sbin/valencebox-mux
RUN chmod 0755 /usr/local/sbin/valencebox-mux

# Strip bloat — deliberately NOT /usr/share/man or /usr/share/doc: those are
# exactly what the baked unminimize step above restored, and deleting them
# here would leave the base half-minimized (dpkg would consider the docs
# installed, so no later unminimize run would ever restore them).
RUN rm -rf /usr/share/info /usr/share/i18n \
    /usr/share/zoneinfo/iso3166.rst /usr/share/licenses \
    /var/cache/* /tmp/* /root/.cache /var/lib/apt/lists/*
