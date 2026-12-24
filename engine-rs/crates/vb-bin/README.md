# vb-bin

The real `vb` CLI executable: the effectful outermost layer that turns the
pure `vb-cli` decisions (`dispatch::VmCommand`) into behavior. Standalone
crate (own empty `[workspace]` table; building it never touches
`engine-rs/Cargo.toml`). Zero third-party dependencies — std only.

## Layout

| Module | Role |
| --- | --- |
| `cli.rs` | `Cli`: the `VmCommand` impl (all verbs) over injected effects |
| `store.rs` | `FsRegistryStore` — real-fs `vb-registry::RegistryStore` (meta.json, pidfile, last-exit, bases, sockets) |
| `transport.rs` | `UnixConnector` — `worker.sock` NDJSON RPC via the `vb-rpc` codec; `__sshbridge` stdio bridge |
| `spawn.rs` | `NodeWorkerSpawn` — detached Node worker launch behind `vb-client::Spawn` |
| `envio.rs` | real env/fs/clock/executability effects (+ `MapEnv` test double) |
| `paths.rs` | flag > env > default path resolution (`vb-paths`) + config source precedence (`vb-config`) |
| `base.rs` | base-image import: `computeBaseHash`/`verifyBaseImage`/`importBase` over the fs (digest cores in `vb-hash`) |
| `seed.rs` | byte-exact NoCloud `seed.img` FAT16 writer (port of `core/seed.ts`) |
| `spec.rs` | `resolveVmSpec` + `configGeneration` assembly (delegates to `vb-hash`) |
| `create.rs` | atomic VM materialization (tmp dir → meta.json/overlay/workspace/seed → rename) |
| `jsonfmt.rs` | `JSON.stringify(v, null, 2)` writer for `meta.json`/`base-manifest.json` |
| `lib.rs` | `run(argv, env, effects) -> RunOutput` — the whole CLI, testable in-process |
| `main.rs` | argv → `run` → print → exit code |

Tests (`tests/cli.rs`) drive the full pipeline against temp-dir registry
fixtures and a fake worker that serves the frozen `vm.hello/get/start/stop`
RPC contract over a real Unix socket. No QEMU, no Node, no guest.
`tests/create.rs` adds the TS-captured byte goldens (`tests/fixtures/`) and
end-to-end `vb create` runs against a synthetic base image and the staged
`qemu-img` (self-skipping when the staged build is absent).

## Gaps (fail closed, by design)

- **Worker-socket interop:** the connector speaks bare NDJSON (the `vb-rpc`
  codec); the shipped TypeScript worker speaks mux framing on `worker.sock`
  (`sandbox/docs/mux-protocol.md`). Mux framing is a separate adapter item;
  non-`rpc` stream targets (`attach:`, `fwd:`) refuse explicitly.
- **`rebuild`:** overlay/workspace re-materialization (`qemu-img`) not
  implemented; running/confirmation gates still apply.
- **`attach`:** interactive serial console not implemented.
- **`ssh`:** prints the ProxyCommand + ssh recipe instead of exec'ing `ssh`.
- **`logs -f`:** prints current contents; the follow loop is not implemented.
- **pid liveness** uses `/proc` (Linux); elsewhere the socket probe carries
  it. QEMU process enumeration returns empty, so reconcile never reaps.
- **Windows named pipes** (the TS `sock.ts` win32 branch) are not ported;
  the connector fails closed on non-unix platforms.
- Worker entry resolution: `VALENCEBOX_WORKER_ENTRY` or
  `<resource-root>/dist/core/worker-main.js` (no packaged-layout marker in
  Rust); resource/images roots default to `<exe dir>/resources|images`.
