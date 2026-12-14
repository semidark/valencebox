import { app } from "electron";
import * as fs from "fs";
import * as net from "net";
import * as path from "path";
import { GuestArch } from "./guest-profile";

function isDev(): boolean {
  if (typeof app === "undefined" || app === null) return true;
  return !app.isPackaged;
}

function resourceDir(): string {
  // Packaged: process.resourcesPath is the app bundle Resources directory.
  // Dev: <sandbox>/resources/
  return isDev() ? path.resolve(__dirname, "..", "..", "resources") : process.resourcesPath;
}

export function imagesDir(): string {
  // Packaged: flat under process.resourcesPath alongside qemu/.
  // Dev: <sandbox>/images/
  return isDev() ? path.resolve(__dirname, "..", "..", "images") : path.join(process.resourcesPath, "images");
}

export function qemuPlatformDir(): string {
  return path.join(resourceDir(), "qemu", process.platform);
}

export interface VmTransport {
  type: "unix" | "tcp";
  /** For Unix: socket path. For TCP: port number as string. */
  local: string;
  /** For Unix: socket path. For TCP: port number as string. */
  connectPath: string;
}

function qemuBinaryCandidates(arch?: GuestArch): string[] {
  const binary = arch === "aarch64" ? "qemu-system-aarch64" : "qemu-system-x86_64";
  return process.platform === "win32" ? [`${binary}.exe`, binary] : [binary];
}

/** Non-throwing existence probe (asset selection); use qemuBinaryPath() to resolve. */
export function qemuBinaryExists(arch?: GuestArch): boolean {
  return qemuBinaryCandidates(arch).some((name) => fs.existsSync(path.join(qemuPlatformDir(), name)));
}

export function qemuBinaryPath(arch?: GuestArch): string {
  // ValenceBox NEVER falls back to a system QEMU (PATH or otherwise): the
  // built, staged binary is the only QEMU the app may run. Missing binary is
  // a hard error with build instructions, not a silent degradation.
  const dir = qemuPlatformDir();
  for (const name of qemuBinaryCandidates(arch)) {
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

export function firmwareDir(): string {
  const dir = path.join(qemuPlatformDir(), "pc-bios");
  if (!fs.existsSync(dir)) {
    throw new Error(
      `QEMU firmware directory not found at ${dir}.\n` +
        `Run the QEMU build for this platform first (scripts/build-qemu.sh or scripts/build-qemu.ps1).`
    );
  }
  return dir;
}

/** Provenance record emitted by the build scripts (MANIFEST.json). */
export interface QemuBuildManifest {
  qemuVersion: string;
  tarballSha256: string;
  targetList: string;
  builtAt: string;
  binaries: Record<string, string>;
}

/** Read the staged build manifest, or null when absent/unreadable. */
export function qemuManifest(): QemuBuildManifest | null {
  try {
    const raw = fs.readFileSync(path.join(qemuPlatformDir(), "MANIFEST.json"), "utf8");
    return JSON.parse(raw) as QemuBuildManifest;
  } catch {
    return null;
  }
}

/**
 * Allocate a platform-appropriate serial transport.
 *
 * - Linux / macOS: Unix domain socket inside tmpDir, chmod 0600 after creation.
 * - Windows: named pipe (\\.\pipe\valencebox-serial-<uuid>); default ACL
 *   restricts access to the creator user + admins.
 */
export async function allocSerialTransport(tmpDir: string): Promise<VmTransport> {
  if (process.platform === "win32") {
    // Windows: TCP on 127.0.0.1 with random port — named pipes have a
    // chardev read bug in this QEMU build (greeting works, commands don't).
    // Bug observed on 9.2.4; re-verify named pipes on the pinned 11.1.x
    // build from a Windows host before removing this workaround.
    const port = await getRandomFreePort();
    return { type: "tcp", local: String(port), connectPath: String(port) };
  }
  const sock = path.join(tmpDir, "serial.sock");
  return { type: "unix", local: sock, connectPath: sock };
}

/**
 * Allocate a platform-appropriate QMP transport.
 *
 * - Linux / macOS: Unix domain socket inside tmpDir, chmod 0600 after creation.
 * - Windows: TCP on 127.0.0.1 (same reason as serial).
 */
export async function allocQmpTransport(tmpDir: string): Promise<VmTransport> {
  if (process.platform === "win32") {
    const port = await getRandomFreePort();
    return { type: "tcp", local: String(port), connectPath: String(port) };
  }
  const sock = path.join(tmpDir, "qmp.sock");
  return { type: "unix", local: sock, connectPath: sock };
}

/**
 * Allocate a platform-appropriate PTY transport for virtio-serial (virtserialport).
 *
 * - Linux / macOS: Unix domain socket inside tmpDir, chmod 0600 after creation.
 * - Windows: TCP on 127.0.0.1 (same reason as serial).
 */
export async function allocPtyTransport(tmpDir: string): Promise<VmTransport> {
  if (process.platform === "win32") {
    const port = await getRandomFreePort();
    return { type: "tcp", local: String(port), connectPath: String(port) };
  }
  const sock = path.join(tmpDir, "pty.sock");
  return { type: "unix", local: sock, connectPath: sock };
}

/**
 * Allocate a platform-appropriate transport for the virtio-serial mux tunnel
 * (virtserialport name=mux).
 *
 * - Linux / macOS: Unix domain socket inside tmpDir, chmod 0600 after creation.
 * - Windows: TCP on 127.0.0.1 (same reason as serial).
 */
export async function allocMuxTransport(tmpDir: string): Promise<VmTransport> {
  if (process.platform === "win32") {
    const port = await getRandomFreePort();
    return { type: "tcp", local: String(port), connectPath: String(port) };
  }
  const sock = path.join(tmpDir, "mux.sock");
  return { type: "unix", local: sock, connectPath: sock };
}

export function getRandomFreePort(): Promise<number> {
  return new Promise((resolve, reject) => {
    const srv = net.createServer();
    srv.listen(0, "127.0.0.1", () => {
      const port = (srv.address() as net.AddressInfo).port;
      srv.close(() => resolve(port));
    });
    srv.on("error", reject);
  });
}

function archSuffix(arch?: GuestArch): string {
  return arch === "aarch64" ? "-arm64" : "";
}

export function rootQcow2Path(arch?: GuestArch): string {
  return path.join(imagesDir(), `root${archSuffix(arch)}.qcow2`);
}

export function workspaceQcow2Path(arch?: GuestArch): string {
  return path.join(imagesDir(), `workspace${archSuffix(arch)}.qcow2`);
}

export function kernelPath(arch?: GuestArch): string {
  return path.join(imagesDir(), `vmlinuz${archSuffix(arch)}.bin`);
}

export function initrdPath(arch?: GuestArch): string {
  return path.join(imagesDir(), `initramfs${archSuffix(arch)}.bin`);
}
