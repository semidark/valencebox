// Worker control-plane RPC over the mux framing (design item 26).
//
// Transport: the worker binds `worker.sock` in its runtime dir and attaches
// each accepted connection to a `MuxChannel` in the **host** role — the
// worker owns PING/PONG and the 30 s pong-drop. Clients connect in the
// **guest** role. The mux `MT_HELLO` stays transport-level; the app-level
// handshake is the `vm.hello` RPC (distinct on purpose). Framing, flow
// control, half-close, and reset are reused as-is — no new handshake.
//
// Wire format: one RPC call = one `rpc` stream. The client writes a single
// NDJSON request line and half-closes (FIN); the server answers with a single
// NDJSON response line and FINs. The request id is carried in the payload for
// correlation, so the transport can later multiplex several calls on one
// stream without another handshake. Control streams carry no per-stream idle
// timeout: an idle CLI client is kept alive by the channel-level PING/PONG
// alone and is never timed out.
//
// OPEN targets are namespaced: `rpc` (this module), `attach` (serial/pty
// console), `fwd:<guest-port>` (bridged guest services). Non-`rpc` targets
// are delegated to the server's `onStream` handler and **refused until the
// `vm.hello` handshake succeeded** — a version-mismatched client gets an
// actionable error, not a live console. The one exemption is `stop`: the
// worker always answers it, pre-handshake or not, so a mismatched worker is
// never unkillable (design: version handshake).

import { MuxChannel, MuxStream } from "./mux-channel";

/** Bumped on any breaking change to this RPC contract. */
export const PROTOCOL_VERSION = 1;

export const RPC_TARGET = "rpc";
export const ATTACH_TARGET = "attach";

/** Namespaced OPEN target for a guest port bridge. */
export function fwdTarget(guestPort: number): string {
  return `fwd:${guestPort}`;
}

/** True for `fwd:<1..65535>`. */
export function isFwdTarget(target: string): boolean {
  const m = /^fwd:(\d{1,5})$/.exec(target);
  return !!m && Number(m[1]) >= 1 && Number(m[1]) <= 65535;
}

/** Guest port encoded in a `fwd:<port>` target. */
export function fwdPort(target: string): number {
  return Number(target.slice(4));
}

export interface RpcRequest {
  id: number;
  method: string;
  params?: unknown;
  /**
   * Operation id (design: Per-VM observability): generated per `vb`/UI action
   * and threaded CLI→engine→log line so one action's trail is greppable in
   * the per-VM worker.log. Optional — workers must treat it as a hint.
   */
  op?: string;
}

export type RpcErrorCode =
  | "protocol-mismatch"
  | "handshake-required"
  | "unknown-method"
  | "bad-request"
  | "method-error";

export interface RpcResponse {
  id: number;
  ok: boolean;
  result?: unknown;
  error?: string;
  code?: RpcErrorCode;
}

/** Params/result of the app-level handshake. */
export interface HelloParams {
  protocolVersion: number;
  clientVersion?: string;
}

export interface HelloResult {
  protocolVersion: number;
  buildVersion: string;
  pid: number;
}

/** Error thrown by `RpcClient.call` for server-side refusals. */
export class RpcError extends Error {
  constructor(message: string, readonly code: RpcErrorCode) {
    super(message);
    this.name = "RpcError";
  }
}

/** Per-connection server state (one session per attached MuxChannel). */
export class RpcSession {
  /** True after a successful `vm.hello`. */
  handshaked = false;
  /** True after a `vm.hello` version mismatch (only `stop` remains). */
  mismatched = false;
}

export type RpcMethod = (params: unknown, session: RpcSession) => unknown | Promise<unknown>;

/** Delegation for non-`rpc` OPEN targets (`attach`, `fwd:<port>`). */
export type RpcStreamHandler = (target: string, stream: MuxStream, session: RpcSession) => void;

export interface RpcServerOptions {
  /** Usually `PROTOCOL_VERSION`; the worker's compiled-in value. */
  protocolVersion: number;
  /** Build/package version reported by `vm.hello`. */
  buildVersion: string;
  /** Worker pid, named in mismatch errors as the manual fallback. */
  pid: number;
  methods: Record<string, RpcMethod>;
  /** Handler for `attach` / `fwd:<port>` streams. */
  onStream?: RpcStreamHandler;
  /**
   * Observability hook: called for every parsed request with the method and
   * the client-supplied operation id (if any). The worker logs this so one
   * client action's trail is greppable in the per-VM worker.log.
   */
  onRequest?: (method: string, op?: string) => void;
}

/** Cap on a single request line (fail the stream beyond it). */
const MAX_REQUEST_LINE = 1024 * 1024;

function okRes(id: number, result: unknown): RpcResponse {
  return { id, ok: true, result };
}

function errRes(id: number, code: RpcErrorCode, error: string): RpcResponse {
  return { id, ok: false, code, error };
}

/**
 * Server side of the control protocol. `attach()` registers the stream
 * handler on a worker-role `MuxChannel`; every `rpc` stream carries exactly
 * one request, answered with one response line.
 */
export class RpcServer {
  constructor(private opts: RpcServerOptions) {}

  attach(channel: MuxChannel): void {
    const session = new RpcSession();
    channel.onStream((target, stream) => {
      if (target === RPC_TARGET) {
        this.handleRpcStream(session, stream);
        return;
      }
      // Gate non-rpc targets on the app-level handshake. Throwing turns into
      // an OPEN_FAIL with the message (MuxChannel.handleOpen).
      if (session.mismatched) {
        throw new Error(this.mismatchMessage(undefined));
      }
      if (!session.handshaked) {
        throw new Error("handshake required: call vm.hello first");
      }
      if (!this.opts.onStream) throw new Error(`no handler for target '${target}'`);
      this.opts.onStream(target, stream, session);
    });
  }

  private mismatchMessage(clientVersion: unknown): string {
    return (
      `protocol mismatch: worker protocol ${this.opts.protocolVersion} ` +
      `(build ${this.opts.buildVersion}, pid ${this.opts.pid}), ` +
      `client protocol ${String(clientVersion)}; only 'stop' is accepted — ` +
      `kill pid ${this.opts.pid} manually if stop cannot be reached`
    );
  }

  private handleRpcStream(session: RpcSession, stream: MuxStream): void {
    let buf = "";
    let handled = false;
    const fail = (msg: string): void => {
      stream.destroy(new Error(msg));
    };
    stream.on("data", (chunk: Buffer) => {
      if (handled) return;
      buf += chunk.toString("utf8");
      if (buf.length > MAX_REQUEST_LINE) {
        handled = true;
        fail("rpc request too large");
        return;
      }
      const nl = buf.indexOf("\n");
      if (nl < 0) return;
      handled = true;
      const line = buf.slice(0, nl);
      void this.handleRequest(session, line).then((res) => {
        stream.write(JSON.stringify(res) + "\n");
        stream.end();
      });
    });
    stream.on("error", () => {
      /* request errors surface in the response line; nothing else to do */
    });
  }

  private async handleRequest(session: RpcSession, line: string): Promise<RpcResponse> {
    let req: RpcRequest;
    try {
      const parsed = JSON.parse(line);
      if (
        typeof parsed !== "object" ||
        parsed === null ||
        typeof parsed.method !== "string" ||
        typeof parsed.id !== "number"
      ) {
        return errRes(-1, "bad-request", "malformed rpc request");
      }
      req = parsed as RpcRequest;
    } catch {
      return errRes(-1, "bad-request", "malformed rpc request");
    }
    const op = typeof req.op === "string" ? req.op : undefined;
    try {
      this.opts.onRequest?.(req.method, op);
    } catch {
      /* logging must never break the RPC path */
    }

    if (req.method === "vm.hello") {
      const params = (req.params ?? {}) as HelloParams;
      if (params.protocolVersion !== this.opts.protocolVersion) {
        session.mismatched = true;
        return errRes(req.id, "protocol-mismatch", this.mismatchMessage(params.protocolVersion));
      }
      session.handshaked = true;
      session.mismatched = false;
      const result: HelloResult = {
        protocolVersion: this.opts.protocolVersion,
        buildVersion: this.opts.buildVersion,
        pid: this.opts.pid,
      };
      return okRes(req.id, result);
    }

    // `vm.stop` is always answered — pre-handshake and post-mismatch — so a
    // version-mismatched worker is never unkillable. (The worker registers
    // `vm.stop`; bare `stop` is accepted too so the exemption cannot drift
    // from the registered method name unnoticed.)
    const isStop = req.method === "vm.stop" || req.method === "stop";
    if (!session.handshaked && !session.mismatched && !isStop) {
      return errRes(req.id, "handshake-required", "handshake required: call vm.hello first");
    }
    if (session.mismatched && !isStop) {
      return errRes(req.id, "protocol-mismatch", this.mismatchMessage("<unknown>"));
    }

    const method = this.opts.methods[req.method];
    if (!method) {
      return errRes(req.id, "unknown-method", `unknown method '${req.method}'`);
    }
    try {
      return okRes(req.id, await method(req.params, session));
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      return errRes(req.id, "method-error", msg);
    }
  }
}

export interface RpcClientOptions {
  /** Per-call timeout (default 30 s; openStream uses its own budget). */
  callTimeoutMs?: number;
  /** Operation id stamped onto every request from this client (see RpcRequest.op). */
  op?: string;
}

/** Client side of the control protocol over a guest-role `MuxChannel`. */
export class RpcClient {
  private nextId = 1;
  /** Operation id stamped onto every request (mutable; see RpcRequest.op). */
  op: string | undefined;

  constructor(private channel: MuxChannel, private opts: RpcClientOptions = {}) {
    this.op = opts.op;
  }

  /** Perform the app-level handshake. Throws `RpcError` with code
   * `protocol-mismatch` (message names the worker pid) on version mismatch. */
  hello(clientVersion?: string, timeoutMs?: number): Promise<HelloResult> {
    const params: HelloParams = { protocolVersion: PROTOCOL_VERSION, clientVersion };
    return this.call("vm.hello", params, timeoutMs) as Promise<HelloResult>;
  }

  /** One unary call: opens an `rpc` stream, sends the request, reads the response. */
  call(method: string, params?: unknown, timeoutMs?: number): Promise<unknown> {
    const id = this.nextId++;
    const budget = timeoutMs ?? this.opts.callTimeoutMs ?? 30_000;
    return this.oneCall(id, method, params, budget);
  }

  private async oneCall(id: number, method: string, params: unknown, budget: number): Promise<unknown> {
    const deadline = Date.now() + budget;
    const remaining = (): number => Math.max(1, deadline - Date.now());
    const stream = await this.channel.openStream(RPC_TARGET, remaining());
    try {
      const req: RpcRequest = { id, method };
      if (params !== undefined) req.params = params;
      if (this.op !== undefined) req.op = this.op;
      const responseLine = this.readResponseLine(stream, remaining());
      stream.write(JSON.stringify(req) + "\n");
      stream.end();
      const line = await responseLine;
      let res: RpcResponse;
      try {
        res = JSON.parse(line);
      } catch {
        throw new RpcError(`malformed rpc response for '${method}'`, "bad-request");
      }
      if (res.id !== id) {
        throw new RpcError(`rpc id mismatch for '${method}': sent ${id}, got ${res.id}`, "bad-request");
      }
      if (!res.ok) {
        throw new RpcError(res.error || "rpc error", res.code || "method-error");
      }
      return res.result;
    } finally {
      if (!stream.destroyed) stream.destroy();
    }
  }

  private readResponseLine(stream: MuxStream, timeoutMs: number): Promise<string> {
    return new Promise<string>((resolve, reject) => {
      let buf = "";
      const timer = setTimeout(() => {
        cleanup();
        reject(new RpcError(`rpc response timeout (${timeoutMs}ms)`, "method-error"));
      }, timeoutMs);
      timer.unref?.();
      const onData = (c: Buffer): void => {
        buf += c.toString("utf8");
        if (buf.length > MAX_REQUEST_LINE) {
          cleanup();
          reject(new RpcError("rpc response too large", "bad-request"));
          return;
        }
        const nl = buf.indexOf("\n");
        if (nl >= 0) {
          cleanup();
          resolve(buf.slice(0, nl));
        }
      };
      const onEnd = (): void => {
        cleanup();
        reject(new RpcError("rpc stream closed without response", "method-error"));
      };
      const onError = (err: Error): void => {
        cleanup();
        reject(err);
      };
      const cleanup = (): void => {
        clearTimeout(timer);
        stream.off("data", onData);
        stream.off("end", onEnd);
        stream.off("error", onError);
      };
      stream.on("data", onData);
      stream.once("end", onEnd);
      stream.once("error", onError);
    });
  }
}
