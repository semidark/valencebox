// Electron-side asset discovery (design P1 item 8/10 split): this module is
// the ONLY place that knows how to locate staged assets from the Electron host
// (app.isPackaged / process.resourcesPath, or the dev-tree fallback). It
// installs the roots into core/paths and re-exports the resolvers so existing
// call sites keep working unchanged. Engine code under core/ must import the
// resolvers from core/paths, never from here.

import { app } from "electron";
import * as path from "path";
import { configureAssetRoots } from "../core/paths";

function isDev(): boolean {
  if (typeof app === "undefined" || app === null) return true;
  return !app.isPackaged;
}

function resourceDir(): string {
  // Packaged: process.resourcesPath is the app bundle Resources directory.
  // Dev (or plain-Node tests importing this module): <sandbox>/resources/
  return isDev() ? path.resolve(__dirname, "..", "..", "resources") : process.resourcesPath;
}

function imagesDirDev(): string {
  // Packaged: flat under process.resourcesPath alongside qemu/.
  // Dev: <sandbox>/images/
  return isDev() ? path.resolve(__dirname, "..", "..", "images") : path.join(process.resourcesPath, "images");
}

// Install the roots at module load: importing this module is the host's
// declaration that Electron-side discovery is available.
configureAssetRoots({ resourceRoot: resourceDir(), imagesRoot: imagesDirDev() });

export {
  imagesDir,
  qemuPlatformDir,
  qemuBinaryExists,
  qemuBinaryPath,
  firmwareDir,
  qemuManifest,
  rootQcow2Path,
  workspaceQcow2Path,
  kernelPath,
  initrdPath,
  QemuBuildManifest,
} from "../core/paths";
export {
  VmTransport,
  allocSerialTransport,
  allocQmpTransport,
  allocPtyTransport,
  allocMuxTransport,
  getRandomFreePort,
} from "../core/transports";
