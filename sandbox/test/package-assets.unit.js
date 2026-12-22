#!/usr/bin/env node
"use strict";
// P0-B fixture tests for the packaging validators (scripts/check-package-assets.js
// and scripts/check-packaged-app.js). Plain Node + assert, no test framework.
//
// All fixtures live under ONE dedicated temp directory created by this file
// and nothing outside it is ever removed. Fake QEMU/guest files are tiny
// header-only fixtures (correct magic/architecture bytes, real sha256s) —
// they prove layout/consistency checking, not a live QEMU or guest boot.

const assert = require("assert");
const fs = require("fs");
const os = require("os");
const path = require("path");
const crypto = require("crypto");
const zlib = require("zlib");
const { spawnSync } = require("child_process");

const { checkPackageAssets } = require("../scripts/check-package-assets");
const { checkPackagedApp } = require("../scripts/check-packaged-app");
const { REQUIRED_DIST_FILES } = require("../scripts/check-package-assets");

const SCRIPTS = path.join(__dirname, "..", "scripts");
const ALL_TARGETS = { darwin: ["x86_64", "aarch64"], linux: ["x86_64"], win32: ["x86_64"] };
const HOST_ARCH = { darwin: "aarch64", linux: "x86_64", win32: "x86_64" };
const GUEST_SETS = {
  darwin: ["", "-arm64"],
  linux: [""],
  win32: [""],
};

// ---------------------------------------------------------------- fixtures

function fakeExec(platform, arch) {
  const buf = Buffer.alloc(64);
  if (platform === "darwin") {
    buf.writeUInt32BE(0xcffaedfe, 0); // Mach-O 64-bit, little-endian
    buf.writeUInt32LE(arch === "x86_64" ? 0x01000007 : 0x0100000c, 4);
  } else if (platform === "linux") {
    buf.write("ELF", 1, "ascii");
    buf[0] = 0x7f;
    buf[4] = 2; // ELFCLASS64
    buf[5] = 1; // little-endian
    buf.writeUInt16LE(arch === "x86_64" ? 0x3e : 0xb7, 18);
  } else {
    const pe = Buffer.alloc(0x86);
    pe.write("MZ", 0, "ascii");
    pe.writeUInt32LE(0x80, 0x3c);
    pe.write("PE\0\0", 0x80, "ascii");
    pe.writeUInt16LE(arch === "x86_64" ? 0x8664 : 0xaa64, 0x84);
    return pe;
  }
  return buf;
}

/**
 * Fat (universal) Mach-O header fixture. kind "be64" writes the real
 * FAT_MAGIC_64 (0xcafebabf, big-endian); kind "cigam64" writes the
 * byte-swapped FAT_CIGAM_64 (0xbfbafeca) with a little-endian arch slice.
 * Regression: the validator once accepted the invented 0xcafebfac and
 * mis-read byte-swapped fat headers, so valid fat binaries were rejected.
 */
function fakeFatExec(arch, kind) {
  const buf = Buffer.alloc(64);
  if (kind === "be64") {
    buf.writeUInt32BE(0xcafebabf, 0);
    buf.writeUInt32BE(1, 4); // nfat_arch
    buf.writeUInt32BE(arch === "x86_64" ? 0x01000007 : 0x0100000c, 8);
  } else {
    buf.writeUInt32BE(0xbfbafeca, 0); // FAT_CIGAM_64 (byteswapped world)
    buf.writeUInt32LE(1, 4);
    buf.writeUInt32LE(arch === "x86_64" ? 0x01000007 : 0x0100000c, 8);
  }
  return buf;
}

function fakeQcow2() {
  const buf = Buffer.alloc(64);
  buf.write("QFI\xfb", 0, "latin1");
  return buf;
}

function fakeKernel(manifestArch) {
  if (manifestArch === "x86_64") {
    const buf = Buffer.alloc(0x210);
    buf.write("HdrS", 0x202, "ascii");
    return buf;
  }
  // Real arm64 kernels are staged gzip-wrapped; the Image header magic
  // ("ARM\x64") sits at offset 56 of the decompressed bytes (PE stub at 0x40).
  const buf = Buffer.alloc(64);
  buf.write("ARM\x64", 56, "ascii");
  return zlib.gzipSync(buf);
}

function fakeInitrd() {
  const buf = Buffer.alloc(32);
  buf[0] = 0x1f;
  buf[1] = 0x8b;
  return buf;
}

function sha256File(file) {
  return crypto.createHash("sha256").update(fs.readFileSync(file)).digest("hex");
}

function writeFileEnsured(file, content) {
  fs.mkdirSync(path.dirname(file), { recursive: true });
  fs.writeFileSync(file, content);
}

/** Stage a complete, hash-consistent fake qemu/<platform>/ tree. Every
 *  executable (including qemu-system-<target>) is a HOST binary built for
 *  HOST_ARCH[platform]: the system-target suffix names the guest, not the
 *  executable's architecture (darwin/arm64 ships an arm64 qemu-system-x86_64). */
function stageQemu(dir, platform) {
  const exe = platform === "win32" ? ".exe" : "";
  const binaries = {};
  for (const target of ALL_TARGETS[platform]) {
    const name = `qemu-system-${target}${exe}`;
    writeFileEnsured(path.join(dir, name), fakeExec(platform, HOST_ARCH[platform]));
    fs.chmodSync(path.join(dir, name), 0o755);
  }
  const img = `qemu-img${exe}`;
  writeFileEnsured(path.join(dir, img), fakeExec(platform, HOST_ARCH[platform]));
  fs.chmodSync(path.join(dir, img), 0o755);
  for (const fw of ["bios-256k.bin", "bios-microvm.bin", "vgabios-stdvga.bin", "linuxboot_dma.bin", "efi-virtio.rom", "kvmvapic.bin"]) {
    writeFileEnsured(path.join(dir, "pc-bios", fw), `fake-firmware ${fw}\n`);
  }
  for (const name of fs.readdirSync(dir).filter((n) => /^(qemu-system-|qemu-img)/.test(n))) {
    binaries[name] = sha256File(path.join(dir, name));
  }
  const manifest = {
    qemuVersion: "11.1.4",
    tarballSha256: "a".repeat(64),
    targetList: ALL_TARGETS[platform].map((t) => `${t}-softmmu`).join(","),
    builtAt: "2026-12-01T00:00:00Z",
    binaries,
  };
  fs.writeFileSync(path.join(dir, "MANIFEST.json"), JSON.stringify(manifest, null, 2) + "\n");
  return manifest;
}

/** Recompute one MANIFEST.json entry after tampering a binary. */
function restageHash(dir, name) {
  const manifestPath = path.join(dir, "MANIFEST.json");
  const manifest = JSON.parse(fs.readFileSync(manifestPath, "utf8"));
  manifest.binaries[name] = sha256File(path.join(dir, name));
  fs.writeFileSync(manifestPath, JSON.stringify(manifest, null, 2) + "\n");
}

/** Recompute a guest image hash inside the (platform-suffixed) base manifest after tampering. */
function restageImageHash(imagesDir, file, suffix) {
  const manifestPath = path.join(imagesDir, `base-manifest${suffix}.json`);
  const manifest = JSON.parse(fs.readFileSync(manifestPath, "utf8"));
  manifest.files[file] = sha256File(path.join(imagesDir, file));
  fs.writeFileSync(manifestPath, JSON.stringify(manifest, null, 2) + "\n");
}

/** Stage complete, hash-consistent fake guest image sets. */
function stageImages(imagesDir, platform) {
  for (const suffix of GUEST_SETS[platform]) {
    const manifestArch = suffix === "-arm64" ? "aarch64" : "x86_64";
    writeFileEnsured(path.join(imagesDir, `root${suffix}.qcow2`), fakeQcow2());
    writeFileEnsured(path.join(imagesDir, `vmlinuz${suffix}.bin`), fakeKernel(manifestArch));
    writeFileEnsured(path.join(imagesDir, `initramfs${suffix}.bin`), fakeInitrd());
    const manifest = {
      schemaVersion: 1,
      version: "ubuntu24.04-2026.12.01",
      arch: manifestArch,
      files: {
        "root.qcow2": sha256File(path.join(imagesDir, `root${suffix}.qcow2`)),
        "vmlinuz.bin": sha256File(path.join(imagesDir, `vmlinuz${suffix}.bin`)),
        "initramfs.bin": sha256File(path.join(imagesDir, `initramfs${suffix}.bin`)),
      },
    };
    fs.writeFileSync(path.join(imagesDir, `base-manifest${suffix}.json`), JSON.stringify(manifest, null, 2) + "\n");
  }
}

function stageDist(distDir) {
  for (const rel of REQUIRED_DIST_FILES) {
    writeFileEnsured(path.join(distDir, rel), "// compiled fixture\n");
  }
}

/** Valid staged sandbox tree (input side). */
function buildSandboxFixture(root, platform, arch) {
  writeFileEnsured(
    path.join(root, "package.json"),
    JSON.stringify({
      name: "valencebox",
      version: "0.1.0",
      main: "dist/main/main.js",
      bin: { vb: "dist/cli/vb.js" },
      dependencies: { ws: "^8.18.0" },
      devDependencies: { electron: "^38.0.0" },
    })
  );
  stageDist(path.join(root, "dist"));
  stageQemu(path.join(root, "resources", "qemu", platform), platform);
  stageImages(path.join(root, "images"), platform);
  return root;
}

/** Valid packaged resources tree (output side). */
function buildPackagedFixture(root, platform, arch) {
  const resources = path.join(root, "resources");
  const app = path.join(resources, "app");
  writeFileEnsured(
    path.join(app, "package.json"),
    JSON.stringify({
      name: "valencebox",
      version: "0.1.0",
      main: "dist/main/main.js",
      bin: { vb: "dist/cli/vb.js" },
      valenceboxRuntimeLayout: 1,
      dependencies: { ws: "^8.18.0" },
      devDependencies: { electron: "^38.0.0" },
    })
  );
  stageDist(path.join(app, "dist"));
  writeFileEnsured(path.join(app, "node_modules", "ws", "package.json"), '{"name":"ws","version":"8.18.0"}');
  writeFileEnsured(path.join(app, "node_modules", "ws", "index.js"), "module.exports = {};\n");
  stageQemu(path.join(resources, "qemu", platform), platform);
  stageImages(path.join(resources, "images"), platform);
  writeFileEnsured(path.join(resources, "licenses", "LICENSE"), "AGPL-3.0-only fixture text\n");
  writeFileEnsured(path.join(resources, "licenses", "THIRD_PARTY_LICENSES.md"), "# Third-party notices\n");
  return resources;
}

// ------------------------------------------------------------------ harness

/** Assert an async check fails with a message containing every needle. */
async function expectFail(fn, ...needles) {
  let message = null;
  try {
    await fn();
  } catch (err) {
    message = err.message;
  }
  assert.notStrictEqual(message, null, "expected the check to fail, but it passed");
  for (const needle of needles) {
    assert.ok(message.includes(needle), `expected error message to contain "${needle}":\n${message}`);
  }
  return message;
}

async function expectOk(fn) {
  const result = await fn();
  assert.strictEqual(result.ok, true);
  assert.deepStrictEqual(result.errors, []);
  return result;
}

// ------------------------------------------------------------------- tests

const tests = [
  ["assets: valid darwin/arm64 (both guest sets, both QEMU targets)", async (dir) => {
    const root = buildSandboxFixture(path.join(dir, "sandbox"), "darwin", "arm64");
    await expectOk(() => checkPackageAssets({ sandboxRoot: root, platform: "darwin", arch: "arm64" }));
  }],

  ["assets: valid linux/x64 (x86 guest set only)", async (dir) => {
    const root = buildSandboxFixture(path.join(dir, "sandbox"), "linux", "x64");
    await expectOk(() => checkPackageAssets({ sandboxRoot: root, platform: "linux", arch: "x64" }));
  }],

  ["assets: valid win32/x64 (PE binaries)", async (dir) => {
    const root = buildSandboxFixture(path.join(dir, "sandbox"), "win32", "x64");
    await expectOk(() => checkPackageAssets({ sandboxRoot: root, platform: "win32", arch: "x64" }));
  }],

  ["assets: unsupported target rejected", async (dir) => {
    const root = buildSandboxFixture(path.join(dir, "sandbox"), "darwin", "arm64");
    await expectFail(
      () => checkPackageAssets({ sandboxRoot: root, platform: "darwin", arch: "x64" }),
      "unsupported P0 packaging target darwin/x86_64"
    );
  }],

  ["assets: missing compiled worker entry", async (dir) => {
    const root = buildSandboxFixture(path.join(dir, "sandbox"), "darwin", "arm64");
    fs.rmSync(path.join(root, "dist", "core", "worker-main.js"));
    await expectFail(() => checkPackageAssets({ sandboxRoot: root, platform: "darwin", arch: "arm64" }), "core/worker-main.js");
  }],

  ["assets: missing aarch64 guest set on darwin", async (dir) => {
    const root = buildSandboxFixture(path.join(dir, "sandbox"), "darwin", "arm64");
    fs.rmSync(path.join(root, "images", "root-arm64.qcow2"));
    await expectFail(() => checkPackageAssets({ sandboxRoot: root, platform: "darwin", arch: "arm64" }), "root-arm64.qcow2");
  }],

  ["assets: QEMU binary with wrong architecture", async (dir) => {
    const root = buildSandboxFixture(path.join(dir, "sandbox"), "darwin", "arm64");
    const qemuDir = path.join(root, "resources", "qemu", "darwin");
    fs.writeFileSync(path.join(qemuDir, "qemu-system-aarch64"), fakeExec("darwin", "x86_64"));
    restageHash(qemuDir, "qemu-system-aarch64");
    await expectFail(() => checkPackageAssets({ sandboxRoot: root, platform: "darwin", arch: "arm64" }), "qemu-system-aarch64 has architecture x86_64, expected aarch64");
  }],

  ["assets: darwin/arm64 accepts arm64-built qemu-system-x86_64 (guest target ≠ host arch)", async (dir) => {
    // Regression: the arch check once demanded the guest-target arch (x86_64)
    // for qemu-system-x86_64, rejecting the real darwin/arm64 staging where
    // every host executable is arm64.
    const root = buildSandboxFixture(path.join(dir, "sandbox"), "darwin", "arm64");
    const qemuDir = path.join(root, "resources", "qemu", "darwin");
    fs.writeFileSync(path.join(qemuDir, "qemu-system-x86_64"), fakeExec("darwin", "aarch64"));
    restageHash(qemuDir, "qemu-system-x86_64");
    await expectOk(() => checkPackageAssets({ sandboxRoot: root, platform: "darwin", arch: "arm64" }));
  }],

  ["assets: qemu-system-x86_64 with wrong host architecture rejected (hash refreshed)", async (dir) => {
    // Regression: an x86_64 Mach-O header in qemu-system-x86_64 on an arm64
    // host must be rejected even when MANIFEST.json hashes were refreshed,
    // so only the host-arch check can catch it.
    const root = buildSandboxFixture(path.join(dir, "sandbox"), "darwin", "arm64");
    const qemuDir = path.join(root, "resources", "qemu", "darwin");
    fs.writeFileSync(path.join(qemuDir, "qemu-system-x86_64"), fakeExec("darwin", "x86_64"));
    restageHash(qemuDir, "qemu-system-x86_64");
    await expectFail(() => checkPackageAssets({ sandboxRoot: root, platform: "darwin", arch: "arm64" }), "qemu-system-x86_64 has architecture x86_64, expected aarch64");
  }],

  ["assets: QEMU binary with wrong executable format", async (dir) => {
    const root = buildSandboxFixture(path.join(dir, "sandbox"), "darwin", "arm64");
    const qemuDir = path.join(root, "resources", "qemu", "darwin");
    fs.writeFileSync(path.join(qemuDir, "qemu-img"), fakeExec("linux", "x86_64"));
    restageHash(qemuDir, "qemu-img");
    await expectFail(() => checkPackageAssets({ sandboxRoot: root, platform: "darwin", arch: "arm64" }), "qemu-img is elf, expected macho");
  }],

  ["assets: QEMU manifest hash mismatch after tampering", async (dir) => {
    const root = buildSandboxFixture(path.join(dir, "sandbox"), "darwin", "arm64");
    fs.appendFileSync(path.join(root, "resources", "qemu", "darwin", "qemu-img"), "tampered");
    await expectFail(() => checkPackageAssets({ sandboxRoot: root, platform: "darwin", arch: "arm64" }), "sha256 mismatch for qemu-img");
  }],

  ["assets: stale QEMU binary not covered by MANIFEST.json", async (dir) => {
    const root = buildSandboxFixture(path.join(dir, "sandbox"), "darwin", "arm64");
    writeFileEnsured(path.join(root, "resources", "qemu", "darwin", "qemu-system-riscv64"), fakeExec("darwin", "x86_64"));
    await expectFail(() => checkPackageAssets({ sandboxRoot: root, platform: "darwin", arch: "arm64" }), "qemu-system-riscv64 on disk is not covered by MANIFEST.json");
  }],

  ["assets: missing pc-bios firmware blob", async (dir) => {
    const root = buildSandboxFixture(path.join(dir, "sandbox"), "darwin", "arm64");
    fs.rmSync(path.join(root, "resources", "qemu", "darwin", "pc-bios", "bios-microvm.bin"));
    await expectFail(() => checkPackageAssets({ sandboxRoot: root, platform: "darwin", arch: "arm64" }), "bios-microvm.bin");
  }],

  ["assets: guest root hash mismatch against base manifest", async (dir) => {
    const root = buildSandboxFixture(path.join(dir, "sandbox"), "darwin", "arm64");
    fs.appendFileSync(path.join(root, "images", "root.qcow2"), "tampered");
    await expectFail(() => checkPackageAssets({ sandboxRoot: root, platform: "darwin", arch: "arm64" }), "sha256 mismatch for root.qcow2");
  }],

  ["assets: base manifest with wrong arch field", async (dir) => {
    const root = buildSandboxFixture(path.join(dir, "sandbox"), "darwin", "arm64");
    const manifestPath = path.join(root, "images", "base-manifest-arm64.json");
    const manifest = JSON.parse(fs.readFileSync(manifestPath, "utf8"));
    manifest.arch = "x86_64";
    fs.writeFileSync(manifestPath, JSON.stringify(manifest));
    await expectFail(() => checkPackageAssets({ sandboxRoot: root, platform: "darwin", arch: "arm64" }), 'arch must be "aarch64"');
  }],

  ["assets: real fat64 Mach-O (0xcafebabf) accepted as macho-fat", async (dir) => {
    // Regression: 0xcafebfac was once accepted as the fat64 magic and
    // 0xcafebabf rejected — the opposite of real Apple constants.
    const root = buildSandboxFixture(path.join(dir, "sandbox"), "darwin", "arm64");
    const qemuDir = path.join(root, "resources", "qemu", "darwin");
    fs.writeFileSync(path.join(qemuDir, "qemu-system-x86_64"), fakeFatExec("aarch64", "be64"));
    restageHash(qemuDir, "qemu-system-x86_64");
    await expectOk(() => checkPackageAssets({ sandboxRoot: root, platform: "darwin", arch: "arm64" }));
  }],

  ["assets: byte-swapped fat64 (0xbfbafeca) x86_64 slice fails the HOST ARCH check", async (dir) => {
    // Regression: FAT_CIGAM_64 was previously "unknown format". It now
    // dispatches little-endian, so an x86_64-slice binary must fail only the
    // host-arch check — never silently pass as unknown.
    const root = buildSandboxFixture(path.join(dir, "sandbox"), "darwin", "arm64");
    const qemuDir = path.join(root, "resources", "qemu", "darwin");
    fs.writeFileSync(path.join(qemuDir, "qemu-img"), fakeFatExec("x86_64", "cigam64"));
    restageHash(qemuDir, "qemu-img");
    await expectFail(() => checkPackageAssets({ sandboxRoot: root, platform: "darwin", arch: "arm64" }), "qemu-img has architecture x86_64, expected aarch64");
  }],

  ["assets: byte-swapped fat64 (0xbfbafeca) aarch64 slice accepted", async (dir) => {
    // Positive control for the same dispatch: a byte-swapped fat64 header
    // whose slice IS the host arch must pass — proving the previous case
    // fails for the right reason.
    const root = buildSandboxFixture(path.join(dir, "sandbox"), "darwin", "arm64");
    const qemuDir = path.join(root, "resources", "qemu", "darwin");
    fs.writeFileSync(path.join(qemuDir, "qemu-system-aarch64"), fakeFatExec("aarch64", "cigam64"));
    restageHash(qemuDir, "qemu-system-aarch64");
    await expectOk(() => checkPackageAssets({ sandboxRoot: root, platform: "darwin", arch: "arm64" }));
  }],

  ["assets: invented 0xcafebfac fat magic rejected as unknown format", async (dir) => {
    // Negative fixture: 0xcafebfac is not a real Apple magic and must never
    // be dispatched (the old code accepted it as fat64).
    const root = buildSandboxFixture(path.join(dir, "sandbox"), "darwin", "arm64");
    const qemuDir = path.join(root, "resources", "qemu", "darwin");
    const bogus = Buffer.alloc(24);
    bogus.writeUInt32BE(0xcafebfac, 0);
    bogus.writeUInt32BE(1, 4);
    fs.writeFileSync(path.join(qemuDir, "qemu-img"), bogus);
    restageHash(qemuDir, "qemu-img");
    await expectFail(() => checkPackageAssets({ sandboxRoot: root, platform: "darwin", arch: "arm64" }), "qemu-img is unknown, expected macho or macho-fat for platform darwin");
  }],

  ["assets: lzop initramfs (\x89LZO) accepted", async (dir) => {
    const root = buildSandboxFixture(path.join(dir, "sandbox"), "darwin", "arm64");
    const initrd = path.join(root, "images", "initramfs.bin");
    fs.writeFileSync(initrd, Buffer.from([0x89, 0x4c, 0x5a, 0x4f, 0x00, 0x0d, 0x0a, 0x1a, 0x0a]));
    restageImageHash(path.join(root, "images"), "initramfs.bin", "");
    await expectOk(() => checkPackageAssets({ sandboxRoot: root, platform: "darwin", arch: "arm64" }));
  }],

  ["assets: typoed 0x89 4c 5a 49 initramfs magic rejected", async (dir) => {
    // Negative fixture: the old lzop typo (\x89LZI) must be rejected.
    const root = buildSandboxFixture(path.join(dir, "sandbox"), "darwin", "arm64");
    const initrd = path.join(root, "images", "initramfs.bin");
    fs.writeFileSync(initrd, Buffer.from([0x89, 0x4c, 0x5a, 0x49, 0x00, 0x0d, 0x0a, 0x1a, 0x0a]));
    restageImageHash(path.join(root, "images"), "initramfs.bin", "");
    await expectFail(() => checkPackageAssets({ sandboxRoot: root, platform: "darwin", arch: "arm64" }), "has no recognized initramfs magic");
  }],

  ["packaged: valid darwin/arm64 layout", async (dir) => {
    const resources = buildPackagedFixture(path.join(dir, "pkg"), "darwin", "arm64");
    await expectOk(() => checkPackagedApp({ resourcesDir: resources, platform: "darwin", arch: "arm64" }));
  }],

  ["packaged: valid linux/x64 layout", async (dir) => {
    const resources = buildPackagedFixture(path.join(dir, "pkg"), "linux", "x64");
    await expectOk(() => checkPackagedApp({ resourcesDir: resources, platform: "linux", arch: "x64" }));
  }],

  ["packaged: forbidden dev artifacts rejected", async (dir) => {
    const resources = buildPackagedFixture(path.join(dir, "pkg"), "darwin", "arm64");
    writeFileEnsured(path.join(resources, "images", "vm-debug"), "-----BEGIN OPENSSH PRIVATE KEY-----\nfake\n");
    writeFileEnsured(path.join(resources, "images", "workspace.qcow2"), fakeQcow2());
    writeFileEnsured(path.join(resources, "images", "rootfs.tar"), "fake tar");
    writeFileEnsured(path.join(resources, "app", "sandbox.config.json"), "{}");
    writeFileEnsured(path.join(resources, "app.asar"), "fake asar");
    writeFileEnsured(path.join(resources, "app", "dist", "id_ed25519"), "-----BEGIN OPENSSH PRIVATE KEY-----\nfake\n");
    writeFileEnsured(path.join(resources, "images", "tmp", "scratch.bin"), "scratch\n");
    await expectFail(
      () => checkPackagedApp({ resourcesDir: resources, platform: "darwin", arch: "arm64" }),
      "vm-debug",
      "workspace.qcow2",
      "rootfs.tar",
      "sandbox.config.json",
      "app.asar",
      "id_ed25519",
      "tmp"
    );
  }],

  ["packaged: private key content sniffed from small file", async (dir) => {
    const resources = buildPackagedFixture(path.join(dir, "pkg"), "darwin", "arm64");
    writeFileEnsured(path.join(resources, "app", "dist", "notes.txt"), "-----BEGIN OPENSSH PRIVATE KEY-----\nAAAA\n-----END OPENSSH PRIVATE KEY-----\n");
    await expectFail(() => checkPackagedApp({ resourcesDir: resources, platform: "darwin", arch: "arm64" }), "contains a private key");
  }],

  ["packaged: devDependency present in node_modules", async (dir) => {
    const resources = buildPackagedFixture(path.join(dir, "pkg"), "darwin", "arm64");
    writeFileEnsured(path.join(resources, "app", "node_modules", "electron", "index.js"), "// dev dep leak\n");
    await expectFail(() => checkPackagedApp({ resourcesDir: resources, platform: "darwin", arch: "arm64" }), 'devDependency "electron"');
  }],

  ["packaged: production dependency missing from node_modules", async (dir) => {
    const resources = buildPackagedFixture(path.join(dir, "pkg"), "darwin", "arm64");
    fs.rmSync(path.join(resources, "app", "node_modules", "ws"), { recursive: true });
    await expectFail(() => checkPackagedApp({ resourcesDir: resources, platform: "darwin", arch: "arm64" }), 'production dependency "ws"');
  }],

  ["packaged: unexpected entry inside app/", async (dir) => {
    const resources = buildPackagedFixture(path.join(dir, "pkg"), "darwin", "arm64");
    writeFileEnsured(path.join(resources, "app", "tsconfig.json"), "{}");
    await expectFail(() => checkPackagedApp({ resourcesDir: resources, platform: "darwin", arch: "arm64" }), "unexpected entry in app/");
  }],

  ["packaged: unexpected file in images/", async (dir) => {
    const resources = buildPackagedFixture(path.join(dir, "pkg"), "darwin", "arm64");
    writeFileEnsured(path.join(resources, "images", "notes.txt"), "scratch\n");
    await expectFail(() => checkPackagedApp({ resourcesDir: resources, platform: "darwin", arch: "arm64" }), "not in the exact guest-asset allowlist");
  }],

  ["packaged: unexpected top-level resources entry", async (dir) => {
    const resources = buildPackagedFixture(path.join(dir, "pkg"), "darwin", "arm64");
    writeFileEnsured(path.join(resources, "extra.txt"), "stray\n");
    await expectFail(() => checkPackagedApp({ resourcesDir: resources, platform: "darwin", arch: "arm64" }), "unexpected top-level entry");
  }],

  ["packaged: electron-builder license boilerplate tolerated at top level", async (dir) => {
    // Real mac Contents/Resources contains these two electron-builder files;
    // failing-closed on them would reject every real darwin package.
    const resources = buildPackagedFixture(path.join(dir, "pkg"), "darwin", "arm64");
    writeFileEnsured(path.join(resources, "LICENSE.electron.txt"), "Electron license boilerplate\n");
    writeFileEnsured(path.join(resources, "LICENSES.chromium.html"), "<html>Chromium licenses</html>\n");
    await expectOk(() => checkPackagedApp({ resourcesDir: resources, platform: "darwin", arch: "arm64" }));
  }],

  ["packaged: cross-platform QEMU tree rejected", async (dir) => {
    const resources = buildPackagedFixture(path.join(dir, "pkg"), "darwin", "arm64");
    writeFileEnsured(path.join(resources, "qemu", "linux", "qemu-img"), fakeExec("linux", "x86_64"));
    await expectFail(() => checkPackagedApp({ resourcesDir: resources, platform: "darwin", arch: "arm64" }), "qemu/ must contain only darwin/");
  }],

  ["packaged: missing license file", async (dir) => {
    const resources = buildPackagedFixture(path.join(dir, "pkg"), "darwin", "arm64");
    fs.rmSync(path.join(resources, "licenses", "LICENSE"));
    await expectFail(() => checkPackagedApp({ resourcesDir: resources, platform: "darwin", arch: "arm64" }), "LICENSE");
  }],

  ["packaged: missing runtime layout marker", async (dir) => {
    const resources = buildPackagedFixture(path.join(dir, "pkg"), "darwin", "arm64");
    const pkgPath = path.join(resources, "app", "package.json");
    const pkg = JSON.parse(fs.readFileSync(pkgPath, "utf8"));
    delete pkg.valenceboxRuntimeLayout;
    fs.writeFileSync(pkgPath, JSON.stringify(pkg));
    await expectFail(() => checkPackagedApp({ resourcesDir: resources, platform: "darwin", arch: "arm64" }), "valenceboxRuntimeLayout");
  }],

  ["validators accept paths containing spaces", async (dir) => {
    const spaced = path.join(dir, "dir with spaces");
    const assets = buildSandboxFixture(path.join(spaced, "sandbox"), "darwin", "arm64");
    await expectOk(() => checkPackageAssets({ sandboxRoot: assets, platform: "darwin", arch: "arm64" }));
    const resources = buildPackagedFixture(path.join(spaced, "pkg out"), "darwin", "arm64");
    await expectOk(() => checkPackagedApp({ resourcesDir: resources, platform: "darwin", arch: "arm64" }));
  }],

  ["CLI: check-package-assets exit codes", async (dir) => {
    const root = buildSandboxFixture(path.join(dir, "sandbox"), "darwin", "arm64");
    const script = path.join(SCRIPTS, "check-package-assets.js");
    const good = spawnSync(process.execPath, [script, "--sandbox-root", root, "--platform", "darwin", "--arch", "arm64"], { encoding: "utf8" });
    assert.strictEqual(good.status, 0, `expected success: ${good.stderr}`);
    assert.match(good.stdout, /check-package-assets OK/);
    fs.appendFileSync(path.join(root, "resources", "qemu", "darwin", "qemu-img"), "tampered");
    const bad = spawnSync(process.execPath, [script, "--sandbox-root", root, "--platform", "darwin", "--arch", "arm64"], { encoding: "utf8" });
    assert.strictEqual(bad.status, 1, "expected failure exit code");
    assert.match(bad.stderr, /sha256 mismatch for qemu-img/);
  }],

  ["CLI: check-packaged-app usage and success", async (dir) => {
    const script = path.join(SCRIPTS, "check-packaged-app.js");
    const noArgs = spawnSync(process.execPath, [script], { encoding: "utf8" });
    assert.strictEqual(noArgs.status, 1);
    assert.match(noArgs.stderr, /usage: node scripts\/check-packaged-app\.js/);
    const resources = buildPackagedFixture(path.join(dir, "pkg"), "darwin", "arm64");
    const good = spawnSync(process.execPath, [script, resources, "--platform", "darwin", "--arch", "arm64"], { encoding: "utf8" });
    assert.strictEqual(good.status, 0, `expected success: ${good.stderr}`);
    assert.match(good.stdout, /check-packaged-app OK/);
  }],
];

// ------------------------------------------------------------------ runner

(async () => {
  // One dedicated temp root for every fixture; only this directory is removed.
  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), "valencebox-package-assets "));
  let failures = 0;
  try {
    for (const [name, fn] of tests) {
      const caseDir = fs.mkdtempSync(path.join(tmpRoot, "case "));
      try {
        await fn(caseDir);
        console.log(`ok - ${name}`);
      } catch (err) {
        failures += 1;
        console.error(`FAIL - ${name}\n  ${err.message}`);
      }
    }
  } finally {
    fs.rmSync(tmpRoot, { recursive: true, force: true });
  }
  if (failures > 0) {
    console.error(`${failures}/${tests.length} package-assets test(s) failed`);
    process.exitCode = 1;
  } else {
    console.log(`package-assets unit tests PASS (${tests.length} cases)`);
  }
})();
