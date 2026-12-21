// Directory-as-truth VM registry (design item 22). No mutable global registry
// file: a VM is a directory under `<state>/vms/<id>/`, runtime state is derived
// at read time (process liveness + socket reachability + last-exit hint), and
// every publish is atomic (write into tmp, rename). This module is the single
// writer of create/rebuild artifacts; the worker owns boot-time files.
//
// Reconcile/doctor (QEMU process enumeration, orphan reaping, qemu-img check)
// land as a follow-up; `list` is the enumeration + probe + derive path clients
// need first.

import * as crypto from "crypto";
import * as fs from "fs";
import * as net from "net";
import * as path from "path";
import { execFile } from "child_process";
import { promisify } from "util";
import { GuestArch } from "./guest-profile";
import { Paths } from "./paths";
import { buildSeedImage, defaultSeedFiles } from "./seed";
import { META_SCHEMA_VERSION, VmMeta, VmSpec, assertVmId } from "./spec";
import { controlSocket } from "./sock";
import { LastExit, StopReason, VmStatus, deriveState, isTerminalState, parseLastExit } from "./state";

const execFileAsync = promisify(execFile);

/** Matches the images build default (build-guest.sh WORKSPACE_MB). */
export const DEFAULT_WORKSPACE_MB = 10240;

export const BASE_MANIFEST_SCHEMA = 1;

/** Create-time boot-generation marker value: proves no boot has happened yet. */
export const BOOT_NEVER = "never";

export interface BaseManifest {
  schemaVersion: number;
  version: string;
  arch: GuestArch;
  hash: string;
  files: Record<string, string>;
  importedAt: string;
}

/**
 * Image-file suffix in the images/ dir (build-guest.sh naming: `-arm64`).
 * The content-addressed base dir itself is suffix-free (normalized names).
 */
function archSuffix(arch: GuestArch): string {
  return arch === "aarch64" ? "-arm64" : "";
}

/** Base source files (bundle/images layout) normalized into the base dir. */
function baseFiles(arch: GuestArch): Array<{ src: string; dst: string }> {
  const s = archSuffix(arch);
  return [
    { src: `root${s}.qcow2`, dst: "root.qcow2" },
    { src: `vmlinuz${s}.bin`, dst: "vmlinuz.bin" },
    { src: `initramfs${s}.bin`, dst: "initramfs.bin" },
  ];
}

function sha256File(file: string): string {
  const h = crypto.createHash("sha256");
  const fd = fs.openSync(file, "r");
  try {
    const buf = Buffer.alloc(1 << 20);
    for (;;) {
      const n = fs.readSync(fd, buf, 0, buf.length, null);
      if (n === 0) break;
      h.update(buf.subarray(0, n));
    }
  } finally {
    fs.closeSync(fd);
  }
  return h.digest("hex");
}

/**
 * Digest over the base file set (integrity, not authenticity — no signing in
 * v1). Domain-separated so a manifest can't be forged by file shuffling.
 */
export function computeBaseHash(sourceDir: string, arch: GuestArch): { hash: string; files: Record<string, string> } {
  const files: Record<string, string> = {};
  const h = crypto.createHash("sha256");
  h.update(`valencebox-base-v1\n${arch}\n`);
  for (const f of baseFiles(arch)) {
    const src = path.join(sourceDir, f.src);
    if (!fs.existsSync(src)) throw new Error(`base source missing: ${src}`);
    const fh = sha256File(src);
    files[f.dst] = fh;
    h.update(`${f.dst}\n${fh}\n`);
  }
  return { hash: h.digest("hex"), files };
}

interface BaseManifestLite {
  version?: string;
  files?: Record<string, string>;
}

function readBaseManifestLite(p: string): BaseManifestLite | undefined {
  try {
    return JSON.parse(fs.readFileSync(p, "utf8")) as BaseManifestLite;
  } catch {
    return undefined;
  }
}

/**
 * Design CUJ 4 (base image upgrade): a VM whose registered base differs from
 * the current images must not keep booting the old image silently. Returns a
 * short "old → new" upgrade description when they differ, or undefined when
 * they match or the current images can't be resolved (missing source — the
 * caller then falls back to integrity-only checking). Cheap in the common
 * case: when both the images manifest and the registered base manifest carry
 * per-file digests, equality of those digests short-circuits without any
 * re-hash of the staged files.
 */
export function baseUpgradeHint(
  imagesDir: string,
  basesDir: string,
  arch: GuestArch,
  baseHash: string,
): string | undefined {
  const prev = readBaseManifestLite(path.join(basesDir, baseHash, "base-manifest.json"));
  const imagesManifestPath = [
    arch === "aarch64" ? path.join(imagesDir, "base-manifest-arm64.json") : undefined,
    path.join(imagesDir, "base-manifest.json"),
  ].find((p) => p !== undefined && fs.existsSync(p));
  const cur = imagesManifestPath ? readBaseManifestLite(imagesManifestPath) : undefined;
  if (
    prev?.files &&
    cur?.files &&
    JSON.stringify(prev.files) === JSON.stringify(cur.files)
  ) {
    return undefined; // same content per shipped digests
  }
  let curHash: string;
  try {
    curHash = computeBaseHash(imagesDir, arch).hash;
  } catch {
    return undefined; // images unresolvable — integrity-only at the caller
  }
  if (curHash === baseHash) return undefined;
  return `${prev?.version ?? baseHash.slice(0, 12)} → ${cur?.version ?? curHash.slice(0, 12)}`;
}

export interface BaseCheck {
  ok: boolean;
  reason?: string;
}

/**
 * Cheap boot-time base verification (item 22 "refuse-boot on base-hash
 * mismatch"): the content-addressed dir exists and its manifest self-attests
 * the hash. Full content re-hashing is a doctor job (multi-GB reads).
 */
export function verifyBaseImage(basesDir: string, hash: string): BaseCheck {
  if (!/^[0-9a-f]{64}$/.test(hash)) return { ok: false, reason: `base hash '${hash}' is not sha256 hex` };
  const dir = path.join(basesDir, hash);
  if (!fs.existsSync(path.join(dir, "root.qcow2"))) {
    return { ok: false, reason: `base image ${dir}/root.qcow2 missing` };
  }
  try {
    const manifest = JSON.parse(fs.readFileSync(path.join(dir, "base-manifest.json"), "utf8")) as BaseManifest;
    if (manifest.hash !== hash) {
      return { ok: false, reason: `base manifest hash mismatch in ${dir}` };
    }
  } catch (err) {
    return { ok: false, reason: `base manifest unreadable in ${dir}: ${(err as Error).message}` };
  }
  return { ok: true };
}

function pidAlive(pid: number): boolean {
  try {
    process.kill(pid, 0);
    return true;
  } catch (err) {
    return (err as NodeJS.ErrnoException).code === "EPERM";
  }
}

function probeSocket(sockPath: string): Promise<boolean> {
  return new Promise((resolve) => {
    const sock = net.createConnection(sockPath);
    const done = (alive: boolean): void => {
      sock.destroy();
      resolve(alive);
    };
    const timer = setTimeout(() => done(false), 1000);
    timer.unref?.();
    sock.once("connect", () => {
      clearTimeout(timer);
      done(true);
    });
    sock.once("error", () => {
      clearTimeout(timer);
      done(false);
    });
  });
}

function writeFileAtomic(file: string, data: string | Buffer, mode?: number): void {
  const tmp = `${file}.tmp-${process.pid}`;
  if (mode !== undefined) fs.writeFileSync(tmp, data, { mode });
  else fs.writeFileSync(tmp, data);
  fs.renameSync(tmp, file);
}

// ---- live QEMU enumeration (reconcile input, design item 22) ----

export interface QemuProcess {
  pid: number;
  /** Same-uid check input; undefined where the platform probe can't tell. */
  uid?: number;
  /** Full command line (space-joined args). */
  cmdline: string;
  args: string[];
}

const QEMU_ARG_RE = /(^|[\\/])qemu-system-[a-z0-9_]+(\.exe)?$/;

/**
 * Enumerate live QEMU processes per OS: `/proc` on Linux, `ps` on macOS,
 * a CIM snapshot via PowerShell on Windows. Adopt-shaped per the design:
 * v1's action column is kill; v2 flips to adopt.
 */
export async function enumerateQemuProcesses(): Promise<QemuProcess[]> {
  if (process.platform === "linux") return enumerateQemuLinux();
  if (process.platform === "darwin") return enumerateQemuPs();
  if (process.platform === "win32") return enumerateQemuWindows();
  return [];
}

function enumerateQemuLinux(): QemuProcess[] {
  const out: QemuProcess[] = [];
  for (const name of fs.readdirSync("/proc")) {
    if (!/^\d+$/.test(name)) continue;
    const pid = Number(name);
    try {
      const raw = fs.readFileSync(`/proc/${pid}/cmdline`);
      const args = raw.toString("utf8").split("\0").filter((s) => s.length > 0);
      if (!args.some((a) => QEMU_ARG_RE.test(a))) continue;
      out.push({ pid, uid: fs.statSync(`/proc/${pid}`).uid, cmdline: args.join(" "), args });
    } catch {
      /* process vanished or not readable — not ours to reconcile */
    }
  }
  return out;
}

async function enumerateQemuPs(): Promise<QemuProcess[]> {
  // macOS: full args via ps; uid from the same row (no lsof needed — the VM
  // dir path is in QEMU's argv: overlay, workspace, seed, logs).
  const { stdout } = await execFileAsync("ps", ["-axo", "pid=,uid=,args="]);
  const out: QemuProcess[] = [];
  for (const line of stdout.split("\n")) {
    const m = /^\s*(\d+)\s+(\d+)\s+(.*)$/.exec(line);
    if (!m) continue;
    const args = m[3].trim().split(/\s+/);
    if (!args.some((a) => QEMU_ARG_RE.test(a))) continue;
    out.push({ pid: Number(m[1]), uid: Number(m[2]), cmdline: m[3].trim(), args });
  }
  return out;
}

/**
 * Split a Windows command line into argv the way CommandLineToArgvW does:
 * double-quoted runs may contain spaces; `\"` is a literal quote; runs of
 * backslashes before a quote halve (odd count escapes the quote). A naive
 * whitespace split mangles quoted paths that contain spaces, which would
 * defeat the staged-binary guard on installs under e.g. `C:\Program Files`.
 */
function splitWinCmdline(cmdline: string): string[] {
  const args: string[] = [];
  let cur = "";
  let inQuotes = false;
  let hasArg = false;
  let slashes = 0;
  for (let i = 0; i < cmdline.length; i++) {
    const c = cmdline[i];
    if (c === "\\") {
      slashes++;
      continue;
    }
    if (c === '"') {
      cur += "\\".repeat(Math.floor(slashes / 2));
      if (slashes % 2 === 1) {
        cur += '"';
      } else {
        inQuotes = !inQuotes;
        hasArg = true;
      }
      slashes = 0;
      continue;
    }
    cur += "\\".repeat(slashes);
    slashes = 0;
    if (!inQuotes && /\s/.test(c)) {
      if (hasArg) {
        args.push(cur);
        cur = "";
        hasArg = false;
      }
      continue;
    }
    cur += c;
    hasArg = true;
  }
  cur += "\\".repeat(slashes);
  if (hasArg) args.push(cur);
  return args;
}

async function enumerateQemuWindows(): Promise<QemuProcess[]> {
  const script =
    "Get-CimInstance Win32_Process -Filter \"Name LIKE 'qemu-system-%'\" " +
    "| Select-Object ProcessId,CommandLine | ConvertTo-Json -Compress";
  try {
    const { stdout } = await execFileAsync("powershell.exe", ["-NoProfile", "-Command", script]);
    const parsed = JSON.parse(stdout.trim() || "[]");
    const rows: Array<{ ProcessId: number; CommandLine: string | null }> = Array.isArray(parsed) ? parsed : [parsed];
    return rows
      .filter((r) => r.CommandLine)
      .map((r) => {
        const cmdline = String(r.CommandLine);
        return { pid: r.ProcessId, cmdline, args: splitWinCmdline(cmdline) };
      });
  } catch {
    return [];
  }
}

export interface RegistryOptions {
  paths: Paths;
  log?: (msg: string) => void;
}

export interface CreateVmOptions {
  id: string;
  name?: string;
  guest: GuestArch;
  /** Content-addressed base the overlay backs onto (see importBase). */
  baseHash: string;
  /** Host workspace dir — referenced only, never written or deleted. */
  workspaceDir: string;
  spec: VmSpec;
  workspaceMb?: number;
  userData?: string;
  networkConfig?: string;
}

export interface RegistryEntry {
  id: string;
  meta?: VmMeta;
  /** Set when meta.json is missing/unparseable (entry still listed). */
  metaError?: string;
  status: VmStatus;
  workerPid?: number;
}

export interface DestroyOptions {
  /** Stop a running VM (graceful SIGTERM to the worker) before deleting. */
  force?: boolean;
}

export interface ReconcileReport {
  /** Orphaned QEMUs killed (v1 action; v2 flips to adopt). */
  reaped: Array<{ id: string; pid: number }>;
  /** QEMUs matching no VM dir — reported, NEVER killed. */
  foreign: Array<{ pid: number; cmdline: string }>;
  /** last-exit reasons written by this pass. */
  recorded: Array<{ id: string; reason: StopReason }>;
  skipped: Array<{ id: string; why: string }>;
}

export interface OverlayCheck {
  overlay: string;
  clean: boolean;
  output: string;
}

export interface DoctorReport {
  reconcile: ReconcileReport;
  cleaned: string[];
  overlays: OverlayCheck[];
  errors: string[];
}

/**
 * Pure decision for the `vb start` dirty-overlay gate (design crash-cleanup
 * item 3): after an unclean host shutdown (derived reason `host-shutdown` or
 * `unknown`), start refuses until `vb doctor --repair` has made the overlay
 * pass `qemu-img check` again, or the user passes the override flag. Any
 * other reason (or none) never blocks; a clean overlay never blocks either.
 * Returns the refusal message, or undefined to allow the start.
 */
export function uncleanStartBlock(
  reason: StopReason | undefined,
  overlay: { clean: boolean; output?: string },
): string | undefined {
  if (reason !== "host-shutdown" && reason !== "unknown") return undefined;
  if (overlay.clean) return undefined;
  return (
    `last shutdown was unclean (${reason}) and the overlay fails 'qemu-img check'` +
    (overlay.output ? `: ${overlay.output}` : "") +
    ` — run 'vb doctor --repair' or pass --allow-unclean to start anyway`
  );
}

export class Registry {
  private paths: Paths;
  private log: (msg: string) => void;

  constructor(opts: RegistryOptions) {
    this.paths = opts.paths;
    this.log = opts.log ?? (() => {});
  }

  // ---- base import ----

  /**
   * Copy a bundle/dev base image set into `bases/<sha256>/` atomically
   * (copy-to-temp + rename + existence check). Idempotent: an existing,
   * consistent base is returned as-is.
   */
  async importBase(sourceDir: string, arch: GuestArch, version = "0.0.0"): Promise<{ hash: string; dir: string; already: boolean }> {
    const { hash, files } = computeBaseHash(sourceDir, arch);
    const dir = path.join(this.paths.basesDir(), hash);
    if (fs.existsSync(dir)) {
      const check = verifyBaseImage(this.paths.basesDir(), hash);
      if (!check.ok) throw new Error(`base ${hash} exists but is inconsistent: ${check.reason}`);
      return { hash, dir, already: true };
    }
    fs.mkdirSync(this.paths.basesDir(), { recursive: true, mode: 0o700 });
    const tmp = `${dir}.tmp-${process.pid}`;
    fs.rmSync(tmp, { recursive: true, force: true });
    fs.mkdirSync(tmp, { mode: 0o700 });
    try {
      for (const f of baseFiles(arch)) {
        fs.copyFileSync(path.join(sourceDir, f.src), path.join(tmp, f.dst));
        fs.chmodSync(path.join(tmp, f.dst), 0o444); // bases are read-only
      }
      // build-guest.sh may ship its own manifest (item 29); its digest fields
      // must agree with what we computed over the actual bytes.
      let manifest: BaseManifest;
      // build-guest.sh emits a per-arch manifest (base-manifest[-arm64].json);
      // a suffix-free one is the fallback for hand-assembled dirs.
      const srcManifest = [
        path.join(sourceDir, `base-manifest${archSuffix(arch)}.json`),
        path.join(sourceDir, "base-manifest.json"),
      ].find((c) => fs.existsSync(c));
      if (srcManifest) {
        const parsed = JSON.parse(fs.readFileSync(srcManifest, "utf8")) as Partial<BaseManifest>;
        for (const [dst, h] of Object.entries(files)) {
          if (parsed.files && parsed.files[dst] !== h) {
            throw new Error(`base-manifest.json digest mismatch for ${dst}`);
          }
        }
        manifest = { ...parsed, schemaVersion: BASE_MANIFEST_SCHEMA, arch, hash, files, version: parsed.version ?? version } as BaseManifest;
      } else {
        manifest = {
          schemaVersion: BASE_MANIFEST_SCHEMA,
          version,
          arch,
          hash,
          files,
          importedAt: new Date().toISOString(),
        };
      }
      fs.writeFileSync(path.join(tmp, "base-manifest.json"), JSON.stringify(manifest, null, 2) + "\n");
      fs.renameSync(tmp, dir);
    } catch (err) {
      fs.rmSync(tmp, { recursive: true, force: true });
      throw err;
    }
    this.log(`imported base ${hash.slice(0, 12)}… from ${sourceDir}`);
    return { hash, dir, already: false };
  }

  // ---- create ----

  /**
   * Publish a VM atomically: build everything in a sibling tmp dir, then
   * rename into place. A crash mid-create leaves only a `.tmp-*` dir (doctor
   * reaps those); `vms/` never shows a half-created VM.
   */
  async create(opts: CreateVmOptions): Promise<VmMeta> {
    assertVmId(opts.id);
    if (!path.isAbsolute(opts.workspaceDir)) {
      throw new Error(`workspaceDir must be an absolute path, got '${opts.workspaceDir}'`);
    }
    const baseCheck = verifyBaseImage(this.paths.basesDir(), opts.baseHash);
    if (!baseCheck.ok) throw new Error(`cannot create VM: ${baseCheck.reason}`);
    const final = this.paths.vmDir(opts.id);
    if (fs.existsSync(final)) throw new Error(`vm '${opts.id}' already exists (${final})`);
    const workspaceMb = opts.workspaceMb ?? DEFAULT_WORKSPACE_MB;
    if (!Number.isInteger(workspaceMb) || workspaceMb < 512 || workspaceMb > 1_048_576) {
      throw new Error(`workspaceMb must be an integer in 512..1048576 MiB, got ${workspaceMb}`);
    }

    fs.mkdirSync(this.paths.vmsDir(), { recursive: true, mode: 0o700 });
    const tmp = path.join(this.paths.vmsDir(), `.tmp-${opts.id}-${process.pid}`);
    fs.rmSync(tmp, { recursive: true, force: true });
    fs.mkdirSync(tmp, { mode: 0o700 });
    try {
      fs.mkdirSync(path.join(tmp, "logs"), { mode: 0o700 });
      fs.mkdirSync(path.join(tmp, "state"), { mode: 0o700 });

      const generation = `gen-${Date.now().toString(36)}-${crypto.randomBytes(3).toString("hex")}`;
      const meta: VmMeta = {
        schemaVersion: META_SCHEMA_VERSION,
        id: opts.id,
        name: opts.name ?? opts.id,
        created: new Date().toISOString(),
        baseHash: opts.baseHash,
        guest: opts.guest,
        spec: opts.spec,
        workspaceDir: opts.workspaceDir,
        generation,
        workspaceMb,
      };
      fs.writeFileSync(path.join(tmp, "meta.json"), JSON.stringify(meta, null, 2) + "\n");

      // Overlay: relative backing path so bundle/state moves never orphan it.
      // Computed against the FINAL location (qemu-img resolves backing paths
      // relative to the overlay's directory, which is `final` after rename).
      const backing = path
        .relative(final, path.join(this.paths.basesDir(), opts.baseHash, "root.qcow2"))
        .split(path.sep)
        .join("/");
      await this.qemuImg([
        "create",
        "-f",
        "qcow2",
        "-F",
        "qcow2",
        "-b",
        backing,
        path.join(tmp, "overlay.qcow2"),
      ]);

      // Workspace: sized but UNFORMATTED — the guest formats on first boot
      // (blkid || mkfs.ext4 path); no host-side ext4 writer exists on
      // macOS/Windows, and unison stays the only population path.
      await this.qemuImg(["create", "-f", "qcow2", path.join(tmp, "workspace.qcow2"), `${workspaceMb}M`]);

      const seed = buildSeedImage("CIDATA", defaultSeedFiles({
        vmId: opts.id,
        generation,
        userData: opts.userData,
        networkConfig: opts.networkConfig,
      }));
      const seedFd = fs.openSync(path.join(tmp, "seed.img"), "w", 0o600);
      try {
        seed.write(seedFd);
      } finally {
        fs.closeSync(seedFd);
      }

      // `start` (worker) rewrites this with a real boot id; "never" means no
      // boot has ever run, so reconcile must not infer host-shutdown from it.
      fs.writeFileSync(path.join(tmp, "boot-generation"), `${BOOT_NEVER}\n`);

      fs.renameSync(tmp, final);
    } catch (err) {
      fs.rmSync(tmp, { recursive: true, force: true });
      if ((err as NodeJS.ErrnoException).code === "EEXIST") {
        throw new Error(`vm '${opts.id}' already exists (${final})`);
      }
      throw err;
    }
    this.log(`created vm '${opts.id}' at ${final}`);
    return JSON.parse(fs.readFileSync(path.join(final, "meta.json"), "utf8")) as VmMeta;
  }

  // ---- list / status ----

  /**
   * Enumerate VMs and derive state at read time (never writes authoritative
   * state). QEMU liveness is not probed here — a client that needs the
   * `orphaned` distinction runs reconcile (follow-up); socket + pidfile +
   * last-exit are enough for the common states.
   */
  async list(): Promise<RegistryEntry[]> {
    let names: string[];
    try {
      names = fs
        .readdirSync(this.paths.vmsDir(), { withFileTypes: true })
        .filter((d) => d.isDirectory() && !d.name.startsWith("."))
        .map((d) => d.name);
    } catch (err) {
      if ((err as NodeJS.ErrnoException).code === "ENOENT") return [];
      throw err;
    }
    const entries = await Promise.all(names.sort().map((id) => this.status(id)));
    return entries;
  }

  async status(id: string): Promise<RegistryEntry> {
    assertVmId(id);
    const vmDir = this.paths.vmDir(id);
    const entry: RegistryEntry = { id, status: { state: "stopped", reason: "worker-crash" } };
    try {
      entry.meta = JSON.parse(fs.readFileSync(path.join(vmDir, "meta.json"), "utf8")) as VmMeta;
      if (entry.meta.schemaVersion !== META_SCHEMA_VERSION) {
        entry.metaError = `meta.json schemaVersion ${entry.meta.schemaVersion} unsupported`;
      }
    } catch (err) {
      entry.metaError = `meta.json unreadable: ${(err as Error).message}`;
    }

    let workerPid: number | undefined;
    let workerAlive = false;
    try {
      const pidFile = JSON.parse(
        fs.readFileSync(path.join(this.paths.vmRuntimeDir(id), "worker.pid"), "utf8"),
      ) as { pid: number };
      workerPid = pidFile.pid;
      workerAlive = pidAlive(pidFile.pid);
    } catch {
      /* no pidfile */
    }
    const socketReachable = await probeSocket(controlSocket(this.paths.vmRuntimeDir(id), "worker"));
    workerAlive = workerAlive || socketReachable;
    entry.workerPid = workerPid;

    let lastExit: LastExit | undefined;
    try {
      lastExit = parseLastExit(fs.readFileSync(path.join(vmDir, "state", "last-exit"), "utf8"));
    } catch {
      /* no hint */
    }
    // Created-but-never-booted: the BOOT_NEVER marker distinguishes a fresh
    // VM (plain `stopped`) from a worker that died before recording an exit
    // (both lack a hint). A missing marker fails closed to worker-crash.
    let neverStarted = false;
    try {
      neverStarted = fs.readFileSync(path.join(vmDir, "boot-generation"), "utf8").trim() === BOOT_NEVER;
    } catch {
      /* marker missing */
    }
    entry.status = deriveState({ workerAlive, qemuAlive: false, socketReachable, lastExit, neverStarted });
    return entry;
  }

  // ---- destroy ----

  /**
   * Delete the VM dir and its runtime dir. The host `workspaceDir` is NEVER
   * touched (hard invariant — it is usually a real repo). Refuses on a live
   * VM unless `force`, in which case the worker is SIGTERMed (its own stop
   * sequence runs the guest flush) and given the stop grace to exit.
   */
  async destroy(id: string, opts: DestroyOptions = {}): Promise<void> {
    const entry = await this.status(id);
    const live = !isTerminalState(entry.status.state);
    if (live) {
      if (!opts.force) {
        throw new Error(`vm '${id}' is ${entry.status.state}; refusing to destroy (use force)`);
      }
      await this.killWorker(id, entry.workerPid);
    }
    const vmDir = this.paths.vmDir(id);
    // Belt-and-braces: never delete anything outside vms/ (assertVmId already
    // rejects separators, this catches path-escape bugs).
    if (!vmDir.startsWith(this.paths.vmsDir() + path.sep)) throw new Error(`refusing to delete ${vmDir}: outside vms/`);
    fs.rmSync(vmDir, { recursive: true, force: true });
    fs.rmSync(this.paths.vmRuntimeDir(id), { recursive: true, force: true });
    this.log(`destroyed vm '${id}'`);
  }

  // ---- rebuild ----

  /**
   * Recreate both guest-side stores from the current base with a NEW
   * generation (new cloud-init instance-id → provisioning re-runs; the seed
   * is regenerated). The host dir is the surviving source of truth and is
   * read-only to this verb — repopulation happens via unison on next boot.
   */
  async rebuild(id: string, opts: DestroyOptions = {}): Promise<VmMeta> {
    const entry = await this.status(id);
    if (!entry.meta) throw new Error(`cannot rebuild '${id}': ${entry.metaError ?? "no meta"}`);
    const live = !isTerminalState(entry.status.state);
    if (live) {
      if (!opts.force) throw new Error(`vm '${id}' is ${entry.status.state}; refusing to rebuild (use force)`);
      await this.killWorker(id, entry.workerPid);
    }
    const meta = entry.meta;
    // Design CUJ 4: rebuild re-materializes over the CURRENT images base for
    // this arch (importing it when needed), so a base upgrade is adopted by
    // rebuild — the verb matrix's "delete + recreate from current base". Fall
    // back to the registered base only when the current images can't be
    // resolved (source missing for this arch).
    let targetBaseHash = meta.baseHash;
    try {
      const imp = await this.importBase(this.paths.imagesDir(), meta.guest);
      if (imp.hash !== meta.baseHash) {
        this.log(`rebuild '${id}': base upgrade ${meta.baseHash.slice(0, 12)} → ${imp.hash.slice(0, 12)}`);
      }
      targetBaseHash = imp.hash;
    } catch (err) {
      this.log(
        `rebuild '${id}': keeping registered base ${meta.baseHash.slice(0, 12)} (could not resolve current base from ${this.paths.imagesDir()}: ${(err as Error).message})`,
      );
    }
    const baseCheck = verifyBaseImage(this.paths.basesDir(), targetBaseHash);
    if (!baseCheck.ok) throw new Error(`cannot rebuild: ${baseCheck.reason}`);
    const vmDir = this.paths.vmDir(id);
    const generation = `gen-${Date.now().toString(36)}-${crypto.randomBytes(3).toString("hex")}`;

    // Build replacements in tmp, then rename file-by-file onto the old ones.
    const tmp = path.join(this.paths.vmsDir(), `.tmp-${id}-${process.pid}`);
    fs.rmSync(tmp, { recursive: true, force: true });
    fs.mkdirSync(tmp, { mode: 0o700 });
    try {
      const backing = path
        .relative(vmDir, path.join(this.paths.basesDir(), targetBaseHash, "root.qcow2"))
        .split(path.sep)
        .join("/");
      await this.qemuImg(["create", "-f", "qcow2", "-F", "qcow2", "-b", backing, path.join(tmp, "overlay.qcow2")]);
      await this.qemuImg(["create", "-f", "qcow2", path.join(tmp, "workspace.qcow2"), `${meta.workspaceMb}M`]);
      // Regenerated seed: new instance-id (generation) re-runs provisioning.
      // Custom user-data given at create is not persisted separately; the
      // regenerated seed carries the default cloud-config (design layout).
      const seed = buildSeedImage("CIDATA", defaultSeedFiles({ vmId: id, generation }));
      const seedFd = fs.openSync(path.join(tmp, "seed.img"), "w", 0o600);
      try {
        seed.write(seedFd);
      } finally {
        fs.closeSync(seedFd);
      }
      fs.writeFileSync(path.join(tmp, "boot-generation"), `${BOOT_NEVER}\n`);

      const next: VmMeta = { ...meta, generation, baseHash: targetBaseHash };
      fs.writeFileSync(path.join(tmp, "meta.json"), JSON.stringify(next, null, 2) + "\n");

      for (const f of ["overlay.qcow2", "workspace.qcow2", "seed.img", "boot-generation", "meta.json"]) {
        fs.renameSync(path.join(tmp, f), path.join(vmDir, f));
      }
      // Fresh instance: the previous instance's exit hint no longer applies.
      // The matrix says rebuild updates last-exit with a reason; the closest
      // honest value is a user-initiated stop of the old instance.
      writeFileAtomic(path.join(vmDir, "state", "last-exit"), JSON.stringify({
        kind: "stopped",
        reason: "user-stop",
        at: new Date().toISOString(),
      }) + "\n");
      // Cleared runtime dir (worker is dead here; remove any stale lock files).
      // On win32 the control lock is a named pipe, not a file: unlinkSync on
      // the literal `worker.sock` path just misses (caught below) — pipes die
      // with the process, so there is nothing stale to clear there.
      const rt = this.paths.vmRuntimeDir(id);
      for (const f of ["worker.sock", "worker.pid"]) {
        try {
          fs.unlinkSync(path.join(rt, f));
        } catch {
          /* nothing stale */
        }
      }
      fs.rmSync(tmp, { recursive: true, force: true });
      this.log(`rebuilt vm '${id}' (generation ${generation})`);
      return next;
    } catch (err) {
      fs.rmSync(tmp, { recursive: true, force: true });
      throw err;
    }
  }

  // ---- reconcile (design item 22 + crash-truth section) ----

  /**
   * Reap-shaped reconcile, triggered by client activity (`vb ls`/`vb start`/
   * `vb doctor`). Matches live QEMU processes to VM dirs by the VM dir path
   * appearing in the process argv (the nonce stays host-side in the pidfile —
   * argv is world-readable, so it is NOT the matcher; the identity is the
   * content-addressed dir path). Guards per the design: never touch a VM
   * whose worker.sock/pidfile is live, require the boot-generation marker
   * before reaping, verify same-uid and the staged-QEMU path before any kill,
   * and NEVER silently kill a QEMU that matches no VM dir (`foreign-qemu`).
   * Also records unclean-host-shutdown reasons: boot marker shows a boot with
   * no recorded exit → `host-shutdown`; marker itself missing → `unknown`.
   */
  async reconcile(opts: { reap?: boolean } = {}): Promise<ReconcileReport> {
    const reap = opts.reap !== false;
    const report: ReconcileReport = { reaped: [], foreign: [], recorded: [], skipped: [] };
    const entries = await this.list();
    const procs = await enumerateQemuProcesses();
    let stagedDir: string | undefined;
    try {
      stagedDir = fs.realpathSync(this.paths.qemuPlatformDir());
    } catch {
      /* no staged build — the staged-path guard then rejects every kill */
    }
    const uid = typeof process.getuid === "function" ? process.getuid() : undefined;

    const matchedVms = new Set<string>();
    for (const p of procs) {
      const owner = entries.find((e) => p.cmdline.includes(this.paths.vmDir(e.id) + path.sep));
      if (!owner) {
        report.foreign.push({ pid: p.pid, cmdline: p.cmdline.slice(0, 200) });
        continue;
      }
      matchedVms.add(owner.id);
      const live = owner.status.state === "starting" || owner.status.state === "running" || owner.status.state === "stopping";
      if (live) {
        report.skipped.push({ id: owner.id, why: "worker live" });
        continue;
      }
      // Reap guards.
      let marker: string | undefined;
      try {
        marker = fs.readFileSync(path.join(this.paths.vmDir(owner.id), "boot-generation"), "utf8").trim();
      } catch {
        /* missing marker → refuse to reap */
      }
      if (marker === undefined) {
        report.skipped.push({ id: owner.id, why: "no boot-generation marker" });
        continue;
      }
      if (uid !== undefined && p.uid !== undefined && p.uid !== uid) {
        report.skipped.push({ id: owner.id, why: "foreign uid" });
        continue;
      }
      const staged = stagedDir !== undefined && p.args.some((a) => {
        if (!QEMU_ARG_RE.test(a) || !path.isAbsolute(a)) return false;
        try {
          return fs.realpathSync(a) === path.join(stagedDir, path.basename(a));
        } catch {
          return false;
        }
      });
      if (!staged) {
        report.skipped.push({ id: owner.id, why: "not the staged QEMU binary" });
        continue;
      }
      if (!reap) {
        report.skipped.push({ id: owner.id, why: "orphaned (reap disabled)" });
        continue;
      }
      try {
        process.kill(p.pid, "SIGKILL");
      } catch {
        /* already gone */
      }
      report.reaped.push({ id: owner.id, pid: p.pid });
      // Mark the reason unless a more specific hint already exists.
      try {
        fs.readFileSync(path.join(this.paths.vmDir(owner.id), "state", "last-exit"));
      } catch {
        writeFileAtomic(
          path.join(this.paths.vmDir(owner.id), "state", "last-exit"),
          JSON.stringify({ kind: "stopped", reason: "reaped", at: new Date().toISOString() }) + "\n",
        );
        report.recorded.push({ id: owner.id, reason: "reaped" });
      }
    }

    // Unclean host shutdown detection: dead worker, no QEMU, no exit hint.
    for (const e of entries) {
      if (matchedVms.has(e.id)) continue;
      if (e.status.state !== "stopped" || e.status.reason !== "worker-crash") continue; // hint exists or worker live
      let marker: string | undefined;
      try {
        marker = fs.readFileSync(path.join(this.paths.vmDir(e.id), "boot-generation"), "utf8").trim();
      } catch {
        /* missing */
      }
      if (marker === undefined) {
        writeFileAtomic(
          path.join(this.paths.vmDir(e.id), "state", "last-exit"),
          JSON.stringify({ kind: "stopped", reason: "unknown", at: new Date().toISOString() }) + "\n",
        );
        report.recorded.push({ id: e.id, reason: "unknown" });
      } else if (marker !== BOOT_NEVER) {
        writeFileAtomic(
          path.join(this.paths.vmDir(e.id), "state", "last-exit"),
          JSON.stringify({ kind: "stopped", reason: "host-shutdown", at: new Date().toISOString() }) + "\n",
        );
        report.recorded.push({ id: e.id, reason: "host-shutdown" });
      }
    }
    return report;
  }

  // ---- doctor ----

  /**
   * reconcile + hygiene: clear stale sockets/pidfiles of dead workers, sweep
   * crashed-create tmp dirs and leftover atomic-write (credential) tmp files,
   * and `qemu-img check` every overlay (with `-r all` when repairing). `vb
   * start` refuses on a `host-shutdown`/`unknown` last-exit until a repair
   * succeeds or the user overrides (CLI-side, P3).
   */
  async doctor(opts: { repair?: boolean } = {}): Promise<DoctorReport> {
    const report: DoctorReport = {
      reconcile: await this.reconcile({ reap: true }),
      cleaned: [],
      overlays: [],
      errors: [],
    };
    const entries = await this.list();
    for (const e of entries) {
      const live = e.status.state === "starting" || e.status.state === "running" || e.status.state === "stopping";
      if (live) continue;
      const rt = this.paths.vmRuntimeDir(e.id);
      // Stale socket: only remove when nothing answers on it. win32 named
      // pipes vanish with the server process — no stale-file case exists.
      const sock = controlSocket(rt, "worker");
      if (process.platform !== "win32" && fs.existsSync(sock) && !(await probeSocket(sock))) {
        try {
          fs.unlinkSync(sock);
          report.cleaned.push(sock);
        } catch {
          /* ignore */
        }
      }
      const pidFile = path.join(rt, "worker.pid");
      try {
        const info = JSON.parse(fs.readFileSync(pidFile, "utf8")) as { pid: number };
        if (!pidAlive(info.pid)) {
          fs.unlinkSync(pidFile);
          report.cleaned.push(pidFile);
        }
      } catch {
        /* nothing */
      }
      // Overlay integrity (dirty after unclean shutdown).
      const overlay = path.join(this.paths.vmDir(e.id), "overlay.qcow2");
      if (fs.existsSync(overlay)) {
        try {
          report.overlays.push(await this.checkOverlay(overlay, opts.repair === true));
        } catch (err) {
          report.errors.push(`${e.id}: qemu-img check failed: ${(err as Error).message}`);
        }
      }
    }
    // Sweep crashed-create/import tmp dirs whose creating pid is dead.
    for (const dir of [this.paths.vmsDir(), this.paths.basesDir()]) {
      let names: string[] = [];
      try {
        names = fs.readdirSync(dir);
      } catch {
        continue;
      }
      for (const name of names) {
        // Crashed-create/import leftovers: `.tmp-<id>-<pid>` (vms) or
        // `<hash>.tmp-<pid>` (bases). The pid is the trailing dash group.
        const m = /-(\d+)$/.exec(name);
        const isTmp = name.startsWith(".tmp-") || name.includes(".tmp-");
        if (!isTmp || !m) continue;
        const ownerPid = Number(m[1]);
        if (pidAlive(ownerPid)) continue; // a live sibling process is mid-create
        const full = path.join(dir, name);
        fs.rmSync(full, { recursive: true, force: true });
        report.cleaned.push(full);
      }
    }
    return report;
  }

  /**
   * `qemu-img check` on a VM's overlay without repairing (the `vb start`
   * dirty-overlay gate). Missing overlay counts as not clean.
   */
  async overlayCheck(vmDir: string): Promise<OverlayCheck> {
    return this.checkOverlay(path.join(vmDir, "overlay.qcow2"), false);
  }

  private async checkOverlay(overlay: string, repair: boolean): Promise<OverlayCheck> {
    const args = repair ? ["check", "-r", "all", overlay] : ["check", overlay];
    try {
      const stdout = await this.qemuImg(args);
      return { overlay, clean: true, output: stdout.trim().split("\n").slice(-3).join(" | ") };
    } catch (err) {
      const e = err as Error & { stdout?: string; code?: number };
      return { overlay, clean: false, output: (e.stdout ?? e.message).toString().trim().split("\n").slice(-3).join(" | ") };
    }
  }

  // ---- internals ----

  private async qemuImg(args: string[]): Promise<string> {
    const { stdout } = await execFileAsync(this.paths.qemuImgPath(), args);
    return stdout;
  }

  /** Structured `qemu-img info` (used by tests and doctor). */
  async imageInfo(file: string): Promise<Record<string, unknown>> {
    // --force-share: metadata inspection must work while a live QEMU holds
    // the image's write lock (e.g. asserting the overlay chain of a running VM).
    const out = await this.qemuImg(["info", "--output=json", "--force-share", file]);
    return JSON.parse(out) as Record<string, unknown>;
  }

  private async killWorker(id: string, pid?: number): Promise<void> {
    let target = pid;
    if (!target) {
      try {
        target = (JSON.parse(fs.readFileSync(path.join(this.paths.vmRuntimeDir(id), "worker.pid"), "utf8")) as { pid: number }).pid;
      } catch {
        /* nothing to kill */
      }
    }
    if (!target || !pidAlive(target)) return;
    process.kill(target, "SIGTERM");
    const deadline = Date.now() + 15_000;
    while (pidAlive(target) && Date.now() < deadline) {
      await new Promise((r) => setTimeout(r, 100));
    }
    if (pidAlive(target)) {
      this.log(`worker ${target} ignored SIGTERM for vm '${id}' — SIGKILL`);
      process.kill(target, "SIGKILL");
      await new Promise((r) => setTimeout(r, 500));
    }
  }
}
