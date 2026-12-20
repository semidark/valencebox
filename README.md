# ValenceBox

> [!NOTE]
> **Cross-platform and packaged.** ValenceBox runs QEMU-backed x86-64 or
> aarch64 Linux microVMs as isolated coding sandboxes for an AI agent —
> native-speed file I/O against a real ext4 disk, bidirectional host↔guest
> file sync, and controlled network egress.
> **Strict network containment is the only mode** on every platform: each VM
> boots with no NIC at all, and every byte of guest egress is forced through a
> host-side proxy over a multiplexed virtio-serial tunnel. Directory packaging
> is verified on Linux (x64), macOS (arm64) and Windows (x64), including
> strict-mode boot gates on each platform. Windows Authenticode signing is in
> progress (see [`CODE_SIGNING.md`](CODE_SIGNING.md)). This is not a security
> audit; see [`sandbox/HARDENING.md`](sandbox/HARDENING.md) for implementation
> limits.

Each VM is an Ubuntu 24.04 guest under QEMU (KVM / WHPX / HVF / TCG). Several
named VMs run side by side on one host, driven from the `vb` CLI, scripts, or
the Electron app. The **engine lives outside Electron**: every running VM is
owned by its own detached Node worker process that holds that VM's QEMU child,
tunnel, egress proxy, and file sync. Clients (`vb`, the Electron app) are
peers that talk to workers over per-VM Unix sockets — **VMs outlive every
client**, and quitting Electron never stops a VM.

## Highlights

- **Strict network containment is the only mode** (all platforms): the VM
  boots with `-nic none` — no guest NIC, no UDP, no ICMP. The only guest↔host
  data path is a multiplexed virtio-serial tunnel; all guest egress passes a
  host-side `EgressProxy` with allowlist/denylist policy, optional MITM secret
  injection, and optional corporate upstream chaining. See
  [`sandbox/docs/NET-CONTAINMENT.md`](sandbox/docs/NET-CONTAINMENT.md).
- **One detached worker per VM** (Node 24 LTS, never the Electron binary):
  holds QEMU, the tunnel, the proxy, the WebDAV share, and sync. No central
  daemon; the state directory is the registry (one dir per VM, list by
  enumeration, delete by removal).
- **Host↔guest file sync over the tunnel**: plain-HTTP WebDAV share mirrored
  into the guest workspace via unison. The host directory is canonical.
- **No direct filesystem passthrough** (9p/virtiofs): `/workspace` is a
  synced qcow2 working tree; `node_modules`, `.git`, `.DS_Store` and
  `lost+found` are never synced.
- **Snapshots are not implemented.** Disk state persists per VM (qcow2
  overlay over a content-addressed base); RAM and device state do not
  survive a stop.

## Releases

- **v0.1.0** (2026-12-20) — first tagged release: P0 directory-packaging
  milestone. Packaging, validators and strict-mode boot are verified on
  Linux/x64, macOS/arm64 and Windows/x64 (evidence:
  [`sandbox/docs/packaging.md`](sandbox/docs/packaging.md),
  [`sandbox/docs/win32-results.md`](sandbox/docs/win32-results.md)). Source
  only — no installers or signed binaries yet; Windows Authenticode signing
  is in progress (see [`CODE_SIGNING.md`](CODE_SIGNING.md)).

## Requirements

- **Node 24 LTS** (`engine-strict` refuses anything else)
- **Docker** (to build the guest images — Ubuntu rootfs → disks + kernel)
- **QEMU built from source** (bundled, per-platform; **no system-QEMU
  fallback**). Version pinned in `scripts/qemu.version`, hashes verified in
  `scripts/qemu.sha256`, staged under
  `sandbox/resources/qemu/<platform>/` with a `MANIFEST.json`.

## Quick start

```sh
# from the repo root — build QEMU for this platform (once; mandatory)
bash scripts/build-qemu.sh            # Windows: pwsh scripts/build-qemu.ps1

cd sandbox
npm install
npm run images:all                    # build x86-64 + arm64 guest assets (Docker)
npm run build                         # compile TS → dist/

# create and boot a VM with `vb` (the primary interface):
node dist/cli/vb.js create web --workspace ~/src/web
node dist/cli/vb.js start web
node dist/cli/vb.js ssh web
node dist/cli/vb.js stop web
```

`vb` is the primary interface and ships inside the packaged app
(`resources/app/dist/cli/vb.js`); for development use `npm link` or
`node dist/cli/vb.js`. The Electron app (`npm start`) is an optional client
that enumerates the registry and shows a serial console — it can always be
replaced by `vb`. On Linux dev machines without a SUID `chrome-sandbox`
binary, use `npm run start:no-sandbox`.

Full reference — verbs, exit-code contract, state layout, socket trust model,
SSH recipes — in [`sandbox/docs/vb-cli.md`](sandbox/docs/vb-cli.md).

### Pointing a VM at your own project

There is no `WORKSPACE_DIR` environment variable. The host workspace is
chosen at create time (`vb create <id> --workspace <dir>`), stored in the VM
spec, and defaults to `<state-dir>/workspaces/<id>`; host-wide defaults live
in `sandbox.config.json` (`workspaceDir`, `egress`, `accel`, `memMb`, `smp`,
`portForwards` — see [`sandbox/docs/CONFIG.md`](sandbox/docs/CONFIG.md)).
Workspaces must be disjoint per VM; `vb rm` never touches the host workspace.

## Guests

| Arch | Default on | Acceleration |
|------|------------|--------------|
| **x86-64** | Linux, Windows | KVM / WHPX / TCG (`tcg,thread=multi` → `pc` machine) |
| **aarch64** | Apple Silicon (macOS) | HVF / TCG |

The aarch64 guest is selected automatically on Apple Silicon when the aarch64
QEMU binary and arm64 guest images are present. Machine selection maps
hardware acceleration to `microvm` (x86-64, MMIO virtio), forced
`tcg,thread=multi` to `pc` (PCI), and aarch64 to `virt`. **Known gap:**
macOS x86-64 auto mode resolves bare `tcg` first, which the profile maps to
`microvm` — not a verified boot path. Never assume generic TCG fallback
succeeds. See [`sandbox/docs/qemu.md`](sandbox/docs/qemu.md).

## Repository layout

| Path | What it is |
|------|------------|
| [`sandbox/`](sandbox/) | **The product** (TypeScript/Electron: worker-per-VM engine, `vb` CLI, Electron client, guest images, staged QEMU). Start here — see [`sandbox/README.md`](sandbox/README.md). |
| [`scripts/build-qemu.sh`](scripts/build-qemu.sh) / [`scripts/build-qemu.ps1`](scripts/build-qemu.ps1) | Build QEMU from source. Produces `sandbox/resources/qemu/<platform>/` with binary, firmware, and dylibs. |
| [`AGENTS.md`](AGENTS.md) | Authoritative current-state reference for the architecture (not end-user docs). |

### Documentation

- [`sandbox/README.md`](sandbox/README.md) — build, test, architecture, egress config
- [`sandbox/HARDENING.md`](sandbox/HARDENING.md) — security controls, limitations, follow-ups (not an audit)
- [`sandbox/docs/qemu.md`](sandbox/docs/qemu.md) — QEMU architecture and machine selection
- [`sandbox/docs/NET-CONTAINMENT.md`](sandbox/docs/NET-CONTAINMENT.md) — strict containment design
- [`sandbox/docs/CONFIG.md`](sandbox/docs/CONFIG.md) — full `sandbox.config.json` reference
- [`sandbox/docs/vb-cli.md`](sandbox/docs/vb-cli.md) — `vb` CLI reference and SSH recipes

## License

AGPL-3.0-only — see [`LICENSE`](LICENSE). Third-party attributions (xterm.js,
QEMU firmware blobs) are listed in
[`sandbox/THIRD_PARTY_LICENSES.md`](sandbox/THIRD_PARTY_LICENSES.md).

## Community

- [Code of Conduct](CODE_OF_CONDUCT.md) — participation guidelines
- [Code signing policy](CODE_SIGNING.md) — how release artifacts are signed
  (SignPath.io OSS program)

## Codeindex
[![Ask DeepWiki](https://deepwiki.com/badge.svg)](https://deepwiki.com/semidark/valencebox)
