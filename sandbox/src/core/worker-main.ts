// Per-VM detached worker (design item 20).
//
// Entry point under **system Node LTS** (never `ELECTRON_RUN_AS_NODE`):
// production runs `node dist/core/worker-main.js` (tsx is a devDependency,
// dev-only). The spawning client passes every location explicitly via argv —
// `process.resourcesPath` is `undefined` under system Node and `Paths`
// construction throws when a root is absent.
//
// Responsibilities (the per-VM lock, version handshake, and crash boundary
// in one file):
//   1. Bind `worker.sock` FIRST — the bind is the per-VM lock. EADDRINUSE +
//      liveness ping + lockfile check → exit "already running".
//   2. Write the pidfile with the identity nonce. The nonce stays host-side
//      (pidfile/lockfile) — never in QEMU argv, where `ps` would leak it.
//   3. Start `VmInstance` (the VM boots with the worker).
//   4. Serve the mux-framed RPC (core/mux-rpc.ts) on every accepted control
//      connection: `vm.hello` / `vm.get` / `vm.start` / `vm.stop`, plus
//      `attach` and `fwd:<guest-port>` stream bridges.
//   5. On exit record the last-exit reason (VmInstance writes stop/failure
//      reasons; a config-error death before the instance exists is recorded
//      here).
//
// stdio is wired to the per-VM log files by the spawning client; the worker
// itself only logs to stdout/stderr.

import * as crypto from "crypto";
import * as fs from "fs";
import * as net from "net";
import * as os from "os";
import * as path from "path";
import { MuxChannel } from "./mux-channel";
import {
  ATTACH_TARGET,
  PROTOCOL_VERSION,
  RpcMethod,
  RpcServer,
  RpcStreamHandler,
  fwdPort,
  fwdTarget,
  isFwdTarget,
} from "./mux-rpc";
import { VmInstance } from "./vm-instance";
import { Paths } from "./paths";
import { controlSocket } from "./sock";
import { aarch64Profile, x86_64Profile } from "./guest-profile";
import {
  HostConfig,
  META_SCHEMA_VERSION,
  VM_ID_RE,
  VmMeta,
  assertVmId,
  buildProxyConfig,
} from "./spec";
import { Registry, verifyBaseImage, baseUpgradeHint } from "./registry";
import { runArbitration } from "./arbitration";
import { deriveState, parseLastExit } from "./state";
import { createLogger, setDefaultVmId } from "./logger";

export { VM_ID_RE };

export interface WorkerArgs {
  vmId: string;
  stateDir: string;
  runtimeDir: string;
  resourceRoot: string;
  imagesRoot: string;
  hostConfigPath: string;
  /** Protocol version the spawning client claims; the worker's compiled-in
   * PROTOCOL_VERSION stays authoritative — a mismatch is answered by the
   * `vm.hello` handshake (with `stop` still permitted). */
  clientProtocolVersion: number;
  /** Override the refuse-boot base-hash check (design item 22). */
  allowBaseMismatch: boolean;
  /** Operation id of the spawning client action (Per-VM observability):
   * included in the worker's startup log trail. */
  op?: string;
}

const USAGE =
  "usage: worker-main --vm-id <id> --state-dir <dir> --runtime-dir <dir> " +
  "--resource-root <dir> --images-root <dir> --host-config <path> --protocol-version <n> " +
  "[--op <id>] [--allow-base-mismatch]";

export function parseWorkerArgv(argv: string[]): WorkerArgs {
  const flags = new Map<string, string>();
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (a === "--allow-base-mismatch") {
      flags.set("allow-base-mismatch", "1");
      continue;
    }
    if (!a.startsWith("--")) throw new Error(`worker: unexpected argument '${a}'\n${USAGE}`);
    const value = argv[i + 1];
    if (value === undefined || value.startsWith("--")) {
      throw new Error(`worker: ${a} requires a value\n${USAGE}`);
    }
    flags.set(a.slice(2), value);
    i++;
  }
  const need = (name: string): string => {
    const v = flags.get(name);
    if (!v) throw new Error(`worker: missing --${name}\n${USAGE}`);
    return v;
  };
  const vmId = need("vm-id");
  assertVmId(vmId);
  const protocol = Number(need("protocol-version"));
  if (!Number.isInteger(protocol)) throw new Error(`worker: --protocol-version must be an integer`);
  return {
    vmId,
    stateDir: need("state-dir"),
    runtimeDir: need("runtime-dir"),
    resourceRoot: need("resource-root"),
    imagesRoot: need("images-root"),
    hostConfigPath: need("host-config"),
    clientProtocolVersion: protocol,
    allowBaseMismatch: flags.get("allow-base-mismatch") === "1",
    op: flags.get("op"),
  };
}

function buildVersion(): string {
  try {
    const pkg = JSON.parse(fs.readFileSync(path.join(__dirname, "..", "..", "package.json"), "utf8"));
    return String(pkg.version ?? "0.0.0");
  } catch {
    return "0.0.0";
  }
}

function pidAlive(pid: number): boolean {
  try {
    process.kill(pid, 0);
    return true;
  } catch (err) {
    return (err as NodeJS.ErrnoException).code === "EPERM";
  }
}

/** Can anything still answer on this socket path? (stale socket → no). */
function probeSocket(sockPath: string): Promise<boolean> {
  return new Promise((resolve) => {
    const sock = net.createConnection(sockPath);
    const done = (alive: boolean): void => {
      sock.destroy();
      resolve(alive);
    };
    const timer = setTimeout(() => done(false), 1000);
    timer.unref?.();
    sock.once("connect", () => {
      clearTimeout(timer);
      done(true);
    });
    sock.once("error", () => {
      clearTimeout(timer);
      done(false);
    });
  });
}

function listen(server: net.Server, sockPath: string): Promise<void> {
  return new Promise((resolve, reject) => {
    const onError = (err: Error): void => reject(err);
    server.once("error", onError);
    server.listen(sockPath, () => {
      server.removeListener("error", onError);
      resolve();
    });
  });
}

interface PidFile {
  pid: number;
  nonce: string;
  startedAt: string;
  protocolVersion: number;
}

function writePidFile(runtimeDir: string, info: PidFile): void {
  const file = path.join(runtimeDir, "worker.pid");
  const tmp = `${file}.tmp-${process.pid}`;
  fs.writeFileSync(tmp, JSON.stringify(info) + "\n", { mode: 0o600 });
  fs.renameSync(tmp, file);
}

function readLastExitFile(vmDir: string) {
  try {
    return parseLastExit(fs.readFileSync(path.join(vmDir, "state", "last-exit"), "utf8"));
  } catch {
    return undefined;
  }
}

function recordConfigError(vmDir: string | undefined, msg: string): void {
  if (!vmDir) return;
  try {
    const dir = path.join(vmDir, "state");
    fs.mkdirSync(dir, { recursive: true });
    const file = path.join(dir, "last-exit");
    const tmp = `${file}.tmp-${process.pid}`;
    fs.writeFileSync(
      tmp,
      JSON.stringify({ kind: "failed", failure: "config-error", at: new Date().toISOString(), error: msg.slice(0, 500) }) + "\n",
    );
    fs.renameSync(tmp, file);
  } catch {
    /* best effort — reconcile derives from process truth anyway */
  }
}

async function main(): Promise<void> {
  const args = parseWorkerArgv(process.argv.slice(2));
  // One VM per worker process (design P2): tag every subsystem logger in this
  // process with the VM id so per-VM logs are attributable end-to-end.
  setDefaultVmId(args.vmId);
  const logger = createLogger({ vmId: args.vmId, subsystem: "worker" });
  const log = (m: string): void => logger.info(m);
  const vmDir = path.join(args.stateDir, "vms", args.vmId);

  // ---- 1. per-VM lock: lockfile check, then bind worker.sock first ----
  fs.mkdirSync(args.runtimeDir, { recursive: true, mode: 0o700 });
  fs.chmodSync(args.runtimeDir, 0o700);
  const pidFile = path.join(args.runtimeDir, "worker.pid");
  const sockPath = controlSocket(args.runtimeDir, "worker");
  try {
    const existing = JSON.parse(fs.readFileSync(pidFile, "utf8")) as PidFile;
    if (existing.pid !== process.pid && pidAlive(existing.pid)) {
      logger.error(`worker already running for vm '${args.vmId}' (pid ${existing.pid})`);
      process.exit(1);
    }
    log(`stale pidfile from pid ${existing.pid} — reaping`);
  } catch {
    /* no pidfile — normal */
  }

  const server = net.createServer();
  // worker.sock doubles as the instance lock, so it must bind before the RPC
  // surface exists — but meta/arbitration awaits below mean the real handler
  // is registered later. Node emits 'connection' exactly once and DROPS the
  // event when no listener is attached yet: a client that connects during
  // setup (connect() succeeds from the kernel backlog) would sit on a zombie
  // socket until its open timeout. Queue early sockets and serve them the
  // moment the handler is ready; their bytes buffer on the socket meanwhile.
  const earlySockets: net.Socket[] = [];
  let serveConnection: ((sock: net.Socket) => void) | undefined;
  server.on("connection", (sock) => {
    if (serveConnection) serveConnection(sock);
    else earlySockets.push(sock);
  });
  try {
    await listen(server, sockPath);
  } catch (err) {
    if ((err as NodeJS.ErrnoException).code === "EADDRINUSE") {
      if (await probeSocket(sockPath)) {
        logger.error(`worker already running for vm '${args.vmId}' (${sockPath} is live)`);
        process.exit(1);
      }
      log(`stale socket ${sockPath} — unlinking and rebinding`);
      // win32 named pipes vanish with the server process — nothing to unlink —
      // but after TerminateProcess the pipe name can stay registered for a
      // moment while the dying process's handle closes, so the rebind retries
      // briefly (re-probing each round in case a rival worker won the race).
      const retries = process.platform === "win32" ? 10 : 1;
      for (let attempt = 1; ; attempt++) {
        if (process.platform !== "win32") fs.unlinkSync(sockPath);
        try {
          await listen(server, sockPath);
          break;
        } catch (err2) {
          if ((err2 as NodeJS.ErrnoException).code !== "EADDRINUSE" || attempt >= retries) throw err2;
          if (await probeSocket(sockPath)) {
            logger.error(`worker already running for vm '${args.vmId}' (${sockPath} is live)`);
            process.exit(1);
          }
          await new Promise((r) => setTimeout(r, 200));
        }
      }
    } else {
      throw err;
    }
  }
  try {
    fs.chmodSync(sockPath, 0o600);
  } catch {
    /* win32 named pipes are not files — chmod always fails here; the pipe's
       default DACL is the access boundary (see HARDENING.md). */
  }

  // ---- 2. pidfile + identity nonce (host-side only; never in QEMU argv) ----
  const nonce = crypto.randomBytes(16).toString("hex");
  writePidFile(args.runtimeDir, {
    pid: process.pid,
    nonce,
    startedAt: new Date().toISOString(),
    protocolVersion: PROTOCOL_VERSION,
  });
  const cleanup = (): void => {
    try {
      fs.unlinkSync(pidFile);
    } catch {
      /* already gone */
    }
    try {
      fs.unlinkSync(sockPath);
    } catch {
      /* already gone */
    }
  };
  process.on("exit", cleanup);

  if (args.clientProtocolVersion !== PROTOCOL_VERSION) {
    log(
      `client protocol ${args.clientProtocolVersion} != worker protocol ${PROTOCOL_VERSION} — ` +
        `serving only for the handshake refusal and 'stop'`,
    );
  }

  // ---- 3. meta.json + HostConfig; VmInstance ----
  let instance: VmInstance;
  try {
    const meta = JSON.parse(fs.readFileSync(path.join(vmDir, "meta.json"), "utf8")) as VmMeta;
    if (meta.schemaVersion !== META_SCHEMA_VERSION) {
      throw new Error(`meta.json schemaVersion ${meta.schemaVersion} unsupported (want ${META_SCHEMA_VERSION})`);
    }
    if (meta.id !== args.vmId) {
      throw new Error(`meta.json id '${meta.id}' != vm id '${args.vmId}'`);
    }
    const hostCfg = JSON.parse(fs.readFileSync(args.hostConfigPath, "utf8")) as HostConfig;
    const paths = new Paths({
      resourceRoot: args.resourceRoot,
      imagesRoot: args.imagesRoot,
      stateRoot: args.stateDir,
      runtimeRoot: path.dirname(args.runtimeDir),
    });
    // Refuse boot on base-hash mismatch (item 22) unless explicitly overridden.
    // CUJ 4: a shipped image upgrade must not let old VMs silently keep booting
    // the stale base — the registered base vs current-images comparison is the
    // same one `vb start` enforces at exit 2; this worker-side check closes the
    // hole for every client path (incl. the Electron shell).
    const baseCheck = verifyBaseImage(paths.basesDir(), meta.baseHash);
    const upgrade = baseUpgradeHint(paths.imagesDir(), paths.basesDir(), meta.guest, meta.baseHash);
    if ((!baseCheck.ok || upgrade) && !args.allowBaseMismatch) {
      throw new Error(`base image check failed: ${baseCheck.reason ?? `base upgrade available (${upgrade})`} (override: --allow-base-mismatch)`);
    }
    if (!baseCheck.ok || upgrade) {
      log(`WARNING: base image mismatch (${baseCheck.reason ?? `upgrade ${upgrade}`}) — proceeding per --allow-base-mismatch`);
    }
    // Boot-generation marker (verb × file matrix: `start` writes it). A value
    // other than the create-time `never` proves at least one boot happened —
    // reconcile uses "marker booted, no recorded exit" for reason
    // host-shutdown.
    fs.writeFileSync(path.join(vmDir, "boot-generation"), `${meta.generation}:boot-${nonce.slice(0, 8)}\n`);
    // Host arbitration (item 25) runs HERE, under the per-VM lock (the
    // worker.sock bind above is the lock), so no TOCTOU between check and
    // spawn. The confirmation gate ran at create/start time (CLI); the worker
    // re-checks uniqueness/disk/memory.
    const registry = new Registry({ paths });
    let overlayActualBytes = 0;
    try {
      overlayActualBytes = Number((await registry.imageInfo(path.join(vmDir, "overlay.qcow2")))["actual-size"] ?? 0);
    } catch {
      /* reserve 0 when the overlay can't be inspected; the floor still applies */
    }
    const arbitration = await runArbitration({
      paths,
      registry,
      vmId: args.vmId,
      workspaceDir: meta.workspaceDir,
      memMb: meta.spec.memMb,
      balloonFloorMb: meta.spec.balloonFloorMb,
      overlayActualBytes,
      skipGate: true,
    });
    for (const w of arbitration.warnings) log(`WARNING: ${w}`);
    const overlay = path.join(vmDir, "overlay.qcow2");
    const workspaceDisk = path.join(vmDir, "workspace.qcow2");
    const profile =
      meta.guest === "aarch64"
        ? aarch64Profile(overlay, workspaceDisk, paths.kernelPath("aarch64"), paths.initrdPath("aarch64"))
        : x86_64Profile(
            overlay,
            workspaceDisk,
            path.join(paths.imagesDir(), "vmlinuz.bin"),
            path.join(paths.imagesDir(), "initramfs.bin"),
          );
    const proxyCfg = buildProxyConfig(meta.spec.egress);
    let guestCaFile: string | undefined;
    const rawCa = meta.spec.egress.guestCaFile;
    if (rawCa) {
      guestCaFile = rawCa.startsWith("~") ? path.join(os.homedir(), rawCa.slice(1)) : rawCa;
    }
    instance = new VmInstance({
      vmId: args.vmId,
      paths,
      vmDir,
      runtimeDir: args.runtimeDir,
      hostCfg,
      spec: meta.spec,
      guestProfile: profile,
      rootImage: overlay,
      baseImage: path.join(paths.basesDir(), meta.baseHash, "root.qcow2"),
      seedImage: fs.existsSync(path.join(vmDir, "seed.img")) ? path.join(vmDir, "seed.img") : undefined,
      workspaceImage: workspaceDisk,
      workspaceDir: meta.workspaceDir,
      proxyCfg,
      guestCaFile,
      log,
    });
  } catch (err) {
    const msg = err instanceof Error ? err.message : String(err);
    logger.error(`config error: ${msg}`);
    recordConfigError(vmDir, msg);
    server.close();
    process.exit(1);
    return;
  }

  // ---- 4. RPC surface ----
  let exiting = false;
  const beginExit = (code: number): void => {
    if (exiting) return;
    exiting = true;
    // Let in-flight RPC responses flush before the socket goes away. This
    // timer deliberately stays ref'd: it must win over an empty event loop
    // so the exit code is the recorded one, not Node's default 0.
    setTimeout(() => process.exit(code), 250);
  };

  const vmGet = (): unknown => {
    const st = instance.status();
    const phase = instance.phaseName;
    if (phase === "stopped" || phase === "failed") {
      return { state: deriveState({ workerAlive: false, qemuAlive: false, socketReachable: false, lastExit: readLastExitFile(vmDir) }), status: st };
    }
    return {
      state: deriveState({
        workerAlive: true,
        qemuAlive: st.qemuRunning,
        socketReachable: true,
        helloObserved: st.helloObserved,
        stopInProgress: st.stopInProgress,
      }),
      status: st,
    };
  };

  const methods: Record<string, RpcMethod> = {
    "vm.get": () => vmGet(),
    "vm.start": () => {
      if (instance.phaseName !== "new") throw new Error("already running");
      void instance.start().catch(() => {
        /* failure recorded and surfaced via vm.get / the failed event */
      });
      return "starting";
    },
    "vm.stop": () => {
      void instance.stop().finally(() => beginExit(0));
      return "stopping";
    },
  };

  let attachActive = false;
  const onStream: RpcStreamHandler = (target, stream) => {
    if (target === ATTACH_TARGET) {
      // Single-attach for v1 (design CUJ 2): a second concurrent attach is
      // refused; read-only shadow viewing is a deferred (P4) feature.
      if (attachActive) throw new Error("already attached (single-attach v1; detach the other client first)");
      attachActive = true;
      // Serial console bridge: client bytes → guest serial input, serial
      // output → client. Detach on stream close.
      const onData = (chunk: string): void => {
        if (stream.writable) stream.write(chunk);
      };
      instance.on("serial:data", onData);
      stream.on("data", (c: Buffer) => instance.manager?.sendInput(c.toString("utf8")));
      stream.once("close", () => {
        attachActive = false;
        instance.off("serial:data", onData);
      });
      stream.on("error", () => {});
      return;
    }
    if (isFwdTarget(target)) {
      const port = fwdPort(target);
      const mux = instance.manager?.mux;
      if (!mux) throw new Error("guest tunnel not up");
      stream.on("error", () => {});
      mux
        .openStream(fwdTarget(port), 30_000)
        .then((guest) => {
          guest.on("error", () => guest.destroy());
          stream.pipe(guest);
          guest.pipe(stream);
        })
        .catch((err) => stream.destroy(err instanceof Error ? err : new Error(String(err))));
      return;
    }
    throw new Error(`unsupported target '${target}'`);
  };

  serveConnection = (sock) => {
    const channel = new MuxChannel("host");
    channel.on("error", (err) => log(`control channel error: ${err.message}`));
    new RpcServer({
      protocolVersion: PROTOCOL_VERSION,
      buildVersion: buildVersion(),
      pid: process.pid,
      // The pidfile nonce is the control-plane access boundary (see
      // mux-rpc.ts header): required on every connection, win32 especially,
      // where named pipes carry the token's default DACL.
      authNonce: nonce,
      methods,
      onStream,
      // Operation-id trail (design: Per-VM observability): one greppable
      // line per client RPC in this VM's worker.log.
      onRequest: (m, op) => log(`rpc${op ? ` op=${op}` : ""} ${m}`),
    }).attach(channel);
    channel.attachSocket(sock);
  };
  // Drain clients that connected while setup was still awaiting.
  for (const sock of earlySockets.splice(0)) serveConnection(sock);
  server.on("error", (err) => log(`control server error: ${(err as Error).message}`));

  // ---- 5. boot + lifecycle ----
  instance.on("milestone", (name: string, at: number) => log(`milestone ${name} at ${at}`));
  instance.on("running", () => log("vm running"));
  instance.on("stopped", (reason: string) => {
    log(`vm stopped (${reason}) — worker exiting`);
    beginExit(0);
  });
  instance.on("failed", (record: unknown) => {
    log(`vm failed (${JSON.stringify(record)}) — worker exiting`);
    beginExit(1);
  });

  for (const sig of ["SIGTERM", "SIGINT"] as const) {
    process.on(sig, () => {
      log(`${sig}: graceful stop`);
      void instance.stop().finally(() => beginExit(0));
    });
  }

  log(
    `worker up (pid ${process.pid}, protocol ${PROTOCOL_VERSION}, nonce ${nonce.slice(0, 8)}…` +
      (args.op ? `, op=${args.op}` : "") +
      `)`,
  );
  // Periodic worker self-stats (design: Per-VM observability): RSS/fd/stream
  // counters on a fixed cadence so a resource trend is greppable per VM.
  // Counters are best-effort, not complete accounting (source caveat).
  const statsTimer = setInterval(() => {
    const s = instance.selfStats();
    log(
      `stats rss=${s.rssMb}MiB fds=${s.fdCount ?? "n/a"} muxStreams=${s.muxStreams} proxyConns=${s.proxyConnections}`,
    );
  }, 30_000);
  statsTimer.unref();
  void instance.start().catch((err) => {
    // fail() already recorded the reason and emitted "failed"; the exit path
    // above handles termination.
    log(`start rejected: ${err instanceof Error ? err.message : String(err)}`);
  });
}

if (require.main === module) {
  main().catch((err) => {
    createLogger({ subsystem: "worker" }).error(`fatal: ${err instanceof Error ? err.message : String(err)}`);
    process.exit(1);
  });
}
