// Worker integration tests (design item 33): spawn REAL detached workers
// (dist/core/worker-main.js) against a fake QEMU fixture that speaks QMP +
// mux frames, so the lock race, version handshake, stop-grace timeout, and
// crash/reap boundaries run without a guest image or KVM.
//
//   1. lock race: two starts → one QEMU (second worker exits "already running")
//   2. handshake: accept (VmClient) and reject (wrong protocolVersion), with
//      the `vm.stop` escape hatch live on a mismatched session
//   3. stop-grace timeout: stall guest ignores powerdown → worker kills QEMU
//      and records stopped(grace-timeout)
//   4. kill mid-boot: SIGKILL the QEMU process → worker records failed(qemu-exit)
//   5. orphan reap: SIGKILL the worker → reconcile reaps the orphan QEMU and
//      records stopped(reaped); a live worker is skipped, never touched
//
// VM-dependent by shape (spawns processes) but KVM-free: run via
// `npm run test:worker.integration` (nightly + pre-release per the design's
// gate placement; not part of the fast umbrella).
import * as fs from "fs";
import * as net from "net";
import * as os from "os";
import * as path from "path";
import { spawn } from "child_process";
import { execFileSync } from "child_process";
import { Paths } from "../src/core/paths";
import { Registry } from "../src/core/registry";
import { resolveHostConfig, resolveVmSpec } from "../src/core/spec";
import { spawnAndConnect, spawnWorker, VmClient } from "../src/core/client";
import { MuxChannel } from "../src/core/mux-channel";
import { PROTOCOL_VERSION, RpcClient, RpcError } from "../src/core/mux-rpc";
import { controlSocket } from "../src/core/sock";

const SANDBOX = path.resolve(__dirname, "..");
const WORKER_ENTRY = path.join(SANDBOX, "dist", "core", "worker-main.js");
const sleep = (ms: number): Promise<void> => new Promise((r) => setTimeout(r, ms));

function assert(cond: boolean, msg: string): void {
  if (!cond) throw new Error(`ASSERTION FAILED: ${msg}`);
}

async function waitFor(fn: () => boolean, timeoutMs: number, label: string): Promise<void> {
  const t0 = Date.now();
  while (!fn()) {
    if (Date.now() - t0 > timeoutMs) throw new Error(`timeout waiting for ${label}`);
    await sleep(100);
  }
}

/** Is the control socket bound? POSIX: the file exists. win32: named pipes
 *  are not files — probe by connecting. */
async function sockBound(sockPath: string): Promise<boolean> {
  if (process.platform !== "win32") return fs.existsSync(sockPath);
  return new Promise((res) => {
    const c = net.connect(sockPath);
    c.once("connect", () => { c.destroy(); res(true); });
    c.once("error", () => res(false));
  });
}

async function waitForSock(sockPath: string, label: string): Promise<void> {
  const t0 = Date.now();
  while (!(await sockBound(sockPath))) {
    if (Date.now() - t0 > 30_000) throw new Error(`timeout waiting for ${label}`);
    await sleep(200);
  }
}

function pidAlive(pid: number): boolean {
  try {
    process.kill(pid, 0);
    return true;
  } catch {
    return false;
  }
}

const SCRATCH = fs.mkdtempSync(path.join(os.tmpdir(), "worker-int-"));
const RES = path.join(SCRATCH, "res");
const QDIR = path.join(RES, "qemu", process.platform);
const IMAGES = path.join(SCRATCH, "images");
const paths = new Paths({
  resourceRoot: RES,
  imagesRoot: IMAGES,
  stateRoot: path.join(SCRATCH, "state"),
  runtimeRoot: path.join(SCRATCH, "run"),
});
const SPAWN_LOG = path.join(SCRATCH, "qemu-spawns.log");
const HOST_CFG = path.join(SCRATCH, "host-config.json");
const workerEnv = (extra: NodeJS.ProcessEnv = {}): NodeJS.ProcessEnv => ({
  ...process.env,
  FAKE_QEMU_SPAWN_LOG: SPAWN_LOG,
  ...(process.platform === "win32"
    ? { VALENCEBOX_TEST_QEMU_NODE_SCRIPT: path.join(QDIR, "fake-qemu.js") }
    : {}),
  ...extra,
});

function spawnCount(): number {
  try {
    return fs.readFileSync(SPAWN_LOG, "utf8").split("\n").filter((l) => l.trim()).length;
  } catch {
    return 0;
  }
}

function spawnedPids(): number[] {
  try {
    return fs
      .readFileSync(SPAWN_LOG, "utf8")
      .split("\n")
      .filter((l) => l.trim())
      .map((l) => Number(l));
  } catch {
    return [];
  }
}

function lastExit(vmId: string): Record<string, unknown> | undefined {
  try {
    return JSON.parse(fs.readFileSync(path.join(paths.vmDir(vmId), "state", "last-exit"), "utf8"));
  } catch {
    return undefined;
  }
}

function readPidFile(vmId: string): { pid: number; nonce: string } {
  const p = JSON.parse(fs.readFileSync(path.join(paths.vmRuntimeDir(vmId), "worker.pid"), "utf8"));
  assert(typeof p.pid === "number" && typeof p.nonce === "string", "pidfile has pid+nonce");
  return p;
}

function workerArgs(vmId: string): string[] {
  return [
    WORKER_ENTRY,
    "--vm-id", vmId,
    "--state-dir", paths.stateRoot,
    "--runtime-dir", paths.vmRuntimeDir(vmId),
    "--resource-root", RES,
    "--images-root", IMAGES,
    "--host-config", HOST_CFG,
    "--protocol-version", String(PROTOCOL_VERSION),
  ];
}

async function waitRunning(client: VmClient, label: string): Promise<void> {
  const t0 = Date.now();
  for (;;) {
    const g = await client.get();
    // Derived `running` (worker+QEMU+HELLO) can precede the instance's own
    // boot completion (login milestone) by a poll interval; stop-semantics
    // tests need the real phase, so require bootComplete too.
    if (g.state.state === "running" && g.status.bootComplete) return;
    if (g.state.state === "failed" || g.state.state === "stopped") {
      throw new Error(`${label}: vm reached ${g.state.state} (${JSON.stringify(g.state)})`);
    }
    if (Date.now() - t0 > 60_000) throw new Error(`${label}: timeout waiting for running`);
    await sleep(200);
  }
}

/** Raw RPC connection (bypasses VmClient so we can send a wrong version). */
async function rawRpc(vmId: string): Promise<{ rpc: RpcClient; close: () => void }> {
  const sockPath = controlSocket(paths.vmRuntimeDir(vmId), "worker");
  await waitForSock(sockPath, `worker.sock for ${vmId}`);
  const sock = net.createConnection(sockPath);
  await new Promise<void>((res, rej) => {
    sock.once("connect", () => res());
    sock.once("error", rej);
  });
  const channel = new MuxChannel("guest");
  channel.attachSocket(sock);
  return { rpc: new RpcClient(channel), close: () => { channel.disconnect(); sock.destroy(); } };
}

async function main(): Promise<void> {
  // ---- staged fake-QEMU tree + assets (skip when the real qemu-img is absent) ----
  let realQemuImg: string;
  try {
    realQemuImg = new Paths({
      resourceRoot: path.join(SANDBOX, "resources"),
      imagesRoot: path.join(SANDBOX, "images"),
    }).qemuImgPath();
  } catch {
    console.log("staged qemu-img missing — SKIPPING worker integration tests");
    return;
  }
  if (!fs.existsSync(WORKER_ENTRY)) {
    throw new Error(`worker entry missing — run npm run build first (${WORKER_ENTRY})`);
  }
  fs.mkdirSync(QDIR, { recursive: true });
  fs.mkdirSync(IMAGES, { recursive: true });
  fs.mkdirSync(path.join(QDIR, "pc-bios"));
  const fake = path.join(SANDBOX, "test", "fake-qemu.js");
  if (process.platform === "win32") {
    // Windows cannot exec a shell-less Node script as a process image. Stage a
    // copy of node.exe as the QEMU binary (satisfies the staged-binary
    // resolver) and route the spawn through the fake script via the test-only
    // VALENCEBOX_TEST_QEMU_NODE_SCRIPT hook (see core/qemu.ts).
    fs.copyFileSync(process.execPath, path.join(QDIR, "qemu-system-x86_64.exe"));
    fs.copyFileSync(fake, path.join(QDIR, "fake-qemu.js"));
    fs.copyFileSync(realQemuImg, path.join(QDIR, "qemu-img.exe"));
    // qemu-img.exe loads its sibling DLLs from its own directory.
    for (const f of fs.readdirSync(path.dirname(realQemuImg))) {
      if (f.toLowerCase().endsWith(".dll")) {
        fs.copyFileSync(path.join(path.dirname(realQemuImg), f), path.join(QDIR, f));
      }
    }
  } else {
    fs.copyFileSync(fake, path.join(QDIR, "qemu-system-x86_64"));
    fs.chmodSync(path.join(QDIR, "qemu-system-x86_64"), 0o755);
    fs.copyFileSync(realQemuImg, path.join(QDIR, "qemu-img"));
  }
  // macOS/Windows builds load bundled libs relative to the executable.
  // win32 unprivileged shells may lack symlink rights — the fake needs no libs.
  const realLib = path.join(path.dirname(realQemuImg), "lib");
  if (fs.existsSync(realLib)) {
    try {
      fs.symlinkSync(realLib, path.join(QDIR, "lib"));
    } catch {
      /* best effort */
    }
  }
  fs.writeFileSync(path.join(IMAGES, "vmlinuz.bin"), "fake-kernel");
  fs.writeFileSync(path.join(IMAGES, "initramfs.bin"), "fake-initramfs");
  fs.writeFileSync(HOST_CFG, JSON.stringify(resolveHostConfig({ stopGraceMs: 1500 })));

  const reg = new Registry({ paths });
  const src = path.join(SCRATCH, "base-src");
  fs.mkdirSync(src);
  execFileSync(path.join(QDIR, process.platform === "win32" ? "qemu-img.exe" : "qemu-img"), ["create", "-f", "qcow2", path.join(src, "root.qcow2"), "64M"]);
  fs.writeFileSync(path.join(src, "vmlinuz.bin"), "fake-kernel");
  fs.writeFileSync(path.join(src, "initramfs.bin"), "fake-initrd");
  const imp = await reg.importBase(src, "x86_64", "it");

  const mkVm = async (id: string): Promise<string> => {
    const ws = path.join(SCRATCH, `ws-${id}`);
    fs.mkdirSync(ws);
    await reg.create({
      id,
      guest: "x86_64",
      baseHash: imp.hash,
      workspaceDir: ws,
      // The short stop grace must flow through the host config into the spec
      // (resolveVmSpec takes stopGraceMs from HostConfig, not the per-VM cfg).
      spec: resolveVmSpec({ memMb: 256, smp: 1 }, resolveHostConfig({ stopGraceMs: 1500 })),
      workspaceMb: 512,
    });
    return ws;
  };

  const connectWait = async (vmId: string): Promise<VmClient> => {
    const sockPath = controlSocket(paths.vmRuntimeDir(vmId), "worker");
    await waitForSock(sockPath, `worker.sock for ${vmId}`);
    return VmClient.connect({ runtimeDir: paths.vmRuntimeDir(vmId) });
  };

  const clients: VmClient[] = [];
  try {
    // ---- 1. worker up → running; reconcile skips a live worker ----
    await mkVm("w1");
    const w1 = await spawnAndConnect({
      vmId: "w1",
      stateDir: paths.stateRoot,
      runtimeDir: paths.vmRuntimeDir("w1"),
      resourceRoot: RES,
      imagesRoot: IMAGES,
      hostConfigPath: HOST_CFG,
      workerEntry: WORKER_ENTRY,
      env: workerEnv(),
      op: "w1testop",
    });
    clients.push(w1);
    await waitRunning(w1, "w1");
    assert(w1.mismatchError === undefined, "handshake accepted (no mismatch)");
    assert(spawnCount() === 1, "exactly one QEMU spawned");
    const pid1 = readPidFile("w1").pid;
    assert(pidAlive(pid1), "worker pid alive");
    const rec = await reg.reconcile();
    assert(rec.reaped.length === 0, `reconcile reaps nothing while worker live: ${JSON.stringify(rec.reaped)}`);
    assert(rec.skipped.some((s) => s.id === "w1" && s.why === "worker live"), "live worker skipped by reconcile");

    // vm.get carries the structured conditions list and worker self-stats
    // (design: Per-VM observability) — the shape `vb ls` and the UI render.
    const g1 = await w1.get();
    const st1 = g1.status as { conditions?: unknown; selfStats?: { rssMb?: number; muxStreams?: number; proxyConnections?: number } };
    assert(Array.isArray(st1.conditions), "vm.get status.conditions is an array");
    assert(!!(st1.selfStats && typeof st1.selfStats.rssMb === "number" && st1.selfStats.rssMb > 0), `vm.get selfStats.rssMb present: ${JSON.stringify(st1.selfStats)}`);
    assert(typeof st1.selfStats!.muxStreams === "number" && typeof st1.selfStats!.proxyConnections === "number", "selfStats has stream/connection counters");

    // Operation-id trail (design: Per-VM observability): the spawn op and the
    // op-stamped RPC lines are greppable in the per-VM worker.log.
    const w1Log = fs.readFileSync(path.join(paths.vmDir("w1"), "logs", "worker.log"), "utf8");
    assert(/op=w1testop/.test(w1Log), "worker.log carries the op= trail from the spawning client");
    // Tagged-logger attribution (design item 7): the worker sets the process
    // default vmId, so every subsystem line is tagged `[vm:<id>]`.
    assert(w1Log.includes("[vm:w1]"), "worker.log lines carry the [vm:<id>] tag");
    console.log("✓ worker boot to running; reconcile skips live worker; vm.get conditions/selfStats + op trail");

    // ---- 2. lock race: second worker exits "already running", no 2nd QEMU ----
    const second = spawn(process.execPath, workerArgs("w1"), { env: workerEnv() });
    let out = "";
    second.stdout.on("data", (c) => (out += c.toString()));
    second.stderr.on("data", (c) => (out += c.toString()));
    const code2 = await new Promise<number>((res) => second.on("exit", (c) => res(c ?? -1)));
    assert(code2 === 1, `second worker exits 1 (got ${code2})`);
    assert(/already running/.test(out), `second worker says 'already running': ${out.slice(0, 300)}`);
    assert(spawnCount() === 1, "lock race spawned exactly one QEMU");
    await waitRunning(w1, "w1 after race");
    console.log("✓ lock race: two starts → one QEMU");

    // ---- 3. stall worker: mismatch reject + stop escape hatch + grace kill ----
    await mkVm("w2");
    spawnWorker({
      vmId: "w2",
      stateDir: paths.stateRoot,
      runtimeDir: paths.vmRuntimeDir("w2"),
      resourceRoot: RES,
      imagesRoot: IMAGES,
      hostConfigPath: HOST_CFG,
      workerEntry: WORKER_ENTRY,
      env: workerEnv({ FAKE_QEMU_STALL: "1" }),
    });
    const w2 = await connectWait("w2");
    clients.push(w2);
    await waitRunning(w2, "w2");
    const w2Pid = readPidFile("w2").pid;
    const w2Qemu = spawnedPids()[spawnedPids().length - 1];

    const raw = await rawRpc("w2");
    // Unauthenticated: even the version-mismatch probe needs the nonce, and
    // bare stop is refused until the session authenticates (win32 named pipes
    // have no per-pipe DACL — the nonce IS the boundary).
    let unauth: RpcError | undefined;
    try {
      await raw.rpc.call("vm.hello", { protocolVersion: PROTOCOL_VERSION });
    } catch (err) {
      unauth = err as RpcError;
    }
    assert(unauth !== undefined && unauth.code === "auth-required", "hello without nonce rejected");
    let unauthStop: RpcError | undefined;
    try {
      await raw.rpc.call("vm.stop");
    } catch (err) {
      unauthStop = err as RpcError;
    }
    assert(unauthStop !== undefined && unauthStop.code === "auth-required", "stop without nonce rejected");
    let mismatch: RpcError | undefined;
    try {
      await raw.rpc.call("vm.hello", { protocolVersion: PROTOCOL_VERSION + 7, nonce: readPidFile("w2").nonce });
    } catch (err) {
      mismatch = err as RpcError;
    }
    assert(mismatch !== undefined && mismatch.code === "protocol-mismatch", "wrong protocolVersion rejected");
    let gated = false;
    try {
      await raw.rpc.call("vm.get");
    } catch (err) {
      gated = (err as RpcError).code === "protocol-mismatch";
    }
    assert(gated, "post-mismatch vm.get refused");
    const stopRes = (await raw.rpc.call("vm.stop")) as string;
    raw.close();
    assert(stopRes === "stopping", "vm.stop allowed on mismatched session (escape hatch)");
    // Stall guest never exits on powerdown: the 1500 ms grace must expire and
    // the worker must KILL QEMU, recording grace-timeout.
    await waitFor(() => !pidAlive(w2Pid), 40_000, "w2 worker exit after grace kill");
    await waitFor(() => !pidAlive(w2Qemu), 10_000, "stalled QEMU killed");
    const le2 = lastExit("w2");
    assert(le2?.kind === "stopped" && le2?.reason === "grace-timeout", `grace-timeout recorded: ${JSON.stringify(le2)}`);
    console.log("✓ handshake reject + vm.stop escape hatch + stop-grace kill (grace-timeout)");

    // ---- 4. kill mid-boot: failed(qemu-exit) recorded, worker exits ----
    await mkVm("w3");
    spawnWorker({
      vmId: "w3",
      stateDir: paths.stateRoot,
      runtimeDir: paths.vmRuntimeDir("w3"),
      resourceRoot: RES,
      imagesRoot: IMAGES,
      hostConfigPath: HOST_CFG,
      workerEntry: WORKER_ENTRY,
      env: workerEnv(),
    });
    await waitFor(() => spawnCount() >= 3, 30_000, "w3 QEMU spawn");
    const w3Qemu = spawnedPids()[spawnedPids().length - 1];
    await waitFor(() => fs.existsSync(path.join(paths.vmRuntimeDir("w3"), "worker.pid")), 30_000, "w3 pidfile");
    const w3Pid = readPidFile("w3").pid;
    process.kill(w3Qemu, "SIGKILL");
    await waitFor(() => {
      const le = lastExit("w3");
      return le?.kind === "failed" && le?.failure === "qemu-exit";
    }, 30_000, "w3 failed(qemu-exit) recorded");
    await waitFor(() => !pidAlive(w3Pid), 30_000, "w3 worker exit after qemu death");
    assert(!(await sockBound(controlSocket(paths.vmRuntimeDir("w3"), "worker"))), "w3 lock files cleaned");
    console.log("✓ QEMU killed mid-boot → failed(qemu-exit), worker exits clean");

    // ---- 5. orphan reap: kill -9 the worker → reconcile reaps the QEMU ----
    await mkVm("w4");
    spawnWorker({
      vmId: "w4",
      stateDir: paths.stateRoot,
      runtimeDir: paths.vmRuntimeDir("w4"),
      resourceRoot: RES,
      imagesRoot: IMAGES,
      hostConfigPath: HOST_CFG,
      workerEntry: WORKER_ENTRY,
      env: workerEnv(),
    });
    const w4 = await connectWait("w4");
    await waitRunning(w4, "w4");
    w4.close();
    const w4Pid = readPidFile("w4").pid;
    const w4Qemu = spawnedPids()[spawnedPids().length - 1];
    process.kill(w4Pid, "SIGKILL"); // crash: no cleanup, orphan QEMU + stale lock files
    await waitFor(() => !pidAlive(w4Pid), 10_000, "w4 worker dead");
    // win32: TerminateProcess has a brief teardown window where kill(0)
    // answers EPERM (which the registry's pidAlive reads as ALIVE) and the
    // control-pipe handle is still closing. A real client reconciles
    // eventually; wait until the registry itself stops calling w4 a live
    // worker before demanding the reap.
    {
      const t0 = Date.now();
      for (;;) {
        const e = (await reg.list()).find((x) => x.id === "w4");
        if (!e || !["starting", "running", "stopping"].includes(e.status.state)) break;
        if (Date.now() - t0 > 15_000) throw new Error("w4 still worker-live in registry after kill");
        await sleep(200);
      }
    }
    assert(pidAlive(w4Qemu), "orphan QEMU still alive before reconcile");
    const rep = await new Registry({ paths }).reconcile();
    assert(
      rep.reaped.some((r) => r.id === "w4" && r.pid === w4Qemu),
      `orphan reaped: ${JSON.stringify({ reaped: rep.reaped, skipped: rep.skipped, foreign: rep.foreign })}`,
    );
    await waitFor(() => !pidAlive(w4Qemu), 10_000, "orphan QEMU dead");
    const le4 = lastExit("w4");
    assert(le4?.kind === "stopped" && le4?.reason === "reaped", `reaped reason recorded: ${JSON.stringify(le4)}`);
    console.log("✓ orphan reap: reconcile killed the orphan QEMU and recorded reaped");
  } finally {
    for (const c of clients) {
      try {
        await c.stop();
      } catch {
        /* already gone */
      }
      c.close();
    }
  }

  console.log("ALL WORKER INTEGRATION TESTS PASSED");
}

async function rmScratch(): Promise<void> {
  // win32: processes killed moments ago (workers, staged QEMU copies) may still
  // hold file handles on logs and the staged binaries; rmSync EPERMs until the
  // handles close. Retry briefly, then give up loudly.
  for (let i = 0; ; i++) {
    try {
      fs.rmSync(SCRATCH, { recursive: true, force: true });
      return;
    } catch (err) {
      if (i >= 10) throw err;
      await sleep(500);
    }
  }
}

main()
  .then(rmScratch)
  .catch((err) => {
    console.error("WORKER INTEGRATION TESTS FAILED:", err);
    // Leave SCRATCH for post-mortem when it is under /tmp with a recognizable name.
    console.error(`scratch kept at ${SCRATCH}`);
    process.exit(1);
  });
