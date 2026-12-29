# HANDOVER (Round 2) — Final Pre-Merge Cleanup Pass for `plan/rust-rewrite`

- **Date:** 2026-12-29
- **Baseline reviewed:** `plan/rust-rewrite` @ `28d704a` (after Round-1 remediation `4dda669..28d704a`)
- **Prior review:** [`docs/REVIEW-2026-12-28-pre-merge.md`](../REVIEW-2026-12-28-pre-merge.md)
- **Local baseline at `28d704a` (Linux x86_64, `rustc 1.100.0`):**
  - `engine-rs/` `cargo test --workspace --no-fail-fast`: **1,853 passed, 0 failed** (note: `vb-registry-fs::tests::walker_finds_a_live_qemu_named_process` flaked once under parallel load, passed on rerun).
  - `engine-rs/` `cargo clippy --workspace --all-targets -- -D warnings`: 1 warning on `rustc 1.100.0` (`vb-egress-io/tests/e2e.rs:894`, `clippy::useless_format`) + 1 new Cargo manifest `unused_dependencies` warning (`vb-registry-fs/Cargo.toml:33`, `vb-hash`).
  - `guest/guest-mux`: **8 passed, 0 failed**, `clippy --all-targets -- -D warnings` clean.

Round 1 closed the vast majority of the original audit and brought all three OS legs (Linux, macOS, Windows) green in CI. This Round-2 pass targets **4 remaining/regressed Criticals**, **16 Highs**, and a tight list of **Mediums + pre-merge hygiene** found by re-auditing the Round-1 diffs.

---

## 1. Non-Negotiable Ground Rules

1. **All three host OSes (Linux, macOS, Windows) are merge-blocking.**
2. **`sandbox/**` is a frozen read-only TS oracle** — never edit, build, or run it.
3. **`unsafe_code = "forbid"`** across the workspace (except the single audited `kill(-pgid, sig)` in `vb-qemu-proc/src/signal.rs`), and keep pure domain crates dependency-free.
4. **MSRV `1.93.1`** (CI pins `dtolnay/rust-toolchain@1.93.1`), while staying clippy-clean on newer toolchains (`1.100.0`) too.
5. **Never touch live `~/.local/share/valencebox` state or running VMs.**
6. **Do not push to `main`.** Merge work into `plan/rust-rewrite` with green checks:
   ```sh
   cd engine-rs
   cargo test --workspace
   cargo clippy --workspace --all-targets -- -D warnings
   cd ../guest/guest-mux
   cargo test && cargo clippy --all-targets -- -D warnings
   ```

---

## 2. Work Slices (Conflict-Free by Crate Group)

### Slice 1 — Egress Proxy, MITM & Certs (`vb-egress-io`, `vb-proxy`, `vb-egress`)

#### Critical (Must Fix)
- [ ] **`R2-C01` (`C-05`/`H-09` still open): `tunnel_relay` permanently leaks `active_connections` and `sessions` on every normal tunnel close**
  - **Location:** `engine-rs/crates/vb-egress-io/src/session.rs:747,750-756,783-789` (and `vb-proxy/src/service.rs:500-527,699-702,833-838`)
  - **Bug:** Once `attach_upstream` sets `upstream_gone = false`, `tunnel_relay` returns after calling *only* `svc.client_closed` (on client EOF) or *only* `svc.upstream_closed` (on upstream EOF), or neither (`outcome_rx` `None`). `maybe_join` requires **both** `client_gone && upstream_gone`, so every completed `CONNECT`/`tproxy` tunnel leaks 1 slot permanently until `max_connections` (128/256) bricks all VM egress with `503`. Also in `vb-proxy/src/service.rs:699-702`, `start_mitm_with_head` ignores `LeafStatus::Failed` instead of calling `self.fail_leaf(id, msg, transport)`.
  - **Fix:** Call **both** `svc.client_closed(id, CloseCause::End)` and `svc.upstream_closed(id, CloseCause::End)` on every exit path of `tunnel_relay` (matching `forward_plain` / `end_session`), and wire `fail_leaf` in `start_mitm_with_head`.
  - **Regression test:** E2E test with `max_connections = 1` that runs and closes 3 sequential `CONNECT` tunnels (both client-closes-first and upstream-closes-first) and verifies tunnel #2/#3 succeed and `svc.stats().sessions == 0`.

- [ ] **`R2-C02` (`M-04` regression): `TokioDuplex::write`/`end`/`destroy` reorders and corrupts TCP streams under backpressure**
  - **Location:** `engine-rs/crates/vb-egress-io/src/stream.rs:125-167`
  - **Bug:** On `try_send` `Full`, `TokioDuplex` spawns a detached `tokio::task::spawn_local(async move { tx.send(...).await })`. Subsequent `write`/`end`/`destroy` calls use `try_send` and overtake the parked chunk as soon as a slot opens, corrupting TLS records (`bad_record_mac`) or prematurely closing streams.
  - **Fix:** Remove per-write `spawn_local`. Use a single strictly-FIFO queue per `TokioDuplex` (e.g., `UnboundedSender<StreamCmd>` paired with an `Arc<AtomicUsize>` in-flight item/byte high-water counter checked by `tunnel_relay` to throttle source reads, or a single `Rc<RefCell<VecDeque<StreamCmd>>>` + one writer task).
  - **Regression test:** Bidirectional high-throughput tunnel test with a slow consumer verifying exact byte-for-byte ordered delivery across > 256 chunks (> 4× queue depth) with zero corruption or truncation.

- [ ] **`R2-C03` (`M-04` regression): Permanent lost-wakeup deadlock in `tunnel_relay`**
  - **Location:** `engine-rs/crates/vb-egress-io/src/session.rs:750-795`, `vb-egress-io/src/stream.rs:57-87`
  - **Bug:** `tunnel_relay` sets `stall_upstream = true` and awaits `up_drained.notified()`, while the write pump calls `notify_waiters()` (no stored permit). If the opposite `select!` branch runs while the write pump drains all 64 slots, all notifications fire with zero waiters and `tunnel_relay` parks forever on an empty channel (symmetrically for `stall_client`).
  - **Fix:** Replace `notify_waiters()` with `notify_one()` (stores a permit) AND re-compute `stall_upstream` / `stall_client` from live queue depth before every `select!` (never parking if below high-water mark or if the write pump is closed).
  - **Regression test:** Bidirectional simultaneous saturation test where both directions hit backpressure and drain while the opposite arm is actively firing.

- [ ] **`R2-C04` (Security): Plain-HTTP `@` / `\` authority confusion bypasses policy and leaks secrets via `upstreamProxy`**
  - **Location:** `engine-rs/crates/vb-egress-io/src/session.rs:282-327,359-374`, `vb-egress-io/src/forward.rs:154`
  - **Bug:** `split_abs_url`/`split_hostport` accept `\` and `@` in authority hostnames. With `allowHosts: ["*.allowed.com"]` + `upstreamProxy`, `GET http://evil.com\.allowed.com/` passes allowlist + secret rewriting and injects the real secret before forwarding to a WHATWG-compliant corporate proxy that routes to `evil.com`; `http://foo@evil.com/` bypasses `denyHosts: ["evil.com"]`.
  - **Fix:** Fail closed (`400 Bad Request`) in `split_hostport` / `classify_explicit` on any host containing `@`, `\`, `/`, `?`, `#`, `%`, whitespace, or control chars (reusing `vb-egress/src/upstream.rs:103-111` host validation).
  - **Regression test:** Unit + e2e tests asserting `http://evil.com\.allowed.com/` and `http://foo@evil.com/` return `400` and never dial or inject secrets.

#### High (Must Fix)
- [ ] **`R2-H01` (`H-04` gap): Duplicate `Host:` headers bypass policy and are forwarded verbatim** (`vb-egress-io/src/session.rs:249-251,381,452,941`, `forward.rs:166-179,206-208`). Reject requests with >1 `Host:` header with `400 Bad Request` (RFC 7230 §5.4). Also move explicit `H-04` `Host:` check *after* `Proxy-Authorization` (`407`) and rate-limit (`429`) (`session.rs:451-467`) so unauthenticated clients cannot probe host policy.
- [ ] **`R2-H02` (`M-02` gap): Unbounded `1xx` interim response loop OOM DoS** (`vb-egress-io/src/mitm.rs:410-446`, also called by `forward.rs:282,459`). Cap interim count (e.g. `MAX_INTERIM_HEADS = 8`) and cumulative `raw.len() <= HEADER_LIMIT`; fail closed (`502`) when exceeded.
- [ ] **`R2-H03` (Stale clock): `svc.now_ms` is up to 250 ms stale on `submit_transparent`, prematurely expiring ~40% of 150 ms peek windows** (`vb-egress-io/src/server.rs:37,392-396`, `session.rs:848-854`, `vb-proxy/src/service.rs:58,302`). Refresh `svc.now_ms` (e.g. `svc.advance_clock(shared.now_ms())`) before `submit_transparent` and `submit_request` (fixes rate-limit clock accuracy too).
- [ ] **`R2-H04` (`H-06`/`H-07` gaps): Leaf cache cross-process flock, 24–48 h expiry bug, CA-rotation check, & Windows open-file rename** (`vb-egress-io/src/certs.rs:200-272,400-426`, `mitm.rs:100,124-144`):
  1. Take a cross-process flock (`dir_flock`) inside `generate_leaf` (shared `<state-dir>/mitm-ca/certs/` across VMs).
  2. Fix `leaf_in_cache_window` (`certs.rs:270`): replace `now - nb <= 2 days` (which expires valid 365-day leaves after 24–48 h!) with total-span check `na - nb <= (LEAF_VALIDITY_DAYS + LEAF_NOT_BEFORE_SKEW_DAYS + 1) * DAY_SECS` plus `nb <= now && now <= na`.
  3. Check expiry in the in-memory `RealMitmLeafProvider::cache` (`mitm.rs:124`), cap cache size (e.g. 256–1024 entries), and coalesce concurrent misses per host.
  4. Verify cached leaf was signed by the current CA (AKI / issuer / CA-hash namespace) so CA rotation/self-heal invalidates stale leaves, and treat corrupt cached leaf files as `Ok(None)` (regenerate) rather than permanent `502`.
  5. Close `file` (`drop(file)`) **before** `rename_over(&tmp, path)` in `certs.rs:405-407` (Windows `ERROR_SHARING_VIOLATION`).

#### Medium (Bundle in Slice 1)
- [ ] **`R2-M01`:** Fix multi-chunk `Content-Length` `PlaceholderViolation` returning `502` instead of `403` (`mitm.rs:972-1011`, `forward.rs:422-444` — check `violation` *before* `remaining > 0`).
- [ ] **`R2-M02`:** Make transparent plain-HTTP head read timeout a single whole-head `timeout_at(deadline, ...)` racing `shared.stopped` (`session.rs:916-933`), and add `wait_or_stopped` / timeouts to MITM request-body and `forward_plain` I/O (`mitm.rs:895-1021`, `forward.rs:230-413`).
- [ ] **`R2-M03`:** Reject unsupported non-chunked `Transfer-Encoding` (`501`) and `Transfer-Encoding` + `Content-Length` combinations (`400`) in `forward.rs:91-101` and `mitm.rs`; reject empty header names (`: v`) and bare-LF blank lines in `parse_head`; omit default `:443`/`:80` from synthesized `Host:` (`mitm.rs:873`, `forward.rs:139,157`); guard `!s.placeholder.is_empty()` in `vb-egress/src/secrets.rs:225,246`; run `body_framing` before dialing in `forward.rs:194`.

---

### Slice 2 — Worker, RPC, Mux Service, QMP & Balloon (`vb-workerd`, `vb-rpc-io`, `vb-mux-svc`, `vb-qmp-io`, `vb-qmpclient`)

#### High (Must Fix)
- [ ] **`R2-H05` (`H-22` regression): Double-release race on `attach_active` breaks single-attach exclusivity**
  - **Location:** `engine-rs/crates/vb-workerd/src/rpc.rs:127-132,356,378-385`
  - **Bug:** Both `AttachGuard::drop` and `stream_done` blindly `attach_active.store(false)`. Client 1's delayed `stream_done` can clear Client 2's active attach lock, letting Client 3 attach concurrently.
  - **Fix:** Use a monotonic `AtomicU64` token (or `(conn_id, stream_id)` ownership) and release via `compare_exchange(my_token, 0, ...)`. Add regression test proving an old `stream_done` never clears a newer attach reservation.

- [ ] **`R2-H06` (`H-14` regression): Bridged RPC reads stall up to 5 s (`tick_interval`) after `data_tx` fills**
  - **Location:** `engine-rs/crates/vb-rpc-io/src/connection.rs:453-462`, `vb-rpc-io/src/stream.rs:82-84,149-151`
  - **Bug:** When `tx.capacity() == 0`, the pump stops draining `recv_buffer`, and `StreamReceiver::read()` never wakes the pump when slots free up — stalling `CREDIT` and deferred `DATA+FIN` EOF until the 5 s ticker fires.
  - **Fix:** Share an `Arc<tokio::sync::Notify>` between `StreamReceiver` and the pump, call `notify_one()` on `data_rx.recv()`, and select on `wake.notified()` in `connection.rs`. Add regression test verifying sub-50 ms recovery when `tick_interval` is 60 s.

- [ ] **`R2-H07` (`M-11` gap): `QmpTransport::read` unbounded loop + `QmpClient::drain_reads` swallows `LineOverflow`**
  - **Location:** `engine-rs/crates/vb-qmp-io/src/transport.rs:318-343`, `vb-qmpclient/src/client.rs:386-413`, `vb-qmp-io/src/io.rs:802-818`
  - **Bug:** `QmpTransport::read()` loops reading into `received: Vec<u8>` with no byte cap (OOM before `QmpSession::feed` sees `MAX_LINE_LEN`), and `QmpClient::drain_reads()` ignores `out.violation`/`out.rejected`/`out.greeting_rejected` without closing the transport or returning.
  - **Fix:** Cap bytes drained per `QmpTransport::read()` call (e.g. 64 KiB); in `QmpClient::drain_reads()`, on `out.violation.is_some()`, forward rejections, close transport, set `Disconnected`, and return immediately.

- [ ] **`R2-H08` (`H-06` Windows bug): `vb-workerd` `atomic_write` renames temp file before closing `File` handle**
  - **Location:** `engine-rs/crates/vb-workerd/src/assembly.rs:1629-1655`
  - **Bug:** `rename_over(&tmp, path)` (`:1634`) runs while `file` is still open (`drop(file)` is at `:1636`), causing `ERROR_SHARING_VIOLATION` on Windows.
  - **Fix:** Call `drop(file)` after `file.sync_all()?` and **before** `rename_over(&tmp, path)`.

- [ ] **`R2-H09` (`C-17` / `C-18`): Balloon pressure & WHPX probe block Tokio worker threads, lack timeouts, and flash Windows console windows**
  - **Location:** `engine-rs/crates/vb-workerd/src/balloon.rs:93-166,326`, `vb-workerd/src/main.rs:658-701,964-967`
  - **Bug:** `CimMemoryPressure` (`powershell.exe`, no `CREATE_NO_WINDOW`, ~50–100 MiB CLR spike *during OOM*) and `VmStatPressure` (`vm_stat`/`sysctl` under a `std::sync::Mutex`) run synchronous, untimeouted `Command::output()` directly on the Tokio worker thread. `whpx_probe` also omits `CREATE_NO_WINDOW`, runs eagerly even when `accel == Some("tcg")`, and leaks `child` on `try_wait()` `Err(_)`.
  - **Fix:** Run pressure probes off the async thread (`spawn_blocking` / async command) with a strict timeout; set `creation_flags(CREATE_NO_WINDOW)` (`0x0800_0000`) on Windows (`balloon.rs` and `whpx_probe`); release macOS `TOTAL_KB` mutex before spawning `sysctl` and use `free.saturating_add(inactive)` (`balloon.rs:249`); skip `detect_hw_accel` when `accel_cfg == Some("tcg")` and kill+reap `child` in `whpx_probe` on every exit path. (Bonus if feasible cleanly under `unsafe_code = forbid`: prefer a lightweight native Windows memory query over spawning `powershell.exe` every `poll_ms`, e.g., a small vetted safe crate or long-lived helper — at minimum bound + `CREATE_NO_WINDOW` + `spawn_blocking`.)

#### Medium (Bundle in Slice 2)
- [ ] **`R2-M04` (`C-06` regression):** `vb-mux-svc/src/pump.rs:424-427` drops `StreamState` without sending `Inbound::Reset` when peer sends `RESET`, turning peer resets into clean EOF. Deliver `Inbound::Reset` before releasing.
- [ ] **`R2-M05` (`H-15` gap):** In `vb-mux-svc/src/pump.rs:97,150,174-191`, replace `Vec<u8>` + O(N) `drain(..n)` with `VecDeque<u8>` (or cursor buffer), enforce a hard cap on `pending_out`, and call `teardown(&mut streams)` on `wr.flush()` error.
- [ ] **`R2-M06` (`C-07` race):** Give `WorkerCore` an `Arc<StopSignal>` so `vm.stop` calls `stop.request()` synchronously right after `mark_stopping()` (`vb-workerd/src/main.rs:234-257,312-331`, `rpc.rs:411-415`) — eliminating the race where QEMU exiting before the `cmd_rx` forwarder runs misclassifies an intentional stop as `Failed/qemu-exit`.
- [ ] **`R2-M07` (`vb-rpc-io`):** Handle `Event::PeerRestarted` (`vb-rpc-io/src/connection.rs:416-420`) by clearing `self.rpc`, resetting `self.rpc_open = 0`, and draining `self.bridges` via `stream_done`. Also clear stale closed `pending_reply` after `cmd_timeout` (`connection.rs:596-612`), and pass the owned `Semaphore` permit directly in `vb-rpc-io/src/pipe.rs:338,389`.
- [ ] **`R2-M08`:** Fix `ChildHandle::wait_exit` (`vb-workerd/src/child.rs:150-159`, `assembly.rs:625-632`) so a dropped supervisor `watch::Sender` doesn't hot-spin at 100% CPU, and set `opts.mode(0o600)` at creation for `worker.pid.tmp` (`vb-workerd/src/lock.rs:318-322`).

---

### Slice 3 — CLI, Windows `sshbridge`, Registry & Arbitration (`vb-bin`, `vb-registry-fs`, `vb-arbitrate`)

#### High (Must Fix)
- [ ] **`R2-H10` (`C-13` residual): Windows `vb __sshbridge` full-duplex stall, unbounded `ERROR_PIPE_BUSY` loop, & stdin-EOF tail drop**
  - **Location:** `engine-rs/crates/vb-bin/src/transport.rs:243-253,280-318`
  - **Bug:** (a) `ERROR_PIPE_BUSY` loops forever with no deadline. (b) `pipe_write.write_all(&chunk).await` (`:285`) and synchronous blocking `writer.write_all()` (`:307-309`) run inline inside one `current_thread` `select!` loop, starving the opposite direction under bidirectional bulk SSH traffic. (c) `select!` can pick `chunk_rx == None` while `pipe_read` still has unread remote bytes.
  - **Fix:** Bound `ERROR_PIPE_BUSY` retries with a deadline (e.g. 5–10 s); run `stdin → pipe_write` and `pipe_read → stdout` as genuinely concurrent tasks (with blocking stdout writes offloaded via a dedicated writer task/channel) so neither direction blocks the IOCP reactor; drain pending remote bytes before exiting on stdin EOF.

- [ ] **`R2-H11` (`C-15` bug): macOS `enumerate_qemu` omits `-ww` on `ps`, truncating QEMU argv and breaking orphan reaping**
  - **Location:** `engine-rs/crates/vb-registry-fs/src/lib.rs:170`
  - **Bug:** `ps -axo pid=,uid=,command=` truncates `command=` to terminal width / 79 cols on macOS/BSD, cutting off `-blockdev ...,filename=<vm_dir>/overlay.qcow2` so `find_owner` misses real ValenceBox orphans.
  - **Fix:** Use `["-axwwo", "pid=,uid=,command="]`.

- [ ] **`R2-H12` (`C-16` bug): `SystemProbe::free_bytes` fails (`0` → exit 3) on relative `--state-dir` and stalls on offline Windows mapped drives**
  - **Location:** `engine-rs/crates/vb-arbitrate/src/probe.rs:77,102-115,156-164,193-201`
  - **Bug:** Relative `--state-dir` fails on Windows (`drive_letter_from_display` → `None`) and POSIX (single-component nonexistent relative path walks `parent()` to `""`, `.exists() == false`); Windows enumerates all `Win32_LogicalDisk` instances (including offline SMB drives) without `-Filter`; POSIX `df -kP` lacks `"--"` and breaks when `Filesystem` contains spaces (macOS automounts/SMB).
  - **Fix:** Absolutize `at_path` with `std::path::absolute(at_path)` first; push `-Filter "DeviceID='{letter}:'"` into WMI on Windows; pass `.env("LC_ALL", "C")` + `["-kP", "--"]` to `df` and locate `Available` relative to the `Capacity%` column.

#### Medium (Bundle in Slice 3)
- [ ] **`R2-M09` (`C-15`/`M-20`):** Set `.env("LC_ALL", "C")` on POSIX `Command::new("kill")` at `vb-registry-fs/src/lib.rs:398,493` so localized EPERM stderr on non-English macOS/BSD is never misclassified as "already dead".
- [ ] **`R2-M10` (`M-17` gap):** Port the Windows `clear_read_only_tree` retry into `FsRegistryStore::remove_path` (`vb-registry-fs/src/lib.rs:375-381`) so `vb doctor` can reap crashed base-import `.tmp-*` dirs on Windows.
- [ ] **`R2-M11` (`vb-registry-fs` Windows + flake):** Push `-Filter "Name LIKE 'qemu-system-%'"` + UTF-8 `OutputEncoding` into Windows `enumerate_qemu` (`lib.rs:193-199`) and handle `\"` backslash-run escapes in `split_win_command_line` (`:260-284`); investigate/harden the parallel-load flake in `tests::walker_finds_a_live_qemu_named_process` (`lib.rs:1352-1387`, e.g. unique per-test temp dir suffix + brief retry/diagnostic on `/proc` read) and remove the unused `vb-hash` dependency in `vb-registry-fs/Cargo.toml:33`.
- [ ] **`R2-M12` (`vb-bin` minor):** Use full 3-file + manifest attestation in `vb-bin/src/rebuild.rs:77` (matching `H-30` `base_image_ok`), double `%` → `%%` in `UserKnownHostsFile` (`vb-bin/src/cli.rs:1095-1103`), and clean stale comments in `transport.rs:24-25` and `vb-registry-fs/src/lib.rs:508-509`.

---

### Slice 4 — WebDAV Share & Guest Daemon (`vb-share-fs`, `vb-webdav`, `guest/guest-mux`)

#### High (Must Fix)
- [ ] **`R2-H13` (`C-04` bug): `remove_link` uses recursive `std::fs::remove_dir_all` on `meta.is_dir()` reparse points + no real NTFS junction test**
  - **Location:** `engine-rs/crates/vb-share-fs/src/disk.rs:461-484,1656-1713`
  - **Bug:** `disk.rs:480` runs `std::fs::remove_dir_all(host)` on any directory reparse point that isn't `is_symlink_dir()` (a leftover from misdiagnosing `symlink_dir` before `1f3b5bd`), risking recursive deletion on non-link reparse dirs (OneDrive Cloud Files / ProjFS / WSL). The test at `:1656-1713` only creates `symlink_dir`, never a real NTFS junction (`IO_REPARSE_TAG_MOUNT_POINT`).
  - **Fix:** Replace `std::fs::remove_dir_all(host)` at `disk.rs:480` with `std::fs::remove_dir(host)` (Win32 `RemoveDirectoryW` unlinks NTFS junctions directly regardless of target contents and fails closed on non-empty real directories). Add a Windows test creating a real junction via `cmd /C mklink /J` (needs no admin/Developer Mode) against a non-empty target outside root, proving `stat`/`read`/`delete`/`remove_tree` refuse/unlink safely without touching target files.

- [ ] **`R2-H14` (`M-26` security bug): `clear_readonly_if_present` uses `std::fs::metadata` (follows symlinks/reparse points) & `DELETE` still fails on Windows read-only files**
  - **Location:** `engine-rs/crates/vb-share-fs/src/disk.rs:370,433-439,529-540,657-661`
  - **Bug:** `clear_readonly_if_present` calls `std::fs::metadata(host)` (follows symlinks, violating `disk.rs:22-24`) before `set_permissions`. Meanwhile `DiskStore::delete` and `remove_file_lenient` (`remove_tree`) never clear read-only on Windows, so WebDAV `DELETE` of a read-only file returns `403`.
  - **Fix:** Switch `clear_readonly_if_present` to `std::fs::symlink_metadata(host)` (refusing `is_symlink() || is_reparse_point(&meta)` with `StoreError::Symlink`), and invoke it before `remove_file` in `remove_file_lenient` and `DiskStore::delete` on `#[cfg(windows)]`. Also trim trailing spaces before `.` in `is_windows_reserved_name` (`disk.rs:512`, catches `"CON .txt"`) and delete the broken `let _ = (host_from, host_to);` in the `#[cfg(not(any(unix, windows)))]` arm (`disk.rs:779`).

- [ ] **`R2-H15` (`C-03` Windows edge): `same_entry` existence-blind case-folding silently destroys distinct files on case-sensitive NTFS directories**
  - **Location:** `engine-rs/crates/vb-share-fs/src/disk.rs:50-62,715-717,744-776`
  - **Bug:** On Windows, `same_entry("/foo.txt", "/Foo.txt")` returns `Ok(true)` without verifying file identity; `ShareFs::move_resource` then bypasses `Overwrite: F` (412) and `std::fs::rename` (`MOVEFILE_REPLACE_EXISTING`) silently overwrites a distinct `/Foo.txt` in case-sensitive NTFS directories (WSL / `fsutil`).
  - **Fix:** Check real Windows file identity (e.g., `same-file` crate if approved, or verify via `symlink_metadata` + probe whether the parent dir is case-sensitive before treating folded names as identical) and correct the inaccurate comment at `disk.rs:57-60,747-749`.

#### Medium (Bundle in Slice 4)
- [ ] **`R2-M13` (`M-29`):** Reject multi-colon XML qualified names (`<D:a:b/>`) and empty prefix/local in `vb-webdav/src/xml/parse.rs:82-92` so `Prop::write` never emits ill-formed `<D:a:b xmlns=""/>`.
- [ ] **`R2-M14` (`H-34`/`M-30`):** In `guest/guest-mux/src/main.rs`:
  1. Reject duplicate `id` already in `streams` or `pending` with `MT_OPEN_FAIL` (fixes fd leak at `:1190`), cap `pending.len()`, and add a connect timeout (e.g. 10 s) swept in the poll loop.
  2. Guard `maybe_grant` (`:1200-1208`) with `if s.fin_from_host { return; }` (stops post-FIN `MT_CREDIT`).
  3. Bound `in_buf` in the read loop (`:700-718`) and shrink capacity when empty and `> 4 MiB` (`:1134-1136`).

---

### Slice 5 — Build Scripts, CI/Release, Clippy & Pre-Merge Hygiene

#### High (Must Fix)
- [ ] **`R2-H16` (`M-34` still open): `source scripts/setup.sh` still kills default macOS `zsh` terminals**
  - **Location:** `scripts/setup.sh:40-48,71,248`
  - **Bug:** Under default `zsh` (`FUNCTION_ARGZERO` on), `$0` equals `scripts/setup.sh`, so `case "$0" in *setup\.sh)` sets `EXECUTED=1`, executes `set -u`, and exits the caller's terminal with `exit 0`. Line `:41` also calls `exit 1` before detecting sourced mode.
  - **Fix:** Check `case "${ZSH_EVAL_CONTEXT:-}" in *:file*) EXECUTED=0 ;; esac` for `zsh` and `[ "${BASH_SOURCE:-}" != "$0" ]` for `bash`; use `return 1 2>/dev/null || exit 1` on `:41`.

#### Medium (Bundle in Slice 5)
- [ ] **`R2-M15` (`M-33` still partial):** In `scripts/build-guest.sh:179-208,239`, defer `mv -f` of `vmlinuz*.bin.tmp` and `initramfs*.bin.tmp` until **after** `mkfs.ext4`, `qemu-img convert`, and `qemu-img create` succeed, and write `base-manifest*.json` via `.tmp` + `mv -f`.
- [ ] **`R2-M16` (`C-19a`/`H-37`):** Check both `vb-bin` AND `vb-workerd` in `needs_rust_build` (`scripts/setup.sh:134`) and `Test-NeedsRustBuild` (`scripts/setup.ps1:165`); fix `scripts/setup.ps1:202` so `-Fast` falls back to `$VbDebug` before failing; wrap the `-Install` stub (`scripts/setup.ps1:286-295`) in `setlocal` / `endlocal`.
- [ ] **`R2-M17` (CI, release & clippy):**
  1. Fix `vb-egress-io/tests/e2e.rs:894` (`clippy::useless_format` on `rustc 1.100.0`).
  2. Wire `guest/tests/shutdown-flush-guard.sh` into `.github/workflows/ci.yml` (Linux leg) and parameterize the shell (`${TEST_SH:-$(command -v dash || echo /bin/sh)}`) so it runs cleanly on Fedora/macOS too.
  3. Replace `ls valencebox-*` in `.github/workflows/release.yml:419` with explicit `test -f` checks for all 6 expected archive filenames, and remove the personal host comment `(titan)` at `release.yml:66`.
- [x] **`R2-M18` (Pre-merge docs & manifest cleanup):**
  1. Fix stale notes in `docs/howto-rust-demo-test.md:132-134` (Windows balloon now has `C-17`), `engine-rs/gates/README.md:309-314` (`vb-client` compiles), and `vb-hash/Cargo.toml:29` (dead 404 repo URL → real repo URL).
  2. Archive or clean up the temporary remediation handovers (`docs/HANDOVER-pre-merge-fixes.md`, `docs/HANDOVER-windows-ci.md`, `docs/HANDOVER-P11-egress-plain-http.md`, and this file once complete) before merging to `main`. — **DONE (2026-12-29, pre-merge):** `HANDOVER-windows-ci.md` + `HANDOVER-P11-egress-plain-http.md` archived earlier (S5); `HANDOVER-pre-merge-fixes.md` + this file moved to `docs/archive/` at final sign-off, relative links re-pointed to `../REVIEW-2026-12-28-pre-merge.md`, and the cross-reference in `docs/REVIEW-2026-12-28-pre-merge.md:8` updated to `./archive/HANDOVER-pre-merge-fixes.md`.

---

## 3. Owner Decisions & Final Sign-Off Before Merge to `main`

Confirm these 3 explicit owner decisions before clicking Merge on PR #18:
1. **`H-26` Windows `vb attach` cooked-mode residual (`vb-bin/src/cli.rs:1475-1479`)**: Acceptable as a documented Windows limitation for this merge (keeping `unsafe_code = forbid`), or wire Win32 `SetConsoleMode` now?
2. **Workspace version (`engine-rs/Cargo.toml:71`)**: Keep `0.0.0` until the first Rust release tag, or bump now?
3. **3-OS live VM smoke test** (after Slices 1–5 land and 3-OS CI is green):
   - Linux (KVM), macOS (Apple Silicon HVF), and Windows 11 (WHPX): `vb create` (fresh `--state-dir` + relative `--state-dir`), `vb start`, `vb ls`, `vb ssh` (bulk transfer), plain HTTP + MITM HTTPS egress (**> 128 sequential tunnels** to confirm `R2-C01`), host↔guest WebDAV sync (incl. guest→host `MOVE` and case-only rename), `vb stop` (confirm host workspace intact), `vb rm`.
