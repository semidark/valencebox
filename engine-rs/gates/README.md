# M6 acceptance gates — native surface

`m6-gates.json` is the required M6 gate set for the **native** (Rust core + `vb`
CLI) surface, in the shape `vb-accept-run` consumes. It implements the
skip-aware required-gate specification in `docs/rewrite/PLAN.md` §4 and the
native-gate half of `docs/rewrite/worker-entry-design.md` §6. No Electron, no
TS engine, no Node worker: every gate command is a `cargo test` of a native
crate or a `vb`-CLI end-to-end script.

This directory holds the manifest, this README, and `m6-results.md` — a dated
historical evidence record of an earlier operator run (its paths and counts
describe that run, not the current manifest). The manifest is
**authored, not executed**, by `crates/vb-accept-run/tests/m6_manifest.rs`,
which parses it with the runner's own fail-closed loader and checks its
structure. Nothing here boots a VM or touches `~/.local/share/valencebox`.

## Running the gates

```sh
cd engine-rs
cargo build -p vb-accept-run
target/debug/vb-accept-run gates/m6-gates.json --summary target/accept-evidence/m6-summary.json
```

Exit codes (the runner's contract): `0` no FAIL/BLOCKED · `1` any FAIL ·
`2` any BLOCKED and no FAIL · `3` manifest/IO failure. Per-gate `output.log`
(captured **before** any cleanup) and `report.json` land under
`<evidenceDir>/<runId>/`.

## Operator state the manifest assumes

The manifest is authored for the reference host (Ubuntu 24.04, x86-64).
Checkout-relative paths are **placeholders**, not absolute paths (see below),
so the manifest travels with any checkout. Another host must adjust, at
minimum:

| Field | Must be true on the run host |
| --- | --- |
| `cwd` / `cd` targets | none to adjust — `{engineRs}`/`{repoRoot}` expand from the manifest's own location |
| `env.PATH` | resolves `cargo`, `rustc`, `ssh`, `awk`, `sed`, `tr`, `sha256sum` (the gate preamble additionally prepends `$HOME/.cargo/bin`, so a rustup install is found without editing the manifest) |
| `env.HOME` / `env.USER` | not declared — each gate script derives them from the runner account (`getent passwd "$(id -u)"` / `id -un`) and exports them, so no personal path is baked into the manifest |
| `engineDigest` | digest of the engine entry actually under test |
| `toolVersions` | the versions the run really used |
| `baseline` | the commit/dirty state really measured |
| live-gate `env.VB_ACCEPT_*` | staged QEMU, images, and the native binaries (declared via `{engineRs}`/`{repoRoot}`) |

### Path placeholders

Two tokens expand at load time, anchored to the manifest file's own location
(`<repoRoot>/engine-rs/gates/<name>.json`):

- `{engineRs}` → the `engine-rs/` workspace under test
- `{repoRoot}` → the repository root (parent of `engine-rs/`, holds `stage/`)

Expansion replaces the exact tokens in every string value before the strict
structural validation; shell bodies (`${VAR:?…}`, awk `{f=1}`) keep their
braces. A manifest outside the `engine-rs/gates/` layout has no anchor, and an
unexpanded placeholder is a hard manifest error (exit 3) — the runner never
executes a command containing a literal placeholder. Identity fields
(`engineDigest`, `toolVersions`, `baseline`) stay operator-declared: they
describe the run, not the checkout, and are never invented.

The runner **clears the child environment** (`env_clear()` + exactly the
manifest's `env`), so no gate may rely on an inherited `PATH`, and every
`command[0]` is an absolute path (`/bin/sh`). Because a cleared env cannot
carry the runner account's real `HOME`/`USER` without hardcoding them, every
gate command begins with a fixed preamble that re-derives them at run time —
`HOME=$(getent passwd "$(id -u)" | cut -d: -f6); USER=$(id -un);
PATH="$HOME/.cargo/bin:$PATH"; export HOME USER PATH;` — and the manifest's
`env` blocks declare only host-neutral keys (`PATH`, `TERM`, `LANG`,
`CARGO_TERM_COLOR`).

### Identity fields are operator-declared — refresh them per run

`vb-accept-run` deliberately does not probe the engine digest or tool versions
(PLAN §2 M0: unresolved values are not invented), and `decide()` **BLOCKS** any
required gate that records neither. The committed manifest therefore carries
real, verified authoring-time observations:

- `engineDigest`: `git:<commit>` — the commit whose source the engine is built
  from. Refresh with `git rev-parse HEAD`.
- `toolVersions`: `cargo`/`rustc` `1.93.1` (the workspace `rust-version` pin),
  plus `qemu-system-x86_64`/`qemu-img` `11.1.4` and `ssh` for the live gates.
  Refresh with `cargo --version`, `rustc --version`,
  `stage/resources/qemu/linux/qemu-system-x86_64 --version`, `ssh -V`.
- `baseline`: `{"commit": "...", "dirty": true}` — the tree was dirty when this
  manifest was authored; record the truth of your own run.

A one-shot refresh over the whole manifest:

```sh
COMMIT=$(git rev-parse HEAD)
python3 - <<'PY'
import json, subprocess, os
p = os.path.join("gates", "m6-gates.json")
commit = subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip()
dirty = bool(subprocess.check_output(["git", "status", "--porcelain"], text=True).strip())
cargo = subprocess.check_output(["cargo", "--version"], text=True).split()[1]
rustc = subprocess.check_output(["rustc", "--version"], text=True).split()[1]
plan = json.load(open(p))
for g in plan["gates"]:
    g["engineDigest"] = "git:" + commit
    g["baseline"] = {"commit": commit, "dirty": dirty}
    tv = g["toolVersions"]
    if "cargo" in tv: tv["cargo"] = cargo
    if "rustc" in tv: tv["rustc"] = rustc
json.dump(plan, open(p, "w"), indent=2)
PY
```

Never paste a digest you did not observe. A gate whose identity fields are
stale is a worse record than one that BLOCKS.

## Gate set and dispositions

`PASS today` means: prerequisites are established on the reference host, the
command exits 0, every declared marker is present in the combined output, and
no skip wording appears — all of which was verified while authoring this
manifest by running each command under the runner's `env_clear` conditions.
**Re-verified 2026-12-28** (P21 remediation) on the merged tree: all 15 cargo
gates PASS and the two live gates BLOCK on un-staged `stage/` assets — runner
exit 2 — on Ubuntu 24.04 with cargo/rustc 1.93.1.

| Gate | Command | Disposition today |
| --- | --- | --- |
| `pure-model-golden` | `cargo test -p vb-model` | PASS |
| `pure-transform-golden` | `cargo test -p vb-transform` | PASS |
| `pure-hash-golden` | `cargo test -p vb-hash` | PASS |
| `pure-qemu-golden-argv` | `cargo test -p vb-qemu` | PASS |
| `worker-lock-and-boot-lifecycle` | `cargo test -p vb-workerd` | PASS |
| `mux-tunnel-service` | `cargo test -p vb-mux-svc` | PASS |
| `rpc-control-plane` | `cargo test -p vb-rpc-io` | PASS |
| `egress-policy-pure` | `cargo test -p vb-egress --test policy --test secrets --test config` | PASS (scoped, see hazard 1) |
| `egress-proxy-live` | `cargo test -p vb-egress-io --test e2e` | PASS (scoped, see hazard 1) |
| `share-webdav-protocol` | `cargo test -p vb-share` | PASS |
| `share-store-memory` | `cargo test -p vb-sharefs` | PASS |
| `share-store-disk` | `cargo test -p vb-share-fs --quiet` | PASS (see `--quiet` note) |
| `share-http-server` | `cargo test -p vb-share-http` | PASS |
| `cli-contract-refusals` | `cargo test -p vb-cli` | PASS |
| `cli-blackbox-refusals` | `cargo test -p vb-bin --test cli` | PASS (scoped, see hazard 1) |
| `strict-boot-native-kvm` | native `vb` end-to-end on disposable scratch | **BLOCKED** |
| `multi-vm-isolation-4x` | four simultaneous VMs on disposable scratch | **BLOCKED** |

The two live gates BLOCK only when their required prerequisites are not
staged: the QEMU/images tree under `stage/` and
`engine-rs/target/release/{vb-bin,vb-workerd}`. Both native binaries exist
(`vb-workerd` is a real binary now, spawned by `vb-bin/src/spawn.rs` — the
Node worker path is gone), so on a host that has run `scripts/setup.sh` and
`cargo build --release` they execute for real. Per PLAN §4 a missing
prerequisite **blocks**; it is never a PASS and never an N/A.

### Common prerequisites (every gate)

- `test -d <engine-rs>` — so a wrong host BLOCKS instead of FAILing on spawn.
- `command -v cargo` — the toolchain must be reachable.

### Marker provenance

Every marker is a literal line the command prints. `test <name> ... ok` lines
are libtest's own per-test lines; `Running tests/<file>.rs` proves the named
integration binary started; `test result: ok.` proves a test binary ran to
completion. Source file of each named test:

| Gate | Marker → printing source |
| --- | --- |
| `pure-model-golden` | `vb-model/tests/json.rs` (`json_escape_matches_json_stringify`, `string_escapes_and_surrogate_pairs`, `json_number_matches_json_stringify_for_common_values`), `vb-model/tests/last_exit.rs` (`parses_valid_stopped`) |
| `pure-transform-golden` | `vb-transform/tests/state.rs` (`derive_state_table`, `state_line_golden`), `vb-transform/tests/egress_start.rs` (`egress_summary_golden`, `unclean_start_block_refuses_dirty_overlay`) |
| `pure-hash-golden` | `vb-hash/tests/golden_records.rs` (`golden_c1_keyorder`, `golden_c7_unicode`, `golden_b1_arch_domain`, `golden_verify_path`), `vb-hash/src/hash.rs` (`hash::tests::abc_vector`) |
| `pure-qemu-golden-argv` | `vb-qemu/tests/golden.rs` (all five markers, incl. `golden_x86_64_microvm_kvm`, `golden_x86_64_pc_tcg_full`, `golden_aarch64_virt_hvf`) |
| `worker-lock-and-boot-lifecycle` | `vb-workerd/tests/lock.rs` (bind/second-acquire/stale-reap), `tests/assembly.rs` (fake-QEMU happy boot, grace-timeout), `tests/gates.rs` (base-hash refusal) |
| `mux-tunnel-service` | `vb-mux-svc/tests/bridge.rs` (HELLO readiness, proxy injection, tproxy stream, unknown-target refusal) |
| `rpc-control-plane` | `vb-rpc-io/src/tests.rs` (hello/roundtrip, nonce gate, protocol-mismatch-keeps-stop, stream bridge) |
| `egress-policy-pure` | `vb-egress/tests/policy.rs`, `tests/secrets.rs`, `tests/config.rs` (auth→host→port precedence, allowlist deny, placeholder rewrite authorization, fail-closed knobs) — the gate runs exactly these three binaries (hazard 1) |
| `egress-proxy-live` | `vb-egress-io/tests/e2e.rs` (407 no-token, 403 denied host, CONNECT echo, tproxy, upstream chaining) — the gate runs exactly this binary (hazard 1) |
| `share-webdav-protocol` | `vb-share/src/policy.rs`, `src/path.rs`, `src/auth.rs` (auth-before-path, traversal/NUL refusal, token auth) |
| `share-store-memory` | `vb-sharefs/src/service.rs`, `src/store.rs` (traversal containment, symlink refusals) |
| `share-store-disk` | summary line only — see the `--quiet` note below |
| `share-http-server` | `vb-share-http/tests/e2e.rs` (207 PROPFIND, 401 challenge, PUT/GET round-trip), `tests/store_parity.rs` (mem/disk store parity) |
| `cli-contract-refusals` | `vb-cli/src/exit.rs` (exit-code contract vs the TS `EXIT` object), `src/command.rs` (unknown-verb refusal), `src/messages.rs` (workspace conflict → 4, running rebuild/rm refusals), `src/usage.rs` (help shape) |
| `cli-blackbox-refusals` | `vb-bin/tests/cli.rs` (start already-running → 5, base mismatch → 2, protocol mismatch → 6, rm refusal, ssh debug-key refusal) — the gate runs exactly this binary (hazard 1) |
| `strict-boot-native-kvm` | `VB-BOOT …` lines echoed by the gate script itself, each only after its assertion passed |
| `multi-vm-isolation-4x` | `VB-ISO …` lines echoed by the gate script itself |

`vb-accept-run` treats each marker as a required named scenario: a missing
marker becomes `NotRun` and `decide()` FAILs the gate, and a zero-marker exit 0
is rejected outright. That is why every marker here is a line the command
provably prints, and why the counts in `share-store-disk` are explicit.

## The live gates in detail

Both run against a **disposable** scratch state dir created with `mktemp -d`
under `$VB_ACCEPT_STATE` (`{engineRs}/target/accept-scratch`), exported as
`VALENCEBOX_STATE_DIR` / `VALENCEBOX_RESOURCES_ROOT` / `VALENCEBOX_IMAGES_ROOT`
/ `VALENCEBOX_RUNTIME_DIR`, and removed by an `EXIT`/`INT`/`TERM` trap.
`scratchDisposable: true` records that; the runner has already written
`output.log` before the trap can run, so the evidence survives the cleanup.
The live registry (`~/.local/share/valencebox`) is never referenced — the
manifest test asserts that no command or env value mentions it.

Prerequisites (both gates, all `required: true`): `/dev/kvm` readable **and**
writable; `stage/resources/qemu/linux/qemu-system-x86_64`, `qemu-img` and
`pc-bios/` staged; `stage/images/{root.qcow2,vmlinuz.bin,initramfs.bin,vm-debug}`
readable; `engine-rs/target/release/vb-bin` and
`engine-rs/target/release/vb-workerd` executable; `ssh` and `mktemp` present.

### `strict-boot-native-kvm`

Native `vb` lifecycle plus real strict-guest assertions, mirroring the scenario
list of the TS `test:boot:strict` oracle:

| Marker | Assertion that prints it |
| --- | --- |
| `VB-BOOT vm-created` | `vb create gate-strict --yes` exited 0 |
| `VB-BOOT vm-started` | `vb start gate-strict` exited 0 |
| `VB-BOOT vm-running` | `vb ls` column 2 is `running` (polled ≤10 min) |
| `VB-BOOT qemu-nic-none` | the live QEMU `/proc/<pid>/cmdline` contains `-nic none` |
| `VB-BOOT effective-accel=kvm machine=microvm` | `-accel`/`-machine` **observed** from that same cmdline |
| `VB-BOOT strict-no-nic` | guest `ip -o link show` has `lo` and no `en*`/`eth*`/`wl*`/`tap*`/`vnet*` |
| `VB-BOOT mux-service-active` | guest `systemctl is-active valencebox-mux` is `active` |
| `VB-BOOT workspace-mounted` | guest `mountpoint -q /workspace` |
| `VB-BOOT share-relay` | guest `curl` to the mux share relay returns 207 (or 401) |
| `VB-BOOT vm-stopped` | `vb stop gate-strict` exited 0 |
| `VB-BOOT vm-removed` | `vb rm --yes` exited 0 and the VM dir is gone |
| `VB-BOOT all-checks-passed` | every preceding assertion held |

Failure paths print `VB-BOOT FAIL <scenario>` instead, which deliberately does
**not** contain the success marker, so a failed scenario can never satisfy it by
substring match.

Guest assertions ride the mux SSH forward through `vb ssh gate-strict -- <cmd>`:
`vb ssh` spawns `ssh` itself (with the native `vb __sshbridge` ProxyCommand
wired in internally) and forwards everything after `--` to the guest, so the
gate exercises the native bridge path rather than a hand-rolled socket.

**Effective settings are self-enforcing.** PLAN §4 forbids substituting
requested for effective settings, so the gate does not take `ACCEL=kvm` on
trust: it reads the first `-accel` and `-machine` off the running QEMU's
`/proc` cmdline and echoes them. The marker is the *observed* string
`VB-BOOT effective-accel=kvm machine=microvm`, so a run that actually fell back
to TCG misses the marker and FAILs until the manifest's `effectiveSettings` is
updated to the truth. If the QEMU process cannot be found, the gate prints
`VB-BOOT FAIL qemu-process-not-found` and fails rather than guessing.

### `multi-vm-isolation-4x`

PLAN §4 requires the Linux/KVM four-VM isolation gate and says it must **block**
on missing prerequisites rather than skip. The script creates and starts
`iso-a`…`iso-d` simultaneously and asserts:

| Marker | Assertion |
| --- | --- |
| `VB-ISO four-vms-created` | four `vb create` calls exited 0 |
| `VB-ISO four-vms-running` | `vb ls` reports four `running` rows (polled ≤20 min) |
| `VB-ISO tokens-distinct` | the four `vms/<id>/proxy.token` files are pairwise distinct (per-VM proxy/share credentials) |
| `VB-ISO sockets-distinct` | four distinct `worker.sock` paths under the runtime root |
| `VB-ISO all-stopped` | four `vb stop` calls exited 0 and no `running` row remains |
| `VB-ISO four-vms-removed` | four `vb rm --yes` calls exited 0 |
| `VB-ISO all-checks-passed` | every preceding assertion held |

This is the placeholder PLAN §4 asks for: it is a real gate with real
prerequisites, and it becomes executable the moment a native worker entry is
staged. It does not yet reproduce every TS `test:multi-vm-isolation` assertion
(cross-token rejection and egress-log separation are still TS-only).

## Skip handling, and why `skipPhrases` is empty

`vb-accept`'s standard recognizer already matches `SKIP:`, `SKIPPING`,
`SKIPPED` and bare `SKIP` case-insensitively, which covers every skip wording
PLAN §4 observed (`SKIPPING worker integration tests`, `SKIP:`). None of the
native suites prints skip wording when its prerequisites are met, so declaring
extra `skipPhrases` would invent requirements. They are left empty and the
standard recognizer stays the net: any suite that starts skipping is forced to
FAIL even on exit 0.

**N/A is not used at all here.** PLAN §4 restricts N/A to an approved
milestone/platform applicability rule — never to absent Cargo/QEMU/KVM/tooling
or missing assets. A future cross-platform matrix run adds gates of the shape
`{"applicable": false, "notApplicableRule": "M6 platform matrix row N"}`; the
manifest test asserts this native Linux set declares none.

## Known hazards found while authoring these gates

1. **The standard skip recognizer false-positives on test names.** It matches
   `SKIP`/`SKIPPED` as case-insensitive substrings of any output line, and
   libtest echoes every test name. Suites containing passing tests whose names
   embed the word can therefore never PASS a required gate on their unfiltered
   output. Known instances:
   `vb-share-fs::disk::tests::non_utf8_names_are_skipped_in_list`,
   `vb-registry::registry::tests::reconcile_worker_live_skipped_never_killed`,
   and — merged after the manifest was authored, caught by the 2026-12-28
   re-verification — `vb-egress/tests/no_proxy.rs::m06_empty_entries_are_skipped`,
   `vb-egress-io/src/dial.rs::dial_addrs_blackhole_budget_stagger_boundary_terminates_and_skips`
   and `vb-bin/tests/create_confirm.rs::yes_skips_the_gate_for_outside_workspace`.
   Two mitigations are used, both inside the manifest. `share-store-disk` runs
   `cargo test --quiet`, which suppresses the per-test lines; its markers are
   then the count-bearing summary line
   `test result: ok. 25 passed; 0 failed; 0 ignored`, so **adding or removing a
   test in `vb-share-fs` fails this gate until the manifest is updated** — that
   is deliberate fail-closed behaviour, not an accident.
   `egress-policy-pure`, `egress-proxy-live` and `cli-blackbox-refusals`
   instead scope their command to exactly the test binaries that print their
   named markers (`--test policy --test secrets --test config`, `--test e2e`,
   `--test cli`), which keeps the named-scenario evidence intact and simply
   never runs the sibling binary holding the skip-named test; the excluded
   binaries stay covered by CI's `cargo test --workspace`.
   The proper fix lives outside this directory: anchor the recognizer to
   line-initial skip wording (or whole-word matching) in `vb-accept`, or rename
   the offending tests. `vb-registry` is consequently not gated here.
2. **`vb-client` is not a named M6 gate (it compiles).** The compile blocker
   this note used to record is gone: the native-workerd-entry refactor landed
   (`SpawnAndConnectOptions`/`WorkerArgs` reshaped around `worker_binary`,
   `crates/vb-client/src/tests.rs` updated to match), so
   `cargo test -p vb-client` compiles and runs — it is covered by CI's
   `cargo test --workspace` like every other crate. It is still not in the
   17-gate manifest; add a `client-spawn-contract` gate when the manifest is
   extended.
3. **`vb ssh` no longer prints a ProxyCommand line.** It spawns `ssh` itself
   (the `vb __sshbridge` ProxyCommand is wired in internally) and passes
   arguments after `--` through to the guest, so the boot gate drives guest
   assertions via `vb ssh <vm> -- <cmd>` instead of parsing and re-invoking a
   printed command string. The native bridge path stays under test either way.
4. **Timeouts lose partial output** (documented runner gap: `wait_with_output`
   owns the pipes). The live gates are given 30 and 60 minutes so a slow KVM
   host fails on an assertion rather than on the deadline.

## Not covered by this manifest

Package/relocation gates, guest-mux wire-interop (`npm run test:guest-mux`
still owns that), macOS/Windows platform gates, snapshots (not implemented),
signing/notarization/SAC, and any live-registry adoption or recovery procedure.
Boot and live relocated-package acceptance remain manual under current
repository policy; this manifest automates the native evidence only.
