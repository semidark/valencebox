import * as fs from "fs";
import * as net from "net";
import * as path from "path";

/**
 * Guest architecture. Defined in the config schema layer (not in the engine)
 * so config loading never depends on the core — the old `config.ts` →
 * `main/guest-profile` import was a layering inversion (design P1 item 11);
 * `core/guest-profile` re-exports this type.
 */
export type GuestArch = "x86_64" | "aarch64";

// ---- Egress proxy types ----

export type EgressPolicy = "allowlist" | "denylist" | "none";

export interface SecretSpec {
  /** Environment variable name exposed to the guest (with placeholder value). */
  env: string;

  /**
   * Inline secret value (stored in config file — use with caution).
   * If set, this takes priority over `fromEnv`.
   */
  value?: string;

  /**
   * Read the secret value from this host environment variable at app startup.
   * Preferred over inline `value` for security (secret never written to disk).
   */
  fromEnv?: string;

  /**
   * Read the secret value from a file on disk. The path supports `~` for the
   * user's home directory. The file is read at app startup and trailing
   * newlines are stripped. Preferred over inline `value` and `fromEnv` for
   * secrets managed by external tools (e.g. 1password CLI, gpg).
   */
  fromFile?: string;

  /**
   * Host patterns where this secret may be injected.
   * Supports wildcard: `*.openai.com`, `api.github.com`.
   */
  hosts: string[];
}

export interface EgressConfig {
  /** Egress filtering policy. "none" = allow all (but proxy still starts). */
  policy?: EgressPolicy;

  /** Host patterns always allowed (in allowlist mode) or never allowed (in denylist mode). */
  allowHosts?: string[];

  /** Host patterns always denied. Takes priority over allowlist. */
  denyHosts?: string[];

  /** Ports allowed through the proxy. Default [80, 443]. */
  allowPorts?: number[];

  /** If true, bypass all filtering (open egress). Default false. */
  allowAll?: boolean;

  /** Enable MITM TLS interception for secret injection. Default false. */
  enableMitm?: boolean;

  /** Secrets to inject: placeholders in the guest, real values replaced by the proxy. */
  secrets?: SecretSpec[];

  /**
   * Path to a custom CA bundle (PEM) used to verify upstream TLS servers.
   * Supports `~` for the user's home directory. Use this when upstreams present
   * internal/self-signed certificates that should verify without disabling
   * `rejectUnauthorized`. When set, MITM upstream connections verify against
   * this bundle in addition to the system trust store.
   */
  caCertFile?: string;

  /**
   * Maximum number of concurrent connections the proxy will accept.
   * Connections beyond this limit are rejected with 503. Default 256.
   */
  maxConnections?: number;

  /**
   * Maximum requests (or CONNECTs) per client IP per minute. 0 disables rate
   * limiting. Requests beyond the limit are rejected with 429. Default 0.
   */
  rateLimitPerMin?: number;

  /**
   * DROPPED knobs (strict-only, design P1 item 11): `listenHost` and
   * `enforce` no longer exist. The proxy always binds 127.0.0.1 (the guest
   * reaches it through the mux tunnel), and strict containment is the only
   * mode — there is no SLIRP fallback to opt into. Setting either key is a
   * config error (validateNetworkConfig) with a removal message.
   */

  /**
   * Optional corporate/parent HTTP proxy (e.g. `http://proxy.corp.example:8080`,
   * credentials allowed as `http://user:pass@host:port`). When set, EgressProxy
   * dials all upstream connections (CONNECT tunnels, plain-HTTP forwarding,
   * MITM re-encryption) through this proxy via HTTP CONNECT. Host policy and
   * port policy are still enforced before chaining. Only `http://` upstreams
   * are supported. Default: unset (direct upstream connections).
   */
  upstreamProxy?: string;

  /**
   * Hosts that must be dialed DIRECTLY even when `upstreamProxy` is set —
   * the equivalent of the standard `no_proxy` environment variable. Entries
   * are comma/space separated (or a string array) and may be:
   *   - plain hostnames:           `localhost`
   *   - domain suffixes:           `.corp.example` (matches `*.corp.example` and `corp.example`)
   *   - IP literals:               `10.1.2.3`, `::1`
   *   - CIDR ranges (v4 and v6):   `127.0.0.0/8`, `fe80::/10`
   *   - `*` (everything bypasses the upstream proxy)
   *
   * Loopback (`localhost`, `127.0.0.0/8`, `::1`) is always direct — host-local
   * services must never be routed through an external proxy — and cannot be
   * removed. Everything else defaults to chained through the upstream proxy.
   */
  upstreamNoProxy?: string | string[];

  /**
   * PEM certificate (or bundle) installed into the GUEST trust store at boot
   * via fw_cfg. Use this when corporate TLS inspection (e.g. an intercepting
   * proxy) presents certificates the guest must trust, or to provision an
   * internal root CA. Independent of `enableMitm`: when both apply, this file
   * takes precedence for guest delivery. Supports `~` for the home directory.
   */
  guestCaFile?: string;
}

/** Parsed upstream proxy for host-side chaining. */
export interface UpstreamProxy {
  /** Upstream proxy hostname. */
  host: string;
  /** Upstream proxy port. */
  port: number;
  /** Pre-rendered "Basic ..." Proxy-Authorization header value, or undefined. */
  authHeader?: string;
}

/** Parsed no_proxy exception set for upstream proxy chaining. */
export interface UpstreamNoProxySet {
  /** Lowercase domains (leading dot stripped); match host and *.host. "*" = all. */
  domains: string[];
  /** Normalized IP literals (v4/v6, no brackets). */
  ips: string[];
  /** CIDR ranges. */
  cidrs: { family: 4 | 6; prefix: string; bits: number }[];
}

const HOSTNAME_RE = /^[a-z0-9]([a-z0-9-]*[a-z0-9])?(\.[a-z0-9]([a-z0-9-]*[a-z0-9])?)*$/;

function ipv4ToBigInt(ip: string): bigint | null {
  const parts = ip.split(".");
  if (parts.length !== 4) return null;
  let v = 0n;
  for (const p of parts) {
    if (!/^\d{1,3}$/.test(p)) return null;
    const n = Number(p);
    if (n > 255) return null;
    v = (v << 8n) | BigInt(n);
  }
  return v;
}

function ipv6ToBigInt(ip: string): bigint | null {
  // Strip a zone suffix (fe80::1%eth0) and expand "::".
  const bare = ip.split("%")[0];
  if (!bare.includes(":")) return null;
  const halves = bare.split("::");
  if (halves.length > 2) return null;
  const parseGroup = (g: string): number | null =>
    /^[0-9a-fA-F]{1,4}$/.test(g) ? parseInt(g, 16) : null;
  if (halves.length === 2) {
    const head = halves[0] === "" ? [] : halves[0].split(":");
    const tail = halves[1] === "" ? [] : halves[1].split(":");
    if (head.some((g) => parseGroup(g) === null) || tail.some((g) => parseGroup(g) === null)) return null;
    const fill = 8 - head.length - tail.length;
    if (fill < 1) return null;
    const groups = [...head, ...Array<string>(fill).fill("0"), ...tail];
    let v = 0n;
    for (const g of groups) v = (v << 16n) | BigInt(parseInt(g, 16));
    return v;
  }
  const groups = bare.split(":");
  if (groups.length !== 8) return null;
  let v = 0n;
  for (const g of groups) {
    const n = parseGroup(g);
    if (n === null) return null;
    v = (v << 16n) | BigInt(n);
  }
  return v;
}

function ipToBigInt(ip: string): { family: 4 | 6; value: bigint } | null {
  if (net.isIPv4(ip)) {
    const v = ipv4ToBigInt(ip);
    return v === null ? null : { family: 4, value: v };
  }
  if (net.isIPv6(ip)) {
    const v = ipv6ToBigInt(ip);
    return v === null ? null : { family: 6, value: v };
  }
  return null;
}

/**
 * Parse a no_proxy-style exception list for upstream chaining.
 * Throws with a clear message on malformed entries (fail-closed config load).
 */
export function parseUpstreamNoProxy(spec: string | string[]): UpstreamNoProxySet {
  const raw = Array.isArray(spec) ? spec : spec.split(/[,\s]+/);
  const out: UpstreamNoProxySet = { domains: [], ips: [], cidrs: [] };
  for (const entryRaw of raw) {
    const entry = entryRaw.trim().toLowerCase().replace(/^\[/, "").replace(/\]$/, "");
    if (!entry) continue;
    if (entry === "*") {
      out.domains.push("*");
      continue;
    }
    if (entry.includes("/")) {
      const [prefixRaw, bitsRaw] = entry.split("/");
      const bits = Number(bitsRaw);
      const ip = ipToBigInt(prefixRaw);
      if (ip === null || !Number.isInteger(bits) || bits < 0) {
        throw new Error(`egress.upstreamNoProxy: invalid CIDR '${entryRaw.trim()}'`);
      }
      const maxBits = ip.family === 4 ? 32 : 128;
      if (bits > maxBits) {
        throw new Error(`egress.upstreamNoProxy: CIDR '${entryRaw.trim()}' exceeds /${maxBits} for IPv${ip.family}`);
      }
      out.cidrs.push({ family: ip.family, prefix: prefixRaw, bits });
      continue;
    }
    if (ipToBigInt(entry) !== null) {
      out.ips.push(entry);
      continue;
    }
    const domain = entry.replace(/^\./, "");
    if (!HOSTNAME_RE.test(domain)) {
      throw new Error(`egress.upstreamNoProxy: invalid host entry '${entryRaw.trim()}'`);
    }
    out.domains.push(domain);
  }
  return out;
}

/** Loopback entries that are always direct (cannot be overridden). */
export const UPSTREAM_NO_PROXY_LOOPBACK = "localhost,127.0.0.0/8,::1";

/** Strip brackets/port and lowercase a host for no_proxy matching. */
function noProxyHost(host: string): string {
  const h = host.toLowerCase();
  // Bracketed IPv6 ([::1]:8080) — everything inside the brackets is the host.
  if (h.startsWith("[")) {
    const end = h.indexOf("]");
    return end === -1 ? h.slice(1) : h.slice(1, end);
  }
  // Strip a trailing :port when present (bare IPv6 without port has multiple colons).
  if ((h.match(/:/g) ?? []).length === 1) {
    return h.slice(0, h.indexOf(":"));
  }
  return h;
}

/** True when `host` (host[:port], brackets allowed) must bypass the upstream proxy. */
export function matchesUpstreamNoProxy(host: string, set: UpstreamNoProxySet): boolean {
  if (set.domains.includes("*")) return true;
  const h = noProxyHost(host);
  if (set.ips.includes(h)) return true;
  for (const d of set.domains) {
    if (h === d || h.endsWith("." + d)) return true;
  }
  const ip = ipToBigInt(h);
  if (ip !== null) {
    for (const c of set.cidrs) {
      const base = ipToBigInt(c.prefix);
      if (base === null || base.family !== ip.family) continue;
      const bits = BigInt(ip.family === 4 ? 32 : 128);
      const shift = bits - BigInt(c.bits);
      if (ip.value >> shift === base.value >> shift) return true;
    }
  }
  return false;
}

/**
 * Parse an `http://[user:pass@]host:port` upstream proxy URL.
 * Only http CONNECT proxies are supported; anything else throws.
 */
export function parseUpstreamProxy(url: string): UpstreamProxy {
  let parsed: URL;
  try {
    parsed = new URL(url);
  } catch {
    throw new Error(`egress.upstreamProxy: invalid URL '${url}'`);
  }
  if (parsed.protocol !== "http:") {
    throw new Error(`egress.upstreamProxy: only http:// upstream proxies are supported (got '${parsed.protocol}')`);
  }
  if (!parsed.hostname) {
    throw new Error(`egress.upstreamProxy: missing host in '${url}'`);
  }
  const port = parseInt(parsed.port, 10) || 80;
  let authHeader: string | undefined;
  if (parsed.username || parsed.password) {
    const creds = `${decodeURIComponent(parsed.username)}:${decodeURIComponent(parsed.password)}`;
    authHeader = "Basic " + Buffer.from(creds, "utf-8").toString("base64");
  }
  return { host: parsed.hostname, port, authHeader };
}

/**
 * Describes a resolved secret ready for the proxy at runtime.
 * The `value` is the real credential; `placeholder` is what the guest sees.
 */
export interface ResolvedSecret {
  env: string;
  value: string;
  placeholder: string;
  hosts: string[];
}

/**
 * Runtime configuration for the egress proxy, after resolving inline values,
 * reading host environment variables, and generating placeholders.
 */
export interface EgressRuntimeConfig {
  policy: EgressPolicy;
  allowHosts: string[];
  denyHosts: string[];
  allowPorts: number[];
  allowAll: boolean;
  enableMitm: boolean;
  secrets: ResolvedSecret[];
  port: number;
  authToken: string;
  /** Resolved PEM content of the custom upstream CA bundle, or undefined. */
  caCert?: string;
  /** Max concurrent connections accepted by the proxy. */
  maxConnections: number;
  /** Max requests per client IP per minute; 0 = unlimited. */
  rateLimitPerMin: number;
  /** Parsed upstream proxy for host-side chaining (or raw URL; the proxy
   *  constructor parses it), or undefined. */
  upstreamProxy?: UpstreamProxy | string;
  /** Parsed no_proxy exception set (or raw spec); loopback always appended. */
  upstreamNoProxy?: UpstreamNoProxySet | string | string[];
}

// ---- Port forwarding ----

export interface PortForward {
  /**
   * Legacy TCP listener port (1–65535) for the Electron in-process path.
   * Strict-mode workers bind NO TCP listener: forwards are per-VM Unix
   * sockets in the VM runtime dir (design item 28). Optional; when absent
   * the socket name is `ssh` for guestPort 22, else `fwd-<guestPort>`.
   */
  hostPort?: number;
  /** Guest port to forward to (1–65535). */
  guestPort: number;
  /**
   * Socket name: the forward binds `<runtimeDir>/<name>.sock`. Must match
   * ^[a-z0-9-]{1,64}$. Defaults to "ssh" for guestPort 22, else "fwd-<port>".
   */
  name?: string;
  /** Host bind address (legacy TCP path). Default "127.0.0.1" for security. */
  hostIp?: string;
  /** Protocol: "tcp" (default) or "udp". */
  protocol?: "tcp" | "udp";
  /** Optional description. */
  label?: string;
}

// ---- Main app config ----

export interface SandboxAppConfig {
  guest?: GuestArch;
  accel?: "auto" | "kvm" | "hvf" | "whpx" | "tcg";
  workspaceDir?: string;
  memMb?: number;
  smp?: number;
  /**
   * Cooperative-balloon floor per VM in MB (HostConfig key, default 512).
   * Replaces the old `balloonMinMb` (which defaulted to 2048 and made dynamic
   * reclamation impossible); the old key is rejected with a rename message.
   */
  balloonFloorMb?: number;

  /**
   * Outer stop grace in ms (design item 21): QMP powerdown, the guest runs
   * its final unison flush, and only after this window QEMU is killed with
   * reason `grace-timeout`. Default 120000 (2 min); accepted range
   * 1000–600000.
   */
  stopGraceMs?: number;

  /**
   * Set false to disable Chromium GPU acceleration (app.disableHardwareAcceleration()).
   * The renderer only needs the DOM/canvas path (xterm without the WebGL addon),
   * so this is safe on displays where GLX is broken — e.g. SSH-forwarded X
   * sessions missing XFree86-VidModeExtension, where the GPU process otherwise
   * spams "eglGetMscRateANGLE: glXGetMscRateOML failed".
   * Default: true (GPU acceleration enabled).
   */
  gpuEnabled?: boolean;

  /** Egress proxy configuration. Undefined = proxy started with policy=none (all traffic allowed). */
  egress?: EgressConfig;

  /**
   * Port forwarding rules from host to guest (QEMU hostfwd).
   * Each rule creates a listener on the host that forwards connections to the
   * specified guest port.
   *
   * Default when undefined: `[{ hostPort: 2222, guestPort: 22, label: "SSH debug access" }]`.
   * Set to an empty array `[]` to disable all port forwarding (including SSH).
   */
  portForwards?: PortForward[];

  /**
   * Swap the physical Ctrl and Cmd keys for terminal control (macOS).
   *
   * Some macOS users configure their system to swap the physical Ctrl and Cmd
   * keys. When `true`, the terminal treats the physical Ctrl key — which then
   * arrives as `metaKey` — as the terminal-control modifier (Ctrl+A, Ctrl+C,
   * …) and suppresses the physical Cmd key (arriving as `ctrlKey`) so it does
   * not leak control characters. Copy/paste follow the same modifier
   * (physical Ctrl + Shift + C/V).
   *
   * Default `false` (standard macOS layout): physical Ctrl = `ctrlKey` drives
   * terminal control, physical Cmd = `metaKey` is suppressed.
   */
  swapCtrlCmd?: boolean;
}

/**
 * Fail-closed config load error: names the file and, for JSON syntax errors,
 * the parse position. Surfaced to the user verbatim (dialog + log line).
 */
export class ConfigLoadError extends Error {
  constructor(message: string, readonly filePath: string) {
    super(message);
    this.name = "ConfigLoadError";
  }
}

/**
 * Fail-closed app config loader (design P0 item 3).
 *
 * A missing file means "no config" (documented defaults). A file that exists
 * but cannot be read, is not valid JSON, or is not a JSON object THROWS with
 * the file path and parse position — it never silently returns `{}`, because
 * `{}` means "open egress, no policy": a typo'd config must not boot a VM
 * with less containment than the user configured.
 */
export function loadAppConfigFile(root: string): SandboxAppConfig {
  return loadAppConfigFromPath(path.join(root, "sandbox.config.json"));
}

/** Fail-closed load of an EXPLICIT config file path (missing file = `{}`). */
export function loadAppConfigFromPath(p: string): SandboxAppConfig {
  let raw: string;
  try {
    raw = fs.readFileSync(p, "utf8");
  } catch (err: any) {
    if (err && err.code === "ENOENT") return {};
    throw new ConfigLoadError(
      `${p}: cannot read config file: ${err.message}`, p,
    );
  }
  let parsed: unknown;
  try {
    parsed = JSON.parse(raw);
  } catch (err: any) {
    // V8 SyntaxErrors carry "in JSON at position N" — keep it: the user needs
    // the exact spot in the file, not just "invalid JSON".
    const pos = /position (\d+)/.exec(err.message)?.[1];
    const where = pos !== undefined ? ` at position ${pos}` : "";
    throw new ConfigLoadError(
      `${p}: invalid JSON${where}: ${err.message}`, p,
    );
  }
  if (parsed === null || typeof parsed !== "object" || Array.isArray(parsed)) {
    throw new ConfigLoadError(
      `${p}: config must be a JSON object (got ${Array.isArray(parsed) ? "array" : typeof parsed})`, p,
    );
  }
  const cfg = parsed as SandboxAppConfig;
  // Light shape checks (full schema validation is P1 item 11's validator).
  // These catch the dangerous typos: a mangled `egress` block must not boot
  // with policy=none, and a mangled `portForwards` must not silently drop.
  if (cfg.egress !== undefined && (cfg.egress === null || typeof cfg.egress !== "object" || Array.isArray(cfg.egress))) {
    throw new ConfigLoadError(`${p}: "egress" must be an object`, p);
  }
  if (cfg.portForwards !== undefined && !Array.isArray(cfg.portForwards)) {
    throw new ConfigLoadError(`${p}: "portForwards" must be an array`, p);
  }
  return cfg;
}

/**
 * Host-level config source precedence (design "HostConfig"): `--config` flag >
 * VALENCEBOX_CONFIG env > `<state-dir>/sandbox.config.json`. Fail-closed like
 * every other config read; returns the source path for error messages.
 */
export function resolveAppConfig(opts: { configFlag?: string; stateDir: string }): {
  cfg: SandboxAppConfig;
  source: string;
} {
  const p =
    opts.configFlag ?? process.env.VALENCEBOX_CONFIG ?? path.join(opts.stateDir, "sandbox.config.json");
  return { cfg: loadAppConfigFromPath(p), source: p };
}

/**
 * Fail-closed network config validation. Runs on the loaded config (not the
 * silent JSON fallback) before the VM is started. Throws with a clear message
 * when the configuration cannot be honored — the VM refuses to start.
 *
 * Strict-only (design P1 item 11): the dropped knobs (`egress.listenPort`,
 * `egress.listenHost`, `egress.enforce`, `balloonMinMb`) are rejected with
 * actionable removal/rename messages, and UDP port forwards are always a
 * config error (strict mode has no UDP path).
 */
export function validateNetworkConfig(cfg: SandboxAppConfig): void {
  const egress = cfg.egress as (EgressConfig & Record<string, unknown>) | undefined ?? {};

  for (const dropped of ["listenPort", "listenHost", "enforce"] as const) {
    if (egress[dropped] !== undefined) {
      throw new Error(
        `egress.${dropped} is no longer supported: strict network containment is the only mode ` +
        `(the proxy binds 127.0.0.1 and all guest egress rides the mux tunnel). ` +
        `Remove "egress.${dropped}" from sandbox.config.json.`
      );
    }
  }

  if ((cfg as Record<string, unknown>).balloonMinMb !== undefined) {
    throw new Error(
      `balloonMinMb was renamed to balloonFloorMb (default 512). ` +
      `Replace "balloonMinMb": ${JSON.stringify((cfg as Record<string, unknown>).balloonMinMb)} ` +
      `with "balloonFloorMb" in sandbox.config.json.`
    );
  }

  for (const fwd of cfg.portForwards ?? []) {
    if ((fwd.protocol ?? "tcp") !== "tcp") {
      throw new Error(
        `protocol: "udp" port forwards are not supported: strict network containment has no UDP path ` +
        `(guestPort ${fwd.guestPort}${fwd.hostPort !== undefined ? `, hostPort ${fwd.hostPort}` : ""}). Remove the rule.`
      );
    }
    // Fail-closed shape checks: a mangled forward must abort startup, not
    // silently bind nothing (item 28: the socket name is the forward's
    // identity, so it must be a safe file-name component).
    if (!Number.isInteger(fwd.guestPort) || fwd.guestPort < 1 || fwd.guestPort > 65535) {
      throw new Error(`portForwards: guestPort must be an integer 1-65535 (got ${JSON.stringify(fwd.guestPort)}).`);
    }
    if (fwd.hostPort !== undefined && (!Number.isInteger(fwd.hostPort) || fwd.hostPort < 1 || fwd.hostPort > 65535)) {
      throw new Error(`portForwards: hostPort must be an integer 1-65535 when present (got ${JSON.stringify(fwd.hostPort)}).`);
    }
    if (fwd.name !== undefined && !/^[a-z0-9-]{1,64}$/.test(fwd.name)) {
      throw new Error(
        `portForwards: name must match ^[a-z0-9-]{1,64}$ (got ${JSON.stringify(fwd.name)}); ` +
        `it names the forward's Unix socket in the VM runtime dir.`
      );
    }
  }

  if (egress.upstreamProxy !== undefined) {
    // Parse eagerly so a bad URL fails at config load, not on first request.
    parseUpstreamProxy(egress.upstreamProxy);
  }

  if (egress.upstreamNoProxy !== undefined) {
    // Parse eagerly so malformed entries fail at config load.
    parseUpstreamNoProxy(egress.upstreamNoProxy);
  }
}
