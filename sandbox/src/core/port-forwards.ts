// Host-side TCP port forwards for strict network mode. Replaces SLIRP
// hostfwd: each forward is a host listener whose connections are bridged over
// mux streams (OPEN "fwd:<guestPort>") to the guest's loopback service.

import * as net from "net";
import { PortForward } from "../config";
import { MuxChannel } from "./mux-channel";
import { VmCondition } from "../shared/ipc";

export interface PortForwardHandle {
  close(): void;
}

/** Called for every non-fatal forward failure so it can surface as a VM condition. */
export type PortForwardConditionSink = (condition: Omit<VmCondition, "at">) => void;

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
      mux.openStream(`fwd:${fwd.guestPort}`).then((stream) => {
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
