# vb-bin

The real `vb` CLI executable: the effectful outermost layer that turns the
pure `vb-cli` decisions (`dispatch::VmCommand`) into behavior. Workspace member
(listed in `engine-rs/Cargo.toml` `members`; no standalone `[workspace]` table,
so building here uses the engine-rs workspace and its lockfile). Third-party
surface (RS-11): `tokio = "=1.55.0"` (`rt`/`time`/`net`/`io-util`/`sync`) —
`vb create` drives the async `vb-qemu-img` adapter on a short-lived
current-thread runtime and the `worker.sock` connector runs its per-connection
pump on one. Everything else is std (Unix sockets, process spawn, threads);
`vb-client`'s `Connector`/`Spawn`/`Clock` traits stay synchronous.

## Transport: mux-framed control protocol (no NDJSON over the socket)

The CLI talks to a live worker over `<runtime dir>/worker.sock` using the
production wire protocol (`sandbox/docs/mux-protocol.md`) — the same channel the
TypeScript `client.ts` drives, so `vb` and the native `vb-workerd` interoperate
without a Node process:

- **Framing** (`vb-mux`): `u32BE payloadLen | u8 type | u32BE streamId | payload`
  (9-byte header, frames packed back-to-back; payload cap 256 KiB, garbage
  framing kills the connection). Frame types: `HELLO(1)`, `OPEN(2)`,
  `OPEN_OK(3)`, `OPEN_FAIL(4)`, `DATA(5)`, `FIN(6)`, `RESET(7)`, `CREDIT(8)`,
  `PING(9)`, `PONG(10)`. Per-stream credit window 256 KiB with 64 KiB grants.
- **Role:** the CLI opens a `MuxChannel` in the **guest** role (the worker owns
  the host role and PING/PONG liveness), announces itself with `HELLO`, and
  opens one stream per operation. OPEN/CALL deadlines are 30 s, matching the
  oracle's `openStream`/`oneCall` budgets; `ENOENT`/`ECONNREFUSED` map to
  `no worker on <path> (not running)`.
- **RPC:** one call = one `rpc` stream carrying a single NDJSON request line in,
  one response line out, then FIN — the `vb-rpc` codec (six frozen error codes,
  1 MiB line cap measured in UTF-16 code units, nonce-before-version gating,
  the authenticated `vm.stop` escape hatch). The auth nonce is read from the
  worker's `worker.pid` (`{pid, nonce}`), never from argv.
- **Other targets:** `fwd:<port>` streams are the worker's forward plumbing;
  `attach` opens the interactive serial console stream (raw-mode capture on
  Unix, Ctrl-] detach chord — see the Windows residual under Gaps).

Threading: `MuxChannel` is `!Send`, so each connection owns a dedicated OS thread
with a current-thread tokio runtime (`mux_transport.rs`); the synchronous
`vb-client` traits hand commands to that pump over a queue and block on one-shot
replies.

## Socket-inverted port forwards and `__sshbridge`

There is no host TCP listener. Each named forward is a Unix socket the worker
binds at `<runtime dir>/<name>.sock` and bridges over the mux tunnel. `vb ssh
<id>` prints the recipe instead of spawning `ssh`:

```sh
ssh -o ProxyCommand='<vb> --state-dir <state> --runtime-dir <runtime> __sshbridge <id> ssh' \
    -o StrictHostKeyChecking=accept-new -o UserKnownHostsFile=<state>/known_hosts \
    -i <images>/vm-debug -o IdentitiesOnly=yes root@<id>
```

`vb __sshbridge <id> <forward>` dials that forward socket and pumps it to this
process' stdin/stdout (`transport.rs`), flushing after every chunk so binary
payloads (SSH KEX packets) never sit in the line-buffered stdout.

## Layout

| Module | Role |
| --- | --- |
| `cli.rs` | `Cli`: the `VmCommand` impl (all verbs) over injected effects |
| `store.rs` | re-export of `vb-registry-fs::FsRegistryStore` (the worker needs the same adapter) |
| `mux_transport.rs` | `MuxConnector` — the mux-framed `worker.sock` connector (`vb-client` `Connector`/`ControlConn`/`ByteStream`) |
| `transport.rs` | `__sshbridge` stdio ↔ forward-socket bridge |
| `uncertain.rs` | M6-R1 stop-uncertainty marker (`<vm dir>/state/stop-uncertain.json`) |
| `spawn.rs` | `NativeWorkerSpawn` — detached `vb-workerd` launch behind `vb-client::Spawn` |
| `envio.rs` | real env/fs/clock/executability effects (+ `MapEnv` test double) |
| `paths.rs` | flag > env > default path resolution (`vb-paths`) + config source precedence (`vb-config`) + `workerd_path` |
| `base.rs` | base-image import: `computeBaseHash`/`verifyBaseImage`/`importBase` over the fs (digest cores in `vb-hash`) |
| `seed.rs` | byte-exact NoCloud `seed.img` FAT16 writer (port of `core/seed.ts`) |
| `spec.rs` | `resolveVmSpec` + `configGeneration` assembly (delegates to `vb-hash`) |
| `create.rs` | atomic VM materialization (tmp dir → meta.json/overlay/workspace/seed → rename) |
| `jsonfmt.rs` | `JSON.stringify(v, null, 2)` writer for `meta.json`/`base-manifest.json` |
| `lib.rs` | `run(argv, env, effects) -> RunOutput` — the whole CLI, testable in-process |
| `main.rs` | argv → `run` → print → exit code |

The workerd binary is resolved as: non-empty `VALENCEBOX_WORKERD` → `vb-workerd`
sibling of the current executable → `<resource root>/bin/vb-workerd`. The spawn
clears the environment, appends stdio to `<runtime dir>/worker.log`, and liveness
is proven by connecting (`spawn_and_connect`), like the oracle.

## M6-R1: destructive ops refuse on unconfirmed sync

A stop that failed, timed out, or never reached the worker leaves the workspace
qcow2 as the only holder of recent guest edits, so `rm` (and `rebuild`, once it
lands) refuses while the final guest→host flush is unconfirmed. Uncertainty is
recorded durably at `<vm dir>/state/stop-uncertain.json` by the stop path and is
also derived from the registry state (failed exit, worker crash, reaped, host
shutdown, orphaned QEMU); an unreadable marker counts as uncertain. A clean stop
(`stopped(user-stop)` or a never-booted VM) clears it. The operator override is
the separate `--force-after-uncertain-sync` flag; it never bypasses the
running-VM refusal (exit 5) or the confirmation gate.

## Exit-code contract

`vb-cli::exit::ExitCode`, asserted against `sandbox/test/cli.test.ts`:

| Code | Meaning |
| --- | --- |
| 0 | success or no-op (`stop` of a stopped VM) |
| 1 | generic error (bad args, unknown verb, gate refusal, documented refusal) |
| 2 | base-image hash mismatch / base upgrade available (`--allow-base-mismatch`) |
| 3 | free-disk floor not met |
| 4 | workspace conflict with another VM |
| 5 | VM already running/starting (`--force` for rebuild/rm) |
| 6 | worker protocol-version mismatch (`vm.stop` still works) |

## Tests

`tests/cli.rs` drives the full pipeline against temp-dir registry fixtures and a
fake worker that serves the **production** control protocol — the same
`vb-rpc-io::ControlServer` the native workerd runs — over a real Unix socket. No
QEMU, no workerd, no guest. `tests/create.rs` adds the TS-captured byte goldens
(`tests/fixtures/`) and end-to-end `vb create` runs against a synthetic base
image and the staged `qemu-img` (self-skipping when the staged build is absent).

## Gaps (fail closed, by design)

- **`rebuild`:** refuses with guidance to the TypeScript CLI — overlay/workspace
  re-materialization is not implemented, so nothing is destroyed. When it lands it
  must apply the same M6-R1 sync gate as `rm`.
- **`attach` on Windows (H-26):** the interactive serial console is
  implemented, but the console stays **cooked** there — win32 raw mode would
  need Win32 `SetConsoleMode` FFI, excluded by the `unsafe_code = "forbid"` /
  minimal-dependency doctrine (accepted as a documented limitation for the
  merge, owner decision 2026-12-29). Typed input therefore has three
  residuals: double echo (console + guest), Enter-buffered input (keystrokes
  reach the guest only at submit), and local echo leaking suppressed input
  (e.g. at `login:` password prompts). The READ path (guest output → screen)
  is unaffected — which is why boot-debugging works. Unix gets real raw mode
  via `stty` (`raw -echo`, saved state restored on drop).
- **`ssh`:** prints the ProxyCommand + ssh recipe instead of exec'ing `ssh`.
- **`logs -f`:** prints current contents; the follow loop is not implemented.
- **pid liveness** uses `/proc` (Linux); elsewhere the socket probe carries it.
  QEMU process enumeration is the Linux `/proc` walker only, so reconcile never
  reaps elsewhere.
- **Windows named pipes** (the TS `sock.ts` win32 branch) are not ported; the
  connector fails closed on non-unix platforms.
