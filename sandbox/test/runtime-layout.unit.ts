// Runtime layout resolution tests (P0 local directory packaging).
// Covers: explicit metadata marker (valid / missing / unsupported fail-closed),
// packaged sibling layout vs dev defaults, relocated paths containing spaces,
// and the `vb` CLI precedence (flag > env > layout default) plus the packaged
// `vb ssh` credential refusal message.
import * as fs from "fs";
import * as os from "os";
import * as path from "path";
import {
  resolveRuntimeLayout,
  RuntimeLayoutError,
  RUNTIME_LAYOUT_MARKER,
  RUNTIME_LAYOUT_VERSION,
} from "../src/runtime-layout";
import { makePathsFromArgv, sshDebugKeyProblem } from "../src/cli/vb";

function assert(cond: boolean, msg: string): void {
  if (!cond) throw new Error(`ASSERTION FAILED: ${msg}`);
}

function assertEq(actual: unknown, expected: unknown, msg: string): void {
  if (actual !== expected) throw new Error(`ASSERTION FAILED: ${msg}\n  expected: ${String(expected)}\n  actual:   ${String(actual)}`);
}

function throwsWith(fn: () => unknown, ctor: Function, msg: string): void {
  try {
    fn();
  } catch (err) {
    assert(err instanceof ctor, `${msg} (threw ${err instanceof Error ? err.constructor.name : String(err)}, expected ${ctor.name})`);
    return;
  }
  throw new Error(`ASSERTION FAILED: ${msg} (did not throw)`);
}

const SCRATCH = fs.mkdtempSync(path.join(os.tmpdir(), "vb-layout-"));

function makePkg(dir: string, pkg: object | string): string {
  fs.mkdirSync(dir, { recursive: true });
  const body = typeof pkg === "string" ? pkg : JSON.stringify({ name: "valencebox", version: "0.1.0", ...pkg });
  fs.writeFileSync(path.join(dir, "package.json"), body);
  return dir;
}

try {
  // ---- dev default: package.json without the marker ----
  {
    const pkgRoot = makePkg(path.join(SCRATCH, "dev", "sandbox"), {});
    const l = resolveRuntimeLayout(pkgRoot);
    assertEq(l.packaged, false, "no marker → dev layout");
    assertEq(l.resourceRoot, path.join(pkgRoot, "resources"), "dev resourceRoot = <pkgRoot>/resources");
    assertEq(l.imagesRoot, path.join(pkgRoot, "images"), "dev imagesRoot = <pkgRoot>/images");
    console.log("✓ dev default: packageRoot/resources + packageRoot/images");
  }

  // ---- missing package.json → dev default (absence of marker is the dev signal) ----
  {
    const pkgRoot = path.join(SCRATCH, "no-pkg", "sandbox");
    fs.mkdirSync(pkgRoot, { recursive: true });
    const l = resolveRuntimeLayout(pkgRoot);
    assertEq(l.packaged, false, "missing package.json → dev layout");
    assertEq(l.resourceRoot, path.join(pkgRoot, "resources"), "missing package.json → dev resourceRoot");
    assertEq(l.imagesRoot, path.join(pkgRoot, "images"), "missing package.json → dev imagesRoot");
    console.log("✓ missing package.json → dev defaults");
  }

  // ---- valid marker → packaged sibling layout ----
  {
    const app = makePkg(path.join(SCRATCH, "pkg", "Contents", "Resources", "app"), { [RUNTIME_LAYOUT_MARKER]: RUNTIME_LAYOUT_VERSION });
    const l = resolveRuntimeLayout(app);
    assertEq(l.packaged, true, "marker 1 → packaged layout");
    assertEq(l.resourceRoot, path.resolve(app, ".."), "packaged resourceRoot = parent of package root");
    assertEq(l.imagesRoot, path.join(path.resolve(app, ".."), "images"), "packaged imagesRoot = <parent>/images");
    // qemu/<platform> must land under the resource root (Paths.qemuPlatformDir shape).
    assert(l.resourceRoot.endsWith("Resources"), "resourceRoot is the resources dir, not resources/app");
    console.log("✓ valid marker → resources/app with sibling qemu/images");
  }

  // ---- marker is explicit, NOT an existence heuristic ----
  {
    // A dev package root that happens to sit where the packaged layout would be
    // (sibling qemu/ and images/ exist) must STILL resolve to the dev layout.
    const resources = path.join(SCRATCH, "heuristic", "Resources");
    const app = makePkg(path.join(resources, "app"), {});
    fs.mkdirSync(path.join(resources, "qemu", process.platform), { recursive: true });
    fs.mkdirSync(path.join(resources, "images"), { recursive: true });
    const l = resolveRuntimeLayout(app);
    assertEq(l.packaged, false, "sibling dirs without marker must not imply packaged layout");
    assertEq(l.resourceRoot, path.join(app, "resources"), "no marker → dev resourceRoot even with sibling qemu/");
    console.log("✓ marker is explicit: existence of sibling dirs does not flip the layout");
  }

  // ---- unsupported marker values fail closed ----
  {
    const bad: unknown[] = [0, 2, "1", true, false, null, {}, [], -1, 1.5];
    for (const v of bad) {
      const app = makePkg(path.join(SCRATCH, "bad", encodeURIComponent(String(v)) || "null"), { [RUNTIME_LAYOUT_MARKER]: v });
      throwsWith(() => resolveRuntimeLayout(app), RuntimeLayoutError, `marker ${JSON.stringify(v)} must fail closed`);
    }
    console.log(`✓ unsupported marker values fail closed (${bad.length} variants)`);
  }

  // ---- unreadable package.json fails closed ----
  {
    const app = makePkg(path.join(SCRATCH, "broken", "app"), "{ not json");
    throwsWith(() => resolveRuntimeLayout(app), RuntimeLayoutError, "invalid JSON must fail closed");
    console.log("✓ unparsable package.json fails closed");
  }

  // ---- relocated paths containing spaces ----
  {
    const app = makePkg(path.join(SCRATCH, "Relocated App With Space", "Contents", "Resources", "app"), {
      [RUNTIME_LAYOUT_MARKER]: RUNTIME_LAYOUT_VERSION,
    });
    const l = resolveRuntimeLayout(app);
    assertEq(l.packaged, true, "spaces: packaged layout");
    assertEq(l.resourceRoot, path.resolve(app, ".."), "spaces: resourceRoot keeps the space-containing path");
    assertEq(l.imagesRoot, path.join(path.resolve(app, ".."), "images"), "spaces: imagesRoot keeps the space-containing path");
    assert(l.resourceRoot.includes("Relocated App With Space"), "spaces preserved verbatim");

    const dev = makePkg(path.join(SCRATCH, "Dev Root With Space", "sandbox"), {});
    const d = resolveRuntimeLayout(dev);
    assertEq(d.resourceRoot, path.join(dev, "resources"), "spaces: dev resourceRoot");
    assertEq(d.imagesRoot, path.join(dev, "images"), "spaces: dev imagesRoot");
    console.log("✓ relocated paths with spaces resolve verbatim (packaged + dev)");
  }

  // ---- CLI precedence: flag > env > layout default (dev checkout here) ----
  {
    const sandboxRoot = path.resolve(__dirname, ".."); // src/cli → sandbox/
    const saved = {
      res: process.env.VALENCEBOX_RESOURCES_ROOT,
      img: process.env.VALENCEBOX_IMAGES_ROOT,
      state: process.env.VALENCEBOX_STATE_DIR,
      run: process.env.VALENCEBOX_RUNTIME_DIR,
    };
    try {
      delete process.env.VALENCEBOX_RESOURCES_ROOT;
      delete process.env.VALENCEBOX_IMAGES_ROOT;
      const p0 = makePathsFromArgv([]);
      assertEq(p0.resourceRoot, path.join(sandboxRoot, "resources"), "default: dev resources root");
      assertEq(p0.imagesRoot, path.join(sandboxRoot, "images"), "default: dev images root");

      process.env.VALENCEBOX_RESOURCES_ROOT = path.join(SCRATCH, "env resources");
      process.env.VALENCEBOX_IMAGES_ROOT = path.join(SCRATCH, "env images");
      const p1 = makePathsFromArgv([]);
      assertEq(p1.resourceRoot, path.join(SCRATCH, "env resources"), "env overrides layout default");
      assertEq(p1.imagesRoot, path.join(SCRATCH, "env images"), "env overrides layout default (images)");

      const p2 = makePathsFromArgv(["--resources-root", path.join(SCRATCH, "flag resources"), "--images-root", path.join(SCRATCH, "flag images")]);
      assertEq(p2.resourceRoot, path.join(SCRATCH, "flag resources"), "flag overrides env");
      assertEq(p2.imagesRoot, path.join(SCRATCH, "flag images"), "flag overrides env (images)");

      // state/runtime roots are unchanged by the layout work.
      const p3 = makePathsFromArgv(["--state-dir", path.join(SCRATCH, "st"), "--runtime-dir", path.join(SCRATCH, "rt")]);
      assertEq(p3.stateRoot, path.join(SCRATCH, "st"), "--state-dir still honored");
      assertEq(p3.runtimeRoot, path.join(SCRATCH, "rt"), "--runtime-dir still honored");
      assert(p0.stateRoot.length > 0 && p0.runtimeRoot.length > 0, "state/runtime defaults still resolved");
    } finally {
      const restore = (k: string, v: string | undefined) => {
        if (v === undefined) delete process.env[k];
        else process.env[k] = v;
      };
      restore("VALENCEBOX_RESOURCES_ROOT", saved.res);
      restore("VALENCEBOX_IMAGES_ROOT", saved.img);
      restore("VALENCEBOX_STATE_DIR", saved.state);
      restore("VALENCEBOX_RUNTIME_DIR", saved.run);
    }
    console.log("✓ CLI precedence: flag > env > layout default; state/runtime roots unchanged");
  }

  // ---- vb ssh credential gate ----
  {
    const app = makePkg(path.join(SCRATCH, "ssh", "Resources", "app"), { [RUNTIME_LAYOUT_MARKER]: RUNTIME_LAYOUT_VERSION });
    const packaged = resolveRuntimeLayout(app);
    const devRoot = makePkg(path.join(SCRATCH, "ssh", "sandbox"), {});
    const dev = resolveRuntimeLayout(devRoot);
    const missing = path.join(app, "..", "images", "vm-debug"); // never packaged
    assert(!fs.existsSync(missing), "fixture: packaged key path absent");

    const pMsg = sshDebugKeyProblem(packaged, missing);
    assert(pMsg !== undefined, "packaged + missing key → problem message");
    assert(/not implemented/.test(pMsg!), "packaged message states release SSH provisioning is not implemented");
    assert(/vm-debug/.test(pMsg!) && /packaged/i.test(pMsg!), "packaged message names the key and the packaging rule");

    const dMsg = sshDebugKeyProblem(dev, path.join(devRoot, "images", "vm-debug"));
    assert(dMsg !== undefined, "dev + missing key → problem message");
    assert(/npm run images/.test(dMsg!), "dev message points at the image build");

    const keyFile = path.join(devRoot, "images", "vm-debug");
    fs.mkdirSync(path.dirname(keyFile), { recursive: true });
    fs.writeFileSync(keyFile, "private");
    assertEq(sshDebugKeyProblem(dev, keyFile), undefined, "present key → no problem (dev SSH behavior preserved)");
    // Helper-level only: this block checks sshDebugKeyProblem's messages. The
    // verb-level gate (status → key check → spawn) is test/ssh-refusal.unit.js.
    console.log("✓ sshDebugKeyProblem returns actionable packaged/dev refusals when the debug key is missing");
  }

  console.log("ALL RUNTIME-LAYOUT TESTS PASSED");
} finally {
  fs.rmSync(SCRATCH, { recursive: true, force: true });
}
