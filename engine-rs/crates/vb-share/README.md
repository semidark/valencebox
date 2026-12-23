# vb-share

Transport-independent WebDAV/share **request policy + codec** for the
ValenceBox Rust rewrite. Pure layer: bytes in, typed policy-checked requests
out. No server, no sockets, no filesystem, no TLS — those are later
milestones and deliberately absent.

## Scope

- **Codec** (`request.rs`): incremental HTTP/1.1 request parser over arbitrary
  byte chunks (TCP today, mux-injected streams tomorrow — the codec never sees
  a socket). Strict CRLF framing, 16 KiB header cap (node `maxHeaderSize`),
  `Content-Length` bodies, pipelining support.
- **Policy** (`policy.rs`): auth → path → method orchestration in the exact
  middleware order of `nephele/dist/createServer.js`.
- **Auth** (`auth.rs`): HTTP Basic with the fixed `valence` user, the share
  token as password, realm `ValenceBox Workspace`; Node-lenient base64
  decoding; the source's exact 401 messages and `WWW-Authenticate` header.
- **Path** (`path.rs`): raw `..`/`.` segment refusal (400 "Bad request."),
  `decodeURIComponent`-semantics percent decoding, clamp-to-root normalization
  (the adapter's `urlToRelativePath` + `path.join` behavior).
- **Method** (`method.rs`): case-sensitive method recognition; routed /
  405 (`POST`/`PATCH`) / 501 (everything else) classification.
- **Config** (`config.rs`): the `valencebox.share` fw_cfg JSON payload
  (`{port, token}`), strict token validation (32 lowercase hex chars), and the
  pinned `properties/locks: "disallow"` adapter policy.
- **Error** (`error.rs`): typed errors with the `catchErrors.js` status table.

Every behavior is derived from the TypeScript product
(`sandbox/src/core/http-share.ts`, `sandbox/test/share.test.ts`) and the
nephele stack it configures — see the source table in `src/lib.rs`.

## Documented deviations (fail-closed hardening)

The TS stack has a few error paths that escape as unhandled 500s or are
simply unreachable with the frozen guest. This crate fails those closed
instead, deliberately:

| Case | TS source | This crate |
| --- | --- | --- |
| Malformed percent-encoding (`%zz`, `%C0%80`, …) | unhandled `URIError` → 500 | 400 |
| Unknown auth scheme / empty `Basic ` credentials | `E_UNKNOWN_AUTH_MECHANISM` / `E_EMPTY_AUTH` → 500 | 401 |
| `Transfer-Encoding` (any value) | decoded transparently by node | typed rejection → 400 (the frozen guest's davfs2 runs `use_expect100 0` and sends `Content-Length` PUTs — `sandbox/guest/Dockerfile`) |
| Non-origin-form request targets (`*`, absolute-form) | not exercised | 400 |
| NUL byte after decoding | not exercised | 400 |

Token comparison stays plain `==` to remain behaviour-identical with the
source (`auth.rs` `authenticate`); a constant-time comparison is a hardening
follow-up, not a behaviour preservation.

## Remaining real WebDAV / guest interop work

This crate is the policy/codec half only. Before it can serve a live guest:

1. **Filesystem/CRUD backend** — map `NormalizedPath` onto a workspace root
   with the adapter's permission walk (`isAuthorized`: uid/gid/mode checks,
   `followLinks`), resource existence, 404/405-on-collection/201 semantics,
   and the qcow2-vs-host-dir sync boundary.
2. **WebDAV XML bodies** — PROPFIND `207 Multi-Status` bodies, PROPPATCH
   handling (501 under `properties: "disallow"`), LOCK/UNLOCK XML
   (unreachable with `use_locks 0`, but routed).
3. **Chunked transfer decoding** — required for real-world (non-davfs2)
   clients; currently a typed rejection.
4. **Live davfs2 guest interop** — boot-verified round-trip against the
   frozen guest image (the TS `share.test.ts` is the behavioral oracle).
5. **Windows-hosted shares** — backslash separator handling in normalization
   (POSIX `path.join` semantics only for now; no fs backend yet).
6. **Constant-time token comparison** — hardening follow-up.
7. **OPTIONS-with-body** — the source answers 415; not yet modelled.

## Building / testing

```sh
cargo test --manifest-path crates/vb-share/Cargo.toml
cargo clippy --manifest-path crates/vb-share/Cargo.toml --all-targets
```

(From `engine-rs/`. The crate is currently a standalone workspace root — see
the integration note in `Cargo.toml` for flipping it to workspace inheritance
when the root members list is updated.)