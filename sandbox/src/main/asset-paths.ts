// Electron-side path discovery (design P1 item 10): the ONLY module that
// knows how the Electron host locates staged assets. It constructs the core
// `Paths` with explicit roots — no `__dirname`-relative resolution (that was
// the relocation trap: it silently broke whenever engine code moved), and no
// plain-Node fallback (engine code and tests construct `Paths` explicitly).

import { app } from "electron";
import * as path from "path";
import { Paths } from "../core/paths";

export function discoverPaths(): Paths {
  if (app.isPackaged) {
    // Packaged: flat under process.resourcesPath alongside qemu/.
    return new Paths({
      resourceRoot: process.resourcesPath,
      imagesRoot: path.join(process.resourcesPath, "images"),
    });
  }
  // Dev: app root is <sandbox>/ (the directory with package.json).
  const appRoot = app.getAppPath();
  return new Paths({
    resourceRoot: path.join(appRoot, "resources"),
    imagesRoot: path.join(appRoot, "images"),
  });
}

/** The app-wide Paths instance. Constructed lazily so importing this module
 * before app "ready" is safe (app.getAppPath() is valid from module load). */
export const paths: Paths = discoverPaths();
