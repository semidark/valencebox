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

Before opening/merging the PR into `main`, confirm every box. Annotations below reflect the merged tree at `f7221fa` (see §4 for the per-branch ledger):

- [ ] All `C-01`–`C-19c` blockers fixed with regression tests. *(not satisfied on one item — 20 of 21 merged: `C-01` (P01+P10 @ `1f3bb78`), `C-02` (P03, merged in `a2dd3fa`), `C-03`/`C-04` (P02 @ `5506478`), `C-05` (P01+P10), `C-06` (P04+P12+P13 — fully closed), `C-07` (P15 @ `4c9acc5`), `C-08`/`C-09`/`C-10` (P11 @ `f7221fa`), `C-11` (P18 @ `ab5cd82`), `C-12` (P09 @ `8d96524`), `C-13` (P19 @ `689bc95`), `C-15`/`C-16` (P18), `C-17`/`C-18` (P16 @ `a2e5a2c`), `C-19a` (P20 @ `135ce65`), `C-19b`/`C-19c` (P00 `d2050a9`/`bef7c65` linear + P21 `1588a06` release.yml half; all ancestors of `618a5e1`). Every C-finding now has either a merged row or an in-flight branch — the single remaining item, `C-14` (MITM upstream OS-native root CAs), is **owned** by the in-flight branch `fix/premerge-mitm-certs` (created from `f7221fa`, 0 commits ahead at write time), not unowned)*
- [ ] `cargo test --workspace` and `cargo clippy --workspace --all-targets -- -D warnings` pass on **Linux, macOS, and Windows** in CI (`.github/workflows/ci.yml`). *(not satisfied — verified with authenticated `gh` (workflow scope) at write time: `gh run list --branch plan/rust-rewrite` returns **zero hosted runs**, and `gh api …/commits/f7221fa/check-runs` returns 422 "No commit found" because the branch HEAD is not even pushed to the remote. Do not tick this box on the strength of the job's existence in `.github/workflows/ci.yml` since P00 @ `bef7c65`)*
- [x] `guest/guest-mux` tests and `clippy -D warnings` pass cleanly. *(satisfied — re-verified live at `f7221fa` while writing this edition: `cargo test -p vb-mux-svc --offline` green (2 unit + 13 integration), `cd guest/guest-mux && cargo test --offline` green (8/8), and `cargo clippy --all-targets --offline -- -D warnings` clean (0 findings). The P14 @ `5cdc1d6` `forget_non_drop` fix is confirmed still green on the current head)*
- [x] `git status` clean; no `test/mytestvm-provision/` or personal/corporate strings (`adesso`, `semidark`, `.lan`, `/tmp/opencode`) remain in tracked product files or gate manifests. *(satisfied — re-ran and classified the full grep at `f7221fa`: `grep -rn 'semidark\|/tmp/opencode\|/home/semidark' engine-rs --include='*.rs' --include='*.toml' --include='*.json' | grep -v review/` hits only (a) `vb-hash/Cargo.toml:29` `repository = "https://github.com/semidark/valencebox-plan-rust-rewrite"` — intentional, real repo owner, the known 404 is deliberately left (M-37), and (b) `engine-rs/**/target/.rustc_info.json` — **gitignored build artifacts** (`git check-ignore` confirms) holding the local rustup path, not tracked content. `git grep` over **tracked** `engine-rs` files yields exactly one hit (vb-hash URL); zero `/home/semidark` and zero `/tmp/opencode` in tracked product code/manifests; `/tmp/opencode` survives only in tracked historical evidence docs (`engine-rs/review/*.md`, `engine-rs/gates/m6-results.md`). `test/mytestvm-provision/` absent (C-19b @ `d2050a9`); `m6-gates.json` host-neutral (H-39 @ `48ce361`); fixture purges `d1f380c`/`293d4a1` landed)*
- [ ] Live smoke test verified on Linux, macOS (incl. Apple Silicon), and Windows: `vb create` (on a fresh `--state-dir`), `vb start`, `vb ls`, `vb ssh`, plain HTTP + MITM HTTPS egress (>128 tunnels), host↔guest WebDAV sync (incl. guest→host `MOVE` and case-only rename), `vb stop` (verifying host workspace intact), `vb rm`. *(not yet run against the merged tree — every listed step remains for the user to run; since P11/P16/P19/P20 landed, the smoke surface now covers the merged paths: plain-HTTP + MITM egress (P11), balloon host-pressure on macOS/Windows (C-17/C-18 via P16), win32 `vb __sshbridge` over overlapped named pipes (C-13 via P19) and the native `scripts/setup.ps1` Windows flow (C-19a via P20). The P21 gate manifest (`engine-rs/gates/m6-gates.json`, 25 gates) is host-neutral and runnable from any checkout)*

> **Gate note (updated):** the guest-mux `clippy -D warnings` gate that was red (the `forget_non_drop` pair at `main.rs:327,335`) was closed by P14 @ `5cdc1d6` and is confirmed green at the current head `f7221fa` (see box 3). What still keeps the §1 item 5 verification list open is external evidence, not local redness: hosted CI on the merged tree (box 2), the live smoke suite on three host OSes (box 5), and the `C-14` in-flight branch (box 1).

---

## 4. Merge Ledger (2026-12-28, updated)

Status of every pre-merge remediation branch against `plan/rust-rewrite` (HEAD `f7221fa` at write time; the first edition of this ledger was written at `2c8b39d`, the second follow-up at `a2e5a2c` (update commit `1bc3659`, merged `01769af`), a revision-only refresh `fec65c8` marked P19+P20 MERGED, and this third edition sweeps the chain from P16 through P11). Every row was verified before writing with `git log --first-parent plan/rust-rewrite --oneline`, `git log --format='%h %p'` on each merge commit, `git merge-base --is-ancestor <sha> plan/rust-rewrite`, and `git rev-list --count plan/rust-rewrite..<branch>` — nothing here is taken on trust from the remediation brief. In-flight counts are as of write time and are moving: the C-14/H-06/H-07 worktrees are actively receiving work.

| Branch | Findings | Merged into plan/rust-rewrite | Status |
| --- | --- | --- | --- |
| `fix/premerge-foundation` (P00) | `C-19b`, `C-19c` (ci.yml half), `H-40` (deps half), `M-36` + `.gitignore` + `ci.yml` | tip @ `9ff2f8a` (linear on the `plan/rust-rewrite` first-parent chain — no merge commit; `bef7c65` ci.yml, `9146059` gitignore, `d2050a9` C-19b, `d1f4be7` M-36) | **MERGED** |
| `fix/premerge-mux-core-clock` (P04) | `C-06` core, `H-21`, `M-16`, `M-08` | @ `2587b77` (merged in `74309dd`) | **MERGED** |
| `fix/premerge-guest-sync-safety` (P03) | `C-02`, `H-35`, `M-32` + guest low items | @ `7c6c5ac` (merged in `a2dd3fa`) | **MERGED** |
| `fix/premerge-worker-lock` (P05) | `H-18` | @ `4cb93e5` (merged in `2c8b39d`) | **MERGED** |
| `fix/premerge-docs-tracker` | previous edition of this ledger (§4 as of `2c8b39d`) | @ `d3a2b25` (merged in `d04a791`) | **MERGED** |
| `fix/premerge-handover-ledger` | second edition of this ledger (§4/§3 as of `a2e5a2c`, update commit `1bc3659`); the later revision-only refresh (`fec65c8`, marking P19+P20 MERGED) is a **direct commit** on `plan/rust-rewrite`, not on this branch | @ `1bc3659` (merged in `01769af`) | **MERGED** |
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
| `fix/premerge-balloon` (P16) | `H-12` confirm-budget no-reset + self-heal, `C-17`, `C-18`, P07 §6.1 NotNegotiated decision (`M-14` consumer — comment-only, already closed by P07) | @ `09837b6` (merged in `a2e5a2c`) | **MERGED** |
| `fix/premerge-sshbridge` (P19) | `H-31`, `C-13` (+ fixture neutralization of `sshbridge_win32.rs` — superseded in the merge resolution by P21's earlier lockstep neutralization, keeping P21's lockstep digest) | @ `293d4a1` (merged in `689bc95`; both parents verified — conflict in `sshbridge_win32.rs` resolved keeping P21's neutral path + digest `52b0fe132a8e1a83` in lockstep with `vb-workerd/src/lock.rs`) | **MERGED** |
| `fix/premerge-setup-build` (P20) | `C-19a`, `H-36`, `H-37`, `H-38`, `M-33`, `M-34`, `M-35` | @ `239d3c5` (merged in `135ce65`) | **MERGED** |
| `fix/premerge-windows-odds` (P25) | `H-11` (tilde expansion matches only `~`, `~/`, `~\`, never `~foo`), `M-15`, `M-17`, `M-22`, `M-24` | @ `0aaf37a` (merged in `9d9395f`) | **MERGED** |
| `fix/premerge-share-parsers` (P24) | `M-28`, `M-29` | @ `6aecd90` (merged in `9158a3e`) | **MERGED** |
| `fix/premerge-share-http-hardening` (P23) | `H-32`, `H-33`, `M-27` | @ `ec9ed50` (merged in `e51b629`) | **MERGED** |
| `fix/premerge-stream-done-wiring` (P22) | `H-22` consumer half (`WorkerCore::stream_done` clears the attach slot via the rpc-io teardown trail — scheduling-independent rollback of the P12 contract) | @ `7440106` (merged in `f839ef8`) | **MERGED** |
| `fix/premerge-egress-plain-http` (P11) | `C-08`, `C-09`, `C-10`, `M-01`–`M-04` | @ `a897dde` (merged in `f7221fa`) | **MERGED** — branch report: `docs/HANDOVER-P11-egress-plain-http.md` |
| `fix/premerge-mitm-certs` (C-14) | `C-14` (MITM upstream OS-native root CAs via `rustls-native-certs` 0.8.5) | @ `947f336` (merged in `ffd9a34`) | **MERGED** |
| `fix/premerge-certs-atomicity` | `H-06` (vb-egress-io half), `H-07` (atomic `0600` key/token writes + locked CA/leaf generation; bounded leaf validity window) | @ `194c133` (merged in `8b1ec78`) | **MERGED** |
| `fix/premerge-assembly-atomic-writes` | `H-06` vb-workerd half (atomic `0600` temp+rename for proxy.token/share-config/mitm-ca.pem — closes the audit's third cite) | @ `8ce0962` (merged in `5ce0853`) | **MERGED** |
| `fix/ci-3os-gates` | first full-workspace 3-OS hosted CI (run `52357163696`, via PR #18): macos + windows legs — `cfg(unix)` on the unix-socket test harnesses (testkit + selftest/attach, workerd assembly/lock, vb-bin attach/cli/sshbridge/base_upgrade/create/rebuild, mux-svc bridge), windows-only clippy warnings (rpc-io `Semaphore`, share-fs `same_entry`, share-http `mem_xml`), macOS attach e2e `SUN_LEN` fixture fix | @ `ad4f439` + `be8cce5` (merged in `0c03307`) | **MERGED** — re-verified: 144 Linux suites + clippy clean; windows `cargo check --target x86_64-pc-windows-msvc` clean on every crate off the aws-lc-sys path |
| `fix/ci-run2-flakes` | hosted run `52364895882` (all 3 rust legs red, all timing/targeting): vb-workerd `assembly.rs` open-failure assertion accepted only 'open deadline exceeded' but after `probe.kill()` the killed channel's teardown may legitimately win ('mux channel closed before the open was confirmed' — host-side mux service `Closed`) → accept either cause, still require the `ssh→guest:22:` label; vb-bin `mux_transport` macos flake — the retry read inherited the injected 80 ms `rpc` budget and the payload (park+50 ms) left ~30 ms pump-scheduling slack → retry now parks on a 5 s deadline (CancelRead ordering is the invariant, not the budget; 0/25 in a repeat loop); vb-bin `tests/create_confirm.rs:77` fully-qualified `std::os::unix::fs::symlink` in `Fix::staged` (missed by the use-line scan) → whole-file `#![cfg(unix)]` like `create.rs` | @ `1004f52` (merged in `e687b67`) | **MERGED** — re-verified: 144 Linux suites + clippy clean; windows `cargo check --target x86_64-pc-windows-msvc` clean on `-p vb-bin --lib` and `-p vb-arbitrate --all-targets` (`vb-arbitrate/tests/arbitration.rs:145` symlink already inside a `#[cfg(unix)]` test — no gate needed); `vb-workerd` tests ride the hosted windows leg |
| `fix/ci-run3-flakes` | hosted run `52372895534` (linux + windows src-level unit-test failures under hosted-env conditions; macos job cancelled by GitHub before any step ran — empty steps, not a check result): vb-workerd `src/assembly.rs` `write_private_mode_window_never_exposes_umask_mode` — the spy polled only while `!done`, but the atomic temp+rename exposes the installed file at 0600 for just the instant between rename and `done`; on a loaded runner the spy exited with no sighting and the vacuous-guard tripped → loop now probes before checking `done` (always observes once post-write; wrong-mode detector keeps covering the in-flight window; 0/10 repeat loop); vb-accept-run `src/manifest.rs` `roots_derive_only_from_the_committed_layout` — hard-coded unix literals (`/repo/engine-rs`) as expectations, but the anchor re-roots through `std::path::absolute`, which on Windows drive-qualifies root-relative input (`C:\repo\…`) → expectations derived from the same normalized input, committed-layout contract asserted by leaf names | @ `06d82dd` (merged in `5dd3787`) | **MERGED** — re-verified: 144 Linux suites + clippy clean; windows `cargo check --target x86_64-pc-windows-msvc -p vb-accept-run --all-targets` clean |
| `fix/ci-run4-fixtures` | hosted run `52378891501` (linux leg went green; windows + macos legs exposed fixture assumptions, not product bugs): vb-accept-run `tests/dispositions.rs` (windows) — the whole suite drives the real M6 runner with `/bin/sh -c` fake gates plus the binary exit-code contract; on Windows spawning `/bin/sh` fails so every binary test observed a bogus code (expected 1/2, got 3) → whole-file `#![cfg(unix)]` (m6_manifest.rs has no `/bin/sh` and stays cross-platform); vb-bin `tests/rebuild.rs` (macos) — the suite uses a FAKE qemu-img script ("no staged build required") but `install_fake_qemu_img` hard-coded `resources/qemu/linux`, while the CLI resolves `resources/qemu/<platform>/` (vb-paths `Platform::qemu_dir_name`: linux/darwin/win32) → six rebuild tests failed 'qemu-img not found at …/resources/qemu/darwin/qemu-img'; the fake is now installed under the host platform dir (`cfg!(target_os)` → `Platform::Macos`/`Linux`; the win32 name is unreachable, the suite is `#![cfg(unix)]`) | @ `e84be8d` (merged in `c950366`) | **MERGED** — re-verified: 144 Linux suites + clippy clean; `vb-accept-run` + `vb-bin --test rebuild` suites green; windows `cargo check --target x86_64-pc-windows-msvc -p vb-accept-run --all-targets` clean |
| `fix/ci-run5-final` | hosted run `52384517111` (linux leg green again; two platform-shape singles left): vb-accept-run `tests/m6_manifest.rs` `commands_are_absolute_argv_and_host_free` (windows) — the committed gate set is the native-Linux layout (`/bin/sh`, `/work/checkout/…`); `Path::is_absolute()` only holds for that shape, on Windows a leading `/` is root-relative not absolute → the `is_absolute` arm is now `#[cfg(unix)]`, the host-free checks (live-registry no-touch, empty-key, `command_line`) stay cross-platform; vb-bin `tests/rebuild.rs` `rebuild_force_stops_live_vm_first` (macos) — after the run4 qemu-img fix the test reached the live-worker path and `start` failed: fixture root `vb-bin-rebuild-<tag>-<pid>-<n>` + the ~49-char hosted macos temp root pushed `<runtime>/<vm>/worker.sock` to 107 bytes, over SUN_LEN (104) → root shortened to `rb-<tag>-<pid>-<n>` (longest tag 'rematerialize' keeps the socket path ≤ ~99 bytes, matching the attach-fixture budget) | @ `9588ea0` (merged in `8833d56`) | **MERGED** — re-verified: 144 Linux suites + clippy clean; `m6_manifest` + `rebuild` suites green; windows `cargo check --target x86_64-pc-windows-msvc -p vb-accept-run --all-targets` clean |
| `fix/premerge-ledger-sweep` | this §3/§4 refresh | @ `ef415a3` (merged in `f6219e7`) | **MERGED** |

Notes and corrections found while verifying:

- **`H-18` sha correction. (RESOLVED — kept for the record.)** The remediation brief cited `ee68247` for the flock fix, but that object is **not** an ancestor of `plan/rust-rewrite` and no branch contains it — it is a duplicate of the same commit subject left behind by a rebase. The commit that actually landed is `4cb93e5` ("fix(workerd): serialise stale-socket reap with a process-held flock (H-18)"), merged by `2c8b39d`. The `fs2` `=0.4.3` dev-dependency, the safe wrapper and `unsafe_code = forbid` are all confirmed present on the merged tree.
- **`C-06` is now FULLY closed. (supersedes the earlier "half-closed on purpose" note.)** All three halves are merged: `vb-mux` core drain-before-release (P04, merged in `74309dd`), the `vb-rpc-io` `connection.rs` consumer (P12, merged in `792c0e9`, regression tests `e1264e6`), and the `vb-mux-svc` `pump.rs` consumer (P13, merged in `31dca29`).
- **The P01 block. (RESOLVED — superseded.)** The non-exhaustive `MitmRoute::Denied` match that held the P01 machine half unmerged was resolved when P10 + P01 merged together in `1f3bb78` (`Denied` arm wired, `C-01`/`C-05` route to the intercepted target, workspace green).
- **`C-19c` is now fully closed. (supersedes the earlier "partially closed" note.)** P00 @ `bef7c65` added the `ci.yml` Rust job (ubuntu-24.04 / macos-latest / windows-latest, MSRV 1.93.1, `fail-fast: false`, guest-mux on the linux leg); the `release.yml` Rust-binary gating half landed with P21 @ `1588a06` (native Rust binaries built and shipped on every package leg).
- **`H-40` landed with a documented deviation. (still true.)** Only `vb-mux-io` was pruned outright (from `vb-rpc-io`); `vb-share-http` (vb-mux-svc), `vb-qemu` (vb-qemu-proc) and `vb-qmp` (vb-workerd-testkit) moved to `[dev-dependencies]` because integration tests still drive them — a full deletion would break the very `cargo test`/`clippy --all-targets` gates the new CI job runs. The `vb-sharefs` clippy half landed with P02 @ `5506478`; the `guest-mux` `forget_non_drop` pair was fixed by P14 @ `5cdc1d6` (re-verified green at `792c0e9`).
- **`M-36` is complete as merged. (still true.)** `engine-rs/Cargo.toml` is `license = "AGPL-3.0-only"`; the two crates that pinned their own license (`vb-egress`, `vb-hash`) carry the literal, all other members inherit via `license.workspace`; `UNLICENSED` survives only inside an explanatory comment. `version = "0.0.0"` is intentionally unchanged (that is `M-37`).
- **`M-37` split.** P21 @ `618a5e1` landed the docs-reconciliation half: `AGENTS.md`/`README.md`/`docs/howto-rust-demo-test.md`/`docs/release-pipeline.md` reconciled with the Rust-first doctrine (`541c8d9`) and the superseded `docs/HANDOVER-rust-rewrite.md` archived to `docs/archive/` (`668f952`). What remains: (a) the stale `flag < env` comments at `scripts/setup.sh:203,224` were corrected to `flag > env` (verified against `vb-bin/src/paths.rs`) in the ledger-sweep follow-up commit — CLOSED; the `repository = "…/semidark/valencebox-plan-rust-rewrite"` URL in `engine-rs/crates/vb-hash/Cargo.toml:29` 404s — it names the real repo owner and is deliberately left as-is; and the intentional `version` pin (`0.0.0`) decision is unchanged.
- **In-flight branch status. (supersedes the earlier "no commits yet" note.)** The P06–P14 branches that had no commits at the first edition have all since landed. The P19/P20/P11/P22 in-flight rows from the second edition are now the MERGED rows above (`689bc95`, `135ce65`, `f7221fa`, `f839ef8`). The current in-flight set is `fix/premerge-mitm-certs` (C-14), `fix/premerge-certs-atomicity` (H-06/H-07) and `fix/premerge-ledger-sweep` (this sweep). At write time `fix/premerge-mitm-certs` showed **0 commits ahead** (branch created from `f7221fa`, worktree exists; not on `origin`); `fix/premerge-certs-atomicity` was 0 at write time and advanced to **2 commits** during verification (`6fcac98` deps + `0154a11` red-before-fix regressions) — these branches are the parent session's in-flight work, counts are moving, and P11 (`f7221fa`) merged while this edition was being written.
- **P22-H-22 red was not reproducible. (new.)** The `fix/premerge-stream-done-wiring` handover noted a red that could not be reproduced on the merged tree: the attach task is always polled before the runtime is dropped, so the originally-observed failure mode does not manifest on the current code. The merged wiring (`WorkerCore::stream_done` clearing the attach slot via the rpc-io teardown trail, @ `f839ef8`) is the P12 contract's scheduling-independent rollback — the regression tests (`7440106`) lock in transport death + clean end + factory contract.
- **P11 has a dedicated branch report. (new.)** The plain-HTTP forwarding remediation (C-08/C-09/C-10/M-01..M-04) ships its own handover at `docs/HANDOVER-P11-egress-plain-http.md` (commit `a897dde`), merged with the code at `f7221fa`. See that file for the egress-specific detail; the §3/§4 tables here keep only the outer visibility.
- **P19 conflict resolution kept P21's lockstep digest. (new.)** The P19 fixture-neutralization commit `293d4a1` re-derived the third ADDR-01 vector with a neutral path and a new digest; P21 (`d1f380c`) had already neutralized the worker twin at `vb-workerd/src/lock.rs` with a **different** neutralization (`c:\users\tester\...` → `52b0fe132a8e1a83`). The `689bc95` merge resolved the overlapping edit by keeping P21's neutralization in both twins (verified: `sshbridge_win32.rs` and `lock.rs` both carry `c:\users\tester\appdata\roaming\valencebox\runtime\vm-42` → `52b0fe132a8e1a83` on the merged tree), so the two crates stay in lockstep and no personal path survives anywhere.
- **Green gates. (updated.)** Locally at `f7221fa` (re-verified while writing this edition): `guest/guest-mux` `cargo test --offline` (8/8) and `cargo clippy --all-targets --offline -- -D warnings` are green, as is `cargo test -p vb-mux-svc --offline` (2 unit + 13 integration). Hosted CI on the merged tree remains **unproven**: authenticated `gh run list --branch plan/rust-rewrite` returns zero runs (and the branch HEAD is not on the remote — `gh api …/commits/f7221fa/check-runs` 422s), so no sign-off box in §3 is ticked on CI evidence alone.
- **Run `52378891501` re-run (`52384517111`): linux leg green again; two platform-shape singles left → fixed by `fix/ci-run5-final` (merged `8833d56`). (new.)** Windows (`vb-accept-run/tests/m6_manifest.rs` `commands_are_absolute_argv_and_host_free`, 8 siblings passed): the committed gate set is the native-Linux layout and spawns by unix absolute path (`/bin/sh`, `/work/checkout/…`), and `Path::is_absolute()` only returns true for that shape — on Windows a leading `/` is root-relative, not absolute, so `gate.command[0]` failed the check. The `is_absolute` arm is now `#[cfg(unix)]`; the host-free checks (no `.local/share/valencebox` in command/env, no empty keys) remain cross-platform. macOS (`vb-bin/tests/rebuild.rs` `rebuild_force_stops_live_vm_first`, 8 siblings passed): the run4 qemu-img fix let the test reach the live-worker path, where `start` failed — the fixture root `vb-bin-rebuild-<tag>-<pid>-<n>` plus the ~49-char hosted macos temp root pushed `<runtime>/<vm>/worker.sock` to 107 bytes, over SUN_LEN (104) → root shortened to `rb-<tag>-<pid>-<n>` (the longest tag, "rematerialize", keeps the socket path ≤ ~99 bytes; the budget comment mirrors the attach e2e fixture). Verification before merge: Linux workspace 144 suites + `clippy -D warnings` clean (`m6_manifest` 9 + `rebuild` 9 re-run green); windows `cargo check --target x86_64-pc-windows-msvc -p vb-accept-run --all-targets` clean. §3 box 2 remains open pending the next re-run on `8833d56`.

### Remaining findings (no merged row, no in-flight branch)

The former "Upcoming" list (P11–P21) is now tracked in the table above. What no branch covers yet — verified by `git log plan/rust-rewrite --grep` for each ID:

- After this sweep (P16..P11 merged, C-14 → `fix/premerge-mitm-certs`, H-06/H-07 → `fix/premerge-certs-atomicity`), the only genuinely-unowned items left are:
  - **`M-37` remainder** — the stale `flag < env` comments at `scripts/setup.sh` were corrected to `flag > env` (CLOSED in the ledger-sweep follow-up); the intentional `version` pin (`0.0.0`) decision remains.
  - The **`vb-hash` repository URL** (`engine-rs/crates/vb-hash/Cargo.toml:29`) — 404s, names the real repo owner, deliberately left as-is.
- **Everything else from the second edition's remaining list is now owned or merged:** `H-11`, `M-15`, `M-17`, `M-22`, `M-24` (P25 @ `9d9395f`); `H-32`, `H-33`, `M-27` (P23 @ `e51b629`); `M-28`, `M-29` (P24 @ `9158a3e`); `C-14` (`fix/premerge-mitm-certs`, in flight); `H-06`, `H-07` (`fix/premerge-certs-atomicity`, in flight). No C-finding is unowned — see §3 box 1.
