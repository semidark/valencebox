#!/usr/bin/env node
"use strict";
// P0-B input-side packaging validator: checks that everything `package:dir`
// needs is staged, complete and self-consistent BEFORE electron-builder runs.
//
// Covers (fail-closed; all errors are collected so one run reports everything):
//   - compiled output: main, preload, core worker, `vb` CLI, renderer JS +
//     HTML + vendored xterm assets; every src/*.ts has a dist/*.js (dev tree)
//   - staged QEMU per target platform: required qemu-system-* targets,
//     qemu-img, pc-bios firmware, MANIFEST.json whose hashes match the staged
//     bytes, executable format / host-arch sanity
//   - guest images per required guest arch: root.qcow2 / vmlinuz / initramfs
//     + base-manifest.json whose hashes match the actual bytes
//
// Target matrix (P0): darwin/arm64 needs BOTH guest arch sets and BOTH QEMU
// system targets (all host executables arm64); linux/x64 and win32/x64 need
// the x86-64 set only. Anything else is rejected as unsupported.
//
// Hash checks prove byte-consistency between manifest and staged files, not
// trustworthy provenance. Re-signing binaries after packaging (paid signing,
// notarization — out of P0 scope) changes the bytes and invalidates
// MANIFEST.json hashes; a future signing step must regenerate the manifest.
//
// Core Node APIs only (fs/path/crypto). `check-packaged-app.js` reuses these
// helpers for the output side.

const fs = require("fs");
const path = require("path");
const crypto = require("crypto");
const zlib = require("zlib");

const HEX64 = /^[0-9a-fA-F]{64}$/;

/** Firmware blobs every P0 target stages (x86 machines are always available). */
const REQUIRED_FIRMWARE = [
  "bios-256k.bin",
  "bios-microvm.bin",
  "vgabios-stdvga.bin",
  "linuxboot_dma.bin",
  "efi-virtio.rom",
  "kvmvapic.bin",
];

/** Collected validation findings. Errors fail the run; warnings do not. */
class ProblemList {
  constructor() {
    this.errors = [];
    this.warnings = [];
    this.checked = 0;
  }
  error(msg) {
    this.errors.push(msg);
  }
  warn(msg) {
    this.warnings.push(msg);
  }
  /** File counted as inspected (for the CLI summary line). */
  count() {
    this.checked += 1;
  }
}

function normalizePlatform(p) {
  switch (String(p)) {
    case "darwin":
    case "macos":
    case "osx":
      return "darwin";
    case "linux":
      return "linux";
    case "win32":
    case "windows":
    case "win":
      return "win32";
    default:
      throw new Error(`unknown platform "${p}" (expected darwin, linux or win32)`);
  }
}

function normalizeArch(a) {
  switch (String(a)) {
    case "x64":
    case "x86_64":
    case "amd64":
      return "x86_64";
    case "arm64":
    case "aarch64":
      return "aarch64";
    default:
      throw new Error(`unknown arch "${a}" (expected x64/x86_64 or arm64/aarch64)`);
  }
}

const GUEST_X86 = { label: "x86-64", suffix: "", manifestArch: "x86_64" };
const GUEST_ARM = { label: "aarch64", suffix: "-arm64", manifestArch: "aarch64" };

/**
 * Resolve the P0 target plan. Throws for combinations P0 does not ship.
 * `platform`/`arch` accept Node-style ("darwin"/"arm64") and wire-style names.
 */
function resolveTargetPlan(platform, arch) {
  const p = normalizePlatform(platform);
  const a = normalizeArch(arch);
  const base = { platform: p, arch: a, exeSuffix: p === "win32" ? ".exe" : "" };
  if (p === "darwin" && a === "aarch64") {
    // Apple Silicon package: aarch64 guests (HVF) with the x86-64 asset set
    // retained, and both QEMU system targets, all built for the arm64 host.
    return { ...base, hostExecArch: "aarch64", qemuTargets: ["x86_64", "aarch64"], guestSets: [GUEST_X86, GUEST_ARM] };
  }
  if ((p === "linux" || p === "win32") && a === "x86_64") {
    return { ...base, hostExecArch: "x86_64", qemuTargets: ["x86_64"], guestSets: [GUEST_X86] };
  }
  throw new Error(
    `unsupported P0 packaging target ${p}/${a} — P0 ships darwin/arm64, linux/x64 and win32/x64 only`
  );
}

/** Streaming sha256 (guest roots are multi-GB sparse files; never buffer). */
function sha256File(file) {
  return new Promise((resolve, reject) => {
    const hash = crypto.createHash("sha256");
    const stream = fs.createReadStream(file);
    stream.on("error", reject);
    stream.on("data", (chunk) => hash.update(chunk));
    stream.on("end", () => resolve(hash.digest("hex")));
  });
}

function readHead(file, bytes) {
  const buf = Buffer.alloc(bytes);
  let fd;
  try {
    fd = fs.openSync(file, "r");
    const n = fs.readSync(fd, buf, 0, bytes, 0);
    return buf.subarray(0, n);
  } finally {
    if (fd !== undefined) fs.closeSync(fd);
  }
}

function machoArchLabel(cpuType) {
  const base = cpuType & 0x00ffffff;
  const is64 = (cpuType & 0x01000000) !== 0;
  if (base === 7) return is64 ? "x86_64" : "i386";
  if (base === 12) return is64 ? "aarch64" : "arm";
  return `macho-cputype-0x${(cpuType >>> 0).toString(16)}`;
}

/**
 * Parse enough of the executable header to report {format, archs[]}.
 * Recognizes ELF (incl. e_machine), Mach-O thin + fat (incl. cputype) and
 * PE/COFF (incl. machine). Unknown formats return format "unknown".
 */
function inspectExecutable(file) {
  const buf = readHead(file, 4096);
  if (buf.length >= 20 && buf[0] === 0x7f && buf[1] === 0x45 && buf[2] === 0x4c && buf[3] === 0x46) {
    const le = buf[5] === 1;
    const machine = le ? buf.readUInt16LE(18) : buf.readUInt16BE(18);
    const arch = { 0x3e: "x86_64", 0xb7: "aarch64", 0x28: "arm", 0x03: "i386" }[machine] || `elf-machine-0x${machine.toString(16)}`;
    return { format: "elf", archs: [arch] };
  }
  if (buf.length >= 8) {
    const magic = buf.readUInt32BE(0);
    if (magic === 0xfeedfacf || magic === 0xfeedface) {
      // Byte-swapped magic ⇒ big-endian file.
      return { format: "macho", archs: [machoArchLabel(buf.readUInt32BE(4))] };
    }
    if (magic === 0xcffaedfe || magic === 0xcefaedfe) {
      // Native magic bytes ⇒ little-endian file.
      return { format: "macho", archs: [machoArchLabel(buf.readUInt32LE(4))] };
    }
    if (magic === 0xcafebabe || magic === 0xcafebabf || magic === 0xbebafeca || magic === 0xbfbafeca) {
      // FAT_MAGIC (0xcafebabe, 32-bit) / FAT_MAGIC_64 (0xcafebabf) are
      // big-endian; the FAT_CIGAM byteswapped variants (0xbebafeca /
      // 0xbfbafeca) are little-endian. All slice fields share the header's
      // byte order. (0xcafebfac is NOT a real magic — do not accept it.)
      const bigEndian = magic === 0xcafebabe || magic === 0xcafebabf;
      const entrySize = magic === 0xcafebabe || magic === 0xbebafeca ? 20 : 32;
      const count = bigEndian ? buf.readUInt32BE(4) : buf.readUInt32LE(4);
      const readArch = bigEndian ? (off) => buf.readUInt32BE(off) : (off) => buf.readUInt32LE(off);
      const archs = [];
      for (let i = 0; i < count && 8 + (i + 1) * entrySize <= buf.length; i++) {
        archs.push(machoArchLabel(readArch(8 + i * entrySize)));
      }
      return { format: "macho-fat", archs };
    }
  }
  if (buf.length >= 0x40 && buf[0] === 0x4d && buf[1] === 0x5a) {
    const peOff = buf.readUInt32LE(0x3c);
    if (peOff + 6 <= buf.length && buf.toString("ascii", peOff, peOff + 4) === "PE\0\0") {
      const machine = buf.readUInt16LE(peOff + 4);
      const arch = { 0x8664: "x86_64", 0xaa64: "aarch64", 0x14c: "i386" }[machine] || `pe-machine-0x${machine.toString(16)}`;
      return { format: "pe", archs: [arch] };
    }
    return { format: "unknown", archs: [] };
  }
  return { format: "unknown", archs: [] };
}

function expectedExecFormats(platform) {
  return platform === "darwin" ? ["macho", "macho-fat"] : platform === "linux" ? ["elf"] : ["pe"];
}

function statOrNull(p) {
  try {
    return fs.statSync(p);
  } catch {
    return null;
  }
}

/** Existence + non-empty + (non-win32) executable-bit check for one file. */
function checkFile(problems, file, label, { executable = false } = {}) {
  problems.count();
  const st = statOrNull(file);
  if (!st) {
    problems.error(`${label}: missing ${file}`);
    return null;
  }
  if (!st.isFile()) {
    problems.error(`${label}: not a regular file: ${file}`);
    return null;
  }
  if (st.size === 0) {
    problems.error(`${label}: empty file: ${file}`);
    return null;
  }
  if (executable && process.platform !== "win32" && (st.mode & 0o111) === 0) {
    problems.error(`${label}: not executable (chmod +x): ${file}`);
  }
  return st;
}

function parseJsonFile(problems, file, label) {
  let raw;
  try {
    raw = fs.readFileSync(file, "utf8");
  } catch (err) {
    problems.error(`${label}: cannot read ${file}: ${err.message}`);
    return null;
  }
  try {
    return JSON.parse(raw.replace(/^\uFEFF/, ""));
  } catch (err) {
    problems.error(`${label}: ${file} is not valid JSON: ${err.message}`);
    return null;
  }
}

/**
 * Validate a staged/packaged `qemu/<platform>/` directory against the plan:
 * required system targets + qemu-img present, executable, correct binary
 * format and host architecture; MANIFEST.json hashes match the actual bytes
 * both ways (manifest→disk and disk→manifest); pc-bios firmware set complete.
 */
async function checkQemuPlatformDir({ dir, plan, problems, label }) {
  const exe = plan.exeSuffix;
  // `qemu-system-<target>` names the GUEST target; every staged executable is
  // a HOST binary built for plan.hostExecArch (darwin/arm64 ships an arm64
  // qemu-system-x86_64), so the arch check must use hostExecArch throughout.
  const required = [
    ...plan.qemuTargets.map((t) => ({ name: `qemu-system-${t}${exe}`, arch: plan.hostExecArch })),
    { name: `qemu-img${exe}`, arch: plan.hostExecArch },
  ];
  const formats = expectedExecFormats(plan.platform);

  // ---- MANIFEST.json (schema: scripts/build-qemu.sh emit_manifest) ----
  const manifestPath = path.join(dir, "MANIFEST.json");
  problems.count();
  const manifest = statOrNull(manifestPath) ? parseJsonFile(problems, manifestPath, label) : null;
  if (!statOrNull(manifestPath)) {
    problems.error(`${label}: missing ${manifestPath} (built by scripts/build-qemu.{sh,ps1})`);
  } else if (manifest) {
    if (typeof manifest.qemuVersion !== "string" || manifest.qemuVersion.length === 0) {
      problems.error(`${label}: MANIFEST.json qemuVersion must be a non-empty string`);
    }
    if (typeof manifest.tarballSha256 !== "string" || !HEX64.test(manifest.tarballSha256)) {
      problems.error(`${label}: MANIFEST.json tarballSha256 must be a 64-char hex sha256`);
    }
    if (typeof manifest.targetList !== "string" || manifest.targetList.length === 0) {
      problems.error(`${label}: MANIFEST.json targetList must be a non-empty string`);
    }
    if (typeof manifest.builtAt !== "string" || manifest.builtAt.length === 0) {
      problems.error(`${label}: MANIFEST.json builtAt must be a non-empty string`);
    }
    if (!manifest.binaries || typeof manifest.binaries !== "object" || Array.isArray(manifest.binaries)) {
      problems.error(`${label}: MANIFEST.json binaries must be an object of name → sha256`);
    }
  }
  const manifestBinaries =
    manifest && manifest.binaries && typeof manifest.binaries === "object" && !Array.isArray(manifest.binaries)
      ? manifest.binaries
      : {};

  // ---- required binaries: existence, exec bit, manifest hash, format/arch ----
  const stagedNames = new Set();
  for (const { name, arch } of required) {
    const file = path.join(dir, name);
    const st = checkFile(problems, file, label, { executable: plan.platform !== "win32" });
    if (!st) continue;
    stagedNames.add(name);
    const expected = manifestBinaries[name];
    if (expected === undefined) {
      problems.error(`${label}: ${name} is not listed in MANIFEST.json binaries (stale or unhashed binary)`);
    } else if (!HEX64.test(String(expected))) {
      problems.error(`${label}: MANIFEST.json hash for ${name} is not a 64-char hex sha256`);
    } else {
      const actual = await sha256File(file);
      if (actual !== String(expected).toLowerCase()) {
        problems.error(`${label}: sha256 mismatch for ${name}\n  manifest: ${String(expected).toLowerCase()}\n  actual:   ${actual}`);
      }
    }
    const info = inspectExecutable(file);
    if (!formats.includes(info.format)) {
      problems.error(`${label}: ${name} is ${info.format}, expected ${formats.join(" or ")} for platform ${plan.platform}`);
    } else if (!info.archs.includes(arch)) {
      problems.error(`${label}: ${name} has architecture ${info.archs.join("/")}, expected ${arch}`);
    }
  }

  // ---- disk → manifest: no unhashed qemu binaries staged alongside ----
  if (fs.existsSync(dir)) {
    for (const entry of fs.readdirSync(dir)) {
      if (!/^(qemu-system-[^/]+|qemu-img)(\.exe)?$/.test(entry)) continue;
      if (!statOrNull(path.join(dir, entry))?.isFile()) continue;
      if (!manifestBinaries[entry]) {
        problems.error(`${label}: ${entry} on disk is not covered by MANIFEST.json binaries`);
      }
    }
  }

  // ---- manifest → disk: every listed binary must exist (hash checked above only for required) ----
  for (const [name, hash] of Object.entries(manifestBinaries)) {
    if (stagedNames.has(name)) continue;
    const st = checkFile(problems, path.join(dir, name), label);
    if (st && HEX64.test(String(hash))) {
      const actual = await sha256File(path.join(dir, name));
      if (actual !== String(hash).toLowerCase()) {
        problems.error(`${label}: sha256 mismatch for ${name}\n  manifest: ${String(hash).toLowerCase()}\n  actual:   ${actual}`);
      }
    }
  }

  // ---- targetList consistency: every staged system target was really built ----
  if (typeof manifest?.targetList === "string" && manifest.targetList.length > 0) {
    const targets = manifest.targetList.split(",").map((t) => t.trim());
    for (const t of plan.qemuTargets) {
      if (stagedNames.has(`qemu-system-${t}${exe}`) && !targets.includes(`${t}-softmmu`)) {
        problems.error(`${label}: MANIFEST.json targetList "${manifest.targetList}" lacks ${t}-softmmu although qemu-system-${t}${exe} is staged`);
      }
    }
  }

  // ---- pc-bios firmware ----
  const biosDir = path.join(dir, "pc-bios");
  if (!statOrNull(biosDir)?.isDirectory()) {
    problems.error(`${label}: missing firmware directory ${biosDir}`);
  } else {
    for (const fw of REQUIRED_FIRMWARE) {
      checkFile(problems, path.join(biosDir, fw), label);
    }
  }
}

const INITRAMFS_MAGICS = [
  [Buffer.from([0x1f, 0x8b]), "gzip"],
  [Buffer.from([0x28, 0xb5, 0x2f, 0xfd]), "zstd"],
  [Buffer.from([0x04, 0x22, 0x4d, 0x18]), "lz4"],
  [Buffer.from([0x89, 0x4c, 0x5a, 0x4f]), "lzop"], // \x89LZO — the magic ends in 0x4f, not 0x49
  [Buffer.from([0xfd, 0x37, 0x7a, 0x58, 0x5a]), "xz"],
  [Buffer.from("070701", "ascii"), "uncompressed cpio"],
];

/**
 * Validate the guest image set(s) in `imagesDir`: per guest arch the root
 * qcow2, kernel, initramfs and base-manifest.json (schemaVersion 1, arch,
 * files{root.qcow2,vmlinuz.bin,initramfs.bin}) with hashes matching bytes,
 * plus cheap container-magic sanity ("where practical").
 */
async function checkGuestImages({ imagesDir, guestSets, problems, label }) {
  for (const set of guestSets) {
    const root = path.join(imagesDir, `root${set.suffix}.qcow2`);
    const kernel = path.join(imagesDir, `vmlinuz${set.suffix}.bin`);
    const initrd = path.join(imagesDir, `initramfs${set.suffix}.bin`);
    const manifestPath = path.join(imagesDir, `base-manifest${set.suffix}.json`);
    const tag = `${label} [guest ${set.label}]`;

    const stRoot = checkFile(problems, root, tag);
    const stKernel = checkFile(problems, kernel, tag);
    const stInitrd = checkFile(problems, initrd, tag);
    problems.count();
    if (!statOrNull(manifestPath)) {
      problems.error(`${tag}: missing ${manifestPath} (emitted by scripts/build-guest.sh)`);
      continue;
    }
    const manifest = parseJsonFile(problems, manifestPath, tag);
    if (!manifest) continue;
    if (manifest.schemaVersion !== 1) {
      problems.error(`${tag}: ${path.basename(manifestPath)} schemaVersion must be 1 (got ${JSON.stringify(manifest.schemaVersion)})`);
    }
    if (typeof manifest.version !== "string" || manifest.version.length === 0) {
      problems.error(`${tag}: ${path.basename(manifestPath)} version must be a non-empty string`);
    }
    if (manifest.arch !== set.manifestArch) {
      problems.error(`${tag}: ${path.basename(manifestPath)} arch must be "${set.manifestArch}" (got ${JSON.stringify(manifest.arch)})`);
    }
    const files = manifest.files;
    if (!files || typeof files !== "object" || Array.isArray(files)) {
      problems.error(`${tag}: ${path.basename(manifestPath)} files must be an object`);
      continue;
    }
    const expectedKeys = ["root.qcow2", "vmlinuz.bin", "initramfs.bin"];
    for (const key of expectedKeys) {
      if (typeof files[key] !== "string" || !HEX64.test(files[key])) {
        problems.error(`${tag}: ${path.basename(manifestPath)} files.${key} must be a 64-char hex sha256`);
      }
    }
    for (const key of Object.keys(files)) {
      if (!expectedKeys.includes(key)) {
        problems.error(`${tag}: ${path.basename(manifestPath)} has unexpected files entry "${key}"`);
      }
    }
    const pairs = [
      ["root.qcow2", root],
      ["vmlinuz.bin", kernel],
      ["initramfs.bin", initrd],
    ];
    for (const [key, file] of pairs) {
      if (typeof files[key] !== "string" || !HEX64.test(files[key])) continue;
      if (!statOrNull(file)) continue;
      const actual = await sha256File(file);
      if (actual !== files[key].toLowerCase()) {
        problems.error(`${tag}: sha256 mismatch for ${path.basename(file)}\n  manifest: ${files[key].toLowerCase()}\n  actual:   ${actual}`);
      }
    }

    // Container magic sanity (cheap, catches truncated/trashed artifacts).
    if (stRoot) {
      const head = readHead(root, 4);
      if (head.toString("latin1", 0, 4) !== "QFI\xfb") {
        problems.error(`${tag}: ${path.basename(root)} is not a qcow2 image (bad magic)`);
      }
    }
    if (stKernel) {
      if (set.manifestArch === "x86_64") {
        const head = readHead(kernel, 0x206);
        if (head.length < 0x206 || head.toString("ascii", 0x202, 0x206) !== "HdrS") {
          problems.error(`${tag}: ${path.basename(kernel)} is not an x86-64 bzImage (no "HdrS" header)`);
        }
      } else {
        // arm64 kernels are staged gzip-wrapped; the Image magic ("ARM\x64")
        // sits at offset 56 (0x38) of the decompressed header (PE stub at
        // 0x40). Decompress when wrapped; truncated/trashed inputs fail.
        let head = readHead(kernel, 0x1000);
        let wasGzip = head.length >= 2 && head[0] === 0x1f && head[1] === 0x8b;
        if (wasGzip) {
          try {
            head = zlib.gunzipSync(fs.readFileSync(kernel));
          } catch {
            problems.error(`${tag}: ${path.basename(kernel)} is a gzip file that cannot be inflated`);
            head = Buffer.alloc(0);
          }
        }
        const ok = head.length >= 60 && head.toString("ascii", 56, 60) === "ARM\x64";
        if (!ok) {
          problems.error(`${tag}: ${path.basename(kernel)} is not an arm64 Image (no ARM\\x64 magic)`);
        }
      }
    }
    if (stInitrd) {
      const head = readHead(initrd, 8);
      if (!INITRAMFS_MAGICS.some(([magic]) => head.subarray(0, magic.length).equals(magic))) {
        problems.error(`${tag}: ${path.basename(initrd)} has no recognized initramfs magic (gzip/zstd/lz4/lzop/xz/cpio)`);
      }
    }
  }
}

/** Compiled entrypoints every consumer (Electron shell, worker, vb CLI) needs. */
const REQUIRED_DIST_FILES = [
  "main/main.js",
  "main/preload.js",
  "core/worker-main.js",
  "cli/vb.js",
  "renderer/renderer.js",
  "renderer/index.html",
  "renderer/vendor/xterm.js",
  "renderer/vendor/xterm.css",
  "renderer/vendor/addon-fit.js",
];

function checkCompiledDist({ distDir, problems, label }) {
  for (const rel of REQUIRED_DIST_FILES) {
    checkFile(problems, path.join(distDir, rel), label);
  }
}

/** Dev-tree staleness guard: every src/*.ts must have a compiled dist/*.js. */
function checkDistCompleteness({ srcDir, distDir, problems, label }) {
  const walk = (dir) => {
    let entries;
    try {
      entries = fs.readdirSync(dir, { withFileTypes: true });
    } catch {
      return;
    }
    for (const entry of entries) {
      const full = path.join(dir, entry.name);
      if (entry.isDirectory()) walk(full);
      else if (entry.isFile() && entry.name.endsWith(".ts") && !entry.name.endsWith(".d.ts")) {
        const rel = path.relative(srcDir, full).replace(/\.ts$/, ".js");
        if (!statOrNull(path.join(distDir, rel))) {
          problems.error(`${label}: ${rel} is missing — run \`npm run build\` (stale dist/ for src/${path.relative(srcDir, full)})`);
        }
      }
    }
  };
  walk(srcDir);
}

function formatFailure(title, problems) {
  const lines = problems.errors.map((e) => `  - ${e}`);
  return `${title} FAILED (${problems.errors.length} problem${problems.errors.length === 1 ? "" : "s"}):\n${lines.join("\n")}`;
}

/**
 * Validate the staged inputs a `package:dir` run needs under `sandboxRoot`.
 * Throws an Error listing every problem on failure; returns a summary object
 * ({ok, errors, warnings, checked, plan}) on success.
 */
async function checkPackageAssets(opts = {}) {
  const sandboxRoot = path.resolve(opts.sandboxRoot ?? path.join(__dirname, ".."));
  const plan = resolveTargetPlan(opts.platform ?? process.platform, opts.arch ?? process.arch);
  const problems = new ProblemList();
  const label = "assets";

  if (!statOrNull(sandboxRoot)?.isDirectory()) {
    throw new Error(`check-package-assets: sandbox root does not exist: ${sandboxRoot}`);
  }

  // ---- package.json entrypoints resolve inside dist/ ----
  const pkgPath = path.join(sandboxRoot, "package.json");
  problems.count();
  const pkg = statOrNull(pkgPath) ? parseJsonFile(problems, pkgPath, label) : null;
  if (!pkg) {
    problems.error(`${label}: missing or unreadable ${pkgPath}`);
  } else {
    const entries = [];
    if (typeof pkg.main === "string") entries.push(pkg.main);
    if (typeof pkg.bin === "string") entries.push(pkg.bin);
    else if (pkg.bin && typeof pkg.bin === "object") entries.push(...Object.values(pkg.bin));
    for (const rel of entries) {
      if (!statOrNull(path.join(sandboxRoot, rel))) {
        problems.error(`${label}: package.json entrypoint missing on disk: ${rel} (run \`npm run build\`)`);
      }
    }
  }

  // ---- compiled output ----
  const distDir = path.join(sandboxRoot, "dist");
  checkCompiledDist({ distDir, problems, label });
  const srcDir = path.join(sandboxRoot, "src");
  if (statOrNull(srcDir)?.isDirectory()) {
    checkDistCompleteness({ srcDir, distDir, problems, label });
  }

  // ---- staged QEMU + guest images for this target ----
  await checkQemuPlatformDir({ dir: path.join(sandboxRoot, "resources", "qemu", plan.platform), plan, problems, label });
  await checkGuestImages({ imagesDir: path.join(sandboxRoot, "images"), guestSets: plan.guestSets, problems, label });

  if (problems.errors.length > 0) {
    throw new Error(formatFailure(`check-package-assets (${plan.platform}/${plan.arch}) on ${sandboxRoot}`, problems));
  }
  return { ok: true, errors: [], warnings: problems.warnings, checked: problems.checked, plan };
}

/** Shared CLI flag parsing for both P0-B validators. */
function parseTargetArgs(argv) {
  const out = { positional: [], platform: undefined, arch: undefined, sandboxRoot: undefined };
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    if (arg === "--platform" || arg === "--arch" || arg === "--sandbox-root") {
      const value = argv[++i];
      if (value === undefined) throw new Error(`${arg} requires a value`);
      if (arg === "--platform") out.platform = value;
      else if (arg === "--arch") out.arch = value;
      else out.sandboxRoot = value;
    } else if (arg.startsWith("-")) {
      throw new Error(`unknown option ${arg}`);
    } else {
      out.positional.push(arg);
    }
  }
  return out;
}

async function main(argv) {
  const args = parseTargetArgs(argv);
  if (args.positional.length > 0) {
    throw new Error("usage: node scripts/check-package-assets.js [--sandbox-root <dir>] [--platform <p>] [--arch <a>]");
  }
  const result = await checkPackageAssets({
    sandboxRoot: args.sandboxRoot,
    platform: args.platform ?? process.platform,
    arch: args.arch ?? process.arch,
  });
  const warn = result.warnings.length > 0 ? `, ${result.warnings.length} warning(s)` : "";
  console.log(
    `check-package-assets OK — target ${result.plan.platform}/${result.plan.arch}, ` +
      `${result.checked} checks${warn} — ${path.resolve(args.sandboxRoot ?? path.join(__dirname, ".."))}`
  );
  for (const w of result.warnings) console.log(`  warning: ${w}`);
}

if (require.main === module) {
  main(process.argv.slice(2)).catch((err) => {
    console.error(err.message);
    process.exitCode = 1;
  });
}

module.exports = {
  checkPackageAssets,
  resolveTargetPlan,
  normalizePlatform,
  normalizeArch,
  checkQemuPlatformDir,
  checkGuestImages,
  checkCompiledDist,
  checkDistCompleteness,
  checkFile,
  parseJsonFile,
  statOrNull,
  sha256File,
  readHead,
  inspectExecutable,
  expectedExecFormats,
  formatFailure,
  parseTargetArgs,
  ProblemList,
  REQUIRED_FIRMWARE,
  REQUIRED_DIST_FILES,
};
