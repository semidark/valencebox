// VmSpec + HostConfig: the security/launch policy that used to live in the
// Electron main process, moved into the core so every client (Electron shell,
// the P3 `vb` CLI, P2 workers) shares one resolution path (design P1 item 11).
//
// Both shapes are versioned and serializable: HostConfig is the host-level
// resolved config; VmSpec is the per-VM resolved config that P2 persists into
// `meta.json`. Secrets are carried as REFERENCES only (fromEnv/fromFile) —
// resolved values are never persisted, only produced at boot.

import * as crypto from "crypto";
import * as fs from "fs";
import * as os from "os";
import * as path from "path";
import {
  EgressConfig,
  EgressRuntimeConfig,
  PortForward,
  ResolvedSecret,
  SandboxAppConfig,
  GuestArch,
  parseUpstreamProxy,
} from "../config";
import { resolveSecrets, generatePlaceholder } from "./egress-proxy";

export const HOST_CONFIG_VERSION = 1;
export const VM_SPEC_VERSION = 1;

/** Balloon floor default (design decision C18): 512 MB. */
export const DEFAULT_BALLOON_FLOOR_MB = 512;
/**
 * Default outer stop grace (design item 21): QMP powerdown → guest systemd
 * shutdown runs the final unison flush → kill and record
 * `stopped(reason: grace-timeout)` when the grace expires.
 */
export const DEFAULT_STOP_GRACE_MS = 120_000;

/**
 * Guest-side mux relay ports (strict mode). The guest-mux daemon binds these
 * on the guest loopback; the host passes them via kernel cmdline / fw_cfg so
 * the guest's proxy env and davfs2 config point at the relays.
 */
export const GUEST_PROXY_RELAY_PORT = 3128;
export const GUEST_SHARE_RELAY_PORT = 8081;

/**
 * Host-level resolved configuration (versioned). The file location is defined
 * once Electron is out of the loop (P2): `--config` flag > VALENCEBOX_CONFIG
 * env > `<state-dir>/sandbox.config.json`, loaded fail-closed. In P1 the
 * Electron shell still loads its own sandbox.config.json (userData) and maps
 * it through resolveHostConfig().
 */
export interface HostConfig {
  schemaVersion: number;
  accel?: "auto" | "kvm" | "hvf" | "whpx" | "tcg";
  defaultMemMb: number;
  defaultSmp: number;
  stopGraceMs: number;
  /** Cooperative-balloon floor per VM (default 512 MB). */
  balloonFloorMb: number;
  /** Base-image dir (content-addressed bases, P2). Default: Paths.basesDir(). */
  baseImageDir?: string;
  /** MITM CA storage dir. Default: <state-dir>/mitm-ca. */
  mitmCaDir?: string;
  /** Global egress defaults (secret entries stay references). */
  egress: EgressConfig;
}

/**
 * Per-VM resolved configuration (versioned, serializable into meta.json).
 * Resolved at create/start time; reported with a config generation so drift
 * between running VMs and host config is visible (P2).
 */
export interface VmSpec {
  schemaVersion: number;
  /** Content hash of the read-only base image (P2 overlay pipeline). */
  baseHash?: string;
  guest?: GuestArch;
  memMb: number;
  smp: number;
  /** Host workspace dir; authoritative over any inherited environment value. */
  workspaceDir?: string;
  /** Egress policy incl. secret REFERENCES (fromEnv/fromFile) — never values. */
  egress: EgressConfig;
  /** Forwarded guest ports (TCP only; strict mode has no UDP path). */
  portForwards: PortForward[];
  /** cloud-init user-data (P2 provisioning). */
  cloudInitUserData?: string;
  stopGraceMs: number;
  balloonFloorMb: number;
  accel?: "auto" | "kvm" | "hvf" | "whpx" | "tcg";
  /** Identifier of the host config generation this spec was resolved from. */
  configGeneration?: string;
}

export const META_SCHEMA_VERSION = 1;

/** VM ids are path components and socket-name parts: strict charset, no `.`/`..`. */
export const VM_ID_RE = /^[a-z0-9._-]{1,32}$/;

export function assertVmId(id: string): void {
  if (!VM_ID_RE.test(id) || id === "." || id === "..") {
    throw new Error(`invalid vm id '${id}' (expected [a-z0-9._-]{1,32}, no '.'/'..')`);
  }
}

/**
 * `meta.json` — the immutable VM identity written atomically at create
 * (design item 22). Whatever mutable fields remain use atomic writes; this
 * file is written once and only replaced wholesale by `rebuild`.
 */
export interface VmMeta {
  schemaVersion: number;
  id: string;
  name: string;
  created: string;
  /** Content hash of the read-only base image the overlay was created from. */
  baseHash: string;
  guest: GuestArch;
  spec: VmSpec;
  /** Host workspace dir (canonical; never deleted by any verb). */
  workspaceDir: string;
  /** Boot generation: seeds the cloud-init instance-id; bumped by `rebuild`. */
  generation: string;
  /** Workspace disk size in MiB (rebuild recreates at the same size). */
  workspaceMb: number;
}

/**
 * `stopGraceMs` knob resolution (fail-closed): must be an integer in
 * 1000–600000 ms. The outer grace bounds the whole stop sequence, so a
 * nonsensical value is a config error, not a silent default.
 */
export function resolveStopGraceMs(cfg: Pick<SandboxAppConfig, "stopGraceMs">): number {
  if (cfg.stopGraceMs === undefined) return DEFAULT_STOP_GRACE_MS;
  const v = cfg.stopGraceMs;
  if (typeof v !== "number" || !Number.isInteger(v) || v < 1_000 || v > 600_000) {
    throw new Error(
      `stopGraceMs must be an integer between 1000 and 600000 (ms), got ${JSON.stringify(cfg.stopGraceMs)}`,
    );
  }
  return v;
}

/** One-line effective egress policy rendering (`vb ls` / Electron VM list):
 * `allowlist(N)` / `denylist(M)` / `OPEN (policy none)` / `OPEN (allowAll)`. */
export function egressSummary(e: EgressConfig | undefined): string {
  if (!e) return "OPEN (policy none)";
  if (e.allowAll) return "OPEN (allowAll)";
  if (e.policy === "allowlist") return `allowlist(${e.allowHosts?.length ?? 0})`;
  if (e.policy === "denylist") return `denylist(${e.denyHosts?.length ?? 0})`;
  return "OPEN (policy none)";
}

/** Map a loaded app config (Electron sandbox.config.json shape) to HostConfig. */
export function resolveHostConfig(cfg: SandboxAppConfig): HostConfig {
  return {
    schemaVersion: HOST_CONFIG_VERSION,
    accel: cfg.accel,
    defaultMemMb: cfg.memMb ?? 4096,
    defaultSmp: cfg.smp ?? 2,
    stopGraceMs: resolveStopGraceMs(cfg),
    balloonFloorMb: cfg.balloonFloorMb ?? DEFAULT_BALLOON_FLOOR_MB,
    egress: cfg.egress ?? {},
  };
}

/** Resolve the per-VM spec from host config (+ per-VM overrides). */
/**
 * Identifier of a resolved HostConfig ("config generation", design Config
 * section): a short digest over a key-stable serialization, so two loads of
 * the same effective config agree and any host-config change yields a new
 * id. VmSpecs carry the generation they were resolved from; clients compare
 * it against the current host config to make config drift visible.
 */
export function configGenerationOf(host: HostConfig): string {
  const stable = (v: unknown): unknown => {
    if (Array.isArray(v)) return v.map(stable);
    if (v && typeof v === "object") {
      const out: Record<string, unknown> = {};
      for (const k of Object.keys(v as object).sort()) {
        const val = (v as Record<string, unknown>)[k];
        if (val !== undefined) out[k] = stable(val);
      }
      return out;
    }
    return v;
  };
  return crypto.createHash("sha256").update(JSON.stringify(stable(host))).digest("hex").slice(0, 12);
}

export function resolveVmSpec(
  cfg: SandboxAppConfig,
  host: HostConfig = resolveHostConfig(cfg),
): VmSpec {
  return {
    schemaVersion: VM_SPEC_VERSION,
    guest: cfg.guest,
    memMb: cfg.memMb ?? host.defaultMemMb,
    smp: cfg.smp ?? host.defaultSmp,
    workspaceDir: cfg.workspaceDir,
    egress: structuredClone(host.egress),
    portForwards: resolvePortForwards(cfg),
    stopGraceMs: host.stopGraceMs,
    balloonFloorMb: host.balloonFloorMb,
    accel: host.accel,
    configGeneration: configGenerationOf(host),
  };
}

/**
 * Port-forward defaults (moved out of main.ts): SSH debug access unless the
 * user names a list; `[]` disables forwarding entirely. UDP entries are a
 * config error (validateNetworkConfig), not silently dropped.
 */
export function resolvePortForwards(cfg: Pick<SandboxAppConfig, "portForwards">): PortForward[] {
  return cfg.portForwards ?? [
    { hostPort: 2222, guestPort: 22, name: "ssh", label: "SSH debug access" },
  ];
}

/**
 * Build the egress proxy runtime config (moved out of main.ts). Strict-only:
 * the proxy always binds loopback (the guest reaches it through the mux
 * tunnel); the dropped `listenPort`/`listenHost` knobs are rejected by
 * validateNetworkConfig before this runs. Secret references are resolved
 * HERE, at boot — the values never persist.
 */
export function buildProxyConfig(egress: EgressConfig | undefined): EgressRuntimeConfig {
  const e = egress ?? {};
  const resolvedSecrets = e.secrets ? resolveSecrets(e.secrets) : [];
  const authToken = generatePlaceholder(); // random hex token for proxy auth

  let caCert: string | undefined;
  if (e.caCertFile) {
    const p = expandHome(e.caCertFile);
    try {
      caCert = fs.readFileSync(p, "utf-8");
    } catch (err: any) {
      throw new Error(`egress.caCertFile: failed to read '${p}': ${err.message}`);
    }
  }

  return {
    policy: e.policy ?? "none",
    allowHosts: e.allowHosts ?? [],
    denyHosts: e.denyHosts ?? [],
    allowPorts: e.allowPorts ?? [80, 443],
    allowAll: e.allowAll ?? false,
    enableMitm: e.enableMitm ?? false,
    secrets: resolvedSecrets,
    port: 0, // OS-assigned; per-VM sockets make a fixed port meaningless.
    authToken,
    caCert,
    maxConnections: e.maxConnections ?? 256,
    rateLimitPerMin: e.rateLimitPerMin ?? 0,
    upstreamProxy: e.upstreamProxy ? parseUpstreamProxy(e.upstreamProxy) : undefined,
    upstreamNoProxy: e.upstreamNoProxy,
  };
}

/** fw_cfg share payload: what the guest's mount-share.sh reads from fw_cfg. */
export function shareConfigPayload(port: number, token: string): string {
  return JSON.stringify({ port, token });
}

/** fw_cfg/cmdline secrets placeholder list: "ENV=ph,ENV2=ph" (never values). */
export function secretPlaceholdersArg(secrets: ResolvedSecret[]): string {
  return secrets.map((s) => `${s.env}=${s.placeholder}`).join(",");
}

function expandHome(p: string): string {
  if (p.startsWith("~")) return path.join(os.homedir(), p.slice(1));
  return p;
}
