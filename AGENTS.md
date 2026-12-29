# AGENTS.md

## Product doctrine (2026-12-25): Rust is the product; TS is a frozen oracle

Decided, not proposed — see `docs/rewrite/oracle-freeze-build-decoupling.md`
(workstream A). Agents working on this repo must follow it:

- **Product = Rust:** `engine-rs/` (crates + workers) + the `vb` CLI + the
  staged QEMU/images assets. All new product work happens there.
- **`sandbox/` = frozen TS oracle reference** (Electron app, TS engine,
  golden fixtures): read-only. **Never modify anything under `sandbox/**`,
  never port features to/from it**, and cite it **only** as a behavioral
  reference for what the old implementation did.
- **New features are Rust-only.** Parity obligations apply only to verbs
  historically shipped in TS and recorded in
  `engine-rs/review/PARITY-MATRIX-2026-12-24.md` — a historical record of
  the TS-parity work, not a backlog. Post-oracle features are intentionally
  NOT implemented in TS.
- **Deletion of `sandbox/` is a later milestone**, gated on the build
  decoupling (workstream B, branch `phase/build-decouple`): the `## Bootstrap`
  section below will be rewritten there to the TS-free build flow. Until then
  `sandbox/` stays, untouched.
- **First Rust-only feature:** the Option B balloon controller
  (`docs/designs/host-memory-overcommit-ballooning.md` §Option B) —
  worker-embedded policy in Rust, no TS counterpart, by product decision.

## Active: QEMU-backed VM (`-machine microvm`, `pc`, or `virt`)

> **Annotation (2026-12-28):** the `sandbox/src/...` paths cited in this and
> the following "Current architecture" section are frozen TS oracle
> references; `engine-rs/` (see `engine-rs/README.md`) is the product
> implementation of this architecture.

The product runs **QEMU** (`qemu-system-x86_64` or `qemu-system-aarch64` as a
bundled host subprocess, 64-bit guest). Current source and `sandbox/package.json`
define implemented behavior and runnable commands; `sandbox/docs/qemu.md`
separates the current architecture from historical plans.

Machine selection in `sandbox/src/core/guest-profile.ts`:
- **microvm** on x86-64 when the resolved accelerator is hardware acceleration;
  uses MMIO virtio devices and adds `reboot=t`.
- **pc** (i440fx) on x86-64 with resolved `tcg,thread=multi` (including forced
  `accel: "tcg"`); uses PCI virtio devices and timers needed for TCG boot.
- **Current mapping gap:** macOS x86-64 auto mode resolves bare `tcg` first,
  which the profile maps to `microvm`, not `pc`. Do not infer a verified boot
  path from the TCG fallback list.
- **virt** on aarch64 with HVF or TCG; the current profile uses PCI virtio devices.

Acceleration detection considers host/guest compatibility: `kvm` (Linux),
`hvf` (macOS), or `whpx` (Windows), with `tcg,thread=multi` fallback. Apple
Silicon selects aarch64 when its binary and root image are present. Forced
`accel: "tcg"` keeps that architecture; HVF initialization failure may fail
launch because the resolver assumes availability and preselects CPU arguments.
This describes selection logic, not verified boots or guaranteed runtime fallback.

## Repo shape

- **Product** is `engine-rs/` (Rust crates + workers) plus the `vb` CLI;
  dev work happens there with cargo. `sandbox/` is the frozen TS oracle
  (Electron app + golden fixtures): read-only reference, never built or run
  (doctrine above).
- QEMU is a **built, bundled binary** under `stage/resources/qemu/<platform>/`.
  Each OS builds its own natively (no cross-compile): `scripts/build-qemu.sh`
  (Linux via Docker, macOS native) and `scripts/build-qemu.ps1` (Windows via
  MSYS2). Version is pinned in `scripts/qemu.version`, tarball hashes in
  `scripts/qemu.sha256`; every recipe verifies them and emits `MANIFEST.json`.
  **There is no system-QEMU fallback anywhere** — missing build = hard error.

## Current architecture (QEMU) — summary

Full detail in `sandbox/docs/qemu.md`. In brief:

- **Engine out of Electron, one worker per VM** (design P0–P3, merged): every
  running VM is owned by a detached Node worker (`dist/core/worker-main.js`)
  holding that VM's QEMU child, mux tunnel, egress proxy, share and sync.
  The `vb` CLI (`sandbox/src/cli/vb.ts`) and the Electron app are peers
  talking to per-VM `worker.sock` via `sandbox/src/core/client.ts` — there is
  **no in-process engine path in Electron** and no central daemon. The state
  dir (`~/.local/share/valencebox`) is the registry: one dir per VM. VMs
  outlive every client; quitting Electron never stops a VM. Workers run under
  a system Node (pin: Node 24 LTS, `engine-strict`), never the Electron
  binary (`findNodeBinary`). Docs: `sandbox/docs/vb-cli.md`.
- Guest is **Ubuntu 24.04** (x86-64 or aarch64) with virtio-blk root + workspace
  disks, direct kernel boot via QEMU.
- **Strict network containment is the only mode** (design P1 deleted the
  legacy SLIRP opt-out): the VM boots with `-nic none` — no SLIRP, no guest
  NIC, no
  UDP, no ICMP. The only guest↔host path is a framed, multiplexed
  **virtio-serial tunnel** (`-device virtserialport,name=mux`, protocol in
  `sandbox/docs/mux-protocol.md`, implementation `sandbox/src/core/mux-channel.ts`
  + `guest/guest-mux/`). All guest egress is forced through
  `EgressProxy` (injected streams); the WebDAV share and TCP port forwards
  also ride the tunnel. The proxy always binds `127.0.0.1`; there is no
  configurable bind host and no platform fallback.
- **Host↔guest share** (over the mux tunnel; pure-Node server, no TLS). The
  guest mirrors the share into
  the native qcow2 working tree with **unison**.
- **Host directory is canonical by design**; the qcow2 working tree is a synced
  cache. Guest edits are not durable on the host until synchronization succeeds.
- **Snapshots are not implemented.** The v86-era `saveSnapshot` IPC surface was
  deleted (design P1 item 16). QMP migration/compression is a future proposal,
  not a working backend;
  future RAM/device-state restore also requires compatible writable-disk state.
- Target platforms: **Linux + macOS + Windows**; strict mode is boot-verified on
  all three: Linux (microvm/KVM and pc/TCG), macOS (aarch64/HVF, unix-socket
  transports) and Windows (x86_64/WHPX, loopback-TCP transports) — evidence in
  `docs/spike-strict-portability/` (HANDOVER + RESULTS-linux/macos/windows),
  all against the self-built pinned QEMU.
- **Strict-mode portability spike (merged, PR #9) → gate removed:** the tunnel
  architecture is
  host-OS-portable; the Linux-only platform gate in `main.ts` and the
  `VALENCEBOX_FORCE_STRICT` escape hatch were deleted by the design P1 rework
  they gated. `npm run test:boot:strict:portable`
  (`test/boot-strict-portable.test.ts`, parameterized by `GUEST_ARCH`/`ACCEL`)
  drives strict boot on any platform.
- **win32 release blocker (spike F9):** Smart App Control blocks unsigned
  self-built QEMU on launch (reproduced). A win32 release needs Authenticode
  signing of the whole staged `resources/qemu/win32/` tree or a documented
  SAC-off requirement. See `docs/spike-strict-portability/RESULTS-windows.md`.

## Bootstrap

Product = `engine-rs/` + the `vb` CLI; bash + cargo only, no Node. `sandbox/`
is the frozen TS oracle — never build or run it (doctrine:
`docs/rewrite/oracle-freeze-build-decoupling.md`).

```sh
# from the repo root — the standard setup/update (builds + installs `vb`):
bash scripts/setup.sh --install     # build QEMU + guest images + release
                                    # binaries, then symlink ~/.local/bin/vb
                                    # (asks before long builds; --yes to auto-accept)
# Windows (PowerShell 7, native flow — NOT Git Bash/WSL):
pwsh scripts/setup.ps1 -Install     # same phases; -Yes/-Fast/-Help mirror
                                    # setup.sh's --yes/--fast/--help
# manual equivalent (when you want the pieces separately):
bash scripts/build-qemu.sh          # QEMU for this platform → stage/resources/qemu/<platform>/
                                    # (mandatory; Windows: pwsh scripts/build-qemu.ps1)
bash scripts/build-guest.sh         # guest images → stage/images/ (Docker)
                                    # both arches: --arch amd64 && --arch arm64
cd engine-rs
cargo build --release               # vb + vb-workerd in target/release/

# `vb` comes from the setup.sh launcher (stage/bin/vb): baked-in staged roots,
# debug-fallback, respects VALENCEBOX_* env overrides (engine: flag > env —
# `vb-bin/src/paths.rs` resolves global flag, then env, then default).
vb create demo && vb start demo
vb ssh demo                         # vm-debug key lives in stage/images/
```

## Build

Frozen TS oracle — never build this; the Rust product builds with
`cargo build --release` in `engine-rs/` (see Bootstrap).

- `npm run build` = `tsc -p .` → `node scripts/copy-renderer.js`
  - TS is `strict`, CommonJS target
  - No bundler: xterm.js is vendored as UMD globals into `dist/renderer/vendor/`
  - Adding renderer deps requires updating `copy-renderer.js` with the exact asset paths
  - No ESLint/Prettier config; match existing code style

## P0 local directory packaging

- `npm run package:dir` (from `sandbox/`) uses the pinned electron-builder
  config to produce ordinary-file packages under ignored `sandbox/release/`.
  QEMU/images must be staged first; no runtime download or system-QEMU fallback.
- Targets: native Linux x64, Windows x64 and macOS arm64. macOS includes both
  guest architectures. Workers still require external system Node 24.
- `test:package` builds the compiled tree and runs fixture-based layout,
  asset, signing-pattern, async smoke-gate and SSH-refusal coverage without
  staged QEMU/images. `test:package:smoke` validates a supplied package before
  exercising CLI/worker imports and resource/image path precedence. Neither
  proves live UI/VM lifecycle, signing, or clean guest credentials. See
  `sandbox/docs/packaging.md` for acceptance gates.
- Never bundle `images/vm-debug`, developer configs or prebuilt workspace disks.
  Packaged SSH needs separate release credential provisioning; P0 is not a
  public release and does not close Windows SAC or macOS notarization blockers.
  > **Superseded for v0.2.0+ (owner decision 2026-12-29):** the official
  > release pipeline is now **Rust-only self-contained bundles**
  > (`.github/workflows/release.yml`) — no Electron, no npm, no Node. Those
  > bundles ship the `vm-debug` keypair in `images/` **by design**: the guest
  > has no NIC, the mux tunnel is the only ingress, and `vb ssh`/`vb attach`
  > cannot work without it (`vb-bin` refuses: `cli.rs` "ssh: debug key not
  > found"). It is a per-build debug/test credential, not a production
  > secret. The P0/packaging gates above apply only to the frozen TS
  > electron-builder path, which is never built for the product.

## Linux sandbox note

- Electron's `chrome-sandbox` SUID helper requires root ownership + mode `4755`.
  On dev machines where `sudo chown` is inconvenient, use
  `npm run start:no-sandbox` instead of `npm start` (adds `--no-sandbox`).

## Testing

Frozen TS oracle suites — the native gate set lives in `engine-rs/gates/`.

- Umbrella `npm test` runs `test:typecheck` and the fast suites (`test:unit`,
  `test:egress`, `test:share`, `test:cli`, `test:package`); VM-dependent suites
  run individually. `sandbox/package.json` is the authority for executable
  script names.
- **Current suites:** `test:unit` (guest-profile + golden-args + config/spec +
  state/registry/reconcile/arbitration/client +
  `test:boundary` engine-boundary check), `test:egress`
  (proxy policy/rewriting helpers), `test:egress:integration` (proxy sockets,
  certificates, auth and injection), `test:share` (WebDAV auth/CRUD/traversal,
  no VM), `test:cli` (vb refusal contracts: exit-code contract, workspace
  conflicts, sentinel host workspace, ProxyCommand generation), `test:qmp`
  (frozen QEMU query-status and process stop), and `test:boot`
  (strict-only: x86-64 serial login, disk layout, service status, fw_cfg share
  reading over the mux relay,
  and host-guest sync round-trip). QMP tests do not test snapshot save/restore.
  `test:boot:strict` is the full strict gate (tunnel, proxy, tproxy, mux SSH);
  `test:boot:strict:portable` runs it parameterized by `GUEST_ARCH`/`ACCEL` on
  any platform (from
  the portability spike; see `docs/spike-strict-portability/HANDOVER.md`).
  Worker-era suites: `test:worker.integration` (worker lock/handshake/grace
  kill/orphan reap, fake QEMU) and `test:multi-vm-isolation` (4 simultaneous
  VMs on Linux/KVM: disk/egress/socket/log isolation — the design's falsifiable
  success criterion).
- **Existing UI suite:** `test:ui` uses a stub preload replaying the multi-VM
  `UiStatus` contract (VM list, egress summary, serial console, start/stop
  gating). Requires built renderer
  assets and Electron/display prerequisites;
  does not verify the live VM lifecycle or production security settings.
- **Future proposals only:** `test:snapshot` and `test:e2e` do not exist as npm
  scripts. No current suite replaces full lifecycle/snapshot coverage.
- `VERBOSE=1` enables extra logs. `ACCEL=tcg` forces TCG in QMP/boot tests
  (their default). Those tests delete their entire `SCRATCH` directory during
  cleanup: omit `SCRATCH` for auto-created temporary storage, or use a dedicated
  disposable directory, never a project or shared temp root.

## SSH debug access

VMs run as detached workers (any client may have started them: `vb` or the
Electron app). With the default port forwards, SSH in via the mux socket
bridge:

```sh
vb ssh <vm-id>
# or with a plain ssh client:
ssh -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
    -i stage/images/vm-debug \
    -o ProxyCommand='vb __sshbridge <vm-id> ssh' root@<vm-id>
```

- **Socket inversion (design item 28, now the only path):** each named forward
  binds `<runtimeDir>/<name>.sock` bridged over mux — no host TCP listener.
  The consumer is the `vb` bridge (`ProxyCommand='vb __sshbridge <id> ssh'`).
  The Electron in-process TCP listener was deleted with the P3 repoint;
  `hostPort`/`hostIp` config keys are accepted but ignored.
- Only Ed25519 host key; `chacha20-poly1305` cipher, `curve25519-sha256` kex
- `vm-debug` SSH public key baked into `/root/.ssh/authorized_keys`
- Works as long as the worker runs (mux forward active)
- **Configurable via `sandbox.config.json` → `portForwards`.** Default is
  `[{ hostPort: 2222, guestPort: 22, name: "ssh", label: "SSH debug access" }]`.
  Set `portForwards: []` to disable, or add custom forwards alongside SSH.
  `name` (^[a-z0-9-]{1,64}$) names the forward socket. Only TCP forwards are
  allowed — `protocol: "udp"` fails config validation (fail-closed).

## Cross-cutting constraints

- **Guest is x86-64 or aarch64.** No more `i686`; use virtio drivers.
- **Disks are virtio-blk** (`/dev/vda` root, `/dev/vdb` workspace), not IDE.
- **Host↔guest sync is WebDAV + unison** (poll-based). inotify cannot cross the
  network share. Do not "fix" this with a filesystem passthrough — none works
  on Windows.
- **Proxy policy covers all guest egress by construction.** The guest has no
  NIC and every egress stream is injected into `EgressProxy` over the mux
  tunnel; there is no other path (the legacy SLIRP bypass mode was deleted).
- **WebDAV share traffic rides the mux tunnel.** The guest
  reaches the share through its local mux relay (`127.0.0.1:<share relay>`)
  and the host injects the stream into the share server.
  Guest `no_proxy` includes `127.0.0.1,localhost,::1`
  for cooperating clients; this exception is not an isolation mechanism.
- **Host dir is canonical.** Treat the qcow2 working tree as a rebuildable
  cache; never make it the sole source of truth.
- **Bundle, don't assume.** QEMU binary + firmware blobs + guest images ship
  inside the app; the Electron shell passes `process.resourcesPath`/dev paths
  into the injected `Paths` (`sandbox/src/core/paths.ts`) — engine code never
  resolves `process.resourcesPath` itself and tests/CLI pass explicit roots.
  `qemuBinaryPath()`/`firmwareDir()`/`qemuImgPath()` throw when the staged
  build is missing — QEMU is never resolved via `$PATH`.
- **Keep the accelerator fallback candidate intact.** Append `tcg,thread=multi`
  last, but do not promise successful fallback: bare-`tcg` mapping and preselected
  CPU/machine arguments can still prevent a working launch.

## Workspace sync

- `sandbox.config.json` → `workspaceDir` points the guest `/workspace` at a
  host dir served over plain-HTTP WebDAV and mirrored into the qcow2 working
  tree by unison (the old `WORKSPACE_DIR` env fallback was removed by the
  design P2 arbitration: `meta.json`'s `VmSpec.workspaceDir` is authoritative).
  `/workspace` is not a passthrough mount; `/host-workspace` is a guest WebDAV
  mount. Host conflict preference does not guarantee lossless
  sync or protection against mount loss after sync starts.
- Never synced at any depth: `node_modules`, `.git`, `.DS_Store`,
  `lost+found`. Run `npm install` inside the guest.
- `workspace-sync.sh` runs a 2 s heartbeat (`ls /host-workspace`, opendir only):
  unison's `dirFastCheck` skips `opendir` when a dir's stat matches its archive,
  and davfs2 only refreshes a dir's cached mtime on opendir/lookup — without the
  heartbeat, a host file created after unison's last full scan is invisible to the
  guest forever (see `docs/manual-inspection-checklist.md` §7.5).
- Workspace disk sizing via `WORKSPACE_MB=<n> bash scripts/build-guest.sh`.

## Egress config (sandbox.config.json)

Precedence: `--config` flag > `VALENCEBOX_CONFIG` env >
`<state-dir>/sandbox.config.json` (e.g. `~/.local/share/valencebox/` on
Linux). The Electron `userData` dir remains a compatibility fallback read
only by the Electron shell.

- Egress is **mediated by the host-process `EgressProxy`** running inside the
  VM's detached worker process (`sandbox/src/core/egress-proxy.ts`). It
  implements an
  HTTP CONNECT forward proxy plus plain HTTP forwarding, with per-session token
  authentication and allowlist/denylist host filtering.
- When `egress` is absent or `policy` is `"none"`, the proxy still starts and
  skips host filtering (including deny rules). Authentication and nonempty
  `allowPorts` checks still apply; `allowAll` bypasses host filtering only.
- Configuration must be strict JSON. The annotated `jsonc` example below is
  explanatory: remove comments before saving it. Loading is **fail-closed** in a
  defined scope: invalid JSON, a non-object document, a non-object `egress` block
  or a non-array `portForwards` abort startup with the file path (and JSON
  position) in the message; the dropped knobs `egress.listenPort`,
  `egress.listenHost` and `egress.enforce` are rejected with removal messages; and
  `protocol: "udp"` port forwards are rejected. Unknown keys are **not**
  blanket-rejected: top-level unknown keys are ignored (by the TS loader and by
  the Rust port alike), the native Rust runtime additionally rejects any
  unrecognized key inside the `egress` object when the worker starts (stricter
  than the TS oracle, which ignores it), and unrecognized keys inside a
  `portForwards` entry are simply not read.
  This placeholder-free example enables host policy without provisioning secrets:

  ```jsonc
  {
    "egress": {
      "policy": "allowlist",            // "allowlist" | "denylist" | "none"
      "allowHosts": ["pypi.org", "*.pythonhosted.org"],
      "denyHosts": [],
      "allowPorts": [80, 443],          // enforced for proxied requests; [] = no port restriction
      "allowAll": false,                // bypass host filtering only
      "enableMitm": false,              // TLS interception for secret injection
      "upstreamProxy": "http://proxy.corp.example:8080",  // optional host-side chaining; creds allowed
      "upstreamNoProxy": ".corp.example, 10.0.0.0/8",  // direct-dial exceptions when chaining
      "guestCaFile": "/etc/pki/corp-root.pem",  // PEM installed into the guest trust store (inspection CAs)
      "secrets": []
    },
    "portForwards": [
      { "hostPort": 2222, "guestPort": 22, "name": "ssh", "label": "SSH debug access" },
      { "hostPort": 8080, "guestPort": 80, "label": "HTTP dev server" }
    ]
  }
  ```

- **Strict containment is unconditional:** the VM boots with `-nic none` and
  all egress routes through `EgressProxy` over the virtio-serial mux tunnel;
  UDP and ICMP do not exist for the guest and
  `protocol: "udp"` port forwards are rejected at config load (fail-closed).
  The former `egress.enforce`, `egress.listenPort` and `egress.listenHost`
  knobs were dropped and are rejected at config load with removal messages.
- **`egress.upstreamProxy` (host-side chaining):** when set, `EgressProxy`
  dials all upstreams (CONNECT tunnels, plain HTTP forwarding, MITM
  re-encryption) through this corporate proxy via HTTP CONNECT; credentials
  in the URL become the upstream `Proxy-Authorization`. Host policy and port
  policy still apply before chaining. Only `http://` upstreams are supported.
- **`egress.upstreamNoProxy` (direct-dial exceptions):** no_proxy-style list
  (hostnames, `.suffix.domains`, IP literals, CIDR ranges, `*`) honored when
  `upstreamProxy` is set — matching targets bypass the corp proxy and are
  dialed directly. Loopback (`localhost`, `127.0.0.0/8`, `::1`) is always
  direct and cannot be removed.
- **`egress.guestCaFile` (guest trust store):** PEM delivered to the guest via
  fw_cfg and installed with `update-ca-certificates` — for corporate TLS
  inspection CAs or internal roots. Independent of `enableMitm` (takes
  precedence for guest delivery when both are set).
- **Proxy binding defaults:** the proxy binds `127.0.0.1` with an OS-assigned
  port (the guest reaches it
  through the mux tunnel, not TCP); guest-side mux relays are fixed loopback
  ports (proxy `3128`, share `8081`, transparent TCP `3129`, Fake-DNS `53`),
  passed to the guest on the kernel cmdline / fw_cfg. Non-proxy-aware guest
  clients are transparently steered via Fake-DNS (`198.18.0.0/15`), a `lo`
  default route, and `iptables -t nat OUTPUT REDIRECT` into `127.0.0.1:3129`
  (`SO_ORIGINAL_DST` → `tproxy:<host>:<port>`).

- The guest sets `no_proxy=127.0.0.1,localhost,::1` for clients that
  honor it, including the local WebDAV share relay path.
- **Optional MITM TLS interception is implemented, not security-audited.** When `enableMitm: true` and a
  secret host is matched, the proxy TLS-terminates the connection, replaces
  placeholders in request headers, streams the request body without buffering,
  and re-encrypts to the upstream. Guest CA trust
  is handled via `fw_cfg` — the CA cert is injected into the guest at boot and
  installed via `update-ca-certificates`. MITM CA and leaf certificates are
  generated in pure Node (`selfsigned` → `@peculiar/x509`) — no `openssl`
  required by runtime certificate generation. The CA persists across restarts.
  Plain HTTP secret-host requests also rewrite credentials in headers, even with MITM off.
  TLS verification and upstream secret echo limitations
  are documented in `sandbox/HARDENING.md`; do not promise the guest can never
  recover a secret.
- Other config knobs per `sandbox/docs/qemu.md`: `accel`, `workspaceDir`, `memMb`,
  `smp`, `balloonFloorMb`, `portForwards`.

## Egress proxy files

Frozen TS oracle file map — the Rust implementation lives in
`engine-rs/crates/vb-egress*` (policy) and `vb-egress-io` (proxy I/O).

- `sandbox/src/core/egress-proxy.ts` — proxy server, policy checks, placeholder
  rewriting, MITM CA/leaf helpers, stream injection, upstream chaining.
- `sandbox/src/config.ts` — `EgressConfig`, `EgressRuntimeConfig`, `SecretSpec`,
  `ResolvedSecret`, `validateNetworkConfig`, `parseUpstreamProxy`, fail-closed
  `loadAppConfigFile`.
- `sandbox/src/core/spec.ts` — versioned `VmSpec`/`HostConfig` resolution and
  proxy/payload policy (`buildProxyConfig` etc.), shared by the `vb` CLI and
  the Electron shell (both via `core/client.ts`).
- `sandbox/src/core/paths.ts` — injected `Paths` (resource/images/state/runtime
  roots; staged-binary resolvers).
- `sandbox/src/core/registry.ts` — directory-as-truth registry (list/create/
  destroy/reconcile/doctor); `sandbox/src/core/state.ts` — derived state machine.
- `sandbox/src/core/client.ts` — the one client: `spawnWorker`/`spawnAndConnect`/
  `VmClient` (per-VM socket RPC, attach, env sanitization, `findNodeBinary`).
- `sandbox/src/core/worker-main.ts` — detached per-VM worker entry (binds
  `worker.sock` as the lock, serves `vm.hello/get/start/stop` + attach/forwards).
- `sandbox/src/cli/vb.ts` — the `vb` CLI (verbs + exit-code contract; bin entry
  `dist/cli/vb.js`).
- `sandbox/src/main/main.ts` — Electron shell as pure client: registry
  enumeration + reconcile-on-touch, VM ops over `core/client.ts`, serial
  console bridge; never stops VMs on quit.
- `sandbox/src/core/qemu.ts` — emits `valencebox.proxy_port`,
  `valencebox.proxy_token`, `valencebox.share_port`, `valencebox.secrets` on
  the kernel cmdline; `-nic none` + mux chardev/virtserialport are the only
  emitted network shape.
  WebDAV share config and MITM CA cert passed via `-fw_cfg` entries.
- `sandbox/src/core/mux-channel.ts` — framed multiplexed tunnel host side
  (protocol: `sandbox/docs/mux-protocol.md`).
- `sandbox/src/core/port-forwards.ts` — per-VM forward Unix sockets bridged
  over mux streams (socket inversion; the legacy host-TCP listener was deleted
  with the P3 repoint).
- `guest/guest-mux/` — the guest-side Rust daemon (static musl, zero
  crates; built by a `rust:1-alpine` stage in `guest/Dockerfile`), runs as
  `valencebox-mux.service`.
- `guest/usr/local/libexec/mount-share.sh` — guest boot script that
  reads the cmdline and `fw_cfg`, writes `/etc/profile.d/valencebox-proxy.sh`,
  installs MITM CA cert, and mounts `/workspace` (the share and proxy are
  reached at the `127.0.0.1` mux relays; the legacy `10.0.2.2` branch was
  deleted). The separate `workspace-sync`
  systemd service runs `workspace-sync.sh` and unison.
- `sandbox/test/egress-proxy.unit.ts`, `test/egress-mux.unit.ts`,
  `test/mux-channel.unit.ts` — unit tests (`npm run test:egress`).
- `sandbox/test/guest-mux.integration.ts` — real Rust daemon ↔ host channel
  integration (skips itself if the daemon is not built).
- `sandbox/test/egress-proxy.integration.ts` — integration tests (CA gen, auth,
  policy, MITM secret injection). Use `npm run test:egress:integration`; the
  self-signed injection fixture currently needs a test-only
  `NODE_TLS_REJECT_UNAUTHORIZED=0` override for the full suite. Never set that
  override for normal app use; integration fixtures also require `openssl`.
- `sandbox/test/boot-strict.test.ts` — strict-mode boot gate
  (`npm run test:boot:strict`; ACCEL defaults to tcg, `ACCEL=kvm` covers the
  microvm path).
- `sandbox/docs/NET-CONTAINMENT.md` — strict networking architecture,
  decisions and status; `sandbox/docs/mux-protocol.md` — wire protocol.
- `sandbox/docs/CONFIG.md` — full `sandbox.config.json` reference with
  recipes (corporate chaining, guest CA, port forwards).
- `sandbox/docs/mitm-plan.md` — MITM implementation plan.
- `sandbox/HARDENING.md` — implementation evidence, limitations and follow-ups (not an audit).

## Key docs

Oracle-era docs under `sandbox/` unless noted (frozen reference).

- **`sandbox/docs/qemu.md` — current implementation summary plus historical rewrite plan.**
- `sandbox/docs/vb-cli.md` — `vb` CLI: verbs, exit-code contract, state layout, socket trust, SSH recipes, stop semantics.
- `sandbox/docs/CONFIG.md` — full `sandbox.config.json` reference with recipes (corporate chaining, guest CA, port forwards).
- `sandbox/docs/mitm-plan.md` — MITM egress proxy plan and current status.
- `sandbox/README.md` — architecture overview.
- `sandbox/HARDENING.md` — security-relevant implementation evidence and known gaps.
