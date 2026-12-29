#!/bin/sh
# Build the Ubuntu guest rootfs for QEMU direct kernel boot.
# Supports x86-64 (default) and arm64 (--arch arm64) targets.
# Output (stage/images/): root.qcow2, vmlinuz.bin, initramfs.bin, workspace.qcow2
# On arm64: root-arm64.qcow2, vmlinuz-arm64.bin, initramfs-arm64.bin, workspace-arm64.qcow2
#
# Host requirements: Docker only. Everything after `docker export` runs inside
# a container — the old host-side steps (tar extract, dd, mkfs mount, qemu-img)
# failed on Windows (spike F2/F3: unprivileged tar cannot create symlinks;
# qemu-img was not staged) and left root-owned staging on the host.
set -e
cd "$(dirname "$0")/.."

ARCH=""
SUFFIX=""
PLATFORM_FLAG=""
while [ $# -gt 0 ]; do
  case "$1" in
    --arch)
      shift
      ARCH="$1"
      shift
      ;;
    *)
      echo "unknown option: $1"
      echo "usage: $0 [--arch amd64|arm64]"
      exit 1
      ;;
  esac
done

# Default to host architecture
if [ -z "$ARCH" ]; then
  ARCH=$(uname -m)
  case "$ARCH" in
    x86_64) ARCH="amd64" ;;
    aarch64|arm64) ARCH="arm64" ;;
    *) echo "unsupported host arch: $ARCH"; exit 1 ;;
  esac
fi

case "$ARCH" in
  amd64)
    SUFFIX=""
    PLATFORM_FLAG="linux/amd64"
    ;;
  arm64)
    SUFFIX="-arm64"
    PLATFORM_FLAG="linux/arm64"
    ;;
  *)
    echo "unsupported target arch: $ARCH (use amd64 or arm64)"
    exit 1
    ;;
esac

GUEST_ARCH_LABEL=$(echo "$ARCH" | sed 's/amd64/x86-64/')

# Host architecture + cross flag (M-33): only a host whose arch differs from
# the target needs emulation. The old code keyed binfmt off the TARGET
# ("$ARCH" != amd64), which ran a privileged binfmt container on native Apple
# Silicon for nothing — and SKIPPED it for an arm64 host building an amd64
# target, which then died with exec format errors inside the build.
HOST_ARCH=$(uname -m)
case "$HOST_ARCH" in
  x86_64) HOST_ARCH="amd64" ;;
  aarch64|arm64) HOST_ARCH="arm64" ;;
  *) echo "unsupported host arch: $HOST_ARCH"; exit 1 ;;
esac

CROSS=0
if [ "$HOST_ARCH" != "$ARCH" ]; then
  CROSS=1
fi

# Register QEMU user-mode emulators for cross-arch Docker builds (e.g., arm64
# on x86-64 host). Idempotent — safe to run every build; skipped for native.
if [ "$CROSS" = 1 ]; then
  docker run --privileged --rm tonistiigi/binfmt --install "$ARCH" 2>/dev/null || true
fi

mkdir -p stage/images

# Root image size: at least 25 GiB for growth (qcow2 is sparse — the virtual
# ceiling costs nothing on the host until written). 5 GiB ran out as soon as
# Node + Python + uv + toolchains were installed inside the VM. 25% slack.
MIN_ROOT_MB="${MIN_ROOT_MB:-25600}"
# Workspace disk (sparse qcow2; 1 GiB was too small for real projects)
WSZ="${WORKSPACE_MB:-10240}"

echo "==> building guest docker image ($GUEST_ARCH_LABEL Ubuntu, linux-image-virtual)"
# One tag variable shared by build + create (M-33): the old code duplicated
# the tag logic in two places and only used buildx for the arm64 branch.
GUEST_TAG="sandbox-guest"
if [ "$CROSS" = 1 ]; then
  # Cross build: buildx with --load so the emulated image lands in the local
  # image store, under an arch-suffixed tag that cannot clobber the native
  # `sandbox-guest` tag on this host (both arches may be built on one Mac).
  GUEST_TAG="sandbox-guest-$ARCH"
  docker buildx build \
    --platform="$PLATFORM_FLAG" \
    -t "$GUEST_TAG" \
    -f guest/Dockerfile \
    --load \
    guest
else
  # Native build: plain docker build — no emulation, no buildx needed.
  docker build \
    --platform="$PLATFORM_FLAG" \
    -t "$GUEST_TAG" \
    -f guest/Dockerfile guest
fi

echo "==> exporting rootfs"
docker rm -f sandbox-export-"$ARCH" >/dev/null 2>&1 || true
docker create --platform="$PLATFORM_FLAG" --name sandbox-export-"$ARCH" \
  "$GUEST_TAG" \
  >/dev/null
docker export sandbox-export-"$ARCH" -o stage/images/rootfs"$SUFFIX".tar
docker rm sandbox-export-"$ARCH" >/dev/null

# Generate vm-debug SSH keypair (public key is injected into the guest by the
# pipeline below). The private key stays in stage/images/ for host-side SSH access.
if [ ! -f stage/images/vm-debug ]; then
  ssh-keygen -t ed25519 -f stage/images/vm-debug -N '' -q -C 'vm-debug@valencebox'
fi

# ---- rootfs → qcow2 pipeline, entirely inside one container ----
# Runs as root inside the container: symlinks, sparse files, ownership fixes
# all work regardless of the host OS or the host filesystem of the bind mount.
# label=disable: SELinux (enforcing on RHEL hosts) would otherwise deny the
# container access to host-mounted paths; :Z relabeling of shared dirs is refused.
# Outputs are written to *.tmp and renamed last: a mid-pipeline failure can
# never destroy the previously good images (spike F2 destructive-order fix).
# pwd -W: Git Bash prints Windows-style paths that Docker Desktop needs;
# plain pwd is correct everywhere else.
IMAGES_MOUNT="$(cd stage/images && { pwd -W 2>/dev/null || pwd; })"
echo "==> building root${SUFFIX}.qcow2 + workspace${SUFFIX}.qcow2 (container pipeline)"
docker run --rm --platform="$PLATFORM_FLAG" --security-opt label=disable \
  -v "$IMAGES_MOUNT:/images" \
  -e MIN_ROOT_MB="$MIN_ROOT_MB" \
  -e WSZ="$WSZ" \
  -e SUFFIX="$SUFFIX" \
  ubuntu:24.04 sh -euc '
    apt-get update -qq && apt-get install -y -qq e2fsprogs qemu-utils >/dev/null
    mkdir -p /stage
    tar -xf "/images/rootfs${SUFFIX}.tar" -C /stage --numeric-owner

    # hostname + hosts
    echo sandbox > /stage/etc/hostname
    printf "127.0.0.1\tlocalhost sandbox\n" > /stage/etc/hosts

    # vm-debug key injection (keypair generated host-side, pub key mounted)
    mkdir -p /stage/root/.ssh
    cp /images/vm-debug.pub /stage/root/.ssh/authorized_keys
    chmod 700 /stage/root/.ssh
    chmod 600 /stage/root/.ssh/authorized_keys
    chown -R root:root /stage/root/.ssh

    # Base-state gates (fail-closed): the base must ship unminimized with
    # valid host keys — both are baked in guest/Dockerfile. A regression
    # here would silently push minutes of unminimize and sshd key repair
    # back onto every VM first boot.
    [ ! -e /stage/etc/dpkg/dpkg.cfg.d/excludes ] \
      || { echo "ERROR: base is still minimized (/etc/dpkg/dpkg.cfg.d/excludes present)" >&2; exit 1; }
    [ -s /stage/etc/ssh/ssh_host_ed25519_key ] \
      || { echo "ERROR: base ships no ed25519 host key" >&2; exit 1; }

    rm -f /stage/.dockerenv
    # The ubuntu base image ships /usr/sbin/policy-rc.d (exit 101) to stop
    # invoke-rc.d from starting daemons during Docker builds. A bootable VM
    # must not inherit it — every apt-installed service (postgresql, polkit,
    # ...) refuses to start until it is removed.
    rm -f /stage/usr/sbin/policy-rc.d

    # Extract kernel + initramfs for direct kernel boot
    KREL=$(ls /stage/lib/modules | head -1)
    [ -n "$KREL" ] || { echo "ERROR: no kernel modules found in exported rootfs" >&2; exit 1; }
    # M15/M-33: write the .tmp files now but defer EVERY rename until the
    # mkfs.ext4 + qemu-img steps below all succeed (the container runs with
    # `sh -e`, so any failure aborts before the publish block at the end).
    # The old code renamed vmlinuz/initramfs immediately after `install`, so
    # any later failure left the image set half-new (new kernel, old rootfs).
    install -m 0644 "/stage/boot/vmlinuz-$KREL" "/images/vmlinuz${SUFFIX}.bin.tmp"
    install -m 0644 "/stage/boot/initrd.img-$KREL" "/images/initramfs${SUFFIX}.bin.tmp"
    rm -rf /stage/boot/*

    # Root image size: rootfs size + 25% slack, floor MIN_ROOT_MB.
    SZ=$(du -sm /stage | cut -f1); SZ=$((SZ + SZ / 4))
    [ "$SZ" -lt "$MIN_ROOT_MB" ] && SZ=$MIN_ROOT_MB

    # Sparse raw image on the container fs (sparse works there regardless of
    # the host filesystem). mkfs.ext4 -d copies the top-level directory
    # ownership onto / inside the guest — force 0:0 so sshd StrictModes,
    # systemd-tmpfiles and davfs2 all behave.
    chown 0:0 /stage
    dd if=/dev/zero of=/rootfs.img bs=1M count=0 seek="$SZ" status=none
    mkfs.ext4 -q -d /stage -L sandboxroot /rootfs.img

    # qcow2 outputs land as .tmp (workspace included); nothing is renamed
    # until the publish block below.
    qemu-img convert -f raw -O qcow2 /rootfs.img "/images/root${SUFFIX}.qcow2.tmp"
    rm -f /rootfs.img
    qemu-img create -f qcow2 "/images/workspace${SUFFIX}.qcow2.tmp" "${WSZ}M"

    # Publish block (M15): every destructive step above succeeded — `sh -e`
    # aborts the container otherwise — so these renames can never leave a
    # half-new image set (the spike-F2 destructive-order invariant, extended
    # from the qcow2 outputs to the kernel/initramfs pair).
    mv -f "/images/vmlinuz${SUFFIX}.bin.tmp" "/images/vmlinuz${SUFFIX}.bin"
    mv -f "/images/initramfs${SUFFIX}.bin.tmp" "/images/initramfs${SUFFIX}.bin"
    mv -f "/images/root${SUFFIX}.qcow2.tmp" "/images/root${SUFFIX}.qcow2"
    mv -f "/images/workspace${SUFFIX}.qcow2.tmp" "/images/workspace${SUFFIX}.qcow2"
  '

# Base-image manifest (design item 29): version + sha256 digests of the base
# file set, emitted next to the images. The registry's importBase re-hashes
# the actual bytes and refuses on digest mismatch, then computes the
# domain-separated content hash itself — this manifest is provenance, not
# trust. GUEST_VERSION pins the version string for reproducible labels.
# The `unminimized` flavor tag marks the base that baked unminimize + host-key
# regen in (guest/Dockerfile); it shows up in the engine's base-upgrade hint
# (`vb start` exit 2 → `vb rebuild`).
GUEST_VERSION="${GUEST_VERSION:-ubuntu24.04-unminimized-$(date -u +%Y.%m.%d)}"
if [ "$ARCH" = "arm64" ]; then ARCH_LABEL="aarch64"; else ARCH_LABEL="x86_64"; fi
sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | awk '{print $1}'
  else shasum -a 256 "$1" | awk '{print $1}'; fi
}
H_ROOT=$(sha256_of "stage/images/root${SUFFIX}.qcow2")
H_VML=$(sha256_of "stage/images/vmlinuz${SUFFIX}.bin")
H_INIT=$(sha256_of "stage/images/initramfs${SUFFIX}.bin")
# Domain-separated base content hash — byte-identical to the engine's
# vb-hash base_digest: sha256("valencebox-base-v1\n" + arch + "\n" +
# "root.qcow2\n" + <sha> + "\n" + "vmlinuz.bin\n" + <sha> + "\n" +
# "initramfs.bin\n" + <sha> + "\n"). The worker's base-upgrade hint
# (vb-workerd gates.rs base_gate) reads this `hash` member from the
# images-dir manifest to tell VMs their registered base is stale
# (vb start exit 2 → vb rebuild); without it the hint silently never fires.
H_BASE=$(printf 'valencebox-base-v1\n%s\nroot.qcow2\n%s\nvmlinuz.bin\n%s\ninitramfs.bin\n%s\n' \
  "$ARCH_LABEL" "$H_ROOT" "$H_VML" "$H_INIT" | {
    if command -v sha256sum >/dev/null 2>&1; then sha256sum
    else shasum -a 256; fi
  } | awk '{print $1}')
# M15: the manifest is written via .tmp + mv -f like the images — a partial
# write can never leave a truncated base-manifest.json next to good images
# (the worker's base_gate reads it; broken JSON would silently kill the
# base-upgrade hint).
cat > "stage/images/base-manifest${SUFFIX}.json.tmp" <<EOF
{
  "schemaVersion": 1,
  "version": "$GUEST_VERSION",
  "arch": "$ARCH_LABEL",
  "hash": "$H_BASE",
  "files": {
    "root.qcow2": "$H_ROOT",
    "vmlinuz.bin": "$H_VML",
    "initramfs.bin": "$H_INIT"
  }
}
EOF
mv -f "stage/images/base-manifest${SUFFIX}.json.tmp" "stage/images/base-manifest${SUFFIX}.json"

rm -f "stage/images/rootfs${SUFFIX}.tar"

echo "==> done"
ls -lh stage/images/ | grep -- "${SUFFIX}" || ls -lh stage/images/
