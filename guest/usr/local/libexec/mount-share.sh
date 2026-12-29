#!/bin/sh
# Format workspace qcow2 if needed, write WebDAV secrets from QEMU fw_cfg,
# and mount /workspace. Egress preparation (DNS/routes/redirects, MITM CA,
# proxy/secret profile files) was split out to valencebox-egress.sh so a slow
# or failing workspace disk can never delay or prevent egress readiness.
set -e

mkdir -p /workspace /host-workspace

# ---- Resolve block devices by stable virtio serial (design item 27) ----
# The host attaches root/workspace/seed with virtio serials vbroot/vbws/vbseed
# (qemu.ts block graph), so udev exposes /dev/disk/by-id/virtio-<serial>
# symlinks that do not depend on kernel enumeration order. Resolve those so a
# change in attach order can never make the guest format/mount/resize the wrong
# disk. Fall back to the legacy fixed names if the by-id link never appears
# (e.g. udev not yet settled), so the guest still boots. The seed is discovered
# by cloud-init via the CIDATA label, so it is not resolved here.
resolve_disk() {
  # $1 = by-id link name (e.g. virtio-vbws), $2 = legacy fallback (e.g. /dev/vdb)
  link="/dev/disk/by-id/$1"
  i=0
  while [ ! -e "$link" ] && [ "$i" -lt 60 ]; do
    sleep 0.5
    i=$((i + 1))
  done
  if [ -e "$link" ]; then
    readlink -f "$link"
  else
    printf '%s\n' "$2"
  fi
}

ROOT_DEV=$(resolve_disk virtio-vbroot /dev/vda)
WS_DEV=$(resolve_disk virtio-vbws /dev/vdb)

# Format workspace disk safely ONLY if not already formatted (prevents data
# loss on reboot). blkid exits non-zero when no filesystem is detected.
if [ -b "$WS_DEV" ]; then
  if ! blkid "$WS_DEV" >/dev/null 2>&1; then
    echo "Formatting $WS_DEV as ext4..."
    mkfs.ext4 -F -q "$WS_DEV"
  fi
fi

# Explicitly mount /workspace if not already mounted. On a subsequent boot
# systemd may mount it early via the fstab-generated workspace.mount, but on
# the very first boot (disk unformatted at fstab parse time) we must handle it.
if [ -b "$WS_DEV" ] && ! mountpoint -q /workspace; then
  echo "Mounting $WS_DEV on /workspace..."
  mount -o noatime "$WS_DEV" /workspace
fi

# The host services ride the valencebox-mux daemon's guest-loopback relays
# (the fw_cfg share config carries the share relay port). The tunnel itself
# is waited for and proven by valencebox-egress(-ready).service, not here.
SHARE_HOST="127.0.0.1"

# ---- Grow filesystems if the qcow2 was resized larger on the host ----
# resize2fs with no size argument grows the fs to the device size and is a
# no-op (exit 0) when already full. Online resize is supported for mounted
# ext4. Grow-only: never shrinks, never reformats. Failures are logged, not
# fatal — the existing filesystem still mounts and works.
if [ -b "$ROOT_DEV" ]; then
  resize2fs "$ROOT_DEV" >/dev/null 2>&1 || echo "WARNING: resize2fs $ROOT_DEV failed (root fs unchanged)" >&2
fi
if [ -b "$WS_DEV" ] && mountpoint -q /workspace; then
  resize2fs "$WS_DEV" >/dev/null 2>&1 || echo "WARNING: resize2fs $WS_DEV failed (workspace fs unchanged)" >&2
fi

# ---- Read QEMU fw_cfg config ----
# The host writes these files before boot; they are not visible on the command line.
modprobe qemu_fw_cfg 2>/dev/null || true

FW_CFG_BASE="/sys/firmware/qemu_fw_cfg/by_name"

share_config_path="${FW_CFG_BASE}/opt/org.valencebox.config/raw"
if [ -f "$share_config_path" ]; then
  SHARE_RAW=$(cat "$share_config_path")
  port=$(echo "$SHARE_RAW" | sed -n 's/.*"port":\([0-9]*\).*/\1/p')
  token=$(echo "$SHARE_RAW" | sed -n 's/.*"token":"\([^"]*\)".*/\1/p')
fi

# ---- WebDAV share ----
if [ -n "$port" ] && [ -n "$token" ]; then
  mkdir -p /etc/davfs2
  echo "http://${SHARE_HOST}:${port}/ valence ${token}" > /etc/davfs2/secrets
  chmod 0600 /etc/davfs2/secrets
  chown 0:0 /etc/davfs2/secrets 2>/dev/null || true
  chown 0:0 /etc/davfs2 2>/dev/null || true

  mkdir -p /var/cache/davfs2
  chmod 0700 /var/cache/davfs2
fi

# The MITM CA install, the generated proxy/secret profile files, and the
# transparent-proxy plumbing moved to valencebox-egress.sh (egress must not
# wait on workspace disk work). The in-process exports the old block ended
# with were dead under systemd (the unit's process exits; nothing inherits
# them) and were not carried over.
