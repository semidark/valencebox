// Worker control-plane RPC unit tests (design item 26): handshake accept/
// mismatch, pre-handshake stop exemption, target gating, id correlation,
// error codes, and idle control streams surviving the ping cadence. Two
// MuxChannels over a loopback pair: worker side in host role, client in
// guest role — the same roles as worker.sock.
import * as net from "net";
import { AddressInfo } from "net";
import { MuxChannel, MuxStream } from "../src/core/mux-channel";
import {
  PROTOCOL_VERSION,
  RPC_TARGET,
  ATTACH_TARGET,
  RpcClient,
  RpcError,
  RpcMethod,
  RpcServer,
  RpcStreamHandler,
  fwdTarget,
  fwdPort,
  isFwdTarget,
} from "../src/core/mux-rpc";

function assert(cond: boolean, msg: string): void {
  if (!cond) throw new Error(`ASSERTION FAILED: ${msg}`);
}

const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));

async function readLine(stream: MuxStream, timeoutMs = 5000): Promise<string> {
  return new Promise((resolve, reject) => {
    let buf = "";
    const timer = setTimeout(() => reject(new Error("readLine timeout")), timeoutMs);
    timer.unref?.();
    stream.on("data", (c: Buffer) => {
      buf += c.toString("utf8");
      const nl = buf.indexOf("\n");
      if (nl >= 0) {
        clearTimeout(timer);
        resolve(buf.slice(0, nl));
      }
    });
    stream.once("error", reject);
  });
}

async function expectRpcError(fn: () => Promise<unknown>, code: string, msg: string): Promise<void> {
  try {
    await fn();
  } catch (err) {
    assert(err instanceof RpcError, `${msg}: expected RpcError, got ${String(err)}`);
    assert((err as RpcError).code === code, `${msg}: expected code '${code}', got '${(err as RpcError).code}'`);
    return;
  }
  throw new Error(`ASSERTION FAILED: ${msg}: expected rejection`);
}

const methods: Record<string, RpcMethod> = {
  "vm.get": () => ({ state: "running" }),
  stop: () => "stopping",
  // The real worker registers `vm.stop` (worker-main.ts); the stop exemption
  // must cover the registered name, not just the bare `stop`.
  "vm.stop": () => "stopping",
  boom: () => {
    throw new Error("kaboom");
  },
  echo: (params) => params,
  slow: async () => {
    await sleep(500);
    return "late";
  },
};

interface Pair {
  worker: MuxChannel;
  client: MuxChannel;
  rpc: RpcClient;
  close: () => void;
}

async function makePair(
  workerMuxOpts: { pingIntervalMs?: number; pongTimeoutMs?: number } = {},
  onStream?: RpcStreamHandler,
  serverOpts: { authNonce?: string } = {},
): Promise<Pair> {
  const worker = new MuxChannel("host", undefined, workerMuxOpts);
  new RpcServer({
    protocolVersion: PROTOCOL_VERSION,
    buildVersion: "test-build",
    pid: 4242,
    methods,
    onStream,
    authNonce: serverOpts.authNonce,
  }).attach(worker);

  const server = net.createServer((sock) => worker.attachSocket(sock));
  await new Promise<void>((res) => server.listen(0, "127.0.0.1", res));
  const port = (server.address() as AddressInfo).port;

  const client = new MuxChannel("guest");
  const conn = net.createConnection(port, "127.0.0.1");
  client.attachSocket(conn);
  while (!worker.ready) await sleep(5);

  return {
    worker,
    client,
    rpc: new RpcClient(client),
    close: () => {
      worker.disconnect();
      client.disconnect();
      server.close();
      conn.destroy();
    },
  };
}

async function main(): Promise<void> {
  // ---- target helpers ----
  assert(fwdTarget(22) === "fwd:22", "fwdTarget");
  assert(isFwdTarget("fwd:22") && isFwdTarget("fwd:65535"), "isFwdTarget ok");
  assert(!isFwdTarget("fwd:0") && !isFwdTarget("fwd:70000") && !isFwdTarget("fwd:abc") && !isFwdTarget("fwd:"), "isFwdTarget rejects");
  assert(fwdPort("fwd:8080") === 8080, "fwdPort");

  // ---- 1. handshake + unary calls ----
  {
    const { rpc, close } = await makePair();
    const hello = await rpc.hello("0.1.0-test");
    assert(hello.protocolVersion === PROTOCOL_VERSION, "hello protocol version");
    assert(hello.buildVersion === "test-build", "hello build version");
    assert(hello.pid === 4242, "hello pid");
    const got = (await rpc.call("vm.get")) as { state: string };
    assert(got.state === "running", "vm.get result");
    await expectRpcError(() => rpc.call("nope"), "unknown-method", "unknown method");
    await expectRpcError(() => rpc.call("boom"), "method-error", "method throw");
    try {
      await rpc.call("boom");
    } catch (err) {
      assert((err as Error).message.includes("kaboom"), "method error message preserved");
    }
    close();
    console.log("✓ handshake + unary calls + error codes");
  }

  // ---- 2. pre-handshake: everything but stop requires vm.hello ----
  {
    const { rpc, client, close } = await makePair();
    await expectRpcError(() => rpc.call("vm.get"), "handshake-required", "pre-handshake get refused");
    await expectRpcError(() => rpc.call("attach-check"), "handshake-required", "pre-handshake call refused");
    // Non-rpc targets are refused before the handshake.
    try {
      await client.openStream(ATTACH_TARGET, 2000);
      throw new Error("ASSERTION FAILED: attach should be refused pre-handshake");
    } catch (err) {
      assert(String((err as Error).message).includes("handshake required"), "attach gated pre-handshake");
    }
    // stop is always answered (both the bare name and the registered one).
    assert((await rpc.call("stop")) === "stopping", "pre-handshake stop allowed");
    assert((await rpc.call("vm.stop")) === "stopping", "pre-handshake vm.stop allowed");
    close();
    console.log("✓ pre-handshake gating + stop exemption");
  }

  // ---- 2b. nonce auth: every request (stop included) needs the pidfile nonce ----
  {
    const nonce = "a".repeat(32);
    const { rpc, close } = await makePair({}, undefined, { authNonce: nonce });
    await expectRpcError(() => rpc.call("vm.get"), "auth-required", "pre-auth vm.get refused");
    await expectRpcError(() => rpc.call("vm.stop"), "auth-required", "pre-auth stop refused");
    await expectRpcError(() => rpc.hello("v"), "auth-required", "hello without nonce refused");
    await expectRpcError(() => rpc.hello("v", undefined, "b".repeat(32)), "auth-required", "wrong nonce refused");
    // A refused hello must not poison the session: the correct nonce still works.
    const hello = await rpc.hello("v", undefined, nonce);
    assert(hello.protocolVersion === PROTOCOL_VERSION, "hello with nonce ok");
    const got = (await rpc.call("vm.get")) as { state: string };
    assert(got.state === "running", "post-auth vm.get ok");
    close();

    // Authenticated-but-mismatched keeps the stop escape hatch.
    const pair2 = await makePair({}, undefined, { authNonce: nonce });
    await expectRpcError(
      () => pair2.rpc.call("vm.hello", { protocolVersion: PROTOCOL_VERSION + 9, nonce }),
      "protocol-mismatch",
      "mismatch after auth",
    );
    assert((await pair2.rpc.call("vm.stop")) === "stopping", "stop allowed on authenticated mismatched session");
    pair2.close();
    console.log("✓ nonce auth gating + mismatch escape hatch intact");
  }

  // ---- 3. version mismatch: actionable error, only stop remains ----
  {
    const { rpc, client, close } = await makePair();
    await expectRpcError(
      () => rpc.call("vm.hello", { protocolVersion: PROTOCOL_VERSION + 999 }),
      "protocol-mismatch",
      "mismatched hello rejected",
    );
    try {
      await rpc.call("vm.hello", { protocolVersion: PROTOCOL_VERSION + 999 });
    } catch (err) {
      const msg = (err as Error).message;
      assert(msg.includes("4242"), "mismatch error names the worker pid");
      assert(msg.includes("stop"), "mismatch error names stop fallback");
    }
    await expectRpcError(() => rpc.call("vm.get"), "protocol-mismatch", "post-mismatch get refused");
    try {
      await client.openStream(ATTACH_TARGET, 2000);
      throw new Error("ASSERTION FAILED: attach should be refused post-mismatch");
    } catch (err) {
      assert(String((err as Error).message).includes("protocol mismatch"), "attach gated post-mismatch");
    }
    assert((await rpc.call("stop")) === "stopping", "post-mismatch stop allowed");
    assert((await rpc.call("vm.stop")) === "stopping", "post-mismatch vm.stop allowed (escape hatch)");
    close();
    console.log("✓ version mismatch: only stop remains");
  }

  // ---- 4. request-id correlation under concurrency ----
  {
    const { rpc, close } = await makePair();
    await rpc.hello();
    const results = await Promise.all(
      Array.from({ length: 20 }, (_, i) => rpc.call("echo", { i }) as Promise<{ i: number }>),
    );
    results.forEach((r, i) => assert(r.i === i, `concurrent echo ${i}`));
    close();
    console.log("✓ concurrent calls correlate by request id");
  }

  // ---- 5. malformed request line ----
  {
    const { client, close } = await makePair();
    const st = await client.openStream(RPC_TARGET, 2000);
    st.write("this is not json\n");
    const res = JSON.parse(await readLine(st));
    assert(res.ok === false && res.code === "bad-request", "malformed request → bad-request");
    st.destroy();
    close();
    console.log("✓ malformed request rejected");
  }

  // ---- 6. call timeout on a slow method ----
  {
    const { rpc, close } = await makePair();
    await rpc.hello();
    await expectRpcError(() => rpc.call("slow", undefined, 50), "method-error", "slow call times out");
    close();
    console.log("✓ call timeout enforced");
  }

  // ---- 7. attach / fwd:<port> delegation after handshake ----
  {
    const seen: string[] = [];
    const onStream: RpcStreamHandler = (target, stream) => {
      seen.push(target);
      if (target === ATTACH_TARGET || isFwdTarget(target)) {
        // Self-pipe echo; the error listener matters: a client destroy()
        // sends RESET, and pipe's own error hook on a self-pipe unhooks
        // itself before re-emitting (unhandled without this).
        stream.on("error", () => {});
        stream.pipe(stream);
        return;
      }
      throw new Error(`unexpected target '${target}'`);
    };
    const { client, rpc, close } = await makePair({}, onStream);
    await rpc.hello();
    const attach = await client.openStream(ATTACH_TARGET, 2000);
    attach.write("console\n");
    assert((await readLine(attach)) === "console", "attach stream echoes");
    attach.destroy();
    const fwd = await client.openStream(fwdTarget(22), 2000);
    fwd.write("ssh-bytes\n");
    assert((await readLine(fwd)) === "ssh-bytes", "fwd:22 stream echoes");
    fwd.destroy();
    assert(seen.includes(ATTACH_TARGET) && seen.includes("fwd:22"), "onStream saw both targets");
    close();
    console.log("✓ attach/fwd target delegation");
  }

  // ---- 8. idle control stream survives the ping cadence (no stream idle drop) ----
  {
    // Aggressive liveness cadence: PING every 50 ms, pong deadline 200 ms.
    // An idle open `rpc` stream must survive well past several intervals
    // because PING/PONG keeps the channel alive and streams have no idle timer.
    const { worker, client, rpc, close } = await makePair({ pingIntervalMs: 50, pongTimeoutMs: 200 });
    await rpc.hello();
    const idle = await client.openStream(RPC_TARGET, 2000);
    await sleep(600); // 12 ping intervals
    assert(worker.connected && client.connected, "channel alive through idle");
    assert((await rpc.call("vm.get") as { state: string }).state === "running", "calls work after idle");
    idle.destroy();
    close();
    console.log("✓ idle control stream never timed out");
  }

  console.log("ALL MUX RPC TESTS PASSED");
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
