// Packaged vs dev runtime layout resolution (P0 local directory packaging).
//
// The P0 packaged layout places the application package inside the platform
// resources dir, with QEMU and images as SIBLINGS of the package root:
//
//   <resources>/app/{package.json,dist,node_modules}   <- package root
//   <resources>/qemu/<platform>/                        <- resource root
//   <resources>/images/                                 <- images root
//
// so from the package root the resource root is the parent directory and the
// images root is `<parent>/images`. The dev layout keeps both under the
// package root (`<packageRoot>/resources`, `<packageRoot>/images`), which is
// the pre-packaging default the `vb` CLI has always used.
//
// Which layout applies is declared EXPLICITLY by the package metadata marker
// `valenceboxRuntimeLayout: 1`, written into the packaged package.json by the
// builder's extraMetadata. The marker is the ONLY signal — never a heuristic
// based on which directories happen to exist next to the package. A marker
// with an unsupported value fails closed: silently guessing a layout could
// point the engine at the wrong QEMU/images tree (AGENTS.md: bundle, don't
// assume; missing staged assets are hard errors, never silent degradation).
//
// Electron-free by design (same rule as core/paths.ts): reads only fs/path
// and the package.json at the given package root. No `electron`, no
// `process.resourcesPath`, no core resource discovery — the CLI runs this
// under plain system Node.

import * as fs from "fs";
import * as path from "path";

/** Package.json key declaring the runtime layout (written by extraMetadata). */
export const RUNTIME_LAYOUT_MARKER = "valenceboxRuntimeLayout";

/** The only layout version this build understands. */
export const RUNTIME_LAYOUT_VERSION = 1;

export interface RuntimeLayout {
  /** Directory containing `qemu/<platform>/`. */
  resourceRoot: string;
  /** Directory containing the guest images. */
  imagesRoot: string;
  /** True when the metadata marker declared the packaged (sibling) layout. */
  packaged: boolean;
  /** Directory containing the package.json the layout was resolved from. */
  packageRoot: string;
  /** The package.json that was read (for error messages). */
  packageJsonPath: string;
}

export class RuntimeLayoutError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "RuntimeLayoutError";
  }
}

/**
 * Resolve the resource/images roots from a package root and its metadata
 * marker. A missing package.json (or a package.json without the marker) is
 * the dev layout — the marker's absence is the explicit dev signal, not an
 * existence probe. An unreadable/unparsable package.json or a marker with an
 * unsupported value throws `RuntimeLayoutError` (fail closed).
 */
export function resolveRuntimeLayout(packageRoot: string): RuntimeLayout {
  const packageJsonPath = path.join(packageRoot, "package.json");
  let marker: unknown;
  let declared = false;
  if (fs.existsSync(packageJsonPath)) {
    let pkg: unknown;
    try {
      pkg = JSON.parse(fs.readFileSync(packageJsonPath, "utf8"));
    } catch (err) {
      throw new RuntimeLayoutError(
        `cannot read package metadata at ${packageJsonPath}: ${err instanceof Error ? err.message : String(err)}.\n` +
          `Refusing to guess the runtime layout — repair the installation or run from a source checkout.`,
      );
    }
    if (pkg !== null && typeof pkg === "object" && RUNTIME_LAYOUT_MARKER in pkg) {
      declared = true;
      marker = (pkg as Record<string, unknown>)[RUNTIME_LAYOUT_MARKER];
    }
  }
  if (!declared) {
    // Dev/source layout: everything under the package root.
    return {
      resourceRoot: path.join(packageRoot, "resources"),
      imagesRoot: path.join(packageRoot, "images"),
      packaged: false,
      packageRoot,
      packageJsonPath,
    };
  }
  if (marker !== RUNTIME_LAYOUT_VERSION) {
    throw new RuntimeLayoutError(
      `${packageJsonPath} declares ${RUNTIME_LAYOUT_MARKER}=${JSON.stringify(marker)}; ` +
        `this build supports only ${RUNTIME_LAYOUT_MARKER}=${RUNTIME_LAYOUT_VERSION}. ` +
        `Refusing to guess the runtime layout — update ValenceBox to a build that supports this package, ` +
        `or rebuild the package with the supported marker.`,
    );
  }
  // Packaged P0 layout: resources/app/ with qemu/ and images/ as siblings.
  const appDir = path.resolve(packageRoot);
  const resourcesDir = path.resolve(appDir, "..");
  return {
    resourceRoot: resourcesDir,
    imagesRoot: path.join(resourcesDir, "images"),
    packaged: true,
    packageRoot: appDir,
    packageJsonPath,
  };
}
