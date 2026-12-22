// Control-plane socket addressing (design item 28).
//
// POSIX: AF_UNIX socket files under the VM runtime dir (`worker.sock`,
// `<name>.sock`).
//
// win32: Node's net module has NO AF_UNIX support — libuv implements pipe
// handles as named pipes on Windows, so a filesystem path passed to
// listen()/connect() fails with a misleading EACCES (CreateNamedPipeW →
// ERROR_PATH_NOT_FOUND → UV_EACCES; verified on Node 24/26, libuv 1.52.1,
// Windows 26300 — the OS itself does support AF_UNIX, .NET proves it). So on
// win32 every named control socket maps to a named pipe. The pipe name embeds
// a hash of the runtime dir: the pipe namespace is machine-global, and the
// hash scopes it to this state root (per-user, per-VALENCEBOX_STATE_DIR).
// Lock semantics survive: libuv binds with FILE_FLAG_FIRST_PIPE_INSTANCE, so
// a second bind fails EADDRINUSE exactly like a POSIX socket file, and a
// crashed server's pipe vanishes with the process (no stale-file case).
import * as crypto from "crypto";
import * as path from "path";

/** Address for the named control socket `name` under `runtimeDir`. */
export function controlSocket(runtimeDir: string, name: string): string {
  if (process.platform !== "win32") return path.join(runtimeDir, `${name}.sock`);
  const scope = crypto.createHash("sha256").update(runtimeDir.toLowerCase()).digest("hex").slice(0, 16);
  return `\\\\.\\pipe\\valencebox-${scope}-${name}`;
}
