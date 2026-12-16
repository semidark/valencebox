// Host-side port forwards for strict network mode (design item 28: socket
// inversion). The worker binds NO TCP forwarding listener: each forward is a
// per-VM Unix socket in the VM runtime dir (`ssh.sock` …) bridged over mux
// streams (OPEN "fwd:<guestPort>") to the guest's loopback service. This
// removes the host port-collision class and the loopback attack surface; the
// consumer side is `vb __sshbridge <id> <name>` (stdio ↔ socket bridge,
// `bridgeSocketToStdio` below) because `nc -U` does not exist on Windows.
//
// `startTcpPortForwards` remains ONLY for the legacy Electron in-process path
// until P3 repoints it to the worker; it is deleted with that repoint.

import * as fs from "fs";
import * as net from "net";
import * as path from "path";
import { PortForward } from "../config";
import { MuxChannel } from "./mux-channel";
import { fwdTarget } from "./mux-rpc";
import { VmCondition } from "../shared/ipc";

export interface PortForwardHandle {
  close(): void;
}

/** Called for every non-fatal forward failure so it can surface as a VM condition. */
export type PortForwardConditionSink = (condition: Omit<VmCondition, "at">) => void;

/** Socket file name for a forward: explicit name, else ssh-by-port, else fwd-<port>. */
export function forwardSocketName(fwd: PortForward): string {
  if (fwd.name) return fwd.name;
  return fwd.guestPort === 22 ? "ssh" : `fwd-${fwd.guestPort}`;
}

export function forwardSocketPath(runtimeDir: string, fwd: PortForward): string {
  return path.join(runtimeDir, `${forwardSocketName(fwd)}.sock`);
}

/**
 * Bind one Unix socket per forward and bridge connections onto mux streams.
 * Called only from the worker AFTER the per-VM lock (worker.sock) is held, so
 * any socket file already at the path is stale by construction (a crashed
 * previous worker) and is unlinked before binding. On clean close the socket
 * files are removed (Node does not unlink Unix sockets on server close).
 */
export function startForwardSockets(
  mux: MuxChannel,
  runtimeDir: string,
  forwards: PortForward[],
  onCondition?: PortForwardConditionSink,
): PortForwardHandle {
  const servers: net.Server[] = [];
  const sockets = new Set<net.Socket>();
  const boundPaths: string[] = [];
  const report = (code: string, message: string) => {
    console.error(`[port-forwards] ${code}: ${message}`);
    try {
      onCondition?.({ name: "port-forward", code, message });
    } catch { /* sink must never break the forward path */ }
  };

  // Two forwards resolving to the same socket name would silently shadow
  // each other — that is a config error, not a runtime condition.
  const names = new Set<string>();
  for (const fwd of forwards) {
    const name = forwardSocketName(fwd);
    if (names.has(name)) {
      throw new Error(`port-forwards: duplicate socket name "${name}" (guestPort ${fwd.guestPort}); names must be unique`);
    }
    names.add(name);
  }

  for (const fwd of forwards) {
    if ((fwd.protocol ?? "tcp") !== "tcp") {
      console.warn(`[port-forwards] skipping non-TCP forward →guest:${fwd.guestPort}`);
      continue;
    }
    const sockPath = forwardSocketPath(runtimeDir, fwd);
    const label = fwd.label ?? `${forwardSocketName(fwd)}→guest:${fwd.guestPort}`;
    try {
      if (fs.existsSync(sockPath)) fs.unlinkSync(sockPath);
    } catch {
      /* platform quirk; the bind below will report it */
    }
    const srv = net.createServer((sock) => {
      sockets.add(sock);
      sock.once("close", () => sockets.delete(sock));
      mux.openStream(fwdTarget(fwd.guestPort)).then((stream) => {
        if (sock.destroyed) {
          stream.destroy();
          return;
        }
        stream.on("error", () => sock.destroy());
        sock.on("error", () => stream.destroy());
        sock.on("close", () => stream.destroy());
        stream.on("close", () => sock.destroy());
        stream.pipe(sock);
        sock.pipe(stream);
      }).catch((err) => {
        report("MUX_OPEN_FAILED", `${label}: stream open failed: ${err.message}`);
        sock.destroy();
      });
    });
    srv.on("error", (err: NodeJS.ErrnoException) => {
      report(err.code ?? "BIND_FAILED", `${label}: ${err.message}`);
    });
    srv.listen(sockPath, () => {
      try {
        fs.chmodSync(sockPath, 0o600); // same-uid is the boundary
      } catch {
        /* Windows AF_UNIX: ACLs are the boundary */
      }
      console.log(`[port-forwards] ${label} bridging on ${sockPath}`);
    });
    boundPaths.push(sockPath);
    servers.push(srv);
  }

  return {
    close() {
      for (const s of servers) s.close();
      for (const s of sockets) s.destroy();
      for (const p of boundPaths) {
        try {
          fs.unlinkSync(p);
        } catch { /* already gone */ }
      }
    },
  };
}

/**
 * `vb __sshbridge <id> <name>` core: bridge this process's stdio onto a
 * forward socket (used as ssh's ProxyCommand; replaces `nc -U`, which does
 * not exist on Windows). Resolves when the socket closes cleanly.
 */
export function bridgeSocketToStdio(sockPath: string): Promise<void> {
  return new Promise((resolve, reject) => {
    const sock = net.createConnection(sockPath);
    sock.pipe(process.stdout);
    process.stdin.pipe(sock);
    sock.once("error", (err) => reject(err));
    sock.once("close", () => resolve());
    process.stdin.once("end", () => sock.end());
  });
}

/** Legacy TCP listener path (Electron in-process engine only; deleted in P3). */
export function startTcpPortForwards(
  mux: MuxChannel,
  forwards: PortForward[],
  onCondition?: PortForwardConditionSink,
): PortForwardHandle {
  const servers: net.Server[] = [];
  const sockets = new Set<net.Socket>();

  const report = (code: string, message: string) => {
    console.error(`[port-forwards] ${code}: ${message}`);
    try {
      onCondition?.({ name: "port-forward", code, message });
    } catch { /* sink must never break the forward path */ }
  };

  for (const fwd of forwards) {
    if ((fwd.protocol ?? "tcp") !== "tcp") {
      // Config validation rejects UDP forwards in strict mode; this is a
      // belt-and-suspenders skip for direct callers.
      console.warn(`[port-forwards] skipping non-TCP forward ${fwd.hostPort}→${fwd.guestPort}`);
      continue;
    }
    const bindIp = fwd.hostIp ?? "127.0.0.1";
    const label = fwd.label ?? `${bindIp}:${fwd.hostPort}→guest:${fwd.guestPort}`;
    const srv = net.createServer((sock) => {
      sockets.add(sock);
      sock.once("close", () => sockets.delete(sock));
      mux.openStream(fwdTarget(fwd.guestPort)).then((stream) => {
        if (sock.destroyed) {
          stream.destroy();
          return;
        }
        stream.on("error", () => sock.destroy());
        sock.on("error", () => stream.destroy());
        sock.on("close", () => stream.destroy());
        stream.on("close", () => sock.destroy());
        stream.pipe(sock);
        sock.pipe(stream);
      }).catch((err) => {
        report("MUX_OPEN_FAILED", `${label}: stream open failed: ${err.message}`);
        sock.destroy();
      });
    });
    // A bind failure (EADDRINUSE on the default 2222 is the common case) must
    // be a visible VM condition, not just a console line: the VM otherwise
    // reports ready while the forward the user asked for does not exist.
    srv.on("error", (err: NodeJS.ErrnoException) => {
      report(err.code ?? "BIND_FAILED", `${label}: ${err.message}`);
    });
    srv.listen(fwd.hostPort, bindIp, () => {
      console.log(`[port-forwards] ${label} listening`);
    });
    servers.push(srv);
  }

  return {
    close() {
      for (const s of servers) s.close();
      for (const s of sockets) s.destroy();
    },
  };
}
