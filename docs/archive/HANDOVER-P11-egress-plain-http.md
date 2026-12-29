# HANDOVER — P11: Plain-HTTP Forwarding Remediation (`C-08/C-09/C-10/M-01..M-04`)

- **Date:** 2026-12-28
- **Branch:** `fix/premerge-egress-plain-http` (P11)
- **Base:** `485ad5b` · **Tip:** `9de394a` (9 commits ahead)
- **Scope:** `engine-rs/crates/vb-egress-io/` only — forward path, shared response helpers,
  MITM driver waits, tunnel relay backpressure, session parsing. No `sandbox/**` touched
  (frozen TS oracle doctrine), no `vb-proxy`/`vb-egress` config parsing/`vb-mux-svc`.
- **Findings authority:** `docs/REVIEW-2026-12-28-pre-merge.md` (C-08/C-09/C-10, M-01/M-02/M-03/M-04)
  and the remediation ledger `docs/HANDOVER-pre-merge-fixes.md` §2 Wave 2 / "Upcoming" P11.
- **Merged-work guard:** no P07/P10/P01 work was reverted or duplicated (W4-1 negotiation,
  MITM route-to-target + `Denied` arm, tick dials, Host-header gates, drained sessions).

---

## 1. Gates (all green at tip `9de394a`)

| Check | Result |
|---|---|
| `cargo test -p vb-egress-io` | **PASS** — 72 tests (24 lib + 34 e2e + 10 mitm + 4 throughput) |
| `cargo clippy -p vb-egress-io --all-targets -- -D warnings` | **PASS** |
| `cargo build --workspace` | **PASS** |
| `cargo test --workspace` | **PASS** — every suite green incl. the P10-merged machine/driver halves |

Constraints held: `unsafe_code = "forbid"` (no new unsafe), MSRV 1.93.1 untouched, no
live VM/state access, nothing pushed or merged.

---

## 2. Commit list (`git log 485ad5b..HEAD`)

```
c4e7399 fix(vb-egress-io): forward path — rest body splice, rewrite-before-dial, target-authority Host (C-08/C-09/C-10/M-01)
72e90a9 fix(vb-egress-io): M-04 pump backpressure + M-02 shutdown wake wiring
00247a9 fix(vb-egress-io): MITM driver — shutdown-bounded waits, 1xx/Connection:close responses, leaf cache (M-02/M-03)
a251fea fix(vb-egress-io): session driver — parsing hardening, forward-arm errors, relay stall flags (C-08/C-09/C-10/M-01..M-04 call sites)
ac20602 fix(vb-egress-io): clippy -D warnings — allow too_many_arguments on the rewritten forward path
972ac1e fix(vb-egress-io): M-03 — non-numeric explicit ports fail closed in split_hostport
a637706 test(vb-egress-io): unit regressions — session parsing (M-03/C-09) + MITM response head/leaf cache (M-02/M-03)
02ad37c test(vb-egress-io): e2e regressions — forward path (C-08/C-09/C-10/M-01/M-03) + M-04 tunnel stalls
9de394a test(vb-egress-io): mitm e2e — 1xx interim forwarding, bare-CR 502, shutdown interrupts parked MITM
```

### `git diff 485ad5b..HEAD --stat`

```
 engine-rs/crates/vb-egress-io/src/forward.rs | 399 ++++++++++++++++---
 engine-rs/crates/vb-egress-io/src/mitm.rs    | 461 +++++++++++++++++++---
 engine-rs/crates/vb-egress-io/src/server.rs  |  21 +-
 engine-rs/crates/vb-egress-io/src/session.rs | 400 +++++++++++++++++--
 engine-rs/crates/vb-egress-io/src/stream.rs  |  55 ++-
 engine-rs/crates/vb-egress-io/tests/e2e.rs   | 562 +++++++++++++++++++++++++++
 engine-rs/crates/vb-egress-io/tests/mitm.rs  | 172 +++++++-
 8 files changed, 1910 insertions(+), 161 deletions(-)
```

---

## 3. Per-finding remediation evidence

### C-08 — head-over-read request body bytes dropped (plain forward)
- **Root cause:** the peek/head read consumed body bytes past `\r\n\r\n` (`head.rest`); the old
  driver discarded them and hung on the first upstream body read.
- **Fix** (`forward.rs`, `session.rs`): `forward_plain` gains `rest: Vec<u8>`; body framing is
  now explicit `BodyFraming::{None, Fixed, Rewrite(u64)}` with a `StreamingBodyRewriter` +
  `Unshift` prefix replay (`forward.rs:225,407-410`, `session.rs` forward arm). Guest chunked
  bodies are de-framed incrementally and re-framed chunked upstream (trailers dropped).
- **Tests:**
  - `explicit_forward_splices_body_bytes_that_arrived_with_the_head` (e2e, one-write head+body)
  - `transparent_forward_splices_body_bytes_that_arrived_with_the_head` (e2e, tproxy twin)
  - `explicit_forward_dechunks_guest_chunked_body` (e2e; origin sees the decoded payload,
    re-framed chunked, `X-Dropped` trailer absent)
  - `parse_head_keeps_body_bytes_in_rest` (unit)

### C-09 — absolute-form target query string silently dropped
- **Root cause:** `split_abs_url` truncated at `?`, dropping `?q=1`.
- **Fix** (`session.rs:309`): truncate only at `#`, preserve the query; query-only /
  fragment-only targets gain an origin-form `/`.
- **Tests:** `split_abs_url_preserves_query_and_drops_fragment` (unit),
  `explicit_forward_preserves_query_string` (e2e, origin receives `GET /search?q=1&x=2`).

### C-10 — upstream `Proxy-Authorization` stripped by the rewrite gate
- **Root cause:** the chained-upstream credentials were applied before
  `rewrite_headers` ran, so the gate removed them and chained forwarding 401'd.
- **Fix** (`forward.rs:186`): rewrite gate runs BEFORE dial; the upstream `Proxy-Authorization`
  is appended after it. Guest proxy headers still stripped.
- **Tests:** `chained_forward_appends_upstream_auth_and_synthesizes_target_host` (e2e; fake
  upstream asserts `proxy-authorization: Basic dXNlcjpwYXNz` present, guest `AUTH` absent,
  absolute-form `GET http://chained.example:80/path?q=1` intact) + unit coverage in
  `forward.rs` docs; `spawn_fake_upstream` extended to answer non-CONNECT forwards.

### M-01 — MITM + plain: `Host:`/response-sanitization parity gaps
- **Root cause:** no `Host:` synthesis on the plain path (dial fell back to the listener
  address); forwarded responses reached the guest unsanitized and keep-alive-hinted.
- **Fix** (`forward.rs:133`): synthesized `Host:` = target authority `host:port`; plain-path
  responses now sanitized (HSTS/HPKP/Expect-CT) with `Connection: close` injected
  (`render_response`, `sanitize_response_headers` shared with the MITM driver), keep-alive /
  `proxy-connection` removed.
- **Tests:** `explicit_forward_synthesizes_host_from_target_authority`,
  `chained_forward_appends_upstream_auth_and_synthesizes_target_host` (Host is the TARGET,
  never the chain address), `plain_forward_response_is_sanitized_with_connection_close` (e2e).

### M-02 — MITM driver stuck waits + 1xx handling + leaf cache
- **Root cause:** inflight MITM sessions (TLS accept, head, dial, upstream TLS, response head,
  body, leaf) blocked `shutdown()` on long timeouts; `Expect: 100-continue` origins emit the
  `100` + final head in one segment and the old driver relayed the interim raw as an
  over-read "body prefix"; every connection regenerated the leaf on disk.
- **Fix** (`server.rs`, `mitm.rs`): `Shared.stopped: Notify`; `Wait/wait_or_stopped`
  (pre-check `stopping` + notified + timeout) races every parked wait; the server re-notifies
  `stopped` on its 250 ms housekeeping beat while stopping; `house.abort()` moved after the
  drain loop. `read_final_response_head` parses interims, sanitizes every head that reaches
  the guest, injects `Connection: close` (one response per TLS connection), and returns
  `(head, interims, body_prefix, raw)` for accounting. Real in-memory leaf cache (insert
  before the oneshot fires) dedupes concurrent+repeat generations.
- **Tests:**
  - `shutdown_interrupts_inflight_mitm_without_waiting_full_grace` (e2e — CONNECT 200, no
    ClientHello, guest socket held open, `shutdown()` < 4 s)
  - `mitm_1xx_interim_is_forwarded_parsed_and_sanitized` (e2e — guest sees the `100` bare,
    then a sanitized `200` + `connection: close`, no HSTS/keep-alive, body `hello`)
  - `final_head_read_parses_interim_1xx` / `response_head_rejects_bare_cr_mid_line` /
    `interims_exclude_101_and_finals` / `render_response_injects_connection_close` (unit)
  - `leaf_cache_serves_material_without_disk` (unit — on-disk `certs/` deleted after the first
    generation; the second leaf call still delivers byte-identical material via the
    in-memory cache)
  - `ca_persists_identically_and_leaf_verifies` (existing e2e, still green)

### M-03 — fail-closed request/response parsing
- **Root cause:** duplicate/conflicting `Content-Length` forwarded with `has_body = false`;
  `:99999` overflow coerced to the default port; bare `\r` mid-line kept in header values
  (embedded-CRLF smuggling); malformed upstream response heads reached the guest.
- **Fix** (`session.rs`, `mitm.rs`): `content_len` → `Result<Option<u64>, String>`
  (conflict/invalid → 400); `split_hostport` → `Result<_,()>` (overflow AND non-numeric
  explicit ports → 400; `h:abc` no longer treated as part of the hostname — extra commit
  `972ac1e`); bare `\r` mid-line rejected by `parse_head`/`parse_response_head` (fails
  parse → silent close, never forwarded); response-side parse failure → 502.
- **Tests:** `content_length_agrees_or_fails_closed`, `split_hostport_defaults_and_rejects_overflow`,
  `classify_port_overflow_is_400`, `classify_https_target_is_501`,
  `parse_head_rejects_bare_cr_mid_line` (unit); `conflicting_content_length_is_fail_closed_400`,
  `port_overflow_in_target_is_400` (e2e — 400, reason body, zero origin accepts),
  `bare_cr_in_request_head_never_reaches_upstream` (e2e — half-close → EOF, zero accepts),
  `mitm_upstream_bare_cr_response_is_502` (e2e — 502 + `Connection: close`, request
  demonstrably reached the origin).

### M-04 — tunnel torn down on pump backpressure (`TokioDuplex::write` destroy)
- **Root cause:** `TokioDuplex::write` destroyed the stream when the 64-frame pump queue
  filled, killing tunnels under momentary read stalls.
- **Fix** (`session.rs:693-720`, `stream.rs`): per-direction stall flags in `tunnel_relay`
  (client reads guarded by `stall_upstream`, upstream pump stepped only while
  `up_open && !stall_client`); pumps notify `drained` after each command and on exit;
  `TokioDuplex::write` on a full queue spawns an awaited `Data` send (never `Destroy`,
  never `take()`).
- **Tests:** `tunnel_survives_slow_upstream_reader` (e2e — 12 MiB blast through a ~1.3 MiB/s
  origin; tunnel, not torn down, delivers everything), `tunnel_survives_slow_client_reader`
  (e2e — mirror direction, 300 ms non-reading client then full 12 MiB receipt). Machine is
  write-through in Tunneling phase, so the 12 MiB > 64×64 KiB queue saturation is real.

---

## 4. Deviations from the remediation plan

1. **`tunnel_relay` signature** — the plan's parameter set could not set `stall_client`
   (the upstream-pump capacity check needs the client-queue sender), so `tunnel_relay`
   additionally takes `client_tx: mpsc::Sender<StreamCmd>` for the client-queue capacity
   check. The stall semantics are unchanged.
2. **`split_hostport` scope** — rejects non-numeric explicit ports (`h:abc`) too, matching
   Node's HTTP parser; the plan only demanded overflow. Smaller surface, same fail-closed
   direction, unit + e2e coverage.
3. **Commit grouping** — the plan wanted finding-per-commit; interleaved hunks made
   `git add -p` impractical, so commits are grouped by module (forward / stream+server /
   mitm+certs / session), then clippy fix, then tests. Intermediate commits are not each
   guaranteed to compile in isolation; tip `9de394a` is.
4. **Leaf-cache e2e skipped** — the on-disk cache dedupes anyway, so the second generation
   would be indistinguishable over the network; the unit test (`leaf_cache_serves_material_without_disk`)
   pins the in-memory cache path directly.
5. **`raw` accounting semantics** — `read_final_response_head` returns exactly the bytes
   read so far (a prefix of the wire, read-chunk dependent); the unit test asserts per that
   contract, and the body is reconstructed as prefix + in-flight remainder.

## 5. Residuals

- **None known** in `vb-egress-io` from this remediation. The pre-existing
  `timed_out_forward_open_records_mux_open_failed_condition` e2e may flake under heavy
  parallel load — report as environmental if seen (unchanged by this work).
- Deliberately out of scope, per the merge guard: `vb-proxy`, `vb-egress` config parsing,
  `vb-mux-svc`, and everything else the ledger assigns to other P-waves.

## 6. Handoffs

- **P15 (assembly / main / rpc wiring — `C-07`, `H-17`, `M-07`, `M-12`, `M-13`, `M-19`'s rpc half):**
  no interplay — P11 touched only `vb-egress-io`; `vb-mux`/`vb-rpc-io`/`vb-mux-svc`
  surfaces are untouched, so P15's wiring work is unaffected.
- **Ledger:** `docs/HANDOVER-pre-merge-fixes.md` (owned by `fix/premerge-docs-tracker`) should
  mark P11 done: Wave 2 `C-08`/`C-09`/`C-10`/`M-01`/`M-02`/`M-03`/`M-04` closed, with this
  doc as evidence; the "Upcoming" P11 row can be ticked.
- **Merge note:** branch is ready to rebase onto `plan/rust-rewrite` when the other in-flight
  P-waves land; all four gates above are green at the tip by itself.
