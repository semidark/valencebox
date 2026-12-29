# M6 gate run — 2026-12-24

Manifest: `m6-gates.json` (17 gates). Runner: `vb-accept-run` (workspace build).
Engine under test: branch `plan/rust-rewrite` at `9253545`
(`vb-bin`/`vb-workerd` release binaries, native create + mux-framed client
transport + ssh-bridge flush fix). Host: Linux x86-64, `/dev/kvm`.
Evidence: `/tmp/opencode/vb-accept-m6/evidence` (disposable), summary
`/tmp/opencode/vb-accept-m6/summary.json`.

**Result: 17/17 PASS.**

| Gate | Disposition |
| --- | --- |
| `pure-model-golden` | PASS |
| `pure-transform-golden` | PASS |
| `pure-hash-golden` | PASS |
| `pure-qemu-golden-argv` | PASS |
| `worker-lock-and-boot-lifecycle` | PASS |
| `mux-tunnel-service` | PASS |
| `rpc-control-plane` | PASS |
| `egress-policy-pure` | PASS |
| `egress-proxy-live` | PASS |
| `share-webdav-protocol` | PASS |
| `share-store-memory` | PASS |
| `share-store-disk` | PASS |
| `share-http-server` | PASS |
| `cli-contract-refusals` | PASS |
| `cli-blackbox-refusals` | PASS |
| `strict-boot-native-kvm` | PASS |
| `multi-vm-isolation-4x` | PASS |

Live-gate highlights (native binaries only — no Node worker path):

- `strict-boot-native-kvm`: native `vb create` (base hash `4ca4c155f1f2`,
  equal to the TS golden) → `start` → `ls` observed `running` via live RPC →
  QEMU cmdline `-nic none`, effective `accel=kvm machine=microvm` → guest via
  native `vb ssh` ProxyCommand: loopback-only interfaces, `valencebox-mux`
  active, `/workspace` mounted, share relay answered 401 → `stop` →
  `rm --yes` removed the VM dir.
- `multi-vm-isolation-4x`: four VMs created/started concurrently, all reached
  `running`, proxy tokens and `worker.sock` paths pairwise distinct, all
  stopped and removed cleanly.

Manifest fix in this run: the two live scripts contained `do;` (empty
statement), rejected by dash; removed in `9253545`.

## M6-R1 re-run — 2026-12-24

Engine under test: branch `plan/rust-rewrite` at `d4a4af1`
(`c7ef234` M6-R1 gate + `d4a4af1` help/no-op hardening; `vb-bin`/`vb-workerd`
release binaries rebuilt at `d4a4af1`). Same manifest and host.
Summary: `/tmp/opencode/vb-accept-m6/summary-m6r1-final.json`.

**Result: 17/17 PASS.** The M6-R1 changes (stop grace from persisted spec,
verified forced stops, uncertainty refusal on `rm`) do not regress any gate:
the live gates stop cleanly (`stopped(user-stop)` ⇒ certain), so their
`rm --yes` proceeds unchanged.

M6-R1 behavior additionally verified live against the disposable smoke VM
(`tssmoke` in the scratch state dir, never the live registry):

- marker present → `vb rm --yes` exits 1 with the refusal and the VM dir is
  preserved;
- `vb rm --yes --force-after-uncertain-sync` deletes the VM and leaves the
  host workspace untouched;
- covered by unit + CLI integration tests (marker round-trip, fail-closed
  unreadable marker, failed / worker-crash last-exit derivation, stop-timeout
  marker recording with a sticky fake worker and fast clock, clean-stop
  clearing).

## Post-review fix-wave re-run — 2026-12-24

Engine under test: branch `plan/rust-rewrite` at `10acf90` (review fix wave:
H1–H5 highs + Mediums + Low/Info findings from `engine-rs/review/REVIEW-2026-12-24.md`,
commits `73c3249`…`f6867a0`, `65675ca`…`9107dce`, `efe5d27`, `b8d1a89`,
`46f6a88`, `b8b63bc`, `10acf90`; `vb-bin`/`vb-workerd`/`vb-share-*` release
binaries rebuilt at `10acf90`). Same manifest and host (Linux x86-64, KVM),
disposable evidence under `/tmp/opencode/vb-accept-m6/evidence`.

**Result: 17/17 PASS.**

- `share-store-disk` marker updated: the `vb-share-fs` suite grew 12 → 16
  tests during the fix wave (H2 collection mtimes, M5 deep-tree walks,
  M6 backslash-on-unix segments, W5-F6 tmp-prefix consistency), and the
  count-bearing marker is fail-closed by design
  (gates/README.md "Known hazards" #1). The manifest pin now reads
  `test result: ok. 16 passed; 0 failed; 0 ignored`; re-run PASS.
- All 16 other gates re-ran PASS unchanged.
- Workspace suite at `10acf90`: **1451 passed / 0 failed / 0 ignored**
  (baseline 1403 + 48 new regression tests from the fix wave);
  `cargo clippy --workspace --all-targets -- -D warnings` clean.
- No live registry touched: gates use disposable scratch state dirs only.

