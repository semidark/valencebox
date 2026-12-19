# `vb` — the ValenceBox CLI

`vb` is the scriptable client for ValenceBox's multi-VM engine. There is **no
central daemon**: every running VM is owned by its own detached worker process
(`dist/core/worker-main.js`), spawned by whichever client starts it (`vb` or
the Electron app — same code path, `src/core/client.ts`). Clients talk to a
worker over its per-VM Unix socket using the framed, versioned RPC
(`docs/mux-protocol.md`). VMs outlive every client: closing a terminal or the
Electron window never stops a VM.

The Electron app is one client among equals; `vb` is the other. The directory
under the state dir **is** the registry — enumerating it lists the VMs,
deleting a VM directory removes the VM, and there is no central registry file
that can drift from reality.

## Install (dev-only for now)

Packaging does not exist yet. Until it does, `vb` is a dev tool: build the
package and either link it or invoke it directly.

```sh
cd sandbox
npm run build
npm link        # installs the `vb` bin entry (dist/cli/vb.js) on your PATH
# — or, without linking:
node dist/cli/vb.js ls
npx vb ls       # when the package is available via npx
```

**Node pin:** workers run under a system Node — never the Electron binary and
never `ELECTRON_RUN_AS_NODE`. The pin is **Node 24 LTS**, declared in
`package.json` `engines` with `engine-strict=true` (advisory `engines` alone
is not enforcement). If the shell cannot find a system `node` on `PATH`
(Electron case), set `VALENCEBOX_NODE=/path/to/node`.

## Global flags and environment

| Flag | Env fallback | Meaning |
|---|---|---|
| `--state-dir <dir>` | `VALENCEBOX_STATE_DIR` | Registry root (default: `~/.local/share/valencebox`, `%LOCALAPPDATA%\valencebox` on Windows) |
| `--runtime-dir <dir>` | `VALENCEBOX_RUNTIME_DIR` | Short-path runtime root for sockets (default: `$XDG_RUNTIME_DIR/valencebox`) |
| `--resources-root <dir>` | `VALENCEBOX_RESOURCES_ROOT` | Staged QEMU tree (`qemu/<platform>/…`) |
| `--images-root <dir>` | `VALENCEBOX_IMAGES_ROOT` | Base image sources (`root.qcow2`, `vmlinuz.bin`, `initramfs.bin`) |
| `--config <file>` | `VALENCEBOX_CONFIG` | Host config file; precedence `--config` > `VALENCEBOX_CONFIG` > `<state-dir>/sandbox.config.json` |
| `-y` / `--yes` | — | Non-interactive confirmation for every gate |

Flags work before or after the verb (`vb --state-dir X ls` ≡ `vb ls --state-dir X`).
Config loading is **fail-closed**: a broken file aborts with the path and
parse position instead of silently booting with open egress.

## Exit-code contract (asserted by `npm run test:cli`)

| Code | Meaning | Override |
|---|---|---|
| 0 | success, or no-op (`stop` of a stopped VM) | — |
| 1 | generic error (bad args, unknown verb, gate refusal) | — |
| 2 | base-image hash mismatch | `--allow-base-mismatch` |
| 3 | free-disk floor not met (10 GiB) | — |
| 4 | workspace conflict: same or nested dir as another VM | — |
| 5 | VM already running/starting | — |
| 6 | worker protocol-version mismatch | stop the worker (`vm.stop` stays available) |

Every confirmation and gate has a non-interactive path (`--yes`); gates **fail
closed** when stdin is not a TTY (a script never silently gets an interactive
prompt it cannot answer).

## Verbs

```text
vb ls                                   list VMs: id, state, egress policy, resources, workspace
vb create <id> [--workspace <dir>]      create a VM (overlay over the content-addressed base)
        [--mem <MiB>] [--cpus <n>] [--workspace-mb <MiB>]
        [--egress none | allowlist:h1,h2[,...]] [--user-data <cloud-init path>]
        [--guest x86_64|aarch64] [--yes]
vb start <id> [--allow-base-mismatch]   spawn the detached worker and wait for its socket
vb stop <id>                            graceful stop; waits out the stop grace window
vb attach <id>                          interactive serial console (raw TTY when available)
vb ssh <id> [-- ssh args…]              ssh over the VM's ssh.sock via the internal bridge
vb __sshbridge <id> [forward]           internal: bridge stdio ↔ <runtime>/<forward>.sock
vb logs <id> [file] [-f]                list / print / follow per-VM logs (worker.log, proxy.log…)
vb rebuild <id> --yes                   discard overlay + workspace disk, re-materialize from the
                                        base (a running VM is stopped first)
vb rm <id> [--yes]                      delete the VM directory (host workspace is NEVER touched)
vb doctor [--repair]                    reconcile pass + overlay checks + stale-runtime cleanup
```

`vb ls` shows one line per VM, e.g.:

```text
web	running	allowlist(2)	1024MiB/2cpu	/home/you/src/web
dev	stopped(user-stop)	OPEN (policy none)	4096MiB/2cpu	/home/you/src/dev
```

Enumeration is also the v1 **reconcile trigger**: each `vb ls` (and each
Electron refresh) reaps orphaned QEMUs whose worker died (recording
`stopped(worker-crash)`) and reports `foreign-qemu` processes it must never
kill. `vb doctor` runs the same pass plus overlay/base checks. A VM that was
created but never booted shows plain `stopped` — nothing ever ran, so no
crash reason applies.

### Workspace rules

- Every VM needs a **disjoint** host workspace: same-dir or nested workspaces
  are refused with exit 4 (the host dir is the canonical copy of the project —
  two VMs sharing one would corrupt each other's sync).
- Workspaces outside `<state-dir>/workspaces` pass a confirmation gate
  (`--yes` to confirm non-interactively; non-TTY stdin refuses).
- `vb rm` deletes only the VM directory (overlay, logs, state). The host
  workspace is never modified or deleted.

## State layout

```text
<state-dir>/                      ~/.local/share/valencebox (Linux default)
├── sandbox.config.json           host config (precedence chain above)
├── bases/<sha256>/               content-addressed read-only base images
│   ├── root.qcow2  vmlinuz.bin  initramfs.bin  base-manifest.json
├── workspaces/<id>/              default workspace for VM <id> (if none given)
└── vms/<id>/                     THE registry: one directory per VM
    ├── meta.json                 VmSpec + baseHash + workspaceDir (authoritative)
    ├── overlay.qcow2             per-VM writable diff over the read-only base
    ├── workspace.qcow2           guest /workspace disk (synced cache — rebuildable)
    ├── seed.img                  cloud-init NoCloud seed
    ├── state/                    last-exit marker, pidfile/nonce
    └── logs/                     worker.log, proxy.log

<runtime-dir>/<id>/               short paths (Unix socket length budget)
├── worker.sock                   control socket (RPC + attach + forwards)
├── qmp.sock  serial.sock  pty.sock  mux.sock
├── ssh.sock                    one per named port forward (<name>.sock)
└── host-config.json            HostConfig handed to the worker at spawn
```

## Socket trust model

`worker.sock` and the forward sockets are **mode 0600, same-uid only**: the
OS file permissions are the authentication. Any process running as your user
can control your VMs (start/stop/attach/forward) — there is no separate
credential. On shared or multi-user hosts, treat your uid as the security
boundary: do not run ValenceBox on accounts you do not trust, and keep the
state and runtime dirs private (they are created 0700). The sockets carry the
mux framing with a protocol version; a client whose version does not match
gets the mismatch error (exit 6) — except `vm.stop`, which always works so a
mismatched worker can never become uncontrollable.

## SSH access

Port forwards on worker VMs use **socket inversion**: no host TCP listener.
Each named forward binds `<runtime-dir>/<id>/<name>.sock`. `vb ssh` bridges
your ssh client's stdio to that socket:

```sh
vb ssh web                      # ≈ ssh root@web, but over the tunnel
vb ssh web -- -p 2222           # extra args pass through after `--`
```

For plain `ssh`/`scp`/`rsync`/git integration, use the ProxyCommand in
`~/.ssh/config`:

```sshconfig
Host vb-web
    HostName vb-web
    User root
    IdentityFile ~/Projects/valencebox/sandbox/images/vm-debug
    StrictHostKeyChecking no
    UserKnownHostsFile /dev/null
    ProxyCommand vb __sshbridge web ssh
```

```sh
ssh vb-web                      # or: rsync -e ssh ./src/ vb-web:/workspace/
```

The `vm-debug` key is baked into the guest image's
`/root/.ssh/authorized_keys` — it is a debug credential, present by design;
remove the forward (`portForwards: []`) if you do not want it.

## Stop semantics — what is lost, when

A VM's **disk state persists** across stop/start: the overlay qcow2 keeps
every guest write. What is *not* persistent: RAM and running processes
(snapshots are not implemented).

| Event | Recorded state | What is lost |
|---|---|---|
| `vb stop` (guest exits within grace) | `stopped(user-stop)` | RAM, running processes. The guest's shutdown runs the final workspace-sync flush, so synced-and-flushed edits are on the host. Anything unflushed at that instant is lost. |
| `vb stop` (grace expired) | `stopped(grace-timeout)` | Same, plus the final flush may not have completed: the QEMU process is killed like a power cut. The overlay may need fsck on next boot. |
| stop while still booting | `stopped(user-stop)` | Boot cancel; nothing beyond the overlay. |
| worker killed/crashes | `stopped(worker-crash)` (recorded by the next reconcile) | QEMU is reaped without guest shutdown — treat as power loss: unsynced guest edits and possibly unflushed filesystem state are lost. |
| `vb rm` | directory gone | Overlay and VM state deleted. The **host workspace is never touched**. |

The stop grace defaults to **120 s** (`stopGraceMs` in the host config or the
VM spec) — long enough for a guest shutdown with a final unison pass. `vb stop`
blocks until the VM reaches a terminal state so scripts can sequence on it;
the Electron UI does not block and just shows `stopping`.

The host directory is canonical: guest edits become durable on the host only
after a sync pass succeeds (poll-based unison over the mux tunnel). Neither
stop path guarantees lossless sync of the last seconds of work.

## Networking constraints (strict containment)

The guest has **no NIC**: `-nic none`, no SLIRP, **no UDP, no ICMP** — TCP
only, and only through the host-side proxy/share tunnel. `protocol: "udp"`
port forwards are rejected at config load (fail-closed). See
`docs/NET-CONTAINMENT.md` and `docs/CONFIG.md`.
