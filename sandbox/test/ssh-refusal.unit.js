// Verb-level coverage for the `vb ssh` pre-spawn credential gate.
//
// test/runtime-layout.unit.ts only calls the sshDebugKeyProblem HELPER
// directly; this drives the ACTUAL verb through the compiled CLI's exported
// dispatch (run()) with a stubbed registry status and a child_process.spawn
// spy, proving:
//   1. running VM + missing vm-debug key → actionable CliError naming the
//      exact path and the fix, with ZERO ssh spawns;
//   2. key present → ssh is spawned exactly once with the credential flags
//      (positive control: the zero-spawn assertion above is not vacuous);
//   3. a non-running VM is refused before the credential check.
//
// Nothing here starts a VM, opens a socket, or touches the user's registry:
// the registry module is stubbed in require.cache BEFORE the CLI loads and
// child_process.spawn is spied, so no ssh/bridge subprocess can exist.
//
// Run: npm run build && node test/ssh-refusal.unit.js   (system Node 24)
"use strict";
const assert = require("assert");
const cp = require("child_process");
const fs = require("fs");
const os = require("os");
const path = require("path");
const Module = require("module");
const { EventEmitter } = require("events");

assert.strictEqual(process.versions.node.split(".")[0], "24", "ssh-refusal unit requires system Node 24");

const DIST = path.resolve(__dirname, "..", "dist");
const VB = path.join(DIST, "cli", "vb.js");
const REGISTRY = path.join(DIST, "core", "registry.js");
assert(fs.existsSync(VB) && fs.existsSync(REGISTRY), "compiled CLI missing — run `npm run build` first");

const SCRATCH = fs.mkdtempSync(path.join(os.tmpdir(), "vb-ssh-refusal-"));

// ---- registry stub (installed before the CLI module loads) -----------------
// verbSsh only consults `new Registry({ paths }).status(id)`; the stub answers
// with a scripted state so no state dir is ever read or written.
let statusScript = { state: "running" };
const statusCalls = [];
class FakeRegistry {
  constructor() {}
  async status(id) {
    statusCalls.push(id);
    return { status: { ...statusScript }, meta: { workspaceDir: path.join(SCRATCH, "host-workspace") } };
  }
}
const stub = new Module(REGISTRY, null);
stub.filename = REGISTRY;
stub.loaded = true;
stub.exports = { Registry: FakeRegistry, verifyBaseImage: async () => {}, uncleanStartBlock: () => undefined };
require.cache[REGISTRY] = stub;

// ---- spawn spy --------------------------------------------------------------
// vb.js calls child_process.spawn as a property lookup at call time, so
// patching the builtin's exports object intercepts every spawn attempt.
const spawnCalls = [];
const realSpawn = cp.spawn;
cp.spawn = function (command, args, options) {
  spawnCalls.push({ command, args, options });
  const child = new EventEmitter();
  setImmediate(() => child.emit("close", 0));
  return child;
};

const { run, CliError } = require(VB);

const stateDir = path.join(SCRATCH, "state");
const runDir = path.join(SCRATCH, "run");
const images = path.join(SCRATCH, "images");
for (const d of [stateDir, runDir, images]) fs.mkdirSync(d, { recursive: true });
const keyPath = path.join(images, "vm-debug");
// Isolated roots; the dev-layout message is expected because the repo's
// sandbox/package.json carries no packaged marker.
const baseArgv = ["ssh", "test-vm", "--state-dir", stateDir, "--runtime-dir", runDir, "--images-root", images];

(async () => {
  try {
    // ---- 1. running VM + missing key → actionable refusal, zero spawns ----
    {
      statusScript = { state: "running" };
      assert(!fs.existsSync(keyPath), "fixture: debug key absent");
      let err = null;
      try {
        await run(baseArgv);
      } catch (e) {
        err = e;
      }
      assert(err instanceof CliError, `expected a CliError, got ${err}`);
      assert(/debug key not found/.test(err.message), `actionable key error expected, got: ${err.message}`);
      assert(err.message.includes(keyPath), "error names the exact missing key path");
      assert(/npm run images/.test(err.message) && /--images-root/.test(err.message),
        `error must state the fix (build images / point images root): ${err.message}`);
      assert.strictEqual(statusCalls.length, 1, "status gate consulted exactly once");
      assert.strictEqual(spawnCalls.length, 0, "ssh must NOT be spawned when the debug key is missing");
      console.log("✓ vb ssh refuses with an actionable key error and spawns nothing (running VM, missing key)");
    }

    // ---- 2. positive control: key present → exactly one ssh spawn ---------
    {
      fs.writeFileSync(keyPath, "not-a-real-key\n", { mode: 0o600 });
      const code = await run(baseArgv);
      assert.strictEqual(code, 0, "stubbed ssh child closes with 0");
      assert.strictEqual(spawnCalls.length, 1, "ssh spawned exactly once when the key exists");
      const { command, args } = spawnCalls[0];
      assert.strictEqual(command, "ssh");
      assert(args.includes("-i") && args[args.indexOf("-i") + 1] === keyPath, "ssh is given the debug key");
      assert(args.includes("IdentitiesOnly=yes"), "IdentitiesOnly preserved");
      assert(args.some((a) => a.startsWith("ProxyCommand=") && a.includes("__sshbridge") && a.includes("test-vm")),
        `ProxyCommand bridge targets the VM: ${JSON.stringify(args)}`);
      assert.strictEqual(args[args.length - 1], "root@test-vm", "target is root@<id>");
      console.log("✓ vb ssh spawns ssh only when the key exists (positive control for the zero-spawn gate)");
    }

    // ---- 3. non-running VM is refused before the credential check ---------
    {
      spawnCalls.length = 0;
      statusCalls.length = 0;
      fs.unlinkSync(keyPath);
      assert(!fs.existsSync(keyPath), "fixture: missing key makes credential-first ordering fail");
      statusScript = { state: "stopped" };
      let err = null;
      try {
        await run(baseArgv);
      } catch (e) {
        err = e;
      }
      assert(err instanceof CliError && /start it first/.test(err.message), `expected not-running refusal, got: ${err && err.message}`);
      assert.strictEqual(statusCalls.length, 1, "status gate consulted");
      assert.strictEqual(spawnCalls.length, 0, "no ssh for a non-running VM");
      console.log("✓ vb ssh refuses a non-running VM before touching credentials");
    }

    console.log("ALL SSH-REFUSAL TESTS PASSED");
  } catch (err) {
    console.error(`ssh-refusal unit FAILED: ${err && err.stack ? err.stack : err}`);
    process.exitCode = 1;
  } finally {
    cp.spawn = realSpawn;
    fs.rmSync(SCRATCH, { recursive: true, force: true });
  }
})();
