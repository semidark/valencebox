# ValenceBox

Give your coding agent — or any code you don't fully trust — a real Linux
machine, not the keys to yours.

ValenceBox runs genuine QEMU-backed Linux VMs — Ubuntu 24.04, x86-64 or
aarch64 — with hardware acceleration where your OS has it (KVM on Linux, WHPX
on Windows, HVF on Apple Silicon). Each VM lives on its own native ext4
workspace disk at virtio-blk speed, syncs bidirectionally with a directory on
your host, and reaches the network only through a policy you control. Not a
container, not an emulated toy: a real VM on your real hardware, doing real
work.

## Why ValenceBox is cool

**1. The guest has no NIC — ever, on any platform.** The VM boots with *no
network interface at all* — no virtual network device exists, and there is no
"uncontained" mode: containment is the architecture, not a toggle. The only
guest↔host data path is a multiplexed virtio-serial tunnel, and every byte of
guest egress is forced through a host-side proxy where your policy applies.
Read the design — and the threat model, including what this does *not*
protect — in
[`sandbox/docs/NET-CONTAINMENT.md`](sandbox/docs/NET-CONTAINMENT.md) and
[`sandbox/docs/THREAT-MODEL.md`](sandbox/docs/THREAT-MODEL.md).

**2. Egress policy is real policy.** Allowlist or denylist hosts and ports;
optionally intercept TLS ("MITM") to inject secrets into requests without
putting real credentials in the guest; chain through a corporate proxy when
that's your world. Even non-proxy-aware guest processes get steered through
the same proxy, so the policy can't be bypassed by a guest that ignores
`http_proxy`.

**3. It's a VM you actually work inside, and your files are in both
places.** `/workspace` is a real ext4 disk, not a mounted folder — native
filesystem semantics at near-native speed. Your project lives (canonically)
in a host directory and is mirrored into the guest over WebDAV + unison;
`node_modules`, `.git` and friends never cross the wire — run package
managers inside the guest.

**4. VMs outlive every client.** Each running VM is owned by a detached
worker process. Close your terminal, quit the app — the VM keeps running.
There is no central daemon; the state directory *is* the registry. The
`vb` CLI and a small optional Electron app are peers that talk to a
worker when they need it.

**5. Many sandboxes, side by side.** Create named VMs (`web`, `ci`,
`untrusted-script`…) with per-VM workspaces, memory, CPUs and egress rules.
Isolation is per-VM, so experiments — or untrusted agents — stay in their
corner.

## Quick start

Grab the archive for your OS from the
[**releases page**](https://github.com/semidark/valencebox/releases)
(v0.1.1+, one archive per platform, each with a `SHA256SUMS.txt`):

| OS | Archive | Extract |
|---|---|---|
| Linux (x64) | `valencebox-<tag>-linux-x64.tar.gz` | `tar xzf …` |
| Windows (x64) | `valencebox-<tag>-win-x64.zip` | Explorer or `tar -xf` |
| macOS (arm64) | `valencebox-<tag>-mac-arm64.tar.gz` | `tar xzf …` |

Requirements: **system Node.js 24 LTS** (see below). Packages don't install
`vb` on your PATH — point a shell alias at the bundled CLI:

```sh
# Linux
alias vb='node linux-unpacked/resources/app/dist/cli/vb.js'
# macOS
alias vb='node mac-arm64/ValenceBox.app/Contents/Resources/app/dist/cli/vb.js'
# Windows: node win-unpacked\resources\app\dist\cli\vb.js
```

Then the whole workflow is four commands:

```sh
vb create web --workspace ~/src/web   # create a VM pointed at a real folder
vb start web                          # boot it (first boot takes a moment)
vb ssh web                            # you're in — it's a real Ubuntu VM
vb stop web                           # graceful stop; disk state persists
```

An optional Electron app (`ValenceBox.app` / `ValenceBox.exe`) offers the
same VM lifecycle with a serial console. Full CLI reference — verbs, exit
codes, SSH recipes, state layout — in
[`sandbox/docs/vb-cli.md`](sandbox/docs/vb-cli.md); configuration
(`workspaceDir`, egress policy, port forwards, …) in
[`sandbox/docs/CONFIG.md`](sandbox/docs/CONFIG.md).

## Requirements

- **Node.js 24 LTS** — a hard requirement, stated plainly: release packages
  deliberately bundle no Node runtime, and the engine refuses anything other
  than Node 24 (`engine-strict`). Without it, `vb` won't run.
- **macOS:** the app is ad-hoc signed only (not notarized), so clear
  Gatekeeper quarantine on first run:
  `xattr -dr com.apple.quarantine mac-arm64`.
- **Windows:** if Smart App Control is On, it blocks the unsigned bundled
  QEMU binary — Smart App Control must be off (or signing added later).

## Release status — honest signing table

Per the project's signing policy
([`CODE_SIGNING.md`](CODE_SIGNING.md) —
details in [`docs/release-pipeline.md`](docs/release-pipeline.md)):

| Platform | Artifact | Signing status | What that means for you |
|---|---|---|---|
| Linux x64 | `valencebox-<tag>-linux-x64.tar.gz` | Unsigned | Runs as-is; no reputation signal |
| Windows x64 | `valencebox-<tag>-win-x64.zip` | **Not Authenticode-signed** | Smart App Control, when On, blocks the unsigned QEMU; needs SAC off for now |
| macOS arm64 | `valencebox-<tag>-mac-arm64.tar.gz` | **Ad-hoc signed only, not notarized** | Remove the quarantine attribute manually (see Requirements) |

There are no installers, no auto-updates, and no bundled Node. Also: packaged
`vb ssh` **refuses by design** until release credential provisioning lands —
debug keys are dev-only and never shipped.

## Honest limits

- **No snapshots of RAM or device state.** Stopping a VM loses running
  processes (disk state persists per VM). Don't plan around checkpointing a
  live session.
- **Not a security audit.** The containment story is real and boot-verified
  on all three platforms, but the project states its implementation limits —
  guest processes run as root, host↔guest sync is a preference not a
  durability guarantee, and the guest itself is not a hardened compartment —
  in [`sandbox/HARDENING.md`](sandbox/HARDENING.md). The threat model and
  explicit non-goals are in
  [`sandbox/docs/THREAT-MODEL.md`](sandbox/docs/THREAT-MODEL.md); report
  issues via [SECURITY.md](SECURITY.md). Read these before trusting a VM
  with more than you should.
- **Synced, not crash-safe.** Host↔guest file sync is poll-based (not an
  on-write filesystem); the host directory is canonical, but unsynced guest
  edits can be lost on a hard stop.

## Building from source

Possible, and fully documented — but it's a real build: guest images come
from Docker builds, and QEMU is compiled from pinned sources per platform
(no system-QEMU fallback). Start at
[`sandbox/README.md`](sandbox/README.md), with
[`sandbox/docs/build-from-source.md`](sandbox/docs/build-from-source.md) for
per-platform build prerequisites and
[`sandbox/docs/packaging.md`](sandbox/docs/packaging.md) for packaging.

## Documentation

- [`sandbox/docs/NET-CONTAINMENT.md`](sandbox/docs/NET-CONTAINMENT.md) — the containment design: tunnel, proxy, policy, gaps
- [`sandbox/docs/THREAT-MODEL.md`](sandbox/docs/THREAT-MODEL.md) — threat model and explicit non-goals
- [`SECURITY.md`](SECURITY.md) — vulnerability reporting and security scope
- [`sandbox/docs/vb-cli.md`](sandbox/docs/vb-cli.md) — `vb` CLI reference and SSH recipes
- [`sandbox/docs/CONFIG.md`](sandbox/docs/CONFIG.md) — full `sandbox.config.json` reference
- [`sandbox/docs/qemu.md`](sandbox/docs/qemu.md) — QEMU architecture and machine selection
- [`sandbox/HARDENING.md`](sandbox/HARDENING.md) — security-relevant implementation notes and limitations (not an audit)
- [`docs/release-pipeline.md`](docs/release-pipeline.md) — how releases are cut and verified

## License & community

- **AGPL-3.0-only** — see [`LICENSE`](LICENSE).
- [Code of Conduct](CODE_OF_CONDUCT.md) — participation guidelines.
- [Code signing policy](CODE_SIGNING.md) — how (and when) release artifacts
  get signed.

[![Ask DeepWiki](https://deepwiki.com/badge.svg)](https://deepwiki.com/semidark/valencebox)
