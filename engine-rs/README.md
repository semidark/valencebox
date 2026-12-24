# engine-rs — Rust core/CLI replacement workspace

Direct Rust replacement of the ValenceBox host core and CLI (PLAN.md). The
original TS code in `sandbox/` remains the behavioral oracle; these crates are
built as small, cumulative, testable responsibilities with separate ownership.

**Current state:** 40 crates integrated — every pure-model crate plus the tokio
I/O adapters, the real-filesystem registry/share adapters, the native per-VM
worker (`vb-workerd`) and the `vb` executable (`vb-bin`) — all green under
`cargo test --workspace` and `cargo clippy --workspace --all-targets -- -D warnings`.
See the commit history on `plan/rust-rewrite` for per-crate integration.

## Crate map (by milestone/ownership)

| Crate | Layer | Responsibility | Source oracle |
| --- | --- | --- | --- |
| `vb-model` | M1 model | Wire DTOs, domain enums/newtypes, minimal JS-compatible JSON value model (`#![no_std]`+alloc) | `config.ts`, `state.ts`, `spec.ts` |
| `vb-transform` | M1 pure | State/egress/start-block transformations | `core/state.ts`, `core/spec.ts` |
| `vb-hash` | M1 hash | `configGenerationOf` stable-serialization + `computeBaseHash` digest; 19 golden M0 records byte-exact | `core/spec.ts`, `core/registry.ts` |
| `vb-config` | M1 config | Fail-closed JSON load/validate, defaults, dropped-knob messages, upstreamProxy/no_proxy parsing | `config.ts` |
| `vb-registry` | M1 registry | Derived-state semantics, meta/last-exit DTOs, reconcile/doctor decisions over injected store | `core/registry.ts`, `core/state.ts` |
| `vb-cli` | M1/M5 CLI | Verb/argv parsing, exit-code contract 0–6, refusal builders, ssh ProxyCommand | `cli/vb.ts` |
| `vb-qmp` | M2 QMP | NDJSON session/codec: greeting/event/reply precedence, single in-flight + FIFO, exact errors | `core/qmp.ts` |
| `vb-qmpclient` | M2 QMP client | Connect retry/backoff, generation guards, greeting handshake, balloon helpers | `core/qmp.ts` |
| `vb-mux` | M2 mux | Frame codec, credit/backpressure, id allocation, HELLO restart, PING/PONG liveness | `core/mux-channel.ts`, `docs/mux-protocol.md` |
| `vb-rpc` | M2 RPC | NDJSON codec, 6 error codes, nonce-before-version gating, UTF-16 line cap, `fwd:` validation | `core/mux-rpc.ts` |
| `vb-worker` | M3 worker | Bind-before-publication typestate, handshake gating, instance phases, staged shutdown, reconcile | `core/worker-main.ts`, `core/client.ts` |
| `vb-qemu` | M2/M5 qemu | Golden-argv builder (microvm/pc/virt), accel resolution (tcg last), blockdev, fw_cfg, cmdline | `core/qemu.ts`, `core/guest-profile.ts` |
| `vb-egress` | M4 egress | Policy decisions, host/port matching, CONNECT/tproxy, no_proxy, upstream chaining, secrets | `core/egress-proxy.ts`, `config.ts` |
| `vb-proxy` | M4 proxy | Egress proxy service state machine: admission, ordering, teardown over injected actors | `core/egress-proxy.ts` |
| `vb-share` | M4 share | HTTP/1.1 request policy, Basic/token auth, traversal split, method routing | `core/http-share.ts` |
| `vb-sharefs` | M4 share | Store-trait WebDAV CRUD (status matrix, root confinement, symlink fail-closed) | `core/http-share.ts`, nephhele |
| `vb-webdav` | M4 share | WebDAV XML codec (PROPFIND 207 / PROPPATCH / LOCK), hand-rolled XML | `@nephele` XML bodies |
| `vb-forwards` | M3 forwards | Socket-inversion port-forward model: validation, registry, admission, lifecycle | `core/port-forwards.ts` |
| `vb-sync` | M4 sync | SyncPolicy exclusions, heartbeat/dirFastCheck, outcome classification, cleanup gate | `core/workspace.ts`, `guest/.../workspace-sync.sh` |
| `vb-client` | M3 client | Client intent: handshake sequencing, env sanitization, typed vm.* results | `core/client.ts`, `core/mux-rpc.ts` |
| `vb-paths` | M1 paths | Explicit roots, per-platform layouts, staged QEMU resolvers (fail-closed) | `core/paths.ts` |
| `vb-serial` | M5 serial | Serial console channel: line discipline, attach admission, streaming redaction | `core/transports.ts`, `main/main.ts` |
| `vb-log` | M5 log | Severity, nonce-hygiene redaction, ring admission/eviction, rotation rules | `core/logger.ts`, ARCHITECTURE §5 |
| `vb-accept` | M6 gates | RunReport/disposition evidence model (PASS/FAIL/BLOCKED/N-A), skip recognition | PLAN.md §4 |
| `vb-share-http` | M4 share I/O | tokio WebDAV HTTP/1.1 server: request framing → policy → `ShareFs` outcome, loopback bind | `core/http-share.ts` |
| `vb-share-fs` | M4 share I/O | real-filesystem `ShareStore` (`DiskStore`): one host path component per segment, symlink fail-closed | `core/http-share.ts`, Nephele adapter |
| `vb-mux-io` | M2 mux I/O | tokio chardev socket transport feeding `MuxChannel` (host role, reconnect budget) | `core/mux-channel.ts` |
| `vb-mux-svc` | M3 mux I/O | host-side stream router: proxy/tproxy/share/shutdown/`fwd:` targets to the service crates | `core/vm-instance.ts` (`wireMux`) |
| `vb-rpc-io` | M2 RPC I/O | control-plane RPC server on `worker.sock` (mux-framed, nonce-before-version gating) | `core/worker-main.ts`, `core/mux-rpc.ts` |
| `vb-qmp-io` | M2 QMP I/O | tokio QMP chardev transport + the run loop that drives the session machine | `core/qmp.ts` |
| `vb-qemu-proc` | M5 host I/O | staged QEMU child process: env-cleared spawn, exit watch, group SIGTERM→grace→SIGKILL | `core/qemu.ts` (`QemuProcess`) |
| `vb-qemu-img` | M5 host I/O | staged `qemu-img` adapter: structured `info`, overlay create, dirty-overlay check | `core/registry.ts` |
| `vb-serial-io` | M5 serial I/O | tokio serial chardev client: dials the server chardev, pumps guest bytes, re-dials | `core/transports.ts` |
| `vb-egress-io` | M4 egress I/O | tokio egress proxy server: CONNECT + plain HTTP, tproxy/share stream injection | `core/egress-proxy.ts` |
| `vb-registry-fs` | M1 registry I/O | real-fs `RegistryStore` (meta.json, pidfile, bases) + Linux `/proc` QEMU enumeration | `core/registry.ts` |
| `vb-arbitrate` | M1/M5 arbitration | host arbitration: workspace uniqueness, free-disk floor, dirty-overlay gate | `core/arbitration.ts` |
| `vb-workerd` | M3 worker | the native per-VM detached worker: lock, boot assembly, mux/egress/share wiring, stop | `core/worker-main.ts` |
| `vb-workerd-testkit` | M6 test support | fake QEMU + fake guest (QMP + mux chardev) for the worker integration tests | `test/fake-qemu.js` |
| `vb-bin` | M5 CLI I/O | the `vb` executable: real registry, mux-framed `worker.sock` client, workerd spawn | `cli/vb.ts` |
| `vb-accept-run` | M6 gates | gate runner: executes the JSON manifest, captures evidence, builds `RunReport`s | PLAN.md §4 |

## Design invariants

- **Pure first, I/O later:** every responsibility started as a dependency-free
  crate with injected traits for fs/socket/clock/spawn. Real I/O adapters
  (tokio per `docs/rewrite/spike-dependencies.md`) come on top. The third-party
  surface is deliberately minimal and pinned: `tokio = "=1.55.0"`
  (feature-minimal) in the 13 I/O adapter crates, and `sha2 = "0.10"` in
  `vb-hash` for the SHA-256 digest both TS oracles use. No other crate pulls a
  third-party dependency; the pure crates are std or `no_std` + alloc.
- **`unsafe_code = "forbid"`** enforced at workspace level via
  `[workspace.lints]` (RS-07); members opt in with `[lints] workspace = true`.
  Most members also re-declare `#![forbid(unsafe_code)]` at crate level, but the
  workspace lint is the gate. One documented exception: `vb-qemu-proc` declares
  the lint locally as `warn` so its single `kill(2)` FFI wrapper
  (`src/signal.rs`) is the audit surface (rationale in that crate's
  `Cargo.toml` and `src/lib.rs`).
- **Oracle-derived behavior:** TS sources in `sandbox/` and the captured
  fixtures under `docs/rewrite/fixtures/` are the contract authority; only
  load-bearing contracts are preserved, not accidental JS defects.
- **Bundle, don't assume:** the host never discovers QEMU via `$PATH`;
  `vb-paths` errors when a staged build is missing.
- **Strict containment:** the guest has no NIC; every byte plane rides the mux
  tunnel (`-nic none`, virtio-serial). No SLIRP fallback, UDP rejected at
  config load.

## Commands

```sh
cd engine-rs
cargo check   --workspace
cargo test    --workspace
cargo clippy  --workspace --all-targets -- -D warnings
```

Toolchain: `rustc`/`cargo` 1.93.1 stable; `rust-version` pinned in the
workspace manifest.

## Milestone status (M0–M6)

- **M0:** hash corpus captured (19 records) on Node v24.13.1 at baseline
  `b069f1f3aa42b3179278b1134f46866e27181486` (`docs/rewrite/fixtures/records/`).
- **M1 (pure core):** model, transform, hash, config, registry, cli, paths — done.
- **M2 (protocols):** qmp, qmpclient, mux, rpc, qemu-args — done.
- **M3 (worker/lifecycle):** worker model, forwards, client — done.
- **M4 (services):** egress policy + proxy service + proxy server, share policy
  + sharefs + disk store + WebDAV HTTP/XML, sync — done, adapters included.
- **M5 (host/platform):** serial channel + chardev transport, log, paths, the
  staged QEMU / `qemu-img` adapters and the tokio transports
  (`vb-mux-io` / `vb-qmp-io` / `vb-share-http` / `vb-egress-io`) — done.
- **M6 (acceptance):** the evidence model (`vb-accept`) and the gate runner
  (`vb-accept-run`) exist, and the 17-gate manifest `gates/m6-gates.json` is
  **17/17 PASS** — recorded twice in `gates/m6-results.md` (at `9253545` and
  `d4a4af1`) and re-run at the review HEAD `9a9dd00` by the 2026-12-24 review's
  verification executor. Live gates must be run with disposable scratch state
  only.
