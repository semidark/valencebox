// Platform-appropriate VM transport allocation (design P1 item 8 split of
// asset-paths.ts: transport allocators are Electron-free and live in core/).
// Electron-only path discovery stays in src/main/asset-paths.ts.

import * as net from "net";
import * as path from "path";

export interface VmTransport {
  type: "unix" | "tcp";
  /** For Unix: socket path. For TCP: port number as string. */
  local: string;
  /** For Unix: socket path. For TCP: port number as string. */
  connectPath: string;
}

/**
 * Allocate a platform-appropriate serial transport.
 *
 * - Linux / macOS: Unix domain socket inside tmpDir, chmod 0600 after creation.
 * - Windows: TCP on 127.0.0.1 with random port — named pipes have a
 *   chardev read bug in this QEMU build (greeting works, commands don't).
 *   Bug observed on 9.2.4; re-verify named pipes on the pinned 11.1.x
 *   build from a Windows host before removing this workaround.
 */
export async function allocSerialTransport(tmpDir: string): Promise<VmTransport> {
  if (process.platform === "win32") {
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
