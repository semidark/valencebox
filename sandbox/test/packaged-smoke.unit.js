// Regression coverage for test/packaged-smoke.js — runnable WITHOUT a staged
// package (no QEMU/images/electron-builder output needed).
//
// P0 defect this pins down: runPackagedSmoke used to call the ASYNC
// checkPackagedApp without awaiting it, so the CLI subprocesses and the PASS
// line could run on a package the validator rejects, and the sync entrypoint
// catch could never see the rejection. These tests prove:
//   1. a delayed validator rejection aborts the smoke BEFORE any subprocess
//      runs and no PASS line prints;
//   2. a delayed validation success gates subprocess ordering (validator
//      resolves first, subprocesses after, PASS last);
//   3. the CLI entrypoint turns a REAL validator rejection (default wiring,
//      no seam) into FAILED + exit 1 with no PASS and no subprocesses;
//   4. the compiled CLI's exported makePathsFromArgv resolves the packaged
//      sibling layout by default and flag > env > default precedence in a
//      relocated ordinary-file package fixture under system Node 24.
//
// Fixtures are ordinary-file app/ trees built from the REAL compiled dist
// (npm run build first). The CLI entrypoint is moved to vb-real.js and
// replaced by a wrapper that appends one event line per invocation to
// process.env.VB_SMOKE_EVENT_LOG, so "did a subprocess run, and when" is a
// single ordered stream shared with the fake validators — while help/ls/
// worker-refusal and makePathsFromArgv keep their real behavior.
//
// Run: npm run build && node test/packaged-smoke.unit.js   (system Node 24)
"use strict";
const assert = require("assert");
const fs = require("fs");
const os = require("os");
const path = require("path");
const { spawnSync } = require("child_process");
const { runPackagedSmoke } = require("./packaged-smoke");

assert.strictEqual(process.versions.node.split(".")[0], "24", "packaged-smoke unit requires system Node 24");

const SANDBOX = path.resolve(__dirname, "..");
// realpath: macOS tmpdir is a symlink (/var → /private/var) and Node resolves
// required modules to their realpath, so fixtures must live on a real path.
const SCRATCH = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), "vb-packaged-smoke-unit-")));
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

function requireBuiltTree() {
  assert(fs.existsSync(path.join(SANDBOX, "dist", "cli", "vb.js")), "compiled CLI missing — run `npm run build` first");
  assert(fs.existsSync(path.join(SANDBOX, "node_modules")), "node_modules missing — run `npm install` first");
}

/**
 * Build an app/ tree: marker package.json + a copy of the real compiled dist
 * + production deps (symlink), with the CLI entrypoint wrapped for event
 * logging. qemu/, images/ and licenses/ are deliberately absent: scenarios 1–2
 * fake the validator, and scenario 3 relies on the real validator rejecting
 * exactly that.
 */
function makePackage(label) {
  requireBuiltTree();
  const resources = path.join(SCRATCH, label, "Resources");
  const app = path.join(resources, "app");
  fs.mkdirSync(app, { recursive: true });
  fs.writeFileSync(
    path.join(app, "package.json"),
    JSON.stringify({ name: "valencebox", version: "9.9.9", valenceboxRuntimeLayout: 1 })
  );
  fs.cpSync(path.join(SANDBOX, "dist"), path.join(app, "dist"), { recursive: true });
  fs.symlinkSync(path.join(SANDBOX, "node_modules"), path.join(app, "node_modules"), process.platform === "win32" ? "junction" : "dir");
  const cli = path.join(app, "dist", "cli", "vb.js");
  fs.renameSync(cli, path.join(app, "dist", "cli", "vb-real.js"));
  fs.writeFileSync(
    cli,
    'const fs=require("fs");\n' +
      "const log=process.env.VB_SMOKE_EVENT_LOG;\n" +
      'if(log)fs.appendFileSync(log,"subprocess:cli:"+(process.argv[2]??"")+"\\n");\n' +
      'const real=require("./vb-real.js");\n' +
      "module.exports=real;\n" +
      "if(require.main===module){\n" +
      "  real.run(process.argv.slice(2)).then((c)=>process.exit(c)).catch((err)=>{\n" +
      "    console.error(`error: ${err instanceof Error ? err.message : String(err)}`);\n" +
      "    process.exit(real.exitCodeFor(err));\n" +
      "  });\n" +
      "}\n"
  );
  return { resources, events: path.join(SCRATCH, label, "events.log") };
}

function readEvents(pkg) {
  return fs.existsSync(pkg.events)
    ? fs.readFileSync(pkg.events, "utf8").split("\n").filter(Boolean)
    : [];
}

/** Run fn with console.log captured; never throws — the error comes back. */
async function withCapturedLogs(fn, onLine = () => {}) {
  const lines = [];
  const real = console.log;
  console.log = (...a) => {
    const line = a.join(" ");
    lines.push(line);
    onLine(line);
  };
  let error = null;
  try {
    await fn();
  } catch (err) {
    error = err;
  } finally {
    console.log = real;
  }
  return { lines, error };
}

(async () => {
  try {
    // ---- 1. delayed rejection gates subprocesses and PASS ----------------
    {
      const pkg = makePackage("reject");
      const fakeCheck = async (opts) => {
        assert(typeof opts.resourcesDir === "string" && opts.platform && opts.arch, "validator receives the smoke's target");
        fs.appendFileSync(pkg.events, "validator:start\n");
        await sleep(60); // rejection lands on a LATER tick: a sync caller would already have spawned
        fs.appendFileSync(pkg.events, "validator:reject\n");
        throw new Error("validator rejected (fixture)");
      };
      process.env.VB_SMOKE_EVENT_LOG = pkg.events;
      let result;
      try {
        result = await withCapturedLogs(() => runPackagedSmoke(pkg.resources, { checkPackagedApp: fakeCheck }));
      } finally {
        delete process.env.VB_SMOKE_EVENT_LOG;
      }
      assert(result.error instanceof Error && /validator rejected \(fixture\)/.test(result.error.message),
        `smoke must reject with the validator's error (got ${result.error})`);
      const events = readEvents(pkg);
      assert(events.includes("validator:reject"), "the validator ran");
      assert(!events.some((e) => e.startsWith("subprocess:")),
        `no subprocess may run once validation rejects: ${JSON.stringify(events)}`);
      assert(!result.lines.some((l) => l.includes("PASS")), `no PASS line on rejection: ${JSON.stringify(result.lines)}`);
      console.log("✓ delayed validator rejection aborts the smoke before any subprocess or PASS");
    }

    // ---- 2. delayed success still gates ordering (validator → subprocesses → PASS)
    {
      const pkg = makePackage("resolve");
      const fakeCheck = async () => {
        fs.appendFileSync(pkg.events, "validator:start\n");
        await sleep(60);
        fs.appendFileSync(pkg.events, "validator:done\n");
        return { ok: true };
      };
      process.env.VB_SMOKE_EVENT_LOG = pkg.events;
      let result;
      try {
        result = await withCapturedLogs(
          () => runPackagedSmoke(pkg.resources, { checkPackagedApp: fakeCheck }),
          (line) => {
            if (line.includes("packaged smoke PASS")) fs.appendFileSync(pkg.events, "output:PASS\n");
          }
        );
      } finally {
        delete process.env.VB_SMOKE_EVENT_LOG;
      }
      assert.strictEqual(result.error, null, `smoke must resolve on validation success: ${result.error}`);
      const events = readEvents(pkg);
      const doneIdx = events.indexOf("validator:done");
      const firstSub = events.findIndex((e) => e.startsWith("subprocess:"));
      assert(doneIdx >= 0 && firstSub > doneIdx,
        `subprocesses may only start after validation resolves: ${JSON.stringify(events)}`);
      // Resolution itself proves the worker-refusal and layout-probe steps
      // ran (the smoke asserts their contracts); the CLI markers prove the
      // help/ls subprocesses ran — and only after the validator resolved.
      for (const want of ["subprocess:cli:help", "subprocess:cli:ls"]) {
        assert(events.includes(want), `smoke subprocess missing: ${want} in ${JSON.stringify(events)}`);
      }
      assert(result.lines.some((l) => l.includes("packaged smoke PASS")), "PASS printed on success");
      assert.strictEqual(events[events.length - 1], "output:PASS", "PASS follows all recorded subprocesses");
      console.log("✓ delayed validation success gates subprocess ordering; PASS prints last");
    }

    // ---- 3. entrypoint handles rejection with the REAL validator ---------
    {
      // Fixture lacks qemu/, images/ and licenses/ → the real checkPackagedApp
      // rejects. The old sync entrypoint printed PASS and spawned stubs first.
      const pkg = makePackage("broken");
      const child = spawnSync(process.execPath, [path.join(__dirname, "packaged-smoke.js"), pkg.resources], {
        encoding: "utf8", timeout: 60000, windowsHide: true,
        env: { ...process.env, VB_SMOKE_EVENT_LOG: pkg.events },
      });
      assert.strictEqual(child.status, 1, `entrypoint must exit 1 on validator rejection: stdout=${child.stdout} stderr=${child.stderr}`);
      assert(/packaged smoke FAILED/.test(child.stderr), `FAILED line expected: ${child.stderr}`);
      assert(!/PASS/.test(child.stdout), `no PASS on rejection: ${child.stdout}`);
      const events = readEvents(pkg);
      assert(!events.some((e) => e.startsWith("subprocess:")),
        `entrypoint must not spawn subprocesses after rejection: ${JSON.stringify(events)}`);
      console.log("✓ packaged-smoke.js entrypoint turns a real validator rejection into FAILED + exit 1");
    }

    // ---- 4. relocated packaged CLI: makePathsFromArgv layout + precedence
    {
      requireBuiltTree();
      // A relocated ordinary-file package fixture: marker + a real copy of the
      // compiled tree + production deps, under a space-containing path. The
      // REAL (unwrapped) compiled CLI is probed here.
      const resources = path.join(SCRATCH, "Relocated App With Space", "Contents", "Resources");
      const app = path.join(resources, "app");
      fs.mkdirSync(app, { recursive: true });
      const pkgJson = JSON.parse(fs.readFileSync(path.join(SANDBOX, "package.json"), "utf8"));
      pkgJson.valenceboxRuntimeLayout = 1;
      fs.writeFileSync(path.join(app, "package.json"), JSON.stringify(pkgJson));
      fs.cpSync(path.join(SANDBOX, "dist"), path.join(app, "dist"), { recursive: true });
      fs.symlinkSync(path.join(SANDBOX, "node_modules"), path.join(app, "node_modules"), process.platform === "win32" ? "junction" : "dir");
      const cli = path.join(app, "dist", "cli", "vb.js");
      const probeSrc =
        "const { makePathsFromArgv } = require(process.argv[1]);" +
        "const p = makePathsFromArgv(JSON.parse(process.argv[2]));" +
        "console.log(JSON.stringify({ resourceRoot: p.resourceRoot, imagesRoot: p.imagesRoot }));";
      const probeEnv = { ...process.env, VALENCEBOX_STATE_DIR: path.join(SCRATCH, "probe-state"), VALENCEBOX_RUNTIME_DIR: path.join(SCRATCH, "probe-run") };
      delete probeEnv.VALENCEBOX_RESOURCES_ROOT;
      delete probeEnv.VALENCEBOX_IMAGES_ROOT;
      delete probeEnv.NODE_PATH;
      delete probeEnv.NODE_OPTIONS;
      const probeRun = (argv, extraEnv = {}) => {
        const r = spawnSync(process.execPath, ["-e", probeSrc, cli, JSON.stringify(argv)], {
          encoding: "utf8", timeout: 15000, windowsHide: true, env: { ...probeEnv, ...extraEnv },
        });
        assert.ifError(r.error);
        assert.strictEqual(r.status, 0, `layout probe failed: ${r.stderr}`);
        return JSON.parse(r.stdout);
      };
      const def = probeRun([]);
      assert.strictEqual(def.resourceRoot, resources, "relocated packaged CLI: default resourceRoot is the sibling Resources dir");
      assert.strictEqual(def.imagesRoot, path.join(resources, "images"), "relocated packaged CLI: default imagesRoot is <Resources>/images");
      const envRoots = { VALENCEBOX_RESOURCES_ROOT: path.join(SCRATCH, "env resources"), VALENCEBOX_IMAGES_ROOT: path.join(SCRATCH, "env images") };
      const fromEnv = probeRun([], envRoots);
      assert.strictEqual(fromEnv.resourceRoot, envRoots.VALENCEBOX_RESOURCES_ROOT, "env overrides the packaged default (resources)");
      assert.strictEqual(fromEnv.imagesRoot, envRoots.VALENCEBOX_IMAGES_ROOT, "env overrides the packaged default (images)");
      const flagResources = path.join(SCRATCH, "flag resources");
      const flagImages = path.join(SCRATCH, "flag images");
      const fromFlag = probeRun(["--resources-root", flagResources, "--images-root", flagImages], envRoots);
      assert.strictEqual(fromFlag.resourceRoot, flagResources, "flag overrides env (resources)");
      assert.strictEqual(fromFlag.imagesRoot, flagImages, "flag overrides env (images)");
      console.log("✓ relocated packaged CLI makePathsFromArgv: sibling defaults + flag > env > default");
    }

    console.log("ALL PACKAGED-SMOKE UNIT TESTS PASSED");
  } catch (err) {
    console.error(`packaged-smoke unit FAILED: ${err && err.stack ? err.stack : err}`);
    process.exitCode = 1;
  } finally {
    fs.rmSync(SCRATCH, { recursive: true, force: true });
  }
})();
