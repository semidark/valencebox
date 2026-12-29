# Hash-input boundary and M0/M1 hash-compatibility specification

**Status:** M0/M1 boundary specification for the direct TypeScript→Rust
replacement. This document pins the *hash-input serialization semantics* Rust
must reproduce and the *oracle-capture procedure* and *fixture matrix* that
must be executed during the authorized M0 capture step. It does **not** run
any capture, does not execute Node/cargo, does not start a VM, does not touch
`sandbox/src`, `sandbox/test`, `sandbox/guest`, or `engine-rs/`, and commits
**no** hash vector. All digest values below are marked **UNRESOLVED-CAPTURE**;
they are obtained solely from the TS oracle, never invented.

**Authority:** `PLAN.md` §8 (M0/M1 authorization row, 2026-12-22 owner scope),
`PLAN.md` §2 M0/M1 rows, `contracts.md` §4 "Hash compatibility fixtures (M0
specification)", `RUST-STANDARDS.md` RS-01/RS-12. Read with `contracts.md` §4
and `ARCHITECTURE.md`.

---

## 1. Scope and ground rules

This document covers **two hash-input boundaries** only:

- **Config generation** (`sandbox/src/core/spec.ts:175-189`,
  `resolveHostConfig` at `spec.ts:155-165`): the 12-hex `configGeneration`
  digest.
- **Base hash** (`sandbox/src/core/registry.ts:52-93`): the 64-hex base-image
  digest.

Out of scope here: every other metadata/serialization format (those are
covered by other boundary specs and `contracts.md` §4 item 4). No crate design
is proposed; §6 states only the *layering* rule (pure in-memory hashing lives
in the model/transform crate library; file I/O does not).

Three ground rules inherited from the planning docs:

1. **Oracle over assumption.** JS `JSON.stringify`/`Object.keys`/`sort()`
   behavior is V8-specific. Rust must reproduce the *same serialized bytes*
   **and** the same digest. Do not assume a Rust JSON serializer or a Rust
   BTree-map equals JS behavior; the fixtures pin them.
2. **Captured vectors, not distinct-inputs.** "A ≠ B" is necessary but not
   sufficient (contracts.md §4: not a mathematically guaranteed anti-collision
   guard). Every fixture records exact oracle digests that Rust recompute must
   equal **and** exact serialized hash-input bytes where the fixture pins a
   formatting/enumeration property. See §3.
3. **No invented values.** Any digest, serialized string, or `files` map below
   that I have not produced from the oracle is `UNRESOLVED-CAPTURE`.

---

## 2. Config-generation hash-input serialization semantics

### 2.1 The recipe (verbatim from source)

`spec.ts:175-189`:

```ts
export function configGenerationOf(host: HostConfig): string {
  const stable = (v: unknown): unknown => {
    if (Array.isArray(v)) return v.map(stable);
    if (v && typeof v === "object") {
      const out: Record<string, unknown> = {};
      for (const k of Object.keys(v as object).sort()) {
        const val = (v as Record<string, unknown>)[k];
        if (val !== undefined) out[k] = stable(val);
      }
      return out;
    }
    return v;
  };
  return crypto.createHash("sha256").update(JSON.stringify(stable(host))).digest("hex").slice(0, 12);
}
```

`resolveHostConfig` (`spec.ts:155-165`) builds the `HostConfig` that is
digested:

```ts
return {
  schemaVersion: HOST_CONFIG_VERSION,   // 1
  accel: cfg.accel,                     // passthrough, may be undefined
  defaultMemMb: cfg.memMb ?? 4096,
  defaultSmp: cfg.smp ?? 2,
  stopGraceMs: resolveStopGraceMs(cfg),
  balloonFloorMb: cfg.balloonFloorMb ?? DEFAULT_BALLOON_FLOOR_MB,
  egress: cfg.egress ?? {},             // whole egress object retained
};
```

The applicable pipeline for a captured config fixture is therefore:

```
raw JSON (SandboxAppConfig) → resolveHostConfig() → configGenerationOf() → 12-hex digest
```

The digest input is `JSON.stringify(stable(host))`: **compact JSON, no
whitespace, UTF-8 encoded** when fed to SHA-256. There is **no domain
separator** (contracts.md §4).

### 2.2 Key ordering — definitive rule (the crux)

Two JS mechanisms interact. The `stable()` recursion does **not** control the
final emitted key order by itself:

1. **`stable()` object rebuild** — iterates `Object.keys(v).sort()`.
   - `Object.keys` returns own enumerable string keys in *ordinary own-property
     order* (integer indices ascending, then string keys in insertion order).
   - `Array.prototype.sort()` with **no comparator** sorts those key strings in
     **UTF-16 code-unit lexicographic order** (default sort; **not** code-point
     order, **not** insertion order, **not** numeric order).
   - It inserts into `out` in that sorted order. This sets the *insertion
     order* of the rebuilt object.
2. **`JSON.stringify(out)`** re-enumerates `out`'s own enumerable string keys
   in ordinary own-property order:
   - integer-index string keys (canonical array-index keys, `0` ≤ n < 2³²−1),
     **ascending numeric** order;
   - then all remaining string keys in **insertion order** (= the sorted order
     from `stable()`).

**Effective serialized key order** = [canonical array-index keys, ascending
numeric] then [all other keys, default UTF-16 sort order].

This is precisely what HASH-C5 pins: keys `"9"`, `"10"`, `"02"`. Sort order is
`["02","10","9"]`; but `"9"` and `"10"` are canonical indices, so the final
serialization emits `"9","10","02"`. Rust must reproduce both phases; a Rust
`BTreeMap::iter()` or a plain insertion-ordered JSON build will **not** match
unless it implements the two-phase rule.

> **Boundary note for Rust:** do not reproduce JS `Object.keys` enumeration
> order for the non-index keys. Only the **final emitted order** matters to the
> digest, and it is fully determined by the default-sort comparator plus the
> integer-index hoist. A Rust implementation must order emitted keys as:
> (integer-index keys ascending) ++ (remaining keys as-computed-by-a
> UTF-16-code-unit-aware sort). The equivalent of `Object.keys(v).sort()` for
> the *non-index* keys is a lexicographic byte sort over their UTF-16 code units
> (see §2.6 re surrogates).

### 2.3 Array ordering

`stable()` uses `v.map(stable)` and `JSON.stringify` preserves array element
order. **Arrays are never sorted or canonicalized** (HASH-C6). Array order is
part of the hash input.

### 2.4 `undefined` vs `null` vs nonfinite

- **Object member `undefined`** is **omitted** (`if (val !== undefined)`, so it
  never appears in `out` and cannot appear in the serialization). HASH-C4.
- **Object member `null`** is **retained** and serializes as `null`. `null` is
  not `undefined`, so it passes the guard. HASH-C4.
- **Array member `undefined`** is **not omitted** by `stable()` (arrays bypass
  the `undefined` guard) and `JSON.stringify([...undefined])` serializes it as
  `null`. This is deliberately distinct from object-`undefined` omission.
  Reaching array-`undefined` requires construction inside JS (see §4 edge
  C-EDGE-2); it cannot come from a strict-JSON file.
- **Nonfinite (`NaN`, `±Infinity`)** are not valid JSON literals. In
  `JSON.stringify` they serialize as `null`. Per PLAN/contracts scope, their
  reachability from *file-loaded* config is **out of scope for the acceptance
  path**, but a Rust port must still not panic if one is ever handed such a
  value from a constructed object. `JSON.parse("1e999")` can produce `Infinity`
  in V8 (annotation only; not an asserted file-load expectation).

### 2.5 Number formatting

`JSON.stringify` formats finite numbers with ECMA-262's number-to-string
(shortest round-trip, V8 `%NumberToString%`). Examples verified by V8
convention (each still a **capture** item, not asserted here): a whole integer
like `4096` → `"4096"`; `-0` → `"0"`; `100000000000000000000` (`1e21`) →
`"1e+21"`; `3.14` → `"3.14"`; `0.0000001` → `"1e-7"` (not `0.0000001`). The
exact thresholds at which V8 switches from decimal to exponent form, and the
exponent's leading-zero/sign format, are **V8-specific and must be captured**
(HASH-C7 numeric sub-cases). Rust's default `f64` `Display`/`{}` formatting is
**not** guaranteed to match; use the captured algorithm expectations.

Numbers reachable from a strict-JSON file: any finite IEEE-754 double,
including `-0`, large exponents, and non-integral values. So numeric formatting
is squarely a file-loaded-config input.

### 2.6 Unicode, escaping, lone surrogates

`JSON.stringify` (no replacer) escapes **only**:

- `"` → `\"` and `\` → `\\`;
- control characters `<0x20` → `\b` `\f` `\n` `\r` `\t`, all other
  `u00XX`/`u000X` low-nibble forms;
- an **isolated/lone surrogate** → `\uXXXX` (6 ASCII chars in the output
  string). (This is V8's well-formed-stringify behavior.)

It does **not** escape printable non-ASCII or valid surrogate pairs: an emoji
(`U+1F600`, a valid surrogate pair) is emitted raw and then encoded to UTF-8
(4 bytes here) when the string is fed to SHA-256. The hash input is the **UTF-8
encoding of the JSON.stringify output string**.

Consequences for Rust:

- JSON output bytes = UTF-8 of `JSON.stringify(stable(host))`. Non-ASCII is
  **raw UTF-8**, not `\uXXXX`-escaped, except lone surrogates.
- **Lone surrogates are reachable from a file-loaded config** *via an escape
  sequence in the source JSON*: `JSON.parse("...\"\\ud800\"...")` yields a JS
  string containing a lone surrogate, and `JSON.stringify` re-escapes it to a
  literal `"\ud800"` (6 ASCII bytes) in the output. This round-trips exactly and
  is therefore a legitimate corner to pin (HASH-C7 unicode-escape sub-case).
- **Valid surrogate pairs must stay raw**, and key comparison/sorting for lone
  surrogates is by **UTF-16 code units**, not by code points.

### 2.7 `JSON.parse` → reserialize round-trip guarantee

Because `stable()` only (a) re-sorts object keys, (b) omits `undefined` object
members, (c) preserves array order, and (d) passes through every non-object
value unchanged, then applies `JSON.stringify`, the whole pipeline is a
parse-stable, order-stabilized reserialization. For a config obtained by
`JSON.parse` of a valid JSON file:

- Round-trips exactly (no lossy float decimal change, no rearrangement of
  array order, no invented fields), **up to** object-key reordering and
  `undefined`-omission (which can't occur from strict JSON anyway).
- LU 2.5's float formatting is the only lossy-looking step, but V8's
  shortest-round-trip is precisely reversible, so parse→reserialize of any
  finite JSON number reproduces the same bytes V8 produces → same digest.

Rust must reproduce **the serialized bytes**, so it should implement the
equivalent of (default-sort + integer-index hoist + JS number formatting +
JS escaping) and then standard UTF-8 SHA-256.

---

## 3. TS-oracle capture procedure

Executed **later** during the authorized M0 capture step only. It is a bounded,
documented invocation against static fixtures; it never starts a VM, never
touches staged resources, and never writes outside `docs/rewrite/fixtures/`.

### 3.1 Invocation

A single Node footnote script run through the existing TS toolchain, e.g.:

```sh
cd sandbox
npx tsx ../docs/rewrite/fixtures/capture.mts        # or node dist/... after npm run build
```

The script imports the **undisturbed TS oracles**: `resolveHostConfig` and
`configGenerationOf` from `sandbox/src/core/spec.ts`; `computeBaseHash` from
`sandbox/src/core/registry.ts`. It must run against the **same git commit**
recorded in the header (see §3.3). No production engine entry is imported; only
the two pure/reproducible functions.

### 3.2 What it does

For each fixture:

1. Reads a static input JSON from `docs/rewrite/fixtures/inputs/*.json`
   (committed, deterministic, disallowed from reading non-deterministic or VM
   data).
2. For **config** fixtures: `resolveHostConfig(raw)` then
   `configGenerationOf(host)`; also `JSON.stringify(stable(host))` captured as
   `serialized` bytes (UTF-8) when the fixture pins enumeration/formatting.
3. For **base** fixtures: writes a fresh temp source dir under an isolated
   scratch path **only** (never into `resources/`, `images/`, a VM dir, or any
   staged/base path) containing the fixture's declared file bytes, calls
   `computeBaseHash(sourceDir, arch)`, records `{ hash, files }`, then deletes
   the temp dir.
4. Writes one record JSON per fixture to `docs/rewrite/fixtures/captures/`.

### 3.3 Output recording format (opaque capture vectors)

`docs/rewrite/fixtures/captures/*.json`, one file per fixture:

```jsonc
{
  "fixture": "HASH-C5",
  "kind": "config",                        // "config" | "base"
  "oracle": {
    "entry": "sandbox/src/core/spec.ts",   // file read
    "commit": "<hex>",                     // git HEAD at capture time
    "node": "<node version>",              // V8 number/escape behavior is version-sensitive
  },
  "protocol": "config-generation",         // resolveHostConfig -> configGenerationOf
  "input": { /* the resolved/raw values this fixture was captured from */ },
  "digest10": "<captured 12-hex, NEVER invented>",      // config fixtures
  "serializedUtf8": "<exact bytes of JSON.stringify(stable(host))>", // when pinned
  "digest64": "<captured 64-hex, NEVER invented>",      // base fixtures
  "files": { "root.qcow2": "<hex>", "vmlinuz.bin": "...", "initramfs.bin": "..." },
  "note": "define what invariant this pins and any reachability caveats"
}
```

The `oracle.commit`/`oracle.node` line is mandatory: JS serialization depends on
the V8 version. The capture script must fail loudly if digest/serialized values
are missing, so a partial capture file is never mistaken for a good vector.

### 3.4 Comparison contract (Rust acceptance)

- For every captured fixture, Rust recompute of the same input must yield the
  **identical** captured digest (`digest10` for config, `digest64` for base),
  and must yield identical `serializedUtf8` for the fixtures that pin it.
- Equal-digest assertions (e.g. "reordered input → same digest") are not enough
  on their own: each such displacement must additionally equal a *captured*
  digest value so collisions cannot hide a serializer mismatch.
- Distinct-input assertions (e.g. "changed byte → different digest") are
  recorded for documentation and regression value but are **not** the M0
  acceptance criterion; the positive equality against the captured vector is.

---

## 4. Fixture matrix (executable specs)

Each row lists the **input shape**, the **invariant** it pins, and any
**oracle procedure**. Every digest is `UNRESOLVED-CAPTURE` — obtain from the
TS oracle per §3, never invent.

### 4.1 Required config fixtures (HASH-C1..C7)

| ID | Input (raw `SandboxAppConfig` for resolveHostConfig) | Invariant pinned | Oracle procedure |
| --- | --- | --- | --- |
| HASH-C1 | Two configs (A, B) with **identical resolved values** but **different key insertion order** in the nested `egress` object (also a raw top-level reorder companion). | Reordered ordinary object insertion with identical resolved values ⇒ **unchanged** config digest. | Capture `digest10` for A and B; assert equal and equal to the captured vector. |
| HASH-C2 | Config with an **unknown top-level field** (e.g. `"zzz": 123`) vs the same config without it. `resolveHostConfig` ignores unknown top-levels. | Unknown top-level field omitted by `HostConfig` resolution ⇒ **unchanged** digest. | Capture `digest10` with/without the extra field; both must equal the captured vector. |
| HASH-C3 | Config with `egress` containing a **non-schema extension field** (e.g. `"vendorTunable": true`) vs without it. The whole `egress` object is retained (`egress: cfg.egress ?? {}`). Contra CD-05. | Retained egress extension field **changes** the serialized input/digest. | Capture `serializedUtf8` and `digest10` for both; the with-field vector is the required expectation, the two digests must differ. |
| HASH-C4 | Config where a nested (egress) object member is `undefined` (via a JS-constructed `HostConfig`, cannot come from strict JSON) vs the same with that member `null`. | Object `undefined` omitted; `null` retained. | Construct/`resolveHostConfig` a `HostConfig` with `{...egress, x: undefined}` vs `{...egress, x: null}`; capture `serializedUtf8` + `digest10` for each; object-`undefined` serialization must not contain `"x"`, `null` version must. |
| HASH-C5 | A nested object (e.g. inside `egress`) with keys `"9"`, `"10"`, `"02"`. | Final JS enumeration (integer-index asc, then sort-order insertion), **not** merely lexical sort → order `"9","10","02"`. | Capture `serializedUtf8` (must show `"9"` before `"10"` before `"02"`) + `digest10`. |
| HASH-C6 | Two configs with **reordered `egress`/`portForwards` arrays** (same elements, different order). | Preserved array order ⇒ **changed** digest; arrays never canonicalized. | Capture `digest10` for both orders (differ) and `serializedUtf8`; the forward-order vector is the expected value. |
| HASH-C7 | A set of unicode/numeric sub-cases in egress or strings: (a) key with non-ASCII / valid surrogate pair, (b) string value with a `\n` control char, (c) value containing an escaped lone surrogate `"\ud800"`, (d) numeric `1e21`, `3.14`, `-0`, a large integer, a `1e-7`. | V8 unicode escaping, numeric formatting (`1e+21`, `"0"` for `-0`, exponent form), surrogate handling, raw non-ASCII. | Capture `serializedUtf8` + `digest10` per sub-case. This is the vector that freezes V8's serializer; treat each sub-case as its own capture. |

### 4.2 Required base fixtures (HASH-B1..B3)

Byte content for the temp source files is **declared literally in the fixture
input** (small, deterministic, e.g. `root.qcow2`=`"ROOT-X86-BYTES\n"`,
`vmlinuz.bin`=`"VMLINUZ-X86\n"`, `initramfs.bin`=`"INITRD-X86\n"`, and
`-arm64` variants). The capture writes them to an isolated scratch dir only.

| ID | Input | Invariant pinned | Oracle procedure |
| --- | --- | --- | --- |
| HASH-B1 | Same file bytes under `arch = "x86_64"` and `arch = "aarch64"`. | Architecture **domain prefix** (`valencebox-base-v1\n<arch>\n`) changes the digest from identical file content. | Capture `digest64` for both arches; must differ; aarch64 uses `-arm64` *source* names and normalized dst. |
| HASH-B2 | Change one file byte, then restore it; all in same arch. | One-byte change ⇒ digest changes; restore ⇒ digest returns to baseline (`root.qcow2` byte matters). | Capture 3 `digest64` vectors: v1, v2 (changed), v3 (v1 content). v1==v3 != v2. |
| HASH-B3 | Swap the distinct contents between two files (e.g. put `vmlinuz` bytes as `root.qcow2` and vice-versa), same arch. | Name/order association matters: digest depends on which normalized dst carries which bytes, and on the fixed emission order `root.qcow2, vmlinuz.bin, initramfs.bin`. | Capture `digest64` + `files` for baseline and both swapped variants; all three differ. |

### 4.3 Derived / additional edge fixtures

These I derive directly from the source (mostly from the `stable()`
implementation and the `baseFiles`/`computeBaseHash` bodies). They should be
added to the capture plan even though `contracts.md` only names C1–C7/B1–B3.

| ID | Input | Invariant pinned / reachability | Oracle procedure |
| --- | --- | --- | --- |
| HASH-C8 | Nested object containing a **blank-string key** `""` alongside others. | `""` sorts before printable keys in UTF-16 order and is emitted first among non-index keys. | Capture `serializedUtf8` + `digest10`. |
| HASH-C9 | Nested object with a **key containing a valid surrogate pair** (e.g. key `"𝔱"`) and a supplementary-character value. | Keys sort by **UTF-16 code units** (a supplementary-plane key sorts after BMP code units that precede its high/low surrogate); valid pairs stay **raw** UTF-8 (4 bytes), never `\uXXXX`-escaped. | Capture `serializedUtf8` + `digest10`. |
| HASH-C10 | Nested **array** containing a `null` member vs a constructed array whose member is `undefined`. | Array `undefined` → `null` in output (distinct from object-`undefined` omission in HASH-C4). Construct-only; cannot come from strict JSON. | Capture both `serializedUtf8` + `digest10` (they should be equal, both serializing `[null,...]` — verify via serialized bytes). |
| HASH-C11 | `egress` containing a **deeply nested extension object/array** (multiple levels). | `stable()` recurses the entire retained `egress` subtree; deep extension fields participate and sort/order at every level. | Capture `serializedUtf8` + `digest10`. |
| HASH-C12 | Numeric reachability probes: `-0` vs `0`; `1e21`; exponent forms; `JSON.parse("1e999")`→`Infinity` note. | Confirm V8 number formatting for the reachable values and record whether overflow-nonfinite is reproducible from strict JSON before asserting behavior. | Mark the `1e999`/Infinity and nonfinite items **UNRESOLVED reachability** if the oracle-survey cannot confirm them; do not assert `-0`→`"0"` or `1e21`→`"1e+21"` as fact without the captured vector. |
| HASH-B4 | Same content, but the source **directory** `base-manifest.json` presence differs, and/or the images-dir manifest lists `files` in a **reordered** key order. | `computeBaseHash` ignores manifests entirely (pins that base `digest64` + `files` depend only on the 3 named file bytes + arch, fixed dsts, fixed order). Also feeds the `baseUpgradeHint` shortcut characterization (§5). | Capture `digest64` + `files`; then use the same `files` map reordered in a throwaway manifest to observe the shortcut (see §5). |
| HASH-B5 | Empty file (0 bytes) as one source file, others non-empty. | Streaming SHA-256 handles 0-length; completeness of the fixed 3-file set still required (missing file throws). | Capture `digest64` + `files` for an all-empty and mixed set. |

### 4.4 Reachability summary for constructed-only inputs

Only these require **JS-constructed** input rather than a strict-JSON file:
object/array `undefined` (HASH-C4, C10). Everything else is reachable from a
valid JSON file. Nonfinite formatting is **UNRESOLVED-CAPTURE** reachability
and pulled out (HASH-C12 annotation) rather than asserted.

---

## 5. Integrity vs shortcut vs full rehash — the 3 digest paths

There are exactly **three** distinct paths in `registry.ts`. Rust must preserve
the distinction (contracts.md §4 last paragraph).

### 5.1 A — Full content rehash: `computeBaseHash` (`registry.ts:81-93`)

- Streams **all bytes** of `root.qcow2`, `vmlinuz.bin`, `initramfs.bin`
  (1 MiB buffer, `registry.ts:61-75`) and SHA-256s them.
- Domains with `valencebox-base-v1\n<arch>\n` (`registry.ts:84`), then fixed
  emission order `root.qcow2`, `vmlinuz.bin`, `initramfs.bin`
  (`baseFiles`, `registry.ts:52-59`) as `<dst>\n<hex>\n` (`registry.ts:90`).
- Returns the full 64-hex `hash` **and** the per-file `files` map.
- **This is the only path that actually reads file content.** Used by
  `importBase` and as the fallback in `baseUpgradeHint`.
- Source filename has `-arm64` suffix for aarch64 **but** the normalized `dst`
  does not (`archSuffix`, `registry.ts:47-49`; `baseFiles` maps
  `root-arm64.qcow2 → root.qcow2`, etc.). Timestamps are not inputs.

### 5.2 B — Manifest shortcut: `baseUpgradeHint` fast path (`registry.ts:118-144`)

- **I/O token:** reads `base-manifest.json` from the registered base dir and the
  current images manifest (`base-manifest.json` or `-arm64.json`,
  `registry.ts:125-129`). No file-object hashing.
- **Fast-exit:** if both `prev.files` and `cur.files` are objects and
  `JSON.stringify(prev.files) === JSON.stringify(cur.files)`, returns
  `undefined` (no upgrade). This compares the **serialized per-file digest
  maps**, not file bytes.
- **So:** the shortcut is valid **only as an optimization**. Because it compares
  the *stringified* maps, a **reordered** map (same entries, different key
  order, or a hand-edited manifest) does **not** stringify equal → the shortcut
  *misses* and control falls through to full rehash (A). Missing/unreadable
  current source → `computeBaseHash` throws → caught → returns `undefined`
  (integrity-only at the caller). Both miss-cases are **safe** (they degrade to
  A or to integrity-only), never a false "no change".
- **Characterization to preserve in Rust:** reordered maps and unavailable
  source files must **not** be treated as "semantically equal"; the shortcut is
  an order-sensitive string-equality fast exit, not a content-equality
  guarantee. Do not "fix" it into an order-insensitive structural compare,
  because that changes behavior that currently falls through to A.

### 5.3 C — Cheap integrity / self-attestation: `verifyBaseImage` (`registry.ts:157-172`)

- **I/O token:** checks the hash shape (`/^[0-9a-f]{64}$/`), that a `root.qcow2`
  exists in the content-addressed dir, and reads `base-manifest.json` and
  compares **`manifest.hash === hash`** (`registry.ts:158-170`).
- **It does NOT rehash file contents.** `manifest.hash` is a
  **self-attested** value stored in the manifest, not recomputed from bytes.
  The presence of `root.qcow2` + a manifest whose `hash` field equals the
  requested hash is what's accepted.
- **Distinction:** `verifyBaseImage` proves *the manifest claims this hash and
  the directory looks populated*, **not** that the files actually hash to it.
  Full content verification is a **doctor job**, and it requires path A.
- Rust must keep `verifyBaseImage` cheap and self-attestation-only; it must not
  silently upgrade it into a full rehash at boot, nor claim it verifies content.

### 5.4 Path matrix

| Path | Lines | Reads file bytes? | Verifies content? | Role |
| --- | --- | --- | --- | --- |
| A `computeBaseHash` | registry.ts:81-93 | **Yes** (full) | Yes — the only content hash | base digest definition; `importBase`; `baseUpgradeHint` fallback |
| B `baseUpgradeHint` fast path | registry.ts:118-135 | No (manifests only) | No — compares serialized per-file maps | order-sensitive minor-exit optimization; miss degrades to A |
| C `verifyBaseImage` | registry.ts:157-172 | No (manifest + exists) | **No** — manifest self-attests `hash` | cheap boot-time presence/self-attestation gate |

---

## 6. Boundary rule (layering only, no crate design)

- **Pure in-memory hashing functions belong to the model/transform crate
  library** and carry no file I/O:
  - the `stable`-rebuild + key-ordering + JS-compatible serializer that feeds
    SHA-256 (config generation), operating on an in-memory resolved `HostConfig`
    value;
  - the two-phase key ordering and JS number/escape formatting (§2) that the
    serializer needs;
  - the domain-separated base digest assembly: given `arch` and an ordered
    `[(dst, fileSha256Hex)]` in the fixed `root.qcow2, vmlinuz.bin,
    initramfs.bin` sequence, produce `sha256("valencebox-base-v1\n" + arch +
    "\n" + "dst\nhex\n" ...)` (the pure counterpart of `computeBaseHash`'s
    digest body, without reading files);
  - the `manifest.hash === requestedHash` compare and the serialized-`files`
    map equality used by the C and B paths.
- **File I/O does not belong in the pure library.** Reading file bytes, the
  1 MiB streaming SHA-256 over multi-GB qcow2 files, manifest file loading, path
  resolution, and source-dir existence checks live in the engine/worker I/O
  layer, which *feeds* the pure functions above.
- This is a dependency-direction rule mirroring RS-02 ("keep I/O and runtime
  orchestration out of an allegedly pure types layer"); it does **not** name
  crates, modules, or a crate-count target.

---

## 7. What I verified in source, and blockers

Verified (read, not executed):

- `spec.ts:175-189` — the two-phase `Object.keys(...).sort()` + blanket
  `undefined`-omission + `JSON.stringify` + `sha256`->`slice(0,12)` recipe.
- `spec.ts:155-165` — `resolveHostConfig` fixed HostConfig shape; `egress`
  retained wholesale (`cfg.egress ?? {}`); unknown top-levels dropped by
  construction.
- `registry.ts:52-59` — `baseFiles` fixed order + `-arm64`/normalized-dst mapping.
- `registry.ts:61-75` — streaming 1 MiB file SHA-256.
- `registry.ts:81-93` — `computeBaseHash`: domain prefix, fixed `dst\nhex\n`
  loops, full 64-hex + `files`.
- `registry.ts:118-144` — `baseUpgradeHint`: serialized-`files` shortcut,
  missing-source fallback, version fallback via `hash.slice(0,12)`.
- `registry.ts:157-172` — `verifyBaseImage`: self-attestation (`manifest.hash ===
  hash`), no content rehash.
- `config.ts` — `SandboxAppConfig`/`EgressConfig` shapes; confirm `egress` is the
  only wholesale-retained subtree and defines where extension fields can live.
- `contracts.md` §4, `PLAN.md` §2/§8, `RUST-STANDARDS.md` RS-01/RS-12.

**Blockers / open characterization (UNRESOLVED-CAPTURE):**

- Every digest/serialized value in the fixtures — none invented here; all
  pending the authorized M0 capture run (§3).
- V8-specific **number formatting thresholds** and **escape/surrogate** exact
  bytes (HASH-C7/C12) — pending captures as they are version-dependent.
- Whether `JSON.parse("1e999")→Infinity→null` is reproducible from strict JSON,
  and whether array-`undefined` is reachable outside direct JS construction.
- **`docs/rewrite/m0-corpus.md` does not exist** in this worktree (referenced by
  the task, absent from `docs/rewrite/`); nothing was written there. The
  `docs/rewrite/fixtures/` directory does not exist yet — per scope I did not
  create it; §3/§4 specify what it will contain when the authorized capture step
  runs.
- `docs/rewrite/hash-boundary.md` is **untracked** (under `?? docs/rewrite/`);
  no other file, directory, git object, or commit was created or modified.
