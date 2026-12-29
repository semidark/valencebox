# ValenceBox

> **ORACLE REFERENCE — FROZEN.** This is the TS implementation kept as a
> read-only behavioral reference. Do not maintain, port, run, or build it.
> Doctrine: [`docs/rewrite/oracle-freeze-build-decoupling.md`](../docs/rewrite/oracle-freeze-build-decoupling.md).

A cross-platform multi-VM coding sandbox for AI agents, packaged on Linux
(x64), macOS (arm64) and Windows (x64). Each VM is an x86-64 or aarch64
Ubuntu guest under QEMU with a local ext4 workspace disk and bidirectional
host↔guest file sync via WebDAV + unison. Several named VMs run side by side
on one host, driven from the `vb` CLI, scripts, or the Electron app. P0
directory packaging, validators and strict-mode boot gates are verified on
all three platforms (see [`docs/packaging.md`](docs/packaging.md) and
[`docs/win32-results.md`](docs/win32-results.md)). See
[HARDENING.md](HARDENING.md) for implementation limits; VM isolation and
proxy configuration are not a current security audit.

## Architecture: engine out of Electron, one worker per VM

There is **no central daemon**. Every running VM is owned by its own detached
worker process (`dist/core/worker-main.js`) that holds the QEMU child, the mux
tunnel, the egress proxy, the WebDAV share, and workspace sync for exactly one
VM. Clients — the `vb` CLI and the Electron app — are peers that talk to
workers over per-VM Unix sockets (framed, versioned RPC). **VMs outlive every
client**: closing the terminal or the Electron window never stops a VM.

The state directory **is** the registry: one directory per VM, enumerated to
list, deleted to remove — no central registry file that can drift from reality.

```mermaid
flowchart TB
    subgraph Clients["Clients (any number)"]
        direction LR
        VB["vb CLI"]
        EL["Electron app"]
    end
    subgraph Workers["Detached workers (one per running VM)"]
        direction LR
        W1["worker VM 'web'<br/>QEMU + mux + proxy + share + sync"]
        W2["worker VM 'dev'<br/>QEMU + mux + proxy + share + sync"]
    end
    subgraph Guest["Ubuntu guest (per VM, QEMU)"]
        direction LR
        Root["root fs /dev/vda (overlay)"]
        Work["/workspace /dev/vdb"]
        Mux["mux tunnel (virtio-serial)"]
    end
    UpstreamHost["upstream servers"]
    VB <-->|"worker.sock (mux-framed RPC)"| W1
    EL <-->|"worker.sock (mux-framed RPC)"| W2
    VB -.->|"registry dir scan + reconcile"| REG[("<state-dir>/vms/")]
    W1 -->|virtio-blk| Root
    W1 -->|virtio-blk| Work
    Work <-->|unison via guest WebDAV relay| W1
    Mux -->|injected streams| W1
    W1 -->|HTTP or TLS or tunnel| UpstreamHost
```

- **Strict network containment is the only mode.** The VM boots with
  `-nic none` — no SLIRP device, no guest NIC, **no UDP, no ICMP**. The only
  guest↔host data path is a multiplexed virtio-serial **mux tunnel**
  (`src/core/mux-channel.ts` + `guest/guest-mux/`), whose streams are injected
  into the worker's `EgressProxy` and WebDAV `HttpShare`, so every guest
  egress passes host policy. Non-proxy-aware clients are steered through the
  same proxy via Fake-DNS + `iptables` redirection. See
  `docs/NET-CONTAINMENT.md`.
- Each VM boots from a **content-addressed read-only base image** with a
  per-VM **qcow2 overlay** — disk state persists across stop/start; RAM does
  not (snapshots are not implemented).
- `HttpShare` runs a plain-HTTP WebDAV server bound to host loopback inside
  the worker; the guest mirrors it into the workspace qcow2 using unison over
  the mux tunnel.
- `EgressProxy` filters requests from the guest and optionally performs TLS
  interception (MITM) for secret injection. There is no other egress path —
  the guest has no NIC and every request reaches the proxy through the
  tunnel, so host policy applies to all guest egress.
- The Electron app is a pure client: it enumerates the registry, starts
  workers through the same `core/client.ts` spawn-and-connect path `vb` uses,
  and shows the selected VM's serial console over the worker's attach stream.
  Node integration is disabled and context isolation enabled; Electron's
  renderer sandbox is explicitly off.

### Multi-VM quickstart

```sh
cd sandbox && npm run build
node dist/cli/vb.js create web --workspace ~/src/web --egress allowlist:pypi.org,*.pythonhosted.org
node dist/cli/vb.js start web
node dist/cli/vb.js ls
node dist/cli/vb.js ssh web
node dist/cli/vb.js stop web
```

Full reference — verbs, exit-code contract, state layout, socket trust model,
SSH `ProxyCommand` recipes, stop-grace semantics — in
[docs/vb-cli.md](docs/vb-cli.md). Development invocation is `npm link` or
`node dist/cli/vb.js`. P0 directory packages also support direct system-Node
invocation; see [docs/packaging.md](docs/packaging.md). P0 does not install `vb`
on PATH or provide release-ready SSH credentials.

**Node pin:** workers run under a system Node — never the Electron binary.
The pin is **Node 24 LTS**, enforced via `engines` + `engine-strict=true`.
(The Node 26 + npm 11 combination breaks the electron install; the worker
runtime pin and the electron-install pin are stated separately.)

### Machine selection and capability status

| Guest | Resolved accelerator | QEMU machine | Virtio transport |
|---|---|---|---|
| x86-64 | Hardware acceleration | `microvm` | MMIO (`-device`) |
| x86-64 | `tcg,thread=multi` (including forced `accel: "tcg"`) | `pc` | PCI (`-pci`) |
| x86-64 | Bare `tcg` (macOS auto mode) | `microvm` (current mapping gap) | MMIO (`-device`) |
| aarch64 | HVF or TCG | `virt` | PCI (`-pci`) |

This reflects `src/core/guest-profile.ts`, not boot verification on every
platform. On Apple Silicon, architecture selection checks the aarch64 binary
and root image; remaining assets are required at launch. Missing selection
assets defaults to x86-64. Explicit `guest` configuration overrides automatic
selection. Forced `accel: "tcg"` keeps the selected architecture. HVF availability
is assumed on Apple Silicon, not probed; startup failure may still fail launch
because the CPU arguments are chosen before QEMU tries fallback candidates.
For x86-64 macOS auto mode, bare `tcg` currently selects `microvm`, unlike forced
TCG's `pc`; this is not a verified working boot path. See [docs/qemu.md](docs/qemu.md).

**Snapshots are not implemented.** Disk state persists via the overlay; RAM
and device state do not survive a stop. QMP migration and compressed
snapshots are future proposals, including disk-state consistency requirements
for any RAM/device-state restore. VMs default to 4096 MB RAM and 2 vCPUs,
configurable per VM (`vb create --mem/--cpus`) or host-wide (`memMb`, `smp`).

## Components

| File | Role |
|------|------|
| `guest/Dockerfile` | Ubuntu 24.04 rootfs builder (x86-64 and arm64) |
| `src/core/` | **Electron-free engine** (enforced by `test/boundary.unit.ts`) |
| `src/core/worker-main.ts` | Detached per-VM worker: lock, RPC socket, VM lifecycle |
| `src/core/vm-instance.ts` | Owns one VM: QEMU child, mux host end, proxy, share, stop grace |
| `src/core/vm-manager.ts` | QEMU subprocess wrapper (serial, QMP, lifecycle) |
| `src/core/http-share.ts` | WebDAV host share server |
| `src/core/egress-proxy.ts` | HTTP CONNECT forward proxy with MITM TLS interception |
| `src/core/qemu.ts` | QEMU launch + strict-network kernel cmdline (`-nic none`, mux chardev, proxy/share ports + token, secrets) |
| `src/core/mux-channel.ts` | Framed multiplexed tunnel, host end (`docs/mux-protocol.md`) |
| `src/core/port-forwards.ts` | Per-VM forward sockets bridged over mux streams (socket inversion) |
| `src/core/registry.ts` | Directory-as-truth registry: create/list/destroy/reconcile/doctor |
| `src/core/state.ts` | Derived VM state machine (`running`/`stopped(reason)`/…) |
| `src/core/client.ts` | The one client: spawn-and-connect, RPC, attach, env sanitization |
| `src/core/spec.ts` | Versioned `VmSpec`/`HostConfig` resolution, policy helpers |
| `src/core/paths.ts` | Injected `Paths` (state/runtime/resource/image roots) |
| `src/core/guest-profile.ts` | Machine profile (microvm/pc/virt) + arch selection |
| `src/cli/vb.ts` | The `vb` CLI (verbs + exit-code contract) |
| `src/main/main.ts` | Electron shell — client only: registry view + worker RPC |
| `src/main/asset-paths.ts` | Electron-side staged-asset discovery |
| `src/config.ts` | Fail-closed config loader, `EgressConfig`, `SecretSpec` types |
| `guest/usr/local/libexec/mount-share.sh` | First-boot format + /workspace mount + proxy env + CA install |
| `guest/usr/local/libexec/workspace-sync.sh` | WebDAV mount + unison sync loop |

## Build

Requires **Node 24 LTS** (`engine-strict` refuses anything else).

```sh
# from the repo root: guest images → stage/images/ (Ubuntu Docker guest →
# disks + kernel + initramfs for both architectures)
bash scripts/build-guest.sh --arch amd64 && bash scripts/build-guest.sh --arch arm64
# from sandbox/:
npm install
npm run build    # compile TS → dist/
npm start        # launch the Electron app (client)
```

Image builds require Docker; runtime also needs the staged QEMU binary and
firmware (`bash scripts/build-qemu.sh` from the repo root →
`stage/resources/qemu/<platform>/`). `bash scripts/build-guest.sh` builds only
the host architecture; run it once per `--arch` target to build both. See
[docs/build-from-source.md](docs/build-from-source.md)
for Apple Silicon build prerequisites and QEMU staging instructions.

### Local directory packages (P0)

`npm run package:dir` builds a native directory package from staged QEMU and
guest assets. ASAR is disabled for detached system-Node workers; QEMU, images
and production dependencies are included, but shared debug SSH private keys
and developer configuration are not. `npm run test:package` builds the compiled
tree and runs fixture-based layout, asset, signing-pattern, async smoke-gate
and SSH-refusal regressions without staged QEMU/images; real packaged smoke
and live OS/VM gates are separate. Signing services,
notarization, installers and release CI are deferred. Full instructions and
acceptance blockers: [docs/packaging.md](docs/packaging.md).

### Pointing `/workspace` at your own project

There is no **direct host filesystem passthrough** such as 9p/virtiofs.
The guest mounts the WebDAV share at `/host-workspace` and unison syncs it with
`/workspace` on its own disk. Conflicts prefer the host copy. Each VM has its
own host workspace, chosen at create time:

```sh
vb create myproj --workspace ~/src/myproj
```

Without `--workspace`, the default is `<state-dir>/workspaces/<id>`. The
workspace must be **disjoint** from every other VM's (same or nested dirs are
refused, exit 4). The host directory is canonical; guest edits become durable
there only after a sync pass succeeds. `vb rm` never touches it.

When the share is mounted and sync succeeds, files present at boot are copied
into the guest and edits are reconciled by unison (`-repeat 2`). This is a poll
setting, not a guaranteed two-second latency. Guest-only changes can be lost
before reaching the host; startup marker checks and host conflict preference
do not establish crash-safe or mount-loss-safe synchronization.

**Never synced** (any depth): `node_modules`, `.git`, `.DS_Store`,
`lost+found`. Run `npm install` inside the guest instead. Override workspace
disk size: `WORKSPACE_MB=<n> bash scripts/build-guest.sh`.

## Egress proxy configuration

The guest has no NIC. It reaches the proxy through its local mux relay at
`127.0.0.1:3128`, and the request is injected into the worker's
`EgressProxy` over the virtio-serial tunnel. There is no other egress path,
so host policy applies to every guest request. **UDP and ICMP do not exist
for the guest**; `protocol: "udp"` port forwards are rejected at config load.

Configure via `sandbox.config.json` — precedence `--config` >
`VALENCEBOX_CONFIG` > `<state-dir>/sandbox.config.json` (see
[docs/CONFIG.md](docs/CONFIG.md) for the full reference). Use **strict JSON**:
comments or trailing commas abort the fail-closed load with the file and
position named — the intended policy is never silently discarded. This
example configures host filtering without real credentials:

```json
{
  "egress": {
    "policy": "allowlist",
    "allowHosts": ["pypi.org", "*.pythonhosted.org"],
    "denyHosts": [],
    "allowPorts": [80, 443],
    "allowAll": false,
    "enableMitm": false,
    "secrets": []
  }
}
```

Secret specs support inline `value`, host `fromEnv`, or `fromFile` (with `~`
expansion). Inline values are stored in the config file. Review the limitations
below before provisioning credentials; declaring `secrets[*].hosts` does not
also add those hosts to the global allowlist. Custom `caCertFile` must point
to a readable PEM bundle.

| Key | Default | Description |
|-----|---------|-------------|
| `policy` | `"none"` | `"allowlist"` = only `allowHosts`; `"denylist"` = block `denyHosts`; `"none"` = allow all |
| `allowHosts` | `[]` | Hostnames/wildcards allowed (when policy is `"allowlist"`) |
| `denyHosts` | `[]` | Deny rules win in allowlist/denylist modes; ignored for `policy: "none"` or `allowAll: true` |
| `allowPorts` | `[80, 443]` | Enforced for proxied forwarding and CONNECT, even with `policy: "none"` or `allowAll: true`; `[]` removes the port restriction |
| `allowAll` | `false` | Bypass host filtering only; authentication and port checks remain |
| `enableMitm` | `false` | When `true`, TLS connections to secret hosts are intercepted, placeholders replaced with real secrets, and re-encrypted upstream |
| `upstreamProxy` | — | Optional host-side chaining: dial all upstreams (CONNECT, plain forwarding, MITM re-encryption) through this corporate proxy via HTTP CONNECT; credentials in the URL become the upstream `Proxy-Authorization`. Host/port policy still applies before chaining; only `http://` supported |
| `upstreamNoProxy` | — | no_proxy-style exceptions honored when `upstreamProxy` is set (hostnames, `.suffix.domains`, IP literals, CIDR ranges, `*`) — matching targets are dialed directly. Loopback is always direct and cannot be removed |
| `guestCaFile` | — | PEM bundle delivered to the guest via fw_cfg and installed with `update-ca-certificates` (corporate inspection CAs / internal roots). Independent of `enableMitm`; takes precedence for guest delivery when both are set |
| `secrets` | `[]` | List of credential specs: `env` (guest var name), `value` / `fromFile` / `fromEnv` (source), `hosts` (which hosts trigger MITM). Priority: `value` > `fromFile` > `fromEnv` |
| `caCertFile` | — | PEM bundle used to verify upstream TLS servers in addition to the system trust store (for internal/self-signed upstreams). Supports `~` |
| `maxConnections` | `256` | Reject over-limit TCP connections with `503`; accounting recovery has a known gap (see HARDENING.md) |
| `rateLimitPerMin` | `0` | Max requests/CONNECTs per client IP per minute; over-limit returns `429`. `0` disables |

The proxy always binds `127.0.0.1` on the host side (OS-assigned port); the
guest never reaches it over TCP — streams arrive through the tunnel. The
dropped knobs `egress.enforce`, `egress.listenPort` and `egress.listenHost`
are rejected at config load with removal messages.

Runtime MITM CA and leaf generation uses pure Node (`selfsigned` →
`@peculiar/x509`), without host `openssl`. Integration fixtures still use it.
A configured `guestCaFile` is delivered to the guest independently of MITM and
takes precedence for guest CA delivery when both are set.

### How MITM works

1. When `enableMitm: true`, the proxy generates or reuses a persistent CA in
   `<state-dir>/mitm-ca/`; it is not a new ephemeral CA each session.
2. The CA certificate is passed to the guest via QEMU `fw_cfg` and installed by
   `mount-share.sh` at boot (`update-ca-certificates`).
3. For each host listed in `secrets[*].hosts`, the proxy TLS-terminates the
   connection, replaces placeholder strings in request headers with the real secret
   values, and re-encrypts upstream while streaming the request body without buffering.
4. Guest environment variables are provisioned with placeholders, not real
   credentials. This does not prevent an upstream from echoing a credential
   back to the guest. Request bodies are streamed directly without size limits;
   chunked transfer encoding is supported.

**Important current limitations:** plain HTTP requests also rewrite
credentials in headers (or block unauthorized placeholders) even when MITM is off,
transmitting them without upstream TLS.
Upstream MITM TLS verification follows `NODE_TLS_REJECT_UNAUTHORIZED`;
never set it to `0` during normal app use. See [HARDENING.md](HARDENING.md) for
source evidence and follow-ups before using real credentials.

### Verify from inside the guest

```sh
# Check proxy configuration without printing the proxy authentication token
[ -n "$HTTP_PROXY" ] && printf 'HTTP_PROXY is configured\n'

# Optional placeholder check for a configured TEST_SECRET; prints no value
case "$TEST_SECRET" in psbx-sec-*) printf 'Placeholder is configured\n' ;; esac
# This does not prove that upstream responses cannot disclose credentials.

# With MITM enabled, verify the installed CA
openssl verify -CAfile /etc/ssl/certs/ca-certificates.crt \
  /usr/local/share/ca-certificates/valencebox-mitm.crt

# Request using proxy environment; avoid -v (diagnostics can expose proxy tokens)
curl --silent --show-error --output /dev/null https://pypi.org
```

## Tests

The umbrella `npm test` runs the fast suites (`test:typecheck`, `test:unit`,
`test:egress`, `test:share`, `test:cli`). VM-dependent suites run individually:

```sh
npm run test:unit     # guest profiles, golden QEMU args, fail-closed config, state machine,
                      # registry, reconcile, arbitration, client, boundary (no electron in core)
npm run test:share    # WebDAV auth/CRUD/traversal assertions, no VM
npm run test:egress   # proxy policy, mux-channel, and rewriting helpers (unit)
npm run test:cli      # vb refusal contracts: exit codes, workspace conflicts, sentinel dirs
npm run test:qmp      # frozen QEMU query-status and process stop, no snapshots
npm run test:worker.integration # worker lock/handshake/grace-kill/orphan-reap (fake QEMU)
npm run test:boot     # x86-64 login, /workspace disk layout, fw_cfg share reading, sync round-trip
npm run test:boot:strict        # strict-mode boot: no NIC, mux tunnel, share-over-tunnel sync,
                      # transparent proxy, SSH forward (ACCEL=kvm covers microvm, default tcg)
npm run test:boot:strict:portable # same gate parameterized by GUEST_ARCH/ACCEL
npm run test:multi-vm-isolation # 4 simultaneous VMs on Linux/KVM: disk/egress/socket/log isolation
```

QMP requires staged QEMU/firmware; boot also requires x86-64 guest images.
`test:boot` starts a host WebDAV share to exercise fw_cfg and verify a
bidirectional file-sync round-trip plus metadata-sidecar checks.
`test:boot:strict` repeats this under strict network containment (no NIC) and
additionally verifies the mux tunnel, the transparent proxy, Fake-DNS, and SSH
over a mux forward. Neither `test:e2e` nor `test:snapshot` exists as an npm
script; these are future proposals, with no current full-lifecycle equivalent.

`test:egress:integration` exists for certificates, proxy auth/policy and injection.
Its self-signed injection fixture currently requires this **test-only** override
for the full suite (fixture generation also uses host `openssl`):

```sh
NODE_TLS_REJECT_UNAUTHORIZED=0 npm run test:egress:integration
```

That override weakens TLS verification for the process; never use it for normal
app operation. Passing the fixture is not a strict TLS/security audit.

`npm run test:ui` is a headless renderer smoke script with a fake preload
replaying the multi-VM `UiStatus` contract (VM list, egress summary, serial
console, start/stop gating). Requires a prior build and Electron/display
prerequisites (including a display server on Linux). It does not exercise the
live worker path.

`VERBOSE=1` enables extra logs. Boot/worker tests create temporary scratch
storage by default and delete their entire `SCRATCH` directory during cleanup.
If you override `SCRATCH`, use a dedicated disposable directory, never a
project or shared temp root.

### Performance measurement

Boot timing depends on guest architecture, accelerator, image and host. Measure
against a documented configuration before making performance claims;
`test:boot` reports its x86-64 login timing, not aarch64 HVF timing. The
4-VM isolation suite logs per-VM boot timings (production-sized fixture).

## Security

See [HARDENING.md](HARDENING.md) for source-scoped controls, test coverage and
known gaps—not a current security audit. The workspace uses WebDAV rather than
direct filesystem passthrough. The host directory is canonical by design, but
successful sync is required for guest edits to become durable there. Root
guest privileges and credential-rewriting limitations remain relevant.

Per-VM control sockets (`worker.sock`, forward sockets) are mode 0600 and
**same-uid only**: your uid is the authentication boundary. Any process
running as your user can control your VMs. Do not treat ValenceBox as a
multi-user isolation boundary.

## License

AGPL-3.0-only — see [`../LICENSE`](../LICENSE). Third-party attributions
(xterm.js, QEMU firmware blobs) are listed in
[`THIRD_PARTY_LICENSES.md`](THIRD_PARTY_LICENSES.md).
