# vb-hash — M1 hash-compatibility library

Byte-exact Rust port of ValenceBox's two hash-input boundaries, pinned by the
19 captured records in `docs/rewrite/fixtures/records/` (node v24.13.1 at git
`b069f1f3aa42b3179278b1134f46866e27181486`). Contract authority:
`docs/rewrite/hash-boundary.md`, `docs/rewrite/m0-corpus.md` (§C-HASH).

- **Config generation** — `configGenerationOf` (12-hex digest of the *stable*
  serialization of the resolved `HostConfig`): `sandbox/src/core/spec.ts:175-189`.
- **Base hash** — `computeBaseHash` digest body (64-hex), the
  `baseUpgradeHint` shortcut compare, and the `verifyBaseImage`
  self-attestation: `sandbox/src/core/registry.ts:47-172`.

Scope and layering (`hash-boundary.md` §6): every function in this crate is
**pure / in-memory**. Reading file bytes (including multi-GB qcow2 streaming),
manifest loading and path resolution belong to the engine/worker I/O layer,
which feeds these functions. The crate owns **nothing outside
`engine-rs/crates/vb-hash/`**; it is a normal `engine-rs` workspace member
(listed in the root `members` list; no standalone `[workspace]` table) and its
only third-party dependency is `sha2 = "0.10"` (RS-11 justification in its
manifest header).

## API

### Config-generation boundary (`src/config.rs`, `src/serialize.rs`, `src/number.rs`, `src/jsstr.rs`, `src/parse.rs`, `src/value.rs`)

```rust
use vb_hash::{parse, resolve_host_config, config_generation_of, config_generation_serialized};

let raw    = parse(r#"{"egress":{"policy":"allowlist","allowHosts":["pypi.org"]}}"#)?;
let host   = resolve_host_config(&raw)?;                 // resolveHostConfig
let serial = config_generation_serialized(&host);        // JSON.stringify(stable(host)) bytes
let digest = config_generation_of(&host);                // first 12 lowercase hex of sha256(serial)
```

- `resolve_host_config` reproduces the fixed `HostConfig` shape plus defaults
  (`schemaVersion: 1`, `balloonFloorMb ?? 512`, `defaultMemMb ?? 4096`,
  `defaultSmp ?? 2`, fail-closed `stopGraceMs`), retains `egress` wholesale,
  and drops unknown top-level fields by construction (HASH-C2/C3).
- `stable_stringify` reproduces the two-phase JS key enumeration: canonical
  integer-index keys ascending, then remaining keys in JS default-sort order
  (UTF-16 code units) — HASH-C5 (`"9","10","02"`), HASH-C8 (blank key first),
  HASH-C9 (surrogate-pair keys sort after BMP keys and stay raw UTF-8).
- Numbers use ECMA-262 `Number::toString(10)` semantics: `-0` → `"0"`, `1e21`
  → `"1e+21"`, `1e-7` → `"1e-7"`, large integers in full (HASH-C7d, C12);
  nonfinites serialize as `null`. Shortest round-trip digits come from Rust's
  `{:e}` formatter; the ECMA decimal/exponent thresholds are applied on top.
- Escaping matches `JSON.stringify`: only `\"` `\\`, control `<0x20`
  (`\b \t \n \f \r` or `\u00XX`), and **lone surrogates** → `\uXXXX`;
  valid surrogate pairs and non-ASCII stay raw UTF-8 (HASH-C7, C9).
- Strings are `Vec<u16>` code units (`JsStr`) so lone surrogates survive
  (`"\ud800"` from `\ud800` JSON escapes round-trip byte-exactly) — a Rust
  `String` cannot represent them.
- The value model (`Value`, `src/value.rs`) supports `Undefined` so object
  member omission (HASH-C4) and array `undefined` → `null` (HASH-C10) are
  represented faithfully.

### Base-hash boundary (`src/base.rs`, `src/hash.rs`)

```rust
use vb_hash::base::{Arch, BASE_FILES, base_digest, is_sha256_hex, verify_base_image_decision, ManifestProbe};

let entries = [
    ("root.qcow2",    root_sha256_hex),
    ("vmlinuz.bin",   vmlinuz_sha256_hex),
    ("initramfs.bin", initramfs_sha256_hex),
];
let digest64 = base_digest(Arch::X86_64, &entries)?;   // domain-separated 64-hex
let src_name = Arch::Aarch64.source_name("root.qcow2"); // -> "root-arm64.qcow2"

// C path (cheap self-attestation — never a rehash):
verify_base_image_decision(hash, dir, root_qcow2_exists, manifest_probe)?;

// B path (order-sensitive shortcut compare):
base::files_maps_stringify_equal(&prev_files_ordered, &cur_files_ordered);
```

- `base_digest(arch, entries)` — the pure `computeBaseHash` body:
  `sha256("valencebox-base-v1\n<arch>\n" + <dst>\n<hex>\n ...)` over the fixed
  `BASE_FILES` order; validates dst order and hex shape (HASH-B1..B3, B5).
  Content hashing is `sha256_hex` / `sha256_hex_streamed` (1 MiB-chunking
  callers feed the streaming form, mirroring `registry.ts:61-75`).
- `verify_base_image_decision` is the C-path gate: hash shape, `root.qcow2`
  existence, `manifest.hash === hash` — self-attestation only, never rehashing
  (the I/O layer supplies the `ManifestProbe` result and existence flags).
- `files_maps_stringify_equal` is the B-path shortcut compare: **order
  sensitive**, exactly like `JSON.stringify(prev.files) ===
  JSON.stringify(cur.files)` — reordered maps must miss and fall through to
  the full rehash.
- Reason strings for the C path match `registry.ts:158-170` byte-for-byte,
  except the trailing V8 parse-error detail for unreadable manifests, which
  the record itself marks version-specific (the `base manifest unreadable in
  <dir>: ` prefix is contractual and reproduced).

## Dependencies

One runtime dependency: `sha2` (SHA-256, API verified via Context7:
`Sha256::new` / `update` / `finalize` over the `Digest` trait; used through
the thin `sha256_hex`/`sha256_hex_streamed` wrappers). Hex encoding, JSON
parsing, key ordering, number formatting and escaping are hand-rolled.

**Deliberately not used: `serde_json`.** Verified via Context7
(`docs.rs/serde_json`) that its defaults are *not* V8-compatible, which is the
whole point here:

| Behavior | V8 (`JSON.parse`/`stringify`) | serde_json default | vb-hash |
| --- | --- | --- | --- |
| Object key order | insert + index hoist | BTreeMap **sorted** (`Value::Object` is a `Map` backed by `BTreeMap`) | two-phase JS rule (HASH-C5) |
| `1e999` | parses to `Infinity` ⇒ `null` | **errors** `NumberOutOfRange` | parses to `Infinity` ⇒ `null` (HASH-C12) |
| `1e21` float bytes | `"1e+21"` | ryu emits `1e21` / `1e+21`? never guaranteed; thresholds differ | `"1e+21"` (ECMA) |
| lone surrogate `\ud800` | round-trips | rejects (`invalid unicode code point`) | round-trips (HASH-C7c) |
| `-0` | `"0"` | `-0.0` varies by serializer | `"0"` (HASH-C7d) |

## Tests

- Unit tests (`src/**/*.rs#[cfg(test)]`): 30 — serializer/parser/number/base
  edge cases with the fixture digests as inline constants.
- Golden suite (`tests/golden_records.rs`): 20 — re-reads all 19 records from
  `docs/rewrite/fixtures/records/`, re-runs the oracle procedure
  (`docs/rewrite/fixtures/capture.cjs`) and asserts **exact** captured
  `digest10` / `digest64` / `serializedUtf8` bytes. Nothing is invented.

```sh
cd engine-rs/crates/vb-hash
cargo test                         # 50 passed (30 unit + 20 golden)
cargo clippy --all-targets         # default clippy::all — clean (exit 0)
```

## Compatibility gaps (honest, unfrozen)

1. **Shortest-digit ties.** For a tiny set of doubles there are two
   equal-length digit strings that both round-trip; V8 and Rust could break
   that tie differently. None of the 19 captured records exercises such a
   value, so this is not pinned. Practical config values (interactive config
   numbers) never hit it.
2. **V8 manifest-parse detail text.** The trailing `Expected property name or
   '}' in JSON at position N` message for the unreadable-manifest reason is
   V8-version-specific; the record says Rust must reproduce only the prefix,
   which it does.
3. **`JSON.parse` byte-acceptance fringes** (e.g. `1e999999999999999999…`
   exponent overflow, `-0e5`) are handled by a clamping fallback modeled on
   V8 but were not individually captured.
4. Out of scope per the boundary spec: any other metadata serialization,
   actual file streaming over multi-GB images, and everything in the
   engine/worker I/O layer.

No hash vector or behavior beyond the captured records was invented.
