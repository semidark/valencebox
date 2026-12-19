// Host arbitration (design item 25): the hazards of N VMs are host-global and
// the naive defaults are hostile, so the checks run before create/start —
// in the starting worker (under the per-VM lock, after worker.sock is bound,
// so there is no TOCTOU between check and spawn) and in `vb create`/`vb start`
// before spawn.
//
//   1. Workspace uniqueness on CANONICAL paths (symlinks resolved; case-
//      insensitive comparison on APFS/NTFS): equal and NESTED workspaces across
//      VMs are rejected. The per-VM default lives under the state dir
//      (`<state>/workspaces/<id>`), never a shared dir; the WORKSPACE_DIR env
//      fallback is gone (meta.json's VmSpec is authoritative).
//   2. Free-disk floor: refuse below 10 GiB free + a per-VM growth reserve
//      derived from the overlay's ACTUAL size (qemu-img info) — virtual sizes
//      would refuse boot on almost every laptop. Refusal carries exit code 3.
//   3. Memory overcommit is ACCEPTED with a warning: committed = Σ memMb −
//      balloon floor per VM, vs host RAM.
//   4. workspaceDir allowlist/confirmation gate: a user-named dir outside the
//      allowlist needs confirmation; the gate FAILS CLOSED when stdin is not a
//      TTY unless --yes.
//
// `statvfs`/RAM reads sit behind HostProbe so tests (and future platforms)
// inject their own numbers.

import * as fs from "fs";
import * as os from "os";
import * as path from "path";
import { Paths } from "./paths";
import { Registry } from "./registry";

/** Refusal floor: free host disk must stay above this after the reserve. */
export const FREE_DISK_FLOOR_BYTES = 10 * 1024 * 1024 * 1024;

export class ArbitrationError extends Error {
  constructor(message: string, readonly exitCode = 1) {
    super(message);
    this.name = "ArbitrationError";
  }
}

/** Platform abstraction for the two host reads (statvfs + total RAM). */
export interface HostProbe {
  freeBytes(atPath: string): number;
  totalMemMb(): number;
}

export const defaultHostProbe: HostProbe = {
  freeBytes(atPath: string): number {
    const s = fs.statfsSync(atPath);
    return Number(s.bavail) * Number(s.bsize);
  },
  totalMemMb(): number {
    return Math.floor(os.totalmem() / (1024 * 1024));
  },
};

/** Canonical comparison key: realpath + (on case-insensitive FS) lowercase. */
export function canonicalWorkspace(p: string): string {
  let canonical = path.resolve(p);
  // The dir may not exist yet (create-time default): resolve the deepest
  // existing ancestor and re-append the missing tail, so a not-yet-created
  // dir under a symlinked parent (macOS /var → /private/var) still compares
  // equal/nested against already-resolved registry entries.
  const tail: string[] = [];
  for (let cur = canonical; ; ) {
    try {
      canonical = path.join(fs.realpathSync(cur), ...tail.reverse());
      break;
    } catch {
      const parent = path.dirname(cur);
      if (parent === cur) break;
      tail.push(path.basename(cur));
      cur = parent;
    }
  }
  if (process.platform === "darwin" || process.platform === "win32") canonical = canonical.toLowerCase();
  return path.resolve(canonical);
}

/** True when `a` and `b` name the same dir, or one nests inside the other. */
export function workspaceConflict(a: string, b: string): "equal" | "nested" | undefined {
  if (a === b) return "equal";
  if (a.startsWith(b + path.sep)) return "nested";
  if (b.startsWith(a + path.sep)) return "nested";
  return undefined;
}

/** Per-VM default workspace root (survives `destroy`; never shared). */
export function defaultWorkspaceDir(paths: Paths, vmId: string): string {
  return path.join(paths.stateDir(), "workspaces", vmId);
}

export interface WorkspaceUniquenessInput {
  paths: Paths;
  registry: Registry;
  /** The VM being created/started (its own dir is excluded from the check). */
  vmId: string;
  workspaceDir: string;
}

/** Reject equal/nested workspace dirs across VMs (canonical paths). */
export async function checkWorkspaceUniqueness(input: WorkspaceUniquenessInput): Promise<void> {
  const mine = canonicalWorkspace(input.workspaceDir);
  for (const entry of await input.registry.list()) {
    if (entry.id === input.vmId || !entry.meta) continue;
    const other = canonicalWorkspace(entry.meta.workspaceDir);
    const kind = workspaceConflict(mine, other);
    if (kind) {
      throw new ArbitrationError(
        `workspace '${input.workspaceDir}' ${kind === "equal" ? "is the same dir as" : "nests/contains"} vm '${entry.id}' ` +
          `(workspace '${entry.meta.workspaceDir}'); VMs must use disjoint host directories`,
        4,
      );
    }
  }
}

export interface DiskCheckInput {
  /** Where the VM's disks live (the filesystem the overlay grows on). */
  stateDir: string;
  /** Overlay actual size in bytes (growth reserve); 0 when unknown/absent. */
  overlayActualBytes: number;
  probe?: HostProbe;
  floorBytes?: number;
}

export function checkFreeDisk(input: DiskCheckInput): void {
  const probe = input.probe ?? defaultHostProbe;
  const floor = input.floorBytes ?? FREE_DISK_FLOOR_BYTES;
  const free = probe.freeBytes(input.stateDir);
  const required = floor + input.overlayActualBytes;
  if (free < required) {
    const gib = (n: number): string => (n / (1024 * 1024 * 1024)).toFixed(2);
    throw new ArbitrationError(
      `insufficient free disk on ${input.stateDir}: ${gib(free)} GiB free, need >= ${gib(required)} GiB ` +
        `(${gib(floor)} GiB floor + ${gib(input.overlayActualBytes)} GiB overlay growth reserve)`,
      3,
    );
  }
}

export interface MemoryCheckInput {
  /** memMb of every VM that would be committed (running + this start). */
  committedSpecs: Array<{ memMb: number; balloonFloorMb: number }>;
  probe?: HostProbe;
}

/** Overcommit is allowed; the warning is the contract. */
export function checkMemoryCommitment(input: MemoryCheckInput): string | undefined {
  const probe = input.probe ?? defaultHostProbe;
  const committed = input.committedSpecs.reduce((n, s) => n + Math.max(0, s.memMb - s.balloonFloorMb), 0);
  const ram = probe.totalMemMb();
  if (committed > ram) {
    return (
      `memory overcommit: committed VM memory ${committed} MiB (Σ memMb − balloon floors) exceeds host RAM ` +
      `${ram} MiB; ballooning is cooperative and unenforced — expect swap/thrash`
    );
  }
  return undefined;
}

export interface WorkspaceGateInput {
  workspaceDir: string;
  /** Prefixes considered safe without confirmation (canonical prefixes). */
  allowlist: string[];
  stdinIsTty: boolean;
  /** `--yes`: non-interactive affirmative (the gate's only bypass). */
  yes?: boolean;
  /** Interactive confirmation; the caller wires it to the terminal/UI. */
  confirm?: (question: string) => Promise<boolean>;
}

/** Allowlist/confirmation gate; fails closed on non-TTY without --yes. */
export async function gateWorkspaceDir(input: WorkspaceGateInput): Promise<void> {
  const dir = canonicalWorkspace(input.workspaceDir);
  if (input.allowlist.some((prefix) => workspaceConflict(dir, canonicalWorkspace(prefix)) === "nested")) {
    return;
  }
  const question =
    `vm workspace '${input.workspaceDir}' is outside the allowed roots ` +
    `[${input.allowlist.join(", ") || "(none)"}] — the host dir is the canonical copy and guest edits land in it. Proceed?`;
  if (input.yes) return;
  if (!input.stdinIsTty) {
    throw new ArbitrationError(`${question}\nrefusing: stdin is not a TTY (pass --yes to confirm non-interactively)`);
  }
  if (!input.confirm) {
    throw new ArbitrationError(`${question}\nrefusing: no confirmation handler available`);
  }
  if (!(await input.confirm(question))) {
    throw new ArbitrationError("aborted: workspace confirmation declined");
  }
}

export interface ArbitrationInput {
  paths: Paths;
  registry: Registry;
  vmId: string;
  workspaceDir: string;
  memMb: number;
  balloonFloorMb: number;
  /** Overlay actual size for the growth reserve (start path). */
  overlayActualBytes?: number;
  allowlist?: string[];
  stdinIsTty?: boolean;
  yes?: boolean;
  confirm?: (question: string) => Promise<boolean>;
  probe?: HostProbe;
  /** Skip the confirmation gate (worker context: the gate ran at create). */
  skipGate?: boolean;
}

export interface ArbitrationResult {
  warnings: string[];
}

/**
 * The full pre-start pass. Ordering matters: cheap uniqueness first, then the
 * disk refusal (exit code 3), then the memory warning (never fatal).
 */
export async function runArbitration(input: ArbitrationInput): Promise<ArbitrationResult> {
  const probe = input.probe ?? defaultHostProbe;
  const registry = input.registry;
  await checkWorkspaceUniqueness({ paths: input.paths, registry, vmId: input.vmId, workspaceDir: input.workspaceDir });
  if (!input.skipGate) {
    await gateWorkspaceDir({
      workspaceDir: input.workspaceDir,
      allowlist: input.allowlist ?? [path.join(input.paths.stateDir(), "workspaces")],
      stdinIsTty: input.stdinIsTty ?? false,
      yes: input.yes,
      confirm: input.confirm,
    });
  }
  checkFreeDisk({ stateDir: input.paths.stateDir(), overlayActualBytes: input.overlayActualBytes ?? 0, probe });
  const warnings: string[] = [];
  // Committed memory: this VM plus every other VM that is not terminal.
  const committed: Array<{ memMb: number; balloonFloorMb: number }> = [{ memMb: input.memMb, balloonFloorMb: input.balloonFloorMb }];
  for (const entry of await registry.list()) {
    if (entry.id === input.vmId || !entry.meta) continue;
    const s = entry.status.state;
    if (s === "starting" || s === "running" || s === "stopping" || s === "orphaned") {
      committed.push({ memMb: entry.meta.spec.memMb, balloonFloorMb: entry.meta.spec.balloonFloorMb });
    }
  }
  const warn = checkMemoryCommitment({ committedSpecs: committed, probe });
  if (warn) warnings.push(warn);
  return { warnings };
}
