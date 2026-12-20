"use strict";

// electron-builder config — P0 local directory packaging (design: docs/packaging.md).
//
// Produces a native, relocatable UNPACKED DIRECTORY (never an installer, never
// a published artifact): ordinary files only (`asar: false`) so the detached
// worker can run under system Node 24 out of `resources/app/` with the shared
// production dependency tree. The packaged `package.json` carries
// `valenceboxRuntimeLayout: 1` (extraMetadata below) — the ONLY signal
// `src/runtime-layout.ts` uses to place QEMU/images as siblings of the app
// package under the platform resources dir:
//
//   <resources>/app/{package.json,dist,node_modules}
//   <resources>/qemu/<platform>/     (binaries, pc-bios, MANIFEST.json)
//   <resources>/images/              (guest roots, kernels, initramfs, manifests)
//   <resources>/licenses/            (project LICENSE + third-party notices)
//
// Fail-closed rules enforced here (see docs/packaging.md acceptance gates):
// - Native builds only: the target platform must equal the build host and the
//   arch must be a P0 target (macOS arm64, Linux x64, Windows x64). Cross-host
//   and unsupported combos are rejected before anything is copied.
// - Every staged input (QEMU tree, guest images, licenses, compiled dist) must
//   exist before packing; packaging never downloads or falls back to system
//   QEMU (AGENTS.md: bundle, don't assume).
// - Guest files are individually allowlisted: workspace disks, vm-debug SSH
//   keys, rootfs exports and developer configs can never enter the package by
//   construction, not just by exclusion rules.
// - The P0-B validators (`scripts/check-package-assets.js`,
//   `scripts/check-packaged-app.js`) gate input and output; a missing validator
//   aborts the build rather than silently skipping the gate. Coordination is
//   ONLY through their returned reports/throws — this file never reaches into
//   their internals.
// - No paid signing or release CI: macOS is ad-hoc signed (`identity: "-"`)
//   and explicitly not notarized; Windows is unsigned (the SAC blocker,
//   spike F9, is NOT closed by this config); `publish: null` plus the
//   `--publish never` CLI flag keep every publishing path off.

const fs = require("fs");
const path = require("path");
const { Arch } = require("electron-builder");

const SANDBOX_ROOT = __dirname;
const REPO_ROOT = path.join(SANDBOX_ROOT, "..");

/** P0 native targets: platform -> allowed build archs. Anything else is rejected. */
const SUPPORTED_TARGETS = {
  darwin: ["arm64"],
  linux: ["x64"],
  win32: ["x64"],
};

/**
 * Guest image allowlist per platform. macOS ships BOTH guest sets (aarch64
 * default + x86-64 assets); Linux/Windows ship the x86-64 set only. This is a
 * per-file allowlist: `workspace*.qcow2` (per-VM disks are created at runtime),
 * `vm-debug*` SSH keys, `rootfs*.tar` exports and any config/secret file are
 * structurally unable to be packaged. The self-check below makes that intent
 * executable if anyone edits this list.
 */
function guestImagesFor(platform) {
  const images = ["root.qcow2", "vmlinuz.bin", "initramfs.bin", "base-manifest.json"];
  if (platform === "darwin") {
    images.push("root-arm64.qcow2", "vmlinuz-arm64.bin", "initramfs-arm64.bin", "base-manifest-arm64.json");
  }
  for (const img of images) {
    if (/workspace|vm-debug|rootfs|config|secret/i.test(img)) {
      throw new Error(`electron-builder.config.js: guest allowlist must never contain ${img}`);
    }
  }
  return images;
}

/** Staged QEMU inputs per platform, mirroring `core/paths.ts` resolvers. */
function qemuAssetsFor(platform) {
  const exe = platform === "win32" ? ".exe" : "";
  const binaries = [`qemu-system-x86_64${exe}`, `qemu-img${exe}`];
  if (platform === "darwin") binaries.push(`qemu-system-aarch64${exe}`);
  return { binaries, files: ["MANIFEST.json"], dirs: ["pc-bios"] };
}

/** Compiled app entry points that must exist (npm run build output). */
const DIST_ENTRY_POINTS = [
  "dist/main/main.js",
  "dist/cli/vb.js",
  "dist/core/worker-main.js",
  "dist/renderer/index.html",
];

function archName(arch) {
  return arch == null ? "unknown" : Arch[arch] ?? `arch:${arch}`;
}

function validateTargetHost(platform, arch) {
  const allowed = SUPPORTED_TARGETS[platform];
  if (!allowed) {
    throw new Error(
      `electron-builder.config.js: target platform "${platform}" is not a P0 target ` +
        `(supported: ${Object.keys(SUPPORTED_TARGETS).join(", ")}).`
    );
  }
  if (platform !== process.platform) {
    throw new Error(
      `electron-builder.config.js: cross-platform packaging is not supported (target ${platform}, ` +
        `build host ${process.platform}). QEMU and guest assets are staged per-host; build natively.`
    );
  }
  if (!allowed.includes(arch)) {
    throw new Error(
      `electron-builder.config.js: target arch "${arch}" is not a P0 target for ${platform} ` +
        `(allowed: ${allowed.join(", ")}).`
    );
  }
}

/** Collects every missing staged input so one run reports the full picture. */
function missingStagedAssets(platform) {
  const missing = [];
  const qemu = qemuAssetsFor(platform);
  const qemuDir = path.join(SANDBOX_ROOT, "resources", "qemu", platform);
  for (const bin of qemu.binaries) {
    // win32 candidates mirror paths.ts: the .exe name, bare name as fallback.
    const candidates = platform === "win32" ? [`${bin}`, bin.replace(/\.exe$/, "")] : [bin];
    if (!candidates.some((c) => fs.existsSync(path.join(qemuDir, c)))) {
      missing.push(path.join(qemuDir, bin));
    }
  }
  for (const f of qemu.files) {
    if (!fs.existsSync(path.join(qemuDir, f))) missing.push(path.join(qemuDir, f));
  }
  for (const d of qemu.dirs) {
    if (!fs.existsSync(path.join(qemuDir, d))) missing.push(path.join(qemuDir, d));
  }
  for (const img of guestImagesFor(platform)) {
    const p = path.join(SANDBOX_ROOT, "images", img);
    if (!fs.existsSync(p)) missing.push(p);
  }
  for (const rel of DIST_ENTRY_POINTS) {
    const p = path.join(SANDBOX_ROOT, rel);
    if (!fs.existsSync(p)) missing.push(p);
  }
  for (const lic of [path.join(REPO_ROOT, "LICENSE"), path.join(SANDBOX_ROOT, "THIRD_PARTY_LICENSES.md")]) {
    if (!fs.existsSync(lic)) missing.push(lic);
  }
  return missing;
}

function loadValidator(modulePath, exportName) {
  let mod;
  try {
    mod = require(modulePath);
  } catch (err) {
    if (err && err.code === "MODULE_NOT_FOUND" && String(err.message).includes(modulePath)) {
      throw new Error(
        `electron-builder.config.js: P0 packaging validator ${modulePath} is missing ` +
          `(required export: ${exportName}). Packaging is fail-closed without it — restore it ` +
          `(see docs/packaging.md); do not package without the input/output gates.`
      );
    }
    throw err;
  }
  if (typeof mod[exportName] !== "function") {
    throw new Error(`electron-builder.config.js: ${modulePath} must export ${exportName}()`);
  }
  return mod;
}

function formatIssue(issue) {
  if (typeof issue === "string") return issue;
  if (issue && typeof issue === "object") return issue.message || JSON.stringify(issue);
  return String(issue);
}

/**
 * Accepts whatever a validator returns: a validator may signal failure by
 * throwing (propagated by the caller) or by returning a report. A report is an
 * object with optional `ok`, `errors[]`, `warnings[]`; a void return means the
 * validator asserted its way to success.
 */
function applyReport(name, report) {
  if (report == null || typeof report !== "object") return;
  for (const w of Array.isArray(report.warnings) ? report.warnings : []) {
    console.warn(`[electron-builder] ${name} warning: ${formatIssue(w)}`);
  }
  const errors = Array.isArray(report.errors) ? report.errors : [];
  if (report.ok === false || errors.length > 0) {
    const detail = errors.length ? errors.map(formatIssue).join("\n  - ") : report.message || "validator returned ok:false without details";
    throw new Error(`electron-builder.config.js: ${name} rejected the package:\n  - ${detail}`);
  }
}

async function beforePack(context) {
  const platform = context.electronPlatformName;
  const arch = archName(context.arch);
  validateTargetHost(platform, arch);
  const missing = missingStagedAssets(platform);
  if (missing.length > 0) {
    throw new Error(
      `electron-builder.config.js: refusing to package — staged inputs are missing:\n` +
        missing.map((m) => `  - ${m}`).join("\n") +
        `\nStage QEMU first (scripts/build-qemu.sh, or scripts/build-qemu.ps1 on Windows) and the ` +
        `guest images (npm run images:all on macOS, npm run images elsewhere), then npm run build. ` +
        `Packaging never downloads assets and never falls back to a system QEMU.`
    );
  }
  const { checkPackageAssets } = loadValidator("./scripts/check-package-assets", "checkPackageAssets");
  applyReport("checkPackageAssets", await checkPackageAssets({ sandboxRoot: SANDBOX_ROOT, platform, arch }));
}

function resolveResourcesDir(context) {
  const { packager, appOutDir, electronPlatformName } = context;
  if (packager && typeof packager.getResourcesDir === "function") {
    return packager.getResourcesDir(appOutDir);
  }
  if (electronPlatformName === "darwin" || electronPlatformName === "mas") {
    const bundle = fs.readdirSync(appOutDir).find((n) => n.endsWith(".app"));
    if (!bundle) throw new Error(`electron-builder.config.js: afterPack found no .app bundle in ${appOutDir}`);
    return path.join(appOutDir, bundle, "Contents", "Resources");
  }
  return path.join(appOutDir, "resources");
}

async function afterPack(context) {
  const platform = context.electronPlatformName;
  const arch = archName(context.arch);
  const resourcesDir = resolveResourcesDir(context);
  const { checkPackagedApp } = loadValidator("./scripts/check-packaged-app", "checkPackagedApp");
  applyReport("checkPackagedApp", await checkPackagedApp({ resourcesDir, platform, arch }));
}

/**
 * extraResources are resolved at config-load time. That is safe because only
 * native builds are allowed: beforePack rejects any target whose platform
 * differs from the host before a single file is copied, so `process.platform`
 * here always matches the packed platform.
 */
function buildExtraResources() {
  const platform = process.platform;
  const entries = [{ from: `resources/qemu/${platform}`, to: `qemu/${platform}` }];
  for (const img of guestImagesFor(platform)) {
    entries.push({ from: `images/${img}`, to: `images/${img}` });
  }
  entries.push({ from: "../LICENSE", to: "licenses/LICENSE" });
  entries.push({ from: "THIRD_PARTY_LICENSES.md", to: "licenses/THIRD_PARTY_LICENSES.md" });
  return entries;
}

module.exports = {
  // Matches docs/packaging.md (`ValenceBox.app`); package.json `name` stays the npm identity.
  productName: "ValenceBox",
  directories: { output: "release" },

  // Ordinary files, no asar: system Node reads worker JS + node_modules directly.
  asar: false,
  // Keep native deps built for the shared tree; no bundled Node, no Electron run-as-node,
  // no Electron-ABI rebuild (workers run under the external system Node 24).
  npmRebuild: false,

  // Nothing is published from this config; the CLI also passes --publish never.
  publish: null,
  // Signing is best-effort/local only — never fail-closed demanding a certificate.
  forceCodeSigning: false,

  // The runtime layout marker src/runtime-layout.ts requires (fail-closed there).
  extraMetadata: { valenceboxRuntimeLayout: 1 },

  // Allowlist: compiled output + renderer assets only; production dependencies
  // and package.json metadata are added by electron-builder itself.
  files: ["dist/**/*.js", "dist/renderer/**/*.html", "dist/renderer/**/*.css", "package.json"],

  extraResources: buildExtraResources(),

  beforePack,
  afterPack,

  mac: {
    target: [{ target: "dir", arch: ["arm64"] }],
    // Ad-hoc local preview only: NOT notarized, NOT Gatekeeper-approved, and
    // no signing is claimed to be verified. hardenedRuntime stays off because
    // ad-hoc signing + library validation rejects the pre-signed Electron
    // frameworks (electron-builder 26 docs). signIgnore keeps the staged QEMU
    // binaries' own ad-hoc signature and HVF entitlement (staged by
    // scripts/build-qemu.sh with resources/qemu/hvf-entitlement.plist) intact
    // instead of re-signing them with default entitlements.
    identity: "-",
    notarize: false,
    hardenedRuntime: false,
    gatekeeperAssess: false,
    // app-builder-lib (MacTargetHelper.buildSignOptions) compiles each entry
    // with `new RegExp(...)` — case-sensitive — and tests it against each
    // file's FULL path in the bundle, where the resources dir is
    // "Contents/Resources" with a capital R. A lowercase "resources" pattern
    // never matches and would silently re-sign the staged QEMU binaries.
    signIgnore: ["[\\/]Contents[\\/]Resources[\\/]qemu[\\/]"],
  },
  linux: {
    target: [{ target: "dir", arch: ["x64"] }],
  },
  win: {
    target: [{ target: "dir", arch: ["x64"] }],
    // Unsigned P0 preview: skip Authenticode entirely (icon/metadata editing
    // still applies). The Windows Smart App Control blocker (spike F9) is
    // explicitly NOT addressed by directory packaging.
    signExecutable: false,
  },
};
