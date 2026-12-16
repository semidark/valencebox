# Configuring the Sandbox — `sandbox.config.json`

The sandbox is configured with a single JSON file in the Electron user-data
directory. All keys are optional; anything absent falls back to the defaults
documented here.

- **Linux:** `~/.config/valencebox/sandbox.config.json`
- **macOS:** `~/Library/Application Support/valencebox/sandbox.config.json`
- **Windows:** `%APPDATA%\valencebox\sandbox.config.json`

> **The file must be strict JSON** — no comments, no trailing commas. Loading
> is **fail-closed**: a syntax error, an unknown key, or a dropped knob aborts
> startup with a clear error instead of silently restoring defaults. Validate
> with `python3 -m json.tool sandbox.config.json` (or an editor) before saving.

Restart the app after changing the file — config is read at startup only.

## Full annotated example

```jsonc
{
  // ── VM ────────────────────────────────────────────────────────────────
  "guest": "x86_64",              // "x86_64" | "aarch64" (default: auto-select)
  "accel": "auto",                // "auto" | "kvm" | "hvf" | "whpx" | "tcg"
  "memMb": 4096,                  // guest RAM
  "smp": 2,                       // guest vCPUs
  "balloonFloorMb": 512,          // memory-balloon floor
  "workspaceDir": "/home/you/src/project", // absolute path (JSON: no ~ expansion)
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

  // ── Port forwarding (host → guest) ────────────────────────────────────
  "portForwards": [
    { "hostPort": 2223, "guestPort": 22, "label": "SSH debug access" },
    { "hostPort": 8080, "guestPort": 3000, "label": "dev server" }
  ]
}
```

## VM settings

| Key | Default | Notes |
|---|---|---|
| `guest` | auto | `x86_64` or `aarch64`. Auto-selects aarch64 only on Apple Silicon with ARM assets installed. |
| `accel` | `"auto"` | `kvm` (Linux), `hvf` (Apple Silicon), `whpx` (Windows); `tcg,thread=multi` is appended last as a candidate. Hardware accel on x86-64 runs the `microvm` machine; TCG runs `pc`. Fallback is a candidate, not a guaranteed working boot: machine and CPU arguments are chosen before launch, so macOS auto mode maps bare `tcg` to `microvm` (a mapping gap, not a verified boot path) and HVF startup failure may still fail launch. See `docs/qemu.md`. |
| `memMb` / `smp` | 4096 / 2 | Guest RAM and vCPUs. |
| `balloonFloorMb` | 512 | The host may reclaim guest memory down to this floor. (The old name `balloonMinMb` is rejected with a rename message.) |
| `workspaceDir` | userData dir | Host directory served to the guest as `/workspace` (canonical side of the sync). Use an **absolute path in JSON** — `~` is not expanded for this config value (set it via the shell `WORKSPACE_DIR=~/…` env instead). `node_modules` and `.git` are never synced — run package managers inside the guest. |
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

The proxy runs in the Electron main process. The guest reaches it through the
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
`127.0.0.1:<guestPort>`). How the forward is exposed on the host depends on
the engine path:

- **Worker (registry) VMs — socket inversion (design item 28):** no host TCP
  listener at all. Each forward binds a per-VM Unix socket
  `<vm runtime dir>/<name>.sock` (mode 0600). Reach it with the `vb` bridge
  (`ProxyCommand='vb __sshbridge <vm-id> ssh'`, used by `vb ssh`) — `nc -U`
  does not exist on Windows, hence the bridge.
- **Electron app (in-process engine, until the P3 repoint):** legacy TCP
  listeners on `hostIp:hostPort` (`ssh -p 2222 root@127.0.0.1`).

| Key | Default | Notes |
|---|---|---|
| `guestPort` | required | 1–65535. |
| `name` | `ssh` for 22, else `fwd-<guestPort>` | Socket name for worker VMs; `^[a-z0-9-]{1,64}$`, unique per VM. |
| `hostPort` | — | Legacy TCP port (Electron path only); 1–65535 when present. |
| `hostIp` | `"127.0.0.1"` | Bind address for the legacy TCP listener (`0.0.0.0` exposes to the network). |
| `protocol` | `"tcp"` | `"udp"` is **rejected** (fail-closed; strict-only has no UDP path). |
| `label` | — | Display/log label. |

Default when the key is absent:
`[{ "hostPort": 2222, "guestPort": 22, "name": "ssh", "label": "SSH debug access" }]`.
Set `[]` to disable all forwards. If another service already owns the
host port, pick a different one (e.g. 2223):

```jsonc
{ "portForwards": [{ "hostPort": 2223, "guestPort": 22, "label": "SSH debug" }] }
```

SSH into the running VM with the baked-in debug key:

```sh
ssh -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
    -i sandbox/images/vm-debug -p 2223 root@127.0.0.1
```

## Not configurable (fixed by design)

- Mux relay ports inside the guest: `3128` (egress proxy), `8081` (share).
- The WebDAV share token and proxy token are per-run random values; the proxy
  always binds `127.0.0.1` on the host side (OS-assigned port).
- Snapshot save/restore is not implemented (the v86-era `saveSnapshot` IPC
  surface was deleted; a QMP-based proposal is the future path).
