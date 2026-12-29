# W5 — Share/WebDAV data path review

Route: `frmwrk01/qwen3.8-flash-next#xhigh` · Read-only. Owned: `vb-share`, `vb-share-http`, `vb-webdav`, `vb-share-fs`, `vb-sharefs`. Oracles: `sandbox/src/core/http-share.ts`, `sandbox/test/share.test.ts`, `node_modules/nephele` + `@nephele/adapter-file-system` (methods, adapter), `workspace-sync.sh`.

## Findings

| ID | Location | Sev | Class | Conf | Description | Recommendation |
|---|---|---|---|---|---|---|
| F1 | `vb-share-fs/src/disk.rs:166-178`; `vb-share-http/src/multistatus.rs:114-116` | **High** | Parity / sync correctness | v | Collection mtimes **discarded** (`kind_only(Collection)`) → `getlastmodified` never served for directories; oracle serves `stats.mtime` for all resources. The heartbeat/`dirFastCheck` coherence model depends on directory-mtime refresh via PROPFIND; absence may re-introduce “host file invisible forever”. Signal divergence certain; user breakage modelled, not observed. | Carry mtime for collections; verify with a real boot + `unison -repeat`. |
| F2 | `request.rs:236-258`; `disk.rs:266-278` | **High** | Availability (guest OOM) | v | **No body-size cap anywhere**; parser buffers full `Content-Length`, PUT buffers whole body, `read` slurps whole files. Guest holds a valid token → multi-GB PUT/GET can OOM the worker that owns QEMU + all VM services. Oracle streams. | Hard body cap (e.g. 64 MiB → 413) + stream file I/O. |
| F3 | `vb-sharefs/src/service.rs:251-262`; `disk.rs:218-238`; `policy.rs:161` | Medium | Availability (stack overflow) | m | `append_subtree` (PROPFIND Depth:infinity) and `remove_tree` (recursive DELETE) recurse per directory level with no cap; deep MKCOL tree → stack overflow → worker abort. XML parser caps at 128; these don’t. | Explicit-stack iteration or walk-depth cap (e.g. 256). |
| F4 | `disk.rs:89-97` | Medium | Parity / visibility | v | Segments with `\` refused (`Forbidden`) but `\` is legal on Linux → such host files are invisible/unsyncable (list shows them, stat/append skip). | Per-platform: allow `\` on unix. |
| F5 | `disk.rs:163-165`; `service.rs:111-115` | Medium | Parity (documented deviation) | v | Symlink refusal vs oracle `followLinks: true`; symlink-heavy repos (node_modules) surface property-less/403. Deliberate, security-positive deviation. | Keep; consider openat2 follow-within-root later. |
| F6 | `disk.rs:361-364` | Low | Parity / visibility | v | `TMP_PREFIX` filtered only in `list`, not `stat`/`read` — legitimate same-prefix files readable but invisible (unison would delete them). | Filter consistently or randomize prefix. |
| F7 | `vb-share-http/src/server.rs:436-439` | Low | Parity + pre-auth behavior | v | MKCOL-with-body 415 check runs **before** auth (`policy::evaluate`) and uses `!body.is_empty()`; oracle: auth → parent-check → trim-based body check. Unauthenticated MKCOL+body → 415 (not 401); whitespace-only body → 415; correct `mkcol::check_body` is dead code. | Move after policy; delegate to `mkcol::check_body`. |
| F8 | `vb-webdav/src/multistatus.rs:236-272` | Low | Hardening note | v | Request-derived element names emitted without escaping; not exploitable (`parse_name` restricts charset). | debug_assert/comment pinning the invariant. |
| F9 | `xml/parse.rs:130-132` (+comment/PI/CDATA) | Low | Availability (CPU) | m | `starts_with` allocates per char in scanning → quadratic CPU on hostile XML; bounded only by the (missing) body cap (F2). | Compare with char slices / byte windows. |
| F10 | `policy.rs:195-215` | Low | Dead code / docs | v | `required_access`/`AccessClass` reference-only, never enforced. | Mark dead or delete. |
| F11 | `auth.rs:240` + others | Low | Documented gaps bundle | v | Non-constant-time token compare (attacker already holds the token — impractical); symlink TOCTOU (no openat2); non-UTF-8 names skipped; missing getetag/creationdate/getcontenttype; no conditional headers/Range; `Content-Length: 0` HEAD; single global `Mutex<ShareFs>` head-of-line blocking (serializes all requests). | Track; openat2 + per-path locking have the real payoff. |
| F12 | `vb-share-http/tests/e2e.rs` | Low | Test gap | v | No wire-level traversal test (oracle suite tests over HTTP); Rust has unit tests only. | Port the `share.test.ts` traversal block to e2e.rs. |

## Traversal attack matrix — NO ESCAPE FOUND

| Payload | Outcome | Neutralizing component |
|---|---|---|
| raw `..` / `.` | 400 | `check_raw_segments` (raw-form, oracle-exact) `path.rs:103-107` |
| `%2e%2e`, `%2e.`, `..%2f..%2f` | served **inside root** (clamped) | `normalize_target` decode + clamp `path.rs:212-227` |
| double-encoded `%252e%252e` | literal segment inside root | single-pass decode |
| overlong UTF-8 / `%c0%af` | 400 | UTF-8/NUL checks `path.rs:135, 205-207` |
| `%00` | 400 | NUL rejection post-decode |
| absolute-form / `*` | 400 | request-target shape `path.rs:100-102` |
| mixed raw + encoded | 400 | raw wins pre-normalize |
| clamped path → store | structurally root-anchored | `StorePath::from(&NormalizedPath)` (outside-root unrepresentable) |
| seeded `..`/empty/`\`/NUL segments | `Forbidden` | `DiskStore::host_path` re-validation + `starts_with(root)` assertion |
| symlink (leaf or ancestor) → `/etc` | 403 / property-less; walk stops | `symlink_metadata`-only walk |
| `COPY`/`MOVE` Destination traversal | clamped via same path | policy + `StorePath` |
| XML XXE / entity bomb / markup in `<prop>` | 400 | DTD/`<!ENTITY` rejected; 5 built-in entities; `MAX_NESTING=128`; name charset |
| hostile filenames reflected into 207 | escaped | `escape_text`/`escape_attr`; hrefs percent-encoded |

## Honest unverified

davfs2 dir-mtime behavior (F1 impact needs a real boot); real-boot behavior of the Rust share entirely (no execution); Windows path semantics; whether unison reads every file each pass; `vb-webdav::lock/proppatch/unlock` logic not audited (unreachable — not wired); timing side-channel not measured.
