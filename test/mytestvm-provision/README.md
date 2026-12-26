# mytestvm — persisted as a disposable, reproducible ValenceBox VM

The live `mytestvm` (2026-12-18) was hand-built: apt deltas, nvm + Node
v26.15.1, a working opencode v2.6.7 with providers/MCP servers, and the
searxng-mcp + playwright-mcp wrappers. This directory freezes that state as a
cloud-init seed + a VM config so a recreate boots into the same setup.

## Layering: seed = interim repro, base = durable fix

This seed is an **interim reproduction mechanism**, not the place where
product defects get fixed. The layering contract is:

> **any stock base image + this seed == mytestvm**

- **Base image (`guest/Dockerfile` → `scripts/build-guest.sh` →
  `stage/images/root.qcow2`) is the durable fix location.** It is
  hash-pinned and shared by every VM, so defects that cost *every* VM
  (minimized state, broken host keys) belong there, fixed once at image
  build time.
- **The seed works around base defects only until the base is fixed.** The
  provisioner's unminimize and host-key steps are guarded no-ops against
  fixed bases (flavor `ubuntu24.04-unminimized-*`: unminimize baked in,
  host keys regenerated at build time) and still do the real work against
  older bases — the contract above must keep holding for both.
- When the seed works around a base defect, **file the real fix against the
  base build**, then demote the seed step to a guarded fallback. Do not let
  the seed become the permanent home for a product fix.

## Files

| File | Purpose |
|---|---|
| `cloud-init-mytestvm.yaml` | NoCloud user-data: writes the payloads + installs a systemd oneshot that runs the provisioner once the mux egress relay is up. **No secrets.** |
| `provision-opencode.sh` | Idempotent provisioner (apt delta → nvm/node → searxng build → @playwright/mcp + chromium → opencode v2.6.7 sha-pinned → PATH wiring → smoke). Logs to `/root/valencebox-provision.log`; re-run with `bash /root/valencebox-provision.sh`. |
| `valencebox-provision.service` | The systemd oneshot wrapper (`After=valencebox-mux.service`). |
| `mytestvm.sandbox.config.json` | Recreate VM config: mem/smp, egress (MITM + 4 **host-driven** secrets: env → `~/.secrets/*.key` → hosts), port forwards, balloon floor. Maps 1:1 to the live `meta.json`. |
| `payload/` | Byte-exact artifacts pulled from the live guest (`opencode.json`, `cli.json`, wrappers, searxng sources + lock). `service.json` is deliberately **not** included — opencode regenerates it on first launch. |
| `build-cloud-init.py` | Regenerates `cloud-init-mytestvm.yaml` from `payload/` (+ the two scripts above). Run after editing any payload. |
| `recreate-mytestvm.sh` | Dry-run by default; `--go` executes. `--id <name>` for a clone; `--scratch` uses a throwaway registry under `/tmp/opencode/vb-repro`. |

## Recreate

```sh
bash recreate-mytestvm.sh            # dry run: exact commands
bash recreate-mytestvm.sh --go       # real registry: rm is NOT included (do it manually first)
```

Manual, for the real swap (host workspace `/home/semidark/Projects/test` is
canonical and survives):

```sh
vb --config mytestvm.sandbox.config.json rm mytestvm --yes
vb --config mytestvm.sandbox.config.json \
   create mytestvm --workspace /home/semidark/Projects/test \
   --mem-mb 4096 --cpus 2 --workspace-mb 10240 \
   --user-data cloud-init-mytestvm.yaml
vb start mytestvm
```

First boot runs the provisioner (apt + nvm/node + opencode tarball + chromium
≈ several minutes; on a `ubuntu24.04-unminimized-*` base the old ~7 min
unminimize burst is gone — the step detects the resolved base and skips).
Watch/steer:

```sh
vb ssh mytestvm -- "tail -f /root/valencebox-provision.log"
```

## Ops notes (steering a scratch registry)

The `vb` CLI resolves the registry through `--state-dir`/`--runtime-dir`
**each call**, and the `__sshbridge` ProxyCommand re-inherits them. When
working on the throwaway scratch registry, pass **both** flags (or set
`VALENCEBOX_STATE_DIR` + `VALENCEBOX_RUNTIME_DIR`) on **every** verb —
including `ls`:

```sh
VB_OPTS="--state-dir /tmp/opencode/mytestvm-repro/state --runtime-dir /tmp/opencode/mytestvm-repro/runtime"
vb $VB_OPTS ls                     # sees the live worker -> won't reap
vb $VB_OPTS ssh repro -- '…'       # writes the correct ProxyCommand
```

Footguns we hit replaying this:

- **`vb ls` with only `--state-dir`** cannot see the VM's live worker,
  classifies its real QEMU as an orphan and **kills it** (this looked like
  "QEMU dies right after login"). Always pass both dirs; never run a
  default-registry `ls` against a scratch VM.
- **`pgrep -f "qemu-system…"`** self-matches the wrapping shell. Prefer
  `ps -eo pid,etime,cmd | grep '…' | grep -v grep`, or the exact binary path.
- **`vb ssh` silently hangs when the guest `sshd` is down.** The bridge
  connects to `<runtime>/ssh.sock`, then waits on the guest's mux relay —
  no output until the guest sshd answers. If it hangs, check the guest with
  `vb $VB_OPTS attach repro` + `systemctl status ssh.service` instead.
- **`attach` is read-only-ish one-shot**: run bounded diagnostics through it
  (`vb … attach repro` with piped commands + a `timeout`), never long-lived
  interactive sessions that hold the single-attach slot.

## Known base-image quirks

Two of these are **fixed in the base** (durable layer, see "Layering" above);
the seed keeps guarded fallbacks so it still reproduces mytestvm on older
bases.

- **(fixed in base `ubuntu24.04-unminimized-*`; seed fallback otherwise)**
  Older stage bases ship **0-byte `/etc/ssh/ssh_host_*_key`** files, so
  `sshd` fails ("no hostkeys available"). The base build now deletes every
  shipped key and runs `ssh-keygen -A`; against an old base
  `provision-opencode.sh` detects the empty keys, regenerates them and
  restarts `ssh.service` (`valencebox-provision.service` is ordered after
  `ssh.service` for this). Against a fixed base the step logs
  `host keys already present` and does nothing.
- **(fixed in base `ubuntu24.04-unminimized-*`; seed fallback otherwise)**
  Older bases are **minimized** (dpkg doc-excludes, `man` diverted), so
  `unminimize` has to run — ~7 minutes per VM at first boot, dominated by
  the `linux-image-*` postinst its `apt-get upgrade` drags in. The base
  build now runs unminimize once (kernel set apt-mark held); the seed step
  detects the resolved state (no dpkg excludes, `man` undiverted) and skips
  in milliseconds, or runs the real unminimize against an old base.
- The **minimal base lacks `libatomic1`**, which Node 26 needs
  (`node: error while loading shared libraries: libatomic.so.1`). It is part
  of the provisioner's apt delta — do not drop it when trimming package lists.
- The provisioner **sources `/etc/profile.d/valencebox-proxy.sh`** (the per-VM
  authenticated proxy `valencebox:TOKEN@127.0.0.1:3128`) instead of overriding
  it — an unauthenticated `127.0.0.1:3128` gets `407` from the host
  EgressProxy and the relay check misreports "relay never came up". The
  script logs only *whether* the proxy env is set, never the token.
- The nvm bootstrap installs nvm from its **release tarball via curl** (5×
  retries), not the official `install.sh`: the installer's `git clone` path
  failed silently under the systemd service on this base (worked
  interactively, zero git output reached the log), while plain curl is proven
  reliable through the mux relay. The tarball path appends the `NVM_DIR`
  lines to `/root/.bashrc` itself.
- The scratch registry lives under `/tmp` and **does not survive a host
  reboot** (tmpfs/tmpfiles). After a reboot the VM and its state are gone —
  recreate with `recreate-mytestvm.sh --scratch --go` (or the manual
  `create --user-data` + `start` from this README) rather than hunting for it.
- Provisioning is **re-runnable**: `bash /root/valencebox-provision.sh`
  short-circuits completed steps via `/root/.valencebox-provisioned*` markers
  (per-step) — confirmed idempotent on `repro`.

## How the VM works afterwards

- Secret envs are injected by the host per `mytestvm.sandbox.config.json`
  (`psbx-sec-*` placeholders in `/etc/profile.d/valencebox-secrets.sh`,
  MITM-injected at request time) — opencode.json references `{env:…}` and
  resolves them at runtime. Nothing secret lives in this directory.
- Debug SSH key is the current `stage/images/vm-debug` (baked into the base
  image) — `vb ssh mytestvm` works immediately.
- `vb rebuild` discards custom seed user-data (default cloud-config only) —
  always recreate via `rm` + `create --user-data`, never `rebuild`, to keep
  the provisioned stack.

## Pins (frozen 2026-12-26)

node `v26.15.1` (nvm `v0.42.0`) · `@playwright/mcp@0.0.88` (chromium via its
bundled `playwright-core`) · opencode `v2.6.7` (`opencode-linux-x64.tar.gz`,
sha256 `528ca8f31e1260ac12e3a1898227637fec5254fd0286f0b56dbe740b8ba87217`) ·
searxng-mcp rebuilt from embedded sources (lock file pins deps).
