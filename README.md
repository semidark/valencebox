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

> **Engine status (2026-12):** the engine is **native Rust** — the `vb`
> CLI (`vb-bin`) and the per-VM worker (`vb-workerd`) built from
> [`engine-rs/`](engine-rs/), no Node runtime involved. The TypeScript
> engine under `sandbox/` is a frozen reference implementation. Releases
> ship **self-contained native bundles** (one archive per platform: `vb`,
> `vb-workerd`, the staged QEMU build and the guest images together — zero
> flags, no install), replacing the Electron-era v0.1.x directory packages
> described below, which were retired at v0.2.0.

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

| OS | Archive | Contents |
|---|---|---|
| Linux (x64) | `valencebox-<tag>-linux-x64.tar.gz` | `vb` + `vb-workerd` + staged QEMU + guest images |
| Windows (x64) | `valencebox-<tag>-win-x64.zip` | `vb.exe` + `vb-workerd.exe` + staged QEMU + guest images |
| macOS (arm64) | `valencebox-<tag>-mac-arm64.tar.gz` | `vb` + `vb-workerd` + staged QEMU + guest images |

Extract anywhere — **no flags, no PATH work, no Node**: `vb` finds its
`resources/` and `images/` siblings automatically (and `vb ssh`'s
`vm-debug` key ships inside the bundle). The v0.1.x Electron-era packages
also shipped a `valencebox-<tag>-<platform>-rust.tar.gz` binary tarball;
v0.2.0+ folds those binaries into the self-contained bundle and retires the
desktop app entirely.

Launch the CLI straight from the archive:

```sh
# Linux/macOS: ./vb    or symlink into ~/.local/bin:  ln -s "$PWD/vb" ~/.local/bin/
# Windows:     .\vb.exe   (put the extracted folder on your PATH if you like)
```

Then the whole workflow is four commands:

```sh
vb create web --workspace ~/src/web   # create a VM pointed at a real folder
vb start web                          # boot it (first boot takes a moment)
vb ssh web                            # you're in — it's a real Ubuntu VM
vb stop web                           # graceful stop; disk state persists
```

**No desktop app ships with v0.2.0+** — all supported platforms use the
`vb ssh` / `vb attach` flows over the mux tunnel (the guest has no NIC).
Full CLI reference — verbs, exit codes, SSH recipes, state layout — in
[`docs/release-pipeline.md`](docs/release-pipeline.md) and the frozen oracle
docs under `sandbox/docs/vb-cli.md`; configuration (`workspaceDir`, egress
policy, port forwards, …) in `sandbox/docs/CONFIG.md`.

## Requirements

- **No Node.js, no Electron, no install** — the v0.2.0+ bundles are pure
  native binaries (`vb` + `vb-workerd`) plus staged QEMU and guest images.
  (The retired v0.1.x Electron packages needed system Node 24 LTS; the TS
  oracle still refuses anything other than Node 24 if you build it from
  source.)
- **macOS:** the bundle is ad-hoc signed only (not notarized), so clear
  Gatekeeper quarantine on first run:
  `xattr -dr com.apple.quarantine valencebox-<tag>-mac-arm64`.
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

There are no installers, no auto-updates, and no bundled Node. `vb ssh` works
out of the box: the per-build `vm-debug` SSH keypair ships in the bundle's
`images/` — deliberate, because the guest has no NIC and the mux tunnel is the
only ingress. It is a debug/test credential (the guest cannot reach the
network by construction), not a production secret.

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
(no system-QEMU fallback). The supported path is one command from a repo
checkout (bash + cargo + Docker, no Node):

```sh
bash scripts/setup.sh --install   # builds QEMU + guest images + the Rust
                                  # engine, then installs the `vb` launcher
```

The Rust engine itself is a plain `cargo build --release` in
[`engine-rs/`](engine-rs/). The Electron-era build docs stay in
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
