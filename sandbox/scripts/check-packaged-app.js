#!/usr/bin/env node
"use strict";
// P0-B output-side packaging validator: audits the resources directory of a
// built directory package (electron-builder `--dir` output) against the P0
// ordinary-file layout:
//
//   resources/
//     app/            package.json (valenceboxRuntimeLayout: 1), dist/, node_modules/
//     qemu/<platform>/  binaries, libraries, pc-bios, MANIFEST.json
//     images/         guest roots, kernels, initramfs, base manifests (exact allowlist)
//     licenses/       LICENSE + THIRD_PARTY_LICENSES.md
//
// The allowlist is explicit: anything not listed is rejected, so leaked dev
// artifacts (private debug SSH keys, developer config, workspace/rootfs/tmp
// files, ASAR archives) fail the check with a specific message. Electron's
// own boilerplate (*.lproj, *.icns) is tolerated at the top level.
//
// The production-dependency check is practical, not a resolver: every direct
// dependency in app/package.json must exist in app/node_modules and no
// devDependency may be present. It does NOT prove the live runtime works —
// `test:package:smoke` and the native acceptance gates in docs/packaging.md
// cover actual imports and lifecycle.
//
// QEMU/image integrity checks (manifest hashes, formats, arches) are shared
// with the input-side validator; re-signing binaries later (out of P0 scope)
// invalidates those hashes until the manifest is regenerated.
//
// Core Node APIs only. Throws on failure (test/packaged-smoke.js relies on
// checkPackagedApp() throwing when a package is broken).

const fs = require("fs");
const path = require("path");
const {
  resolveTargetPlan,
  checkQemuPlatformDir,
  checkGuestImages,
  checkCompiledDist,
  checkFile,
  parseJsonFile,
  statOrNull,
  readHead,
  formatFailure,
  parseTargetArgs,
  ProblemList,
} = require("./check-package-assets");

/** Top-level entries allowed AND required in the resources dir (exact names). */
const TOP_ALLOW = new Set([
  "app",
  "qemu",
  "images",
  "licenses",
  // electron-builder distribution boilerplate placed into mac
  // Contents/Resources (like the *.lproj/*.icns entries below); it is
  // Electron's own licenses, not a dev asset leak.
  "LICENSE.electron.txt",
  "LICENSES.chromium.html",
]);
/** Top-level Electron boilerplate tolerated if present but never required. */
const TOP_TOLERATE = new Set(["LICENSE.electron.txt", "LICENSES.chromium.html"]);
/** Top-level Electron boilerplate tolerated by suffix. */
const TOP_ALLOW_SUFFIX = [".lproj", ".icns"];
/** Entries allowed directly inside app/ (ordinary files only — no asar). */
const APP_ALLOW = new Set(["package.json", "dist", "node_modules"]);
/** Entries allowed inside qemu/<platform>/ beyond the checked set. */
const QEMU_PLATFORM_ALLOW_RE = /^(qemu-system-[^/]+|qemu-img)(\.exe)?$|^MANIFEST\.json$|^pc-bios$|^lib$|\.dll$/;
/** Exact allowlist for licenses/. */
const LICENSE_ALLOW = new Set(["LICENSE", "THIRD_PARTY_LICENSES.md"]);

/** Exact filenames that must never appear in a package (dev-only artifacts). */
const FORBIDDEN_EXACT = new Map([
  ["vm-debug", "private debug SSH key (release credentials are provisioned separately)"],
  ["vm-debug.pub", "debug SSH public key (never shipped to users)"],
  ["sandbox.config.json", "developer config (may contain host-specific egress policy/secrets)"],
  ["sandbox.config.jsonc", "developer config"],
  [".env", "developer environment file"],
  [".DS_Store", "macOS metadata file"],
  ["lost+found", "filesystem recovery directory"],
  ["tmp", "build temporary directory"],
  ["npm-debug.log", "npm debug log"],
]);

/** Pattern-based rejections: [regex, human reason]. */
const FORBIDDEN_PATTERNS = [
  [/^workspace(-[a-z0-9]+)?\.qcow2$/i, "prebuilt workspace disk (per-VM disks are created at runtime)"],
  [/^rootfs([-.].*)?\.(tar|tar\.[a-z0-9]+)$/i, "rootfs export (build intermediate)"],
  [/\.tmp$/i, "build intermediate"],
  [/\.asar$/i, "ASAR archive (P0 packages are ordinary files so system Node can read them)"],
  [/^id_(rsa|ecdsa|ed25519|dsa)$/i, "private key"],
  [/^\.env(\..+)?$/i, "developer environment file"],
  [/^npm-debug\.log/i, "npm debug log"],
];

const PRIVATE_KEY_RE = /-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----|OPENSSH PRIVATE KEY/;
const PRIVATE_KEY_SNIFF_MAX = 262144;

function forbiddenReason(name) {
  if (FORBIDDEN_EXACT.has(name)) return FORBIDDEN_EXACT.get(name);
  for (const [re, reason] of FORBIDDEN_PATTERNS) if (re.test(name)) return reason;
  return null;
}

/**
 * Reject forbidden artifacts in a packaged tree. Scoped walk: app/ (minus
 * node_modules internals), qemu/, images/, licenses/ and the resources
 * top level. node_modules is only checked at the direct-package level
 * (devDependency presence) to keep the check practical on real trees.
 * Small files additionally get a private-key content sniff.
 */
function checkForbiddenTree(problems, dir, { sniffContent = false, skipDirs = new Set() } = {}) {
  const walk = (current) => {
    let entries;
    try {
      entries = fs.readdirSync(current, { withFileTypes: true });
    } catch (err) {
      problems.error(`packaged app: cannot read directory ${current}: ${err.message}`);
      return;
    }
    for (const entry of entries) {
      const full = path.join(current, entry.name);
      if (entry.isDirectory() && skipDirs.has(entry.name)) continue;
      const reason = forbiddenReason(entry.name);
      if (reason) {
        problems.error(`packaged app: forbidden ${entry.name} must not be packaged (${reason}): ${full}`);
        continue;
      }
      if (entry.isSymbolicLink()) {
        problems.error(`packaged app: symlinks are not allowed in packages: ${full}`);
        continue;
      }
      if (entry.isDirectory()) {
        walk(full);
        continue;
      }
      if (entry.isFile() && sniffContent) {
        const st = statOrNull(full);
        if (st && st.size > 0 && st.size <= PRIVATE_KEY_SNIFF_MAX) {
          problems.count();
          const head = readHead(full, 4096).toString("latin1");
          if (PRIVATE_KEY_RE.test(head)) {
            problems.error(`packaged app: file contains a private key and must not be packaged: ${full}`);
          }
        }
      }
    }
  };
  walk(dir);
}

function checkPackagedTopLevel(problems, resourcesDir) {
  for (const entry of fs.readdirSync(resourcesDir, { withFileTypes: true })) {
    if (TOP_ALLOW.has(entry.name)) continue;
    if (TOP_TOLERATE.has(entry.name)) continue;
    if (entry.name.endsWith(".asar")) {
      problems.error(`packaged app: ${entry.name} found — ASAR must stay disabled (system Node reads app/ directly): ${path.join(resourcesDir, entry.name)}`);
      continue;
    }
    if (TOP_ALLOW_SUFFIX.some((suffix) => entry.name.endsWith(suffix))) continue;
    const reason = forbiddenReason(entry.name);
    if (reason) {
      problems.error(`packaged app: forbidden ${entry.name} must not be packaged (${reason}): ${path.join(resourcesDir, entry.name)}`);
      continue;
    }
    problems.error(`packaged app: unexpected top-level entry in resources dir (allowlist: app, qemu, images, licenses, *.lproj, *.icns): ${entry.name}`);
  }
}

function checkPackagedAppDir(problems, appDir) {
  // Explicit app/ allowlist: package.json + dist + node_modules, nothing else.
  const entries = fs.readdirSync(appDir);
  for (const entry of entries) {
    if (!APP_ALLOW.has(entry)) {
      const reason = forbiddenReason(entry);
      problems.error(
        `packaged app: unexpected entry in app/ (allowlist: package.json, dist, node_modules): ${entry}` +
          (reason ? ` — ${reason}` : "")
      );
    }
  }
  for (const required of APP_ALLOW) {
    if (!entries.includes(required)) problems.error(`packaged app: app/${required} is missing`);
  }

  // app/package.json: runtime-layout marker + entrypoints that must exist.
  const pkgPath = path.join(appDir, "package.json");
  problems.count();
  const pkg = statOrNull(pkgPath) ? parseJsonFile(problems, pkgPath, "packaged app") : null;
  if (pkg) {
    if (pkg.valenceboxRuntimeLayout !== 1) {
      problems.error(`packaged app: app/package.json must carry valenceboxRuntimeLayout: 1 (got ${JSON.stringify(pkg.valenceboxRuntimeLayout)})`);
    }
    if (typeof pkg.version !== "string" || pkg.version.length === 0 || pkg.version === "0.0.0") {
      problems.error(`packaged app: app/package.json version must be a real non-empty version (got ${JSON.stringify(pkg.version)})`);
    }
    if (pkg.name !== "valencebox") problems.warn(`packaged app: app/package.json name is "${pkg.name}" (expected "valencebox")`);
    const entrypoints = [];
    if (typeof pkg.main === "string") entrypoints.push(pkg.main);
    if (typeof pkg.bin === "string") entrypoints.push(pkg.bin);
    else if (pkg.bin && typeof pkg.bin === "object") entrypoints.push(...Object.values(pkg.bin));
    for (const rel of entrypoints) {
      if (!statOrNull(path.join(appDir, rel))) {
        problems.error(`packaged app: app/package.json entrypoint missing in package: ${rel}`);
      }
    }

    // Practical production-dependency check: every direct dependency present,
    // no devDependency shipped. Not a resolver — smoke/native gates cover
    // actual runtime imports.
    const nm = path.join(appDir, "node_modules");
    if (statOrNull(nm)?.isDirectory()) {
      for (const dep of Object.keys(pkg.dependencies ?? {})) {
        problems.count();
        if (!statOrNull(path.join(nm, dep))) {
          problems.error(`packaged app: production dependency "${dep}" is missing from app/node_modules`);
        }
      }
      for (const dep of Object.keys(pkg.devDependencies ?? {})) {
        if (statOrNull(path.join(nm, dep))) {
          problems.error(`packaged app: devDependency "${dep}" must not be packaged in app/node_modules`);
        }
      }
    } else if (entries.includes("node_modules")) {
      problems.error(`packaged app: app/node_modules is not a directory`);
    }
  }

  checkCompiledDist({ distDir: path.join(appDir, "dist"), problems, label: "packaged app" });
}

function checkPackagedQemu(problems, qemuDir, plan) {
  const entries = fs.readdirSync(qemuDir);
  for (const entry of entries) {
    if (entry !== plan.platform) {
      problems.error(`packaged app: qemu/ must contain only ${plan.platform}/ (found ${entry}) — cross-platform QEMU trees must not ship`);
    }
  }
  const platformDir = path.join(qemuDir, plan.platform);
  if (!statOrNull(platformDir)?.isDirectory()) {
    problems.error(`packaged app: missing ${platformDir}`);
    return;
  }
  for (const entry of fs.readdirSync(platformDir)) {
    if (!QEMU_PLATFORM_ALLOW_RE.test(entry)) {
      problems.error(`packaged app: unexpected entry in qemu/${plan.platform}/ (binaries, MANIFEST.json, pc-bios, lib, *.dll only): ${entry}`);
    }
  }
  return checkQemuPlatformDir({ dir: platformDir, plan, problems, label: "packaged app" });
}

function checkPackagedImages(problems, imagesDir, plan) {
  const allowed = new Set();
  for (const set of plan.guestSets) {
    allowed.add(`root${set.suffix}.qcow2`);
    allowed.add(`vmlinuz${set.suffix}.bin`);
    allowed.add(`initramfs${set.suffix}.bin`);
    allowed.add(`base-manifest${set.suffix}.json`);
  }
  for (const entry of fs.readdirSync(imagesDir)) {
    if (allowed.has(entry)) continue;
    const reason = forbiddenReason(entry);
    problems.error(
      `packaged app: images/${entry} is not in the exact guest-asset allowlist` +
        (reason ? ` (${reason})` : " (only root/vmlinuz/initramfs/base-manifest files may ship)") +
        `: ${path.join(imagesDir, entry)}`
    );
  }
  return checkGuestImages({ imagesDir, guestSets: plan.guestSets, problems, label: "packaged app" });
}

function checkPackagedLicenses(problems, licensesDir) {
  for (const entry of fs.readdirSync(licensesDir)) {
    if (!LICENSE_ALLOW.has(entry)) {
      problems.error(`packaged app: unexpected entry in licenses/ (allowlist: LICENSE, THIRD_PARTY_LICENSES.md): ${entry}`);
    }
  }
  for (const name of LICENSE_ALLOW) {
    checkFile(problems, path.join(licensesDir, name), "packaged app");
  }
}

/**
 * Validate a packaged app's resources directory. Throws an Error listing
 * every problem on failure; returns {ok, errors, warnings, checked, plan} on
 * success. `resourcesDir` is the actual resources dir (macOS:
 * <App>.app/Contents/Resources; Linux/Windows: <install>/resources).
 */
async function checkPackagedApp(opts = {}) {
  const resourcesDir = opts.resourcesDir ? path.resolve(opts.resourcesDir) : null;
  if (!resourcesDir) throw new Error("check-packaged-app: resourcesDir is required");
  const plan = resolveTargetPlan(opts.platform ?? process.platform, opts.arch ?? process.arch);
  const problems = new ProblemList();

  if (!statOrNull(resourcesDir)?.isDirectory()) {
    throw new Error(`check-packaged-app: resources dir does not exist: ${resourcesDir}`);
  }

  checkPackagedTopLevel(problems, resourcesDir);

  const dirs = {};
  for (const name of ["app", "qemu", "images", "licenses"]) {
    const dir = path.join(resourcesDir, name);
    if (statOrNull(dir)?.isDirectory()) dirs[name] = dir;
    else problems.error(`packaged app: missing required directory ${dir}`);
  }

  if (dirs.app) {
    checkForbiddenTree(problems, dirs.app, { sniffContent: true, skipDirs: new Set(["node_modules"]) });
    checkPackagedAppDir(problems, dirs.app);
  }
  if (dirs.qemu) {
    checkForbiddenTree(problems, dirs.qemu, { sniffContent: true });
    await checkPackagedQemu(problems, dirs.qemu, plan);
  }
  if (dirs.images) {
    checkForbiddenTree(problems, dirs.images, { sniffContent: true });
    await checkPackagedImages(problems, dirs.images, plan);
  }
  if (dirs.licenses) {
    checkForbiddenTree(problems, dirs.licenses, { sniffContent: true });
    checkPackagedLicenses(problems, dirs.licenses);
  }

  if (problems.errors.length > 0) {
    throw new Error(formatFailure(`check-packaged-app (${plan.platform}/${plan.arch}) on ${resourcesDir}`, problems));
  }
  return { ok: true, errors: [], warnings: problems.warnings, checked: problems.checked, plan };
}

async function main(argv) {
  const args = parseTargetArgs(argv);
  if (args.positional.length !== 1) {
    throw new Error("usage: node scripts/check-packaged-app.js <resources-dir> [--platform <p>] [--arch <a>]");
  }
  const result = await checkPackagedApp({
    resourcesDir: args.positional[0],
    platform: args.platform ?? process.platform,
    arch: args.arch ?? process.arch,
  });
  const warn = result.warnings.length > 0 ? `, ${result.warnings.length} warning(s)` : "";
  console.log(
    `check-packaged-app OK — target ${result.plan.platform}/${result.plan.arch}, ` +
      `${result.checked} checks${warn} — ${path.resolve(args.positional[0])}`
  );
  console.log("Note: layout/consistency only — live UI/VM lifecycle and OS signing gates remain separate (docs/packaging.md).");
  for (const w of result.warnings) console.log(`  warning: ${w}`);
}

if (require.main === module) {
  main(process.argv.slice(2)).catch((err) => {
    console.error(err.message);
    process.exitCode = 1;
  });
}

module.exports = {
  checkPackagedApp,
  forbiddenReason,
  TOP_ALLOW,
  APP_ALLOW,
  LICENSE_ALLOW,
};
