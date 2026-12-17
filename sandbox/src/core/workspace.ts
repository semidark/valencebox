import * as fs from "fs";
import * as fsp from "fs/promises";
import * as path from "path";
import { SandboxAppConfig } from "../config";
import { createLogger } from "./logger";

const log = createLogger({ subsystem: "shutdown" });

/**
 * Resolve the host workspace dir (design item 25): the `WORKSPACE_DIR` env
 * fallback is REMOVED (an inherited spawn environment must never silently
 * point a VM at a different host dir — meta.json's VmSpec is authoritative),
 * and the default is a PER-VM dir, not the old shared `userData/workspace`.
 */
export function resolveWorkspaceDir(cfg: SandboxAppConfig, defaultRoot: string, vmId: string): string {
  if (cfg.workspaceDir) return cfg.workspaceDir;
  const workspace = path.join(defaultRoot, "workspaces", vmId);
  fs.mkdirSync(workspace, { recursive: true });
  return workspace;
}

/** Never recurse into a workspace, including one left by an older app version. */
export async function cleanupRuntimeDir(tmpDir: string): Promise<void> {
  const runtimeFiles = ["serial.sock", "qmp.sock", "pty.sock", "mux.sock", "share-config.json", "mitm-ca.pem"];
  await Promise.all(runtimeFiles.map(async (name) => {
    try { await fsp.unlink(path.join(tmpDir, name)); }
    catch (err: any) { if (err.code !== "ENOENT") throw err; }
  }));
  try {
    await fsp.rmdir(tmpDir);
  } catch (err: any) {
    if (err.code === "ENOTEMPTY" || err.code === "EEXIST") {
      log.info(`retained nonempty runtime directory: ${tmpDir}`);
    } else if (err.code !== "ENOENT") {
      throw err;
    }
  }
}
