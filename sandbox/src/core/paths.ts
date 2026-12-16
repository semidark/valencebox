// Staged-asset resolvers (design P1 item 8 split of asset-paths.ts: pure
// resolvers live in core/, Electron-only discovery stays in src/main/asset-paths.ts).
//
// The resolvers are parameterized by an explicit asset root that the host
// layer must install once at startup via configureAssetRoots() — `core/`
// never touches `electron` or `process.resourcesPath` (P1 boundary test).
// Item 9 replaces this module-level seam with a proper `Paths` interface.

import * as fs from "fs";
import * as path from "path";
import { GuestArch } from "./guest-profile";

export interface AssetRoots {
  /** Directory containing `qemu/<platform>/` (QEMU binary, pc-bios, MANIFEST.json). */
  resourceRoot: string;
  /** Directory containing the guest images (root.qcow2, workspace.qcow2, kernel, initrd). */
  imagesRoot: string;
}

let configuredRoots: AssetRoots | null = null;

/** Install the asset roots. Called once by the host layer (Electron main, or
 * the `vb` CLI in P3) before any resolver is used. */
export function configureAssetRoots(roots: AssetRoots): void {
  configuredRoots = roots;
}

function roots(): AssetRoots {
  if (!configuredRoots) {
    throw new Error(
      "core asset roots not configured — the host layer must call configureAssetRoots() before resolving assets " +
      "(Electron main does this via src/main/asset-paths.ts at module load)."
    );
  }
  return configuredRoots;
}

export function imagesDir(): string {
  return roots().imagesRoot;
}

export function qemuPlatformDir(): string {
  return path.join(roots().resourceRoot, "qemu", process.platform);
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
