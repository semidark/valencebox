// Client unit tests (design item 24): env sanitization, connect refusal, and
// the full spawn-and-connect lifecycle against the real worker with a fake
// staged QEMU (a sleep script — the worker sits in `starting` while QMP never
// answers, so stop exercises the cancel path end-to-end). Needs the built
// dist (worker-main.js); skips otherwise. Part of test:unit.
import * as fs from "fs";
import * as os from "os";
import * as path from "path";
import { execFileSync } from "child_process";
import { Paths } from "../src/core/paths";
import { Registry } from "../src/core/registry";
import { resolveHostConfig, resolveVmSpec } from "../src/core/spec";
import { VmClient, findNodeBinary, sanitizeWorkerEnv, spawnAndConnect } from "../src/core/client";

function assert(cond: boolean, msg: string): void {
  if (!cond) throw new Error(`ASSERTION FAILED: ${msg}`);
}

const SANDBOX = path.resolve(__dirname, "..");
const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "client-test-"));

async function main(): Promise<void> {
  // ---- env sanitization ----
  const env = sanitizeWorkerEnv({
    PATH: "/usr/bin",
    HOME: "/home/u",
    NODE_ENV: "production",
    XDG_DATA_HOME: "/data",
    WORKSPACE_DIR: "/leak/me",
    NODE_TLS_REJECT_UNAUTHORIZED: "0",
    ELECTRON_RUN_AS_NODE: "1",
    GH_TOKEN: "secret",
    AWS_SECRET_ACCESS_KEY: "secret",
    DB_PASSWORD: "secret",
    MY_API_KEY: "secret",
    SSH_AUTH_SOCK: "/tmp/s",
  });
  assert(env.PATH === "/usr/bin" && env.HOME === "/home/u" && env.NODE_ENV === "production", "benign vars kept");
  assert(env.XDG_DATA_HOME === "/data", "XDG kept");
  assert(env.SSH_AUTH_SOCK === "/tmp/s", "sock path kept");
  for (const bad of ["WORKSPACE_DIR", "NODE_TLS_REJECT_UNAUTHORIZED", "ELECTRON_RUN_AS_NODE", "GH_TOKEN", "AWS_SECRET_ACCESS_KEY", "DB_PASSWORD", "MY_API_KEY"]) {
    assert(env[bad] === undefined, `${bad} stripped`);
  }

  // ---- node binary resolution (workers never run under the Electron binary) ----
  assert(findNodeBinary({ ...process.env, VALENCEBOX_NODE: "/opt/node24/bin/node" }) === "/opt/node24/bin/node", "VALENCEBOX_NODE override wins");
  if (!process.versions.electron) {
    assert(findNodeBinary({ ...process.env, VALENCEBOX_NODE: undefined }) === process.execPath, "plain node: execPath is the worker runtime");
    // Simulate running under Electron: the PATH search must find a node, not
    // the (simulated) Electron binary.
    try {
      (process.versions as Record<string, unknown>).electron = "0.0-test";
      const found = findNodeBinary({ ...process.env, VALENCEBOX_NODE: undefined });
      assert(/(^|[\\/])node(\.exe)?$/.test(found), `electron mode: PATH search resolves node (got ${found})`);
    } finally {
      delete (process.versions as Record<string, unknown>).electron;
    }
  }

  const workerEntry = path.join(SANDBOX, "dist", "core", "worker-main.js");
  if (!fs.existsSync(workerEntry)) {
    console.log("dist/core/worker-main.js missing (run npm run build) — SKIPPING client lifecycle tests");
    return;
  }

  // ---- connect refusal when nothing runs ----
  const emptyRuntime = path.join(tmp, "empty-runtime");
  fs.mkdirSync(emptyRuntime, { recursive: true });
  await assertReject(
    () => VmClient.connect({ runtimeDir: emptyRuntime, connectTimeoutMs: 1000 }),
    "connect on dead socket",
  );

  // ---- full lifecycle against the real worker + fake staged QEMU ----
  let realQemuImg: string;
  try {
    realQemuImg = new Paths({
      resourceRoot: path.join(SANDBOX, "resources"),
      imagesRoot: path.join(SANDBOX, "images"),
      stateRoot: tmp,
      runtimeRoot: tmp,
    }).qemuImgPath();
  } catch {
    console.log("staged qemu-img missing — SKIPPING client lifecycle tests");
    return;
  }
  const qemuDir = path.join(tmp, "res", "qemu", process.platform);
  fs.mkdirSync(path.join(qemuDir, "pc-bios"), { recursive: true });
  if (process.platform === "win32") {
    // win32 cannot exec a shell-less script: stage node.exe as the QEMU binary
    // and route execution through the test-only node-script hook (same pattern
    // as worker.integration). The fake must stay SILENT (no QMP) so the VM
    // remains `starting`, exactly like the POSIX `exec sleep` below.
    fs.copyFileSync(process.execPath, path.join(qemuDir, "qemu-system-x86_64.exe"));
    const sleepScript = path.join(qemuDir, "sleep-qemu.js");
    fs.writeFileSync(
      sleepScript,
      'if (process.argv.includes("--version")) { console.log("QEMU emulator version 11.1.4 (fake-qemu-sleep)"); process.exit(0); }\n' +
        "setTimeout(() => {}, 3_600_000);\n",
    );
    process.env.VALENCEBOX_TEST_QEMU_NODE_SCRIPT = sleepScript;
    fs.copyFileSync(realQemuImg, path.join(qemuDir, "qemu-img.exe"));
    // qemu-img.exe loads its sibling DLLs from its own directory.
    for (const f of fs.readdirSync(path.dirname(realQemuImg))) {
      if (f.toLowerCase().endsWith(".dll")) {
        fs.copyFileSync(path.join(path.dirname(realQemuImg), f), path.join(qemuDir, f));
      }
    }
  } else {
    // exec → the sleep replaces the script process, so the worker's kill
    // reaches it directly (no orphaned grandchild).
    fs.writeFileSync(path.join(qemuDir, "qemu-system-x86_64"), "#!/bin/sh\nexec sleep 3600\n", { mode: 0o755 });
    fs.copyFileSync(realQemuImg, path.join(qemuDir, "qemu-img"));
  }
  // macOS/Windows builds load bundled libs relative to the executable.
  const realLib = path.join(path.dirname(realQemuImg), "lib");
  if (fs.existsSync(realLib)) fs.symlinkSync(realLib, path.join(qemuDir, "lib"));

  const paths = new Paths({
    resourceRoot: path.join(tmp, "res"),
    imagesRoot: path.join(tmp, "images"), // empty: only used for kernel paths (fake QEMU ignores them)
    stateRoot: path.join(tmp, "state"),
    runtimeRoot: path.join(tmp, "run"),
  });
  fs.mkdirSync(paths.imagesDir(), { recursive: true });
  const reg = new Registry({ paths });
  const src = path.join(tmp, "base-src");
  fs.mkdirSync(src, { recursive: true });
  execFileSync(realQemuImg, ["create", "-f", "qcow2", path.join(src, "root.qcow2"), "64M"]);
  fs.writeFileSync(path.join(src, "vmlinuz.bin"), "k");
  fs.writeFileSync(path.join(src, "initramfs.bin"), "i");
  const { hash } = await reg.importBase(src, "x86_64", "t");
  const ws = path.join(tmp, "ws");
  fs.mkdirSync(ws);
  await reg.create({
    id: "cli1",
    guest: "x86_64",
    baseHash: hash,
    workspaceDir: ws,
    // The VM's own spec is authoritative for the stop grace: the fake QEMU
    // never answers QMP, so stop must reach the force-kill fallback quickly.
    spec: resolveVmSpec({ stopGraceMs: 1000 }),
    workspaceMb: 512,
  });
  const hostCfgPath = path.join(tmp, "host-config.json");
  fs.writeFileSync(hostCfgPath, JSON.stringify(resolveHostConfig({})));

  const client = await spawnAndConnect({
    vmId: "cli1",
    stateDir: paths.stateRoot,
    runtimeDir: paths.vmRuntimeDir("cli1"),
    resourceRoot: paths.resourceRoot,
    imagesRoot: paths.imagesRoot,
    hostConfigPath: hostCfgPath,
    workerEntry,
    buildVersion: "test",
    connectTimeoutMs: 20_000,
  });
  try {
    assert(!client.protocolMismatch, "handshake ok");
    const got = await client.get();
    assert(got.state.state === "starting", `worker reports starting (got ${JSON.stringify(got.state)})`);
    const stopRes = await client.stop();
    assert(stopRes === "stopping", `stop answered: ${stopRes}`);
  } finally {
    client.close();
  }
  // Worker exits after the stop completes: the socket stops answering.
  const deadline = Date.now() + 30_000;
  for (;;) {
    try {
      const c = await VmClient.connect({ runtimeDir: paths.vmRuntimeDir("cli1"), connectTimeoutMs: 1000 });
      c.close();
      await new Promise((r) => setTimeout(r, 200));
    } catch {
      break;
    }
    if (Date.now() > deadline) throw new Error("worker never exited after stop");
  }
  const lastExit = fs.readFileSync(path.join(paths.vmDir("cli1"), "state", "last-exit"), "utf8");
  assert(/"reason":"user-stop"/.test(lastExit), `stop during boot cancels with user-stop: ${lastExit.trim()}`);
  assert(fs.readFileSync(path.join(paths.vmDir("cli1"), "logs", "worker.log"), "utf8").includes("worker up"), "worker.log written by spawn");

  console.log("ALL CLIENT TESTS PASSED");
}

async function assertReject(fn: () => Promise<unknown>, label: string): Promise<void> {
  try {
    await fn();
  } catch {
    return;
  }
  throw new Error(`ASSERTION FAILED: expected rejection (${label})`);
}

main()
  .then(() => fs.rmSync(tmp, { recursive: true, force: true }))
  .catch((err) => {
    fs.rmSync(tmp, { recursive: true, force: true });
    console.error("CLIENT TESTS FAILED:", err);
    process.exit(1);
  });
