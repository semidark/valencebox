# ValenceBox Rust Rewrite — Pre-Merge Quality Review (`2026-12-28`)

- **Date:** 2026-12-28
- **Branch:** `plan/rust-rewrite` @ `0fe3b0a` (126 commits ahead of `main`)
- **Scope:** Full branch — `engine-rs/` (all 41 crates), `guest/` (`guest-mux`, systemd units, libexec scripts, Dockerfiles), `scripts/`, `.github/workflows/`, `docs/`, and merge-to-main hygiene.
- **Platform bar:** **Linux, macOS, and Windows are all merge-blocking.**
- **Method:** Five parallel read-only audit streams plus workspace verification (`cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`, and `guest/guest-mux` test/clippy). All Critical findings were spot-checked directly in source.
- **Handover notice:** See [`docs/archive/HANDOVER-pre-merge-fixes.md`](./archive/HANDOVER-pre-merge-fixes.md) for the wave-by-wave remediation plan for the next agent.

---

## Executive Summary & Verdict

The Rust rewrite has clean architectural foundations: all 41 crates enforce `unsafe_code = "forbid"` (with one documented, audited `kill(-pgid, sig)` exception in `vb-qemu-proc/src/signal.rs`), pure domain crates stay dependency-free, all 12 CLI verbs and exit codes are implemented, and the TS oracle freeze (`sandbox/`) has been respected.

**Verdict: Do not merge to `main` as-is.** The branch currently contains:
- **19 Critical / Blocker findings** across security, data-loss, core runtime reliability, Windows/macOS platform parity, CI/release pipelines, and repo hygiene.
- **40 High findings** covering race conditions, deadlocks, memory leaks, policy bypasses, quoting/path bugs, guest daemon stalls, and broken scripts/gates/clippy.
- **37 Medium findings** and a set of Low/polish items documented below.

---

## Baseline Verification (Linux x86_64, `rustc 1.100.0`)

| Check | Result | Details |
|---|---|---|
| `engine-rs/`: `cargo test --workspace` | **PASS** | **1630 passed**, 0 failed, 0 ignored |
| `engine-rs/`: `cargo clippy --workspace --all-targets -- -D warnings` | **FAIL** | 1 clippy error: `crates/vb-sharefs/src/service.rs:430` (`clippy::question-mark`, in the WebDAV `MOVE` URI parser) |
| `engine-rs/`: Cargo manifest `unused_dependencies` | **4 warnings** | `vb-mux-svc/Cargo.toml:38` (`vb-share-http`), `vb-qemu-proc/Cargo.toml:74` (`vb-qemu`), `vb-rpc-io/Cargo.toml:38` (`vb-mux-io`), `vb-workerd-testkit/Cargo.toml:51` (`vb-qmp`) |
| `guest/guest-mux`: `cargo test` | **PASS** | 2 passed, 0 failed |
| `guest/guest-mux`: `cargo clippy --all-targets -- -D warnings` | **FAIL** | 2 clippy errors: `guest/guest-mux/src/main.rs:327,335` (`clippy::forget_non_drop` on `ManuallyDrop<File>`) |

---

## Critical / Merge Blockers (`C-01` – `C-19`)

### A. Security & Data-Loss Blockers

#### `C-01` — MITM `Host` header routing completely bypasses `allowHosts` / `denyHosts`
- **OS:** All · **Category:** Security / Parity
- **Location:** `engine-rs/crates/vb-egress-io/src/mitm.rs:618-665`, `engine-rs/crates/vb-proxy/src/service.rs:413-420`
- **Trigger & Impact:** `run_mitm` computes `route_host` from the decrypted HTTP `Host:` header instead of the policy-checked CONNECT/tproxy target (`mitm.rs:618-625`; contrast TS oracle `sandbox/src/core/egress-proxy.ts:1328,1347`, which always routes to `targetHost`). `mitm.rs:644-651` then calls `svc.submit_mitm_request` expecting policy checks (`mitm.rs:642` comment), **but `EgressProxyService::submit_mitm_request` (`service.rs:413-420`) performs zero host/port policy checks** — it only verifies `SessionPhase::TlsEstablished` and returns `MitmRoute::Allowed`. Any VM with `enableMitm: true` and at least one allowed secret host (e.g. `api.openai.com`) can `CONNECT api.openai.com:443`, complete TLS, and send `Host: evil.attacker.com` (or `Host: 127.0.0.1`) to dial and TLS-connect to arbitrary blocked hosts.
- **Fix Direction:** Always route, dial, SNI-verify, and rewrite against the intercepted CONNECT/tproxy `host` (matching the TS oracle). Also enforce `self.policy.host_ok(&spec.host)` and `self.policy.port_ok(spec.port)` inside `EgressProxyService::submit_mitm_request` as defense in depth.

#### `C-02` — `shutdown-flush.sh` uses `unison -force /workspace`, which can wipe the host workspace
- **OS:** All (Guest → Host) · **Category:** Bug (Data Loss)
- **Location:** `guest/usr/local/libexec/shutdown-flush.sh:59-60`, `guest/etc/systemd/system/shutdown-flush.service:25-35`
- **Trigger & Impact:** `shutdown-flush.service` runs `ExecStart=/bin/true` (`RemainAfterExit=yes`) *before* `workspace-sync.service` starts (`Before=workspace-sync.service`). On shutdown, `shutdown-flush.sh` does not verify `.valence-sync-marker` or an existing unison archive in `/root/.unison/`, and runs:
  `unison /host-workspace /workspace -batch -auto -prefer /workspace -force /workspace ...`
  `-force /workspace` turns Unison into a **destructive one-way mirror** from guest to host:
  - Stopping a VM before `workspace-sync` finishes its initial pull (empty `/workspace`) **deletes every non-ignored file in the canonical host workspace**.
  - Any host edit made in the ~2 s window before `vb stop` (or after `workspace-sync` stopped/failed) is silently deleted or overwritten.
- **Fix Direction:** Remove `-force /workspace` (keep `-prefer /workspace` only for genuine conflicts). Require both `[ -f /host-workspace/.valence-sync-marker ]` and an existing unison archive (`/root/.unison/ar*`) before flushing; log a warning and skip the flush if no archive exists.

#### `C-03` — WebDAV `MOVE` destroys source files/directories on case-insensitive filesystems
- **OS:** macOS (APFS), Windows (NTFS) · **Category:** Bug (Data Loss) / Portability
- **Location:** `engine-rs/crates/vb-sharefs/src/service.rs:320-328`, `engine-rs/crates/vb-share-fs/src/disk.rs:450-465`
- **Trigger & Impact:** Self/ancestor overlap checks in `ShareFs::move_resource` and `DiskStore::move_path` compare segments case-sensitively (`from.segments().starts_with(to.segments())`). `DiskStore::move_path` then stats `to` and **deletes `host_to` before calling `std::fs::rename(&host_from, &host_to)`**:
  - Case-only rename (`MOVE /foo.txt` → `/Foo.txt` or `/dir` → `/Dir`): `stat_walk(to)` resolves to the source itself; `remove_file_lenient`/`remove_tree` **permanently deletes the source**, and `rename` fails with `NotFound` (404).
  - Case-differing ancestor (`MOVE /Dir/sub` → `/dir`): bypasses the ancestor guard and recursively deletes `/Dir` including `/Dir/sub`.
  - `Overwrite: F` on a case-only rename falsely returns `412 Precondition Failed`.
- **Fix Direction:** Compare filesystem identity (`(dev, ino)` on Unix via `MetadataExt`; volume serial + file index on Windows) before deciding whether `to` is a distinct existing resource to block (`Overwrite: F`) or pre-delete. Pass case-only renames directly to `std::fs::rename` without pre-deleting `host_to`.

#### `C-04` — Windows NTFS directory junctions bypass WebDAV workspace containment
- **OS:** Windows · **Category:** Security / Portability
- **Location:** `engine-rs/crates/vb-share-fs/src/disk.rs:141,194,269`
- **Trigger & Impact:** Containment checks in `DiskStore` (`root_kind`, `stat_walk`, `remove_tree`) rely solely on `meta.is_symlink()`. On Windows, `Metadata::is_symlink()` returns `false` for NTFS directory junctions and mount points (`IO_REPARSE_TAG_MOUNT_POINT`, `mklink /J`), while `meta.is_dir()` returns `true`. Any junction inside the workspace is treated as `EntryKind::Collection`, letting the guest read, write, and recursively `DELETE` arbitrary host files outside the workspace root. In addition, `remove_tree` (`disk.rs:269`) calls `std::fs::remove_file` on symlinks, which fails (`PermissionDenied`) on Windows directory symlinks (`mklink /D`).
- **Fix Direction:** On `#[cfg(windows)]`, classify any entry with `(meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0` (`0x0400`) as `EntryKind::Symlink` (fail-closed). In `remove_tree` on Windows, remove directory reparse points/symlinks with `std::fs::remove_dir`.

---

### B. Core Runtime & Protocol Blockers (All OSes)

#### `C-05` — Permanent `active_connections` leak in `tunnel_relay` bricks VM egress with HTTP 503 after 128 tunnels
- **OS:** All · **Category:** Bug
- **Location:** `engine-rs/crates/vb-egress-io/src/session.rs:469-505`, `engine-rs/crates/vb-proxy/src/service.rs:178-184,373-376,442-469,667,747-754`
- **Trigger & Impact:** `EgressProxyService::accept` increments `self.active_connections`, which is only decremented in `maybe_join` when **both** `client_gone && upstream_gone` are true and `phase == Closing`. After `attach_upstream` sets `upstream_gone = false`, every exit path of `tunnel_relay` closes only one side:
  - Client EOF/error (`session.rs:479-483`): calls only `svc.client_closed` and returns.
  - Upstream EOF/close (`session.rs:497-502`): calls only `svc.upstream_closed` and returns.
  - Dial failure (`session.rs:469-474`): calls only `svc.dial_outcome(id, Err(msg))` (sets `Failed`, never calls `maybe_join`) and returns.
  Every HTTPS `CONNECT`, `tproxy` tunnel, and failed dial leaks 1 admission slot permanently. After 128 tunnels (default `max_connections`, hit in one `apt`/`npm`/`pip` run), **all subsequent egress fails with `503 Service Unavailable`** (or drops on `tproxy`) for the rest of the VM's lifetime, while `ProxyServer::active_connections()` (`shared.active`) misleadingly reports `0`.
- **Fix Direction:** Unconditionally call both `svc.client_closed` and `svc.upstream_closed` on every exit path of `tunnel_relay` (e.g. via an RAII/cleanup step), and ensure `Failed`/`Denied` sessions release their slot in `service.rs` when both sides close.

#### `C-06` — `vb-mux` drops unread `recv_buffer` bytes when both FINs complete before the consumer drains
- **OS:** All · **Category:** Bug
- **Location:** `engine-rs/crates/vb-mux/src/stream.rs:205-207`, `engine-rs/crates/vb-mux/src/channel.rs:304-312,466-470,513-525`, `engine-rs/crates/vb-rpc-io/src/connection.rs:326-331`, `engine-rs/crates/vb-mux-svc/src/pump.rs:350-353`
- **Trigger & Impact:** `Stream::exchange_complete()` returns `self.fin_sent && self.fin_received` without checking `self.recv_buffer.is_empty()`. When a peer sends `DATA` + `FIN` in the same read batch after local `FIN` (or local `stream_fin()` runs while peer bytes remain buffered), `maybe_release()` immediately removes the stream and emits `Event::StreamDone`. Both `vb-rpc-io` (`connection.rs:326-331`, processing `StreamDone` before `stream_read` loops) and `vb-mux-svc` (`pump.rs:350-353`) tear down the stream without draining the final bytes, truncating short HTTP responses, SSH output, and half-closed RPC/forward streams.
- **Fix Direction:** Require `self.recv_buffer.is_empty()` in `exchange_complete()` (or gate `maybe_release()` on `s.buffered() == 0`) and call `maybe_release(id)` from `MuxChannel::stream_read()` once the final bytes are drained.

#### `C-07` — Running `vb-workerd` never watches QEMU child exit or guest-initiated shutdown
- **OS:** All · **Category:** Bug / Parity
- **Location:** `engine-rs/crates/vb-workerd/src/main.rs:285-289`
- **Trigger & Impact:** Once `assembly.start()` finishes, `run()` only awaits `stop.wait().await`. If QEMU crashes (`SIGSEGV`/OOM-killed) or the guest runs `poweroff`/`shutdown`, QEMU exits but `vb-workerd` stays alive indefinitely as a zombie holding `worker.sock`/named pipe, forward sockets, egress proxy, WebDAV share, and pidfile, never writing `state/last-exit`.
- **Fix Direction:** Expose `wait_child_exit()` on `VmAssembly` and `tokio::select!` it against `stop.wait()` in `main.rs:285-289`. On unexpected QEMU exit, classify and record `LastExit` (`Failed { failure: QemuExit }` vs clean guest shutdown), run tail teardown, and exit.

#### `C-08` — Plain-HTTP forwarding drops `head.rest` POST/PUT body bytes (hangs & 502s)
- **OS:** All · **Category:** Bug
- **Location:** `engine-rs/crates/vb-egress-io/src/session.rs:129,308-324,570-608`, `engine-rs/crates/vb-egress-io/src/forward.rs:24-32,118-136`
- **Trigger & Impact:** `run_explicit` and `run_transparent` read up to 8 KiB chunks and place post-`\r\n\r\n` body bytes in `head.rest`, then construct `ForwardReq` without passing `head.rest` to `forward_plain`. `forward_plain` tries to read the full `content_len` from `client_read`, silently discarding the buffered body prefix, hanging until client close, and returning `502 Bad Gateway: client ended before body completed`.
- **Fix Direction:** Pass `head.rest` (or wrap `rr` in `Unshift::new(head.rest, rr)`) into `forward_plain` (matching `mitm.rs:778-785`).

#### `C-09` — `split_abs_url` strips `?query` strings from all absolute-form HTTP requests
- **OS:** All · **Category:** Bug / Parity
- **Location:** `engine-rs/crates/vb-egress-io/src/session.rs:178-203`
- **Trigger & Impact:** `split_abs_url` truncates at `tail.find(['?', '#'])`, deleting the entire `?query` string from every explicit plain-HTTP request (`GET http://example.com/search?q=1`) and any absolute-form MITM/tproxy request. For `http://example.com?q=1`, `path` becomes `""`, emitting malformed `GET  HTTP/1.1`. (TS oracle `egress-proxy.ts:958` keeps `pathname + search`.)
- **Fix Direction:** Truncate only at `'#'`, and prepend `'/'` when `tail` starts with `'?'`.

#### `C-10` — Authenticated `upstreamProxy` chaining broken for plain HTTP (`rewrite_headers` strips upstream auth)
- **OS:** All · **Category:** Bug / Parity
- **Location:** `engine-rs/crates/vb-egress-io/src/forward.rs:95-104`, `engine-rs/crates/vb-egress/src/secrets.rs:114-117`
- **Trigger & Impact:** `forward.rs:95-97` pushes `("proxy-authorization", upstream_auth)` onto `headers` *before* calling `svc.rewrite_headers(&headers, &policy_host)` at line 102, which unconditionally strips `"proxy-authorization"`. Every plain-HTTP request chained through an authenticated corporate proxy fails with `407`. (TS oracle `egress-proxy.ts:1058-1068` appends `up.authHeader` *after* `rewriteHeaders`.)
- **Fix Direction:** Call `svc.rewrite_headers` first, then append the upstream `proxy-authorization` header.

---

### C. Windows & macOS Platform Blockers

#### `C-11` — Unconditional `/dev/urandom` open kills `vb-workerd` at startup on Windows
- **OS:** Windows · **Category:** Portability / Missing Feature
- **Location:** `engine-rs/crates/vb-workerd/src/nonce.rs:14-33`, `engine-rs/crates/vb-workerd/src/main.rs:87-93`
- **Trigger & Impact:** `new_nonce()` and `new_seed()` unconditionally call `File::open("/dev/urandom")`. On Windows, `vb-workerd` exits immediately with code `1` on startup before acquiring its lock.
- **Fix Direction:** Use OS CSPRNG (`getrandom` crate or `BCryptGenRandom` on `#[cfg(windows)]`).

#### `C-12` — `cmd.env_clear()` strips required Windows system env vars when spawning QEMU and `qemu-img`
- **OS:** Windows · **Category:** Portability / Bug
- **Location:** `engine-rs/crates/vb-qemu-proc/src/child.rs:133-136`, `engine-rs/crates/vb-qemu-img/src/lib.rs:261`
- **Trigger & Impact:** Both `QemuChild::spawn()` and `QemuImg::run()` call `cmd.env_clear()`. On Windows, dropping `SYSTEMROOT`, `WINDIR`, `PATH`, `TEMP`/`TMP`, and `COMSPEC` breaks Winsock (`WSAStartup` needed by Windows loopback-TCP QEMU chardevs) and MSYS2/QEMU runtime DLL resolution.
- **Fix Direction:** On `#[cfg(windows)]`, preserve a minimal OS allowlist (`SYSTEMROOT`, `WINDIR`, `COMSPEC`, `TEMP`, `TMP`, `USERPROFILE`, `LOCALAPPDATA`, and scoped staged-QEMU `PATH`).

#### `C-13` — Windows `vb __sshbridge` / `vb ssh` deadlocks on synchronous named-pipe I/O
- **OS:** Windows · **Category:** Bug (Deadlock)
- **Location:** `engine-rs/crates/vb-bin/src/transport.rs:145-171`
- **Trigger & Impact:** `bridge_pipe_with` opens the forward named pipe via synchronous `std::fs::OpenOptions` (no `FILE_FLAG_OVERLAPPED`) and calls `try_clone()` (`DuplicateHandle`). Both handles share one synchronous kernel `FILE_OBJECT` lock: the background thread blocks in `outbound.read`, permanently blocking the main thread's `std::io::copy(&mut stdin, &mut inbound)` write.
- **Fix Direction:** Use overlapped async named pipes (`tokio::net::windows::named_pipe::ClientOptions` + `tokio::io::split` inside a single-threaded Tokio runtime, with `ERROR_PIPE_BUSY` retry).

#### `C-14` — Upstream MITM TLS verification has zero root CAs on Windows (100% HTTPS failure)
- **OS:** Windows (also misses macOS Keychain & non-Debian/RHEL Linux paths) · **Category:** Portability / Missing Feature
- **Location:** `engine-rs/crates/vb-egress-io/src/mitm.rs:195-215,234-251`
- **Trigger & Impact:** `system_bundle_paths()` returns `Vec::new()` on Windows. Without an explicit `egress.caCertFile` containing a full public root bundle, `RootCertStore` is empty and every MITM HTTPS request fails with `502`. On macOS only `/etc/ssl/cert.pem` is checked (missing Keychain corporate roots); on Linux `SSL_CERT_FILE` and `/etc/ssl/ca-bundle.pem` are ignored.
- **Fix Direction:** Load OS native root certs (`rustls-native-certs` / `rustls-platform-verifier`, or `webpki-roots` fallback) plus `SSL_CERT_FILE` and `egress.caCertFile`.

#### `C-15` — Registry liveness, orphan QEMU detection, and `kill_worker` are stubbed on Windows and macOS
- **OS:** Windows, macOS · **Category:** Bug (Lifecycle / Data-Loss Risk)
- **Location:** `engine-rs/crates/vb-registry-fs/src/lib.rs:29-39,115-118,188-200,345-362,416-434`
- **Trigger & Impact:**
  - **Windows:** `socket_connects`, `pid_alive`, and `enumerate_qemu` all return `false`/`Vec::new()`. **Every running VM derives `Stopped(WorkerCrash)`/`HostShutdown`**: `vb ls`/`reconcile` overwrites `last-exit` on live VMs, `vb start` spawns duplicate workers, `vb stop` returns early, `vb rm`/`rebuild` touch live files, and `vb doctor --repair` runs `qemu-img check` on a mounted overlay.
  - **macOS:** `pid_alive` returns `false` (so `vb doctor --repair` deletes live `.tmp-<pid>-*` staging dirs), `enumerate_qemu` returns `[]` (no orphan reaping), and `kill_worker` sends `SIGTERM` and returns `Ok(())` without waiting or escalating to `SIGKILL` — causing `vb rm --force` to delete the VM directory while QEMU is still running and writing to `overlay.qcow2`.
- **Fix Direction:** On macOS (`cfg(unix)`), implement `pid_alive` (`kill -0`, distinguishing `ESRCH` vs `EPERM`), run the full `escalate_worker` TERM→wait→KILL ladder, and implement `enumerate_qemu` via `ps -axo pid=,uid=,command=`. On Windows, probe the scoped worker named pipe (treating `ERROR_PIPE_BUSY` as reachable), implement real Win32 process liveness, and enumerate `qemu-system-*.exe` command lines.

#### `C-16` — `SystemProbe` is POSIX-only and fails on nonexistent `state_dir` (blocks `vb create` on Windows and fresh Linux/macOS installs)
- **OS:** All (100% blocker on Windows; first-run blocker on Linux/macOS) · **Category:** Bug / Portability
- **Location:** `engine-rs/crates/vb-arbitrate/src/probe.rs:62-105`, `vb-arbitrate/src/checks.rs:90`, `vb-bin/src/cli.rs:608-614`
- **Trigger & Impact:** `df_available_bytes` invokes `df -kP <path>` and `total_mem_mb` reads `/proc/meminfo` or `sysctl`.
  - **Windows:** Both fail and return `0` → `check_free_disk` unconditionally fails `vb create` and worker start with exit 3 (`0.00 GiB free, need >= 4.00 GiB`).
  - **Fresh Linux/macOS installs (or new `--state-dir`):** `vb create` runs `check_free_disk` before creating `state_dir`; `df -kP <nonexistent>` fails and returns `0` → exit 3 on first run.
- **Fix Direction:** Walk `path` up via `Path::parent()` to the nearest existing ancestor before probing disk space; add native Windows free-disk (`GetDiskFreeSpaceExW`) and total-RAM (`GlobalMemoryStatusEx`) probes.

#### `C-17` — Option B balloon host-pressure sensing is broken on macOS and unimplemented on Windows
- **OS:** macOS, Windows · **Category:** Missing Feature / Portability
- **Location:** `engine-rs/crates/vb-workerd/src/balloon.rs:64-88`, `engine-rs/crates/vb-workerd/src/main.rs:392-400`
- **Trigger & Impact:** `ProcMemInfo` is gated under `#[cfg(unix)]` (including macOS) and tries to read `/proc/meminfo`; Windows uses `NoHostPressure` (`None`). On both OSes the controller never adjusts the balloon, still polls QMP every cycle, and spams a warning log every `poll_ms`.
- **Fix Direction:** Gate `ProcMemInfo` to `#[cfg(target_os = "linux")]`; implement `#[cfg(target_os = "macos")]` (`host_statistics64` / `vm_stat` + `sysctl hw.memsize`) and `#[cfg(windows)]` (`GlobalMemoryStatusEx`).

#### `C-18` — Windows WHPX hardware acceleration is permanently disabled (forced to TCG)
- **OS:** Windows · **Category:** Missing Feature / Portability
- **Location:** `engine-rs/crates/vb-workerd/src/main.rs:504-522`, `engine-rs/crates/vb-qemu/src/profile.rs:144-151`
- **Trigger & Impact:** `detect_hw_accel()` returns `None` on Windows, and `resolve_accelerators()` only honors explicit `"whpx"` when `available_hw` matches. Every Windows VM is silently forced onto TCG even with `"accel": "whpx"`.
- **Fix Direction:** Probe WHPX availability on `#[cfg(windows)]` and return `Some(Accel::Whpx)`, keeping `tcg,thread=multi` as fallback.

#### `C-19` — Missing Windows setup script (`scripts/setup.ps1`) + CI/Release & `test/mytestvm-provision/` blockers
*(Grouped as 3 distinct merge blockers below for clean tracking: `C-19a`, `C-19b`, `C-19c`)*

- **`C-19a` — No Windows setup script (`scripts/setup.ps1` missing)** · **OS:** Windows · **Category:** Missing Feature / Portability
  - **Location:** `scripts/setup-shell.ps1:4-6,22,48`, `scripts/setup.sh:47-55,120-141,178-179`
  - **Impact:** `setup-shell.ps1` tells Windows users to run `scripts\setup.sh` in Git Bash/WSL. Git Bash fails (`uname -s` falls through to `linux`, `build-qemu.sh` refuses `win32`, no `.exe`/`vb.cmd`); WSL builds Linux ELF binaries.
  - **Fix:** Add native `scripts/setup.ps1` and point `scripts/setup-shell.ps1` at it.

- **`C-19b` — Corporate identity (`adesso`), internal LAN URLs, personal paths, and vendored scratch project committed in `test/mytestvm-provision/`** · **OS:** All · **Category:** Security / Hygiene
  - **Location:** `test/mytestvm-provision/payload/opencode.json:10-1155`, `mytestvm.sandbox.config.json:13,18`, `recreate-mytestvm.sh:12,43`, `README.md:48,54`, `cloud-init-mytestvm.yaml:8`, `payload/searxng-mcp/` (22 files, 376 KiB incl. 1,577-line `package-lock.json`)
  - **Impact:** Re-introduces corporate domain/endpoints (`adesso-ai-hub.3asabc.de`, `adesso-chat`), personal LAN hosts (`titan.lan`, `frmwrk01.lan`, `llama-cpp.lan`), personal home paths (`/home/semidark/Projects/test`), and an unrelated vendored MCP server into a public AGPL repo (no raw API keys found — all use `{env:...}`).
  - **Fix:** Remove `test/mytestvm-provision/` from the branch prior to merging to `main`.

- **`C-19c` — CI and Release workflows ignore `engine-rs/` completely** · **OS:** All · **Category:** CI
  - **Location:** `.github/workflows/ci.yml:12-35`, `.github/workflows/release.yml:97-313`
  - **Impact:** `ci.yml` runs only `npm test` in `sandbox/` on `ubuntu-latest` — zero Rust build/test/clippy checks on any OS. `release.yml` builds QEMU/images, copies them back into `sandbox/`, and packages only the frozen Node 24 Electron app — never building `vb-bin` or `vb-workerd`.
  - **Fix:** Add native Rust CI jobs on `ubuntu-24.04`, `macos-latest`, and `windows-latest` (`cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`, `guest/guest-mux` checks), and migrate/gate `release.yml` to build and ship the Rust binaries.

---

## High-Severity Findings (`H-01` – `H-40`)

### Egress, MITM & Config (`H-01` – `H-11`)

| ID | OS | Category | Location | Summary & Fix Direction |
|---|---|---|---|---|
| `H-01` | All | Security / Bug | `vb-egress-io/src/server.rs:369-376`, `session.rs:544-568`, `dial.rs:79-82`, `vb-proxy/src/service.rs:474-495` | **Housekeeping `svc.tick()` / `connect_slot` race:** 250 ms housekeeping calls `tick()` without priming `connect_slot` (destroys server-speaks-first `tproxy` streams like SSH/Postgres at 150 ms); concurrent peeking timeouts share one global `connect_slot`, allowing Session B to hand its upstream `TcpStream` to Session A; EOF/error in peek collapses into `None` and dials for a closed client. **Fix:** Pass `SessionId` / return `Action::Dial { id, target }` per session instead of a global `connect_slot`, and distinguish timeout from EOF. |
| `H-02` | All | Bug | `vb-egress-io/src/dial.rs:188-235` | **Happy Eyeballs 100% CPU spin & over-stagger:** When `budget` is a multiple of 250 ms (default 10 s) with an attempt in flight at `elapsed >= budget`, `sleep_until` arms an instant in the past and spins heap-allocating `Box<Sleep>`. Also staggers relative to `race_start` instead of last start, over-delaying after fast IPv6 `ENETUNREACH`. **Fix:** Track `next_stagger = now + 250ms` per attempt and only arm timer when `next_stagger < race_start + budget`. |
| `H-03` | All | Security / Bug | `vb-egress-io/src/session.rs:252-293,574-591` | **Un-timed `read_head` before `svc.accept`:** Unlimited idle explicit-proxy connections bypass `max_connections` (FD/memory DoS and 5 s shutdown stall); `run_transparent` plain-HTTP head read also has no timeout. **Fix:** Admit via `svc.accept` immediately and bound both head reads with a timeout. |
| `H-04` | All | Security / Parity | `vb-egress-io/src/session.rs:220-228,570-608`, `forward.rs:81-94` | **Plain-HTTP `Host:` header never policy-checked:** Transparent plain-HTTP and explicit absolute-URL requests forward mismatched `Host: blocked.example` verbatim (CDN/shared-IP policy bypass; TS oracle checks `Host:` explicitly). **Fix:** Enforce `policy.host_ok` on `Host:` in transparent mode and reject mismatched `Host:` in explicit mode. |
| `H-05` | All | Security | `vb-egress/src/host.rs:14-30` | **Double trailing dot (`evil.com..`) bypasses `denyHosts`:** `normalize_host` strips only one trailing dot, leaving `"evil.com."` which misses `denyHosts: ["evil.com"]` but resolves as valid FQDN `evil.com.`. **Fix:** Strip all trailing dots (`trim_end_matches('.')`) or reject `..`. |
| `H-06` | All | Security / Bug | `vb-egress-io/src/certs.rs:73-134,192-200`, `mitm.rs:107-111`, `vb-workerd/src/assembly.rs:1406-1409` | **Non-atomic CA/leaf writes + `0644` key race:** Concurrent VMs (`ensure_ca`) or parallel HTTPS connections (`generate_leaf` using `fs::write`) can permanently corrupt/mismatch `.pem`/`.key` pairs; `write_private` writes keys/tokens/share-config with default umask before `chmod(0600)`. **Fix:** `OpenOptions::create_new(true).mode(0o600)` in `0700` dir + atomic rename; lock CA creation and deduplicate/cache leaf generation per host. |
| `H-07` | All | Bug / Parity | `vb-egress-io/src/certs.rs:112-127` | **MITM leaf certs omit `not_before`/`not_after` (`1975`→`4096`):** 2,121-year validity violates CA/B Forum limits and 32-bit `time_t` (rejected by strict TLS verifiers); cached leaves never expire. **Fix:** Set `[now - 1d, now + 365d]` and validate expiry on cache load. |
| `H-08` | All | Missing Feature / Parity | `vb-egress/src/config.rs:50-61,208-216`, `vb-workerd/src/assembly.rs:865-880` | **`egress.maxConnections` and `egress.rateLimitPerMin` silently discarded:** Parsed (without `>= 1` check on `maxConnections`) and dropped; `assembly.rs` hardcodes `ProxyConfig::default()` (`max_connections: 128` vs oracle `256`, rate limit disabled). **Fix:** Wire both through `EgressConfigInput` → `ProxyConfig` and align default to 256. |
| `H-09` | All | Bug | `vb-proxy/src/service.rs:136,185,747-754` | **`EgressProxyService::sessions` never removes closed sessions:** Unbounded `BTreeMap` growth over VM lifetime; `stats()` scans entire history. **Fix:** `self.sessions.remove(&id)` in `maybe_join` when transitioning to `Closed`. |
| `H-10` | All | Bug / Parity | `vb-egress-io/src/dial.rs:269,292,313-338` | **No timeout on upstream `CONNECT` handshake or DNS lookup:** `dial_timeout` only bounds TCP connect; stalled corporate proxy or DNS hangs forever. **Fix:** Apply one remaining-budget `tokio::time::timeout` across DNS + connect + `CONNECT` write/read. |
| `H-11` | Windows | Portability / Bug | `vb-workerd/src/main.rs:541-550`, `vb-workerd/src/assembly.rs:160-169` | **`expand_home` corrupts Windows `~\...` paths:** Only trims `'/'`, so `~\certs\ca.pem` joins `\certs\ca.pem` and replaces `C:\Users\alice` with `C:\certs\ca.pem` (and mis-expands `~foo`). **Fix:** Match `~`, `~/`, `~\` and trim `['/', '\\']`. |

### Worker, Balloon, Mux, RPC, Serial & QEMU (`H-12` – `H-22`)

| ID | OS | Category | Location | Summary & Fix Direction |
|---|---|---|---|---|
| `H-12` | All | Bug | `vb-workerd/src/balloon.rs:204-225,255-259` | **Balloon confirmation retry budget resets `misses` to 0 every cycle:** Missing `continue;` after `confirm = Some((target, misses))` at line 222 falls through to `next_target()` and overwrites `confirm = Some((target_mb, 0))`, preventing `CONFIRM_RETRIES` self-heal on a stuck guest balloon. **Fix:** Add `continue;` after line 222. |
| `H-13` | All | Bug | `vb-rpc-io/src/stream.rs:191-202`, `connection.rs:442-445` | **`StreamSender::write_all` kills streams on temporary mux credit exhaustion (`n == 0`):** Sustained transfers > 256 KiB over `vb __sshbridge` or `vb attach` abort as soon as send credit hits 0. **Fix:** Queue pending outbound bytes per bridge in `Pump` and complete writes as credit arrives (bounded by `cmd_timeout`). |
| `H-14` | All | Bug (Deadlock) | `vb-rpc-io/src/connection.rs:374-379`, `vb-workerd/src/rpc.rs:404-424,466-485` | **AB-BA deadlock in `vb-rpc-io` pump under bidirectional traffic:** `Pump` blocks in `tx.send(chunk).await` while `attach_bridge`/`fwd_bridge` blocks in `wr.write_all().await` waiting for `Pump` → entire control connection stalls for 30 s until killed. **Fix:** Check `tx.capacity() > 0` + `try_send()` before `stream_read()`, letting mux credit backpressure that single stream. |
| `H-15` | All | Bug (Deadlock) | `vb-mux-svc/src/pump.rs:133-139,145-172` | **Inline `wr.write_all(&out).await` in guest mux pump:** Blocks `rd.read` and `ticker.tick()` simultaneously; if host and guest fill buffers at once, the entire VM mux tunnel hangs permanently. **Fix:** Split socket writer into a dedicated task behind a bounded `mpsc` queue (or non-blocking partial writes in `select!`). |
| `H-16` | All | Security / Bug | `vb-mux-svc/src/pump.rs:315-341`, `vb-workerd/src/assembly.rs:1035-1041` | **`inject_transparent` blocks single-threaded mux runtime & allows local loopback hijack:** Synchronous `std::net` bind/connect/accept runs inline on the single-threaded mux runtime, and `listener.accept()` discards `peer_addr`, allowing any local process racing the ephemeral port to hijack the VM's transparent egress stream (incl. MITM secret injection). **Fix:** Use `tokio::io::duplex` (no socket) or async accept verifying `peer_addr == client.local_addr()?` with a timeout. |
| `H-17` | All | Bug | `vb-workerd/src/assembly.rs:1226-1230`, `vb-serial/src/channel.rs:110-112` | **Serial hub broadcasts every console line twice:** `SerialChannel::feed` emits both `Data` and `Line`, and `assembly.rs` forwards both to `serial_tx`, duplicating every line in `vb attach`. **Fix:** Forward only `SerialEvent::Data` to `serial_tx`. |
| `H-18` | Linux, macOS | Bug / Security | `vb-workerd/src/lock.rs:228-265` | **POSIX stale-socket unlink TOCTOU race:** Two racing workers after a crash both observe `Probe::Stale`; the slower worker can unlink the faster worker's newly bound live `worker.sock` and launch dual QEMU against the same `overlay.qcow2`. **Fix:** Hold an exclusive `flock(LOCK_EX | LOCK_NB)` on `<runtimeDir>/worker.lock`. |
| `H-19` | All | Bug / Security | `vb-qemu/src/args.rs:149,270,278,297,308,423`, `transport.rs:32,42` | **Unescaped commas in QEMU option strings:** Paths containing `,` break QEMU launch or inject extra key/value options into `-blockdev`, `-fw_cfg`, `-chardev`, `-qmp`, `-serial`. **Fix:** Escape `,` → `,,` on every interpolated path. |
| `H-20` | Windows | Bug / Portability | `vb-worker/src/reconcile.rs:45-50,78-93` | **Orphan QEMU reconciliation fails on Windows paths with dots or backslashes:** `arg.split_once('.')` splits on dots in parent dirs (`j.doe`), and `format!("{staged}/{basename}")` fails against canonical Windows `\` paths. **Fix:** Extract basename across `['/', '\\']` before `strip_suffix(".exe")`, and normalize path separators. |
| `H-21` | All | Security / Bug | `vb-mux/src/stream.rs:143-153` | **Unbounded `Stream::recv_buffer`:** A compromised guest or client ignoring mux credits can OOM `vb-workerd`. **Fix:** Enforce hard cap (`MUX_WINDOW + MAX_FRAME_PAYLOAD`) and emit `ProtocolError`/RST on overflow. |
| `H-22` | All | Bug | `vb-workerd/src/rpc.rs:329-337,355-357`, `vb-rpc-io/src/connection.rs:215-218,322,333` | **`attach_active` flag leaks permanently on early connection drop:** Set synchronously inside `stream_gate()`, but `AttachGuard` is only constructed inside the spawned task; if the connection closes before dispatch, `vb attach` is permanently wedged for the VM's lifetime. **Fix:** Construct/move `AttachGuard` (or rollback) synchronously when reserving the slot. |

### CLI, Client, Registry & Arbitration (`H-23` – `H-31`)

| ID | OS | Category | Location | Summary & Fix Direction |
|---|---|---|---|---|
| `H-23` | Windows | Portability / Bug | `vb-bin/src/spawn.rs:67-74` | **Windows worker spawn omits detachment creation flags:** `vb-workerd.exe` inherits caller console/process group; Ctrl-C or closing the terminal kills the VM. **Fix:** Set `CommandExt::creation_flags(CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS)` under `#[cfg(windows)]`. |
| `H-24` | All (esp. Win/macOS) | Bug | `vb-bin/src/cli.rs:566-584,1435-1440` | **`vb create` hand-rolled workspace uniqueness check bypasses conflicts:** Fails on nonexistent nested subdirs under symlinked/verbatim roots (`/var/tmp` → `/private/var/tmp`, `\\?\C:\ws`) and is case-sensitive on NTFS/APFS. **Fix:** Call `vb_arbitrate::check_workspace_uniqueness` directly. |
| `H-25` | All | Bug / Parity | `vb-bin/src/cli.rs:751-878` | **`vb start` skips pre-spawn `vb_arbitrate::run_arbitration`:** Exit-3 (disk floor) and exit-4 (workspace conflict) refusals turn into 15 s exit-1 `WorkerDidNotComeUp` timeouts, and memory-overcommit warnings never appear on CLI stderr. **Fix:** Run `run_arbitration` pre-spawn in `Cli::start`. |
| `H-26` | All | Bug / Portability | `vb-bin/src/cli.rs:955-1016,1377-1417` | **`vb attach` raw-mode gaps:** Windows `RawTerminal::enable` is a no-op (cooked/double-echo console); Unix `stty raw -echo` ignores exit status (`is_ok()`), leaves terminal wedged on `SIGTERM`/`SIGHUP`, and lacks a detach chord. **Fix:** Check `status.success()`, implement cross-platform raw mode + signal-safe restore. |
| `H-27` | Windows | Bug | `vb-bin/src/mux_transport.rs:502,534-542` | **Windows named-pipe RPC client doesn't retry `ERROR_PIPE_BUSY` (231):** Concurrent CLI calls (`vb ls` + `vb stop`/`attach`) fail transiently with `TransportError::Other`. **Fix:** Retry `raw_os_error() == Some(231)` with short sleeps up to `connect_timeout_ms`. |
| `H-28` | Windows | Bug / Portability | `vb-bin/src/create.rs:248-291` | **`resolve_lexical` drops `Component::Prefix`:** Corrupts `overlay.qcow2` backing file paths across drives (`C:` vs `D:` / UNC). **Fix:** Preserve `Component::Prefix` and return absolute path on cross-prefix `relative_posix`. |
| `H-29` | All / Windows | Security / Bug | `vb-bin/src/cli.rs:1048-1055`, `vb-cli/src/ssh.rs:48-55,74-78` | **`vb ssh` quoting defects:** Unquoted `UserKnownHostsFile={}` breaks on spaces (macOS `Application Support`, Windows profiles); `win32_quote` misses `cmd.exe` metacharacters (`&|<>^()`), trailing `\`, and `%VAR%`. **Fix:** Quote `UserKnownHostsFile` and harden `win32_quote`. |
| `H-30` | All / Windows | Bug | `vb-registry-fs/src/lib.rs:336-343,385-394`, `vb-registry/src/store.rs:75-82` | **Incomplete base attestation & broken staged-QEMU / `vm_dir_prefix` matching:** `base_image_ok` only checks `root.qcow2.exists()`; `arg_is_staged_qemu` compares canonicalized `arg` against un-canonicalized `staged_dir` (breaks macOS `/var` and Windows `\\?\`); `vm_dir_prefix` always appends `/`. **Fix:** Verify all 3 base files + `base-manifest.json`; canonicalize `staged_dir`; use native separator in `vm_dir_prefix`. |
| `H-31` | All | Bug | `vb-bin/src/transport.rs:84-104,154-177` | **`vb __sshbridge` hangs until `stdin` EOF when remote closes first:** Main thread stays blocked in `std::io::copy(&mut stdin, ...)` after guest/worker closes the forward stream. **Fix:** Tear down bridge on remote EOF after flushing pending stdout. |

### Share Server, Guest Stack, Build Scripts, Gates & Lint (`H-32` – `H-40`)

| ID | OS | Category | Location | Summary & Fix Direction |
|---|---|---|---|---|
| `H-32` | All | Bug | `vb-share-http/src/server.rs:364-370,454-463,518-530` | **Streamed `GET` framing corruption/hang on concurrent host file resize:** `pump_reader` streams to EOF without bounding to `Content-Length` or closing the keep-alive connection on short EOF. **Fix:** Use `reader.take(expected_size)` and close connection if `sent < expected_size`. |
| `H-33` | All | Bug (Leak) | `vb-share-http/src/server.rs:296-335` | **Unbounded `JoinSet` leak in `ShareHttpServer`:** Completed connection tasks are only drained after shutdown. **Fix:** Drain `tasks.try_join_next()` inside the accept loop. |
| `H-34` | Guest | Bug | `guest/guest-mux/src/main.rs:985-996` | **Blocking `TcpStream::connect` in single-threaded `guest-mux` `poll()` loop:** A stalled port-forward target freezes all proxy, share, DNS, SSH, and `PING`/`PONG` traffic (triggering 30 s host liveness drop). **Fix:** Non-blocking `connect(2)` + `POLLOUT` / `SO_ERROR` pending-connect table. |
| `H-35` | Guest | Bug | `guest/usr/local/libexec/valencebox-egress-ready.sh:80-81` | **Default-route check is a no-op:** `ip route list default dev lo` exits `0` even when no route exists. **Fix:** `[ -n "$(ip route list default dev lo 2>/dev/null)" ]`. |
| `H-36` | Linux | Portability / Bug | `scripts/setup.sh:1,29-35` | **Crashes immediately under Debian/Ubuntu `/bin/sh` (`dash`):** `#!/bin/sh` with bash `${BASH_SOURCE[0]:-}` array syntax triggers `Bad substitution`. **Fix:** Use `#!/usr/bin/env bash` or guard bash/zsh expansions behind `$BASH_VERSION`/`$ZSH_VERSION`. |
| `H-37` | macOS | Bug / Portability | `scripts/setup.sh:84-87,99-103,128-137,142` | **3 macOS `setup.sh` defects:** GNU `find -quit` silently fails (`2>/dev/null`), so `needs_rust_build()` always returns false and skips Rust rebuilds (also ignores `Cargo.toml`/`Cargo.lock`/`vb-workerd`); Apple Silicon `needs_artifacts()` checks `root.qcow2`/`vmlinuz.bin` instead of `-arm64` names (infinite full rebuild loop); missing `docker` preflight before 60–120 min QEMU build. **Fix:** Replace `-quit` with `head -n 1`, check arch-suffixed images, and require `docker` in Phase 0. |
| `H-38` | macOS | Bug / Portability | `scripts/build-qemu.sh:317-319,339-340,396,416-418,432,454` | **4 macOS `build-qemu.sh` defects:** Missing `libslirp` and `zstd` brew deps for `--enable-slirp --enable-zstd`; copied Homebrew dylibs stay read-only (`0444`), failing `install_name_tool` under `set -e`; `qemu-system-x86_64` signed without HVF entitlement; `otool -L \| tail -n +3` skips the first linked library of Mach-O executables. **Fix:** Install `libslirp`/`zstd`, `chmod u+w` dylibs, sign all `qemu-system-*` with entitlements, use `tail -n +2` for executables. |
| `H-39` | Linux | Bug / Hygiene | `engine-rs/gates/m6-gates.json:2,13-15,666,858,986,1180` | **2 guaranteed-failing M6 gates + hardcoded personal paths:** `share-store-disk` pins `16 passed` (now 18 after MOVE); `strict-boot-native-kvm` expects `vb ssh` to print `ProxyCommand=...` (it now spawns `ssh`); all 17 gates hardcode `HOME=/home/semidark`, `USER=semidark`, `PATH` without `~/.cargo/bin`, and `/tmp/opencode`. **Fix:** Update both gates and parameterize env/scratch paths; refresh stale `engine-rs/gates/README.md`. |
| `H-40` | All | Hygiene / CI | `vb-sharefs/src/service.rs:430`, `guest/guest-mux/src/main.rs:327,335`, 4 `Cargo.toml`s | **`clippy -D warnings` fails + 4 unused workspace deps:** `vb-sharefs` (`clippy::question-mark`), `guest-mux` (`clippy::forget_non_drop`), plus unused deps in `vb-mux-svc`, `vb-qemu-proc`, `vb-rpc-io`, `vb-workerd-testkit`. **Fix:** Apply clippy suggestions and prune unused manifest deps. |

---

## Medium-Severity Findings (`M-01` – `M-37`)

### Egress, MITM & Config (`M-01` – `M-06`)
- **`M-01` (All) — Plain-HTTP secret & framing regressions in `forward_plain`** (`vb-egress-io/src/forward.rs:77,92-104,118-136,153-173`, `session.rs:325-330,609-614`): Dials upstream *before* `rewrite_headers`; flattens `PlaceholderViolation` to `502` instead of `403`; skips `StreamingBodyRewriter` and `sanitize_response_headers`; synthesizes `Host:` using upstream proxy port instead of `target_port`; forwards `Transfer-Encoding: chunked` with zero body bytes.
- **`M-02` (All) — `mitm.rs` HTTP/1.1 & lifecycle gaps** (`vb-egress-io/src/mitm.rs:107-111,560,688-701,860-916`): Closes guest TLS after 1 request without sending `Connection: close` (breaks HTTP/1.1 client pools); `Expect: 100-continue` / `1xx` interim responses cause the real `200` headers to bypass sanitization; spawns an OS thread per connection with no in-memory leaf cache; active streams ignore `ProxyServer::shutdown()` (5 s stall).
- **`M-03` (All) — Lenient HTTP head/framing parsing** (`vb-egress-io/src/session.rs:106-130,155-175`, `mitm.rs:598-615,688-694`): Allows bare `\r` in request/header lines; invalid or conflicting duplicate `Content-Length` headers forwarded verbatim with `has_body = false`; overflowing ports (`:99999`) silently coerced to default port `80` instead of `400`.
- **`M-04` (All) — `TokioDuplex::write` aborts tunnels on momentary backpressure** (`vb-egress-io/src/stream.rs:103-114`, `session.rs:42`): `try_send` full triggers `StreamCmd::Destroy` instead of awaiting capacity and throttling upstream reads.
- **`M-05` (All) — Unbounded recursion in JSON parsers + invalid `"inf"` serialization** (`vb-model/src/json.rs:146-159,177-256,441`, `vb-config/src/jsonpos.rs:62-137`): Deeply nested JSON overflows stack; `1e999` parses as `f64::INFINITY` and serializes as invalid JSON `"inf"`.
- **`M-06` (All) — Divergent `upstreamProxy` / `upstreamNoProxy` parsers** (`vb-config/src/upstream.rs:96-344` vs `vb-egress/src/upstream.rs:63-153`, `no_proxy.rs:84-194`): Configs accepted by `vb-config` (empty array entry, whitespace-padded URL, hex/empty CIDR mask) fail at worker boot in `vb-egress`, while `vb-egress` skips `forbidden_host_char`.

### Worker, Balloon, Mux, QMP & RPC (`M-07` – `M-16`)
- **`M-07` (Linux, macOS) — Signal shutdown never calls `core.mark_stopping()`** (`vb-workerd/src/main.rs:224-225,323-325`, `rpc.rs:228,246`): `vm.get` / `vb ls` reports `running` during the entire 120 s SIGTERM/SIGINT graceful stop.
- **`M-08` (All) — `vb-mux-io` virtual clock runs 5× slower than real time** (`vb-mux-io/src/transport.rs:116-117,566-568`): Default `tick_interval = 5000 ms` advances `now_ms` by only `1000 ms` (PING 50 s, PONG timeout 150 s, OPEN timeout 15 min).
- **`M-09` (All) — `vb-rpc-io` leaks `connections` receivers & spawns unbounded OS threads** (`vb-rpc-io/src/server.rs:274-294`, `pipe.rs:372-377`): Completed `done_rx` entries are never pruned until server shutdown; no concurrency cap on accepted threads.
- **`M-10` (All) — `LineDecoder::feed` is $O(N^2)$ + no concurrent `rpc` stream cap** (`vb-rpc/src/line.rs:60-69`, `vb-rpc-io/src/connection.rs:398-401`): Rescans entire buffer on every chunk; unlimited simultaneous partial 1 MiB `rpc` streams.
- **`M-11` (All) — Unbounded QMP NDJSON buffer & EOF data-loss** (`vb-qmp/src/session.rs:344-350`, `vb-qmp-io/src/transport.rs:304-325`): No line-length cap; clean `Ok(0)` after a partial chunk drops the final buffered QMP message (e.g. `SHUTDOWN` event).
- **`M-12` (All / Linux microvm) — Stop during boot waits full 120 s `stop_grace`** (`vb-workerd/src/assembly.rs:742-782`, `main.rs:309-316`): Falls back to no-op QMP `system_powerdown` on ACPI-less `microvm` before `force_stop()`.
- **`M-13` (Windows) — Windows forward named pipes created lazily with silent 100 ms spin & accept gap** (`vb-workerd/src/assembly.rs:1131-1185`): `start_forwards()` hides fatal pipe errors; window with zero listening instances between accepted clients causes `ERROR_FILE_NOT_FOUND`.
- **`M-14` (All) — `QmpIo::set_balloon` is ack-only and swallows QEMU errors** (`vb-qmp-io/src/io.rs:399-403`, `vb-workerd/src/balloon.rs:255-268`): Balloon controller assumes success and mutates `current_mb` even if QEMU returns an error.
- **`M-15` (Windows) — `env_context` ignores `TEMP`/`TMP` and falls back to nonexistent `C:\Temp`** (`vb-bin/src/paths.rs:48-52`, `vb-workerd/src/main.rs:475-479`).
- **`M-16` (All) — `vb-mux` `handle_open` accepts `stream_id == 0` and wrong-parity IDs** (`vb-mux/src/channel.rs:409-415`): Misbehaving peer can collide with future host-allocated stream IDs.

### CLI, Client & Registry (`M-17` – `M-24`)
- **`M-17` (Windows) — `set_read_only` breaks `remove_dir_all_force` `.tmp-*` cleanup** (`vb-bin/src/base.rs:190,298-322`): `remove_dir_all` fails with `PermissionDenied` on Windows read-only files, leaking multi-GB staging dirs.
- **`M-18` (All / aarch64) — Cross-arch `base-manifest.json` fallback ignores `"arch"` field** (`vb-bin/src/cli.rs:82-98`, `vb-bin/src/base.rs:195-216`): A fallback `x86_64` `base-manifest.json` causes bogus upgrade refusals/digest mismatches for `aarch64`.
- **`M-19` (All) — `vb rebuild --force-after-uncertain-sync` never clears `state/stop-uncertain.json`** (`vb-bin/src/cli.rs:1169-1244`, `rebuild.rs:100-120`): Stale marker poisons the next `vb rm`/`vb rebuild`.
- **`M-20` (All / Windows) — `signal()` fails on already-exited PID race & Windows `taskkill /F` omits `/T`** (`vb-registry-fs/src/lib.rs:224-241`): `vb rm --force` aborts if worker exited right before `kill`; Windows `taskkill` leaves QEMU orphaned.
- **`M-21` (All) — `vb logs <id> <file>` allows path traversal outside `logs/`** (`vb-bin/src/cli.rs:1129-1139`): Accepts `../` or absolute paths in `cmd.file`.
- **`M-22` (Windows) — `sanitize_worker_env` is case-sensitive** (`vb-client/src/env.rs:110-117`): Mixed-case Windows secret env vars (`Aws_Secret_Access_Key`, `Openai_Api_Key`) leak into the worker.
- **`M-23` (All) — `write_last_exit` omits `sync_all()`, uses PID-only temp name, leaks `.tmp` on rename error** (`vb-registry-fs/src/lib.rs:460-471`).
- **`M-24` (Windows) — `VmId` accepts Windows reserved device names (`con`, `nul`, `aux`, `com1`–`9`, `lpt1`–`9`) and trailing `.`** (`vb-model/src/domain/vm_id.rs:63-72`).

### WebDAV Share & Guest Stack (`M-25` – `M-32`)
- **`M-25` (All) — `MOVE` `Destination` URI & `Overwrite` parsing bugs** (`vb-sharefs/src/service.rs:325,427-456`): `after_authority.find('/')` matches `/` inside `?query`/`#fragment`; accepts empty authority `http:///foo` and non-HTTP schemes; invalid `Overwrite` values (e.g. `f`, `false`) silently overwrite instead of `400`.
- **`M-26` (Windows / All) — Non-atomic file→file `MOVE` + Windows read-only/ADS/reserved-name gaps** (`vb-share-fs/src/disk.rs:95-128,247,455-465`): Pre-deleting `host_to` creates a data-loss window for file→file renames; Windows read-only targets fail with `PermissionDenied`; `:` (NTFS ADS), reserved device names, and trailing `.`/space aren't rejected in `host_path`.
- **`M-27` (All) — `ShareHttpServer` runs blocking disk I/O under a sync `Mutex` on Tokio worker threads + no write/shutdown cancellation** (`vb-share-http/src/server.rs:364-373,454-463,512`): Stalls other `vb-workerd` tasks and can hang shutdown indefinitely during large `GET`.
- **`M-28` (All) — `RequestParser` retains 64 MiB buffers per keep-alive connection & re-parses headers per chunk** (`vb-share/src/request.rs:240-291`): Up to multi-GiB idle retention across 64 connections and ~8,000× header re-parses per 64 MiB `PUT`.
- **`M-29` (All) — `vb-webdav` XML parser/serializer issues** (`vb-webdav/src/xml/parse.rs:23,131,236-237,348,385`, `multistatus.rs:239`): 256 MiB `Vec<char>` allocation on 64 MiB body; emits malformed XML on `:` in local names (`<D:a:b/>` → `<a:b/>`); accepts `&#0;` NUL entities; rejects whitespace after `=`.
- **`M-30` (Guest) — `guest-mux` half-closed stream fd leak on `MT_FIN`, post-FIN `CREDIT`, and unbounded $O(N^2)$ `in_buf`** (`guest/guest-mux/src/main.rs:597-615,771-856,800,886,929-936`).
- **`M-31` (Guest) — `guest-mux` `poweroff_now()` un-arms `POWEROFF_ARMED` on fallback** (`guest/guest-mux/src/main.rs:1112-1135`): Re-enables duplicate-poweroff race if `systemd-run` falls back to `systemctl`.
- **`M-32` (Guest) — `valencebox-egress.sh` unconditionally exports `NODE_EXTRA_CA_CERTS` to a nonexistent file** (`guest/usr/local/libexec/valencebox-egress.sh:55-69,83`): Every `node` run prints stderr warnings when MITM and `guestCaFile` are unused.

### Scripts, Packaging & Documentation (`M-33` – `M-37`)
- **`M-33` (All) — `scripts/build-guest.sh` non-atomic kernel/initramfs overwrite & asymmetric cross-arch `binfmt`/buildx** (`scripts/build-guest.sh:61-63,75-87,154-155`): Overwrites live `vmlinuz`/`initramfs` before `mkfs.ext4`/`qemu-img convert`; runs `binfmt` unconditionally on native Apple Silicon and skips it for `arm64` host → `amd64` target.
- **`M-34` (Linux, macOS) — `source scripts/setup.sh` mutates caller shell with `set -u`, calls `exit`, and kills macOS `zsh` terminals** (`scripts/setup.sh:25,41-44,65,67,72,217`).
- **`M-35` (Windows) — `scripts/setup-shell.ps1` leaks env vars in `cmd.exe`, omits debug fallback, and prints spurious first-run warning** (`scripts/setup-shell.ps1:21-23,34-50`).
- **`M-36` (All) — `engine-rs/Cargo.toml` sets `version = "0.0.0"` and `license = "UNLICENSED"`** (`engine-rs/Cargo.toml:71-76`): Contradicts repo `LICENSE` (`AGPL-3.0-only`).
- **`M-37` (All) — Major documentation drift & contradictions:**
  - `AGENTS.md:53-54` contradicts lines `3-25` ("Product is entirely in `sandbox/`"); lines `134` & `scripts/setup.sh:160,181` misstate `flag < env` (actual code in `vb-bin/src/paths.rs:67-78` is `flag > env`); broken paths (`RESULTS-windows.md`, `docs/qemu.md`).
  - `README.md` & `docs/release-pipeline.md` still describe only the Node 24/Electron `sandbox/` product.
  - `docs/HANDOVER-rust-rewrite.md` is an unarchived pre-implementation handover with `/home/semidark/...` paths.
  - `docs/howto-rust-demo-test.md` contains personal paths (`~/Projects/valencebox-plan-rust-rewrite`, `/tmp/opencode/...`).

---

## Low / Polish Notes

- **Untracked local `sandbox/guest/` (14 MiB) & `.gitignore:31-32`:** Only `**/target/debug` and `**/target/release` are ignored, leaving `CACHEDIR.TAG`/`.rustc_info.json` tracked as `?? sandbox/guest/`. Change `.gitignore` to ignore `**/target/` and remove the local leftover directory.
- **`vb-bin/src/seed.rs:252,268`:** FAT16 seed writer does not validate total `--user-data` size against the fixed 1 MiB image bounds.
- **`vb-bin/src/cli.rs:1027-1033,1420-1431`:** `vb ssh` doesn't pre-check `0600` perms on `vm-debug`; `expand_home` reads `RealEnv` directly instead of injected `self.env`; stale comment at `cli.rs:1455-1456`.
- **`vb-bin/src/envio.rs:162-168`:** Emits `"epoch:<secs>"` timestamps instead of UTC ISO-8601 (`create::now_iso8601`).
- **`vb-bin/src/spawn.rs:38,82`:** Mixes `/` into Windows runtime paths (`format!("{runtime_dir}/worker.log")`).
- **`vb-cli/src/usage.rs:39-51` & `args.rs:168-181`:** `vb help` omits `--force-after-uncertain-sync`; `Args::uint` parses via `f64 as u64`.
- **`vb-workerd` minor notes:** `lock::pid_alive` is Linux-only (`lock.rs:36-42`); unchecked `f64 as u32/u64` casts on spec numbers (`main.rs:687-705,802-805`); potential busy-spin if `cmd_rx` closes in POSIX signal watcher (`main.rs:221-227`); `VALENCEBOX_SERIAL_LOGFILE` ignored on Windows TCP serial (`main.rs:1013`, `vb-qemu/src/args.rs:420-430`); `mux_hello` and `login` record identical timestamps (`assembly.rs:726-727`); `StreamRegistry::allocate` wrap-around doesn't skip live IDs (`vb-mux/src/stream.rs:283-293`); Windows QEMU child spawn (`vb-qemu-proc/src/child.rs:141-147`) diverges from `vb-worker/src/qemu.rs:6-18` survival doc.
- **`vb-egress` / `vb-proxy` / `vb-config` minor notes:** `start_mitm_with_head` ignores `LeafStatus::Failed` (`service.rs:623-626`); `StreamingBodyRewriter::push` lacks `!placeholder.is_empty()` guard (`secrets.rs:222`); plain `#[derive(Debug)]` on `ResolvedSecret`/`UpstreamProxy`; `vb-config/src/load.rs:119` only trims `'/'` on Windows; `MAX_U64_AS_F64` rounds to `2^64` (`vb-config/src/balloon.rs:43`); `dial.rs:306,344` doesn't re-bracket IPv6 in `CONNECT` and checks `starts_with('2')`; `run_explicit` returns 403 instead of 407 on unauthenticated `GET /` with no `Host` (`session.rs:260-281`); `server.rs:354-363` doesn't abort accept task on shutdown; note Windows loopback QEMU chardevs are reachable if `policy: "none"`/`allowAll: true` with `allowPorts: []`.
- **`vb-share` / `guest/` minor notes:** `vb-share/src/request.rs:310-338` accepts bare `\n`; `server.rs:435` checks only first `Connection` header; `MOVE` `Location` omits trailing `/` for collections (`service.rs:330`); `mount-share.service` `ExecStop` is dead code; `guest/Dockerfile:283` still installs/enables `dhcpcd5`; `guest/Dockerfile.alpine` is stale/broken; `pty-daemon.py:48-56,80` has no `payload_len` cap or short-write loop; `guest-mux` `parse_dns_qname` allows `:` and `handle_host_open` doesn't check duplicate stream IDs.
- **Scripts / Cargo minor notes:** `scripts/build-qemu.sh` sends full extracted QEMU tree into Linux Docker context (`127-130`), uses predictable `/tmp/qemu-darwin-deps-$$.txt` (`386`), misses `curl -f` (`115`), has stale Debian comment (`170`) and untrapped `mktemp -d` (`263`); `scripts/setup.sh:115` non-fatal fallback on missing binary; `engine-rs/Cargo.toml:14` stale crate count (`37` → `38`).

---

## Checked & Clean

- **`unsafe_code` coverage (all 41 crates):** Verified across every `Cargo.toml` — 38 inherit `[lints] workspace = true` (`forbid`), 2 (`vb-egress`, `vb-hash`) declare `forbid` locally, 1 (`vb-qemu-proc`) declares `warn` for its single audited `kill(-pgid, sig)` call. Zero other `unsafe` blocks exist in `engine-rs/crates/`.
- **Oracle-freeze compliance (`sandbox/`):** Zero post-freeze (`d514674`) edits to `sandbox/src/**` or `sandbox/test/**`; only authorized Workstream B moves/doc updates.
- **Dependency pins (`Cargo.toml` ↔ `Cargo.lock`):** Exact match on `rust-version = "1.93.1"`, `tokio = "=1.55.0"`, `rustls = "=0.23.49"`, `tokio-rustls = "=0.26.6"`, `rcgen = "=0.14.12"`, `rustls-pemfile = "=2.2.0"`, `sha2 = "0.10.9"`.
- **Pure domain crates:** `vb-balloon` (overflow-safe hysteresis/step/clamp), `vb-hash` (byte-exact ECMA-262 + domain-separated `valencebox-base-v1` aligned with `scripts/build-guest.sh`), `vb-rpc` (auth-before-version constant-time handshake + `stop` escape hatch), `vb-serial` (chunk-safe redaction), `vb-paths` (staged-only fail-closed resolution), `vb-cli` (all 12 verbs & exit codes), and `vb-egress` (`StreamingBodyRewriter`, `ChunkedBodyParser`, strict base64 auth, always-loopback `upstreamNoProxy`, ALPN without `h2`).
- **QMP thread & teardown (`vb-qmp-io`):** Dedicated OS thread + `qmp_capabilities` handshake settlement cleanly avoids the drop deadlock.
- **WebDAV auth ordering, Unix symlink/root/`TMP_PREFIX` containment, PROPFIND escaping/mtimes, and `guest-mux` wire protocol + systemd ordering** (`amd64` & `arm64`) are verified aligned and cycle-free.
