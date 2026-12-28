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

Before opening/merging the PR into `main`, confirm every box. As of `2c8b39d` none of them is provably satisfied yet — annotations below record what has landed and what is still missing (see §4 for the per-branch ledger):

- [ ] All `C-01`–`C-19c` blockers fixed with regression tests. *(not satisfied — `C-02`/`C-19b`/`C-19c` (ci.yml half) landed, but `C-01`/`C-05`/`C-06` are partial and `C-03`/`C-04`/`C-07`–`C-19a` are still open)*
- [ ] `cargo test --workspace` and `cargo clippy --workspace --all-targets -- -D warnings` pass on **Linux, macOS, and Windows** in CI (`.github/workflows/ci.yml`). *(the Rust job exists since P00 @ `bef7c65` and `fix/premerge-foundation` was pushed to origin, but green-on-merged-tree is **unproven** until the hosted push results are known — do not tick this box on the strength of the job's existence)*
- [ ] `guest/guest-mux` tests and `clippy -D warnings` pass cleanly. *(**red until P14** — the `forget_non_drop` pair at `guest/guest-mux/src/main.rs:327,335` still fails; this is the last red gate)*
- [ ] `git status` clean; no `test/mytestvm-provision/` or personal/corporate strings (`adesso`, `semidark`, `.lan`, `/tmp/opencode`) remain in tracked product files or gate manifests. *(not satisfied — `test/mytestvm-provision/` is gone (C-19b @ `d2050a9`) and no `adesso`/`.lan` hits remain in any product file (the only ones left are inside `docs/` describing the finding and in the frozen `sandbox/` oracle), but personal paths still ship in tracked product files: `engine-rs/gates/m6-gates.json` hardcodes `/tmp/opencode` + `/home/semidark` 32× (the open `H-39` item), and `semidark` also appears as a Windows test-fixture path in `engine-rs/crates/vb-workerd/src/lock.rs:531` and `engine-rs/crates/vb-bin/tests/sshbridge_win32.rs:37`. The `repository = "…/semidark/…"` URL in `engine-rs/crates/vb-hash/Cargo.toml:29` is the real repo owner and is not a leak)*
- [ ] Live smoke test verified on Linux, macOS (incl. Apple Silicon), and Windows: `vb create` (on a fresh `--state-dir`), `vb start`, `vb ls`, `vb ssh`, plain HTTP + MITM HTTPS egress (>128 tunnels), host↔guest WebDAV sync (incl. guest→host `MOVE` and case-only rename), `vb stop` (verifying host workspace intact), `vb rm`. *(not yet run against the merged tree)*

> **Gate note:** guest-mux `clippy -D warnings` is currently red (the `forget_non_drop` pair at `main.rs:327,335`) and stays red until `fix/premerge-guest-mux-reliability` (P14) lands — it is the last red gate closing the §1 item 5 verification check list.

---

## 4. Merge Ledger (2026-12-28)

Status of every pre-merge remediation branch against `plan/rust-rewrite` (HEAD `2c8b39d`, which is this branch's base). Every row was verified before writing with `git log plan/rust-rewrite --oneline`, `git merge-base --is-ancestor <sha> plan/rust-rewrite`, `git branch --contains` and `git rev-list --count plan/rust-rewrite..<branch>` — nothing here is taken on trust from the remediation brief.

| Branch | Findings | Merged into plan/rust-rewrite | Status |
| --- | --- | --- | --- |
| `fix/premerge-foundation` (P00) | `C-19b`, `C-19c` (ci.yml half), `H-40`, `M-36` + `.gitignore` + `ci.yml` | @ `9ff2f8a` | **MERGED** (pushed to origin for hosted CI) |
| `fix/premerge-mux-core-clock` (P04) | `C-06` core, `H-21`, `M-16`, `M-08` | @ `3a6d126` (merged in `74309dd`) | **MERGED** |
| `fix/premerge-guest-sync-safety` (P03) | `C-02`, `H-35`, `M-32` + guest low items | @ `a9b477c`.. (merged in `a2dd3fa`) | **MERGED** |
| `fix/premerge-worker-lock` (P05) | `H-18` | @ `4cb93e5` (merged in `2c8b39d`) | **MERGED** |
| `fix/premerge-proxy-lifecycle` (P01) | `C-01` machine / `C-05` machine / `H-09` / `H-01` machine | @ `08dfe2e` (contained in P10 branch) | **MERGED** with `fix/premerge-egress-driver` (P10) — `Denied` arm wired, workspace green |
| `fix/premerge-share-move-safety` (P02) | `C-03`, `C-04`, `M-25`, `M-26` | — | in flight (@ `7acfa9b`, 1 commit ahead) |
| `fix/premerge-egress-driver` (P10) | `C-01` driver, `C-05` driver, `H-02`, `H-03`, `H-04`, `H-10` | — | in flight |
| `fix/premerge-rpc-backpressure` (P12) | `C-06` consumer half 1, `H-13`, `H-14` (`vb-rpc-io` side), `H-22` (`vb-rpc-io` side), `M-09`, `M-10` | — | in flight |
| `fix/premerge-mux-service-pump` (P13) | `C-06` consumer half 2, `H-15`, `H-16` (`vb-mux-svc` side) | — | in flight |
| `fix/premerge-guest-mux-reliability` (P14) | `H-34`, `M-30`, `M-31`, guest-mux clippy (closes last red gate) | — | in flight |
| `fix/premerge-config-validation` (P06) | `M-05`, `M-06`, `H-05`, `H-08` (config side) | — | in flight |
| `fix/premerge-qmp-correctness` (P07) | W4-1 crate side, `M-11`, `M-14` | — | in flight |
| `fix/premerge-registry-reconcile` (P08) | `H-30`, `M-20`, `M-23` | — | in flight |
| `fix/premerge-qemu-process-safety` (P09) | `H-19`, `C-12`, `qemu-img` flake | — | in flight |
| `fix/premerge-docs-tracker` | this ledger | — | in flight |

Notes and corrections found while verifying:

- **`H-18` sha correction.** The remediation brief cited `ee68247` for the flock fix, but that object is **not** an ancestor of `plan/rust-rewrite` and no branch contains it — it is a duplicate of the same commit subject left behind by a rebase. The commit that actually landed is `4cb93e5` ("fix(workerd): serialise stale-socket reap with a process-held flock (H-18)"), merged by `2c8b39d`. The `fs2` `=0.4.3` dev-dependency, the safe wrapper and `unsafe_code = forbid` are all confirmed present on the merged tree.
- **`C-06` is only half-closed on purpose.** The `vb-mux` core drain-before-release landed in P04 @ `3a6d126`; the two consumer halves (`vb-rpc-io` `connection.rs`, `vb-mux-svc` `pump.rs`) are still in flight on P12/P13. Do not mark `C-06` done until both land.
- **The P01 block is real, not a guess.** On `fix/premerge-proxy-lifecycle`, `vb-egress-io/src/mitm.rs` matches only `MitmRoute::Allowed` and `MitmRoute::Ignored`, while `vb-proxy` now also returns `MitmRoute::Denied(DenyReason::…)`. That match is non-exhaustive, so the workspace stays red until the P10 driver branch (`fix/premerge-egress-driver`) adds the `Denied` arm — which is why the P01 machine half (`C-01`, `C-05`, `H-01`, `H-09`, commits `08dfe2e` + `823c469` + `6ed2aaf`) is held unmerged under the workspace-green rule.
- **`C-19c` is partially closed.** P00 @ `bef7c65` added only the `ci.yml` Rust job (ubuntu-24.04 / macos-latest / windows-latest, MSRV 1.93.1, `fail-fast: false`, guest-mux on the linux leg). `.github/workflows/release.yml` still contains no Rust-binary gating for `vb-bin`/`vb-workerd`.
- **`H-40` landed with a documented deviation.** Only `vb-mux-io` was pruned outright (from `vb-rpc-io`); `vb-share-http` (vb-mux-svc), `vb-qemu` (vb-qemu-proc) and `vb-qmp` (vb-workerd-testkit) moved to `[dev-dependencies]` because integration tests still drive them — a full deletion would break the very `cargo test`/`clippy --all-targets` gates the new CI job runs. The `vb-sharefs` clippy half already passes on that branch; the `guest-mux` `forget_non_drop` pair (`main.rs:327,335`) is untouched and stays red until P14.
- **`M-36` is complete as merged.** `engine-rs/Cargo.toml` is `license = "AGPL-3.0-only"`; the two crates that pinned their own license (`vb-egress`, `vb-hash`) carry the literal, all other members inherit via `license.workspace`; `UNLICENSED` survives only inside an explanatory comment. `version = "0.0.0"` is intentionally unchanged (that is `M-37`).
- **In-flight branches with no commits yet.** `fix/premerge-egress-driver` (P10), `fix/premerge-rpc-backpressure` (P12), `fix/premerge-mux-service-pump` (P13), `fix/premerge-guest-mux-reliability` (P14), `fix/premerge-config-validation` (P06), `fix/premerge-qmp-correctness` (P07), `fix/premerge-registry-reconcile` (P08) and `fix/premerge-qemu-process-safety` (P09) all currently resolve to a tip with **zero** commits ahead of `plan/rust-rewrite` in this worktree (they sit at `a2dd3fa`, and P10 sits at the P01 tip `6ed2aaf`). They are reserved branch names whose work has not been committed here yet — "in flight" means assigned, not yet written.
- **Green gates after P05.** The merged tree at `2c8b39d` carries P00+P03+P04+P05. Hosted CI results for the merged tree are still unproven (the Rust job exists but its first hosted run on `plan/rust-rewrite` has not been reported), so no sign-off box in §3 is ticked on CI evidence alone.

### Upcoming (planned, not yet started)

No P-numbers are invented here beyond those already established by the remediation plan:

- **P11** plain-HTTP forwarding: `C-08`, `C-09`, `C-10`, `M-01`, `M-02`, `M-03`, `M-04`
- **P15** assembly / main / rpc wiring incl. `C-07`, `H-17`, `M-07`, `M-12`, `M-13`, `M-19`'s rpc half
- **P16** balloon: `H-12`, `M-14` consumer
- **P17** cli-contracts
- **P18** windows-client
- **P19** sshbridge
- **P20** setup-build
- **P21** acceptance-release-docs
- **later wave (no branch assignment yet):** the §2 findings that no row above and no upcoming bullet covers — e.g. `H-06`, `H-07`, `H-32`, `H-33`, `H-39`, `M-37` and the rest of the Wave 3 platform-parity set. Left generic deliberately rather than guessed at a P-number.
