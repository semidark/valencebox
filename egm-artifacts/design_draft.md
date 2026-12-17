# Engine Decoupling and Multi-VM Support

* **Author:** Nico Thomaier
* **Status:** Draft
* **Date:** 2026-12-15

## Overview

ValenceBox today is an Electron app that runs exactly one QEMU virtual machine. The VM's entire lifecycle — starting QEMU, the mux tunnel, the egress proxy, the WebDAV share, shutdown — lives inside the Electron main process. This design splits the engine out of Electron into an Electron-free core, and lets one host run several named VMs at the same time.

After the change, every running VM is owned by its own detached engine process (a "worker"). The Electron app and a new `vb` command-line tool are both plain clients that talk to workers over per-VM Unix sockets. A VM is a directory under the state dir (`~/.local/share/valencebox/vms/` on Linux): enumerating the directory lists the VMs, deleting the directory removes the VM, and there is no central registry file that can drift from reality. Sandboxes outlive the window they were opened from, several isolated environments run on one laptop, and AI agents can drive the full lifecycle from scripts.

The user-visible persistence contract is: **VMs survive closing the UI; nothing survives the worker that owns the VM dying.** A worker crash or restart stops its own VM and nothing else.

The concept was produced through a seven-lens brainstorm review against the code on `refactor/engine-decoupling`, followed by an author interview that resolved all nine open decisions. The full review record and decision ledger live in `concepts_brief.md`; this document is the design built on top of it.

## The Problem

Four problems drive this work:

1. **The engine dies with the UI.** In strict mode the guest has no network card: its only paths to the outside world — the egress proxy, the WebDAV share, workspace sync — are host processes living inside the Electron main process. Closing the Electron window leaves a running guest with no egress and no sync, or kills it outright. There is no way to start a long-running sandbox and walk away.

2. **One VM, and even that one is not safe from itself.** There is no single-instance lock: two app instances open the same `root.qcow2` read-write and corrupt it — a live hazard today. There is no per-VM disk isolation (no overlays), no stable per-VM runtime directories (socket paths live in a random `mkdtemp` per boot, so nothing external can reconnect), and no way to run a second VM at all.

3. **No scripted interface.** The product's target users are the author and the AI agents that drive ValenceBox. Today every operation requires the GUI; there is no CLI to create, start, stop, attach to, or delete a sandbox.

4. **The security model has a bypass and the defaults are hostile.** The legacy SLIRP network path is an uncontained route around `EgressProxy`, and it ships as a silent fallback on macOS and Windows — violating the project's own rule that no path may bypass the proxy. The defaults break as soon as a second VM exists: both VMs share the default workspace directory (two unison processes on one tree), the default SSH forward port 2222 collides (silently in strict mode), one MITM CA directory and one proxy log are shared across VMs, nothing checks host memory or disk before boot, and a typo'd config file is swallowed and boots with open egress and no error.

**Proposed solution:** an Electron-free engine core shared by all clients; one detached worker process per running VM owning that VM's QEMU child, mux tunnel, egress proxy, share, and sync; a directory-as-truth registry; per-VM Unix sockets (mux-framed, versioned) as the only client interface; strict-only networking with the legacy path deleted; content-addressed read-only base images with `qemu-img` overlays; cloud-init provisioning; and a `vb` CLI covering the full lifecycle.

## Goals

* **Electron-free engine core.** No file under the core engine path imports `electron`, enforced by an automated boundary test. One implementation of engine behavior and security policy (network mode, proxy config, config loading, fw_cfg payloads) is shared by workers, the CLI, and Electron with no duplication.
* **Multiple named VMs running simultaneously**, each with its own: detached worker process, qcow2 overlay over a content-addressed read-only base, workspace directory, egress proxy, Unix-socket endpoints, log files, and runtime directory.
* **VMs outlive the UI.** Closing Electron (or every `vb` client) leaves VMs running. A worker crash stops only its own VM, with the stop reason recorded.
* **A durable client contract.** Per-VM Unix sockets reuse the existing mux framing and carry a `PROTOCOL_VERSION` / build-version handshake; the on-disk layout is `schemaVersion`'d. These two contracts — not JS internals — are the stable seam for a future Rust or Go rewrite of the worker and CLI.
* **`vb` CLI covering the full lifecycle:** `ls`, `create`, `start`, `stop`, `attach`, `ssh`, `logs`, `rebuild`, `rm`, `doctor`, with a configurable stop grace (default 120 s).
* **Strict-only networking on all three platforms.** Legacy SLIRP, the `main.ts` platform gate, `VALENCEBOX_FORCE_STRICT`, `10.0.2.2` paths, and `0.0.0.0` proxy binds are deleted. Each VM's egress policy (`allowlist(N hosts)` / `OPEN (policy none)`) is visible in `vb ls` and the UI.
* **Host arbitration that makes N VMs safe:** workspace uniqueness enforced on canonical, non-nested paths; the host `workspaceDir` is never deleted by any verb; no host TCP port pool in strict mode (Unix-socket inversion over the mux forward); one shared host MITM CA with a written rationale; a free-disk check before boot; a warning when committed VM memory exceeds host RAM.
* **Per-VM observability:** per-VM log attribution and per-VM log files (including a per-VM proxy log), a pidfile plus last-exit-reason per VM, and startup reconciliation of the VM directory against live processes.
* **Falsifiable multi-VM acceptance:** a test that runs 4 simultaneous VMs on the Linux/KVM dev machine and asserts disk, egress, and socket/port isolation between them.

## Non-Goals

* **No central control daemon or global JSON-RPC broker in v1.** Per-VM workers plus directory-as-truth cover every v1 requirement; a host-wide broker is re-opened only if a concrete need appears.
* **No remote or network-reachable workers**, and no authentication beyond same-uid Unix socket permissions.
* **No outbound UDP or ICMP from guests.** This is a deliberate strict-sandbox constraint: local DNS works via Fake-DNS, HTTP/3 falls back to HTTP/2 over TCP; `ping`, WireGuard, and game servers are out of scope.
* **No Windows packaging or Authenticode signing** (SAC-off is documented for dev mode), and no `build-guest.sh` on Windows. The strict tunnel itself is already verified on win32.
* **No performance budgets yet.** Boot-time, memory-floor, and keystroke-latency SLAs are deferred to a later pressure phase; measured single-VM baselines exist (0.9 s HVF, 3.4 s KVM, 28.5 s TCG, 34.5–59.4 s WHPX).
* **No snapshots or checkpoints.** Coordinated RAM+disk restore stays a separate future design; `rebuild` must not imply `revert`. No overlay compaction, and no migration of pre-existing dirty images (clean pre-1.0 state reset).
* **No terminal fan-out with input arbitration.** Single-attach for v1; read-only shadow viewing may be included if cheap.
* **No fleet UI, web UI, CI productization, standalone installer pipeline, or immediate Rust/Go rewrite.**
* **No live egress policy reload on running VMs.** Config changes apply to new VMs; a reported config generation makes drift visible.
* **No replacement of the WebDAV+unison workspace bridge.** Its risks are in scope only insofar as `stop` and `rebuild` must not lose data.

## Open Questions

* **Cloud-init seed delivery mechanism**: attach a small read-only vfat image labeled `CIDATA` as a second virtio disk, or pass `ds=nocloud;` with a seedfrom on the kernel cmdline. Both are standard NoCloud; pick after measuring boot-time impact on the 0.9 s HVF / 3.4 s KVM paths.
* **Boot-time cost of cloud-init in the guest image**: must be measured when it is added (acceptance: HVF/KVM boots stay within a small multiple of the recorded baselines).
* **Read-only shadow attach in v1**: single-attach is locked; whether a second client can watch read-only is cheap enough to include or gets deferred.
* **Balloon floor default**: today's 2048 MB `balloonMinMb` floor makes dynamic reclamation impossible as written; the cooperative-balloon tuning that makes the overcommit warning honest is deferred to the pressure phase, but the v1 default value needs a number.

## Critical User Journeys (CUJs)

### CUJ 1: Headless sandbox from the CLI

* **Given**: no ValenceBox process running; `vb create web --workspace ~/proj` has created a VM.
* **When**: the user runs `vb start web` from a shell, then closes the terminal.
* **Then**: the worker process is detached and keeps running; `vb ls` from any later shell shows `web` as `running` with its egress policy on one line; the guest keeps egress and workspace sync working with no UI attached.

### CUJ 2: Attach and SSH from anywhere

* **Given**: VM `web` is running (started by CLI or Electron).
* **When**: the user runs `vb attach web` or `vb ssh web`.
* **Then**: serial console / SSH session connects over the VM's Unix sockets (`nc -U` ProxyCommand for ssh); no host TCP port was allocated for this VM; a second concurrent attach is refused with a clear "already attached" error in v1.

### CUJ 3: Stop without losing workspace edits

* **Given**: VM `web` is running with `workspaceDir=~/proj`; the guest has unsynced edits under `/workspace`.
* **When**: the user runs `vb stop web`.
* **Then**: the worker sends QMP powerdown; the guest's shutdown path runs a final unison push to the host directory; the worker waits up to the stop grace (default 120 s), then kills QEMU and records `stopped(reason: grace-timeout)` if it had to. On a clean stop, `~/proj` contains the guest's last edits and the host directory is never deleted.

### CUJ 4: Base image upgrade and rebuild

* **Given**: VM `web` was created against base image hash A; the app shipped a rebuilt guest image with hash B.
* **When**: the user runs `vb start web` after the update.
* **Then**: boot refuses with "base hash mismatch" and names the override flag and `vb rebuild`; after `vb rebuild`, a fresh overlay over base B is created, cloud-init re-runs (new `instance-id`), the workspace disk is repopulated from the host directory, and `~/proj` is untouched.

### CUJ 5: Worker crash isolation

* **Given**: VMs `web` and `api` are running, each in its own worker.
* **When**: the `web` worker process is killed (crash or `kill -9`).
* **Then**: only `web` is affected: the guest's mux daemon detects tunnel loss and powers the guest off after its grace window; the next `vb ls` reconciles and shows `web` as `stopped(reason: worker-crash)` after reaping any orphaned QEMU; `api` keeps running untouched.

### CUJ 6: Electron as just another client

* **Given**: VM `web` was started via `vb start web`.
* **When**: the user opens the Electron app.
* **Then**: the app lists `web` as running and controls it over the same per-VM socket a CLI uses (no in-process engine path); closing the Electron window leaves `web` running.

## Technical Plan (Architecture)

### Component split

The codebase is split inside the single npm package into an Electron-free core and an Electron shell. The boundary is enforced by a test that fails if any file under the core path imports `electron`.

```text
sandbox/src/
├── core/                     # Electron-free engine (git mv of current engine files)
│   ├── vm-manager.ts qemu.ts qmp.ts mux-channel.ts egress-proxy.ts
│   ├── http-share.ts port-forwards.ts pty-channel.ts workspace.ts
│   ├── guest-profile.ts shutdown.ts
│   ├── spec.ts               # VmSpec + HostConfig (resolved, serializable, versioned)
│   ├── paths.ts              # Paths interface (state dir, runtime dir, resources)
│   ├── logger.ts             # per-VM log attribution
│   ├── registry.ts           # directory-as-truth: enumerate, create, destroy, reconcile
│   ├── state.ts              # VM state machine (derived at read time)
│   ├── worker-main.ts        # detached per-VM worker entry (system Node LTS)
│   └── client.ts             # shared client lib for the per-VM socket protocol
├── cli/vb.ts                 # vb CLI (thin over core/client + core/registry)
├── main/                     # Electron-only: window, IPC → client.ts calls
└── shared/ipc.ts             # trimmed IPC contract (dead v86-era surface deleted)
```

Policy that today lives in `main.ts` — `buildProxyConfig`, `resolveNetworkMode`, `loadAppConfig`, fw_cfg payload writing, port-forward defaults — moves into `core/` as part of the spec resolution. `loadAppConfig` becomes fail-closed: a parse error aborts with a message instead of booting with open egress. `config.ts` no longer imports `GuestArch` from the main layer (layering inversion fixed).

### Process model: one detached worker per VM

There is no central daemon in v1. Each running VM is owned by exactly one detached Node process ("worker"), spawned by whichever client starts it (`vb start web`, or Electron's start button — same code path via `core/client.ts`).

```text
┌────────────────────────────────────────────────────────────────────┐
│ host user session                                                  │
│                                                                    │
│  Electron app          vb CLI          (clients; any number)       │
│       │                    │                                       │
│       └───────┬────────────┘  per-VM Unix socket, mux-framed,      │
│               │             PROTOCOL_VERSION + build handshake     │
│      ┌────────┼──────────────────────┬───────────────┐             │
│      ▼        ▼                      ▼               │             │
│  worker:web (pid W1)          worker:api (pid W2)   │  one per    │
│   ├─ QEMU child (pidfile + identity nonce)          │  running VM │
│   ├─ EgressProxy  (127.0.0.1, per-VM token)        │             │
│   ├─ WebDAV share (host-side, injected streams)    │             │
│   ├─ mux host end (virtserialport)                 │             │
│   └─ per-VM logs, pidfile, exit record             │             │
│      ▼                                             │             │
│  QEMU -nic none  ──virtserialport mux──►  guest VM │             │
│     guest's only paths out: egress proxy, share,   │             │
│     ssh/pty forwards — all over the mux tunnel     │             │
└────────────────────────────────────────────────────────────────────┘
```

Key properties:

* **The socket bind is the lock.** The worker binds `$XDG_RUNTIME_DIR/valencebox/<id>/worker.sock` as its first act; `EADDRINUSE` plus a liveness ping means "already running" — this is the per-VM operation lock that prevents two `vb start web` races booting two QEMU processes on one overlay. No `flock` (which does not exist on Windows).
* **Per-VM event-loop isolation.** The repo's own measurements show one synchronous host call can starve the mux tunnel for ~10 s; with a worker per VM, no VM's tail latency couples to another VM's busiest moment.
* **Blast radius.** Worker death stops exactly one VM. v1 does not adopt live VMs across worker restarts (deferred to v2 behind the insurance items below).
* **Runtime.** Workers run under pinned system Node LTS (no `ELECTRON_RUN_AS_NODE`, no single-file JS packaging project). The Node version is pinned in docs and CI (Node 26 + npm 11 silently break the electron install — spike F4/F-M3).

**Crash cleanup without an init system.** Two cross-platform mechanisms replace cgroup-kill guarantees:

1. **Startup reconcile (reap-shaped).** Each VM records a pidfile and an identity nonce (present in QEMU's argv/env) in its runtime dir. Any client touching a VM dir (and `vb doctor`) runs the reconcile pass: enumerate live QEMU processes, match against VM dirs by nonce; a QEMU with no live worker is reaped (v1 action: kill) and the VM is marked `stopped(reason: worker-crash)` or `orphaned→reaped`. The enumeration code is adopt-shaped: in v2 the action column changes from kill to adopt, and a boot-generation marker in the VM dir tells adoptable VMs from legacy ones.
2. **Guest-side tunnel-loss contract.** The guest's mux daemon already detects host-side death via PING failure; after a grace window it powers the guest off. The action is a parameter delivered via fw_cfg/cmdline (v1: `poweroff`; v2: `wait-for-reconnect`), so the same detection serves both versions. Honest limit: this is resource hygiene, not a security boundary — a wedged guest ignoring the contract is a RAM leak, not an escape.

**Version handshake.** Every client connection sends `PROTOCOL_VERSION` + client build version; the worker replies with its own; a mismatch is a hard error telling the user to restart that VM (the daemon-outlives-the-bundle problem: an old worker must not sit behind a new client silently).

### State dir: a VM is a directory

Directory-as-truth: no mutable global registry file. Runtime state is derived at read time from process liveness and socket reachability, never stored.

```text
~/.local/share/valencebox/            # state dir (XDG_DATA_HOME-respecting)
├── bases/
│   └── <sha256>/                     # content-addressed read-only base images
│       ├── root.qcow2
│       └── manifest.json             # digest, version, emitted by build-guest.sh
└── vms/
    └── <id>/                         # 0700
        ├── meta.json                 # immutable identity, schemaVersion'd:
        │                             # name, created, base hash, VmSpec, workspace path
        ├── overlay.qcow2             # backing file → bases/<hash>/root.qcow2 (relative)
        ├── workspace.qcow2           # /dev/vdb workspace disk (sparse-preserving copy)
        ├── seed.img                  # cloud-init NoCloud seed (regenerated on rebuild)
        ├── boot-generation           # transport/generation marker (v2 adoption insurance)
        └── state/last-exit           # last stop reason + exit code

$XDG_RUNTIME_DIR/valencebox/<id>/     # 0700, short paths (sun_path 108-byte limit)
├── worker.sock                       # control socket (bind = per-VM lock)
├── ssh.sock                          # per-forward Unix sockets (socket inversion)
└── worker.pid                        # pidfile + identity nonce
```

`vb ls` enumerates `vms/`, reads each `meta.json`, probes `worker.sock`, and derives state — it never writes authoritative runtime state, so nothing can drift after a crash. `vm.create` publishes atomically (write into tmp, rename). Whatever mutable fields remain use atomic writes (tmp + rename + fsync). `vb doctor` runs the same reconcile path as any client.

### VM state machine

State is **derived at read time** from: worker pid liveness, QEMU pid liveness (nonce-matched), socket reachability, and the recorded last-exit file. The enum:

| State | Meaning | Derived from |
| --- | --- | --- |
| `starting` | worker up, booting QEMU; cancellable; 60 s+ under TCG is a real state | worker alive, no mux HELLO yet |
| `running` | guest up, tunnel established | worker alive + QEMU alive + mux HELLO recorded |
| `stopping` | QMP powerdown sent, inside stop-grace window | worker alive, stop in progress |
| `stopped` | no live processes; reason recorded: `user-stop`, `grace-timeout`, `worker-crash`, `reaped`, `boot-failure` | no worker, no nonce-matched QEMU |
| `orphaned` | QEMU alive with VM's nonce, no worker (transient; reconcile reaps it in v1) | QEMU found, worker dead |
| `failed` | boot could not complete; subtypes: `boot-timeout`, `qemu-exit(code)`, `config-error` | recorded failure + no live processes |

Clients observe transitions by polling `vm.get`/`vm.list` (at ≤5 VMs, polling is indistinguishable from an event bus; `events.subscribe` stays out of v1). The old `SandboxStatus` enum's dead v86-era phases (`restore`, `hydrating`) and the stubbed `saveSnapshot` are deleted during extraction — the new contract inherits no dead surface.

### Verb semantics: the verb × file matrix

Hard invariant: **the host `workspaceDir` is never deleted by any verb** (it is usually a real repo/worktree; temp workspaces are test fixtures only).

| Verb | root overlay | workspace disk | host workspaceDir | seed.img | runtime dir | meta.json | logs |
| --- | --- | --- | --- | --- | --- | --- | --- |
| `create` | create overlay from content-addressed base (`qemu-img create -f qcow2 -F qcow2 -b`) | create/format | referenced only, never written | create from user-data | — | create (atomic) | dir created |
| `start` | open rw (base read-only) | open rw | sync starts | attach read-only | bind sockets, write pidfile+nonce | read | append |
| `stop` | flush + close after grace | flush + close | final unison flush; **never deleted** | detached | sockets/pidfile removed | last-exit updated | append |
| `attach` / `ssh` / `logs` | none | none | none | none | connect streams | read | read |
| `rebuild` | delete + recreate from current base | delete + recreate, repopulate from host dir (sparse-preserving) | **never deleted**; regenerated seed with new `instance-id` | replace | cleared | instance/generation updated | append |
| `rm` | delete VM dir | delete VM dir | **never deleted** | delete VM dir | delete VM dir | delete | delete VM dir |
| `doctor` | read | read | read | read | probe + clean stale sockets/pidfiles | read + repair | read |

`stop` is a data-loss-sensitive verb and gets an explicit sequence: QMP powerdown → guest systemd shutdown runs the final unison push → worker waits up to the per-VM stop grace (default 120 s, configurable per VM/host) → kill and record `stopped(reason: grace-timeout)`. What can be lost at each stage is documented in the CLI and UI. `reset` is renamed `rebuild` because deleting only the root overlay while `/workspace` survives is neither a rebuild nor a wipe — rebuild recreates both guest-side stores and re-runs provisioning, with the host directory as the surviving source of truth.

Per-VM operation locking (the socket-bind lock) covers the races: start-vs-start, start-vs-rebuild, rebuild/destroy-during-boot. Transitions are idempotent (`stop` on a stopped VM is a no-op with exit 0).

### Disk model

* **Bases are content-addressed in the state dir.** `build-guest.sh` gains a build-pipeline deliverable: emit a manifest (version + digest). At first boot after install/update, base images are copied from the app bundle into `bases/<sha256>/`. Overlays reference them with **relative backing paths**, so app updates or bundle moves no longer orphan overlays.
* **Refuse, don't warn, on mismatch.** Boot compares the overlay's recorded base hash against the current bundle's manifest digest and **refuses** on mismatch (override flag required). A rewritten base under an old overlay returns wrong bytes silently; a warning is not a mitigation. The correct read-only primitive is a read-only base node (`-readonly` / `blockdev readonly=on`) — **not** `snapshot=on`, which would throw away all guest writes and defeat persistent VMs.
* **`qemu-img` for overlay creation**, not QMP `blockdev-create`: PR #8 already builds, stages, hashes into `MANIFEST.json`, and bundles `qemu-img` on all three platforms. `vb create` materializes the overlay immediately (`qemu-img create -f qcow2 -F qcow2 -b ...`), and `qemu-img info`/`convert` come for free. A runtime resolver locates the staged binary (never `$PATH`).
* **Clean slate.** No migration of pre-existing dirty `root.qcow2` images: base images were rebuilt clean on 2026-12-13 and there are no external users; this is a declared pre-1.0 state reset.
* **Overlay growth.** qcow2 overlays never shrink; `rebuild` is the reclaim path (cloud-init re-runs on the fresh overlay), compaction (`qemu-img convert`) is deferred.

### Networking: strict-only, socket-first

Legacy SLIRP is deleted entirely: the `main.ts` platform gate, `VALENCEBOX_FORCE_STRICT`, `10.0.2.2` paths, `0.0.0.0` proxy binds, and the SLIRP netdev arguments. The strict stack (mux tunnel, Fake-DNS `198.18.0.0/15`, `iptables -t nat OUTPUT REDIRECT` into the tproxy relay) is now the only path, verified on all three platforms by the portability spike (PR #9). Open TCP egress remains available as `policy: none` through `EgressProxy`. Accepted constraint: no outbound UDP/ICMP.

Per VM:

* **Egress proxy is per-VM** and binds `127.0.0.1` only (the guest reaches it via its local mux relay at `127.0.0.1:3128`); per-VM auth tokens. A compromised guest cannot reach another VM's proxy or share.
* **No host TCP port pool.** Port forwards become **Unix sockets bridged over the mux forward** (socket inversion): `ssh.sock` in the VM's runtime dir, used as `ssh -o ProxyCommand='nc -U …'`. In strict mode the worker binds no TCP listener at all — `injectConnection` is already the only path guest bytes take, so the old loopback TCP listeners were pure attack surface. This removes the default-2222 collision class, the `getRandomFreePort()` TOCTOU races, and `known_hosts` port churn.
* **Egress policy is the visible property.** With one network mode there is no containment-level enum; `vb ls` and the UI show each VM's egress policy loudly: `allowlist(N hosts)` or `OPEN (policy none)`.
* **One shared host MITM CA** (single trust domain per host, rationale documented in the security section), one per-VM proxy log (the shared `proxy.log` interleaved audit lines and is deleted).

### Host arbitration

A thin arbitration layer runs in the starting worker (plus checks in `vb create`/`vb start` before spawn):

* **Workspace uniqueness** on canonical paths (symlinks, `~`, case-insensitive APFS resolved), rejecting *nested* workspaces (`~/proj` and `~/proj/sub`), and rejecting the old default `userData/workspace` shared fallback — each VM gets its own default workspace under the state dir unless the user names one.
* **Free-disk check** before boot (root + workspace virtual sizes vs. free host disk) with a refusal contract in CLI and UI.
* **Memory overcommit accepted**: start succeeds with a warning when committed VM memory exceeds host RAM; ballooning stays cooperative (no enforced caps — the acknowledged cost of no init-system integration). The balloon floor default needs a workable number (open question).

### Config: VmSpec and HostConfig

Two versioned, serializable objects replace today's split policy between `main.ts` and `config.ts`:

* **`HostConfig`** (versioned): accel, default memory/SMP, stop-grace default, base-image dir, MITM CA dir, global egress defaults. Loaded fail-closed from `sandbox.config.json` (parse error = abort, not `{}` = open egress).
* **`VmSpec`** (versioned): per-VM resolved config — base hash, memMb, smp, workspaceDir, egress policy + secrets, forwarded guest ports, cloud-init user-data, stop grace. Resolved at create/start time (secrets resolve per-VM then, not at some earlier daemon spawn), stored in `meta.json`, and reported with a config generation so drift between running VMs and host config is visible. `egress.listenPort` as a global knob is dropped (per-VM sockets make it meaningless).

### Guest image changes

* **cloud-init `NoCloud`** replaces any custom `provision.sh`: users and AI agents write standard `#cloud-config` YAML or `#!` scripts in `user-data`; `instance-id` natively separates normal reboots from `vb rebuild`. All other cloud/network datasources are disabled so `-nic none` never stalls cloud-init. Seed delivery mechanism and boot-time impact are open questions above.
* **Shutdown sync-flush unit**: a systemd shutdown hook that runs the final unison push before poweroff, backing the stop-grace contract.
* **Tunnel-loss action parameterized** (fw_cfg/cmdline): v1 value `poweroff` after grace; the detection (mux PING failure) already exists in `guest-mux`.

### Client contract and repo boundary

* `core/client.ts` implements the per-VM socket protocol once; Electron IPC and `vb` are both thin over it. Electron talks to workers over the same sockets as the CLI — **no in-process engine fallback path beside it** (one contract, one code path).
* The wire protocol reuses the existing mux framing (`MuxChannel.attachSocket()`: framed, credit-flow-controlled, half-close, reset, already tested) rather than a new raw handshake. v1 RPC surface stays small: `hello` (version check), `vm.get`, `vm.start`, `vm.stop`, `vm.rebuild`, plus streams for `attach` (serial PTY) and forwarded guest ports. Registry verbs (`create`, `ls`, `rm`, `doctor`) are library operations on the state dir, not RPCs.
* The **durable boundary** for a future Rust/Go rewrite is exactly two contracts: the on-disk layout (`schemaVersion`'d) and the per-VM socket wire contract (`PROTOCOL_VERSION`'d). JS library internals are explicitly not part of the contract. `guest-mux` is already static zero-crate Rust, giving protocol parity if Rust is chosen.
* Single package, no monorepo: the boundary is the automated `electron`-import test; P1 begins with a pure `git mv` commit. The `asset-paths.ts` `__dirname`/`isDev` logic must be reworked during the move (it resolves bundle paths relative to the Electron main file; the core resolves via the injected `Paths` instead).

## Alternatives Considered

### Alternative A: libvirt/virsh or Ubuntu Multipass instead of a bespoke engine

* **Pros**: mature supervision, battle-tested device/network plumbing, no custom engine code to maintain; Multipass gives a one-command VM on any host.
* **Cons**: ValenceBox bundles QEMU + firmware + guest images so nothing requires root or a system install — libvirt and Multipass both assume a system-managed stack. The strict-mode design (mux tunnel as the only guest↔host path, fw_cfg-delivered tokens, MITM CA injection) does not fit libvirt's abstraction; Firecracker/cloud-hypervisor lack the needed qcow2 + virtio-serial shape.
* **Reason for Rejection**: Rejected during brainstorm review: the containment model is the product, and none of the off-the-shelf managers can express "no NIC at all, everything over a framed virtio-serial tunnel." This rejection is recorded here deliberately because it is the first question any reviewer will ask.

### Alternative B: OS init-system supervision (systemd user scopes, launchd LaunchAgents)

* **Pros**: on-demand start, no hand-rolled lock, `RuntimeMaxSec` for idle exit, `MemoryMax` for admission, cgroup kill guarantees no orphaned QEMU, journald logging — four custom mechanisms replaced by platform features.
* **Cons**: three platforms, three different mechanisms with different semantics (no systemd on macOS/Windows); behavior would diverge per OS; Windows has no equivalent at all.
* **Reason for Rejection**: Rejected by author: full cross-OS parity is required — supervision must be one mechanism that behaves identically on Linux, macOS, and Windows. The replacement (socket-bind lock, startup reconcile with pidfile + identity nonce, guest tunnel-loss contract) and its acknowledged cost (no enforced memory caps, self-managed log files) are part of the design.

### Alternative C: Hand-rolled orphan watchdog ("kill QEMU if the supervisor dies")

* **Pros**: guarantees no orphaned QEMU after a crash.
* **Cons**: contradicts the persistence goal — a supervisor crash is not user intent to stop, and killing a VM mid-`npm install` because a supervisor died is worse than leaving it running; Node has no `PR_SET_PDEATHSIG`, and QEMU's stdio pipes break on parent death anyway.
* **Reason for Rejection**: Rejected by brainstorm review; superseded by the startup reconcile pass (crash cleanup as enumeration + reap, not kernel notification) plus the guest-side tunnel-loss contract.

### Alternative D: Central JSON-RPC control daemon in v1

* **Pros**: one place for host-wide arbitration, one socket for clients to learn all VMs, auto-spawn and idle-exit semantics in one process.
* **Cons**: every requirement ("survives closing Electron", CLI parity, per-VM isolation, rewrite seam) is met without it; adds auto-spawn environment-inheritance hazards (which client starts the daemon decides which `fromEnv` secrets exist), a global idle timer, a protocol-version surface, and "daemon restart stops all VMs" as the blast radius.
* **Reason for Rejection**: Rejected by author (2026-12-15): detached per-VM workers + directory-as-truth + stable per-VM sockets satisfy v1 with a one-VM blast radius. Deferred to P4, re-opened only for a concrete host-wide control need.

### Alternative E: Multi-VM inside one Node process as the shippable phase

* **Pros**: no process management at all; simplest possible diff from today's single-VM code.
* **Cons**: the repo's own measurements show one synchronous host call can starve the mux tunnel for ~10 s; N VMs on one event loop couple every VM's latency to the worst moment of any other; an in-process path that a later phase deletes is a throwaway rewrite of the same call path.
* **Reason for Rejection**: Rejected by brainstorm review in favor of per-VM detached worker processes from the start.

### Alternative F: Keeping legacy SLIRP as a fallback or opt-in

* **Pros**: preserves an escape hatch if strict mode misbehaves on some platform; keeps UDP/ICMP available.
* **Cons**: SLIRP is an uncontained path around `EgressProxy` — the project's own non-negotiable rule says no such path may exist; keeping it means keeping the platform gate, `VALENCEBOX_FORCE_STRICT`, `10.0.2.2` special-casing, and `0.0.0.0` proxy binds (N open proxies on the LAN).
* **Reason for Rejection**: Rejected by author (2026-12-15) after the portability spike verified strict mode on Linux, macOS, and Windows: SLIRP's only remaining function is the bypass. Open TCP egress stays available as `policy: none` through the proxy.

### Alternative G: Host port pool for forwards (2222+index or OS-assigned with registry bookkeeping)

* **Pros**: keeps the familiar `ssh -p <port>` UX; no client-side ProxyCommand knowledge needed.
* **Cons**: collision management forever (the default 2222 collides on every VM, silently in strict mode today); `getRandomFreePort()` is bind-0-then-close (TOCTOU, five races per VM start); in strict mode the loopback TCP listeners are pure attack surface that strict mode exists to eliminate.
* **Reason for Rejection**: Rejected by brainstorm review in favor of inversion: per-VM Unix sockets bridged over the mux forward (`ProxyCommand='nc -U …'`), no host TCP listeners in strict mode. Removes the collision class and `known_hosts` churn instead of managing them.

### Alternative H: `snapshot=on` as the read-only-base mitigation

* **Pros**: one flag, guarantees the base file is never written.
* **Cons**: redirects *all* guest writes to a throwaway temp overlay, silently defeating the persistent-VM model — the opposite of the product.
* **Reason for Rejection**: Rejected by brainstorm review: the correct primitive is a read-only base node (`-readonly` / `blockdev readonly=on`).

### Alternative I: New raw-mode stream handshake for the worker API

* **Pros**: a purpose-built minimal protocol; no framing overhead assumptions.
* **Cons**: re-implements flow control, half-close, reset, and liveness that `MuxChannel.attachSocket()` already provides and that are already tested.
* **Reason for Rejection**: Rejected by brainstorm review in favor of reusing the existing mux framing.

### Alternative J: Monorepo (`packages/` + `apps/`) as Phase 1

* **Pros**: hard physical boundary between engine and app; independent versioning/publishing.
* **Cons**: no second consumer exists; conversion carries avoidable churn (`tsconfig` composite/declaration, `copy-renderer.js` asset paths, build-script paths, undeclared `express` dependency).
* **Reason for Rejection**: Rejected by author (2026-12-15) for v1: one package with an automated boundary test (fails on any `electron` import under the core path) gets the enforcement without the churn; split when shipping a second consumer or artifact.

### Alternative K: QMP `blockdev-create` instead of `qemu-img`

* **Pros**: no second binary to ship; disk creation inside the running QEMU.
* **Cons**: requires a paused-QEMU QMP dance at create time; the "second binary" objection is obsolete — PR #8 already builds, stages, hashes into `MANIFEST.json`, and bundles `qemu-img` on all three platforms.
* **Reason for Rejection**: Rejected by author (2026-12-15): `qemu-img` lets `vb create` materialize overlays immediately and leaves `qemu-img info`/`convert` available for free.

### Alternative L: Custom `provision.sh`, Vagrant, or Ansible as the provisioning format

* **Pros**: a bespoke script is trivial to define; Vagrant is a known provisioning tool; Ansible is widely used.
* **Cons**: a custom format is one more thing users and AI agents must learn; Vagrant competes with `vb` instead of feeding it; Ansible already works host-side over the mux SSH forward with no ValenceBox feature needed.
* **Reason for Rejection**: Rejected by author (2026-12-15) in favor of **cloud-init `NoCloud`**: a standard format (`#cloud-config` YAML or `#!` `user-data`) with native `instance-id` rebuild semantics.

### Alternative M: "Warn on stale base image"

* **Pros**: keeps VMs bootable after a base rebuild; no user friction.
* **Cons**: an overlay over a rewritten base returns *wrong bytes silently* — a warning cannot fix silent corruption.
* **Reason for Rejection**: Rejected by brainstorm review: refuse-to-boot on hash mismatch (override flag required), plus making the overlay a cheap cache whose loss is covered by cloud-init rebuild.

## Non-Functional Requirements

### Security & Privacy

* **State the same-uid trust model explicitly**: the per-VM control socket grants any process running as the same uid a root shell in every VM, the MITM CA private key, resolved egress secrets, and — via programmatically settable `workspaceDir` — any host directory the caller names. The product's own point is that AI agents drive this, so the boundary is the OS user account, and the docs must say so.
* **Socket hardening**: `SO_PEERCRED` uid check on accept; control sockets under `XDG_RUNTIME_DIR`; VM dirs and runtime dirs at `0700` (which also closes the `chmodSocket` polling window).
* **`workspaceDir` guardrail**: a workspace-root allowlist or explicit confirmation before a VM may mount an arbitrary host directory.
* **MITM CA**: one shared host CA (single trust domain per host). Rationale: per-VM CAs would multiply root-of-trust management across VMs that share one user's browser trust store anyway, and the CA key sits behind the same same-uid socket boundary either way. Decision recorded rather than implicit.
* **Credential hygiene**: startup reconciliation clears leftover credential files (`share-config.json`, `mitm-ca.pem` copies in runtime dirs) after a crash; per-VM proxy tokens; fail-closed config loading (a typo'd config aborts instead of booting open egress).
* **No path around the proxy**: strict-only networking; `policy: none` still transits `EgressProxy` (auth and port checks apply; host filtering is what `none` disables).

### Performance & Latency

* Per-VM worker processes give each VM its own event loop: one VM's synchronous host calls cannot starve another VM's mux tunnel (measured hazard: ~10 s starvation on a shared loop).
* Boot baselines on record (single VM): 0.9 s HVF, 3.4 s KVM, 28.5 s TCG, 34.5–59.4 s WHPX. Cloud-init's boot-time impact must be measured when added; formal budgets are deferred to the pressure phase.
* Disk: qcow2 files are sparse — creation always succeeds and the guest dies mid-run on a full host disk; the free-disk check at start is the mitigation, and overlay growth is bounded by `rebuild`.

### Rollout & Rollback

* Pre-1.0: breaking changes acceptable, declared as a one-time state reset (no dirty-image migration).
* Staged delivery P0→P4, each stage lands on `main`; P0 is additive (tests/CI/small fixes), P1 is move-and-delete (behavior-preserving plus SLIRP removal), P2 adds the multi-VM core, P3 repoints clients. Any stage can be reverted independently; `git revert` per stage is the rollback story.
* `schemaVersion` on `meta.json` and on-disk formats, `PROTOCOL_VERSION` on the wire: old data or old workers fail loudly with an actionable message, never silently misread.

### Additional Resources

* `egm-artifacts/concepts_brief.md` — brainstorm review record, author decision interview, and the 9-item decision ledger this design implements.
* `sandbox/docs/qemu.md` — current architecture vs. historical plan.
* `sandbox/docs/NET-CONTAINMENT.md` — strict networking architecture and status; `sandbox/docs/mux-protocol.md` — tunnel wire protocol (reused for the worker socket).
* `docs/spike-strict-portability/` — HANDOVER + per-platform RESULTS (strict-mode verification evidence, F1/F2/F3/F4/F-M1/F-M3/F-M4/F9/L3 findings).
* `sandbox/HARDENING.md` — implementation evidence and known gaps (not an audit).
* `sandbox/docs/CONFIG.md`, `sandbox/docs/PLAN.md`, `sandbox/docs/mitm-plan.md` — config reference, prior plan, MITM status.

### Future Improvements

* **Live-VM adoption (v2):** flip reconcile from reap to adopt behind the three insurance items (adopt-shaped reconcile code, boot-generation marker, parameterized guest tunnel-loss action); needs the daemon-listens / QEMU `reconnect=` transport flip, verified against the pinned QEMU build.
* **Central control daemon:** only if a concrete host-wide control need appears (P4a).
* **Rust or Go rewrite of worker + `vb`** against the same on-disk and socket contracts (P4c).
* **Performance pressure phase:** boot/memory/keystroke budgets, balloon tuning, balloon floor default (P4d).
* **Packaging & win32 Authenticode signing (F9):** sign the whole staged `resources/qemu/win32/` tree or keep documenting SAC-off; also closes the Windows `build-guest.sh` host-side gaps (F2/F3) (P4e).
* **Overlay compaction** via `qemu-img convert` as a maintenance verb.
* **Snapshots/checkpoints:** separate future design (QMP migration/compression + compatible writable-disk state); `rebuild` deliberately does not imply `revert`.
* **Terminal fan-out** with input arbitration if single-attach proves limiting.

## Detailed Implementation Plan

One unified list, ordered by stage (P0 → P3). P4 is the deferred backlog and carries no files here. Paths are relative to the repo root; `sandbox/` is the npm package.

### P0 — Safety net (additive, behavior-preserving)

#### 1. `sandbox/package.json` (Modify)

* **Type / Scope**: Build configuration.
* **Proposed Changes**: Add an umbrella `test` script running the fast suites (`test:unit`, `test:egress`, `test:share`, `test:shutdown`, `test:config`); add an `engines` field pinning the supported Node LTS (Node 26 + npm 11 silently break the `electron` install — spike F4/F-M3). Rationale: today there is no umbrella target, and the toolchain break is undocumented in-repo.

#### 2. `.github/workflows/ci.yml` (Create)

* **Type / Scope**: CI configuration (repo root — the repo currently has no CI).
* **Proposed Changes**: Minimal job: pinned Node LTS, `npm ci`, `npm run build`, run the fast suites (VM-dependent suites stay manual for now). Rationale: the boundary test added in P1 needs a place to fail, and the pinned Node must be executable, not just documented.

#### 3. `sandbox/src/config.ts` (Modify)

* **Type / Scope**: TypeScript module (config loading).
* **Proposed Changes**: Config loading must fail closed: invalid JSON or schema-invalid content throws with the file path and parse position instead of silently returning `{}`. Rationale: today a typo'd config boots with **open egress and no error** — a fail-open security bug.

#### 4. `sandbox/src/main/main.ts` (Modify)

* **Type / Scope**: Electron main process.
* **Proposed Changes**: (a) adopt the fail-closed loader; (b) acquire a single-instance lock for the app (Electron `requestSingleInstanceLock` plus holding the `root.qcow2` write lock as the cross-process guarantee) so a second app instance refuses instead of corrupting the shared image; (c) surface port-forward bind failures as VM conditions (spike L3 covers the app-vs-boot-test `root.qcow2` collision). Rationale: the corruption hazard and the silent-collision failure exist today and do not wait for the rewrite.

#### 5. `sandbox/src/main/port-forwards.ts` (Modify)

* **Type / Scope**: TypeScript module.
* **Proposed Changes**: Forward `EADDRINUSE` (and any bind failure) as a structured error surfaced to the VM status/IPC, not just `console.log`. Rationale: in strict mode the default 2222 collision is currently silent and the VM still reports ready.

#### 6. `sandbox/test/egress-proxy.integration.ts`, `sandbox/test/egress-mux.unit.ts`, `sandbox/test/boot-strict-portable.test.ts` (Modify)

* **Type / Scope**: Tests.
* **Proposed Changes**: Spike P0 fixes — F1: replace the hardcoded `/tmp` in the egress test with the `SCRATCH` mechanism; F-M1: default `SCRATCH` must fit macOS's 104-byte unix-socket `sun_path` limit (short default or `--short tmpdir`); F-M4: the chaining test binds loopback instead of a LAN IP (dies under the macOS firewall). Rationale: cheap known-broken test paths found by the spike.

#### 7. `sandbox/src/main/logger.ts` (Create — groundwork)

* **Type / Scope**: TypeScript module.
* **Proposed Changes**: Minimal tagged logger (`[vm:<id>][subsystem]` prefix) that the existing fixed-prefix logs (`[qemu]`, `[mux]`, …) migrate onto in P1. Rationale: per-VM log attribution is required before multi-VM ships; starting the tag convention early avoids a big-bang logging diff later.

### P1 — Engine seam & strict-only cleanup

#### 8. `sandbox/src/core/` (Create — pure `git mv`)

* **Type / Scope**: Directory + module boundaries.
* **Proposed Changes**: Move `vm-manager.ts`, `qemu.ts`, `qmp.ts`, `mux-channel.ts`, `egress-proxy.ts`, `http-share.ts`, `port-forwards.ts`, `pty-channel.ts`, `workspace.ts`, `guest-profile.ts`, `shutdown.ts` from `src/main/` to `src/core/` in a **pure `git mv` commit** (no content edits), then a follow-up commit replacing Electron-derived path/config access with injected `Paths`/`HostConfig`/`Logger` interfaces. Rationale: keeps the move reviewable as a rename; the seam is the whole point of P1.

#### 9. `sandbox/src/core/paths.ts` (Create)

* **Type / Scope**: TypeScript module.
* **Proposed Changes**: `Paths` interface resolving: state dir (`bases/`, `vms/`), per-VM runtime dir under `XDG_RUNTIME_DIR`, resources (QEMU binary, firmware, images, `qemu-img`) via `process.resourcesPath` in production / dev paths otherwise, and a `qemuImgPath()` resolver that throws when the staged binary is missing (never `$PATH`). Rationale: kills the `asset-paths.ts` `__dirname`/`isDev` relocation trap and makes the core host-location-independent; `qemu-img` is staged on all three OSes by PR #8 but has no runtime resolver yet.

#### 10. `sandbox/src/main/asset-paths.ts` (Modify)

* **Type / Scope**: Electron main module.
* **Proposed Changes**: Reduce to Electron-side path discovery that constructs the core `Paths`; delete the `__dirname`-relative resolution that breaks when engine code moves. Rationale: the relocation trap named in the decision ledger.

#### 11. `sandbox/src/core/spec.ts` (Create) and `sandbox/src/config.ts` (Modify)

* **Type / Scope**: TypeScript modules (policy + config).
* **Proposed Changes**: Define versioned, serializable `VmSpec` and `HostConfig`. Move `buildProxyConfig`, `resolveNetworkMode`, fw_cfg payload writing, and port-forward defaults out of `main.ts` into spec resolution here. Fix the layering inversion (`config.ts` importing `GuestArch` from the main layer). Drop the global `egress.listenPort` knob. Secrets resolve per-VM at create/start. Rationale: without this the CLI would have to duplicate ~180 lines of security policy; policy must live in the core to be shared.

#### 12. `sandbox/src/main/main.ts` (Modify — strict-only + policy extraction)

* **Type / Scope**: Electron main process.
* **Proposed Changes**: Delete `strictNetSupportedForPlatform`, the platform gate, and `VALENCEBOX_FORCE_STRICT`; call into core spec resolution instead of local policy helpers. Rationale: strict is verified on all three platforms (PR #9); the gate is a verification artifact.

#### 13. `sandbox/src/core/qemu.ts` (moved from `src/main/`) (Modify)

* **Type / Scope**: QEMU argument emission.
* **Proposed Changes**: Delete the SLIRP branch entirely (`-netdev user`, `hostfwd`, `10.0.2.2` cmdline/fw_cfg entries); strict (`-nic none` + mux chardevs) becomes the only emitted shape. Add the runtime `qemu-img` usage point (overlay create lives here or in registry). Rationale: legacy deletion is P1 (decisions 5/6).

#### 14. `sandbox/src/core/egress-proxy.ts` (moved from `src/main/`) (Modify)

* **Type / Scope**: Egress proxy.
* **Proposed Changes**: Remove the `0.0.0.0` legacy bind mode (always `127.0.0.1` + mux injection); per-VM proxy log file path replaces the shared `proxy.log`; wire in the existing `getStats()` for observability. Rationale: N `0.0.0.0` binds are N open LAN proxies; the shared proxy log is an audit artifact that interleaves VMs.

#### 15. `sandbox/guest/usr/local/libexec/mount-share.sh`, `sandbox/guest/usr/local/libexec/workspace-sync.sh`, guest systemd units (Modify)

* **Type / Scope**: Guest boot scripts / systemd units.
* **Proposed Changes**: Delete the legacy (`10.0.2.2` / SLIRP) branches; strict mux-relay paths become the only code path. Rationale: dual-stack removal on the guest side mirrors host-side deletion.

#### 16. `sandbox/src/shared/ipc.ts`, `sandbox/src/main/preload.ts`, `sandbox/src/renderer/renderer.ts` (Modify)

* **Type / Scope**: IPC contract + renderer.
* **Proposed Changes**: Delete dead contract surface: the no-op `saveSnapshot` handler and IPC channel, `SandboxStatus`'s v86-era phases (`restore`, `hydrating`), and any renderer code paths referencing them. Rationale: the new SDK/contract must not inherit dead surface (decision ledger).

#### 17. `sandbox/test/boundary.unit.ts` (Create)

* **Type / Scope**: Unit test (automated boundary).
* **Proposed Changes**: Walk every `.ts` file under `src/core/` and fail if any imports `electron`; run in `npm run test:unit` and CI. Rationale: this test *is* the single-package boundary — without it the seam rots.

#### 18. `sandbox/test/golden-args.unit.ts`, `sandbox/test/guest-profile.unit.ts` (Modify)

* **Type / Scope**: Unit tests.
* **Proposed Changes**: Regenerate golden QEMU arg expectations for strict-only (no SLIRP variants); add cases for the read-only base node (`-readonly` / `blockdev readonly=on`) once P2 lands. Rationale: golden tests encode the deleted legacy paths today.

#### 19. `sandbox/docs/qemu.md`, `sandbox/docs/NET-CONTAINMENT.md`, `sandbox/docs/CONFIG.md`, `AGENTS.md` (Modify)

* **Type / Scope**: Documentation.
* **Proposed Changes**: Remove legacy-SLIRP sections and the platform-gate/`VALENCEBOX_FORCE_STRICT` documentation; document strict-only as the only mode and the new config semantics (fail-closed load, dropped `listenPort`). Rationale: docs currently describe the deleted fallback as shipped behavior.

### P2 — Multi-VM core & per-VM detached workers

#### 20. `sandbox/src/core/worker-main.ts` (Create)

* **Type / Scope**: Node entry point (system Node LTS).
* **Proposed Changes**: Worker bootstrap: parse VM id + runtime dir from argv; bind `worker.sock` first (EADDRINUSE + liveness ping → exit "already running"); write pidfile + identity nonce (nonce also injected into QEMU argv/env); start `VmInstance`; serve the mux-framed RPC (`hello` with `PROTOCOL_VERSION` + build version, `vm.get`, `vm.start`, `vm.stop`, `vm.rebuild`, attach/forward streams); on exit record last-exit reason. Rationale: this is the per-VM lock, version handshake, and crash-boundary in one file.

#### 21. `sandbox/src/core/vm-instance.ts` (Create)

* **Type / Scope**: TypeScript module.
* **Proposed Changes**: Per-VM aggregate owning QEMU child, mux host end, `EgressProxy`, share, sync, its own teardown chain, and the stop sequence: QMP powerdown → wait for guest shutdown flush up to stop grace (default 120 s, per VM/host config) → kill → record `stopped(reason: grace-timeout)`. Boot milestones recorded (spawn → QMP → login → mux HELLO → sync active). Rationale: per-VM everything with its own teardown is the structural decision; stop is a data-loss-sensitive verb.

#### 22. `sandbox/src/core/registry.ts` (Create)

* **Type / Scope**: TypeScript module.
* **Proposed Changes**: Directory-as-truth operations: `create` (atomic mkdir-in-tmp + rename; writes `meta.json` with `schemaVersion`; `qemu-img create -f qcow2 -F qcow2 -b` overlay with relative backing path; format workspace disk; write cloud-init seed), `list` (enumerate + probe sockets + derive state), `destroy` (stop if needed, delete VM dir — **never** the host `workspaceDir`), `rebuild` (recreate overlay + workspace disk from host dir, new `instance-id`), `reconcile` (enumerate live QEMU processes, nonce-match against VM dirs, reap orphans, mark reasons), `doctor` (reconcile + clear stale sockets/pidfiles/leftover credential files). Base import: copy bundle image into `bases/<sha256>/` with manifest; refuse-boot on base-hash mismatch (override flag). Rationale: all verbs and the crash-truth model live here.

#### 23. `sandbox/src/core/state.ts` (Create)

* **Type / Scope**: TypeScript module.
* **Proposed Changes**: The derived state machine from the Technical Plan table: inputs (worker pid liveness, nonce-matched QEMU liveness, socket reachability, last-exit file) → state enum + reason; pure function, unit-tested. Rationale: state must be derived, never stored, so nothing drifts after a crash.

#### 24. `sandbox/src/core/client.ts` (Create)

* **Type / Scope**: TypeScript module (shared by Electron and CLI).
* **Proposed Changes**: Connect to `worker.sock`, perform the version handshake (mismatch → actionable "restart this VM" error), expose typed calls for the RPC surface plus stream attach (`attach`, forwarded ports via mux streams); spawn path: `vb start` / Electron start launches `worker-main` detached (stdio to per-VM log files) then connects. Rationale: one client implementation, one contract; the spawn-and-connect flow is the auto-spawn replacement with no daemon.

#### 25. `sandbox/src/core/arbitration.ts` (Create)

* **Type / Scope**: TypeScript module.
* **Proposed Changes**: Checks run before create/start: workspace uniqueness on canonical paths (reject equal and nested workspaces across VMs; per-VM default workspace under the state dir instead of the old shared `userData/workspace`), free-disk check against root+workspace virtual sizes with a refusal contract, committed-memory vs host-RAM warning (overcommit allowed), `workspaceDir` allowlist/confirmation gate. Rationale: the hazards are host-global and the defaults are hostile; this is the named arbitration layer.

#### 26. `sandbox/src/core/mux-channel.ts` (moved from `src/main/`) (Modify)

* **Type / Scope**: Mux host side.
* **Proposed Changes**: Expose `attachSocket()` as the transport for the worker control socket protocol (framing, flow control, half-close, reset reused — no new handshake); per-VM socket paths. Rationale: reuse of tested framing (decision: no raw-mode handshake).

#### 27. `sandbox/src/core/qemu.ts` (Modify — per-VM arguments)

* **Type / Scope**: QEMU argument emission.
* **Proposed Changes**: Per-VM paths (overlay, workspace disk, seed.img, sockets under the VM runtime dir); identity nonce into argv/env; read-only base node; cloud-init seed attachment; tunnel-loss action parameter on the cmdline/fw_cfg; drop global single-VM assumptions (fixed socket names inside per-VM dirs). Rationale: the single-VM argument builder becomes per-VM.

#### 28. `sandbox/src/core/port-forwards.ts` (moved from `src/main/`) (Modify)

* **Type / Scope**: Port forwards.
* **Proposed Changes**: Replace host TCP listeners with per-forward Unix sockets in the VM runtime dir bridged over mux streams (`ssh.sock` etc.); no TCP listener in strict mode at all. Rationale: socket inversion removes the collision class and the attack surface.

#### 29. `scripts/build-guest.sh` (Modify)

* **Type / Scope**: Build script.
* **Proposed Changes**: Emit a base-image manifest (version + sha256 digest) next to the image; install cloud-init with only the `NoCloud` datasource enabled; add the shutdown sync-flush unit; bake the tunnel-loss action as a runtime parameter (read from cmdline/fw_cfg), not a constant. Rationale: base-image identity is a new build-pipeline deliverable; the guest carries the stop-grace flush and the tunnel-loss contract.

#### 30. `sandbox/guest/guest-mux/src/main.rs` (Modify)

* **Type / Scope**: Guest daemon (Rust).
* **Proposed Changes**: On sustained PING failure, execute the configured action: v1 `poweroff` after grace (parameterized so v2 can `wait-for-reconnect`). Rationale: the detection exists; the action becomes a contract parameter.

#### 31. `sandbox/guest/etc/systemd/system/` units (Modify/Create)

* **Type / Scope**: Guest systemd units.
* **Proposed Changes**: New `shutdown-flush.service` (final unison push on poweroff, ordered before network teardown); adjust `workspace-sync.service` for per-VM relay paths. Rationale: backs the stop-grace data-preservation contract.

#### 32. `sandbox/test/registry.unit.ts`, `sandbox/test/state.unit.ts`, `sandbox/test/reconcile.unit.ts` (Create)

* **Type / Scope**: Unit tests.
* **Proposed Changes**: Registry atomicity (tmp+rename), verb × file matrix assertions (host `workspaceDir` untouched by every verb — test with sentinel files), state derivation table, reconcile reap (fake pid/nonce fixtures). Rationale: the verbs and the state machine are the contract; the matrix must be executable, not prose.

#### 33. `sandbox/test/worker.integration.ts` (Create)

* **Type / Scope**: Integration test.
* **Proposed Changes**: Spawn a real worker: socket-bind lock race (two starts → one QEMU), version handshake accept/reject, stop-grace timeout path (kill mid-boot → reason recorded), orphan reap via reconcile. Rationale: the lock and crash paths are exactly where corruption lives.

#### 34. `sandbox/test/multi-vm-isolation.test.ts` (Create)

* **Type / Scope**: Boot-level acceptance test (Linux/KVM).
* **Proposed Changes**: The falsifiable anchor: 4 simultaneous VMs asserting disk isolation (separate overlays, base read-only), egress isolation (VM A cannot reach VM B's proxy/share), socket/port isolation (no shared listeners), per-VM logs attributable. Timings logged, not gated. Rationale: P2's acceptance criterion (decision 9).

### P3 — `vb` CLI & Electron repoint

#### 35. `sandbox/src/cli/vb.ts` + `sandbox/package.json` `bin` entry (Create/Modify)

* **Type / Scope**: CLI.
* **Proposed Changes**: `vb ls` (enumerate + probe + one-line egress policy: `allowlist(N hosts)` / `OPEN (policy none)`), `create` (flags: `--workspace`, `--mem`, `--cpus`, `--egress`, `--user-data`), `start` (spawn detached worker + connect), `stop` (`--force`), `attach`, `ssh` (uses `ProxyCommand='nc -U …'` against the VM's `ssh.sock`), `logs` (per-VM files, `-f`), `rebuild`, `rm` (confirms; never touches host `workspaceDir`), `doctor`. Exit codes and messages are the refusal contract (base mismatch, disk, workspace conflicts). Rationale: the CLI is the second consumer that proves the core contract; every verb maps to `core/registry` + `core/client`.

#### 36. `sandbox/src/main/main.ts`, `sandbox/src/main/preload.ts`, `sandbox/src/renderer/renderer.ts` (Modify)

* **Type / Scope**: Electron shell.
* **Proposed Changes**: All VM operations go through `core/client.ts` over per-VM sockets — the in-process engine path is deleted, no fallback beside it; VM list view shows per-VM egress policy and state/reason; the start button uses the same spawn-and-connect as `vb start`. Rationale: Electron becomes one client among equals (the design's core claim); one contract, one code path.

#### 37. `sandbox/test/cli.test.ts` (Create)

* **Type / Scope**: CLI integration tests (no VM where avoidable).
* **Proposed Changes**: `vb ls` on empty/populated state dirs, refusal contracts (base mismatch exit code, nested-workspace rejection), `create`/`rm` directory effects with sentinel host workspace, `ssh` ProxyCommand string generation. Rationale: the CLI surface is user-and-agent-facing; refusals must be stable.

#### 38. `sandbox/README.md`, `sandbox/docs/CONFIG.md`, `sandbox/docs/vb-cli.md` (Modify/Create)

* **Type / Scope**: Documentation.
* **Proposed Changes**: Document the multi-VM model, state dir layout, socket trust model (same-uid), `vb` usage with SSH `ProxyCommand` recipes, stop-grace semantics and what-is-lost at each stage, the no-UDP/ICMP constraint, and the pinned Node LTS requirement. Rationale: the security posture changes and the verb semantics must be written down, not implied.

### Verification Plan

* **Compilation/Build**: `npm run build` (`tsc -p .` + `copy-renderer.js`) must pass at every stage; P1 additionally proves `git mv` purity (rename-only diff in the first commit).
* **Unit Tests**: `npm test` umbrella (P0): `test:unit` (guest-profile, golden-args, **boundary test**, state machine, registry, reconcile), `test:egress`, `test:share`, `test:config` (fail-closed loader cases: malformed JSON, unknown keys, `policy: none` semantics).
* **Static Analysis & Linting**: the `electron`-import boundary test is the lint for the architectural invariant; no new linter introduced (repo has no ESLint config; match existing style).
* **Test Coverage Requirement**: the state machine, verb × file matrix, and registry atomicity get exhaustive unit coverage (every state transition and every verb × file cell asserted); no global percentage gate.
* **E2E/Integration**: `test:boot` and `test:boot:strict` (updated for strict-only, no SLIRP cases); `test:boot:strict:portable` per platform; `test:worker.integration`; the 4-VM isolation acceptance test (`test:multi-vm-isolation`, Linux/KVM); manual CUJ checklist (all six CUJs from this document) per stage that changes user-visible behavior.
* **Measured, not gated**: cloud-init boot-time impact on HVF/KVM; 4-VM boot timings logged against the recorded baselines (0.9 s / 3.4 s / 28.5 s / 34.5–59.4 s).

---

*Drafted with EGM*
