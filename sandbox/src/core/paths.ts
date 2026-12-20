// Staged-asset and host-location resolution (design P1 item 9).
//
// `Paths` is the core's ONLY handle on host locations. The resource root is
// always explicit (constructor arg; the `vb` CLI passes `--resources-root`,
// the Electron shell passes app.getAppPath()/process.resourcesPath) —
// `process.resourcesPath` is `undefined` under system Node and must never be
// relied on inside `core/`. This kills the old asset-paths `__dirname`/isDev
// relocation trap: engine code no longer resolves bundle paths relative to
// the file that happens to import it.
//
// Electron-free by design (P1 boundary test enforces it).

import * as fs from "fs";
import * as os from "os";
import * as path from "path";
import { GuestArch } from "./guest-profile";

export interface PathsOptions {
  /** Directory containing `qemu/<platform>/` (QEMU binaries, pc-bios, MANIFEST.json). Required, explicit. */
  resourceRoot: string;
  /** Directory containing guest images (root.qcow2, workspace.qcow2, kernel, initrd). Required, explicit. */
  imagesRoot: string;
  /** State dir root. Default: platform state dir (see table in design "Host Layout"). */
  stateRoot?: string;
  /** Runtime dir root. Default: platform runtime dir (short paths — sun_path budget). */
  runtimeRoot?: string;
}

function localAppData(): string {
  return process.env.LOCALAPPDATA ?? path.join(os.homedir(), "AppData", "Local");
}

/** Platform state dir (design "Host Layout" table): durable data, `bases/`, `vms/`. */
export function defaultStateRoot(): string {
  if (process.platform === "win32") return path.join(localAppData(), "valencebox");
  if (process.platform === "darwin") return path.join(os.homedir(), ".local", "share", "valencebox");
  const xdg = process.env.XDG_DATA_HOME;
  return path.join(xdg || path.join(os.homedir(), ".local", "share"), "valencebox");
}

/**
 * Platform runtime dir (design "Host Layout" table): short paths, 0700.
 *
 * - Linux: `$XDG_RUNTIME_DIR/valencebox` (fallback `/run/user/<uid>`, then tmp).
 * - macOS: per-uid dir; `$TMPDIR` alone already eats ~44 of the 104-byte
 *   sun_path budget (spike F-M1), so prefer the short `/tmp/valencebox-<uid>`.
 * - Windows: `%LOCALAPPDATA%\valencebox\run`.
 */
export function defaultRuntimeRoot(): string {
  const uid = typeof process.getuid === "function" ? process.getuid() : undefined;
  if (process.platform === "win32") return path.join(localAppData(), "valencebox", "run");
  if (process.platform === "darwin") {
    return uid !== undefined ? `/tmp/valencebox-${uid}` : path.join(os.tmpdir(), "valencebox");
  }
  const xdg = process.env.XDG_RUNTIME_DIR;
  if (xdg) return path.join(xdg, "valencebox");
  if (uid !== undefined && fs.existsSync(`/run/user/${uid}`)) return path.join(`/run/user/${uid}`, "valencebox");
  return path.join(os.tmpdir(), `valencebox-${uid ?? 0}`);
}

export type SocketType = "unix" | "tcp";

export class Paths {
  readonly resourceRoot: string;
  readonly imagesRoot: string;
  readonly stateRoot: string;
  readonly runtimeRoot: string;

  constructor(opts: PathsOptions) {
    if (!opts || typeof opts.resourceRoot !== "string" || opts.resourceRoot.length === 0) {
      throw new Error("Paths: resourceRoot must be passed explicitly (never inferred from process.resourcesPath)");
    }
    if (typeof opts.imagesRoot !== "string" || opts.imagesRoot.length === 0) {
      throw new Error("Paths: imagesRoot must be passed explicitly");
    }
    this.resourceRoot = opts.resourceRoot;
    this.imagesRoot = opts.imagesRoot;
    this.stateRoot = opts.stateRoot ?? defaultStateRoot();
    this.runtimeRoot = opts.runtimeRoot ?? defaultRuntimeRoot();
  }

  // ---- state layout (P2 fills these in; resolved here so all clients agree) ----

  stateDir(): string { return this.stateRoot; }
  basesDir(): string { return path.join(this.stateRoot, "bases"); }
  vmsDir(): string { return path.join(this.stateRoot, "vms"); }
  vmDir(vmId: string): string { return path.join(this.stateRoot, "vms", vmId); }
  /** Per-VM runtime dir: short path under the platform runtime root (0700). */
  vmRuntimeDir(vmId: string): string { return path.join(this.runtimeRoot, vmId); }
  /** Where HostConfig lives (`<state-dir>/sandbox.config.json` precedence chain, P2). */
  configDir(): string { return this.stateRoot; }

  // ---- staged resources ----

  imagesDir(): string { return this.imagesRoot; }

  qemuPlatformDir(): string {
    return path.join(this.resourceRoot, "qemu", process.platform);
  }

  private qemuBinaryCandidates(arch?: GuestArch): string[] {
    const binary = arch === "aarch64" ? "qemu-system-aarch64" : "qemu-system-x86_64";
    return process.platform === "win32" ? [`${binary}.exe`, binary] : [binary];
  }

  /** Non-throwing existence probe (asset selection); use qemuBinaryPath() to resolve. */
  qemuBinaryExists(arch?: GuestArch): boolean {
    return this.qemuBinaryCandidates(arch).some((name) => fs.existsSync(path.join(this.qemuPlatformDir(), name)));
  }

  qemuBinaryPath(arch?: GuestArch): string {
    // ValenceBox NEVER falls back to a system QEMU (PATH or otherwise): the
    // built, staged binary is the only QEMU the app may run. Missing binary is
    // a hard error with build instructions, not a silent degradation.
    const dir = this.qemuPlatformDir();
    for (const name of this.qemuBinaryCandidates(arch)) {
      const p = path.join(dir, name);
      if (fs.existsSync(p)) return p;
    }
    const binary = arch === "aarch64" ? "qemu-system-aarch64" : "qemu-system-x86_64";
    const expected = path.join(dir, process.platform === "win32" ? `${binary}.exe` : binary);
    throw new Error(
      `QEMU binary not found at ${expected}.\n` +
        `ValenceBox does not use a system-installed QEMU. Build it for this platform first:\n` +
        `  Linux / macOS:  ./scripts/build-qemu.sh\n` +
        `  Windows:        scripts\\build-qemu.ps1`
    );
  }

  /**
   * Resolve the staged `qemu-img` (design item 9): staged on all three
   * platforms by the QEMU build scripts (PR #8) and hashed into
   * MANIFEST.json. Never `$PATH` — same rule as the QEMU binary. Used for
   * overlay create/info/check (P2 registry verbs, doctor).
   */
  qemuImgPath(): string {
    const candidates = process.platform === "win32" ? ["qemu-img.exe", "qemu-img"] : ["qemu-img"];
    const dir = this.qemuPlatformDir();
    for (const name of candidates) {
      const p = path.join(dir, name);
      if (fs.existsSync(p)) return p;
    }
    const expected = path.join(dir, process.platform === "win32" ? "qemu-img.exe" : "qemu-img");
    throw new Error(
      `qemu-img not found at ${expected}.\n` +
        `ValenceBox does not use a system-installed qemu-img. Build QEMU for this platform first:\n` +
        `  Linux / macOS:  ./scripts/build-qemu.sh\n` +
        `  Windows:        scripts\\build-qemu.ps1`
    );
  }

  firmwareDir(): string {
    const dir = path.join(this.qemuPlatformDir(), "pc-bios");
    if (!fs.existsSync(dir)) {
      throw new Error(
        `QEMU firmware directory not found at ${dir}.\n` +
          `Run the QEMU build for this platform first (scripts/build-qemu.sh or scripts/build-qemu.ps1).`
      );
    }
    return dir;
  }

  /** Provenance record emitted by the build scripts (MANIFEST.json). */
  qemuManifest(): QemuBuildManifest | null {
    try {
      const raw = fs.readFileSync(path.join(this.qemuPlatformDir(), "MANIFEST.json"), "utf8");
      return JSON.parse(raw) as QemuBuildManifest;
    } catch {
      return null;
    }
  }

  // ---- guest images ----

  rootQcow2Path(arch?: GuestArch): string {
    return path.join(this.imagesDir(), `root${archSuffix(arch)}.qcow2`);
  }

  workspaceQcow2Path(arch?: GuestArch): string {
    return path.join(this.imagesDir(), `workspace${archSuffix(arch)}.qcow2`);
  }

  kernelPath(arch?: GuestArch): string {
    return path.join(this.imagesDir(), `vmlinuz${archSuffix(arch)}.bin`);
  }

  initrdPath(arch?: GuestArch): string {
    return path.join(this.imagesDir(), `initramfs${archSuffix(arch)}.bin`);
  }

  // ---- platform socket capability (design "Host Layout" table) ----

  /**
   * Control-socket transport for this platform. AF_UNIX on Linux/macOS.
   * Windows: AF_UNIX exists since Win10 1803 but is unverified for this use
   * (P2 verification gate); until that gate passes, Windows uses loopback TCP
   * with token auth — which is also what the QEMU chardevs already use
   * (named-pipe chardev bug).
   */
  socketType(): SocketType {
    return process.platform === "win32" ? "tcp" : "unix";
  }
}

export interface QemuBuildManifest {
  qemuVersion: string;
  tarballSha256: string;
  targetList: string;
  builtAt: string;
  binaries: Record<string, string>;
}

function archSuffix(arch?: GuestArch): string {
  return arch === "aarch64" ? "-arm64" : "";
}
