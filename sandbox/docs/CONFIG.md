# Configuring the Sandbox — `sandbox.config.json`

The sandbox is configured with a single JSON file. All keys are optional;
anything absent falls back to the defaults documented here.

**Location precedence** (identical for `vb` and the Electron shell):

1. `--config <file>` flag (`vb`)
2. `VALENCEBOX_CONFIG` environment variable
3. `<state-dir>/sandbox.config.json` — e.g. `~/.local/share/valencebox/sandbox.config.json` on Linux

The Electron user-data location (`~/.config/valencebox/`,
`~/Library/Application Support/valencebox/`, `%APPDATA%\valencebox\`) remains
a **compatibility fallback read only by the Electron shell** when nothing above
exists. Prefer the state-dir location: it is the one `vb` reads.

> **The file must be strict JSON** — no comments, no trailing commas. Loading
> is **fail-closed**: a syntax error, an unknown key, or a dropped knob aborts
> startup with a clear error instead of silently restoring defaults. Validate
> with `python3 -m json.tool sandbox.config.json` (or an editor) before saving.

The config is read when a client starts a VM: the resolved `HostConfig` is
written to the VM's runtime dir and handed to the worker at spawn. Changing
the file affects **new starts**, not running VMs.

## Full annotated example

```jsonc
{
  // ── VM ────────────────────────────────────────────────────────────────
  "guest": "x86_64",              // "x86_64" | "aarch64" (default: auto-select)
  "accel": "auto",                // "auto" | "kvm" | "hvf" | "whpx" | "tcg"
  "memMb": 4096,                  // guest RAM (default for new VMs; per-VM meta.json wins)
  "smp": 2,                       // guest vCPUs
  "stopGraceMs": 120000,          // graceful stop grace before QEMU is killed (1s–600s)
  "balloonFloorMb": 512,          // memory-balloon floor
  "workspaceDir": "/home/you/src/project", // default workspace for new VMs (absolute path; JSON: no ~)
  "gpuEnabled": true,             // false disables Chromium GPU accel (broken GLX hosts)
  "swapCtrlCmd": false,           // macOS: swap physical Ctrl/Cmd for terminal control

  // ── Egress / networking ───────────────────────────────────────────────
  "egress": {
    "policy": "allowlist",        // "allowlist" | "denylist" | "none"
    "allowHosts": ["pypi.org", "*.pythonhosted.org"],
    "denyHosts": [],
    "allowPorts": [80, 443],      // [] = any port
    "allowAll": false,            // bypass host filtering (policy only)
    "enableMitm": false,          // TLS interception for secret injection
    "maxConnections": 256,
    "rateLimitPerMin": 0,         // per client IP; 0 = unlimited
    "secrets": [                  // placeholders in the guest, real values host-side
      { "env": "GITHUB_TOKEN", "fromEnv": "GH_TOKEN_ON_HOST", "hosts": ["*.github.com"] }
    ],
    "caCertFile": "~/corp-ca-bundle.pem",   // PEM to verify UPSTREAM TLS against
    "guestCaFile": "/etc/pki/corp-root.pem",// PEM installed INTO the guest trust store
    "upstreamProxy": "http://proxy.corp.example:8080", // host-side chaining
    "upstreamNoProxy": "localhost, 127.0.0.0/8, ::1, .corp.example" // direct-dial exceptions
  },

  // ── Port forwarding (host → guest; exposed as per-VM Unix sockets) ─────
  "portForwards": [
    { "guestPort": 22, "name": "ssh", "label": "SSH debug access" },
    { "guestPort": 3000, "name": "dev", "label": "dev server" }
  ]
}
```

## VM settings

| Key | Default | Notes |
|---|---|---|
| `guest` | auto | `x86_64` or `aarch64`. Auto-selects aarch64 only on Apple Silicon with ARM assets installed. |
| `accel` | `"auto"` | `kvm` (Linux), `hvf` (Apple Silicon), `whpx` (Windows); `tcg,thread=multi` is appended last as a candidate. Hardware accel on x86-64 runs the `microvm` machine; TCG runs `pc`. Fallback is a candidate, not a guaranteed working boot: machine and CPU arguments are chosen before launch, so macOS auto mode maps bare `tcg` to `microvm` (a mapping gap, not a verified boot path) and HVF startup failure may still fail launch. See `docs/qemu.md`. |
| `memMb` / `smp` | 4096 / 2 | Default guest RAM and vCPUs for **new VMs**; each VM's `meta.json` spec is authoritative once created (`vb create --mem/--cpus` overrides). |
| `stopGraceMs` | 120000 | Graceful stop window (QMP powerdown → guest shutdown with final sync flush → kill). Past the grace the QEMU process is killed and the stop records `stopped(grace-timeout)`. |
| `balloonFloorMb` | 512 | The host may reclaim guest memory down to this floor. (The old name `balloonMinMb` is rejected with a rename message.) |
| `workspaceDir` | `<state-dir>/workspaces/<id>` | Default host workspace for new VMs (each VM's `meta.json` `workspaceDir` is authoritative afterwards; set per-VM with `vb create --workspace`). Use an **absolute path in JSON** — `~` is not expanded for this config value. `node_modules` and `.git` are never synced — run package managers inside the guest. |
| `gpuEnabled` | `true` | Set `false` on hosts with broken GLX (e.g. SSH-forwarded X) to silence GPU-process errors. |
| `swapCtrlCmd` | `false` | macOS terminal key handling. |

## Network mode: strict containment (the only mode)

The VM always boots with `-nic none`. There is no guest NIC, no SLIRP,
**no UDP, no ICMP**. The only guest↔host path is the virtio-serial mux tunnel
(see `docs/NET-CONTAINMENT.md`, protocol in `docs/mux-protocol.md`); all guest
egress is forced through `EgressProxy`, where host policy applies. TCP port
forwards are implemented as host listeners bridged over the tunnel.

The legacy opt-out was deleted (design P1): `egress.enforce`,
`egress.listenPort`, and `egress.listenHost` are **rejected at config load**
with removal messages, and the platform fallback (strict requested on an
unverified platform → SLIRP with a warning) no longer exists — the tunnel is
boot-verified on Linux, macOS and Windows.

**`protocol: "udp"` port forwards are always rejected at startup**
(fail-closed).

## Egress proxy

The proxy runs **inside the VM's worker process** (one worker per running VM;
see `docs/vb-cli.md`). The guest reaches it through the
mux tunnel (its local relay at `127.0.0.1:3128`). Requests must speak the
standard proxy dialect — most tools do this via
`HTTP_PROXY`/`HTTPS_PROXY`, which the guest sets automatically.

| Key | Default | Notes |
|---|---|---|
| `policy` | `"none"` | `"allowlist"`: only `allowHosts` match. `"denylist"`: everything except `denyHosts`. `"none"`: no host filtering (the proxy still authenticates and enforces ports). |
| `allowHosts` / `denyHosts` | `[]` | Hostname patterns: `example.com`, `*.example.com`, `*`. `denyHosts` wins over `allowHosts`. |
| `allowPorts` | `[80, 443]` | Destination ports allowed through the proxy (CONNECT + plain HTTP). |
| `allowAll` | `false` | Skips host filtering only — ports, auth and rate limits still apply. |
| `maxConnections` / `rateLimitPerMin` | 256 / 0 | Concurrency cap and per-client-IP request rate (0 = unlimited). |
| `secrets` | `[]` | See below. |
| `enableMitm` | `false` | TLS interception on secret hosts for placeholder→secret rewriting. Experimental — see `HARDENING.md`. |
| `caCertFile` | — | PEM used to verify upstream TLS (internal CAs). Does not touch the guest. |
| `guestCaFile` | — | PEM installed **into the guest** trust store at boot (fw_cfg). Use for corporate TLS-inspection CAs — without it, HTTPS through an inspecting proxy fails certificate verification inside the guest. Takes precedence over the MITM CA for guest delivery. |
| `upstreamProxy` | — | `http://[user:pass@]host:port`. All EgressProxy upstream dials (CONNECT tunnels, plain HTTP, MITM re-encryption) go through this corporate proxy. Host/port policy is enforced **before** chaining. Only `http://` upstreams. |
| `upstreamNoProxy` | — | no_proxy-style exceptions: targets matching are dialed **directly** even when `upstreamProxy` is set. Comma/space-separated string or array: hostnames, `.suffix.domains`, IP literals, CIDR ranges (`10.0.0.0/8`, `fe80::/10`), or `*`. |

**Loopback is always direct** (`localhost`, `127.0.0.0/8`, `::1`) — it cannot
be routed through an external proxy and is not affected by this setting.

### Corporate network recipe

```jsonc
{
  "egress": {
    "upstreamProxy": "http://proxy.corp.example:8080",
    "upstreamNoProxy": ".corp.example, .corp.internal, 10.0.0.0/8",
    "guestCaFile": "/etc/pki/corp-inspection-root.pem"
  }
}
```

- External names (pypi, apt mirrors, …): guest → tunnel → EgressProxy →
  `proxy.corp.example` (with TLS inspection → `guestCaFile` makes the guest
  trust the inspection certificate chain).
- Internal hosts (`*.corp.example`, `*.corp.internal`, the `10.0.0.0/8`
  intranet): dialed **directly** from the host, bypassing the corp proxy.
- Note: package registries may be blocked by corporate proxy policy itself
  (HTTP 403) — that is outside the sandbox's control; point package managers
  at the approved internal mirror instead.

### Secrets

Each secret is exposed to the guest as `ENV=<placeholder>`; the proxy replaces
the placeholder with the real value only on requests to matching `hosts`:

```jsonc
"secrets": [
  { "env": "GH_PAT", "fromEnv": "GH_PAT_ON_HOST", "hosts": ["*.github.com"] },
  { "env": "API_KEY", "fromFile": "~/secrets/api-key.txt", "hosts": ["api.internal"] },
  { "env": "TOKEN", "value": "inline-not-recommended", "hosts": ["*.example.com"] }
]
```

Prefer `fromEnv`/`fromFile` over `value` — inline values persist in the config
file. See `HARDENING.md` for the trust boundaries (placeholders are not a
compartment boundary; a root guest can always attempt to exfiltrate through
its own requests).

## Port forwards

Host → guest TCP forwards bridged over the mux tunnel (the guest dials
`127.0.0.1:<guestPort>`). Forwards are exposed on the host via **socket
inversion**: no host TCP listener. Each named forward binds a per-VM Unix
socket `<vm runtime dir>/<name>.sock` (mode 0600). Reach it with the `vb`
bridge (`ProxyCommand='vb __sshbridge <vm-id> ssh'`, used by `vb ssh`) —
`nc -U` does not exist on Windows, hence the bridge. The Electron app uses the
same worker path; its in-process TCP listener was deleted with the P3 repoint.

| Key | Default | Notes |
|---|---|---|
| `guestPort` | required | 1–65535. |
| `name` | `ssh` for 22, else `fwd-<guestPort>` | Socket name; `^[a-z0-9-]{1,64}$`, unique per VM. |
| `hostPort` | — | **Ignored** (legacy key from the deleted in-process TCP path; still accepted). |
| `hostIp` | — | **Ignored** (same). |
| `protocol` | `"tcp"` | `"udp"` is **rejected** (fail-closed; strict-only has no UDP path). |
| `label` | — | Display/log label. |

Default when the key is absent:
`[{ "hostPort": 2222, "guestPort": 22, "name": "ssh", "label": "SSH debug access" }]`.
Set `[]` to disable all forwards.

SSH into a running VM with the baked-in debug key — via `vb`:

```sh
vb ssh <vm-id>
```

or with a plain `ssh` client through the bridge (see `docs/vb-cli.md` for a
full `~/.ssh/config` recipe):

```sh
ssh -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
    -i sandbox/images/vm-debug \
    -o ProxyCommand='vb __sshbridge <vm-id> ssh' root@<vm-id>
```

## Not configurable (fixed by design)

- Mux relay ports inside the guest: `3128` (egress proxy), `8081` (share).
- The WebDAV share token and proxy token are per-run random values; the proxy
  always binds `127.0.0.1` on the host side (OS-assigned port).
- Snapshot save/restore is not implemented (the v86-era `saveSnapshot` IPC
  surface was deleted; a QMP-based proposal is the future path).
