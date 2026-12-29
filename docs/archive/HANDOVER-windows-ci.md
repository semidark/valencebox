# Handover — Close §3 merge gates for `plan/rust-rewrite` → `main` from a real Windows 11 session

> Written by the Linux session (run 25, `52468551681`) at HEAD `e82d0e3`.
> Canonical in-repo copy of the handover (the `~/.opencode/plan` draft is
> secondary). Purpose: a fresh opencode session booted on the Windows 11
> dual-boot finishes the last merge gate — a fully green **windows** leg —
> natively, without the one-fix-per-hosted-run loop.

## 1. Mission (your slice)

The PR is `semidark/valencebox` PR #18 (`plan/rust-rewrite` → `main`, draft).
All 3 OSes are **merge-blocking**. As of run 25:

- **Linux: green, 21× consecutive. macOS: green, 6× consecutive.**
- **Windows: `cargo test --workspace` is FULLY green** (all suites — the
  junction/reparse/store-parity/times/tilde-assert fixes from runs 19–22 hold).
- Windows is red only on the **Clippy** step (`-D warnings`), with a single
  remaining known item (below) plus whatever clippy hasn't reached yet.

Your job: on real Windows 11, run the native gate, fix **all** remaining
windows-only issues in one pass, push a fully green tree, and let the hosted
windows leg confirm. That closes §3 box 2 (3-OS hosted green).

## 2. The native gate (exactly what CI runs — `.github/workflows/ci.yml`)

Toolchain pinned to the workspace MSRV with rustfmt+clippy:

```sh
rustup toolchain install 1.93.1 --component rustfmt,clippy
rustup default 1.93.1
cd engine-rs
cargo test --workspace          # Step "Test"
cargo clippy --workspace --all-targets -- -D warnings   # Step "Clippy"
```

**Known next item (run 25, `52468551681`):**
`engine-rs/crates/vb-bin/src/mux_transport.rs:548` — inside the
`#[cfg(windows)]` fn `connect_win32`:

```rust
match open_with_pipe_busy_retry(
    Duration::from_millis(timeout_ms),
    || TokioPipeClientOptions::new().open(&open_address),
    |d| thread::sleep(d),        // <-- clippy::redundant_closure
)
```

Fix: replace `|d| thread::sleep(d)` with `thread::sleep` (fn pointer, same
`Fn(Duration)` shape). Then grep for siblings (`grep -rn "thread::sleep("
crates/`) and fix any other redundant closures in `cfg(windows)` code. Re-run
the clippy command to the end — the previous run stopped mid-build at vb-bin,
so `vb-accept`, `vb-accept-run` and the **test-target linting** of every crate
have never been clippy-checked on windows yet; run clippy all the way to a
clean exit before pushing.

Every hosted windows failure so far followed one pattern: `cfg(windows)`-only
code (compiles to nothing on Linux) tripping a test fixture or a
`-D warnings` lint on first native execution. On real Windows, the two
commands above exhaust that whole surface in one pass.

## 3. Repo rules — non-negotiable

- **`sandbox/**` is a FROZEN oracle. Never modify it, never build/run it.**
  (Doctrine: `docs/rewrite/oracle-freeze-build-decoupling.md`; `AGENTS.md`.)
- **No libc dependencies in `vb-share-fs` / `vb-registry-fs`** (std-only).
- **`unsafe_code = "forbid"`** holds in the workspace.
- **MSRV 1.93.1** — CI pins `dtolnay/rust-toolchain@1.93.1`.
- **Workspace-green at every merge:** `cargo test --workspace` +
  `clippy -D warnings` on the merged commit.
- **Never push to `main`.** All `plan/rust-rewrite` pushes are
  user-approved (Nico is present with you — confirm before push).
- **CI-fix branch protocol:** short-lived branch `fix/<tag>`, merged into
  `plan/rust-rewrite` (merge commit), branch deleted, and a **ledger row +
  notes bullet** added to `docs/HANDOVER-pre-merge-fixes.md` in the same
  or an immediately-following commit. See §5 for the exact shapes.

## 4. Edit protocol (keeps history reviewable)

1. Branch: `git checkout -b fix/win-<tag>` (`plan/rust-rewrite` only).
2. Fix, then run the full native gate locally (§2) until clean.
3. Commit with a message that names the run id and the class of the fix:
   `fix(win): run 52468551681 — vb-bin mux_transport redundant closure in
   connect_win32` (title), body states why it was windows-only, what was
   verified (native windows test+clippy output), and any fixture/product
   classification. Convention: **test-only fixtures vs PRODUCT fixes** are
   labeled explicitly in the body (see ledger precedents).
4. `git checkout plan/rust-rewrite && git merge --no-ff fix/<tag>` (commit
   message: `Merge fix/<tag>: <one-line>`) → add ledger row + notes bullet
   (§5) → `git push origin plan/rust-rewrite`.
5. Delete the fix branch locally + remotely.
6. Watch the queued hosted run (`gh pr checks`/`gh run list`); only a fully
   green run moves the gate.

## 5. Ledger convention (`docs/HANDOVER-pre-merge-fixes.md`)

- **§4 ledger table**, one row per fix branch, pipe-separated:
  `| fix/<tag> | <run id + what failed + root cause + fix> | @ <fix sha>
  (merged in <merge sha>) | **MERGED** — re-verified: <native proof> |`
- **§3 run-notes bullets**, newest first, bolded: `- **Run <id> (on <sha>):
  linux green (nth); macos green (nth); windows <what happened> → fix/<tag>
  (merged <sha>, @ <sha>).**`
- Status column convention: `**MERGED**`; superseded analyses get a
  `⚠ PARTIALLY SUPERSEDED` marker (see run 19's row).
- **Run 25 bookkeeping:** the §3 notes bullet for run 25
  (`52468551681`) is already committed on `plan/rust-rewrite` (written by the
  Linux session). The §4 ledger row for the run-25 fix
  (`mux_transport.rs:548` redundant closure) lands WITH the fix merge — it
  needs the fix/merge shas, which only exist after you land it.

## 6. State you inherit (run/progress map)

| Run | id | windows status | fix merged (@ sha) |
|-----|-----|----------------|--------------------|
| 18 | `52443156718` | 2-leg failure | `fix/ci-run18-2legs` (`99fc87d`) |
| 19 | `52447088915` | junction delete | `fix/ci-run19-win-junction` (`9006220`) |
| 20 | `52450365011` | dir-symlink delete | `fix/ci-run20-win-link` (`1f3b5bd`) |
| 21 | `52453906892` | store_parity set_times | `fix/ci-run21-win-times` (`b14db37`) |
| 22 | `52457298267` | tilde assert (unix-typed) | `fix/ci-run22-win-tilde-assert` (`372910a`) |
| 23 | `52461393215` | clippy too_many_arguments | `fix/ci-run23-win-clippy-args` (`cfb5c82`) |
| 24 | `52464963419` | clippy readonly-false | `fix/ci-run24-win-clippy-readonly` (`1c366b6`) |
| 25 | `52468551681` | **clippy redundant_closure — YOUR FIRST FIX** | — |

HEAD of `plan/rust-rewrite`: `e82d0e3` (run-25 notes bullet). All prior fix
branches deleted. Windows **tests** green since run 23 — clippy is the only
red, and it has reached vb-bin's lib; remaining unknown: vb-accept,
vb-accept-run, and all test-target clippy.

## 7. After your native gate is green

1. Push → hosted run. Target: linux + macos stay green (they already are),
   windows fully green → §3 box 2 closes.
2. **Do NOT merge to main yourself.** Remaining deliberate steps for Nico:
   - Two sign-offs: `engine-rs/crates/vb-hash/Cargo.toml:29` repository URL
     (404, names a real owner) and the `version = "0.0.0"` pin in
     `engine-rs/Cargo.toml` (and every crate).
   - **Box-5 native mac/win smoke** — this Windows session is the natural
     place for the win half: `vb create/start/ls/ssh`, plain-HTTP + MITM
     HTTPS egress, WebDAV sync round-trip, `stop`, `rm`. Needs the staged
     QEMU + guest images first: `scripts/build-qemu.ps1` (win) and
     `scripts/build-guest.sh` (needs Docker; on Windows = Docker Desktop,
     or hand-build the images on the Linux side and copy them over).
3. Report back to Nico with native evidence (command outputs, clippy exit 0).

## 8. Environment notes (observed on the hosted windows runner)

- PowerShell 7 (`pwsh`) is the shell; `CARGO_INCREMENTAL=0` is set; the
  runner's service account has `SeCreateSymbolicLinkPrivilege`, so the
  junction/symlink tests exercise real link semantics.
- Your dual-boot Windows may differ in one important way: Developer Mode /
  symlink privilege. If the junction/symlink tests fail on YOUR Windows with
  privilege errors, that is an environment delta — report it to Nico rather
  than "fixing" the tests to skip.
- Rustup on Windows: `rustup default 1.93.1` + components as in §2.
- Repo access: `git clone git@github.com:semidark/valencebox.git` (or https
  + `gh auth login`), `git checkout plan/rust-rewrite`. The Linux side has
  the full 24-run ledger and this handover.
