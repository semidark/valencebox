# Engine Decoupling and Multi-VM Support

* **Author:** Nico Thomaier
* **Status:** Draft
* **Date:** 2026-12-15

## Overview

ValenceBox today is an Electron app that runs exactly one QEMU virtual machine. The VM's entire lifecycle — starting QEMU, the mux tunnel, the egress proxy, the WebDAV share, shutdown — lives inside the Electron main process. This design splits the engine out of Electron into an Electron-free core, and lets one host run several named VMs at the same time.

After the change, every running VM is owned by its own detached engine process (a "worker"). The Electron app and a new `vb` command-line tool are both plain clients that talk to workers over per-VM Unix sockets. A VM is a directory under the state dir (`~/.local/share/valencebox/vms/` on Linux): enumerating the directory lists the VMs, deleting the directory removes the VM, and there is no central registry file that can drift from reality. Sandboxes outlive the window they were opened from, several isolated environments run on one laptop, and AI agents can drive the full lifecycle from scripts.

The user-visible persistence contract is: **VMs survive closing the UI; nothing survives the worker that owns the VM dying.** A worker crash stops its own VM and nothing else, via the guest-side tunnel-loss contract; a wedged guest that ignores that contract is a bounded RAM leak until reconcile next touches the VM dir — best-effort resource hygiene, not a hard kill.

The concept was produced through a seven-lens brainstorm review against the code on `refactor/engine-decoupling`, followed by an author interview that resolved all nine open decisions. The full review record and decision ledger live in `concepts_brief.md`; this document is the design built on top of it.

## The Problem

Four problems drive this work:

1. **The engine dies with the UI.** In strict mode the guest has no network card: its only paths to the outside world — the egress proxy, the WebDAV share, workspace sync — are host processes living inside the Electron main process. Closing the Electron window tears down the host process that owns the egress proxy, share, and sync — the guest loses its only paths out, and QEMU is torn down with the app. There is no way to start a long-running sandbox and walk away.

2. **One VM, and even that one is not safe from itself.** There is no single-instance lock: a second app instance's QEMU dies at startup with `Failed to get "write" lock` on the shared `root.qcow2` (reproduced in the spike, RESULTS-linux L3) — a live hazard today. There is no per-VM disk isolation (no overlays), no stable per-VM runtime directories (socket paths live in a random `mkdtemp` per boot, so nothing external can reconnect), and no way to run a second VM at all.

3. **No scripted interface.** The product's target users are the author and the AI agents that drive ValenceBox. Today every operation requires the GUI; there is no CLI to create, start, stop, attach to, or delete a sandbox.

4. **The security model has a bypass and the defaults are hostile.** The legacy SLIRP network path is an uncontained route around `EgressProxy`, and it ships as a fallback on macOS and Windows that emits only a console warning — violating the project's own rule that no path may bypass the proxy. The defaults break as soon as a second VM exists: both VMs share the default workspace directory (two unison processes on one tree), the default SSH forward port 2222 collides (silently in strict mode), one MITM CA directory and one proxy log are shared across VMs, nothing checks host memory or disk before boot, and a typo'd config file is swallowed and boots with open egress and no error.

**Proposed solution:** an Electron-free engine core shared by all clients; one detached worker process per running VM owning that VM's QEMU child, mux tunnel, egress proxy, share, and sync; a directory-as-truth registry; per-VM Unix sockets (mux-framed, versioned) as the only client interface; strict-only networking with the legacy path deleted; content-addressed read-only base images with `qemu-img` overlays; cloud-init provisioning; and a `vb` CLI covering the full lifecycle.

## Goals

* **Electron-free engine core.** No file under the core engine path imports `electron`, enforced by an automated boundary test. One implementation of engine behavior and security policy (network mode, proxy config, config loading, fw_cfg payloads) is shared by workers, the CLI, and Electron with no duplication.
* **Multiple named VMs running simultaneously**, each with its own: detached worker process, qcow2 overlay over a content-addressed read-only base, workspace directory, egress proxy, Unix-socket endpoints, log files, and runtime directory.
* **VMs outlive the UI.** Closing Electron (or every `vb` client) leaves VMs running. A worker crash stops only its own VM, with the stop reason recorded.
* **A durable client contract.** Per-VM Unix sockets reuse the existing mux framing and carry a `PROTOCOL_VERSION` / build-version handshake; the on-disk layout is `schemaVersion`'d. These two contracts — not JS internals — are the stable seam for a future Rust or Go rewrite of the worker and CLI.
* **`vb` CLI covering the full lifecycle:** `ls`, `create`, `start`, `stop`, `attach`, `ssh`, `logs`, `rebuild`, `rm`, `doctor`, with a configurable stop grace (default 120 s).
* **Strict-only networking on all three platforms.** Legacy SLIRP, the `main.ts` platform gate, `VALENCEBOX_FORCE_STRICT`, `10.0.2.2` paths, and `0.0.0.0` proxy binds are deleted. Each VM's effective egress policy — `allowlist(N)`, `denylist(M)`, `OPEN (policy none)`, or `OPEN (allowAll)` — is visible in `vb ls` and the UI, derived from the resolved policy so the display never claims more filtering than the proxy enforces.
* **Host arbitration that makes N VMs safe:** workspace uniqueness enforced on canonical, non-nested paths; the host `workspaceDir` is never deleted by any verb; no host TCP port pool in strict mode (Unix-socket inversion over the mux forward); one shared host MITM CA with a written rationale; a free-disk check before boot; a warning when committed VM memory exceeds host RAM.
* **Per-VM observability:** per-VM log attribution and per-VM log files (including a per-VM proxy log), a pidfile plus last-exit-reason per VM, and reconciliation of the VM directory against live processes on every client touch. An **operation id** (generated per `vb`/UI action) is threaded CLI→engine→log line so one action's trail is greppable. Worker self-stats (RSS, fd count, open streams) surface as a periodic log line and a `vm.get` field, making the overcommit warning actionable — with the source's caveat that the counters are not a complete resource-accounting guarantee.
* **Falsifiable multi-VM acceptance — the v1 success criterion:** a test that runs 4 simultaneous VMs on the Linux/KVM dev machine and asserts disk, egress, and socket/port isolation between them, including survival of a worker-crash reap of one VM. This test passing is the feature's measurable success criterion (item 34); capacity/performance criteria stay deferred to the pressure phase.

## Non-Goals

* **No central control daemon or global JSON-RPC broker in v1.** Per-VM workers plus directory-as-truth cover every v1 requirement; a host-wide broker is re-opened only if a concrete need appears.
* **No remote or network-reachable workers**, and no authentication beyond same-uid Unix socket permissions.
* **No outbound UDP or ICMP from guests.** This is a deliberate strict-sandbox constraint: local DNS works via Fake-DNS, HTTP/3 falls back to HTTP/2 over TCP; `ping`, WireGuard, and game servers are out of scope.
* **No Windows packaging or Authenticode signing.** Smart App Control blocks unsigned self-built QEMU **on launch** for end users (spike F9) — a win32 release needs Authenticode signing of the whole staged `resources/qemu/win32/` tree or a documented SAC-off requirement; that release work is out of scope here. No `build-guest.sh` on Windows. The strict tunnel itself is already verified on win32.
* **No performance budgets yet.** Boot-time, memory-floor, and keystroke-latency SLAs are deferred to a later pressure phase; measured single-VM baselines exist (0.9 s HVF, 3.4 s KVM, 28.5 s TCG, 34.5–59.4 s WHPX — all on the 512 MB/1 vCPU test fixture, not the 4096 MB/2 vCPU app default; production-sized baselines are re-measured in the pressure phase).
* **No snapshots or checkpoints.** Coordinated RAM+disk restore stays a separate future design; `rebuild` must not imply `revert`. No overlay compaction, and no migration of pre-existing dirty images (clean pre-1.0 state reset).
* **No terminal fan-out with input arbitration.** Single-attach for v1; read-only shadow viewing is deferred to P4 (author decision 2026-12-16).
* **No fleet UI, web UI, CI productization, standalone installer pipeline, or immediate Rust/Go rewrite.**
* **No live egress policy reload on running VMs.** Config changes apply to new VMs; a reported config generation makes drift visible.
* **No replacement of the WebDAV+unison workspace bridge.** Its risks are in scope only insofar as `stop` and `rebuild` must not lose data.

## Open Questions

* **Cloud-init seed delivery mechanism**: attach a small read-only vfat image labeled `CIDATA` as a second virtio disk, or pass `ds=nocloud;` with a seedfrom on the kernel cmdline. Both are standard NoCloud; item 26a owns the measurement and the decision, and items 22/27/29 are gated on it. — **Resolved (P2 start)**: vfat `CIDATA` virtio-blk index 2; the seedfrom URL is infeasible under strict-only (no boot network). See the decision record under item 26a.
* **Boot-time cost of cloud-init in the guest image**: must be measured when it is added (acceptance: HVF/KVM boots stay within 3× of the recorded fixture baselines; the multiple is stated so the criterion is testable).
* **Balloon floor default** — resolved (author, 2026-12-16): the floor becomes a `HostConfig` key (`balloonFloorMb`), configurable, default **512 MB** (replacing today's 2048 MB `balloonMinMb` floor that makes dynamic reclamation impossible as written). The cooperative-balloon tuning that makes the overcommit warning honest stays deferred to the pressure phase.

## Critical User Journeys (CUJs)

### CUJ 1: Headless sandbox from the CLI

* **Given**: no ValenceBox process running; `vb create web --workspace ~/proj` has created a VM.
* **When**: the user runs `vb start web` from a shell, then closes the terminal.
* **Then**: the worker process is detached and keeps running; `vb ls` from any later shell shows `web` as `running` with its egress policy on one line; the guest keeps egress and workspace sync working with no UI attached.

### CUJ 2: Attach and SSH from anywhere

* **Given**: VM `web` is running (started by CLI or Electron).
* **When**: the user runs `vb attach web` or `vb ssh web`.
* **Then**: serial console / SSH session connects over the VM's Unix sockets (`ProxyCommand='vb __sshbridge web ssh'`, which bridges stdio to `ssh.sock` — `nc -U` is absent on Windows and not default on macOS); no host TCP port was allocated for this VM; a second concurrent attach is refused with a clear "already attached" error in v1.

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
* **Then**: only `web` is affected: the guest's mux daemon detects host-side loss (write failure / missed PONG) and powers the guest off after its grace window (the power-off action is added in P2; today the daemon exits and systemd restarts it); the next `vb ls` reconciles and shows `web` as `stopped(reason: worker-crash)` after reaping any orphaned QEMU; `api` keeps running untouched.

### CUJ 6: Electron as just another client

* **Given**: VM `web` was started via `vb start web`.
* **When**: the user opens the Electron app.
* **Then**: the app lists `web` as running and controls it over the same per-VM socket a CLI uses (no in-process engine path); closing the Electron window leaves `web` running.

## Technical Plan (Architecture)

*Convention: the Technical Plan and Detailed Implementation Plan describe the **target state**; present tense below means "once this design lands". Where behavior differs today, the sentence says so explicitly.*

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

* **The socket bind is the lock — with an authoritative lockfile.** The worker binds `$XDG_RUNTIME_DIR/valencebox/<id>/worker.sock` as its first act; `EADDRINUSE` plus a liveness ping means "already running". A crashed worker leaves the socket file behind, so the bind alone is not the authority: the authoritative lock is an `O_EXCL` lockfile (pid + boot generation) in the runtime dir. After a failed liveness ping, verify the peer pid/nonce from the lockfile before unlinking a stale socket, and re-verify after bind (bind → connect → compare nonce → back off on mismatch). This is the per-VM operation lock that prevents two `vb start web` races booting two QEMU processes on one overlay. No `flock` (which does not exist on Windows).
  * **Implementation amendment (2026-12-17, P2 landed).** The lock landed as: the `worker.sock` bind is the lock (the atomic `EADDRINUSE` is the mutual-exclusion point) and the pidfile (written tmp+rename) plus a liveness ping is the authoritative liveness check — a dead pid permits unlink-and-rebind. The separate `O_EXCL` lockfile and the post-bind nonce re-verify were not built: the bind already serializes start-vs-start races, and the omitted re-verify leaves only the narrow pid-recycling window (a dead worker's pid reused by an unrelated process between the liveness ping and the bind). Accepted for v1 as a simplification; the residual race is named here so a future hardening pass can add the nonce re-verify if pid pressure makes it real.
* **Per-VM event-loop isolation.** The repo's own measurements show one synchronous host call can starve the mux tunnel for ~10 s; with a worker per VM, no VM's tail latency couples to another VM's busiest moment. Cost, priced in P2: each idle worker holds its own V8 heap and event loop (RSS measured on the fixture during P2; the measured number gates the multi-VM default guidance) — the isolation is bought, not free.
* **Blast radius.** Worker death stops exactly one VM. v1 does not adopt live VMs across worker restarts (deferred to v2 behind the insurance items below).
* **Runtime.** Workers run under pinned system Node LTS (no `ELECTRON_RUN_AS_NODE`, no single-file JS packaging project). The pin is **Node 24 LTS** — the version every verified spike leg ran — named in `engines` with `engine-strict=true` (advisory `engines` alone is not enforcement) and in CI. The Node 26 + npm 11 electron-install break is documented in the spike RESULTS (F4/F-M3) but not in `package.json`/README/CI; this pin moves it there. The worker runtime pin and the electron-install pin are stated separately: the worker needs any pinned Node LTS; the electron install specifically breaks on Node 26.

**Crash cleanup without an init system.** Two cross-platform mechanisms replace cgroup-kill guarantees:

1. **Reconcile (reap-shaped), triggered by client activity.** There is no daemon start, so "startup" has no referent: the reconcile pass runs **when any client touches a VM dir** (`vb ls`/`vb start`/Electron enumeration) and on `vb doctor`. Each VM records a pidfile and an identity nonce in its runtime dir; the nonce travels to QEMU in a way that is readable back but is not a secret in `ps` (argv is world-readable — the nonce is therefore carried in the pidfile/lockfile and matched against the process's open handle on the VM's `worker.sock`/overlay, not in argv). The pass enumerates live QEMU processes per OS (`/proc/*/cmdline` + `/proc/*/fd` on Linux, `ps -eww -o args=` plus `lsof` on macOS, a Toolhelp32 process snapshot on Windows) and matches them against VM dirs by nonce; a QEMU with no live worker is reaped (v1 action: kill) and the VM marked `stopped(reason: worker-crash)` or `orphaned→reaped`. Guards: reconcile **skips** any VM whose `worker.sock` bind is live (a starting VM is never reaped), requires the boot-generation marker before reaping, and before any kill verifies same-uid, the staged-QEMU path, and a nonce that matches a currently *unowned* VM dir. A live QEMU that matches no VM dir at all (hand-deleted dir) is reported as `foreign-qemu` and never killed silently. The enumeration code is adopt-shaped: in v2 the action column changes from kill to adopt, and a boot-generation marker in the VM dir tells adoptable VMs from legacy ones.
   * **Implementation amendment (2026-12-17, P2 landed).** Per-OS QEMU enumeration landed on all three platforms but via different named mechanisms than the design listed: Linux uses `/proc/*/cmdline` (uid from `stat`), macOS uses `ps -eww -o pid=,uid=,args=` with the uid taken from the same row (no `lsof` round-trip — the VM dir path is matched from the args, so the extra `lsof` handle lookup the design named is unnecessary), and Windows uses PowerShell `Get-CimInstance Win32_Process -Filter "Name LIKE 'qemu-system-%'"` rather than a native Toolhelp32 snapshot. The enumeration is functionally equivalent (each yields pid + uid + full cmdline). **Identity matcher differs from the design:** rather than matching a nonce against the process's open handle on `worker.sock`/overlay, reconcile matches a QEMU to a VM dir by the VM's content-addressed dir path appearing in the process argv (the overlay/root path QEMU was spawned with). The nonce is still written to the pidfile and the boot-generation marker, but it is **not** the reconcile matcher; argv is world-readable, so the design's "nonce not in argv" concern is sidestepped by keying on the dir path instead. Reap-before-kill guards (skip live worker.sock/pidfile, require the boot-generation marker, verify same-uid and the staged-QEMU path, never silently kill `foreign-qemu`) are enforced on all platforms.
2. **Guest-side tunnel-loss contract.** Today the guest's mux daemon notices host-side loss only as a write failure on its own PING reply and then exits into `Restart=always`; it ignores `MT_PONG` and keeps no missed-PING timer. P2 adds the missing detector: a missed-PONG deadline inside the existing `poll(timeout=100)` loop, and the power-off action itself (`/usr/sbin/poweroff` or `reboot(2)`) — net-new code in a zero-crate binary that must be reconciled with its own restart policy. The action is a parameter delivered via fw_cfg/cmdline (v1: `poweroff`; v2: `wait-for-reconnect`), so the same detection serves both versions. First checkpoint: measure whether the guest observes host-*client* disappearance at all (the chardev is `server=on,wait=off`; POLLHUP on client loss is unverified). Honest limit: this is resource hygiene, not a security boundary — a wedged guest ignoring the contract is a RAM leak, not an escape.
3. **Unclean host shutdown (reboot / power loss).** The guest never runs its flush, no `last-exit` reason is written, and the overlay is left dirty. Reconcile records reason `host-shutdown` when the boot-generation marker shows a boot with no recorded exit, or `unknown` when even that is missing; `vb doctor` runs `qemu-img check` on the overlay and reports the repair action, and `vb start` refuses until `doctor --repair` succeeds or the user passes the override flag.

**Version handshake.** Every client connection sends `PROTOCOL_VERSION` + client build version; the worker replies with its own; a mismatch is a hard error. Because a mismatched worker cannot be stopped through an interface that refuses it, the worker answers a minimal pre-handshake `stop` (and the error message names the worker pid as the manual fallback). There is no `restart` verb: `stop` then `start`. This solves the worker-outlives-the-bundle problem — an old worker must not sit behind a new client silently.

### State dir: a VM is a directory

Directory-as-truth: no mutable global registry file. No *authoritative* runtime state is stored — state is derived at read time from process liveness and socket reachability; `state/last-exit` and the worker's mux-HELLO observation are audit hints that reconcile may overwrite.

```text
~/.local/share/valencebox/            # state dir (XDG_DATA_HOME-respecting)
├── bases/
│   └── <sha256>/                     # content-addressed read-only base images
│       ├── root.qcow2
│       └── base-manifest.json        # digest, version, emitted by build-guest.sh
├── mitm-ca/                          # shared host CA (single trust domain); key at 0600
└── vms/
    └── <id>/                         # 0700; id validated: [a-z0-9._-]{1,32}, no `.`/`..`/separators
        ├── meta.json                 # immutable identity, schemaVersion'd:
        │                             # name, created, base hash, VmSpec, workspace path
        ├── overlay.qcow2             # backing file → bases/<hash>/root.qcow2 (relative)
        ├── workspace.qcow2           # /dev/vdb workspace disk (sparse-preserving copy)
        ├── seed.img                  # cloud-init NoCloud seed (regenerated on rebuild)
        ├── proxy.token               # per-VM egress/share tokens (0600)
        ├── logs/                     # per-VM worker.log + proxy.log
        ├── boot-generation           # transport/generation marker (v2 adoption insurance)
        └── state/last-exit           # last stop reason + exit code

$XDG_RUNTIME_DIR/valencebox/<id>/     # 0700, short paths (sun_path 104-byte limit on macOS, 108 on Linux)
├── worker.sock                       # control socket (bind = per-VM lock)
├── ssh.sock                          # per-forward Unix sockets (socket inversion)
└── worker.pid                        # pidfile + identity nonce
```

`vb ls` enumerates `vms/`, reads each `meta.json`, probes `worker.sock`, and derives state — it never writes authoritative runtime state, so nothing can drift after a crash. `vm.create` publishes atomically (write into tmp, rename). Whatever mutable fields remain use atomic writes (tmp + rename + fsync). VM ids are validated at create (`[a-z0-9._-]{1,32}`, rejecting `.`/`..`/separators) because the id is a path component and part of the socket path; the longest legal id must fit the `sun_path` budget above. `vb doctor` runs the same reconcile path as any client.

The contract above is POSIX-shaped; per-platform realization is explicit:

| Platform | State dir | Runtime dir | Control socket | Peer credentials |
| --- | --- | --- | --- | --- |
| Linux | `$XDG_DATA_HOME/valencebox` | `$XDG_RUNTIME_DIR/valencebox` | `AF_UNIX` | `SO_PEERCRED` |
| macOS | `~/.local/share/valencebox` | per-uid dir under `$TMPDIR` fallback (`$XDG_RUNTIME_DIR` is not a macOS convention; resolved in code) | `AF_UNIX` (104-byte `sun_path` budget) | `LOCAL_PEERCRED` |
| Windows | `%LOCALAPPDATA%\valencebox` | `%LOCALAPPDATA%\valencebox\run` | `AF_UNIX` (Win10 1803+) — **unverified for this use; P2 verification gate**, fallback is loopback-TCP with token auth | none — same-uid directory ACLs are the boundary in v1 |

### VM state machine

State is **derived at read time** from: worker pid liveness, QEMU pid liveness (nonce-matched), socket reachability, and the recorded last-exit file. `starting` and `stopping` are not observable from client probes alone — they are reported by the worker via the `vm.get` RPC (HELLO-observed and stop-in-progress are worker-side facts). The enum:

| State | Meaning | Derived from |
| --- | --- | --- |
| `starting` | worker up, booting QEMU; cancellable; 60 s+ under TCG is a real state | worker alive, no mux HELLO yet |
| `running` | guest up, tunnel established | worker alive + QEMU alive + mux HELLO recorded |
| `stopping` | QMP powerdown sent, inside stop-grace window | worker alive, stop in progress |
| `stopped` | no live processes; reason recorded: `user-stop`, `grace-timeout`, `worker-crash`, `reaped` | no worker, no nonce-matched QEMU |
| `orphaned` | QEMU alive with VM's nonce, no worker (transient; reconcile reaps it in v1) | QEMU found, worker dead |
| `failed` | boot could not complete; subtypes: `boot-timeout`, `qemu-exit(code)`, `config-error` | recorded failure + no live processes |

Clients observe transitions by polling `vm.get` per enumerated VM (at ≤5 VMs, polling is indistinguishable from an event bus; `events.subscribe` stays out of v1; enumeration itself is client-side via `core/registry`, not an RPC). The old `SandboxStatus` enum's dead v86-era phases (`restore`, `hydrating`) and the stubbed `saveSnapshot` are deleted during extraction — the new contract inherits no dead surface.

### Verb semantics: the verb × file matrix

Hard invariant: **the host `workspaceDir` is never deleted by any verb** (it is usually a real repo/worktree; temp workspaces are test fixtures only).

| Verb | root overlay | workspace disk | host workspaceDir | seed.img | runtime dir | meta.json | logs | boot-generation | state/last-exit |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| `create` | create overlay from content-addressed base (`qemu-img create -f qcow2 -F qcow2 -b`) | create sized, unformatted (guest formats on first boot) | referenced only, never written | create from user-data | — | create (atomic) | dir created | create | — |
| `start` | open rw (base read-only) | open rw | sync starts | attach read-only | bind sockets, write pidfile+nonce | read | append | read | read |
| `stop` | flush + close after grace | flush + close | final unison flush; **never deleted** | detached | sockets/pidfile removed | read | append | read | update (reason) |
| `attach` / `ssh` / `logs` | none | none | none | none | connect streams | read | read | read | read |
| `rebuild` | delete + recreate from current base | delete + recreate, repopulate via unison from host dir | **read only; never deleted** | replace with regenerated seed (new `instance-id`) | cleared | instance/generation updated | append | bump | update (reason) |
| `rm` | delete VM dir | delete VM dir | **never deleted** | delete VM dir | delete VM dir | delete | delete VM dir | delete | delete |
| `doctor` | read (+ `qemu-img check`) | read (+ `qemu-img check`) | read | read | probe + clean stale sockets/pidfiles | read | read | read | read |

The single writer of each stored field: `boot-generation` is written only by `start` (worker) and `rebuild` (registry); `state/last-exit` only by the worker's exit path and by reconcile.

`stop` is a data-loss-sensitive verb and gets an explicit sequence: QMP powerdown → guest systemd shutdown runs the final unison push → worker waits up to the per-VM stop grace (default 120 s, configurable per VM/host) → kill and record `stopped(reason: grace-timeout)`. What can be lost at each stage is documented in the CLI and UI. `rebuild` destroys more than `stop` preserves, so it is gated the same way: `rebuild` on a running VM refuses without `--force`; with `--force` it runs the same shutdown flush as `stop` before deleting the workspace disk, requires confirmation (with a non-interactive `--yes` for agents), and states what is lost. On a grace-timeout kill the host-dir consistency guarantee is defined and surfaced in the `vb stop`/`vb rebuild` output ("final flush did not complete; host dir may lack the last guest edits"). `reset` is renamed `rebuild` because deleting only the root overlay while `/workspace` survives is neither a rebuild nor a wipe — rebuild recreates both guest-side stores and re-runs provisioning, with the host directory as the surviving source of truth.

Per-VM operation locking (the socket-bind lock plus the `O_EXCL` lockfile authority above) covers the races: start-vs-start, start-vs-rebuild, rebuild/destroy-during-boot. Transitions are idempotent (`stop` on a stopped VM is a no-op with exit 0).

### Disk model

* **Bases are content-addressed in the state dir.** `build-guest.sh` gains a build-pipeline deliverable: emit `base-manifest.json` (version + digest over root.qcow2 + kernel + initramfs — named to avoid colliding with the QEMU build's `MANIFEST.json`). At first boot after install/update, base images are copied from the app bundle into `bases/<sha256>/` atomically (copy to temp + rename + existence check); the dev base source is `sandbox/images/`. The digest is an **integrity** check, not authenticity — no signing in v1. Overlays reference the base with **relative backing paths**, so app updates or bundle moves no longer orphan overlays (relative-path resolution against the pinned QEMU 11.1.4 is a P2 verification checkpoint). **Hard rule: base images contain no credentials** — the bundled SSH debug keypair must not be baked into a shared base; users and keys are provisioned per VM via cloud-init `user-data`, and the private key lives only host-side at `0600`.
* **Refuse, don't warn, on mismatch.** Boot compares the overlay's recorded base hash against the current bundle's manifest digest and **refuses** on mismatch (override flag required). The digest check is cached per base dir (verified once per base, not a 25 GiB rehash per boot). A rewritten base under an old overlay returns wrong bytes silently; a warning is not a mitigation. The read-only primitive is the per-node **`-blockdev` driver with `node read-only=on`** — this requires migrating the block arguments from `-drive` to `-blockdev` (P2, golden tests updated in item 18); the global `-readonly` flag is rejected because it would also make the overlay and workspace disks read-only. Note qcow2 *backing files* are already never written by QEMU — the hazard this guards is a rewritten base file, and the defense is the refuse-on-mismatch check above. **Not** `snapshot=on`, which would throw away all guest writes and defeat persistent VMs.
* **`qemu-img` for overlay creation**, not QMP `blockdev-create`: PR #8 already builds, stages, hashes into `MANIFEST.json`, and bundles `qemu-img` on all three platforms. `vb create` materializes the overlay immediately (`qemu-img create -f qcow2 -F qcow2 -b ...`), and `qemu-img info`/`convert` come for free. A runtime resolver locates the staged binary (never `$PATH`).
* **Clean slate.** No migration of pre-existing dirty `root.qcow2` images: base images were rebuilt clean on 2026-12-13 and there are no external users; this is a declared pre-1.0 state reset.
* **Overlay growth.** qcow2 overlays never shrink; `rebuild` is the reclaim path (cloud-init re-runs on the fresh overlay), compaction (`qemu-img convert`) is deferred.

### Networking: strict-only, socket-first

Legacy SLIRP is deleted entirely: the `main.ts` platform gate, `VALENCEBOX_FORCE_STRICT`, `10.0.2.2` paths, `0.0.0.0` proxy binds, and the SLIRP netdev arguments. The strict stack (mux tunnel, Fake-DNS `198.18.0.0/15`, `iptables -t nat OUTPUT REDIRECT` into the tproxy relay) is now the only path, verified on all three platforms by the portability spike (PR #9). Open TCP egress remains available as `policy: none` through `EgressProxy`. Accepted constraint: no outbound UDP/ICMP.

Per VM:

* **Egress proxy is per-VM** and binds `127.0.0.1` only (the guest reaches it via its local mux relay at `127.0.0.1:3128`); per-VM auth tokens. A compromised guest cannot reach another VM's proxy or share.
* **No host TCP forwarding pool.** Port forwards become **Unix sockets bridged over the mux forward** (socket inversion): `ssh.sock` in the VM's runtime dir, bridged by `vb` itself (`ProxyCommand='vb __sshbridge <id> ssh'` — `nc -U` is absent on Windows and not default on macOS, so the bridge is implemented in `vb`, not delegated to a system tool). In strict mode the worker binds no *forwarding* TCP listener; the per-VM proxy/share loopback `127.0.0.1` listeners remain (a debug surface, token-authenticated), and on Windows the QEMU chardev transports are loopback TCP (named-pipe chardev bug), so `getRandomFreePort()` is still required there for QMP/serial/pty/mux. Guest bytes have exactly one canonical path per direction: guest → mux tunnel → host injection into `EgressProxy` via `injectConnection` (proxy-aware clients) or `injectTransparentConnection` (tproxy/Fake-DNS for non-proxy-aware clients); there is no second route. This removes the default-2222 collision class and `known_hosts` port churn; the `getRandomFreePort()` TOCTOU shrinks to the remaining loopback chardev binds.
* **Egress policy is the visible property.** With one network mode there is no containment-level enum; `vb ls` and the UI show each VM's effective resolved policy: `allowlist(N)`, `denylist(M)`, `OPEN (policy none)`, or an explicit `OPEN (allowAll)` marker — never a display that claims more filtering than the proxy enforces.
* **One shared host MITM CA** (single trust domain per host, rationale documented in the security section), one per-VM proxy log (the shared `proxy.log` interleaved audit lines and is deleted).

### Host arbitration

A thin arbitration layer runs in the starting worker (plus checks in `vb create`/`vb start` before spawn):

* **Workspace uniqueness** on canonical paths (symlinks, `~`, case-insensitive APFS resolved), rejecting *nested* workspaces (`~/proj` and `~/proj/sub`), and rejecting the old default `userData/workspace` shared fallback — each VM gets its own default workspace under the state dir unless the user names one. The check runs **under the per-VM lock** (no TOCTOU between check and spawn) and the `WORKSPACE_DIR` env fallback is removed: `meta.json`'s `VmSpec.workspaceDir` is authoritative, so an inherited spawn environment cannot silently point a VM at a different host dir.
* **Free-disk check** before boot: refuse when free host disk is below a named floor (10 GiB) plus a per-VM growth reserve derived from the overlay's *actual* size via `qemu-img info` — virtual sizes are not checked because sparse images would refuse boot on almost every laptop. The check uses `statvfs` behind the `Paths` platform abstraction; refusal is exit code 3 with the numbers in the message.
* **Memory overcommit accepted**: start succeeds with a warning when committed VM memory exceeds host RAM, where *committed* = Σ(`memMb`) − the balloon floor per VM, read via `sysinfo` (Linux) / `host_statistics64` (macOS) / GlobalMemoryStatusEx (Windows) behind the same abstraction. Ballooning stays cooperative (no enforced caps — the acknowledged cost of no init-system integration). The balloon floor is a `HostConfig` key, `balloonFloorMb`, default **512 MB**.

### Config: VmSpec and HostConfig

Two versioned, serializable objects replace today's split policy between `main.ts` and `config.ts`:

* **`HostConfig`** (versioned): accel, default memory/SMP, stop-grace default, `balloonFloorMb` (default 512), base-image dir, MITM CA dir, global egress defaults. Its file location is defined once Electron is out of the loop: resolved via `Paths.configDir()` with precedence `--config` flag > `VALENCEBOX_CONFIG` env > `<state-dir>/sandbox.config.json`; the Electron user-data location (`~/.config/ValenceBox/`) remains a compatibility fallback read only by the Electron shell. Loaded fail-closed (parse error = abort, not `{}` = open egress).
* **`VmSpec`** (versioned): per-VM resolved config — base hash, memMb, smp, workspaceDir, egress policy + **secret references** (`fromEnv`/`fromFile`, resolved at boot exactly as today; resolved secret values are never persisted to `meta.json`), forwarded guest ports, cloud-init user-data, stop grace. Resolved at create/start time, stored in `meta.json`, and reported with a config generation so drift between running VMs and host config is visible. Strict-only deletes the remaining config knobs explicitly: `egress.listenPort` and `listenHost` are dropped (per-VM sockets make them meaningless), `egress.enforce` is deleted (strict is the only mode), `protocol: "udp"` port forwards become a config error at load (already fail-closed), and `policy: "denylist"` stays supported.

### Guest image changes

* **cloud-init `NoCloud`** replaces any custom `provision.sh`: users and AI agents write standard `#cloud-config` YAML or `#!` scripts in `user-data`; `instance-id` natively separates normal reboots from `vb rebuild`. All other cloud/network datasources are disabled so `-nic none` never stalls cloud-init. Seed delivery mechanism and boot-time impact are decided by item 26a (open question above).
* **Shutdown sync-flush unit**: a systemd shutdown hook that runs the final unison push before poweroff, backing the stop-grace contract.
* **Tunnel-loss action parameterized** (fw_cfg/cmdline): v1 value `poweroff` after grace. Today `guest-mux` detects host-side loss only as a write failure and exits into `Restart=always`; P2 adds the missed-PONG deadline and the power-off action inside the daemon (item 30).

### Client contract and repo boundary

* `core/client.ts` implements the per-VM socket protocol once; Electron IPC and `vb` are both thin over it. Electron talks to workers over the same sockets as the CLI — **no in-process engine fallback path beside it** (one contract, one code path).
* The wire protocol reuses the existing mux framing (`MuxChannel.attachSocket()`: framed, credit-flow-controlled, half-close, reset, already tested) rather than a new raw handshake. **Roles:** the worker is the mux *host* (owns PING/PONG and the 30 s idle-drop); the client connects in the guest role, and control streams are exempt from the idle drop (a CLI client may sit open and idle). RPC frames carry a request id for request/response correlation; `OPEN` targets are namespaced `rpc`, `attach`, `fwd:<guest-port>`. v1 RPC surface stays small: `vm.hello` (version check — named to avoid colliding with mux `MT_HELLO`), `vm.get`, `vm.start`, `vm.stop`, plus streams for `attach` (serial PTY) and forwarded guest ports. Registry verbs (`create`, `ls`, `rm`, `doctor`) are library operations on the state dir, not RPCs; `rebuild` is client-side orchestration (registry re-materializes files around a `vm.stop`/start), not an RPC.
* The **durable boundary** for a future Rust/Go rewrite is exactly two contracts: the on-disk layout (`schemaVersion`'d) and the per-VM socket wire contract (`PROTOCOL_VERSION`'d). JS library internals are explicitly not part of the contract. `guest-mux` is already static zero-crate Rust, giving protocol parity if Rust is chosen.
* Single package, no monorepo: the boundary is the automated `electron`-import test; P1 begins with a `git mv` commit **plus mechanical import-path rewrites** (see item 8 — a rename-only commit does not compile). The `asset-paths.ts` `__dirname`/`isDev` logic must be reworked during the move (it resolves bundle paths relative to the Electron main file; the core resolves via the injected `Paths` instead).

## Alternatives Considered

### Alternative A: libvirt/virsh or Ubuntu Multipass instead of a bespoke engine

* **Pros**: mature supervision, battle-tested device/network plumbing, no custom engine code to maintain; Multipass gives a one-command VM on any host.
* **Cons**: ValenceBox bundles QEMU + firmware + guest images so nothing requires **root or a system-managed VM stack** — libvirt and Multipass both assume one. (The workers do require a pinned system Node LTS — a runtime dependency, not a root-owned VM service; the distinction is what survives this rejection.) The strict-mode design (mux tunnel as the only guest↔host path, fw_cfg-delivered tokens, MITM CA injection) does not fit libvirt's abstraction; Firecracker/cloud-hypervisor lack the needed qcow2 + virtio-serial shape.
* **Reason for Rejection**: Rejected during brainstorm review: the containment model is the product, and none of the off-the-shelf managers can express "no NIC at all, everything over a framed virtio-serial tunnel." This rejection is recorded here deliberately because it is the first question any reviewer will ask.

### Alternative B: OS init-system supervision (systemd user scopes, launchd LaunchAgents)

* **Pros**: on-demand start, no hand-rolled lock, `RuntimeMaxSec` for idle exit, `MemoryMax` for admission, cgroup kill guarantees no orphaned QEMU, journald logging — four custom mechanisms replaced by platform features.
* **Cons**: three platforms, three different mechanisms with different semantics (no systemd on macOS/Windows); behavior would diverge per OS; Windows has no equivalent at all.
* **Reason for Rejection**: Rejected by author: full cross-OS parity is required — supervision must be one mechanism that behaves identically on Linux, macOS, and Windows. The replacement (socket-bind lock with lockfile authority, client-triggered reconcile with pidfile + identity nonce, guest tunnel-loss contract) and its acknowledged costs (no enforced memory caps, self-managed log files, and **no idle reclamation**: a v1 worker lives as long as its VM and there is no `RuntimeMaxSec` equivalent — an unattended running VM holds its RAM until explicitly stopped; deferred) are part of the design.

### Alternative C: Hand-rolled orphan watchdog ("kill QEMU if the supervisor dies")

* **Pros**: guarantees no orphaned QEMU after a crash.
* **Cons**: Node has no cross-OS parent-death primitive (`PR_SET_PDEATHSIG` is Linux-only, Windows job objects are per-OS), and QEMU's stdio pipes break on parent death anyway; a hand-rolled watchdog is a third per-OS mechanism for what reconcile already covers.
* **Reason for Rejection**: Rejected: reconcile + the guest tunnel-loss contract achieve the same reap with one cross-OS mechanism, at the cost of laziness (reaping happens on the next client touch, not at crash time). Note the adopted contract deliberately *is* "worker crash stops its VM" — the watchdog was redundant with that contract, not contrary to it.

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
* **Reason for Rejection**: Rejected by brainstorm review in favor of inversion: per-VM Unix sockets bridged over the mux forward (`ProxyCommand='vb __sshbridge <id> <name>'` — implemented in `vb`, since `nc -U` is absent on Windows), no host TCP forwarding listeners in strict mode. Removes the collision class and `known_hosts` churn instead of managing them.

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

### Alternative N: Mutable `registry.json` as the VM inventory

* **Pros**: O(1) listing without directory enumeration; a natural place to hang extra fields.
* **Cons**: a second source of truth that can drift from the filesystem after crashes or hand-deletion — exactly the failure directory-as-truth exists to prevent; every write needs atomicity plus crash recovery of the registry itself.
* **Reason for Rejection**: Directory-as-truth makes `ls`/`rm` of VM dirs self-consistent and keeps reconcile as the only repair mechanism.

### Alternative O: Local HTTP/JSON control endpoint per VM

* **Pros**: works identically on all three OSes (no `AF_UNIX`/`SO_PEERCRED` platform gaps), trivially debuggable with curl, no custom framing.
* **Cons**: binds a TCP listener per VM (loopback is still a network-reachable attack surface on a machine with other users/browsers), needs its own auth story (bearer tokens) where Unix-socket permissions give same-uid enforcement for free, and re-introduces the port-collision class the socket inversion removes.
* **Reason for Rejection**: The mux-framed Unix socket reuses tested framing and the OS's own permission model; the Windows transport gap is handled by the per-platform table (P2 verification gate) rather than by making every platform pay a TCP listener.

*Attribution note: "Rejected by author (2026-12-15)" and "by brainstorm review" above refer to the decision ledger and review record in `docs/archive/egm-artifacts/concepts_brief.md` (decisions 1–9); each rejection's concrete trade-off is stated first, the attribution is provenance only.*

## Non-Functional Requirements

### Security & Privacy

* **State the same-uid trust model explicitly**: the per-VM control socket grants any process running as the same uid a root shell in every VM, the MITM CA private key, resolved egress secrets, and — via programmatically settable `workspaceDir` — any host directory the caller names. The product's own point is that AI agents drive this, so the boundary is the OS user account, and the docs must say so.
* **Socket hardening**: peer-credential uid check on accept (platform-specific: `SO_PEERCRED` on Linux, `LOCAL_PEERCRED` on macOS; **no equivalent on Windows** — same-uid directory ACLs are the boundary in v1 there); control sockets under the per-platform runtime dir; VM dirs and runtime dirs at `0700` (which also closes the `chmodSocket` polling window).
* **`workspaceDir` guardrail**: a workspace-root allowlist or explicit confirmation before a VM may mount an arbitrary host directory.
* **MITM CA**: one shared host CA (single trust domain per host), key stored at `<state-dir>/mitm-ca/` with mode `0600`, created once by the host (workers never mint their own — `ensureMitmCa` becomes a host-side-only path under the lock). Rotation/revocation is out of v1 scope and listed as residual. Rationale: per-VM CAs would multiply root-of-trust management across VMs that share one user's browser trust store anyway, and the CA key sits behind the same same-uid socket boundary either way. Decision recorded rather than implicit.
* **Credential hygiene**: reconcile clears leftover credential files (`share-config.json`, `mitm-ca.pem` copies in runtime dirs) after a crash; per-VM proxy tokens stored at `<vm-dir>/proxy.token` (`0600`); fail-closed config loading (a typo'd config aborts instead of booting open egress). **Known gap carried into scope**: proxy/share tokens on the guest kernel cmdline are world-readable *inside the guest* (documented follow-up in `NET-CONTAINMENT.md`); now that the mux handshake exists, P2 moves token delivery into the post-HELLO handshake instead of the cmdline. The cloud-init seed is **not confidential from the guest** — user-data is readable by the guest by design; secrets destined for the guest must arrive via the egress secret-injection path, never the seed.
* **No path around the proxy**: strict-only networking; `policy: none` still transits `EgressProxy` (auth and port checks apply; host filtering is what `none` disables).

### Performance & Latency

* Per-VM worker processes give each VM its own event loop: one VM's synchronous host calls cannot starve another VM's mux tunnel (measured hazard: ~10 s starvation on a shared loop).
* Boot baselines on record (single VM, **512 MB/1 vCPU test fixture**, not the 4096 MB/2 vCPU app default): 0.9 s HVF, 3.4 s KVM, 28.5 s TCG, 34.5–59.4 s WHPX (the WHPX spread's cause was never isolated). Cloud-init's boot-time impact must be measured when added (acceptance: within 3× of the fixture baselines); production-sized baselines are re-measured and formal budgets are deferred to the pressure phase.
* Disk: qcow2 files are sparse — creation always succeeds and the guest dies mid-run on a full host disk; the free-disk check at start is the mitigation, and overlay growth is bounded by `rebuild`.

### Rollout & Rollback

* Pre-1.0: breaking changes acceptable, declared as a one-time state reset (no dirty-image migration).
* Staged delivery P0→P4, each stage lands on `main`; P0 is additive (tests/CI/small fixes), P1 is move-and-delete (behavior-preserving plus SLIRP removal), P2 adds the multi-VM core, P3 repoints clients. Rollback rule: **revert in reverse order**. P0/P1 revert independently; P2 bundles three risk classes (worker/registry lifecycle, guest contract, cloud-init/base-image pipeline) and reverting P1 after P2 has landed resurrects network paths P2 no longer emits — the named coupling points are `qemu.ts` arg emission, `port-forwards.ts`, and the guest mux relays, which must be reverted together. `git revert` per stage is the rollback story.
* `schemaVersion` on `meta.json` and on-disk formats, `PROTOCOL_VERSION` on the wire: old data or old workers fail loudly with an actionable message, never silently misread.

### Additional Resources

* `docs/archive/egm-artifacts/concepts_brief.md` — brainstorm review record, author decision interview, and the 9-item decision ledger this design implements.
* `sandbox/docs/qemu.md` — current architecture vs. historical plan.
* `sandbox/docs/NET-CONTAINMENT.md` — strict networking architecture and status; `sandbox/docs/mux-protocol.md` — tunnel wire protocol (reused for the worker socket).
* `docs/spike-strict-portability/` — HANDOVER + per-platform RESULTS (strict-mode verification evidence, F1/F2/F3/F4/F-M1/F-M3/F-M4/F9/L3 findings).
* `sandbox/HARDENING.md` — implementation evidence and known gaps (not an audit).
* `sandbox/docs/CONFIG.md`, `sandbox/docs/PLAN.md`, `sandbox/docs/mitm-plan.md` — config reference, prior plan, MITM status.

### Future Improvements

* **Live-VM adoption (v2):** flip reconcile from reap to adopt behind the three insurance items (adopt-shaped reconcile code, boot-generation marker, parameterized guest tunnel-loss action); needs the daemon-listens / QEMU `reconnect=` transport flip, verified against the pinned QEMU build.
* **Central control daemon:** only if a concrete host-wide control need appears (P4a).
* **Rust or Go rewrite of worker + `vb`** against the same on-disk and socket contracts (P4c).
* **Performance pressure phase:** boot/memory/keystroke budgets, cooperative-balloon tuning (P4d; the balloon floor default itself is resolved — `HostConfig.balloonFloorMb`, 512 MB).
* **Packaging & win32 Authenticode signing (F9):** sign the whole staged `resources/qemu/win32/` tree or keep documenting SAC-off; also closes the Windows `build-guest.sh` host-side gaps (F2/F3) (P4e).
* **Overlay compaction** via `qemu-img convert` as a maintenance verb.
* **Snapshots/checkpoints:** separate future design (QMP migration/compression + compatible writable-disk state); `rebuild` deliberately does not imply `revert`.
* **Terminal fan-out** with input arbitration if single-attach proves limiting; read-only shadow attach (deferred from v1 scope, author decision 2026-12-16).

## Risks & Mitigations

| Failure mode | Impact | Mitigation | Residual |
| --- | --- | --- | --- |
| Worker crash with wedged guest ignoring the tunnel-loss contract | Orphaned QEMU holds RAM | Guest missed-PONG power-off contract; client-triggered reconcile reap | Bounded RAM leak until next reconcile touch |
| Unclean host shutdown (reboot/power loss) | Guest flush skipped; dirty overlay | Reconcile records `host-shutdown`/`unknown`; `doctor` runs `qemu-img check`; `start` refuses until repair/override | Last unsynced guest edits lost |
| Hand-deleted VM dir of a running VM | Orphan QEMU matches no VM dir | Reconcile reports `foreign-qemu` (never silent kill); `vb rm` refuses on running VM without `--force` | Manual cleanup still possible, documented as unsupported |
| Overlay growth (qcow2 never shrinks) | Host disk fills over time | Free-disk floor at start; `rebuild` is the reclaim path | No non-destructive compaction in v1 (P4 recipe) |
| No enforced memory caps (no init-system integration) | Overcommit thrash | Committed-memory warning (Σ memMb − balloon floor) | Cooperative ballooning only; accepted cost |
| Unsigned bundled QEMU on Windows (SAC) | Launch blocked for end users | Out of v1 scope; P4e signing/SAC-off documentation | win32 release blocked until P4e |
| QEMU process itself unconfined | Compromised QEMU runs as the user | Deferred containment backstop; the worker is its natural home | Listed residual |
| Same-uid process connects to a control socket | Root shell in VM, CA key, secrets | `0700` dirs, peer-credential check where available | Same-uid is the trust boundary by design |

## Detailed Implementation Plan

One unified list, ordered by stage (P0 → P3). P4 is the deferred backlog and carries no files here. Paths are relative to the repo root; `sandbox/` is the npm package.

### P0 — Safety net (additive, plus three documented fail-closed behavior fixes)

#### 1. `sandbox/package.json` (Modify)

* **Type / Scope**: Build configuration.
* **Proposed Changes**: Add an umbrella `test` script running the fast, no-Electron/no-VM suites (`test:unit`, `test:egress`, `test:share` — "fast" means exactly this list; `test:shutdown` launches Electron and stays out). Add `engines` pinning **Node 24 LTS** with `engine-strict=true` in `.npmrc` (Node 26 + npm 11 silently break the `electron` install — spike F4/F-M3, documented in the spike RESULTS but not in `package.json`/README/CI). Declare `express` in `dependencies` (today `http-share.ts` imports it and it resolves only via hoisting). Add scripts for the new suites introduced in P1/P2 (`test:boundary`, `test:registry`, `test:state`, `test:reconcile`, `test:worker:integration`, `test:multi-vm-isolation`, `test:cli`) and wire the unit-level ones into the `test:unit` chain. Rationale: today there is no umbrella target, the toolchain break is not enforced anywhere, and `express` is an undeclared runtime dependency.
  * **Implementation amendment (2026-12-17, P2 landed).** The umbrella fast list is `test:unit`, `test:egress`, `test:share`, **`test:cli`** — `test:cli` was added to the fast set because the vb refusal contract is Electron-free and VM-free, so it belongs in the no-VM gate. The unit-level suites `test:boundary`, `test:registry`, `test:state`, `test:reconcile` (plus `test:mux-rpc`, `test:seed`, `test:arbitration`, `test:port-forwards`, `test:client`) are **not** separate npm scripts; they are files run inside the `test:unit` chain, so the design's per-suite script names do not all exist as top-level targets. The worker suite is spelled `test:worker.integration` (dot, not colon) and is VM-dependent (fake QEMU), so it stays out of the umbrella and runs individually, as do `test:egress:integration`, `test:qmp`, `test:boot`, and `test:multi-vm-isolation`.

#### 2. `.github/workflows/ci.yml` (Create)

* **Type / Scope**: CI configuration (repo root — the repo currently has no CI).
* **Proposed Changes**: Minimal job with `working-directory: sandbox`: pinned Node 24 LTS, `npm ci`, `npm run build`, run the fast suites (`test:unit`, `test:egress`, `test:share`; VM-dependent suites stay manual for now). Rationale: the boundary test added in P1 needs a place to fail, and the pinned Node must be executable, not just documented.
  * **Implementation amendment (2026-12-17).** CI runs the umbrella `npm test` (the fast, no-VM/no-Electron set: `test:unit`, `test:egress`, `test:share`, `test:cli`), not a hand-listed subset, so the CI gate and the local umbrella cannot drift apart. VM-dependent suites stay manual.

#### 3. `sandbox/src/config.ts` (Modify)

* **Type / Scope**: TypeScript module (config loading).
* **Proposed Changes**: Config loading must fail closed: invalid JSON or schema-invalid content throws with the file path and parse position instead of silently returning `{}`. Rationale: today a typo'd config boots with **open egress and no error** — a fail-open security bug.

#### 4. `sandbox/src/main/main.ts` (Modify)

* **Type / Scope**: Electron main process.
* **Proposed Changes**: (a) adopt the fail-closed loader — the config error surfaces to the user as an error dialog plus a log line naming the file and the parse position (not only a main-process console line); (b) acquire a single-instance lock for the app: Electron `requestSingleInstanceLock` **plus a state-dir lockfile (pid + boot generation, `O_EXCL`) checked by the start path** — the app deliberately does **not** hold QEMU's `root.qcow2` write lock, because QEMU takes that lock when it opens the image rw (spike L3 is exactly this collision) and the app cannot hold it and also boot QEMU; the residual race window between the lockfile probe and QEMU spawn is documented; (c) surface port-forward bind failures as **VM conditions** — a structured `{name, code, message}` list on the VM status carried over IPC and (from P2) `vm.get`, so a bind failure is a visible condition, not just a log line (spike L3 covers the app-vs-boot-test `root.qcow2` collision). Rationale: the lock-refusal hazard and the silent-collision failure exist today and do not wait for the rewrite.

#### 5. `sandbox/src/main/port-forwards.ts` (Modify)

* **Type / Scope**: TypeScript module.
* **Proposed Changes**: Forward `EADDRINUSE` (and any bind failure) as a structured VM condition (`{name, code, message}`) surfaced to the VM status/IPC, not just `console.error`. Rationale: in strict mode the default 2222 collision is currently silent and the VM still reports ready.

#### 6. `sandbox/test/egress-proxy.integration.ts`, `sandbox/test/egress-mux.unit.ts`, `sandbox/test/boot-strict-portable.test.ts` (Modify)

* **Type / Scope**: Tests.
* **Proposed Changes**: Spike P0 fixes — F1: replace the hardcoded `/tmp` in the egress test with the `SCRATCH` mechanism; F-M1: default `SCRATCH` must fit macOS's 104-byte unix-socket `sun_path` limit (short default or `--short tmpdir`); F-M4: the chaining test binds loopback instead of a LAN IP (dies under the macOS firewall). Rationale: cheap known-broken test paths found by the spike.

#### 7. `sandbox/src/core/logger.ts` (Create — groundwork)

* **Type / Scope**: TypeScript module (created directly under `core/` so the P1 boundary test never trips on it).
* **Proposed Changes**: Minimal tagged logger (`[vm:<id>][subsystem]` prefix) that the existing fixed-prefix logs (`[qemu]`, `[mux]`, …) migrate onto in P1. The `<id>` tag is optional until P2 (the single-VM app has no VM id yet). Rationale: per-VM log attribution is required before multi-VM ships; starting the tag convention early avoids a big-bang logging diff later.

### P1 — Engine seam & strict-only cleanup

#### 8. `sandbox/src/core/` (Create — `git mv` + mechanical import rewrites)

* **Type / Scope**: Directory + module boundaries.
* **Proposed Changes**: Move `vm-manager.ts`, `qemu.ts`, `qmp.ts`, `mux-channel.ts`, `egress-proxy.ts`, `http-share.ts`, `port-forwards.ts`, `pty-channel.ts`, `workspace.ts`, `guest-profile.ts`, `shutdown.ts` from `src/main/` to `src/core/` in a `git mv` commit **plus mechanical import-path rewrites** — a rename-only commit does not compile: the moved modules import `asset-paths.ts` (which imports `electron`), and `main.ts` plus ~11 test files import the moved modules by path. The commit therefore includes: import rewrites in `main.ts` and the importing tests (`golden-args.unit.ts`, `guest-profile.unit.ts`, `mux-channel.unit.ts`, `egress-mux.unit.ts`, `egress-proxy.unit.ts`, `boot*.test.ts`, `share.test.ts`, `qmp.test.ts`, `shutdown.test.ts`); a split of `asset-paths.ts` — pure resolvers and transport allocators (`VmTransport`, `alloc*Transport`, `getRandomFreePort`) move to `core/paths.ts`/`core/transports.ts`, Electron-only discovery stays in `main/` (item 10); rename-only otherwise. Then a follow-up commit replacing Electron-derived path/config access with injected `Paths`/`HostConfig`/`Logger` interfaces. Rationale: keeps the move reviewable as a rename-with-import-fixes while keeping `tsc -p .` green at every stage; the seam is the whole point of P1.

#### 9. `sandbox/src/core/paths.ts` (Create)

* **Type / Scope**: TypeScript module.
* **Proposed Changes**: `Paths` interface resolving: state dir (`bases/`, `vms/`), per-VM runtime dir per the platform table (Linux `$XDG_RUNTIME_DIR`, macOS per-uid `$TMPDIR`-based fallback, Windows `%LOCALAPPDATA%\valencebox\run`), resources (QEMU binary, firmware, images, `qemu-img`) from an **explicit resource root passed in** (constructor arg / `--resources-root` from the spawning client — `process.resourcesPath` is `undefined` under system Node and must never be relied on in `core/`), and a `qemuImgPath()` resolver that throws when the staged binary is missing (never `$PATH`; on win32 the candidate is `qemu-img.exe`). Socket type per platform per the table (AF_UNIX; Windows gated on the P2 verification checkpoint). Rationale: kills the `asset-paths.ts` `__dirname`/`isDev` relocation trap and makes the core host-location-independent; `qemu-img` is staged on all three OSes by PR #8 but has no runtime resolver yet.

#### 10. `sandbox/src/main/asset-paths.ts` (Modify)

* **Type / Scope**: Electron main module.
* **Proposed Changes**: Reduce to Electron-side path discovery that constructs the core `Paths`; delete the `__dirname`-relative resolution that breaks when engine code moves; the pure resolvers and transport allocators move to `core/paths.ts`/`core/transports.ts` (item 8). Rationale: the relocation trap named in the decision ledger.

#### 11. `sandbox/src/core/spec.ts` (Create) and `sandbox/src/config.ts` (Modify)

* **Type / Scope**: TypeScript modules (policy + config).
* **Proposed Changes**: Define versioned, serializable `VmSpec` and `HostConfig` (including `balloonFloorMb`, default 512, and the config-path precedence of the Config section). Move `buildProxyConfig`, `resolveNetworkMode`, fw_cfg payload writing, and port-forward defaults out of `main.ts` into spec resolution here. Fix the layering inversion (`config.ts` importing `GuestArch` from the main layer). Drop the global `egress.listenPort`/`listenHost` knobs. Secrets stay `fromEnv`/`fromFile` **references** in `VmSpec`/`meta.json`, resolved at boot; resolved values are never persisted. The validator is the existing hand-rolled `validateNetworkConfig` extended to the new knobs (no schema library) — it must reject dropped knobs (`listenPort`, `listenHost`, `enforce`) and UDP forwards with actionable messages. Rationale: without this the CLI would have to duplicate the security policy that today lives in `main.ts`; policy must live in the core to be shared.

#### 12. `sandbox/src/main/main.ts` (Modify — strict-only + policy extraction)

* **Type / Scope**: Electron main process.
* **Proposed Changes**: Delete `strictNetSupportedForPlatform`, the platform gate, and `VALENCEBOX_FORCE_STRICT`; call into core spec resolution instead of local policy helpers. Rationale: strict is verified on all three platforms (PR #9); the gate is a verification artifact.

#### 13. `sandbox/src/core/qemu.ts` (moved from `src/main/`) (Modify)

* **Type / Scope**: QEMU argument emission.
* **Proposed Changes**: Delete the SLIRP branch entirely (`-netdev user`, `hostfwd`, `10.0.2.2` cmdline/fw_cfg entries); strict (`-nic none` + mux chardevs) becomes the only emitted shape. Add the runtime `qemu-img` usage point (overlay create lives here or in registry). Rationale: legacy deletion is P1 (decisions 5/6).

#### 14. `sandbox/src/core/egress-proxy.ts` (moved from `src/main/`) (Modify)

* **Type / Scope**: Egress proxy.
* **Proposed Changes**: Remove the `0.0.0.0` legacy bind mode (always `127.0.0.1` + mux injection); per-VM proxy log at `<vm-dir>/logs/proxy.log` replaces the shared `proxy.log`; per-VM token read from `<vm-dir>/proxy.token` (`0600`); wire in the existing `getStats()` for observability — surfaced as a periodic log line and a `vm.get` field, carrying its source caveat: the counters are not a complete resource-accounting guarantee. Rationale: N `0.0.0.0` binds are N open LAN proxies; the shared proxy log is an audit artifact that interleaves VMs.

#### 15. `sandbox/guest/usr/local/libexec/mount-share.sh`, `sandbox/guest/usr/local/libexec/workspace-sync.sh`, guest systemd units (Modify)

* **Type / Scope**: Guest boot scripts / systemd units.
* **Proposed Changes**: Delete the legacy (`10.0.2.2` / SLIRP) branches; strict mux-relay paths become the only code path. Rationale: dual-stack removal on the guest side mirrors host-side deletion.

#### 16. `sandbox/src/shared/ipc.ts`, `sandbox/src/main/preload.ts`, `sandbox/src/renderer/renderer.ts` (Modify)

* **Type / Scope**: IPC contract + renderer.
* **Proposed Changes**: Delete dead contract surface: the no-op `saveSnapshot` handler and IPC channel, `SandboxStatus`'s v86-era phases (`restore`, `hydrating`), and any renderer code paths referencing them. Rationale: the new SDK/contract must not inherit dead surface (decision ledger).

#### 17. `sandbox/test/boundary.unit.ts` (Create)

* **Type / Scope**: Unit test (automated boundary).
* **Proposed Changes**: Walk every `.ts` file under `src/core/` and `src/cli/`; fail if any imports `electron` **directly or transitively** (resolve the import graph, or assert the emitted `dist/core/*.js` never `require`s `electron` — a direct-import scan alone misses `require`, dynamic `import()`, and core→main→electron chains, which item 8's split creates), and fail if any `core/**` file imports from `src/main/**`. Run in `npm run test:unit` and CI. Rationale: this test *is* the single-package boundary — without it the seam rots.

#### 18. `sandbox/test/golden-args.unit.ts`, `sandbox/test/guest-profile.unit.ts` (Modify)

* **Type / Scope**: Unit tests.
* **Proposed Changes**: Regenerate golden QEMU arg expectations for strict-only (no SLIRP variants) — this is P1 work. The cases for the read-only base node (`-blockdev` node `read-only=on`) are P2 work, added when the `-drive`→`-blockdev` migration lands. Rationale: golden tests encode the deleted legacy paths today.

#### 19. `sandbox/docs/qemu.md`, `sandbox/docs/NET-CONTAINMENT.md`, `sandbox/docs/CONFIG.md`, `sandbox/HARDENING.md`, `sandbox/docs/mitm-plan.md`, `sandbox/docs/PLAN.md`, `AGENTS.md` (Modify)

* **Type / Scope**: Documentation.
* **Proposed Changes**: Remove legacy-SLIRP sections and the platform-gate/`VALENCEBOX_FORCE_STRICT` documentation; document strict-only as the only mode and the new config semantics (fail-closed load, dropped `listenPort`/`listenHost`/`enforce`). `HARDENING.md`, `mitm-plan.md`, and `PLAN.md` also describe the deleted SLIRP fallback and the platform gate as shipped behavior and are in scope. Rationale: docs currently describe the deleted fallback as shipped behavior.

### P2 — Multi-VM core & per-VM detached workers

#### 20. `sandbox/src/core/worker-main.ts` (Create)

* **Type / Scope**: Node entry point (system Node LTS).
* **Proposed Changes**: Worker bootstrap: parse VM id, runtime dir, **resource root, state dir, `HostConfig` path, and `PROTOCOL_VERSION`** from argv (the spawning client passes them explicitly — `process.resourcesPath` is `undefined` under system Node, and `Paths` construction throws when the resource root is absent); production entry is `node dist/core/worker-main.js` (tsx is a devDependency, dev-only). Bind `worker.sock` first (EADDRINUSE + liveness ping + lockfile check → exit "already running"); write pidfile + identity nonce (nonce stays host-side in the pidfile/lockfile, not in QEMU argv where it would leak via `ps`); start `VmInstance`; serve the mux-framed RPC (`vm.hello` with `PROTOCOL_VERSION` + build version, `vm.get`, `vm.start`, `vm.stop`, attach/forward streams — plus a minimal pre-handshake `stop` so a version-mismatched worker is never unkillable); on exit record last-exit reason. Rationale: this is the per-VM lock, version handshake, and crash-boundary in one file.

#### 21. `sandbox/src/core/vm-instance.ts` (Create)

* **Type / Scope**: TypeScript module.
* **Proposed Changes**: Per-VM aggregate owning QEMU child, mux host end, `EgressProxy`, share, sync, its own teardown chain, and the stop sequence — which **is the existing `ShutdownCoordinator` moved to `core/`**, not a second coordinator: its existing staged timeouts (31 s/30 s) are re-budgeted to fit inside the new outer stop grace (default 120 s, per VM/host config), QMP powerdown → wait for guest shutdown flush → kill → record `stopped(reason: grace-timeout)`. Boot milestones recorded (spawn → QMP → login → mux HELLO → sync active) with a named login detector: the existing `waitSerial` regex on the serial console. Rationale: per-VM everything with its own teardown is the structural decision; stop is a data-loss-sensitive verb.

#### 22. `sandbox/src/core/registry.ts` (Create)

* **Type / Scope**: TypeScript module.
* **Proposed Changes**: Directory-as-truth operations: `create` (atomic mkdir-in-tmp + rename; writes `meta.json` with `schemaVersion`; `qemu-img create -f qcow2 -F qcow2 -b` overlay with relative backing path; creates a sized, **unformatted** workspace qcow2 — the guest formats it on first boot with its existing `blkid || mkfs.ext4` path; write cloud-init seed), `list` (enumerate + probe sockets + derive state), `destroy` (stop if needed, delete VM dir — **never** the host `workspaceDir`; refuses on a running VM unless `--force`), `rebuild` (recreate overlay + workspace disk, repopulated via unison from the host dir — no host-side ext4 writer exists on macOS/Windows, and the WebDAV+unison bridge stays the only population path; new `instance-id`), `reconcile` (enumerate live QEMU processes per OS, nonce-match against VM dirs, reap orphans, mark reasons, report `foreign-qemu` for QEMUs matching no VM dir), `doctor` (reconcile + clear stale sockets/pidfiles/leftover credential files + `qemu-img check` on dirty overlays). Base import: copy bundle image into `bases/<sha256>/` atomically (copy-to-temp + rename + existence check) with `base-manifest.json`; refuse-boot on base-hash mismatch (override flag). Rationale: all verbs and the crash-truth model live here.

#### 23. `sandbox/src/core/state.ts` (Create)

* **Type / Scope**: TypeScript module.
* **Proposed Changes**: The derived state machine from the Technical Plan table: inputs (worker pid liveness, nonce-matched QEMU liveness, socket reachability, last-exit file) → state enum + reason; pure function, unit-tested. Rationale: state must be derived, never stored, so nothing drifts after a crash.

#### 24. `sandbox/src/core/client.ts` (Create)

* **Type / Scope**: TypeScript module (shared by Electron and CLI).
* **Proposed Changes**: Connect to `worker.sock`, perform the version handshake (mismatch → actionable error naming the worker pid; pre-handshake `stop` permitted), expose typed calls for the RPC surface plus stream attach (`attach`, forwarded ports via mux streams); spawn path: `vb start` / Electron start launches `node dist/core/worker-main.js` detached (stdio to per-VM log files) **with a sanitized environment** — strip `WORKSPACE_DIR`, `NODE_TLS_REJECT_UNAUTHORIZED` (a leaked `=0` would silently disable the proxy's upstream TLS verification), and inherited secret vars; the worker receives only what it needs via argv — then connects. `meta.json`'s VmSpec is authoritative over any environment value. Rationale: one client implementation, one contract; the spawn-and-connect flow is the auto-spawn replacement with no daemon.

#### 25. `sandbox/src/core/arbitration.ts` (Create)

* **Type / Scope**: TypeScript module.
* **Proposed Changes**: Checks run before create/start: workspace uniqueness on canonical paths **under the per-VM lock** (reject equal and nested workspaces across VMs; per-VM default workspace under the state dir instead of the old shared `userData/workspace`; `WORKSPACE_DIR` env fallback removed), free-disk check (refuse below a 10 GiB floor + overlay-actual growth reserve via `qemu-img info`; exit code 3; `statvfs` behind the platform abstraction), committed-memory vs host-RAM warning (committed = Σ memMb − balloon floor, default 512 MB; overcommit allowed), `workspaceDir` allowlist/confirmation gate with a non-interactive mode (gates fail closed when stdin is not a TTY unless `--yes`). Rationale: the hazards are host-global and the defaults are hostile; this is the named arbitration layer.

#### 26. `sandbox/src/core/mux-channel.ts` (moved from `src/main/`) (Modify)

* **Type / Scope**: Mux host side.
* **Proposed Changes**: Expose `attachSocket()` as the transport for the worker control socket protocol (framing, flow control, half-close, reset reused — no new handshake); per-VM socket paths. **Role assignment:** the worker is the mux host (owns PING/PONG and the 30 s idle-drop); clients connect in the guest role; control streams are exempt from the idle drop so an idle CLI client is never timed out. RPC frames carry a request id for correlation; `OPEN` targets namespaced `rpc` / `attach` / `fwd:<guest-port>`; the app-level handshake is `vm.hello` (distinct from mux `MT_HELLO`). Rationale: reuse of tested framing (decision: no raw-mode handshake), but the role semantics are load-bearing and must be specified.

#### 26a. Cloud-init seed decision (Measurement + decision gate)

* **Type / Scope**: Measurement spike + recorded decision (gates items 22/27/29).
* **Proposed Changes**: Measure boot-time impact of vfat `CIDATA` second virtio disk vs `ds=nocloud;` seedfrom on the kernel cmdline on the HVF and KVM paths; record the chosen mechanism and the stated threshold (within 3× of fixture baselines) in this document before items 22/27/29 implement seed attachment. Whatever is chosen, the seed must not shift the guest's fixed device names (item 27). Rationale: three P2 items depend on an explicitly undecided Open Question; this item owns the decision.

* **Decision (recorded at P2 start, before items 22/27/29)**: **vfat `CIDATA` image attached read-only as virtio-blk index 2** (`/dev/vdc`, after root `/dev/vda` and workspace `/dev/vdb`; guest lookups move to `by-id`/label per item 27). The `seedfrom` URL alternative is **infeasible under strict-only** (P1 deleted the last network path): with `-nic none` the guest has no network at boot, and a `ds=nocloud;seedfrom=http://…` fetch would have to run before the guest-mux relay daemon is up (cloud-init `init`/`init-local` stages precede the relay's systemd service), reintroducing exactly the network dependency the design disables ("all other cloud/network datasources are disabled so `-nic none` never stalls cloud-init"). The comparison measurement therefore reduces to the cost of one additional small virtio-blk device — structurally negligible (no fetch, no timeout wait). The 3× threshold stands as a **boot-time verification gate**: when seed attachment lands (items 22/27/29), `test:boot` measures seeded boot against the fixture baselines and must stay within 3×. NoCloud's label probe (`CIDATA`) makes the discovery label-based, satisfying the device-name constraint independently of index.

#### 27. `sandbox/src/core/qemu.ts` (Modify — per-VM arguments)

* **Type / Scope**: QEMU argument emission.
* **Proposed Changes**: Per-VM paths (overlay, workspace disk, seed.img, sockets under the VM runtime dir); identity nonce stays host-side (pidfile/lockfile, not argv); read-only base node (`-blockdev` node `read-only=on`, part of the `-drive`→`-blockdev` migration); cloud-init seed attachment per item 26a — the seed must not shift the guest's fixed device names: attach it as virtio-blk index 2 (after root `/dev/vda` and workspace `/dev/vdb`) or a non-blk device, and switch guest root/workspace lookups to `by-id`/label or a fw_cfg-provided name so ordering can never break them; tunnel-loss action parameter on the cmdline/fw_cfg; drop global single-VM assumptions (fixed socket names inside per-VM dirs). Rationale: the single-VM argument builder becomes per-VM.

#### 28. `sandbox/src/core/port-forwards.ts` (moved from `src/main/`) (Modify)

* **Type / Scope**: Port forwards.
* **Proposed Changes**: Replace host TCP listeners with per-forward Unix sockets in the VM runtime dir bridged over mux streams (`ssh.sock` etc.); no TCP *forwarding* listener in strict mode. Consequence stated explicitly: host-visible forwarded TCP ports (today `ssh -p 2222`) are **removed**; the replacement is the `vb`-implemented bridge (`ProxyCommand='vb __sshbridge <id> <name>'`, used by `vb ssh` and documented for raw `ssh`), because `nc -U` does not exist on Windows. `test:boot:strict`/`test:boot:strict:portable` SSH assertions move from TCP-port to mux-bridge paths in this item. Rationale: socket inversion removes the collision class and the attack surface, and the bridge must be in `vb` to keep SSH working on all three OSes.

#### 29. `scripts/build-guest.sh` (Modify)

* **Type / Scope**: Build script.
* **Proposed Changes**: Emit a base-image manifest (version + sha256 digest) next to the image; install cloud-init with only the `NoCloud` datasource enabled; add the shutdown sync-flush unit; bake the tunnel-loss action as a runtime parameter (read from cmdline/fw_cfg), not a constant. Rationale: base-image identity is a new build-pipeline deliverable; the guest carries the stop-grace flush and the tunnel-loss contract.

#### 30. `sandbox/guest/guest-mux/src/main.rs` (Modify)

* **Type / Scope**: Guest daemon (Rust).
* **Proposed Changes**: Add a missed-PONG deadline inside the existing `poll(timeout=100)` loop (today the daemon replies to `MT_PING`, ignores `MT_PONG`, and detects loss only as a write failure → exit → `Restart=always`); on sustained loss (3× the PING interval) execute the configured action: v1 `poweroff` (`/usr/sbin/poweroff` or `reboot(2)`) after grace (parameterized so v2 can `wait-for-reconnect`). Reconcile with `Restart=always`: the detector must survive the restart loop or move out of it. First checkpoint: measure whether the guest observes host-*client* disappearance at all (`server=on,wait=off` POLLHUP behavior is unverified). Rationale: the power-off action is net-new guest code, not a parameter flip — the plan must budget it as such.

#### 31. `sandbox/guest/etc/systemd/system/` units (Modify/Create)

* **Type / Scope**: Guest systemd units.
* **Proposed Changes**: New `shutdown-flush.service` running a **dedicated unison profile** with `-prefer /workspace` (guest wins) and `-force` — the running loop's `-prefer /host-workspace` would resolve the final push's conflicts toward the host and discard exactly the guest edits the flush exists to save. Ordered **after `workspace-sync.service` is stopped** (never two unison on one tree), before network teardown, within the stop-grace budget; if the flush overruns the grace, the worker kills QEMU and `vb stop` reports "final flush incomplete; host dir may lack the last edits". Adjust `workspace-sync.service` for per-VM relay paths. Rationale: backs the stop-grace data-preservation contract — the direction of the final preference is the whole contract.

#### 32. `sandbox/test/registry.unit.ts`, `sandbox/test/state.unit.ts`, `sandbox/test/reconcile.unit.ts` (Create)

* **Type / Scope**: Unit tests.
* **Proposed Changes**: Registry atomicity (tmp+rename), verb × file matrix assertions (host `workspaceDir` untouched by every verb — test with sentinel files), state derivation table, reconcile reap (fake pid/nonce fixtures). Rationale: the verbs and the state machine are the contract; the matrix must be executable, not prose.

#### 33. `sandbox/test/worker.integration.ts` (Create)

* **Type / Scope**: Integration test.
* **Proposed Changes**: Spawn a real worker: socket-bind lock race (two starts → one QEMU), version handshake accept/reject, stop-grace timeout path (kill mid-boot → reason recorded), orphan reap via reconcile. Rationale: the lock and crash paths are exactly where corruption lives.

#### 34. `sandbox/test/multi-vm-isolation.test.ts` (Create)

* **Type / Scope**: Boot-level acceptance test (Linux/KVM).
* **Proposed Changes**: The falsifiable anchor — the feature's measurable success criterion: 4 simultaneous VMs asserting disk isolation (separate overlays, base read-only), egress isolation as a **host-side falsifiable assertion** (a harness cross-connects VM A's injected stream to VM B's proxy/share and asserts rejection `407` on the wrong token; distinct socket paths and tokens asserted — "VM A cannot reach VM B's proxy" is not testable from inside a `-nic none` guest), socket/port isolation (no shared listeners), per-VM logs attributable, and a contention assertion (one VM under a deliberate host-side stall keeps its own mux round-trips within 2× of its uncontended baseline). Timings logged, not gated. Rationale: P2's acceptance criterion (decision 9).

### P3 — `vb` CLI & Electron repoint

#### 35. `sandbox/src/cli/vb.ts` + `sandbox/package.json` `bin` entry (Create/Modify)

* **Type / Scope**: CLI.
* **Proposed Changes**: `vb ls` (enumerate + probe + one-line effective egress policy: `allowlist(N)` / `denylist(M)` / `OPEN (policy none)` / `OPEN (allowAll)`), `create` (flags: `--workspace`, `--mem`, `--cpus`, `--egress` with grammar `allowlist:h1,h2[,...]` | `none`, `--user-data <path>`), `start` (spawn detached worker + connect), `stop`, `attach`, `ssh` (uses `ProxyCommand='vb __sshbridge <id> ssh'` against the VM's `ssh.sock`), `logs` (per-VM files, `-f`), `rebuild` (confirmation + `--yes`), `rm` (confirms; `--yes` for non-interactive agents; never touches host `workspaceDir`), `doctor`. Every confirmation and gate has a non-interactive path (`--yes`); gates fail closed when stdin is not a TTY. **Exit-code contract** (asserted by `test:cli`): `0` success/no-op · `1` generic error · `2` base-hash mismatch (override: `--allow-base-mismatch`) · `3` free-disk floor · `4` workspace conflict/nested · `5` already running · `6` protocol-version mismatch. `vb` is installed via the npm `bin` entry; until packaging exists it is dev-only (`npm link` / `npx`) — stated in the README so the AI-agent story is honest. Rationale: the CLI is the second consumer that proves the core contract; the refusal contract must be defined before tests can assert it; every verb maps to `core/registry` + `core/client`.
  * **Implementation amendment (2026-12-17, P2 landed).** `create` also accepts **`--guest x86_64|aarch64`**, which selects the imported base image's architecture (the host default is x86_64; aarch64 requires the matching base image to be imported). The flag is recorded in the VM's `VmSpec` and drives base resolution at create and rebuild. `rebuild` and `rm` additionally refuse on a running VM with exit 5 unless `--force` is passed (see the rebuild/rm stop-grace amendment).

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

* **Compilation/Build**: `npm run build` (`tsc -p .` + `copy-renderer.js`) must pass at every stage; P1 additionally proves `git mv` purity (rename-only diff in the first commit **except mechanical import rewrites** per item 8).
* **Unit Tests**: `npm test` umbrella (P0): `test:unit` (guest-profile, golden-args, **boundary test**, state machine, registry, reconcile, fail-closed config loader cases: malformed JSON, unknown keys, dropped knobs, `policy: none` semantics — config tests live here, there is no separate `test:config`), `test:egress`, `test:share`.
* **Static Analysis & Linting**: the `electron`-import boundary test is the lint for the architectural invariant; no new linter introduced (repo has no ESLint config; match existing style).
* **Test Coverage Requirement**: the state machine, verb × file matrix, and registry atomicity get exhaustive unit coverage (every state transition and every verb × file cell asserted); no global percentage gate.
* **E2E/Integration**: `test:boot` and `test:boot:strict` (updated for strict-only, no SLIRP cases; SSH assertions move to the mux-bridge path with item 28); `test:boot:strict:portable` per platform; `test:worker.integration`; the 4-VM isolation acceptance test (`test:multi-vm-isolation`, Linux/KVM); manual CUJ checklist (all six CUJs from this document) per stage that changes user-visible behavior.
* **Gate placement**: boundary/state/registry/reconcile unit tests run in **CI** (the `working-directory: sandbox` job); `test:worker.integration` and `test:multi-vm-isolation` are VM-dependent and run **nightly + pre-release manual** until CI runners get KVM.
* **Measured, not gated**: cloud-init boot-time impact on HVF/KVM; 4-VM boot timings logged against the recorded fixture baselines (0.9 s / 3.4 s / 28.5 s / 34.5–59.4 s, 512 MB/1 vCPU fixture sizing — production-sized baselines re-measured in the pressure phase).

---

*Drafted with EGM*
