# Plan: Decouple the VM engine from Electron + multi-VM support

**Date:** 2026-12-12
**Branch:** `refactor/engine-decoupling` (based on `main` @ `7e3212e`, after PR #6 strict-net work merged)
**Goal:** The VM engine becomes a standalone, headless-capable core that can run **multiple VMs simultaneously** on one host. Electron becomes *just a frontend* (one client among several: CLI, later web UI/CI).

---

## 1. Current state (verified on current main)

The Electron coupling is already thin — only 3 files import Electron:

| File | Why it imports Electron |
|---|---|
| `sandbox/src/main/main.ts` (452 lines) | Orchestrator: window + IPC + the entire per-VM boot sequence (`startVm()`, lines 211–408) + shutdown |
| `sandbox/src/main/preload.ts` | `contextBridge`/`ipcRenderer` |
| `sandbox/src/main/asset-paths.ts` | `app.getPath("userData")`, `app.isPackaged` |

Everything else is pure Node: `qemu.ts`, `vm-manager.ts`, `guest-profile.ts`, `qmp.ts`, `mux-channel.ts`, `pty-channel.ts`, `egress-proxy.ts`, `http-share.ts`, `port-forwards.ts`, `config.ts`, `shutdown.ts`, `workspace.ts`.

**Single-VM assumptions to break:**

1. Module-level singletons in `main.ts`: one `vm`, `share`, `proxy`, `forwardHandle`, `runtimeDir`.
2. **Shared writable disk images** — every boot opens the same `root.qcow2`/`workspace.qcow2` read-write. Two VMs on one qcow2 = corruption. This is the #1 multi-VM blocker.
3. Host port collisions: legacy SLIRP `hostfwd` defaults to `2222` per VM. (Strict-mode guest relay ports 3128/8081/3129/53 are *guest* loopback — they don't collide across VMs.)
4. One IPC contract without a VM id (`shared/ipc.ts`), one `sandbox.config.json`, one `workspaceDir`.
5. Lifecycle coupling: VM dies when the Electron window quits (`before-quit` → `ShutdownCoordinator`).

---

## 2. Locked decisions

| Decision | Choice |
|---|---|
| Daemon lifetime | **Detached, survives UI close.** Auto-spawned by any client if not running. VMs keep running when the Electron window closes. |
| VM model | **Persistent named VMs.** Registry of VMs with id/config/workspace; start/stop/reset/destroy; UI can reconnect to a running VM. |
| Reach | **Local only.** Unix socket (0600) on Linux/macOS, named pipe on Windows. Filesystem permissions are the auth boundary. No network auth surface. |
| Egress topology | **Per-VM `EgressProxy` instance.** Own token, policy, secrets, log per VM. No `EgressProxy` internals change needed. Shared proxy with per-VM identity is a possible later consolidation. |

---

## 3. Target architecture

```
┌─────────────┐  ┌─────────┐  ┌───────────────────┐
│ Electron UI │  │  vb CLI │  │ web UI / CI (later)│
└──────┬──────┘  └────┬────┘  └─────────┬─────────┘
       └───────────────┴─────────────────┘
        typed client SDK (packages/client)
                   │  JSON-RPC + raw streams over Unix socket / named pipe
          ┌────────┴────────┐
          │  valenceboxed   │  headless Node daemon: VM registry, lifecycle,
          │  (daemon)       │  event bus, single-instance lock, auto-spawn
          └────────┬────────┘
   ┌───────────────┴────────────────┐
   │  @valencebox/core (library)    │  VmInstance, VmManager, QemuProcess,
   │  zero Electron imports         │  EgressProxy, HttpShare, mux, qmp, config
   └────────────────────────────────┘
```

### Repo layout

```
packages/
  core/        # @valencebox/core — the engine
    vm-instance.ts   # NEW: owns VmManager + HttpShare + EgressProxy + forwards + runtimeDir for ONE vm
    registry.ts      # NEW: persisted VM catalog
    (moved: qemu.ts, vm-manager.ts, guest-profile.ts, qmp.ts, mux-channel.ts,
           pty-channel.ts, egress-proxy.ts, http-share.ts, port-forwards.ts,
           config.ts, shutdown.ts, workspace.ts, asset-paths.ts → paths.ts)
  daemon/      # valenceboxed — RPC server, event bus, single-instance lock, auto-spawn helper
  client/      # typed SDK shared by Electron + CLI (replaces shared/ipc.ts contract, + vmId)
apps/
  electron/    # window, menu, clipboard, terminal UI — pure frontend, talks SDK→daemon
  cli/         # vb ls/create/start/stop/ssh/logs/reset/rm
```

`vm-instance.ts` is the key refactor: `startVm()` in `main.ts` *is* the per-VM orchestration today. Extracting it into a class makes multi-VM "a `Map<id, VmInstance>` plus admission checks". The mux→proxy/share wiring inside it is already per-VM by construction.

### Daemon contract (JSON-RPC over local socket)

- **Lifecycle:** `vm.create {name, workspaceDir, overrides}` · `vm.start {id}` · `vm.stop {id, force?}` · `vm.destroy {id, purgeDisk?}` · `vm.list` · `vm.get {id}`
- **Streams:** `vm.serial` / `vm.pty` — raw byte streams via a `STREAM <id> <serial|pty>` handshake frame on the same socket, then raw mode. No WebSocket dependency; Electron xterm and `vb ssh` both get a duplex stream.
- **Ops:** `vm.balloon.set/get` · `vm.logs` · `events.subscribe` (per-VM status transitions → event-driven UI list)
- **Host:** `host.info` (accel, total/free mem, running VM count) for admission-control UI

### Detached daemon lifecycle

- **Auto-spawn:** client tries the socket; on failure spawns `valenceboxed` detached (stdio → log file), waits for the socket. Works identically for Electron and CLI.
- **Single instance:** `flock` on lockfile/socket path.
- **Idle policy:** daemon exits after N minutes with 0 VMs and 0 connected clients. VMs running ⇒ daemon stays.
- **Orphan safety:** daemon owns all QEMU children; watchdog (children poll daemon socket, or QEMU `-watchdog`) kills orphaned QEMU if the daemon crashes.
- Optional systemd **user** service later for boot persistence.

### Persistent VM model + disks

Registry: `~/.local/share/valencebox/registry.json` — `{id, name, workspaceDir, createdAt, config overrides, state, hostPorts, baseImageVersion, lastBoot}`.

Per-VM dir `~/.local/share/valencebox/vms/<id>/`:
- `root-overlay.qcow2` — `qemu-img create -f qcow2 -b <base root.qcow2>` at create time. Base images become **read-only** → N VMs share one base safely, creation is instant, `vm.reset` = delete overlay.
- `workspace.qcow2` — copied from base template once, persistent per VM.
- `runtime/` — sockets, fw_cfg files (today's `tmpDir`).

**Base image upgrades:** overlays reference the backing file (store base version/hash in registry, verify at boot). Stale overlay after `npm run images` → warn; `vm.reset` is the upgrade path.

**`qemu-img` gap:** not currently bundled (only `qemu-system-*`). Phase 2 must bundle it via `scripts/build-qemu.sh` (preferred) or find an alternative overlay-creation path.

### Ports

- Strict mode: only port forwards need host allocation → per-VM pool: default SSH forward gets `2222 + index` or OS-assigned and recorded in the registry; `vb ssh <id>` reads it.
- Legacy mode: same allocation feeds `hostfwd`.
- Config evolution: global `sandbox.config.json` keeps host-wide defaults (`accel`, `memMb`, egress defaults); per-VM config stored in the registry entry, seeded from defaults at `vm.create`.

### Resource admission

Daemon enforces max VM count + total memory budget (from `host.info`) before starting a VM.

### Egress

Each `VmInstance` builds its own `EgressRuntimeConfig`: own token, own resolved secrets, own merged global+VM policy, own `proxy.log` in the VM runtime dir. Strict-mode mux streams are inherently per-VM, so injection wiring needs no identity changes.

---

## 4. Migration phases (each independently shippable)

### Phase 1 — Extract `@valencebox/core` (pure plumbing, low risk)
- Introduce workspace packages; move engine files from `sandbox/src/main/` into `packages/core`.
- Replace `asset-paths.ts` Electron usage with **injected paths** (state dir + resources dir passed in by the host app).
- `main.ts` becomes a thin orchestrator consuming core. **Zero behavior change.**
- Existing suites (`test:boot*`, `test:egress*`, `test:qmp`, `test:share`, `test:unit`) ride along nearly untouched — they already instantiate the engine directly, which *is* the core API.
- Land on main before phase 2 to avoid move-conflicts.

### Phase 2 — Multi-VM inside one process
- `VmInstance` class (extract of `startVm()`/shutdown per-VM logic) + `VmRegistry` (persisted catalog).
- Disk overlays (`qemu-img` bundling + base-version check); base images read-only.
- Host port allocation per VM (pool/OS-assigned, recorded in registry).
- Admission control (max VMs, memory budget).
- Electron can still show one VM while the core supports N.
- New gate test: **two-VM boot test** — both boot, isolated workspaces, no disk/port collision.

### Phase 3 — Daemon + SDK
- `valenceboxed`: JSON-RPC server on Unix socket/named pipe, `STREAM` handshake for serial/pty, event bus, auto-spawn + single-instance lock, idle exit, orphan watchdog.
- `packages/client` typed SDK; Electron preload switches from `ipcMain` handlers to SDK→daemon.
- `vb` CLI ships (`ls/create/start/stop/ssh/logs/reset/rm`).
- Delete the old in-process path from Electron main.
- Tests: daemon API over a temp socket; SDK contract test doubles as CLI test.

---

## 5. Open questions (resolve before/at phase 2–3)

1. **PTY/serial fan-out:** single-attach (second client gets "already attached") vs multi-attach broadcast. Recommend **single-attach for v1**.
2. **Workspace uniqueness:** registry should **reject two VMs with the same `workspaceDir`** (unison would fight).
3. **Windows:** named-pipe path + detached-spawn semantics need a real pass; strict mode is Linux-only, so Windows daemon initially runs everything legacy SLIRP.
4. **Config hot-reload:** global config changes apply to **new VMs only** for v1 (no live egress policy reload on running VMs).
5. **State dir naming:** `~/.local/share/valencebox/` (XDG) vs Electron `userData` legacy location; need a one-time migration for existing users' `sandbox.config.json`.

## 6. Risks

- **Disk corruption** if any path still opens base images read-write → enforce read-only base (`snapshot=on` or `-readonly` drive flag) as a belt-and-braces measure.
- **Orphaned QEMU processes** after daemon crash → watchdog is mandatory in phase 3, not optional.
- **Big file-move conflicts** → phase 1 must land on main before feature work continues.
- **Boot test runtime** doubles with the two-VM test → keep it in `test:boot` with `ACCEL=tcg` awareness, or a dedicated `test:multi` script.
