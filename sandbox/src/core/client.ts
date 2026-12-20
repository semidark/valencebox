// The one client implementation shared by Electron and the `vb` CLI (design
// item 24). Spawn-and-connect replaces the old daemon: `vb start` launches the
// detached per-VM worker under **system Node** with a sanitized environment,
// then connects to `worker.sock` over the mux-framed RPC (core/mux-rpc.ts).
//
// Environment sanitization is load-bearing: a leaked
// `NODE_TLS_REJECT_UNAUTHORIZED=0` would silently disable the proxy's upstream
// TLS verification, `WORKSPACE_DIR` would fight meta.json (the VmSpec in
// meta.json is authoritative over any environment value), and inherited
// credential vars have no reason to exist in a worker process. The worker
// receives everything it needs via argv.

import * as fs from "fs";
import * as net from "net";
import * as path from "path";
import { spawn } from "child_process";
import { ATTACH_TARGET, PROTOCOL_VERSION, RpcClient, RpcError, fwdTarget } from "./mux-rpc";
import { MuxChannel, MuxStream } from "./mux-channel";
import { controlSocket } from "./sock";
import { VmStatus } from "./state";

/** Env vars stripped from the worker environment (exact names). */
export const WORKER_ENV_DENY = [
  "WORKSPACE_DIR",
  "NODE_TLS_REJECT_UNAUTHORIZED",
  "ELECTRON_RUN_AS_NODE",
];

/**
 * Credential-shaped inherited vars (`*_TOKEN`, `*_SECRET`, `*_PASSWORD`,
 * provider key prefixes…). The worker has no legitimate use for any of them;
 * egress secrets come from meta.json via the proxy, not the environment.
 */
export const WORKER_ENV_DENY_RE =
  /(^|_)(TOKEN|SECRET|PASSWORD|PASSWD|PRIVATE_KEY|CREDENTIAL|API_KEY)($|_)|^(AWS|GITHUB|GITLAB|SLACK|STRIPE|OPENAI|AZURE|GOOGLE|DIGITALOCEAN)_[A-Z_]*(KEY|SECRET|TOKEN)/;

/** Copy `env` with the denylist applied (fail-safe: patterns over-match). */
export function sanitizeWorkerEnv(env: NodeJS.ProcessEnv): NodeJS.ProcessEnv {
  const out: NodeJS.ProcessEnv = {};
  for (const [key, value] of Object.entries(env)) {
    if (WORKER_ENV_DENY.includes(key)) continue;
    if (WORKER_ENV_DENY_RE.test(key)) continue;
    out[key] = value;
  }
  return out;
}

export interface WorkerSpawnOptions {
  vmId: string;
  stateDir: string;
  runtimeDir: string;
  resourceRoot: string;
  imagesRoot: string;
  hostConfigPath: string;
  /** Path to `worker-main.js` (production: `dist/core/worker-main.js`). */
  workerEntry: string;
  /**
   * Node binary to run the worker with. Under the Electron shell this MUST be
   * a system Node — `process.execPath` there is the Electron binary, and the
   * worker is explicitly never `ELECTRON_RUN_AS_NODE`.
   */
  nodeBinary?: string;
  /** Extra worker args (e.g. --allow-base-mismatch). */
  extraArgs?: string[];
  /**
   * Operation id for this client action (design: Per-VM observability).
   * Passed to the worker as `--op` so its startup trail is greppable; the
   * same id is stamped onto every RPC of the session.
   */
  op?: string;
  env?: NodeJS.ProcessEnv;
}

/**
 * Resolve the Node binary the worker runs under. The design pins workers to
 * a system Node LTS — never `ELECTRON_RUN_AS_NODE` — and under the Electron
 * shell `process.execPath` IS the Electron binary, so there we search PATH.
 * Override: `VALENCEBOX_NODE=/path/to/node`.
 */
export function findNodeBinary(env: NodeJS.ProcessEnv = process.env): string {
  if (env.VALENCEBOX_NODE) return env.VALENCEBOX_NODE;
  if (!process.versions.electron) return process.execPath;
  const exe = process.platform === "win32" ? "node.exe" : "node";
  // win32 env keys are case-insensitive at the OS level, but a spread copy of
  // process.env keeps the stored casing (`Path`), so a strict `env.PATH`
  // lookup would miss it and find nothing.
  const pathValue = env.PATH ?? env.Path ?? env.path ?? "";
  for (const dir of pathValue.split(path.delimiter)) {
    if (!dir) continue;
    const p = path.join(dir, exe);
    try {
      fs.accessSync(p, fs.constants.X_OK);
      return p;
    } catch {
      /* keep searching */
    }
  }
  throw new Error(
    "no system Node binary found — workers run under a pinned Node LTS, not the Electron binary. " +
      "Install Node or set VALENCEBOX_NODE=/path/to/node.",
  );
}

/**
 * Launch the detached per-VM worker with stdio appended to
 * `<vm-dir>/logs/worker.log`. Returns the child handle; the caller must not
 * assume the worker stays alive — connect() proves it.
 */
export function spawnWorker(opts: WorkerSpawnOptions): { pid: number; logFile: string } {
  const vmDir = path.join(opts.stateDir, "vms", opts.vmId);
  const logsDir = path.join(vmDir, "logs");
  fs.mkdirSync(logsDir, { recursive: true, mode: 0o700 });
  const logFile = path.join(logsDir, "worker.log");
  const fd = fs.openSync(logFile, "a", 0o600);
  const args = [
    opts.workerEntry,
    "--vm-id", opts.vmId,
    "--state-dir", opts.stateDir,
    "--runtime-dir", opts.runtimeDir,
    "--resource-root", opts.resourceRoot,
    "--images-root", opts.imagesRoot,
    "--host-config", opts.hostConfigPath,
    "--protocol-version", String(PROTOCOL_VERSION),
    ...(opts.op !== undefined ? ["--op", opts.op] : []),
    ...(opts.extraArgs ?? []),
  ];
  const nodeBinary = opts.nodeBinary ?? findNodeBinary(opts.env ?? process.env);
  const child = spawn(nodeBinary, args, {
    detached: true,
    // win32: detached spawns would otherwise flash a console window per VM op.
    windowsHide: true,
    stdio: ["ignore", fd, fd],
    env: sanitizeWorkerEnv(opts.env ?? process.env),
  });
  fs.closeSync(fd);
  child.unref();
  if (!child.pid) throw new Error("failed to spawn worker");
  return { pid: child.pid, logFile };
}

/** Result shape of the `vm.get` RPC (worker-derived state + status detail). */
export interface VmGetResult {
  state: VmStatus;
  status: Record<string, unknown>;
}

export class ProtocolMismatchError extends Error {
  constructor(message: string, readonly workerPid?: number) {
    super(message);
    this.name = "ProtocolMismatchError";
  }
}

export interface ConnectOptions {
  runtimeDir: string;
  /** Client build version reported in the handshake (informational). */
  buildVersion?: string;
  connectTimeoutMs?: number;
  /** Operation id stamped onto every RPC of this session (see RpcRequest.op). */
  op?: string;
}

/**
 * Read the worker's auth nonce from its pidfile. Returns undefined when the
 * pidfile is missing/unparseable — the handshake then fails with the server's
 * clear `auth-required` error rather than a confusing local one.
 */
function readWorkerNonce(runtimeDir: string): string | undefined {
  try {
    const raw = JSON.parse(fs.readFileSync(path.join(runtimeDir, "worker.pid"), "utf8"));
    return typeof raw.nonce === "string" && raw.nonce.length > 0 ? raw.nonce : undefined;
  } catch {
    return undefined;
  }
}

/**
 * A connected control session. A protocol-version mismatch does NOT kill the
 * connection: `stop()` stays available (the design's escape hatch — a
 * mismatched worker must always be stoppable through the client), while
 * every other call throws the actionable mismatch error naming the pid.
 */
export class VmClient {
  private channel: MuxChannel;
  private sock: net.Socket;
  readonly rpc: RpcClient;
  protocolMismatch: ProtocolMismatchError | undefined;

  private constructor(channel: MuxChannel, sock: net.Socket) {
    this.channel = channel;
    this.sock = sock;
    this.rpc = new RpcClient(channel);
  }

  /** Connect + handshake. Throws if nothing answers on worker.sock. */
  static async connect(opts: ConnectOptions): Promise<VmClient> {
    const sockPath = controlSocket(opts.runtimeDir, "worker");
    const client = await new Promise<VmClient>((resolve, reject) => {
      const sock = net.createConnection(sockPath);
      const timer = setTimeout(() => {
        sock.destroy();
        reject(new Error(`no response from worker on ${sockPath} (is the vm running?)`));
      }, opts.connectTimeoutMs ?? 10_000);
      sock.once("error", (err) => {
        clearTimeout(timer);
        reject(
          (err as NodeJS.ErrnoException).code === "ENOENT" || (err as NodeJS.ErrnoException).code === "ECONNREFUSED"
            ? new Error(`no worker on ${sockPath} (not running)`)
            : err,
        );
      });
      sock.once("connect", () => {
        clearTimeout(timer);
        // Client side of the tunnel is the guest-role channel (the worker is
        // the mux host end; it never sends its own HELLO — ready by
        // construction).
        const channel = new MuxChannel("guest");
        channel.attachSocket(sock);
        const client = new VmClient(channel, sock);
        if (opts.op !== undefined) client.rpc.op = opts.op;
        resolve(client);
      });
    });
    try {
      // The worker requires its pidfile nonce in vm.hello (the win32 named
      // pipes have no per-pipe DACL hook in libuv, so the nonce — readable
      // only by the owner through the 0600 pidfile — is the access boundary).
      // Reading the pidfile is a local file read; it costs far less than the
      // socket connect that already happened.
      const nonce = readWorkerNonce(opts.runtimeDir);
      // Bound the handshake by the connect budget too: without it a hung
      // hello would burn the default 30 s call budget and overrun the
      // caller's connect deadline.
      await client.rpc.hello(opts.buildVersion, opts.connectTimeoutMs, nonce);
    } catch (err) {
      if (err instanceof RpcError && err.code === "protocol-mismatch") {
        const pid = /pid (\d+)/.exec(err.message)?.[1];
        client.protocolMismatch = new ProtocolMismatchError(err.message, pid ? Number(pid) : undefined);
      } else {
        client.close();
        throw err;
      }
    }
    return client;
  }

  private guard(): void {
    if (this.protocolMismatch) throw this.protocolMismatch;
  }

  get mismatchError(): string | undefined {
    return this.protocolMismatch?.message;
  }

  async get(): Promise<VmGetResult> {
    this.guard();
    return (await this.rpc.call("vm.get")) as VmGetResult;
  }

  async start(): Promise<string> {
    this.guard();
    return (await this.rpc.call("vm.start")) as string;
  }

  /** Always permitted — even on protocol mismatch (the escape hatch). */
  async stop(): Promise<string> {
    return (await this.rpc.call("vm.stop")) as string;
  }

  /** Serial console bridge stream (caller pipes it to a terminal). */
  async attach(): Promise<MuxStream> {
    this.guard();
    return this.channel.openStream(ATTACH_TARGET, 30_000);
  }

  /** Bridge stream to a guest forwarded port (`fwd:<guest-port>`). */
  async forward(guestPort: number): Promise<MuxStream> {
    this.guard();
    return this.channel.openStream(fwdTarget(guestPort), 30_000);
  }

  close(): void {
    try {
      this.channel.disconnect();
    } catch {
      /* already down */
    }
    this.sock.destroy();
  }
}

export interface StartOptions extends WorkerSpawnOptions {
  buildVersion?: string;
  /** How long to wait for the worker's socket to appear and answer. */
  connectTimeoutMs?: number;
}

/**
 * `vb start` / Electron start: spawn the worker, wait for its control socket,
 * handshake. If the worker dies during startup the error carries the tail of
 * its log (the failure reason is also in `<vm-dir>/state/last-exit`).
 */
export async function spawnAndConnect(opts: StartOptions): Promise<VmClient> {
  const { logFile } = spawnWorker(opts);
  const sockPath = controlSocket(opts.runtimeDir, "worker");
  const deadline = Date.now() + (opts.connectTimeoutMs ?? 15_000);
  for (;;) {
    try {
      return await VmClient.connect({
        runtimeDir: opts.runtimeDir,
        buildVersion: opts.buildVersion,
        connectTimeoutMs: 5_000,
        op: opts.op,
      });
    } catch (err) {
      if (Date.now() >= deadline) {
        const tail = tailFile(logFile, 20);
        throw new Error(`worker did not come up on ${sockPath}: ${(err as Error).message}\n--- worker.log tail ---\n${tail}`);
      }
      await new Promise((r) => setTimeout(r, 100));
    }
  }
}

function tailFile(file: string, lines: number): string {
  try {
    return fs.readFileSync(file, "utf8").trimEnd().split("\n").slice(-lines).join("\n");
  } catch {
    return "(no log)";
  }
}

/**
 * Bridge this process's stdio to a per-VM forward socket (the `vb
 * __sshbridge` internal verb — ssh's ProxyCommand data path). Raw byte
 * passthrough: exits when either side closes. Kept in core so every client
 * (and the Electron repoint's ssh recipe) shares one implementation.
 */
export function bridgeSocketToStdio(sockPath: string): Promise<void> {
  return new Promise<void>((resolve, reject) => {
    const sock = net.createConnection(sockPath);
    let settled = false;
    const fail = (err: Error): void => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      process.stdin.pause();
      reject(err);
    };
    const done = (): void => {
      if (settled) return;
      settled = true;
      process.stdin.pause();
      resolve();
    };
    const timer = setTimeout(() => {
      sock.destroy();
      fail(new Error(`bridge connect timeout: ${sockPath}`));
    }, 10_000);
    timer.unref?.();
    // ssh can reset the stdio pipes mid-session (killed client, pty teardown).
    // An unhandled 'error' event on process.stdin/stdout would crash the
    // ProxyCommand with a raw stack trace on ssh's stderr; swallow them and
    // let the socket close below end the bridge.
    process.stdin.on("error", () => sock.destroy());
    process.stdout.on("error", () => sock.destroy());
    // Pre-connect errors reject (the caller prints a clean one-line failure);
    // mid-session errors land here too — the forwarded session is already
    // dead, ssh reports the disconnect itself, so this line is the only
    // diagnostic that survives.
    sock.once("error", (err) => fail(err));
    sock.once("connect", () => {
      clearTimeout(timer);
      process.stdin.pipe(sock);
      sock.pipe(process.stdout);
      sock.once("close", done);
      process.stdin.once("end", () => sock.end());
    });
  });
}
