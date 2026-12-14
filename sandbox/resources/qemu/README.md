# Bundled QEMU binaries

Each platform directory (`linux/`, `darwin/`, `win32/`) contains
`qemu-system-x86_64` and any needed shared libraries / DLLs for that platform.

## Source

**All platforms build from the pinned upstream tarball via
`scripts/build-qemu.sh` (repo root, or `npm run build:qemu` from `sandbox/`).**
That is the single build-centred flow; do not populate these directories from
package managers or downloaded binaries. The script pins `QEMU_VERSION`
(override with `QEMU_VERSION=x.y.z`), builds per-platform recipes into
`resources/qemu/<platform>/`, bundles the needed firmware blobs, and (on macOS)
bundles dylibs and ad-hoc codesigns with `hvf-entitlement.plist`.

```sh
./scripts/build-qemu.sh linux    # static build, KVM enabled
./scripts/build-qemu.sh darwin   # HVF enabled; set TARGET_LIST to include aarch64-softmmu on Apple Silicon
./scripts/build-qemu.sh win32    # PLACEHOLDER: MinGW cross-build not implemented yet
```

- **Linux:** static musl build (Alpine container), `--enable-kvm --enable-slirp`;
  the script verifies the binaries are statically linked.
- **macOS:** native build with `--enable-hvf --enable-slirp --enable-zstd`;
  also produces `qemu-img`. Build-time deps (meson, ninja, pkg-config, pixman,
  glib) come from Homebrew on the build machine only; the script fails if any
  Homebrew paths leak into the staged binaries' load commands.
- **Windows:** not yet implemented in the script (needs a MinGW cross-build with
  `--enable-whpx`). Until then, whatever is checked in under `win32/` is
  unversioned by the shared flow — record its provenance wherever it is used.

## Dev workflow

During development the code first checks for a binary in this tree, then falls
back to `$PATH` (allowing the use of a system-installed QEMU).

## Firmware blobs

QEMU looks for firmware in its own `pc-bios/` directory relative to the
binary's install prefix. When bundling a portable build, copy these files
alongside the binary:
- `bios-256k.bin`
- `vgabios-stdvga.bin`
- `edk2-x86_64-code.fd` (UEFI, if needed)
- virtio option ROMs (`efi-virtio.rom`, etc.)
