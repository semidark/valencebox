# W1 — Lifecycle & registry safety review

Route: `aihub/deepseek-v4-flash#max` · Read-only. Owned: `vb-bin` (cli/create/seed/spec/store/spawn/base/uncertain/paths), `vb-registry`, `vb-registry-fs`, `vb-model`, `vb-qemu-img`. Oracles: `sandbox/src/cli/vb.ts`, `sandbox/src/core/state.ts`, `registry.ts`, `spec.ts`.

## Findings

| ID | Location | Sev | Class | Conf | Description | Recommendation |
|---|---|---|---|---|---|---|
| F-01 | `vb-bin/src/cli.rs:452–488, 585–591` vs `vb.ts:338–351` + `arbitration.ts:126–159, 219–232` | Medium | Parity (create) | v | `vb create` skips oracle `checkFreeDisk` (exit 3) and the memory-overcommit warning; `ExitCode::DiskFloor` (3) exists but is **unreachable**. `confirm()` prompts unconditionally vs allowlist-scoped `gateWorkspaceDir`. Conflict arbitration happens before base import (documented deviation). Not in README gap list. | Add free-disk + memory steps; scope confirm; pin exit 3 with a test. |
| F-02 | `vb-bin/src/uncertain.rs:69–79` | Low | Correctness (fail-open read) | i | `read()` treats any read I/O error (EACCES/ENOTDIR/EIO) as *no marker*; fail-closed holds only for the parse arm. `record()` failures swallowed. | Distinguish `NotFound` (→ None) from other read errors → “unreadable”; log dropped record errors. |
| F-03 | `vb-bin/src/uncertain.rs:61–63` | Low | Concurrency/durability | i | Marker tmp is a fixed name; no fsync. Oracle `writeFileAtomic` uses per-pid suffix. Concurrent writers race the same tmp; crash-window loss. | Unique tmp suffix (pid/random); consider fsync. |
| F-04 | `vb-bin/src/cli.rs:855–906` + `vb-registry/src/registry.rs:305–321` | Low | TOCTOU | i | `rm` decides `running` from a pre-confirm snapshot; `destroy` re-reads and, if a worker started in the window, SIGTERMs without M6-R1 stop-verification. Parity-preserved with the oracle. | Re-check inside `destroy`; refuse or verify-stop on fresh status. |
| F-05 | `vb-registry/src/registry.rs:381,413` | Info | Byte-level parity | v | Reconcile-written last-exit lacks the trailing `"\n"` the oracle appends. Parsers tolerate it. | Append `"\n"` at reconcile sites if byte parity matters. |
| F-06 | `vb-bin/README.md:5–6,14–15` | Info | Docs (stale) | v | Claims std-only while `tokio =1.55.0` pinned; describes deleted NDJSON transport + `NodeWorkerSpawn`; omits `mux_transport.rs`. | Update README. |
| F-07 | `vb-model/src/json.rs` | Info | Parity (corner) | v/i | U+2028/2029 not escaped; `\u0008/\u000c` vs JS `\b`/`\f`; exponent notation differs ≥2^53. Unreachable for real payloads. | Comment + golden test. |
| F-08 | `cli.rs:583–591` vs `vb.ts:376–391` | Info | Parity (start exit) | v | No base-upgrade hint; CLI exits 0 where oracle refuses with exit 2 (worker refuses at boot instead). | Port image-rescan exit 2 or document the moved gate. |
| F-09 | `cli.rs:574–673` vs `vb.ts:402–429` | Info | Parity (start warnings) | v | No memory-overcommit / disk-growth reserve warnings (worker enforces refusal only). | Surface warning or document. |
| F-10 | `vb-registry/src/state.rs` + `vb-transform/src/state.rs` | Info | Maintenance | v | `derive_state`/`state_line` duplicated across two crates (both parity-faithful). | Collapse to one pure impl. |
| F-11 | `cli.rs:248–287` vs `vb.ts` gracefulStop | Info | Intended upgrade | v | `stop_and_verify` supersedes the oracle shortcut per PLAN.md:110; `rm --force` on a wedged worker now refuses and leaves the worker running. | UX hint in refusal + docs note. |
| F-12 | `cli.rs:823–853` | Info | Gap (documented) | v | `rebuild` refuses; M6-R1 sync gate deferred by comment. | Track; pre-write gate test for when it lands. |

## Parity matrices (verified)

- **derive_state:** 9/9 observation sets byte-identical (worker-alive paths, stop-in-progress precedence, orphaned, never-started, failed/stopped hints, worker-crash default, `stateLine` strings incl. `code=` via `json_number`).
- **last-exit:** shape/key-order/fail-closed arms identical (malformed JSON, non-object, unknown kind/reason/failure, non-number exitCode dropped, extra fields ignored).

## Verified-good

M6-R1 core requirements — marker lifecycle, override never bypasses running-refusal (`cli.rs:872-874`), persisted-spec grace (`cli.rs:224-232`), `stop_and_verify` semantics, fail-closed last-exit, exit-code contract (0–6, no raw escapes; pinned by tests).

## Honest unverified

Gate runs predate HEAD (resolved by W7 at HEAD); golden base hash from gate record (structure verified); bytes not re-computed; U+2028/2^53 and wedge-race behaviors inferred, not exercised.
