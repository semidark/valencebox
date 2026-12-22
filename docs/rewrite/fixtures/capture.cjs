#!/usr/bin/env node
"use strict";
/**
 * M0 oracle capture — C-HASH record group (m0-corpus.md §3, hash-boundary.md §3–4).
 *
 * Imports the undisturbed TS oracles from the compiled tree:
 *   resolveHostConfig / configGenerationOf  — sandbox/dist/core/spec.js
 *   computeBaseHash / baseUpgradeHint / verifyBaseImage — sandbox/dist/core/registry.js
 *
 * Captures are opaque vectors: config-generation 12-hex digests (+ the exact
 * pre-hash serialized bytes where the fixture pins enumeration/formatting) and
 * base-hash 64-hex digests (+ per-file sha256). Nothing is invented; every
 * record conforms to fixtures/schema/corpus-record.schema.json and lands in
 * fixtures/records/.
 *
 * Self-check: the local `stable()` reimplementation (verbatim semantics from
 * hash-boundary.md §2.1) is used only to capture serialization bytes; its
 * sha256 must equal the real configGenerationOf digest or the run fails loudly.
 */
const fs = require("fs");
const os = require("os");
const path = require("path");
const crypto = require("crypto");
const { execSync } = require("child_process");

const ROOT = path.resolve(__dirname, "..", "..", "..");
const FIXTURES = path.join(ROOT, "docs", "rewrite", "fixtures");
const INPUTS_DIR = path.join(FIXTURES, "inputs");
const RECORDS_DIR = path.join(FIXTURES, "records");

const spec = require(path.join(ROOT, "sandbox", "dist", "core", "spec.js"));
const registry = require(path.join(ROOT, "sandbox", "dist", "core", "registry.js"));

const NODE_VERSION = process.version;
const COMMIT = execSync("git rev-parse HEAD", { cwd: ROOT }).toString().trim();
const ORACLE_NOTE = `captured ${new Date().toISOString()} by M0 capture run under node ${NODE_VERSION} at git ${COMMIT}; self-checked: sha256(JSON.stringify(stable(host))) === configGenerationOf(host) for every config fixture.`;

fs.mkdirSync(INPUTS_DIR, { recursive: true });
fs.mkdirSync(RECORDS_DIR, { recursive: true });

// ---------------------------------------------------------------------------
// Local stable() — verbatim semantics of spec.ts:175-189 (hash-boundary §2.1).
// Used ONLY to produce serializedUtf8 bytes; digest always from the oracle.
// ---------------------------------------------------------------------------
function stable(v) {
  if (Array.isArray(v)) return v.map(stable);
  if (v && typeof v === "object") {
    const out = {};
    for (const k of Object.keys(v).sort()) {
      const val = v[k];
      if (val !== undefined) out[k] = stable(val);
    }
    return out;
  }
  return v;
}

function digestOf(utf8Bytes) {
  return crypto.createHash("sha256").update(utf8Bytes, "utf8").digest("hex").slice(0, 12);
}

// ---------------------------------------------------------------------------
// Record writer (schema: fixtures/schema/corpus-record.schema.json)
// ---------------------------------------------------------------------------
function record({ recordId, contractIds, oracleSource, title, input, expected, invariants, nondeterminism = [], assertKind = "byte-exact", notes = ORACLE_NOTE }) {
  const rec = {
    group: "hash",
    recordId,
    contractIds,
    oracleSource,
    scenario: { title, input },
    expected,
    invariants,
    nondeterminism,
    assertKind,
    notes,
  };
  const p = path.join(RECORDS_DIR, `${recordId}.json`);
  fs.writeFileSync(p, JSON.stringify(rec, null, 2) + "\n");
  console.log(`record: ${recordId}`);
  return rec;
}

// ---------------------------------------------------------------------------
// Config-fixture runner: file (raw JSON) or constructed (host object).
// ---------------------------------------------------------------------------
function runConfig(rawOrHost, isRaw) {
  const host = isRaw ? spec.resolveHostConfig(rawOrHost) : rawOrHost;
  const serializedUtf8 = JSON.stringify(stable(host));
  const digest10 = spec.configGenerationOf(host);
  if (digest10 !== digestOf(serializedUtf8)) {
    throw new Error(`self-check failed: oracle digest ${digest10} != local ${digestOf(serializedUtf8)}`);
  }
  return { digest10, serializedUtf8 };
}

// ---------------------------------------------------------------------------
// Literal input files (verbatim JSON text so -0 / \ud800 escapes stay literal)
// ---------------------------------------------------------------------------
const LITERAL_INPUTS = {
  "hash-c1a.json": `{"memMb":4096,"egress":{"policy":"allowlist","allowHosts":["a.com","b.com"],"vendor":{"color":"blue","size":3}}}`,
  "hash-c1b.json": `{"memMb":4096,"egress":{"vendor":{"color":"blue","size":3},"allowHosts":["a.com","b.com"],"policy":"allowlist"}}`,
  "hash-c2a.json": `{"egress":{"policy":"denylist","denyHosts":["bad.example"]}}`,
  "hash-c2b.json": `{"zzz":123,"egress":{"policy":"denylist","denyHosts":["bad.example"]}}`,
  "hash-c3a.json": `{"egress":{"policy":"allowlist","allowHosts":["pypi.org"]}}`,
  "hash-c3b.json": `{"egress":{"policy":"allowlist","allowHosts":["pypi.org"],"vendorTunable":true}}`,
  "hash-c5.json": `{"egress":{"policy":"none","ext":{"9":10,"10":20,"02":30}}}`,
  "hash-c6a.json": `{"egress":{"policy":"allowlist","allowHosts":["a.com","b.com"]}}`,
  "hash-c6b.json": `{"egress":{"policy":"allowlist","allowHosts":["b.com","a.com"]}}`,
  "hash-c7a.json": `{"egress":{"ext":{"café":1,"𝔱":"val"}}}`,
  "hash-c7b.json": `{"egress":{"ext":{"s":"a\\nb"}}}`,
  "hash-c7c.json": `{"egress":{"ext":{"s":"\\ud800"}}}`,
  "hash-c7d.json": `{"egress":{"ext":{"n1":1e21,"n2":3.14,"n3":-0,"n4":12345678901234567890,"n5":1e-7}}}`,
  "hash-c8.json": `{"egress":{"ext":{"":"blank","a":1,"b":2}}}`,
  "hash-c9.json": `{"egress":{"ext":{"𝔱":"v𝔶","a":"b"}}}`,
  "hash-c11.json": `{"egress":{"policy":"allowlist","ext":{"l1":{"l2":{"l3":[1,{"k":2}]},"x":[true,false]}}}}`,
};
for (const [name, text] of Object.entries(LITERAL_INPUTS)) {
  fs.writeFileSync(path.join(INPUTS_DIR, name), text, "utf8"); // parsed again below
}
const load = (name) => JSON.parse(fs.readFileSync(path.join(INPUTS_DIR, name), "utf8"));

// ---------------------------------------------------------------------------
// Base-fixture helpers
// ---------------------------------------------------------------------------
const X86_FILES = { "root.qcow2": "ROOT-X86-BYTES\n", "vmlinuz.bin": "VMLINUZ-X86\n", "initramfs.bin": "INITRD-X86\n" };
const ARM_FILES = { "root-arm64.qcow2": "ROOT-X86-BYTES\n", "vmlinuz-arm64.bin": "VMLINUZ-X86\n", "initramfs-arm64.bin": "INITRD-X86\n" };

function withBaseDir(files, fn) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "vb-capture-"));
  try {
    for (const [name, bytes] of Object.entries(files)) fs.writeFileSync(path.join(dir, name), bytes);
    return fn(dir);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
}
function baseVector(dir, arch) {
  const { hash, files } = registry.computeBaseHash(dir, arch);
  return { digest64: hash, files };
}

// ===========================================================================
// HASH-C1 — reordered ordinary egress keys => unchanged digest
// ===========================================================================
{
  const a = runConfig(load("hash-c1a.json"), true);
  const b = runConfig(load("hash-c1b.json"), true);
  if (a.digest10 !== b.digest10 || a.serializedUtf8 !== b.serializedUtf8) throw new Error("C1: reordered keys changed digest");
  record({
    recordId: "hash-c1-keyorder",
    contractIds: ["HASH-C1"],
    oracleSource: [{ path: "sandbox/src/core/spec.ts", lines: "155-189 (resolveHostConfig, configGenerationOf/stable)" }],
    title: "reordered ordinary egress keys with identical resolved values => unchanged config-generation digest",
    input: { a: load("hash-c1a.json"), b: load("hash-c1b.json") },
    expected: { digest10: a.digest10, serializedUtf8: a.serializedUtf8 },
    invariants: ["digest10 is first 12 hex of sha256(UTF-8(JSON.stringify(stable(host))))", "key insertion order of ordinary object members is not part of the digest input", "no domain separator in config-generation"],
  });
}

// ===========================================================================
// HASH-C2 — unknown top-level field omitted => unchanged digest
// ===========================================================================
{
  const a = runConfig(load("hash-c2a.json"), true);
  const b = runConfig(load("hash-c2b.json"), true);
  if (a.digest10 !== b.digest10 || a.serializedUtf8 !== b.serializedUtf8) throw new Error("C2: unknown top-level changed digest");
  record({
    recordId: "hash-c2-unknown-omitted",
    contractIds: ["HASH-C2", "CD-05"],
    oracleSource: [{ path: "sandbox/src/core/spec.ts", lines: "155-165 (resolveHostConfig drops unknown top-levels)" }],
    title: "unknown top-level config field omitted by HostConfig resolution => unchanged digest",
    input: { baseline: load("hash-c2a.json"), withExtra: load("hash-c2b.json") },
    expected: { digest10: a.digest10, serializedUtf8: a.serializedUtf8 },
    invariants: ["resolveHostConfig only reads known keys; extra top-level keys are ignored", "HostConfig is the digest input, not the raw config"],
  });
}

// ===========================================================================
// HASH-C3 — retained egress extension field changes digest
// ===========================================================================
{
  const a = runConfig(load("hash-c3a.json"), true);
  const b = runConfig(load("hash-c3b.json"), true);
  if (a.digest10 === b.digest10) throw new Error("C3: egress extension did not change digest");
  record({
    recordId: "hash-c3-egress-extension",
    contractIds: ["HASH-C3", "CD-05"],
    oracleSource: [{ path: "sandbox/src/core/spec.ts", lines: "155-165 (egress: cfg.egress ?? {} retained whole)" }],
    title: "retained egress extension field participates in the serialization => digest changes",
    input: { baseline: load("hash-c3a.json"), withVendorTunable: load("hash-c3b.json") },
    expected: { baseline: { digest10: a.digest10, serializedUtf8: a.serializedUtf8 }, withVendorTunable: { digest10: b.digest10, serializedUtf8: b.serializedUtf8 } },
    invariants: ["whole egress object is retained (egress: cfg.egress ?? {})", "unknown fields inside egress are part of the hash input"],
  });
}

// ===========================================================================
// HASH-C4 — object undefined omitted / null retained (JS-constructed)
// ===========================================================================
{
  const base = { schemaVersion: 1, accel: undefined, defaultMemMb: 4096, defaultSmp: 2, stopGraceMs: 120000, balloonFloorMb: 512 };
  const undef = runConfig({ ...base, egress: { policy: "none", x: undefined } }, false);
  const nul = runConfig({ ...base, egress: { policy: "none", x: null } }, false);
  if (undef.serializedUtf8.includes('"x"')) throw new Error("C4: undefined member leaked into serialization");
  if (!nul.serializedUtf8.includes('"x":null')) throw new Error("C4: null member missing from serialization");
  record({
    recordId: "hash-c4-undefined-null",
    contractIds: ["CD-05"],
    oracleSource: [{ path: "sandbox/src/core/spec.ts", lines: "175-189 (stable: if (val !== undefined) out[k] = stable(val))" }],
    title: "object member undefined is omitted, null is retained, in config-generation serialization",
    input: { constructed: "HostConfig with egress { policy:'none', x:undefined } vs { policy:'none', x:null } (construct-only, not reachable from strict JSON)" },
    expected: { undefinedMember: { digest10: undef.digest10, serializedUtf8: undef.serializedUtf8 }, nullMember: { digest10: nul.digest10, serializedUtf8: nul.serializedUtf8 } },
    invariants: ["undefined object value never appears in the serialization", "null object value is retained and serializes as null", "null !== undefined in the stable() guard"],
  });
}

// ===========================================================================
// HASH-C5 — integer-index keys enumerate before non-index keys
// ===========================================================================
{
  const c = runConfig(load("hash-c5.json"), true);
  const s = c.serializedUtf8;
  const i9 = s.indexOf('"9":10'), i10 = s.indexOf('"10":20'), i02 = s.indexOf('"02":30');
  if (!(i9 !== -1 && i10 !== -1 && i02 !== -1 && i9 < i10 && i10 < i02)) throw new Error(`C5: enumeration order wrong: ${s}`);
  record({
    recordId: "hash-c5-int-index",
    contractIds: ["HASH-C5"],
    oracleSource: [{ path: "sandbox/src/core/spec.ts", lines: "175-189 (stable sort + JSON.stringify integer-index hoist)" }],
    title: "integer-index object keys (9,10) enumerate before non-index keys (02) regardless of UTF-16 sort",
    input: { "egress.ext": { "9": 10, "10": 20, "02": 30 } },
    expected: { digest10: c.digest10, serializedUtf8: s },
    invariants: ["effective order = [canonical array-index keys ascending] ++ [remaining keys in UTF-16 default sort order]", "serialized shows \"9\":10,\"10\":20,\"02\":30 in that order", "a plain lexical sort (02,10,9) is NOT emitted"],
  });
}

// ===========================================================================
// HASH-C6 — arrays preserve order => reordering changes digest
// ===========================================================================
{
  const a = runConfig(load("hash-c6a.json"), true);
  const b = runConfig(load("hash-c6b.json"), true);
  if (a.digest10 === b.digest10) throw new Error("C6: reordered arrays did not change digest");
  record({
    recordId: "hash-c6-array-order",
    contractIds: ["HASH-C6"],
    oracleSource: [{ path: "sandbox/src/core/spec.ts", lines: "175-189 (stable: arrays map in place, never sorted)" }],
    title: "array element order is part of the hash input; arrays are never canonicalized",
    input: { forward: { "egress.allowHosts": ["a.com", "b.com"] }, reversed: { "egress.allowHosts": ["b.com", "a.com"] } },
    expected: { forward: { digest10: a.digest10, serializedUtf8: a.serializedUtf8 }, reversed: { digest10: b.digest10, serializedUtf8: b.serializedUtf8 } },
    invariants: ["array order preserved verbatim by stable() and JSON.stringify", "equal elements in different order => different digest"],
  });
}

// ===========================================================================
// HASH-C7 — unicode / escaping / numeric sub-cases
// ===========================================================================
{
  const sub = (name) => {
    const c = runConfig(load(`hash-c7${name}.json`), true);
    return { digest10: c.digest10, serializedUtf8: c.serializedUtf8 };
  };
  const a = sub("a"), b = sub("b"), c = sub("c"), d = sub("d");
  if (a.serializedUtf8.includes("\\u") && !a.serializedUtf8.includes("\\ud8")) throw new Error("C7a: valid non-ASCII must stay raw UTF-8");
  if (!b.serializedUtf8.includes("\\n")) throw new Error("C7b: control char must be escaped");
  if (!c.serializedUtf8.includes('\\ud800')) throw new Error("C7c: lone surrogate must re-escape to \\ud800");
  if (!d.serializedUtf8.includes('"n3":0') || !d.serializedUtf8.includes('"n1":1e+21') || !d.serializedUtf8.includes('"n5":1e-7')) {
    throw new Error(`C7d: numeric formatting wrong: ${d.serializedUtf8}`);
  }
  record({
    recordId: "hash-c7-unicode",
    contractIds: ["HASH-C7"],
    oracleSource: [{ path: "sandbox/src/core/spec.ts", lines: "175-189 (JSON.stringify escaping + V8 number formatting)" }],
    title: "V8 serialization edge bytes: raw non-ASCII vs \\uXXXX escapes, lone surrogates, numeric representation",
    input: { "a-nonascii-key": { "café": 1, "𝔱": "val" }, "b-control-escape": { "s": "a\\nb" }, "c-lone-surrogate": { "s": "\\ud800" }, "d-numeric": { "n1": "1e21", "n2": "3.14", "n3": "-0", "n4": "12345678901234567890", "n5": "1e-7" } },
    expected: { "nonascii-key": a, "control-escape": b, "lone-surrogate": c, numeric: d },
    invariants: ["printable non-ASCII and valid surrogate pairs stay raw UTF-8 (4 bytes for supplementary)", "lone surrogates re-escape to \\uXXXX (6 ASCII bytes)", "control chars <0x20 escape as \\b \\f \\n \\r \\t or \\u00XX", "V8 number formatting: -0 -> 0, 1e21 -> 1e+21, 1e-7 -> 1e-7 (shortest round-trip, exponent threshold V8-specific)"],
  });
}

// ===========================================================================
// HASH-C8 — blank-string key sorts first among non-index keys
// ===========================================================================
{
  const c = runConfig(load("hash-c8.json"), true);
  const s = c.serializedUtf8;
  if (!(s.indexOf('"":') !== -1 && s.indexOf('"":') < s.indexOf('"a":') && s.indexOf('"a":') < s.indexOf('"b":'))) {
    throw new Error(`C8: blank key order wrong: ${s}`);
  }
  record({
    recordId: "hash-c8-blank-key",
    contractIds: [],
    oracleSource: [{ path: "sandbox/src/core/spec.ts", lines: "175-189 (default UTF-16 sort: empty string first)" }],
    title: "blank-string key '' sorts before printable keys in the emitted order",
    input: { "egress.ext": { "": "blank", a: 1, b: 2 } },
    expected: { digest10: c.digest10, serializedUtf8: s },
    invariants: ["'' is a non-index key; sorts first in UTF-16 code-unit order"],
  });
}

// ===========================================================================
// HASH-C9 — surrogate-pair keys sort by UTF-16 code units, stay raw in output
// ===========================================================================
{
  const c = runConfig(load("hash-c9.json"), true);
  const s = c.serializedUtf8;
  if (!s.includes("𝔱") || !s.includes("v𝔶")) throw new Error(`C9: supplementary chars must stay raw: ${s}`);
  if (!(s.indexOf('"a"') < s.indexOf('"𝔱"'))) throw new Error(`C9: UTF-16 sort order wrong: ${s}`);
  record({
    recordId: "hash-c9-surrogate-key",
    contractIds: [],
    oracleSource: [{ path: "sandbox/src/core/spec.ts", lines: "175-189 (default sort compares UTF-16 code units)" }],
    title: "supplementary-plane keys sort by UTF-16 code units (after BMP keys) and serialize raw as 4-byte UTF-8",
    input: { "egress.ext": { "𝔱": "v𝔶", a: "b" } },
    expected: { digest10: c.digest10, serializedUtf8: s },
    invariants: ["key sort is by UTF-16 code units, not code points", "valid surrogate pairs are raw UTF-8 in output, never \\uXXXX"],
  });
}

// ===========================================================================
// HASH-C10 — array undefined serializes as null (JS-constructed)
// ===========================================================================
{
  const base = { schemaVersion: 1, accel: undefined, defaultMemMb: 4096, defaultSmp: 2, stopGraceMs: 120000, balloonFloorMb: 512 };
  const arrNull = runConfig({ ...base, egress: { policy: "none", arr: [null, 1] } }, false);
  const arrUndef = runConfig({ ...base, egress: { policy: "none", arr: [undefined, 1] } }, false);
  if (arrNull.serializedUtf8 !== arrUndef.serializedUtf8 || !arrNull.serializedUtf8.includes("[null,1]")) {
    throw new Error(`C10: array undefined behavior wrong: ${arrNull.serializedUtf8} vs ${arrUndef.serializedUtf8}`);
  }
  record({
    recordId: "hash-c10-array-undefined",
    contractIds: [],
    oracleSource: [{ path: "sandbox/src/core/spec.ts", lines: "175-189 (arrays bypass the undefined guard; JSON.stringify renders undefined elements as null)" }],
    title: "array member undefined serializes as null (distinct from object-undefined omission)",
    input: { constructed: "egress.arr = [null,1] vs [undefined,1] (construct-only)" },
    expected: { nullMember: arrNull, undefinedMember: arrUndef, serializedUtf8: arrNull.serializedUtf8, digest10: arrNull.digest10 },
    invariants: ["array undefined is NOT omitted (stable() arrays bypass the guard)", "JSON.stringify([undefined]) => [null]"],
  });
}

// ===========================================================================
// HASH-C11 — deep egress extension participates at every level
// ===========================================================================
{
  const c = runConfig(load("hash-c11.json"), true);
  record({
    recordId: "hash-c11-deep-egress",
    contractIds: [],
    oracleSource: [{ path: "sandbox/src/core/spec.ts", lines: "175-189 (stable recursion)" }],
    title: "stable() recurses the whole retained egress subtree; deep extension fields sort at every level",
    input: load("hash-c11.json"),
    expected: { digest10: c.digest10, serializedUtf8: c.serializedUtf8 },
    invariants: ["nested objects are rebuilt/sorted recursively", "nested arrays preserve order recursively"],
  });
}

// ===========================================================================
// HASH-C12 — numeric reachability probes (constructed)
// ===========================================================================
{
  const base = { schemaVersion: 1, accel: undefined, defaultMemMb: 4096, defaultSmp: 2, stopGraceMs: 120000, balloonFloorMb: 512 };
  const c = runConfig({ ...base, egress: { inf: JSON.parse("1e999"), negzero: JSON.parse("-0"), zero: 0, exp: 1e21, tiny: 1e-7 } }, false);
  const s = c.serializedUtf8;
  if (!s.includes('"inf":null')) throw new Error(`C12: Infinity must serialize as null: ${s}`);
  if (!s.includes('"negzero":0')) throw new Error(`C12: -0 must serialize as 0: ${s}`);
  record({
    recordId: "hash-c12-numeric-reachability",
    contractIds: [],
    oracleSource: [{ path: "sandbox/src/core/spec.ts", lines: "175-189 (nonfinite -> null; -0 -> 0; 1e21 -> 1e+21)" }],
    title: "nonfinite and signed-zero formatting probes (JSON.parse('-0') and JSON.parse('1e999') -> Infinity are reachable from crafted JSON text)",
    input: { constructed: "egress { inf: JSON.parse('1e999'), negzero: JSON.parse('-0'), zero: 0, exp: 1e21, tiny: 1e-7 }" },
    expected: { digest10: c.digest10, serializedUtf8: s },
    invariants: ["JSON.parse('1e999') === Infinity in V8; stringify renders nonfinite as null", "JSON.parse('-0') preserves -0; stringify renders it as 0", "1e21 renders as 1e+21; 1e-7 as 1e-7"],
    notes: `${ORACLE_NOTE} Reachability RESOLVED by this capture: crafted JSON text JSON.parse can produce Infinity and -0, so a Rust serializer must handle nonfinite (as null) and -0 (as 0) even for file-loaded config.`,
  });
}

// ===========================================================================
// HASH-B1 — arch domain prefix changes 64-hex digest from identical bytes
// ===========================================================================
{
  let x86, arm;
  withBaseDir(X86_FILES, (d) => { x86 = baseVector(d, "x86_64"); });
  withBaseDir(ARM_FILES, (d) => { arm = baseVector(d, "aarch64"); });
  if (x86.digest64 === arm.digest64) throw new Error("B1: arch domain did not change digest");
  record({
    recordId: "hash-b1-arch-domain",
    contractIds: ["HASH-B1"],
    oracleSource: [{ path: "sandbox/src/core/registry.ts", lines: "47-93 (archSuffix, baseFiles, computeBaseHash)" }],
    title: "same file bytes under arch=x86_64 vs aarch64 produce different 64-hex digests (valencebox-base-v1\\n<arch>\\n domain prefix)",
    input: { files: X86_FILES, aarch64SourceNames: Object.keys(ARM_FILES) },
    expected: { x86_64: x86, aarch64: arm },
    invariants: ["domain prefix valencebox-base-v1\\n<arch>\\n", "aarch64 sources root-arm64.qcow2 etc. normalize to root.qcow2 dst", "emission order fixed root.qcow2, vmlinuz.bin, initramfs.bin as <dst>\\n<hash>\\n"],
  });
}

// ===========================================================================
// HASH-B2 — one-byte change changes digest; restore returns baseline
// ===========================================================================
{
  let v1, v2, v3;
  withBaseDir(X86_FILES, (d) => { v1 = baseVector(d, "x86_64"); });
  withBaseDir({ ...X86_FILES, "root.qcow2": "ROOT-X86-BYTES!" }, (d) => { v2 = baseVector(d, "x86_64"); });
  withBaseDir(X86_FILES, (d) => { v3 = baseVector(d, "x86_64"); });
  if (v1.digest64 !== v3.digest64 || v1.digest64 === v2.digest64) throw new Error("B2: byte-flip/restore semantics wrong");
  record({
    recordId: "hash-b2-byte-flip",
    contractIds: ["HASH-B2"],
    oracleSource: [{ path: "sandbox/src/core/registry.ts", lines: "61-93 (sha256File streaming, computeBaseHash)" }],
    title: "one changed byte in root.qcow2 changes the digest; restoring the byte restores the digest",
    input: { v1: X86_FILES["root.qcow2"], v2: "ROOT-X86-BYTES!", v3: X86_FILES["root.qcow2"] },
    expected: { v1, v2, v3 },
    invariants: ["full byte content of the 3 fixed files is the input (1 MiB streaming sha256)", "digest is deterministic over bytes only (timestamps not inputs)"],
  });
}

// ===========================================================================
// HASH-B3 — name/order association matters (swap contents across dsts)
// ===========================================================================
{
  let baseline, swapRV, swapRI;
  withBaseDir(X86_FILES, (d) => { baseline = baseVector(d, "x86_64"); });
  withBaseDir({ "root.qcow2": X86_FILES["vmlinuz.bin"], "vmlinuz.bin": X86_FILES["root.qcow2"], "initramfs.bin": X86_FILES["initramfs.bin"] }, (d) => { swapRV = baseVector(d, "x86_64"); });
  withBaseDir({ "root.qcow2": X86_FILES["initramfs.bin"], "vmlinuz.bin": X86_FILES["vmlinuz.bin"], "initramfs.bin": X86_FILES["root.qcow2"] }, (d) => { swapRI = baseVector(d, "x86_64"); });
  const set = new Set([baseline.digest64, swapRV.digest64, swapRI.digest64]);
  if (set.size !== 3) throw new Error("B3: swapped contents must produce 3 distinct digests");
  record({
    recordId: "hash-b3-name-order",
    contractIds: ["HASH-B3"],
    oracleSource: [{ path: "sandbox/src/core/registry.ts", lines: "52-93 (fixed dst order root, vmlinuz, initramfs with per-file bytes)" }],
    title: "which normalized dst carries which bytes is part of the digest; fixed emission order pins association",
    input: { baseline: X86_FILES, swapRootVmlinuz: { "root.qcow2": "VMLINUZ-X86\\n", "vmlinuz.bin": "ROOT-X86-BYTES\\n", "initramfs.bin": "INITRD-X86\\n" }, swapRootInitramfs: { "root.qcow2": "INITRD-X86\\n", "vmlinuz.bin": "VMLINUZ-X86\\n", "initramfs.bin": "ROOT-X86-BYTES\\n" } },
    expected: { baseline, swapRootVmlinuz: swapRV, swapRootInitramfs: swapRI },
    invariants: ["digest input is <dst>\\n<file sha256>\\n in fixed order root.qcow2, vmlinuz.bin, initramfs.bin", "swapping bytes between dsts changes the digest even though the byte multiset is identical"],
  });
}

// ===========================================================================
// HASH-B4 — computeBaseHash ignores manifests entirely
// ===========================================================================
{
  let without, withManifest;
  withBaseDir(X86_FILES, (d) => { without = baseVector(d, "x86_64"); });
  withBaseDir(X86_FILES, (d) => {
    const { hash, files } = registry.computeBaseHash(d, "x86_64");
    const reordered = { "initramfs.bin": files["initramfs.bin"], "root.qcow2": files["root.qcow2"], "vmlinuz.bin": files["vmlinuz.bin"] };
    fs.writeFileSync(path.join(d, "base-manifest.json"), JSON.stringify({ version: "1.0.0", hash, files: reordered }));
    withManifest = baseVector(d, "x86_64");
  });
  if (without.digest64 !== withManifest.digest64) throw new Error("B4: manifest file must not affect computeBaseHash");
  record({
    recordId: "hash-b4-manifest-independent",
    contractIds: ["HASH-B4"],
    oracleSource: [{ path: "sandbox/src/core/registry.ts", lines: "81-93 (computeBaseHash reads only the 3 base files)" }],
    title: "base-manifest.json content (even reordered files maps) is not an input to computeBaseHash",
    input: { fileSet: X86_FILES, manifest: { version: "1.0.0", files: "reordered per-file map" } },
    expected: { withoutManifest: without, withManifest: withManifest },
    invariants: ["computeBaseHash reads only root.qcow2, vmlinuz.bin, initramfs.bin", "manifest presence/content does not change the base digest"],
  });
}

// ===========================================================================
// hash-upgrade-shortcut — baseUpgradeHint manifest shortcut + fallbacks
// ===========================================================================
{
  const imagesDir = fs.mkdtempSync(path.join(os.tmpdir(), "vb-images-"));
  const basesDir = fs.mkdtempSync(path.join(os.tmpdir(), "vb-bases-"));
  try {
    for (const [name, bytes] of Object.entries(X86_FILES)) fs.writeFileSync(path.join(imagesDir, name), bytes);
    const { hash: realHash, files } = registry.computeBaseHash(imagesDir, "x86_64");
    // current images manifest with reordered files key order
    const curFilesReordered = { "initramfs.bin": files["initramfs.bin"], "vmlinuz.bin": files["vmlinuz.bin"], "root.qcow2": files["root.qcow2"] };
    fs.writeFileSync(path.join(imagesDir, "base-manifest.json"), JSON.stringify({ version: "2.0.0", files: curFilesReordered }));
    // prev manifest with yet another key order
    const prevFilesReordered = { "vmlinuz.bin": files["vmlinuz.bin"], "root.qcow2": files["root.qcow2"], "initramfs.bin": files["initramfs.bin"] };
    const baseDir = path.join(basesDir, realHash);
    fs.mkdirSync(baseDir, { recursive: true });
    fs.writeFileSync(path.join(baseDir, "base-manifest.json"), JSON.stringify({ version: "1.0.0", files: prevFilesReordered }));
    const bogusHash = "f".repeat(64);
    const bogusDir = path.join(basesDir, bogusHash);
    fs.mkdirSync(bogusDir, { recursive: true });
    fs.writeFileSync(path.join(bogusDir, "base-manifest.json"), JSON.stringify({ version: "1.0.0", files: prevFilesReordered }));
    const equalCase = registry.baseUpgradeHint(imagesDir, basesDir, "x86_64", realHash); // same maps? no (order differs) -> full rehash -> equal -> undefined
    const diffCase = registry.baseUpgradeHint(imagesDir, basesDir, "x86_64", bogusHash); // -> 1.0.0 -> 2.0.0
    const missingCase = (() => {
      const im2 = fs.mkdtempSync(path.join(os.tmpdir(), "vb-images2-"));
      try {
        fs.writeFileSync(path.join(im2, "vmlinuz.bin"), X86_FILES["vmlinuz.bin"]);
        fs.writeFileSync(path.join(im2, "initramfs.bin"), X86_FILES["initramfs.bin"]);
        return registry.baseUpgradeHint(im2, basesDir, "x86_64", realHash); // root.qcow2 missing -> undefined
      } finally { fs.rmSync(im2, { recursive: true, force: true }); }
    })();
    if (equalCase !== undefined) throw new Error(`shortcut: equal real hash must yield undefined, got ${equalCase}`);
    if (diffCase !== "1.0.0 → 2.0.0") throw new Error(`shortcut diff case wrong: ${diffCase}`);
    if (missingCase !== undefined) throw new Error(`shortcut missing-source must yield undefined, got ${missingCase}`);
    record({
      recordId: "hash-upgrade-shortcut",
      contractIds: ["HASH-B4"],
      oracleSource: [{ path: "sandbox/src/core/registry.ts", lines: "118-145 (baseUpgradeHint: stringify-compare shortcut, computeBaseHash fallback, integrity-only)" }],
      title: "baseUpgradeHint manifest shortcut is an order-sensitive string compare; misses degrade to full rehash or integrity-only",
      input: { prevFilesOrder: ["vmlinuz.bin", "root.qcow2", "initramfs.bin"], curFilesOrder: ["initramfs.bin", "vmlinuz.bin", "root.qcow2"], baseHashEq: realHash, baseHashDiff: bogusHash },
      expected: { reorderedMapsWithEqualRealHash: String(equalCase), reorderedMapsWithBogusHash: diffCase, missingSourceFile: String(missingCase) },
      invariants: ["shortcut compares JSON.stringify(prev.files) === JSON.stringify(cur.files) (order-sensitive)", "reordered maps MISS the shortcut and fall back to computeBaseHash — never a false 'no change'", "unresolvable images degrade to undefined (integrity-only at the caller)", "hint format '<prev.version> → <cur.version>', else '<hash12> → <hash12>'"],
    });
  } finally {
    fs.rmSync(imagesDir, { recursive: true, force: true });
    fs.rmSync(basesDir, { recursive: true, force: true });
  }
}

// ===========================================================================
// hash-verify-path — verifyBaseImage cheap self-attestation reasons
// ===========================================================================
{
  const basesDir = fs.mkdtempSync(path.join(os.tmpdir(), "vb-verify-"));
  try {
    const norm = (s) => (s || "").split(basesDir).join("<basesDir>");
    let valid;
    withBaseDir(X86_FILES, (d) => { valid = baseVector(d, "x86_64"); });
    const h = valid.digest64;
    const mk = (dir, hasRoot, manifestText) => {
      const d = path.join(basesDir, dir);
      fs.mkdirSync(d, { recursive: true });
      if (hasRoot) fs.writeFileSync(path.join(d, "root.qcow2"), X86_FILES["root.qcow2"]);
      if (manifestText !== null) fs.writeFileSync(path.join(d, "base-manifest.json"), manifestText);
    };
    mk(h, true, JSON.stringify({ version: "1.0.0", hash: h, files: valid.files }));
    mk("e".repeat(64), true, JSON.stringify({ version: "1.0.0", hash: "b".repeat(64) }));
    mk("d".repeat(64), false, JSON.stringify({ version: "1.0.0", hash: "d".repeat(64) }));
    mk("c".repeat(64), true, "{ not json");
    const okCase = registry.verifyBaseImage(basesDir, h);
    const badHashCase = registry.verifyBaseImage(basesDir, "xyz");
    const missingRootCase = registry.verifyBaseImage(basesDir, "d".repeat(64));
    const mismatchCase = registry.verifyBaseImage(basesDir, "e".repeat(64));
    const unreadableCase = registry.verifyBaseImage(basesDir, "c".repeat(64));
    if (!okCase.ok || badHashCase.ok || missingRootCase.ok || mismatchCase.ok || unreadableCase.ok) throw new Error("verifyBaseImage cases wrong");
    record({
      recordId: "hash-verify-path",
      contractIds: [],
      oracleSource: [{ path: "sandbox/src/core/registry.ts", lines: "157-172 (verifyBaseImage)" }],
      title: "verifyBaseImage is a cheap self-attestation (hash-shape + root exists + manifest hash equals), never a content rehash",
      input: { validHashDir: h, badHashArg: "xyz", missingRootDir: "d" + "d".repeat(63), hashMismatchDir: "e" + "e".repeat(63), unreadableManifestDir: "c" + "c".repeat(63) },
      expected: {
        valid: { ok: okCase.ok, reason: null },
        badHash: { ok: badHashCase.ok, reason: norm(badHashCase.reason) },
        missingRoot: { ok: missingRootCase.ok, reason: norm(missingRootCase.reason) },
        manifestMismatch: { ok: mismatchCase.ok, reason: norm(mismatchCase.reason) },
        manifestUnreadable: { ok: unreadableCase.ok, reason: norm(unreadableCase.reason) },
      },
      invariants: ["non-64-hex hash rejected with exact reason text", "missing root.qcow2 rejected with '<dir>/root.qcow2 missing'", "manifest.hash !== hash rejected with 'base manifest hash mismatch in <dir>'", "unreadable manifest rejected with 'base manifest unreadable in <dir>: <err>'", "no file content is hashed here (doctor's job)"],
      assertKind: "normalized",
      notes: `${ORACLE_NOTE} Reason strings embed the bases dir path; normalized to <basesDir>. The trailing V8 parse-error detail in manifestUnreadable is V8-version-specific; Rust must reproduce the 'base manifest unreadable in <dir>: ' prefix.`,
    });
  } finally {
    fs.rmSync(basesDir, { recursive: true, force: true });
  }
}

// ===========================================================================
// HASH-B5 — empty files
// ===========================================================================
{
  let ae, mixed;
  withBaseDir({ "root.qcow2": "", "vmlinuz.bin": "", "initramfs.bin": "" }, (d) => { ae = baseVector(d, "x86_64"); });
  withBaseDir({ "root.qcow2": "", "vmlinuz.bin": "VMLINUZ-X86\n", "initramfs.bin": "INITRD-X86\n" }, (d) => { mixed = baseVector(d, "x86_64"); });
  record({
    recordId: "hash-b5-empty-files",
    contractIds: ["HASH-B5"],
    oracleSource: [{ path: "sandbox/src/core/registry.ts", lines: "61-93 (streaming sha256 handles 0-length reads; fixed 3-file set required)" }],
    title: "empty files hash as sha256 of zero bytes; all-empty and mixed sets produce stable digests",
    input: { allEmpty: { "root.qcow2": "", "vmlinuz.bin": "", "initramfs.bin": "" }, mixed: { "root.qcow2": "", "vmlinuz.bin": "VMLINUZ-X86\\n", "initramfs.bin": "INITRD-X86\\n" } },
    expected: { allEmpty: ae, mixed: mixed },
    invariants: ["sha256 of empty input is e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855", "missing file => computeBaseHash throws 'base source missing: <path>' (all three files always required)"],
  });
}

// ---------------------------------------------------------------------------
// Summary + schema sanity
// ---------------------------------------------------------------------------
{
  const files = fs.readdirSync(RECORDS_DIR).filter((f) => f.endsWith(".json"));
  const schema = JSON.parse(fs.readFileSync(path.join(FIXTURES, "schema", "corpus-record.schema.json"), "utf8"));
  const required = schema.required;
  let bad = 0;
  for (const f of files) {
    const rec = JSON.parse(fs.readFileSync(path.join(RECORDS_DIR, f), "utf8"));
    for (const k of required) if (!(k in rec)) { console.error(`MISSING ${k} in ${f}`); bad++; }
    for (const k of Object.keys(rec)) if (!(k in schema.properties)) { console.error(`UNKNOWN FIELD ${k} in ${f}`); bad++; }
    if (rec.expected === null) { console.error(`expected still null in ${f}`); bad++; }
    for (const [k, v] of Object.entries(rec.expected || {})) {
      if (v && typeof v === "object" && typeof v.digest10 === "string" && v.digest10.length !== 12) { console.error(`bad digest10 length in ${f}:${k}`); bad++; }
      if (v && typeof v === "object" && typeof v.digest64 === "string" && v.digest64.length !== 64) { console.error(`bad digest64 length in ${f}:${k}`); bad++; }
    }
  }
  console.log(`records: ${files.length}, schema issues: ${bad}`);
  if (bad) process.exit(1);
  console.log(`commit: ${COMMIT}; node: ${NODE_VERSION}`);
}
