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
- [ ] **`C-01`** MITM `Host` header routing bypasses `allowHosts`/`denyHosts` (`vb-egress-io/src/mitm.rs:618-665`, `vb-proxy/src/service.rs:413-420`). Add regression test: MITM session to allowed secret host sending `Host: blocked.example` must NOT dial `blocked.example`. (merged: P10 driver @ `1f2f0b4` with P01 machine half @ `08dfe2e`/`7ac8fc7` — routes to intercepted target, `Denied` arm wired)
- [x] **`C-02`** Remove `-force /workspace` from `guest/usr/local/libexec/shutdown-flush.sh:59-60` and guard flush on `.valence-sync-marker` + existing `/root/.unison/ar*` archive. (merged: P03 @ `a9b477c`, regression tests `7c6c5ac`)
- [ ] **`C-03`** Fix case-insensitive WebDAV `MOVE` self/ancestor deletion (`vb-sharefs/src/service.rs:320-328`, `vb-share-fs/src/disk.rs:450-465`) using OS file identity before pre-deleting `host_to`; also fix `M-25` (`Destination` query/fragment/scheme & `Overwrite` validation) and `M-26` (atomic file→file `rename`, Windows read-only/ADS/reserved names). (in flight: `fix/premerge-share-move-safety` @ `7acfa9b`, unmerged)
- [ ] **`C-04`** Block Windows NTFS directory junctions / mount points (`FILE_ATTRIBUTE_REPARSE_POINT`) in `vb-share-fs/src/disk.rs:141,194,269` and remove Windows directory symlinks with `remove_dir`.
- [x] **`C-19b`** Remove `test/mytestvm-provision/` (corporate `adesso` endpoints, personal LAN hosts/paths, vendored `searxng-mcp`). (merged: P00 @ `d2050a9` — confirmed absent from the tracked tree at `2c8b39d`)
- [ ] **`H-04`**, **`H-05`**, **`H-06`**, **`H-07`**, **`H-16`**, **`H-18`**, **`H-19`**, **`H-21`** (partially landed — `H-18` + `H-21` merged, rest open; see §4):
  - Enforce `Host:` header policy on transparent/explicit plain HTTP (`H-04`) and strip all trailing dots in `normalize_host` (`H-05`).
  - Atomic `0600` private key/token writes + locked CA / deduplicated cached leaf generation (`H-06`) + bounded leaf validity window `[now-1d, now+365d]` (`H-07`).
  - Replace/harden `inject_transparent` loopback seam (`H-16`, peer check or `tokio::io::duplex` + async).
  - Add `flock` lockfile to POSIX `vb-workerd/src/lock.rs` (`H-18`). (merged: P05 @ `4cb93e5` — safe `fs2` =0.4.3 wrapper, `unsafe_code = forbid` intact)
  - Escape commas (`,,`) in all QEMU option paths (`H-19`).
  - Cap `vb-mux` `Stream::recv_buffer` (`H-21`). (merged: P04 @ `3a6d126`)

### Wave 2 — Core Engine Reliability & Protocol Correctness (All OSes)
- [ ] **`C-05`** Fix `active_connections` permanent leak in `vb-egress-io/src/session.rs:469-505` & `vb-proxy/src/service.rs` (add regression test running > `max_connections` sequential `CONNECT`/failed dials). Also fix **`H-09`** (`sessions.remove(&id)` on close). (merged: P10 driver @ `1f2f0b4` with P01 machine half @ `08dfe2e`/`823c469` — terminal transitions release slots, `sessions.remove` on close)
- [ ] **`C-06`** Fix `vb-mux` `exchange_complete()` dropping unread `recv_buffer` bytes (`vb-mux/src/stream.rs:205-207`, `channel.rs`, `vb-rpc-io`, `vb-mux-svc`). Add regression test with `DATA`+`FIN` in one read batch after local `FIN`. (**PARTIAL — not fully closed:** `vb-mux` core drain-before-release merged P04 @ `3a6d126`; the two consumer halves — `vb-rpc-io` `connection.rs` and `vb-mux-svc` `pump.rs` — are still in flight on `fix/premerge-rpc-backpressure` (P12) / `fix/premerge-mux-service-pump` (P13))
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
- [ ] **`H-32`**, **`H-33`**, **`H-34`**, **`H-35`**, **`H-40`** (partially landed — `H-35` + the `H-40` dependency half merged, rest open; see §4):
  - Bound `ShareHttpServer` streamed `GET` to `Content-Length` (`H-32`) and drain `JoinSet` (`H-33`).
  - Make `guest-mux` port-forward `connect(2)` non-blocking (`H-34`) and fix `valencebox-egress-ready.sh` route check (`H-35`). (merged: P03 @ `d74b502`)
  - Fix clippy errors in `vb-sharefs/src/service.rs:430` and `guest/guest-mux/src/main.rs:327,335`, and remove the 4 unused workspace dependencies (`H-40`). (deps half merged: P00 @ `9ff2f8a` — documented deviation: 3 deps moved to `[dev-dependencies]` because integration tests use them, only `vb-mux-io` pruned outright; the `vb-sharefs` clippy half already passes on that branch, the `guest-mux` `forget_non_drop` pair stays red until P14)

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
- [x] **`C-19c`** Add Linux, macOS, and Windows Rust CI jobs to `.github/workflows/ci.yml` and update/gate `.github/workflows/release.yml` for Rust binaries (`vb-bin`, `vb-workerd`). (merged: P00 @ `bef7c65` — the `ci.yml` Rust job (ubuntu-24.04/macos-latest/windows-latest, MSRV 1.93.1, `fail-fast: false`) plus the guest-mux linux leg; the `release.yml` Rust-binary gating half is still open)
- [ ] **`H-39`** Fix `engine-rs/gates/m6-gates.json` (`share-store-disk` count, `strict-boot-native-kvm` `vb ssh`, remove hardcoded `/home/semidark` & `/tmp/opencode`) and refresh `engine-rs/gates/README.md`.
- [ ] Address remaining Medium findings (`M-02`–`M-12`, `M-16`, `M-18`–`M-21`, `M-23`, `M-27`–`M-32`) prioritized by impact (especially `M-02` MITM `Connection: close`/`100-continue`, `M-05` JSON depth cap, `M-07` SIGTERM `mark_stopping`, `M-08` `vb-mux-io` 5× clock, `M-09` `vb-rpc-io` connection leak, `M-12` 120 s boot-stop wait, `M-19` `rebuild` clearing `stop-uncertain.json`, `M-21` `vb logs` path traversal, `M-27`–`M-32` share/guest hardening). (merged so far: `M-08` P04 @ `2587b77`, `M-16` P04 @ `3a6d126`, `M-32` P03 @ `4c9cfae`; the rest are in flight or unassigned — see §4)
- [ ] **`M-36`**, **`M-37`**: Set `engine-rs/Cargo.toml` `license = "AGPL-3.0-only"` (confirm with owner if needed) and intentional `version`; reconcile `AGENTS.md` (remove `sandbox/` contradictions, fix `flag > env`), `README.md`, `docs/howto-rust-demo-test.md`, `docs/release-pipeline.md`, and archive `docs/HANDOVER-rust-rewrite.md`. (`M-36` merged: P00 @ `d1f4be7` — `vb-egress`/`vb-hash` carry the literal AGPL too and `UNLICENSED` is gone from every tracked manifest; `M-37` version pin + the doc reconciliation still open)
- [x] Update `.gitignore` (`**/target/`) and delete any leftover local `sandbox/guest/` build directory. (merged: P00 @ `9146059` — `**/target/` is in the tracked `.gitignore` at `2c8b39d`; no leftover `sandbox/guest/` build directory is present to delete)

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

---

## 3. Pre-Merge Sign-Off Checklist

Before opening/merging the PR into `main`, confirm every box. Annotations below reflect the merged tree at `a2e5a2c` (see §4 for the per-branch ledger):

- [ ] All `C-01`–`C-19c` blockers fixed with regression tests. *(not satisfied — 17 of 21 merged: `C-01`–`C-07`, `C-11`, `C-12`, `C-15`–`C-18`, `C-19b`, `C-19c` all landed (per-branch rows in §4). Remaining unmerged: `C-08`/`C-09`/`C-10` (P11, work uncommitted), `C-13` (P19, committed unmerged), `C-19a` (P20, committed unmerged), and `C-14` (MITM upstream OS-native root CAs) which is still **unowned**)*
- [ ] `cargo test --workspace` and `cargo clippy --workspace --all-targets -- -D warnings` pass on **Linux, macOS, and Windows** in CI (`.github/workflows/ci.yml`). *(not satisfied — the Rust job exists since P00 @ `bef7c65`, but `gh run list --branch plan/rust-rewrite` returns **zero hosted runs** on the merged tree; do not tick this box on the strength of the job's existence)*
- [x] `guest/guest-mux` tests and `clippy -D warnings` pass cleanly. *(satisfied — P14 @ `5cdc1d6` fixed the `forget_non_drop` pair; re-verified locally at `792c0e9`: `cargo test` 8/8 pass, `cargo clippy --all-targets -- -D warnings` clean)*
- [ ] `git status` clean; no `test/mytestvm-provision/` or personal/corporate strings (`adesso`, `semidark`, `.lan`, `/tmp/opencode`) remain in tracked product files or gate manifests. *(substantially satisfied — every leak is purged: `test/mytestvm-provision/` gone (C-19b @ `d2050a9`), `adesso`/`.lan` 0 hits in `engine-rs`, `m6-gates.json` is host-neutral (H-39 @ `48ce361`), personal test-fixture paths purged (`d1f380c`). The only remaining `git grep` hits in `engine-rs` are the documented intentional exceptions: `engine-rs/crates/vb-hash/Cargo.toml:29` `repository = "…/semidark/valencebox-plan-rust-rewrite"` (real repo owner; 404 noted, deliberately left) and `/tmp/opencode` paths in historical markdown evidence files only (`engine-rs/gates/m6-results.md`, `engine-rs/review/*.md`). Zero `/home/semidark` hits anywhere in `engine-rs`; zero hits in code, manifests, or gate manifests)*
- [ ] Live smoke test verified on Linux, macOS (incl. Apple Silicon), and Windows: `vb create` (on a fresh `--state-dir`), `vb start`, `vb ls`, `vb ssh`, plain HTTP + MITM HTTPS egress (>128 tunnels), host↔guest WebDAV sync (incl. guest→host `MOVE` and case-only rename), `vb stop` (verifying host workspace intact), `vb rm`. *(not yet run against the merged tree — every listed step remains for the user to run; the P21 gate manifest (`engine-rs/gates/m6-gates.json`, 25 gates) is host-neutral and runnable from any checkout)*

> **Gate note (updated):** the guest-mux `clippy -D warnings` gate that was red (the `forget_non_drop` pair at `main.rs:327,335`) was closed by P14 @ `5cdc1d6` and re-verified green at `792c0e9`. What still keeps the §1 item 5 verification list open is external evidence, not local redness: hosted CI on the merged tree (box 2) and the live smoke suite on three host OSes (box 5).

---

## 4. Merge Ledger (2026-12-28, updated)

Status of every pre-merge remediation branch against `plan/rust-rewrite` (HEAD `a2e5a2c` at write time; the first edition of this ledger was written at `2c8b39d`, and this update tracks the full merge sweep from P00 through P16). Every row was verified before writing with `git log plan/rust-rewrite --oneline`, `git merge-base --is-ancestor <sha> plan/rust-rewrite`, `git branch --contains` and `git rev-list --count plan/rust-rewrite..<branch>` — nothing here is taken on trust from the remediation brief. In-flight counts are as of write time and are moving: the P19/P20/P11 worktrees are actively receiving work.

| Branch | Findings | Merged into plan/rust-rewrite | Status |
| --- | --- | --- | --- |
| `fix/premerge-foundation` (P00) | `C-19b`, `C-19c` (ci.yml half), `H-40` (deps half), `M-36` + `.gitignore` + `ci.yml` | tip @ `9ff2f8a` (linear on the `plan/rust-rewrite` first-parent chain — no merge commit; `bef7c65` ci.yml, `9146059` gitignore, `d2050a9` C-19b, `d1f4be7` M-36) | **MERGED** |
| `fix/premerge-mux-core-clock` (P04) | `C-06` core, `H-21`, `M-16`, `M-08` | @ `2587b77` (merged in `74309dd`) | **MERGED** |
| `fix/premerge-guest-sync-safety` (P03) | `C-02`, `H-35`, `M-32` + guest low items | @ `7c6c5ac` (merged in `a2dd3fa`) | **MERGED** |
| `fix/premerge-worker-lock` (P05) | `H-18` | @ `4cb93e5` (merged in `2c8b39d`) | **MERGED** |
| `fix/premerge-docs-tracker` | previous edition of this ledger (§4 as of `2c8b39d`) | @ `d3a2b25` (merged in `d04a791`) | **MERGED** |
| `fix/premerge-registry-reconcile` (P08) | `H-30`, `M-20`, `M-23` | @ `8d6fd82` (merged in `124f114`) | **MERGED** |
| `fix/premerge-qemu-process-safety` (P09) | `H-19`, `C-12`, `qemu-img` flake | @ `7dae8bc` (merged in `8d96524`) | **MERGED** |
| `fix/premerge-share-move-safety` (P02) | `C-03`, `C-04`, `M-25`, `M-26` + sharefs clippy (`H-40` half) | @ `9d09dcd` (merged in `5506478`) | **MERGED** |
| `fix/premerge-guest-mux-reliability` (P14) | `H-34`, `M-30`, `M-31`, guest-mux clippy (`H-40` last red gate) | @ `c2701da` (merged in `5cdc1d6`) | **MERGED** |
| `fix/premerge-mux-service-pump` (P13) | `C-06` consumer half 2 (`vb-mux-svc`), `H-15`, `H-16` | @ `7d6a513` (merged in `31dca29`) | **MERGED** |
| `fix/premerge-windows-client` (P18) | `C-11`, `C-15`, `C-16`, `H-20` | @ `c10fe27` (merged in `ab5cd82`) | **MERGED** |
| `fix/premerge-egress-driver` (P10) + `fix/premerge-proxy-lifecycle` (P01) | `C-01`, `C-05`, `H-01`, `H-02`, `H-03`, `H-04`, `H-09`, `H-10` | P10 tip @ `1f2f0b4` (merged in `1f3bb78`; P01 tip `6ed2aaf` is an ancestor — machine half `08dfe2e`/`823c469`/`6ed2aaf` contained) | **MERGED** — `Denied` arm wired, workspace green |
| `fix/premerge-qmp-correctness` (P07) | W4-1 negotiation gate (fail-closed), `M-11`, `M-14` | @ `6ac4363` (merged in `6532002`) | **MERGED** |
| `fix/premerge-config-validation` (P06) | `H-05`, `H-08` (config side), `M-05`, `M-06` | @ `520eb10` (merged in `485ad5b`) | **MERGED** |
| `fix/premerge-cli-contracts` (P17) | `H-23`–`H-29`, `M-19`, `M-21` | @ `00d2a44` (merged in `680f32d`) | **MERGED** |
| `fix/premerge-assembly-rpc-wiring` (P15) | `C-07`, `H-08` (ProxyConfig wiring), `H-17`, `M-07`, `M-12`, `M-13` | @ `e76cd50` (merged in `4c9acc5`) | **MERGED** |
| `fix/premerge-acceptance-release-docs` (P21) | `H-39`, `C-19c` (release.yml half), `M-37` (docs half) + personal-path fixture hygiene | @ `668f952` (merged in `618a5e1`) | **MERGED** |
| `fix/premerge-rpc-backpressure` (P12) | `C-06` consumer half 1 (`vb-rpc-io`), `H-13`, `H-14`, `H-22` (`vb-rpc-io` side), `M-09`, `M-10` | @ `e1264e6` (merged in `792c0e9`) | **MERGED** |
| `fix/premerge-balloon` (P16) | `H-12` confirm-budget no-reset + self-heal, `C-17`, `C-18` (`M-14` consumer — already closed by P07) | @ `09837b6` (merged in `a2e5a2c` = current HEAD) | **MERGED** |
| `fix/premerge-sshbridge` (P19) | `H-31`, `C-13` | — | in flight — 3 commits ahead @ `293d4a1` (`ef412b0` H-31, `03e7695` C-13 win32 overlapped async pipes, `293d4a1` test hygiene), worktree clean |
| `fix/premerge-setup-build` (P20) | `C-19a`, `H-36`, `H-37`, `H-38`, `M-33`, `M-34`, `M-35` | — | in flight — 8 commits ahead @ `239d3c5` (`0bd1d99` H-36/M-34, `0a72954` H-37, `8068fd6` H-38, `3d7e819` M-33, `367fd16` C-19a, `b1527a9` M-35, `8ecfce3` setup.ps1 `-Install` fix, `239d3c5` docs pointer), worktree clean |
| `fix/premerge-egress-plain-http` (P11) | `C-08`, `C-09`, `C-10`, `M-01`–`M-04` | — | in flight — 0 commits ahead (tip = `485ad5b`); work is uncommitted in the worktree (`vb-egress-io` `certs`/`forward`/`mitm`/`server`/`session` modified) |
| `fix/premerge-stream-done-wiring` (P22) | `H-22` consumer wiring | — | reserved — 0 commits ahead (tip = `792c0e9`), worktree clean — not started |
| `fix/premerge-handover-ledger` | this ledger update | — | in flight |

Notes and corrections found while verifying:

- **`H-18` sha correction. (RESOLVED — kept for the record.)** The remediation brief cited `ee68247` for the flock fix, but that object is **not** an ancestor of `plan/rust-rewrite` and no branch contains it — it is a duplicate of the same commit subject left behind by a rebase. The commit that actually landed is `4cb93e5` ("fix(workerd): serialise stale-socket reap with a process-held flock (H-18)"), merged by `2c8b39d`. The `fs2` `=0.4.3` dev-dependency, the safe wrapper and `unsafe_code = forbid` are all confirmed present on the merged tree.
- **`C-06` is now FULLY closed. (supersedes the earlier "half-closed on purpose" note.)** All three halves are merged: `vb-mux` core drain-before-release (P04, merged in `74309dd`), the `vb-rpc-io` `connection.rs` consumer (P12, merged in `792c0e9`, regression tests `e1264e6`), and the `vb-mux-svc` `pump.rs` consumer (P13, merged in `31dca29`).
- **The P01 block. (RESOLVED — superseded.)** The non-exhaustive `MitmRoute::Denied` match that held the P01 machine half unmerged was resolved when P10 + P01 merged together in `1f3bb78` (`Denied` arm wired, `C-01`/`C-05` route to the intercepted target, workspace green).
- **`C-19c` is now fully closed. (supersedes the earlier "partially closed" note.)** P00 @ `bef7c65` added the `ci.yml` Rust job (ubuntu-24.04 / macos-latest / windows-latest, MSRV 1.93.1, `fail-fast: false`, guest-mux on the linux leg); the `release.yml` Rust-binary gating half landed with P21 @ `1588a06` (native Rust binaries built and shipped on every package leg).
- **`H-40` landed with a documented deviation. (still true.)** Only `vb-mux-io` was pruned outright (from `vb-rpc-io`); `vb-share-http` (vb-mux-svc), `vb-qemu` (vb-qemu-proc) and `vb-qmp` (vb-workerd-testkit) moved to `[dev-dependencies]` because integration tests still drive them — a full deletion would break the very `cargo test`/`clippy --all-targets` gates the new CI job runs. The `vb-sharefs` clippy half landed with P02 @ `5506478`; the `guest-mux` `forget_non_drop` pair was fixed by P14 @ `5cdc1d6` (re-verified green at `792c0e9`).
- **`M-36` is complete as merged. (still true.)** `engine-rs/Cargo.toml` is `license = "AGPL-3.0-only"`; the two crates that pinned their own license (`vb-egress`, `vb-hash`) carry the literal, all other members inherit via `license.workspace`; `UNLICENSED` survives only inside an explanatory comment. `version = "0.0.0"` is intentionally unchanged (that is `M-37`).
- **`M-37` split.** P21 @ `618a5e1` landed the docs-reconciliation half: `AGENTS.md`/`README.md`/`docs/howto-rust-demo-test.md`/`docs/release-pipeline.md` reconciled with the Rust-first doctrine (`541c8d9`) and the superseded `docs/HANDOVER-rust-rewrite.md` archived to `docs/archive/` (`668f952`). What remains: (a) `scripts/setup.sh:160,181` still document a `flag < env` precedence that contradicts the engine's actual `flag > env` resolution (`vb-bin/src/paths.rs`) — the fix is P20 scope (P20 owns `scripts/`); (b) the `repository = "…/semidark/valencebox-plan-rust-rewrite"` URL in `engine-rs/crates/vb-hash/Cargo.toml:29` 404s — it names the real repo owner and is deliberately left as-is; (c) the intentional `version` pin is unchanged.
- **In-flight branch status. (supersedes the earlier "no commits yet" note.)** The P06–P14 branches that had no commits at the first edition have all since landed (rows above). The current in-flight set is P19 (3 commits ahead), P20 (8 commits ahead), P11 (work uncommitted in the worktree, 0 commits ahead) and P22 (reserved, untouched). These branches are actively moving — counts were re-checked minutes apart during verification of this edition and P16 merged (`a2e5a2c`) while it was being written.
- **Green gates. (updated.)** Locally at `792c0e9`: `guest/guest-mux` `cargo test` (8/8) and `cargo clippy --all-targets -- -D warnings` are green (re-verified while writing this edition; P16 @ `a2e5a2c` touches only `vb-workerd`, so the guest-mux result carries over). Hosted CI on the merged tree remains **unproven**: `gh run list --branch plan/rust-rewrite` returns zero runs, so no sign-off box in §3 is ticked on CI evidence alone.

### Remaining findings (no merged row, no in-flight branch)

The former "Upcoming" list (P11–P21) is now tracked in the table above. What no branch covers yet — verified by `git log plan/rust-rewrite --grep` for each ID:

- **`C-14`** — load OS-native root certificates for MITM upstream TLS (`vb-egress-io/src/mitm.rs`) — still unowned.
- **`H-06`**, **`H-07`** — atomic `0600` key/token writes + locked CA/leaf generation; bounded leaf validity window — unowned.
- **`H-11`**, **`H-32`**, **`H-33`** — `expand_home` `~\` handling; `ShareHttpServer` streamed-`GET` `Content-Length` bound + `JoinSet` drain — unowned.
- **`M-15`**, **`M-17`**, **`M-22`**, **`M-24`** (Windows odds and ends) and **`M-27`**–`M-29` (share/guest hardening) — unowned.
- **`M-37` remainder** — see the split note above (`scripts/setup.sh` flag/env comments are P20 scope; `version` pin open).
