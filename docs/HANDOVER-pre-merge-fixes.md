# HANDOVER — Pre-Merge Remediation for `plan/rust-rewrite`

- **Date:** 2026-12-28
- **Target branch:** `plan/rust-rewrite` (reviewed at `0fe3b0a`, 126 commits ahead of `main`)
- **Full findings report:** [`docs/REVIEW-2026-12-28-pre-merge.md`](./REVIEW-2026-12-28-pre-merge.md)
- **Goal:** Resolve all merge-blocking and high-priority issues found in the 2026-12-28 pre-merge audit so `plan/rust-rewrite` can be merged cleanly to `main` across **Linux, macOS, and Windows**.

---

## 1. Non-Negotiable Ground Rules

1. **All three host OSes (Linux, macOS, Windows) are merge-blocking.** Do not defer Windows or macOS fixes as post-merge follow-ups.
2. **Oracle freeze (`AGENTS.md`):** `sandbox/` is a read-only TS reference oracle. **Never modify `sandbox/src/**` or `sandbox/test/**`.** Cite it only to verify historical behavior.
3. **Workspace safety & minimalism (`engine-rs/Cargo.toml`, `docs/rewrite/RUST-STANDARDS.md`):**
   - Keep `unsafe_code = "forbid"` on all crates (except the single audited signal wrapper in `vb-qemu-proc` — if Windows/macOS OS probes require FFI, prefer minimal vetted safe crates or isolate any FFI cleanly with explicit justification, keeping pure domain crates dependency-free).
   - Keep MSRV compatibility (`rust-version = "1.93.1"` in `engine-rs/Cargo.toml`).
4. **Do not touch live user VM state (`~/.local/share/valencebox`)** or running VMs during development/testing.
5. **Keep all verification checks green after every wave:**
   ```sh
   cd engine-rs
   cargo test --workspace
   cargo clippy --workspace --all-targets -- -D warnings
   cd ../guest/guest-mux
   cargo test
   cargo clippy --all-targets -- -D warnings
   ```
   (Plus Windows/macOS cross-checks or CI matrix verification once `.github/workflows/ci.yml` is wired in Wave 4.)

---

## 2. Prioritized Execution Plan (Waves 1–4)

Every ID below (`C-01`…`M-37`) maps directly to its exact `file:line`, root cause, and fix direction in [`docs/REVIEW-2026-12-28-pre-merge.md`](./REVIEW-2026-12-28-pre-merge.md). Add focused regression tests for every Critical and High fix.

### Wave 1 — Security, Data-Loss & Repo Hygiene Blockers (Do First)
- [ ] **`C-01`** MITM `Host` header routing bypasses `allowHosts`/`denyHosts` (`vb-egress-io/src/mitm.rs:618-665`, `vb-proxy/src/service.rs:413-420`). Add regression test: MITM session to allowed secret host sending `Host: blocked.example` must NOT dial `blocked.example`.
- [ ] **`C-02`** Remove `-force /workspace` from `guest/usr/local/libexec/shutdown-flush.sh:59-60` and guard flush on `.valence-sync-marker` + existing `/root/.unison/ar*` archive.
- [ ] **`C-03`** Fix case-insensitive WebDAV `MOVE` self/ancestor deletion (`vb-sharefs/src/service.rs:320-328`, `vb-share-fs/src/disk.rs:450-465`) using OS file identity before pre-deleting `host_to`; also fix `M-25` (`Destination` query/fragment/scheme & `Overwrite` validation) and `M-26` (atomic file→file `rename`, Windows read-only/ADS/reserved names).
- [ ] **`C-04`** Block Windows NTFS directory junctions / mount points (`FILE_ATTRIBUTE_REPARSE_POINT`) in `vb-share-fs/src/disk.rs:141,194,269` and remove Windows directory symlinks with `remove_dir`.
- [ ] **`C-19b`** Remove `test/mytestvm-provision/` (corporate `adesso` endpoints, personal LAN hosts/paths, vendored `searxng-mcp`).
- [ ] **`H-04`**, **`H-05`**, **`H-06`**, **`H-07`**, **`H-16`**, **`H-18`**, **`H-19`**, **`H-21`**:
  - Enforce `Host:` header policy on transparent/explicit plain HTTP (`H-04`) and strip all trailing dots in `normalize_host` (`H-05`).
  - Atomic `0600` private key/token writes + locked CA / deduplicated cached leaf generation (`H-06`) + bounded leaf validity window `[now-1d, now+365d]` (`H-07`).
  - Replace/harden `inject_transparent` loopback seam (`H-16`, peer check or `tokio::io::duplex` + async).
  - Add `flock` lockfile to POSIX `vb-workerd/src/lock.rs` (`H-18`).
  - Escape commas (`,,`) in all QEMU option paths (`H-19`).
  - Cap `vb-mux` `Stream::recv_buffer` (`H-21`).

### Wave 2 — Core Engine Reliability & Protocol Correctness (All OSes)
- [ ] **`C-05`** Fix `active_connections` permanent leak in `vb-egress-io/src/session.rs:469-505` & `vb-proxy/src/service.rs` (add regression test running > `max_connections` sequential `CONNECT`/failed dials). Also fix **`H-09`** (`sessions.remove(&id)` on close).
- [ ] **`C-06`** Fix `vb-mux` `exchange_complete()` dropping unread `recv_buffer` bytes (`vb-mux/src/stream.rs:205-207`, `channel.rs`, `vb-rpc-io`, `vb-mux-svc`). Add regression test with `DATA`+`FIN` in one read batch after local `FIN`.
- [ ] **`C-07`** Watch QEMU child exit in `vb-workerd/src/main.rs:285-289` (`select!` against `stop.wait()`), writing honest `LastExit` (`QemuExit` / clean guest shutdown) and tearing down cleanly.
- [ ] **`C-08`**, **`C-09`**, **`C-10`**, **`M-01`**: Fix plain-HTTP forwarding (`head.rest` body prefix, preserve `?query` in `split_abs_url`, append upstream `Proxy-Authorization` *after* `rewrite_headers`, return 403 on `PlaceholderViolation`, sanitize response headers, rewrite bodies / handle chunked).
- [ ] **`H-01`**, **`H-02`**, **`H-03`**, **`H-08`**, **`H-10`**: Fix `svc.tick()` / `connect_slot` race (`H-01`), Happy Eyeballs 100% CPU spin & stagger (`H-02`), admit before `read_head` + timeouts (`H-03`), wire `maxConnections`/`rateLimitPerMin` (`H-08`), add timeout to DNS + upstream `CONNECT` handshake (`H-10`).
- [ ] **`H-12`**, **`H-13`**, **`H-14`**, **`H-15`**, **`H-17`**, **`H-22`**:
  - Balloon retry missing `continue;` (`H-12`) + settled `QmpIo::set_balloon` (`M-14`).
  - `vb-rpc-io` credit-exhaustion backpressure (`H-13`) & AB-BA pump deadlock (`H-14`) + `attach_active` guard leak (`H-22`).
  - `vb-mux-svc` split writer to prevent full-duplex tunnel deadlock (`H-15`).
  - Fix serial double-broadcast (`H-17`, forward `Data` only).
- [ ] **`H-24`**, **`H-25`**, **`H-29`** (Unix `UserKnownHostsFile`), **`H-30`**, **`H-31`**:
  - Wire `vb_arbitrate::check_workspace_uniqueness` into `vb create` (`H-24`) and `run_arbitration` into `vb start` (`H-25`).
  - Quote `UserKnownHostsFile` in `vb ssh` (`H-29`), verify all 3 base files + manifest in `base_image_ok` & canonicalize `staged_dir` (`H-30`), stop `vb __sshbridge` on remote EOF (`H-31`).
- [ ] **`H-32`**, **`H-33`**, **`H-34`**, **`H-35`**, **`H-40`**:
  - Bound `ShareHttpServer` streamed `GET` to `Content-Length` (`H-32`) and drain `JoinSet` (`H-33`).
  - Make `guest-mux` port-forward `connect(2)` non-blocking (`H-34`) and fix `valencebox-egress-ready.sh` route check (`H-35`).
  - Fix clippy errors in `vb-sharefs/src/service.rs:430` and `guest/guest-mux/src/main.rs:327,335`, and remove the 4 unused workspace dependencies (`H-40`).

### Wave 3 — Windows & macOS Platform Parity
- [ ] **`C-11`** Replace `/dev/urandom` in `vb-workerd/src/nonce.rs` with cross-platform OS CSPRNG.
- [ ] **`C-12`** Preserve minimal Windows system env allowlist in `vb-qemu-proc` and `vb-qemu-img` instead of bare `env_clear()`.
- [ ] **`C-13`** Rewrite Windows `vb __sshbridge` (`vb-bin/src/transport.rs:145-171`) with overlapped async named pipes (`tokio::net::windows::named_pipe`) + `ERROR_PIPE_BUSY` retry; also fix **`H-27`** (`vb-bin/src/mux_transport.rs` `ERROR_PIPE_BUSY` retry).
- [ ] **`C-14`** Load OS native root certificates (Windows Cert Store, macOS Keychain, Linux `SSL_CERT_FILE`/bundles) for MITM upstream TLS in `vb-egress-io/src/mitm.rs`.
- [ ] **`C-15`** Implement real `socket_connects`, `pid_alive`, `enumerate_qemu`, and `kill_worker` escalation on **both macOS and Windows** in `vb-registry-fs/src/lib.rs`, plus Windows path fixes in `vb-worker/src/reconcile.rs` (`H-20`) and `vb-registry/src/store.rs` (`H-30`).
- [ ] **`C-16`** Fix `vb-arbitrate/src/probe.rs`: walk `path` to nearest existing ancestor (fixes fresh Linux/macOS `vb create`), and add native Windows disk + RAM probes.
- [ ] **`C-17`** Implement Option B balloon host-pressure sources for **macOS** and **Windows** in `vb-workerd/src/balloon.rs` (gate `ProcMemInfo` to `target_os = "linux"`).
- [ ] **`C-18`** Implement Windows WHPX capability probe in `vb-workerd/src/main.rs:504-522`.
- [ ] **`C-19a`**, **`H-11`**, **`H-23`**, **`H-26`**, **`H-28`**, **`H-29`** (Windows), **`H-36`**, **`H-37`**, **`H-38`**:
  - Add native `scripts/setup.ps1` (`C-19a`) and fix `scripts/setup-shell.ps1` (`M-35`).
  - Fix Windows worker detachment flags (`H-23`), `expand_home` `~\` (`H-11`), `resolve_lexical` drive/UNC prefixes (`H-28`), `win32_quote` (`H-29`), `vb attach` raw console (`H-26`), `TEMP`/`TMP` (`M-15`), `set_read_only` cleanup (`M-17`), case-insensitive `sanitize_worker_env` (`M-22`), Windows forward pipe init/accept (`M-13`), `VmId` reserved names (`M-24`).
  - Fix `scripts/setup.sh` for `dash` (`H-36`), macOS `find -quit` / Apple Silicon `-arm64` / `docker` preflight (`H-37`), and `source` / `zsh` exit (`M-34`).
  - Fix `scripts/build-qemu.sh` macOS build (`H-38`) and `scripts/build-guest.sh` atomic staging & cross-arch `binfmt` (`M-33`).

### Wave 4 — Medium Cleanup, CI/Release Pipelines, Gates & Docs
- [ ] **`C-19c`** Add Linux, macOS, and Windows Rust CI jobs to `.github/workflows/ci.yml` and update/gate `.github/workflows/release.yml` for Rust binaries (`vb-bin`, `vb-workerd`).
- [ ] **`H-39`** Fix `engine-rs/gates/m6-gates.json` (`share-store-disk` count, `strict-boot-native-kvm` `vb ssh`, remove hardcoded `/home/semidark` & `/tmp/opencode`) and refresh `engine-rs/gates/README.md`.

---

## 2b. Progress Log — `vb-proxy` machine half (branch `fix/premerge-proxy-lifecycle`)

Machine-side remediation for **C-01, C-05, H-01, H-09** landed in `crates/vb-proxy/*`
(`cargo test -p vb-proxy` 41 tests green, clippy `-D warnings` green). Summary of the
contract the **driver branch (`vb-egress-io`)** must consume:

- **`MitmRoute::Denied(DenyReason)` added** — `submit_mitm_request` now enforces
  `policy.host_ok` + `policy.port_ok` on the decrypted request target (C-01 defense
  in depth). The current driver's exhaustive match (`vb-egress-io/src/mitm.rs:648`)
  breaks compilation until it adds an arm; the driver must write the 403 over TLS
  (e.g. `mitm_abort(..., 403, "Forbidden", &format!("Egress denied: {}\n", reason.message()))`)
  and then close the session. Per-request denial does **not** release the admission
  slot (the TLS stream stays counted until the driver closes it).
- **`tick()` is now clock-only** — peek-expired sessions return as
  `Action::Dial { id, target }` (per session, emitted once); the machine never dials
  from `tick`. The driver must perform each dial attributed to `id` and report via
  `dial_outcome(id, …)`; peek EOF must be reported via `client_closed(id, End)` (abort),
  never dialed. The `connect_slot` priming dance around `svc.tick()` in
  `vb-egress-io/src/server.rs:369-376` and `session.rs:563-565` is obsolete for the
  tick path. The `Action::Dial` variant now carries the session `id`.
- **Terminal transitions release the slot and drop the session immediately**
  (`Denied`/`Failed`, incl. dial/leaf failures and the head-buffer guard), and
  both-sides joins remove `Closed` sessions from the map — `client_closed`/
  `upstream_closed` on a finished session are idempotent no-ops, so the current
  driver's dial-failure exit path no longer leaks admission (C-05) or map entries
  (H-09). `is_drained()` == empty inventory; `stats().sessions` holds live sessions only.
- New public driver hooks: `host_allowed(&str)` / `port_allowed(u16)`.
- Admission boundary unchanged (`>=` pre-increment == oracle `>` post-increment on
  `trackConnection`: admit exactly `max_connections`, reject the (max+1)-th with 503);
  covered by a boundary regression test. `maxConnections` default wiring is left to
  the H-08 branch as instructed.
- [ ] Address remaining Medium findings (`M-02`–`M-12`, `M-16`, `M-18`–`M-21`, `M-23`, `M-27`–`M-32`) prioritized by impact (especially `M-02` MITM `Connection: close`/`100-continue`, `M-05` JSON depth cap, `M-07` SIGTERM `mark_stopping`, `M-08` `vb-mux-io` 5× clock, `M-09` `vb-rpc-io` connection leak, `M-12` 120 s boot-stop wait, `M-19` `rebuild` clearing `stop-uncertain.json`, `M-21` `vb logs` path traversal, `M-27`–`M-32` share/guest hardening).
- [ ] **`M-36`**, **`M-37`**: Set `engine-rs/Cargo.toml` `license = "AGPL-3.0-only"` (confirm with owner if needed) and intentional `version`; reconcile `AGENTS.md` (remove `sandbox/` contradictions, fix `flag > env`), `README.md`, `docs/howto-rust-demo-test.md`, `docs/release-pipeline.md`, and archive `docs/HANDOVER-rust-rewrite.md`.
- [ ] Update `.gitignore` (`**/target/`) and delete any leftover local `sandbox/guest/` build directory.

---

## 3. Pre-Merge Sign-Off Checklist

Before opening/merging the PR into `main`, confirm every box:
- [ ] All `C-01`–`C-19c` blockers fixed with regression tests.
- [ ] `cargo test --workspace` and `cargo clippy --workspace --all-targets -- -D warnings` pass on **Linux, macOS, and Windows** in CI (`.github/workflows/ci.yml`).
- [ ] `guest/guest-mux` tests and `clippy -D warnings` pass cleanly.
- [ ] `git status` clean; no `test/mytestvm-provision/` or personal/corporate strings (`adesso`, `semidark`, `.lan`, `/tmp/opencode`) remain in tracked product files or gate manifests.
- [ ] Live smoke test verified on Linux, macOS (incl. Apple Silicon), and Windows: `vb create` (on a fresh `--state-dir`), `vb start`, `vb ls`, `vb ssh`, plain HTTP + MITM HTTPS egress (>128 tunnels), host↔guest WebDAV sync (incl. guest→host `MOVE` and case-only rename), `vb stop` (verifying host workspace intact), `vb rm`.
