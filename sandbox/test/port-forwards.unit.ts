// Port-forward socket inversion unit tests (design item 28): naming rules,
// duplicate-name rejection, stale-socket takeover, the mux bridge data path
// (stubbed mux), clean-close unlinking, and bridgeSocketToStdio (the
// `vb __sshbridge` core) as a real child process over stdio.
import { spawn } from "child_process";
import * as fs from "fs";
import * as net from "net";
import * as os from "os";
import * as path from "path";
import { PassThrough } from "stream";
import {
  bridgeSocketToStdio,
  forwardSocketName,
  forwardSocketPath,
  startForwardSockets,
} from "../src/core/port-forwards";
import { controlSocket } from "../src/core/sock";
import { PortForward } from "../src/config";

function assert(cond: boolean, msg: string): void {
  if (!cond) throw new Error(`ASSERTION FAILED: ${msg}`);
}

const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));

/** Minimal MuxChannel stand-in: openStream returns a duplex with a banner. */
function stubMux(banner: string): { mux: any; targets: string[] } {
  const targets: string[] = [];
  const mux = {
    async openStream(target: string): Promise<PassThrough> {
      targets.push(target);
      const p = new PassThrough();
      // "guest service": emit a banner, echo everything back.
      p.on("data", (d: Buffer) => p.write(`echo:${d.toString()}`));
      setImmediate(() => p.write(banner));
      return p;
    },
  };
  return { mux, targets };
}

function readUntil(stream: NodeJS.ReadableStream, marker: string, timeoutMs = 5000): Promise<string> {
  return new Promise((resolve, reject) => {
    let buf = "";
    const timer = setTimeout(() => {
      stream.removeListener("data", onData);
      reject(new Error(`timeout; got ${JSON.stringify(buf)}`));
    }, timeoutMs);
    const onData = (c: Buffer) => {
      buf += c.toString();
      if (buf.includes(marker)) {
        clearTimeout(timer);
        stream.removeListener("data", onData);
        resolve(buf);
      }
    };
    stream.on("data", onData);
  });
}

async function testNaming(): Promise<void> {
  const named: PortForward = { guestPort: 8080, name: "dev" };
  const ssh: PortForward = { guestPort: 22 };
  const other: PortForward = { guestPort: 3000 };
  assert(forwardSocketName(named) === "dev", "explicit name wins");
  assert(forwardSocketName(ssh) === "ssh", "guestPort 22 defaults to ssh");
  assert(forwardSocketName(other) === "fwd-3000", "other ports get fwd-<port>");
  if (process.platform === "win32") {
    assert(
      forwardSocketPath("/rt", named).startsWith("\\\\.\\pipe\\") && forwardSocketPath("/rt", named).endsWith("-dev"),
      "win32: named pipe scoped to the runtime dir",
    );
  } else {
    assert(
      forwardSocketPath("/rt", named) === path.join("/rt", "dev.sock"),
      "socket path is <runtimeDir>/<name>.sock",
    );
  }
}

async function testDuplicateName(): Promise<void> {
  const { mux } = stubMux("x");
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "pf-dup-"));
  let threw = false;
  try {
    // Two forwards resolving to the same socket name would shadow each other.
    startForwardSockets(mux, tmp, [{ guestPort: 22 }, { guestPort: 22, name: "ssh" }]);
  } catch (e) {
    threw = true;
    assert(/duplicate socket name "ssh"/.test((e as Error).message), `message: ${(e as Error).message}`);
  }
  assert(threw, "duplicate socket name throws");
  fs.rmSync(tmp, { recursive: true, force: true });
}

async function testBridgeAndStale(): Promise<void> {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "pf-bridge-"));
  const { mux, targets } = stubMux("guest-banner\n");
  const fwd: PortForward = { guestPort: 22 };
  const sockPath = forwardSocketPath(tmp, fwd);
  // Stale socket from a "crashed previous worker": must be taken over.
  // win32 named pipes have no stale-file case (they die with the server).
  if (process.platform !== "win32") fs.writeFileSync(sockPath, "");
  const handle = startForwardSockets(mux as any, tmp, [fwd]);
  await sleep(100); // let listen() callbacks run
  if (process.platform === "win32") {
    const bound = await new Promise<boolean>((res) => {
      const c = net.connect(sockPath);
      c.once("connect", () => { c.destroy(); res(true); });
      c.once("error", () => res(false));
    });
    assert(bound, "socket bound (named pipe live)");
  } else {
    assert(fs.existsSync(sockPath), "socket bound over the stale file");
    assert((fs.statSync(sockPath).mode & 0o777) === 0o600, "socket mode 0600");
  }

  const client = net.createConnection(sockPath);
  const got = await readUntil(client, "guest-banner");
  assert(got.includes("guest-banner"), "banner from guest service");
  assert(targets[0] === "fwd:22", `mux OPEN target fwd:22, got ${targets[0]}`);
  client.write("ping\n");
  const echoed = await readUntil(client, "echo:ping");
  assert(echoed.includes("echo:ping"), "bidirectional bridge");
  client.destroy();

  handle.close();
  await sleep(100);
  assert(!fs.existsSync(sockPath), "clean close unlinks the socket file");
  fs.rmSync(tmp, { recursive: true, force: true });
}

async function testBridgeStdio(): Promise<void> {
  // bridgeSocketToStdio as a real child (the ProxyCommand shape): spawn via
  // `node --import tsx` so the real module is exercised, not a copy.
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "pf-stdio-"));
  const sockPath = controlSocket(tmp, "b");
  const server = net.createServer((s) => {
    s.write("hello-from-server\n");
    s.on("data", (d: Buffer) => {
      if (d.toString().trim() === "up") s.end("done\n");
    });
  });
  await new Promise<void>((r) => server.listen(sockPath, r));

  // Resolve from THIS process (node_modules is reachable here), then embed
  // absolute paths so the runner works from any directory.
  const tsxCjs = require.resolve("tsx/cjs");
  const pfModule = path.resolve(__dirname, "../src/core/port-forwards");
  const runner = path.join(tmp, "bridge-runner.js");
  fs.writeFileSync(
    runner,
    `require(${JSON.stringify(tsxCjs)});\n` +
      `const { bridgeSocketToStdio } = require(${JSON.stringify(pfModule)});\n` +
      "bridgeSocketToStdio(process.argv[2])\n" +
      "  .then(() => process.exit(0))\n" +
      "  .catch(() => process.exit(1));\n",
  );

  const out = await new Promise<string>((resolve, reject) => {
    const child = spawn(process.execPath, [runner, sockPath], { stdio: ["pipe", "pipe", "pipe"] });
    let buf = "";
    child.stdout.on("data", (c: Buffer) => {
      buf += c.toString();
      if (buf.includes("done")) {
        child.stdin.end();
      }
    });
    child.stderr.on("data", (c: Buffer) => (buf += `[stderr] ${c}`));
    child.on("exit", (code) => (code === 0 ? resolve(buf) : reject(new Error(`child exit ${code}: ${buf}`))));
    child.on("error", reject);
    readUntil(child.stdout, "hello-from-server")
      .then(() => child.stdin.write("up\n"))
      .catch(reject);
  });
  assert(out.includes("hello-from-server") && out.includes("done"), `round trip: ${JSON.stringify(out)}`);

  server.close();
  fs.rmSync(tmp, { recursive: true, force: true });
}

async function main(): Promise<void> {
  await testNaming();
  console.log("✓ naming rules");
  await testDuplicateName();
  console.log("✓ duplicate socket name rejected");
  await testBridgeAndStale();
  console.log("✓ stale takeover + bridge data path + clean unlink");
  await testBridgeStdio();
  console.log("✓ bridgeSocketToStdio child round trip");
  console.log("ALL PORT-FORWARDS TESTS PASSED");
}

main().catch((err) => {
  console.error("FAIL:", err.message ?? err);
  process.exit(1);
});
