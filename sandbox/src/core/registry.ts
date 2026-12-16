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
import { LastExit, VmStatus, deriveState, isTerminalState, parseLastExit } from "./state";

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

function archSuffix(arch: GuestArch): string {
  return arch === "aarch64" ? "-aarch64" : "";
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
      const srcManifest = path.join(sourceDir, "base-manifest.json");
      if (fs.existsSync(srcManifest)) {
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
    const socketReachable = await probeSocket(path.join(this.paths.vmRuntimeDir(id), "worker.sock"));
    workerAlive = workerAlive || socketReachable;
    entry.workerPid = workerPid;

    let lastExit: LastExit | undefined;
    try {
      lastExit = parseLastExit(fs.readFileSync(path.join(vmDir, "state", "last-exit"), "utf8"));
    } catch {
      /* no hint */
    }
    entry.status = deriveState({ workerAlive, qemuAlive: false, socketReachable, lastExit });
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
    const baseCheck = verifyBaseImage(this.paths.basesDir(), meta.baseHash);
    if (!baseCheck.ok) throw new Error(`cannot rebuild: ${baseCheck.reason}`);
    const vmDir = this.paths.vmDir(id);
    const generation = `gen-${Date.now().toString(36)}-${crypto.randomBytes(3).toString("hex")}`;

    // Build replacements in tmp, then rename file-by-file onto the old ones.
    const tmp = path.join(this.paths.vmsDir(), `.tmp-${id}-${process.pid}`);
    fs.rmSync(tmp, { recursive: true, force: true });
    fs.mkdirSync(tmp, { mode: 0o700 });
    try {
      const backing = path
        .relative(vmDir, path.join(this.paths.basesDir(), meta.baseHash, "root.qcow2"))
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

      const next: VmMeta = { ...meta, generation };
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

  // ---- internals ----

  private async qemuImg(args: string[]): Promise<string> {
    const { stdout } = await execFileAsync(this.paths.qemuImgPath(), args);
    return stdout;
  }

  /** Structured `qemu-img info` (used by tests and doctor). */
  async imageInfo(file: string): Promise<Record<string, unknown>> {
    const out = await this.qemuImg(["info", "--output=json", file]);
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
