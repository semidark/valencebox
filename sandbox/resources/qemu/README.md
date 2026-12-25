# Bundled QEMU binaries — pointer

**Moved (2026-12-25):** the build-staged QEMU tree now lives at
`stage/resources/qemu/<platform>/` (repo root); the recipes below stage there
(see `docs/rewrite/oracle-freeze-build-decoupling.md`). The macOS HVF
entitlement plist moved to `scripts/hvf-entitlement.plist`. This directory
remains the **electron-builder packaging input** location: the frozen
packaging validators still read `sandbox/resources/qemu/<platform>/`, so copy
the staged tree here before `package:check` / `package:dir`.

Each platform directory (`linux/`, `darwin/`, `win32/`) contains
`qemu-system-x86_64` and any needed shared libraries / DLLs for that platform.

## Source

**All platforms build natively from the tarball pinned in `scripts/qemu.version`
(single source of truth; tarball hashes in `scripts/qemu.sha256`).** That is the
single build-centred flow; do not populate the staged directories from package
managers or downloaded binaries. There is **no system-QEMU fallback**: the app
throws when a staged build is missing.

```sh
./scripts/build-qemu.sh linux    # static build, KVM enabled (Docker container)
TARGET_LIST="aarch64-softmmu,x86_64-softmmu" ./scripts/build-qemu.sh darwin   # HVF enabled
scripts\build-qemu.ps1           # Windows: native MSYS2 UCRT64 build
```

Each recipe verifies the tarball hash, stages `qemu-system-*` + `qemu-img` +
firmware into `stage/resources/qemu/<platform>/`, and writes `MANIFEST.json`
recording the version and target list. A directory without `MANIFEST.json`
holds unprovenanced binaries — rebuild rather than trust them.

- **Linux:** static musl build (Alpine container), `--enable-kvm --enable-slirp`;
  the script verifies the binaries are statically linked.
- **macOS:** native build with `--enable-hvf --enable-slirp --enable-zstd`;
  bundles dylibs and ad-hoc codesigns with `scripts/hvf-entitlement.plist`.
  Build-time deps (meson, ninja, pkg-config, pixman, glib) come from Homebrew on
  the build machine only; the script fails if any Homebrew paths leak into the
  staged binaries' load commands.
- **Windows:** native build via `scripts/build-qemu.ps1` using the MSYS2 UCRT64
  toolchain (MSYS2 + PowerShell 7 required; `winget install MSYS2.MSYS2`).

## Dev workflow

During development the code first checks the staged tree
(`stage/resources/qemu/<platform>/`, overridable with
`VALENCEBOX_RESOURCES_ROOT` / `--resources-root`), then falls back to `$PATH`
(allowing the use of a system-installed QEMU).

## Firmware blobs

QEMU looks for firmware in its own `pc-bios/` directory relative to the
binary's install prefix. When bundling a portable build, copy these files
alongside the binary:
- `bios-256k.bin`
- `vgabios-stdvga.bin`
- `edk2-x86_64-code.fd` (UEFI, if needed)
- virtio option ROMs (`efi-virtio.rom`, etc.)
