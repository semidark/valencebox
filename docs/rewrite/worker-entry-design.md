# Worker entry design — `vb-workerd` (native per-VM worker)

Blueprint for the last integration crate: the native equivalent of
`sandbox/src/core/worker-main.ts` + `vm-instance.ts`. It ties the integrated
crates into one detached per-VM process. Written from the TS oracle at
baseline `b069f1f`; every numbered section below mirrors the oracle's
numbered step so review can diff behavior, not invention.

Status: design only. Blocked on `vb-mux-io`, `vb-egress-io` (in flight);
`vb-bin` consumes it as the spawn target for `vb start`.

## 0. Process model

- One process per VM, spawned detached by the client (`vb start`), stdio
  wired to `<vmDir>/worker.log` by the spawner (oracle: client wires stdio).
- argv contract (identical flags to the TS worker so either can be
  launched by a compatible client):
  `--vm-id --state-dir --runtime-dir --resource-root --images-root
  --host-config --protocol-version [--op <id>] [--allow-base-mismatch]`.
  Parse + `assertVmId` via `vb-cli`/`vb-registry` validators.
- tokio multi-thread runtime; every service below is a task group with a
  shared cancellation token; `unsafe_code` stays forbidden.

## 1. Per-VM lock (bind-before-publication)

Oracle order, exactly:
1. `mkdir -p runtimeDir` mode 0700 + chmod.
2. Read `worker.pid`; if pid alive (≠ self) → exit 1 "already running";
   stale pidfile → log + reap.
3. Bind `worker.sock` FIRST (this is the lock). EADDRINUSE → probe liveness
   (connect test) → live: exit 1; stale: unlink + rebind (win32: named pipe,
   retry ≤10 × 200 ms with re-probe each round).
4. chmod sock 0600 (win32: skip, DACL is the boundary).
5. Queue sockets that connect during setup (kernel backlog accepts them) and
   serve them when the RPC surface is ready — no zombie-socket stall.

Crates: `vb-worker` models this typestate (Bind→Locked→Serving); the real
listener is tokio `UnixListener`/`net::windows::named_pipe`. Pidfile
identity: pid, 16-byte hex nonce, startedAt, protocolVersion. Nonce is
host-side only — never in QEMU argv (`ps` leak, oracle comment).

## 2. Config + boot refusal gates

1. `meta.json`: schemaVersion + id equality checks (`vb-registry` DTOs).
2. `HostConfig` from `--host-config` (`vb-config` fail-closed loader).
3. `Paths` from the four explicit roots (`vb-paths`; staged-binary resolvers
   throw when missing — no `$PATH` QEMU).
4. Base-hash refusal: `verifyBaseImage(basesDir, meta.baseHash)` + upgrade
   hint (`vb-hash` digest + `vb-registry` decision); mismatch without
   `--allow-base-mismatch` → config error, exit 1.
5. Write `boot-generation` marker `<generation>:boot-<nonce8>`.
6. Arbitration under the lock (`vb-registry` decisions): overlay
   `qemu-img info` actual-size (0 on failure, floor still applies),
   mem/balloon/uniqueness checks, warnings logged.
7. Guest profile: `vb-qemu` x86_64/aarch64 profile + golden argv builder;
   egress proxy config via `vb-egress`/`vb-config` (`buildProxyConfig`);
   `guestCaFile` tilde expansion.
8. Any failure here → `last-exit.json` config-error record + exit 1
   (oracle `recordConfigError`).

## 3. Service assembly (task groups)

| Service | Pure crate | I/O adapter | Wiring |
| --- | --- | --- | --- |
| QEMU child | `vb-qemu` argv | `tokio::process` | spawn, kill-group on stop, exit-watch → stopped/failed |
| QMP | `vb-qmp`/`vb-qmpclient` | `vb-qmp-io` | connect-retry to chardev; query-status drives `qemuAlive`; balloon target on start |
| mux tunnel | `vb-mux` | `vb-mux-io` | connect to `virtserialport,name=mux` chardev socket; feed/drain_out; liveness PING |
| egress proxy | `vb-egress`/`vb-proxy` | `vb-egress-io` | 127.0.0.1 listener; guest streams injected from mux `proxy:*` channels; token from `vb-config` |
| share | `vb-share`/`vb-sharefs` | `vb-share-http` + `vb-share-fs` | fw_cfg {port,token} from `vb-config`; DiskStore on `meta.workspaceDir`; mux `share:*` injection |
| forwards | `vb-forwards` | `vb-mux-io` + tokio listeners | `<name>.sock` bridges ↔ mux `fwd:<port>` (socket inversion) |
| serial | `vb-serial` | chardev socket (mux-io pattern) | single-attach bridge; redaction on log writes |
| logging | `vb-log` | file appender | per-VM worker.log, nonce hygiene |

Stream injection is the invariant: guest-initiated streams arrive on the mux
channel with a target name; the worker dials nothing toward the guest and
the guest has no NIC. Host-side listeners bind 127.0.0.1 only.

## 4. RPC surface (control plane)

- Per accepted `worker.sock` connection: `MuxChannel("host")` + `vb-rpc`
  `RpcServer` with `authNonce` = pidfile nonce (required on every
  connection), `protocolVersion` authoritative (mismatch: hello refusal +
  `stop` still served), per-request op trail line.
- Methods: `vm.get` (state via `vb-transform`/`vb-registry` deriveState over
  live instance facts), `vm.start` (only from phase `new` → "starting"),
  `vm.stop` (→ "stopping", then exit).
- Streams: `attach` = single-attach serial bridge (second refused);
  `fwd:<port>` = bridge client↔mux stream (30 s open timeout).
- `vb-client` is the mirror client model; `vb-bin` uses it verbatim.

## 5. Lifecycle + shutdown (mapped from `vm-instance.ts`)

Start order (each throw before spawn = config-error failure):
1. phase new→starting; boot deadline `bootTimeoutMs` shared by all waits.
2. mkdir `state/`, `logs/`, runtimeDir (vmDir chmod 0700).
3. **Share server FIRST** — port+token must exist before fw_cfg is written;
   write `.valence-sync-marker` into the workspace dir (unison mount-loss
   guard).
4. Egress proxy start (loopback; per-VM `logs/proxy.log`; CA dir =
   `hostCfg.mitmCaDir ?? stateDir/mitm-ca`).
5. Write `proxy.token` (0600): proxyToken, shareToken, proxyPort, sharePort
   — the multi-VM isolation assertions read this.
6. fw_cfg payloads in runtimeDir: `share-config.json` (guest relay port
   8081 + token, 0600); `mitm-ca.pem` (guestCaFile wins, else proxy MITM CA,
   0600).
7. Spawn QEMU (`vb-qemu` argv; accel = spec ?? hostCfg) → mark `spawn`,
   QMP up → mark `qmp`.
8. mux channel REQUIRED (strict); wire it; start forward sockets
   (`<name>.sock` in runtimeDir).
9. Guest-up = mux HELLO **and** serial login prompt, any arrival order,
   raced against QEMU death (bootAbort). Then phase running.

Failure classification (`fail` → last-exit.json): qemuExit →
`failed/qemu-exit(exitCode)`; not spawned → `config-error`; message
matching /timeout/i OR spawned-without-qemu-exit → `boot-timeout`. Failure
teardown is fast (kill + forwards + proxy + share, no full grace).

Stop (idempotent — second stop awaits the first promise):
1. `vm stop` step (deadline grace+5 s): if QEMU running, **mux `shutdown`
   stream first** (3 s open; runs guest systemd shutdown incl. final unison
   flush; microvm has no ACPI so QMP powerdown is a silent no-op there).
   QMP `system_powerdown` (2 s) ONLY as fallback when the mux delivery
   failed — sending both races two shutdowns (documented oracle defect).
   Await QEMU exit up to `stopGraceMs` (override ?? spec ?? hostCfg);
   expiry → kill + 5 s final wait, reason `grace-timeout`.
2. `port forwards` close (2 s) → `proxy stop` (2 s) → `share stop` (2 s).
   Overall coordinator deadline grace+20 s → force-kill everything.
3. reason = `user-stop` unless killed; write last-exit; emit stopped.

Worker exit: stopped → exit 0, failed → exit 1, both after a 250 ms
response-flush grace (in-flight RPC must flush). SIGTERM/SIGINT → graceful
stop → exit 0. 30 s self-stats line (rss/fds/mux streams/proxy conns).
Exit cleanup: unlink pidfile + worker.sock (idempotent).
M6-R1 note: destructive-verb data preservation lives in the CLIENT
(`vb rm/rebuild` consult last-exit + sync outcome before allowing);
the worker only records honest last-exit reasons.

## 6. Test strategy (no real QEMU in unit/integration)

- Fake QEMU: fake chardev sockets (mux + QMP + serial) driven by test peers
  (pattern proven in `vb-mux-io`/`vb-qmp-io` loopback tests and the TS
  `test:worker.integration` fake).
- Lock races: two workers on one runtime dir → exactly one winner; stale
  pid/sock reaping; early-socket queueing.
- Refusal matrix: protocol mismatch, base mismatch ±override, meta schema/id
  mismatch, missing staged resources.
- RPC e2e over real Unix sockets with `vb-client`: hello/get/start/stop,
  attach single-refusal, fwd bridge echo via fake guest.
- Real-QEMU strict boot is an M6 acceptance gate (`vb-accept` RunReport),
  disposable scratch state only — never `~/.local/share/valencebox`.

## 7. Open items

- `vm-instance.ts` internals not yet fully mapped: start sequence ordering
  (QEMU spawn → QMP up → mux hello → proxy/share ready → running),
  stopGraceMs handling, `selfStats` exact fields. Map before coding.
- win32 named-pipe lock semantics spike (PLAN §8) still open; POSIX path
  first.
- `vb-workerd` crate name provisional.
