// Test the ordinary-file package under system Node, never Electron run-as-node.
// This deliberately does not substitute for a live packaged UI/VM boot gate.
const assert = require("assert");
const fs = require("fs");
const os = require("os");
const path = require("path");
const { spawnSync } = require("child_process");
const { checkPackagedApp } = require("../scripts/check-packaged-app");

/**
 * Validate the package, then exercise its CLI/worker under system Node.
 *
 * checkPackagedApp is ASYNC (the QEMU/image checks await hashing), so the
 * validation gate MUST be awaited before any subprocess runs or the PASS line
 * prints: a package the validator rejects has to abort the smoke, never race
 * it. The entrypoint below turns a rejection into a clean FAILED + exit 1.
 * `opts.checkPackagedApp` is a test seam for test/packaged-smoke.unit.js.
 */
async function runPackagedSmoke(resourcesDir, opts = {}) {
  assert.strictEqual(process.versions.node.split(".")[0], "24", "packaged smoke requires system Node 24");
  assert(!process.versions.electron, "run with system Node, not Electron");
  const check = opts.checkPackagedApp ?? checkPackagedApp;
  resourcesDir = path.resolve(resourcesDir);
  await check({ resourcesDir, platform: process.platform, arch: process.arch });
  const appDir = path.join(resourcesDir, "app");
  const cli = path.join(appDir, "dist", "cli", "vb.js");
  const worker = path.join(appDir, "dist", "core", "worker-main.js");
  const pkg = JSON.parse(fs.readFileSync(path.join(appDir, "package.json"), "utf8"));
  assert.strictEqual(pkg.valenceboxRuntimeLayout, 1, "packaged layout marker");
  assert(pkg.version && pkg.version !== "0.0.0", "packaged version is present");
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "valencebox packaged smoke "));
  try {
    // Disjoint state/runtime roots; no operation touches the user's VM registry.
    const env = {
      ...process.env,
      VALENCEBOX_STATE_DIR: path.join(tmp, "state"),
      VALENCEBOX_RUNTIME_DIR: path.join(tmp, "run"),
    };
    for (const key of ["VALENCEBOX_CONFIG", "VALENCEBOX_RESOURCES_ROOT", "VALENCEBOX_IMAGES_ROOT", "NODE_OPTIONS", "NODE_PATH", "ELECTRON_RUN_AS_NODE"]) delete env[key];
    const run = (entry, args, extraEnv = {}) => spawnSync(process.execPath, [entry, ...args], {
      cwd: tmp, env: { ...env, ...extraEnv }, encoding: "utf8", timeout: 15000, windowsHide: true,
    });
    const help = run(cli, ["help"]);
    assert.ifError(help.error);
    assert.strictEqual(help.status, 0, `packaged CLI help failed: ${help.stderr}`);
    assert(/usage: vb/.test(help.stdout + help.stderr), "packaged CLI prints help");
    const list = run(cli, ["ls"]);
    assert.ifError(list.error);
    assert.strictEqual(list.status, 0, `packaged CLI ls failed: ${list.stderr}`);
    assert(/no vms/.test(list.stdout), "isolated registry is empty");
    // Imports resolve from this package's production dependencies. The real
    // worker entry then refuses missing arguments without starting a VM.
    const refused = run(worker, []);
    assert.ifError(refused.error);
    assert.notStrictEqual(refused.status, 0, "worker refuses missing arguments");
    assert(/worker: missing --vm-id/.test(refused.stdout + refused.stderr), `worker did not reach argument validation: ${refused.stderr}`);
    // The compiled CLI's exported makePathsFromArgv must resolve the PACKAGED
    // sibling layout (the marker in app/package.json) — the whole point of the
    // relocated ordinary-file package — with precedence flag > env > default.
    const probeSrc =
      "const { makePathsFromArgv } = require(process.argv[1]);" +
      "const p = makePathsFromArgv(JSON.parse(process.argv[2]));" +
      "console.log(JSON.stringify({ resourceRoot: p.resourceRoot, imagesRoot: p.imagesRoot }));";
    const layoutProbe = (argv, extraEnv = {}) => {
      const r = spawnSync(process.execPath, ["-e", probeSrc, cli, JSON.stringify(argv)], {
        cwd: tmp, env: { ...env, ...extraEnv }, encoding: "utf8", timeout: 15000, windowsHide: true,
      });
      assert.ifError(r.error);
      assert.strictEqual(r.status, 0, `packaged CLI layout probe failed: ${r.stderr}`);
      return JSON.parse(r.stdout);
    };
    const roots = ["--state-dir", env.VALENCEBOX_STATE_DIR, "--runtime-dir", env.VALENCEBOX_RUNTIME_DIR];
    // Node resolves a required module's realpath, so the CLI's layout default
    // is realpath-based; compare against the realpath of the resources dir.
    const realResources = fs.realpathSync(resourcesDir);
    const def = layoutProbe(roots);
    assert.strictEqual(def.resourceRoot, realResources, "packaged CLI default resourceRoot is the sibling resources dir");
    assert.strictEqual(def.imagesRoot, path.join(realResources, "images"), "packaged CLI default imagesRoot is <resources>/images");
    const envRoots = { VALENCEBOX_RESOURCES_ROOT: path.join(tmp, "env resources"), VALENCEBOX_IMAGES_ROOT: path.join(tmp, "env images") };
    const fromEnv = layoutProbe(roots, envRoots);
    assert.strictEqual(fromEnv.resourceRoot, envRoots.VALENCEBOX_RESOURCES_ROOT, "env overrides the packaged layout default (resources)");
    assert.strictEqual(fromEnv.imagesRoot, envRoots.VALENCEBOX_IMAGES_ROOT, "env overrides the packaged layout default (images)");
    const flagRoots = { resources: path.join(tmp, "flag resources"), images: path.join(tmp, "flag images") };
    const fromFlag = layoutProbe(["--resources-root", flagRoots.resources, "--images-root", flagRoots.images, ...roots], envRoots);
    assert.strictEqual(fromFlag.resourceRoot, flagRoots.resources, "flag overrides env (resources)");
    assert.strictEqual(fromFlag.imagesRoot, flagRoots.images, "flag overrides env (images)");
    console.log(`packaged smoke PASS: CLI help/list, version ${pkg.version}, system-Node worker imports, packaged layout precedence`);
    console.log("Live UI launch, QEMU boot, sync, quit/reconnect and OS signing gates remain separate.");
  } finally {
    // Only remove the unique directory this test created.
    fs.rmSync(tmp, { recursive: true, force: true });
  }
}

if (require.main === module) {
  const resourcesDir = process.argv[2];
  if (!resourcesDir || process.argv.length !== 3) {
    console.error("usage: npm run test:package:smoke -- <packaged-resources-directory>");
    process.exitCode = 1;
  } else {
    // runPackagedSmoke is async (the validation gate rejects on a broken
    // package), so the entrypoint must settle the promise — a sync try/catch
    // would miss the rejection and let PASS/subprocesses race the validator.
    runPackagedSmoke(resourcesDir).catch((err) => {
      console.error(`packaged smoke FAILED: ${err.message}`);
      process.exitCode = 1;
    });
  }
}

module.exports = { runPackagedSmoke };
