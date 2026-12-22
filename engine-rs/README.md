# engine-rs — M1 Rust model & boundaries

M1 slice of the direct Rust core replacement (PLAN.md §2 M1 row). This is a
minimal, zero-dependency Cargo workspace containing only the pure model/DTO
layer and the pure transformations it feeds. It mirrors the ARCHITECTURE.md §3
responsibility group **"Model and wire DTOs"** plus the pure part of
**"pure state/policy/profile/argument transformations"**.

No VM starts, no guest changes, no staged-resource writes, no third-party
dependencies, no I/O of any kind inside these crates. Foundation only.

## Crate graph

```
vb-transform  (pure state/egress/dirty-start transforms; consumes validated
  │            domain types — never the raw wire)
  │  [dependencies]
  ▼
vb-model      (wire DTOs + domain newtypes/enums + minimal JSON value model)
               #![no_std] + alloc only, zero deps
```

### Why the boundary is real (not just a naming convention)

- `vb-model` is **`#![no_std]` + alloc-only**. The filesystem, environment,
  process spawning, GUI, threads, network, and an async runtime are simply
  *unavailable to it*. That is a compile-time enforcement of ARCHITECTURE.md
  §3's "must not depend on filesystem, environment, process spawning, GUI,
  async runtime" — not a prohibition stated in prose.
- `vb-model` has **zero dependencies** (not even a JSON crate); it contains a
  small hand-rolled RFC 8259 parser so the wire-DTO readers can be tolerant.
- **Both crates** are `#![forbid(unsafe_code)]`, re-enforced at workspace level
  via `[workspace.lints.rust] unsafe_code = "forbid"` (RS-07).
- `vb-transform` depends on `vb-model` **and only on it**, and takes only
  already-validated domain types — it cannot accidentally re-parse or skip the
  wire/domain boundary.

## Commands (deterministic, offline)

```sh
cd engine-rs
cargo check --workspace
cargo test  --workspace        # 31 tests, all green
cargo clippy --workspace --all-targets   # default clippy::all, clean (exit 0)
```

Toolchain: `rustc`/`cargo` 1.93.1 (installed stable). `rust-version` is pinned
to 1.93.1 in the workspace manifest. No `rust-toolchain.toml` with an exact
channel was added because the only installed toolchain is `stable`
(== 1.93.1); pinning a separate numeric channel would trigger an unwanted
rustup download.

## DTO → domain mapping (RS-01)

| Contract | Wire / tolerant | Domain | Notes |
| --- | --- | --- | --- |
| `last-exit` (CD-06 / STATE-04) | `parse_last_exit(&str) -> Option<LastExit>`, tolerant: extra fields dropped, `at` is any string, `exitCode` may be fractional or absent | `dto::last_exit::LastExit` (`Stopped{reason,at}` / `Failed{failure,exit_code,at}`) | Unknown `kind`/`reason`/`failure`, malformed JSON, non-object top-level ⇒ `None` (fail-closed, mirrors `JSON.parse` try/catch) |
| VM id (VM_ID_RE) | raw `&str` | `domain::vm_id::VmId` newtype | `^[a-z0-9._-]{1,32}$` plus explicit reject of `.`/`..`; recoverable typed error (RS-06) instead of TS panic |
| State kinds | wire spellings | `domain::enums::{VmState, StopReason, FailureKind}` | `parse` only accepts the exact 6/3/6 spellings from `state.ts` |
| Egress policy | — | `domain::enums::EgressPolicy` | `allowlist`/`denylist`/`none` |

## Malformed-input cases tested

- JSON: unclosed braces/brackets/strings, truncated literals, missing `:`,
  trailing/missing values/commas, leading zeros, leading/trailing dots, bare
  `-`, missing exponent digits, invalid/raw-control escapes, lone/mismatched
  surrogates, trailing garbage, `{} extra`.
- last-exit: non-object top-level (`[]`, `null`, `42`, `"str"`, `{} extra`),
  unknown `kind`/`reason`/`failure`, missing/non-string `at`, extra fields,
  non-date `at`, fractional + non-number `exitCode`.

## Dependency TODOs (deferred by design)

- **JSON parsing/serialization** — the natural candidates are `serde` +
  `serde_json` (or `serde_derive`). Deliberately **not** added: dependency
  selection is deferred to a verified official-doc spike (ARCHITECTURE.md §8,
  PLAN.md §8 "Toolchain/dependencies"). The hand-rolled parser in
  `vb-model/src/json.rs` is a tested stopgap marked `TODO(deps)` and should be
  replaced when the spike selects a crate — it exists only to keep M1
  zero-dependency so the boundary is tight.
- **Hashing** (`configGenerationOf`, `computeBaseHash`, upstream-proxy/no-proxy
  parsing beyond what M1 needs) is a separate child's ownership and is
  intentionally absent — a `sha2`/`hex` dependency and exact-digest fixtures
  belong to that work item, not here.

## Audit/limits

- This is foundation/validation code, not a security audit and not runtime
  acceptance (RUST-STANDARDS.md §6). No async, no I/O, no unsafe anywhere.
- `json_number` handles the finite/int/fractional cases this crate serializes;
  exotic float formatting is not a load-bearing contract.
