#!/usr/bin/env node
"use strict";
// P0-B fixture tests for electron-builder.config.js. Plain Node + assert, no
// test framework; nothing is packaged, staged or signed — these tests pin the
// semantics the installed toolchain applies to the config.
//
// mac.signIgnore: app-builder-lib/out/mac/MacTargetHelper.js (buildSignOptions)
// compiles every entry with `new RegExp(entry)` — case-sensitive, no flags —
// and @electron/osx-sign tests it against each file's FULL absolute path while
// walking <App>.app/Contents. The bundle resources dir is "Contents/Resources"
// with a capital R, so a lowercase "resources" pattern never matches and the
// staged QEMU binaries could be re-signed with default entitlements rather
// than retaining their staged signature + HVF entitlement. These regex tests
// do not verify actual signing or HVF boot.

const assert = require("assert");
const path = require("path");

const config = require("../electron-builder.config");

// Shape of the path osx-sign tests, per MacTargetHelper: absolute path under
// the .app bundle (separator follows the host, the regex accepts both).
const APP_PATH = path.resolve(path.sep, "build", "release", "mac-arm64", "ValenceBox.app");
const RES = path.join(APP_PATH, "Contents", "Resources");

/** Mirror of MacTargetHelper.buildSignOptions: compile signIgnore case-sensitively. */
function compileSignIgnore(entries) {
  assert.ok(Array.isArray(entries) && entries.length > 0, "mac.signIgnore must be a non-empty array of regex strings");
  return entries.map((it) => new RegExp(it));
}

function isIgnored(filterRe, file) {
  return filterRe.some((re) => re.test(file));
}

const tests = [
  ["mac.signIgnore entries compile as regexes", () => {
    compileSignIgnore(config.mac.signIgnore);
  }],

  ["mac.signIgnore excludes staged QEMU descendants in the bundle", () => {
    const re = compileSignIgnore(config.mac.signIgnore);
    for (const rel of [
      "qemu/darwin/qemu-system-x86_64",
      "qemu/darwin/qemu-system-aarch64",
      "qemu/darwin/qemu-img",
      "qemu/darwin/lib/libglib-2.0.0.dylib",
      "qemu/darwin/pc-bios/bios-256k.bin",
    ]) {
      const file = path.join(RES, rel);
      assert.ok(isIgnored(re, file), `expected ${file} to be excluded from signing`);
    }
  }],

  ["mac.signIgnore keeps app and dependency files signed", () => {
    const re = compileSignIgnore(config.mac.signIgnore);
    for (const rel of [
      "app/dist/main/main.js",
      "app/node_modules/ws/index.js",
      "app/node_modules/sharp/build/sharp.node",
      "app/qemu/qemu-img",
      "images/root.qcow2",
    ]) {
      const file = path.join(RES, rel);
      assert.ok(!isIgnored(re, file), `expected ${file} to stay signed`);
    }
    const helper = path.join(APP_PATH, "Contents", "Frameworks", "ValenceBox Helper.app", "Contents", "MacOS", "ValenceBox Helper");
    assert.ok(!isIgnored(re, helper), `expected ${helper} to stay signed`);
  }],

  ["mac.signIgnore matches the real bundle casing (regression)", () => {
    // The shipped bug: "[\\/]resources[\\/]qemu[\\/]" never matched the bundle
    // path because the compiled regex is case-sensitive. The bundle path with
    // capital R must match; a lowercase decoy outside Contents must not.
    const re = compileSignIgnore(config.mac.signIgnore);
    assert.ok(isIgnored(re, path.join(RES, "qemu", "darwin", "qemu-img")));
    assert.ok(!isIgnored(re, path.resolve(path.sep, "staging", "resources", "qemu", "darwin", "qemu-img")));
  }],
];

// ------------------------------------------------------------------ runner

let failures = 0;
for (const [name, fn] of tests) {
  try {
    fn();
    console.log(`ok - ${name}`);
  } catch (err) {
    failures += 1;
    console.error(`FAIL - ${name}\n  ${err.message}`);
  }
}
if (failures > 0) {
  console.error(`${failures}/${tests.length} package-builder test(s) failed`);
  process.exitCode = 1;
} else {
  console.log(`package-builder unit tests PASS (${tests.length} cases)`);
}
