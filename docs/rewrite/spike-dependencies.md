# Dependency-selection spike report (ARCHITECTURE.md §8)

- **Date of verification pass:** 2026-12-23 (all crate versions, licenses, MSRVs, feature graphs, and advisories below were checked against live sources on this date; see §13 Sources).
- **Status:** spike report only. No dependency was added to any manifest; no code was changed. This document is the input the separately authorized implementation uses to lock choices.
- **Scope mapping:** §8 names six candidate families — async runtime, JSON, HTTP/WebDAV, TLS/X.509, hashing, process/pipe APIs. Families already settled in-repo by earlier M1 work (JSON, hashing) are recorded as settled with their documented rationale and re-audited here (§4, §7). The remaining four families are researched below (§3, §5, §6, §8). The five *runtime/OS* spikes required by §8 and PLAN.md §8 ("Spike timing") are execution work, not desk research; §10 records each spike's owner placeholder, bounded output, blocking milestone, and what this report has already pre-answered versus what the spike must still prove on real systems.
- **Per-choice record fields (per §8):** replaced responsibility; API facts verified against official documentation (not recalled from memory); features; licensing/advisories; reproducibility; own/transitive unsafe boundaries; platform support evidence; release impact; recommendation (adopt / hold / reject).

## 1. Method

- **API facts:** Context7 against official docs (docs.rs for crates, doc.rust-lang.org for std), plus crates.io API (`/api/v1/crates/<name>` — the version endpoint carries license, `rust_version`, published features, release dates) and raw repository manifests where a fact needed manifest-level precision.
- **Advisories:** full advisory-db database cloned from `rustsec/advisory-db` and grepped per crate on 2026-12-23 (the database is organized as `crates/<name>/RUSTSEC-*.md`). Every "no advisories" claim below means "zero entries in that database for that package name at spike date", not "audited clean".
- **Std stability:** doc.rust-lang.org stability statements.
- **Ground truth for behavior:** the TypeScript oracle in `sandbox/` (read-only), primarily `src/core/egress-proxy.ts` (pure-Node TLS/MITM via `selfsigned` 5.5.0 + `@peculiar/x509` 2.1.0), `src/core/sock.ts` (POSIX AF_UNIX vs win32 named-pipe addressing and `FILE_FLAG_FIRST_PIPE_INSTANCE` lock semantics), `src/core/worker-main.ts` (detached worker, early-socket queue, stale rebind), and `docs/mux-protocol.md` (Windows chardev = loopback TCP, POSIX chardev = Unix socket).

## 2. Baseline and constraints

Current workspace state (verified):

- `engine-rs/` workspace: 22 members at spike date, edition 2021, `rust-version = "1.93.1"`, workspace-level `[lints.rust] unsafe_code = "forbid"` (RS-07 enforcement), `license = "UNLICENSED"` placeholder.
- **One third-party dependency existed at spike date:** `sha2 = "0.10"` in `crates/vb-hash`, then deliberately detached from the workspace (empty `[workspace]`) so its build could not touch the workspace manifest or lockfile (RS-11 boundary).

**Status update (2026-12-24, post-M6):** the workspace now has 40 members, and the adopted third-party surface is `tokio = "=1.55.0"` (feature-minimal) in 13 I/O adapter crates plus `sha2 = "0.10"` in `vb-hash`; `vb-hash` is a normal workspace member (no standalone `[workspace]` table). The §11 recommendations below remain the adopted decisions; the rustls/rcgen TLS stack (§6, §11) is **not yet locked into any manifest** — it is the authorized path for the MITM/secret-injection port.
- Pure crates (`vb-model`, `vb-transform`, `vb-egress`, `vb-share`, `vb-webdav`, `vb-sharefs`, `vb-proxy`, `vb-mux`, `vb-qemu`, `vb-config`, …) are transport-independent state machines with injected seams; any runtime/TLS/IO dependency introduced below lands **only** in worker-services/entry layers (`vb-worker`, `vb-cli`, IO adapters) — RS-11 justification is per-dependency and must respect this split.
- Standard constraints that shape every choice: RS-04 (explicit cancellation/deadlines), RS-05 (bounded queues), RS-07 (host crates forbid unsafe; dependency-level unsafe/C is inventory, not prohibition), RS-08 (policy-before-dial stays in the pure layer; no TLS secrets in Debug output), RS-11 (lockfile + per-dependency justification).
- One worker per VM (single owner of each QEMU child); control sockets are lock-or-claim resources; the guest is frozen Ubuntu 24.04 with `davfs2` (HTTP/1.1 WebDAV) and its own OpenSSL for trust verification.

## 3. Family 1 — Async runtime

### 3.1 tokio 1.55.0 — **ADOPT** (feature-minimal)

- **Replaced responsibility:** the event loop, timers, bounded channels, signal handling, async IO (TCP/Unix/named pipes), and child-process management that the TS worker (`worker-main.ts`, `sock.ts`, `egress-proxy.ts`) gets from libuv/Node. Only the worker-services/entry layer takes this dependency; pure crates stay dependency-free.
- **API facts (verified):** tokio 1.55.0 released 2026-12-20; MIT; MSRV 1.85; `default = []` (opt-in feature model). Feature graph verified from the crates.io version record: `rt` = current-thread runtime; `rt-multi-thread` = work-stealing scheduler (implies `rt`); `net` = `TcpListener/TcpStream` + `UnixListener/UnixStream` (Unix variants Unix-only) + `windows::named_pipe`; `process` = `Command`/`Child` with `kill_on_drop`; plus `io-util`, `io-std`, `time`, `sync`, `macros`, `signal`, `fs`. The `net` feature pulls `libc`, `mio` 1.2.6, `socket2`, and `windows-link` 0.101 — **not** `windows-sys` (that is a dev-dependency only). A runtime built without features needs explicit `enable_io()`/`enable_time()` drivers. `shutdown_timeout`/`shutdown_background` bound the drop-wait for blocking tasks (relevant to RS-04 cancellation of stuck IO).
- **Features to adopt:** `rt-multi-thread` (worker services are concurrent: mux tunnel, proxy, share, forwards, QEMU child) + `net`, `process`, `time`, `sync`, `macros`, `io-util`, `signal`. Do **not** enable `tokio_unstable` cfg items (`io-uring`, taskdump) — they are unstable and unnecessary. `fs` only if an adapter needs it (M1 seams currently inject file access).
- **Licensing/advisories:** MIT. Advisory-db pass at spike date: 7 entries, all historical — RUSTSEC-2021-0072/0124/2023-0001/0005 (1.5–1.19 era), RUSTSEC-2025-0023 (broadcast `Send`/`!Sync`, patched ≥1.38.2 <1.39.0), RUSTSEC-2026-0386 (AsyncFd I/O-safety, patched ≥1.51.6 <1.52.0), RUSTSEC-2026-0384 (Interval race UAF, affects **1.54.0 only**, patched ≥1.54.1). **Pin: `tokio = "=1.55.0"` floor ≥1.55.0** clears everything in the database.
- **Reproducibility:** pure Rust + OS syscall FFI; no C compiler, no build script surprises; deterministic lockfile pin. MSRV 1.85 < workspace 1.93.1.
- **Unsafe boundaries (transitive):** `mio` (epoll/kqueue/IOCP), `socket2`, `windows-link` (small FFI), `libc` — dependency-level exposure inventoried per RS-07; own crates keep `forbid`.
- **Platform evidence:** first-party support for Linux/macOS/Windows on all three target platforms; Windows async IO via `windows-link` (not the heavy `windows-sys` tree). Same transports the TS oracle needs: Unix sockets (POSIX), named pipes (win32 control sockets), TCP (win32 QEMU chardev per `mux-protocol.md`), processes (QEMU children).
- **Release impact:** MIT; no copyleft; no signing surface added (the win32 SAC/QEMU-signing blocker is independent of crates).
- **Recommendation:** **Adopt** tokio 1.55.0 with the feature list above; single runtime per worker process (RS: one worker per VM); current-thread runtime in `vb-cli` clients.

### 3.2 smol 2.0.2 — **REJECT** (stale; assembly cost)

- **Replaced responsibility:** same as tokio (alternative candidate).
- **API facts (verified):** smol 2.0.2 released 2024-09-07 — ~15 months stale at spike date; Apache-2.0 OR MIT; MSRV 1.63. smol is deliberately minimal: no native named pipes, no process management story comparable to tokio's; real use requires hand-assembling `async-io`, `async-channel`, `async-process`, `signal-hook`, etc.
- **Licensing/advisories:** no advisory-db entries. That is the only advantage; staleness means no maintenance response if a future advisory lands.
- **Reproducibility / unsafe / platform / release:** fine on paper (no C, permissive, cross-platform), but the assembly burden and missing named-pipe support are disqualifying for the win32 control-socket shape.
- **Recommendation:** **Reject.** tokio covers every needed primitive natively; smol would add glue crates (more supply chain) for no responsibility removed.

### 3.3 Hand-rolled executor — **REJECT**

- **Replaced responsibility:** same.
- **Facts:** the worker needs timers (sync heartbeat analog, deadlines), signals (graceful stop), bounded channels (RS-05), named pipes, process reaping, and backpressure-aware framing. A hand-rolled executor would reimplement mio-level epoll/kqueue/IOCP and each platform's process/signal semantics — exactly the unsafe boundary RS-07 pushes into *approved separate crates*, not our host crates.
- **Recommendation:** **Reject.** The workspace's zero-dependency purity applies to the *pure* crates; the IO layer is where the stdlib/runtime dependency belongs.

## 4. Family 2 — JSON (settled in-repo; re-audited)

- **Decision recorded:** hand-rolled JSON in `vb-model::json` + `vb-config` (`js.rs` reimplements `JSON.stringify`/`ToString`/base64/`decodeURIComponent` coercion over `vb_model::json::{json_escape, json_number, Value}`). This is the M1-delivered surface; this report records it as the family decision rather than reopening it.
- **Rationale (documented in `vb-hash/Cargo.toml` header and `vb-config/src/lib.rs`, re-verified here):** serde_json is **not V8-compatible by default** — `Value` objects are BTreeMaps (sorted keys → wrong enumeration order for key-order-sensitive config hashing), `1e999` errors with `NumberOutOfRange` instead of parsing to `Infinity`, and float serialization uses ryu output (no `e+21` sign convention, different thresholds). Byte-for-byte compatibility with the TS oracle's config-generation/hash boundaries is the contract; these properties were verified via docs.rs/serde_json during M1.
- **Advisory re-audit (new this pass):** serde_json gained **three** advisories in December 2026 — RUSTSEC-2026-0649 (patched ≥1.0.157), RUSTSEC-2026-0650 (DoS, ≥1.0.157), RUSTSEC-2026-0659 (≥1.0.156). These do not change the V8-compatibility decision but strengthen it: the rejected alternative is now also advisory-churn-prone.
- **Unsafe / reproducibility / release:** hand-rolled = zero unsafe, zero deps, trivially reproducible. No release impact.
- **Recommendation:** **Keep as-is (no action).** Any future JSON dependency would need a V8-compatibility proof harness first (RS-11 justification burden).

## 5. Family 3 — HTTP/WebDAV (including XML)

### 5.1 Hand-rolled HTTP/1.1 server+client on tokio — **ADOPT**

- **Replaced responsibility:** `egress-proxy.ts`'s hand-rolled HTTP CONNECT + plain-HTTP forwarding, and the TS WebDAV server (`vb-share`). The pure state machines already exist as `vb-proxy`, `vb-share`, `vb-webdav`, `vb-sharefs`; only the tokio IO adapter is new.
- **API facts (verified):** the mux/proxy/forward surfaces are HTTP/1.1-only by construction — guest `davfs2` speaks HTTP/1.1 (`mux-protocol.md`, share docs), the proxy is a CONNECT + plain-forwarding endpoint, forwards are raw TCP-over-mux. tokio's `TcpListener`/`UnixListener`/named-pipe accept loops plus hand-rolled request/response framing (already pure logic candidates) cover this. `tokio-util` 0.7.20 (MIT, MSRV 1.85) provides `codec::Frame`/`Decoder` if framed parsing wants a standard shape — optional, defer.
- **Features:** none beyond tokio `net`/`io-util`; framing lives in pure crates.
- **Licensing/advisories:** zero new dependencies (the framing is ours). No advisories by construction.
- **Reproducibility / unsafe / platform / release:** all of the above; no C, no new supply chain.
- **Platform evidence:** identical transport set as §3.1; the guest side needs nothing new (davfs2 → guest mux relay `127.0.0.1:8081` → mux tunnel → host share server, exactly as the TS oracle does it).
- **Recommendation:** **Adopt.** The oracle's server shape is small and fixture-tested; a framework would add dependencies without removing responsibility.

### 5.2 hyper 1.13.1 — **HOLD**

- **Replaced responsibility:** would replace the hand-rolled HTTP parsing/serving if §5.1 proves insufficient.
- **API facts (verified):** hyper 1.13.1, MIT, MSRV 1.63; all features (`http1`, `http2`, `client`, `server`) default **off**; `server::conn::http1::Builder` + `with_upgrades()` yields `UpgradeableConnection`; the `upgrade` module covers HTTP/1.1 upgrades and CONNECT but the caller still sends methods/headers/statuses — i.e., hyper does not remove our protocol logic, it removes parsing robustness work.
- **Licensing/advisories:** 7 advisory-db entries, all pre-1.0 or early-1.x era (RUSTSEC-2016-0002, 2017-0002, 2020-0008, 2021-0020, 2021-0078/0079, 2022-0022), all patched far below current. `hyper-util` 0.1.22 (MIT, MSRV 1.85): zero entries. Transitive tree would add `h2` (4 advisories, latest RUSTSEC-2026-0258 patched ≥0.4.16 — h2 0.4.21 clears it), `http` 1.6.0 (2 ancient, patched ≥0.1.20), `httparse`, `http-body`.
- **Reproducibility / unsafe / platform / release:** no C; all permissive; three-platform. But the transitive tree is 5+ crates for a responsibility (HTTP/2, general-purpose server ergonomics) the product does not have.
- **Recommendation:** **Hold.** Revisit only if (a) the frozen guest ever needs HTTP/2, or (b) hand-rolled parsing fails adversarial fixtures. Not adopted now; RS-11 would demand justifying 5 crates against a state machine we already own.

### 5.3 tiny-http 0.12.0 — **REJECT**

- **Facts (verified):** last release 2022-10-06 (~4 years stale); MIT OR Apache-2.0; **no MSRV declared**; blocking (synchronous) API — does not compose with the async worker without `spawn_blocking` thread pools per connection; no async support planned upstream. RUSTSEC-2020-0031 (request smuggling) is patched ≥0.8.0, so 0.12.0 is not vulnerable to *that* advisory — the rejection rests on staleness, blocking design, and zero advisory maintenance response.
- **Recommendation:** **Reject.**

### 5.4 axum 0.8.9 — **REJECT**

- **Facts (verified):** axum 0.8.9, MIT, MSRV 1.80; zero advisory-db entries. But axum is a general web-framework (routing, extractors, tower middleware, serde integration) built on hyper; our server is a fixed-shape protocol endpoint (WebDAV verbs, CONNECT) with byte-exact oracle semantics. Nothing is removed that hand-rolled framing doesn't already own; the serde/tower stack would actively conflict with §4's no-serde JSON stance.
- **Recommendation:** **Reject.**

### 5.5 XML parsing — hand-rolled `vb-webdav` **ADOPT**; quick-xml **HOLD**; roxmltree **HOLD**; serde-xml-rs **REJECT**

- **Replaced responsibility:** PROPFIND/PROPPATCH/multistatus XML handling for the WebDAV share (TS oracle hand-rolls string-level XML).
- **Facts (verified):** the WebDAV surface we must speak to `davfs2` is small and fixed (PROPFIND depth handling, multistatus response, LOCK/UNLOCK surface per the TS server). Hand-rolled parsing is already fixture-tested against the oracle. Candidates, if hand-rolling fails the frozen-guest compatibility spike (§10.2):
  - **quick-xml 0.43.0** (MIT, MSRV 1.86, edition 2024, `default = []`; features `async-tokio`, `encoding`, `serde-types`, `serialize`, `overlapped-lists`, `escape-html`; pull-reader + writer). Advisory-db: 2 entries, RUSTSEC-2026-0194/0195 (DoS), patched ≥0.41.0 → 0.43.0 clears; **pin ≥0.41.0 if ever adopted.**
  - **roxmltree 0.21.3** (MIT OR Apache-2.0, MSRV 1.60; read-only tree parse, **zero unsafe, zero dependencies**, no writer). Zero advisory-db entries. Writer-less, which fits response *generation* poorly but fits *parsing* guest/client XML fine.
  - **serde-xml-rs 0.8.2** (MIT, no MSRV declared) — derive-macro binding of XML to Rust structs; rejected because our wire compatibility is byte/quirk-level against davfs2 and the TS oracle, and macro-generated (de)serialization hides exactly the control we need. Zero advisory-db entries, but that is not the issue.
- **Recommendation:** **Keep hand-rolled (adopt status quo).** Hold quick-xml/roxmltree as fallbacks with the pins above; reject serde-xml-rs. The frozen-guest WebDAV spike (§10.2) is the trigger that would force a fallback decision.

## 6. Family 4 — TLS/X.509

### 6.1 rustls 0.23.49 + tokio-rustls 0.26.6 + rcgen 0.14.12 (+ rustls-pemfile 2.2.0) — **ADOPT**

- **Replaced responsibility:** `egress-proxy.ts`'s `ensureMitmCa`/`ensureLeafCertificate` (pure-Node `selfsigned` 5.5.0 + `@peculiar/x509` 2.1.0: persistent CA across restarts, leaf generation, MITM termination/re-encryption) and upstream TLS client verification.
- **API facts (verified):**
  - **rustls 0.23.49** (2026-12-11; Apache-2.0 OR ISC OR MIT; MSRV 1.71). Default features: `aws_lc_rs`, `logging`, `prefer-post-quantum`, `std`, `tls12`. Normal deps: `once_cell`, `rustls-pki-types`, `rustls-webpki` ^0.103.14, `subtle`, `zeroize`; optional `aws-lc-rs` ^1.18 / `ring` ^0.17 (feature-gated), `brotli`/`zlib-rs` (compression — **do not enable**, see advisories). 0.24.0-dev.4 exists but is **dev-only** (edition 2024, MSRV 1.85) with a provider split into `rustls-aws-lc-rs`/`rustls-ring` crates and mandatory explicit provider at `ClientConfig`/`ServerConfig` — not adoptable while dev.
  - **tokio-rustls 0.26.6** (2026-09-28; MIT OR Apache-2.0; MSRV 1.71): normal deps `rustls ^0.23.27` + `tokio ^1.0` — the standard rustls-over-tokio stream integration; compatible with both pins above.
  - **rcgen 0.14.12** (2026-12-07; MIT OR Apache-2.0; MSRV 1.88; rustls-org first-party): defaults `crypto`, `pem`, `ring`; API `CertificateParams`, `BasicConstraints::Ca`, `self_signed`, `Issuer::new`, `signed_by`, `Pem` output — the direct analogue of the TS `selfsigned` CA/leaf flow. Has an `aws_lc_rs` feature (master 0.15.0 — unreleased — defaults to it).
  - **rustls-pemfile 2.2.0** (Apache-2.0 OR ISC OR MIT): PEM parsing for loading **existing** CA/key material — required by NET-02 continuity (§10.1).
- **Backend alignment decision:** rustls default provider is `aws_lc_rs` (→ `aws-lc-rs` 1.20.0 → `aws-lc-sys` ^0.48.0) while rcgen defaults to `ring`. Two viable configurations: (a) accept both backends in the tree, or (b) align everything on aws-lc via rcgen's `aws_lc_rs` feature. **Recommend (b)** — one C backend to inventory and build-test — with (a) as fallback if the aws-lc build proves painful on any target (§10 build matrix). Non-FIPS aws-lc-sys needs only a C/C++ compiler (universal pre-generated bindings; no CMake/Go/bindgen); FIPS mode would need CMake+Go and is out of scope.
- **Licensing/advisories (verified against advisory-db, 2026-12-23):**
  - rustls: 7 entries — RUSTSEC-2024-0336 (≥0.23.5), 2024-0399 (≥0.23.18), 2026-0285 (≥0.23.45), 2026-0346 (**Debug output leaks TLS secrets** — RS-08: never Debug-log session values; ≥0.23.46), 2026-0347 (ECH; ≥0.23.46), 2026-0348 (brotli 1 GiB DoS, non-default feature; ≥0.23.46), 2026-0349 (key-share downgrade; ≥0.23.46). **Pin ≥0.23.49** clears all; keep `brotli`/`zlib` features off.
  - aws-lc-sys: **5 entries, all 2026** — RUSTSEC-2026-0044 (X.509 name-constraint bypass, patched ≥0.39.0), 2026-0045 (AES-CCM timing side-channel, ≥0.38.0), 2026-0046 (PKCS#7 certificate verification bypass, ≥0.38.0), 2026-0047 (PKCS#7 signature verification bypass, ≥0.38.0), 2026-0048 (CRL revocation bypass, ≥0.39.0). aws-lc-rs 1.20.0 requires `aws-lc-sys ^0.48.0` → **all patched**, but this is the highest-churn area of the proposed tree: pin the lockfile and re-audit on every rustls/aws-lc update. (aws-lc-rs itself: zero entries.)
  - rustls-webpki (rustls transitive, ^0.103.14): 6 entries, latest RUSTSEC-2026-0382 patched ≥0.103.16 → resolver picks a patched 0.103.x; same re-audit rule.
  - ring 0.17.14 (only if configuration (a)): RUSTSEC-2025-0009 (AES panic, CVE-2025-4432, patched ≥0.17.12 — cleared), plus informational RUSTSEC-2025-0007 ("*ring* is unmaintained — security maintenance only") and 2025-0010 (pre-0.17 unmaintained), both unpatched/no-fix. The "security maintenance only" status is a further reason to prefer aws-lc alignment.
  - tokio-rustls: single old entry (RUSTSEC-2020-0019, patched ≥0.12.3 <0.13.0) — 0.26.6 unaffected. rcgen, rustls-pemfile, once_cell (≥1.0.1 cleared), subtle, zeroize, rustls-pki-types: zero entries.
- **Reproducibility:** aws-lc-sys compiles C at build time (pre-generated bindings, no CMake for non-FIPS) — a C/C++ compiler becomes a build prerequisite on all three platforms; this is the main reproducibility cost and belongs in the §10 build matrix. ring is also C/asm. rustls/tokio-rustls/rcgen themselves are pure Rust.
- **Unsafe boundaries (transitive):** `aws-lc-sys` (C/asm, the largest), optionally `ring` (C/asm); everything else in the tree is safe Rust. RS-07 inventory entry: the worker host crates remain `forbid`; the C boundary is dependency-level.
- **Platform evidence:** rustls is the reference pure-Rust TLS stack, three-platform first-class; aws-lc-rs ships pre-generated bindings for x86_64/aarch64 Linux/macOS/Windows (non-FIPS). The guest side is unchanged: the frozen Ubuntu 24.04 guest verifies MITM leaves with its own OpenSSL — **compatibility of rustls-issued leaves (and the `prefer-post-quantum` default) with the guest's OpenSSL 3.x is spike work (§10.1), not assumed.**
- **Release impact:** all permissive (Apache-2.0/ISC/MIT; aws-lc-sys additionally carries an OpenSSL-derived clause in its `ISC AND (Apache-2.0 OR ISC) AND OpenSSL` triple license — still permissive, recorded for completeness). No copyleft. Signing/notarization blockers unchanged (QEMU/Electron-level, independent).
- **Recommendation:** **Adopt** rustls 0.23.49 (pinned floor) + tokio-rustls 0.26.6 + rcgen 0.14.12 + rustls-pemfile 2.2.0, default features minus compression, backend aligned on aws-lc where rcgen allows. CD-15 holds: no production TLS-verification bypass; NET-02 continuity is spike-gated (§10.1).

### 6.2 rustls 0.24 (provider-split crates) — **HOLD**

- **Facts (verified):** 0.24.0-dev.4 is the only 0.24 release; dev-only, edition 2024, MSRV 1.85; requires explicit provider (`rustls-aws-lc-rs`/`rustls-ring`) at config construction.
- **Recommendation:** **Hold** until 0.24 stable; the 0.23 API is stable and the migration is mechanical when it lands.

### 6.3 openssl / native-tls bindings — **REJECT**

- **Replaced responsibility:** the alternative TLS backend (system OpenSSL).
- **Facts (verified):** `openssl` 0.10.83 crate (Apache-2.0, MSRV 1.80) binds **system** OpenSSL (Homebrew/vcpkg/pkg-config discovery) or vendored OpenSSL (needs C compiler + perl + make). Advisory-db: **18 entries**, including 2026 ones (RUSTSEC-2026-0463/0473/0474/0475/0476/0477/0478/0479, patched ≥0.10.78–0.10.80) — the crate tracks OpenSSL's CVE churn continuously.
- **Why rejected (architecture, not advisories):** conflicts with the project's "bundle, don't assume" rule and reproducible self-contained distribution — a system-OpenSSL dependency varies per host OS and breaks the pinned, relocatable worker story; the TS oracle deliberately chose pure-Node cert generation (`selfsigned`, no openssl binary) for the same reason. The 18 advisories are the symptom; the distribution model is the disease.
- **Recommendation:** **Reject.**

## 7. Family 5 — Hashing (settled in-repo; re-audited)

- **Decision recorded:** `vb-hash` with `sha2 = "0.10"` — the workspace's only third-party dependency at spike date, then in a deliberately detached standalone package (empty `[workspace]`; RS-11 justification documented in its manifest header; since adopted as a normal workspace member). SHA-256 is the hash primitive both TS oracles use (`crypto.createHash("sha256")`); API (`Sha256::new/update/finalize` over `Digest`) verified via docs.rs during M1. Hex encoding, JSON parsing, key ordering, number formatting, escaping are hand-rolled (see §4).
- **Advisory re-audit (new this pass):** sha2 has exactly one advisory-db entry — RUSTSEC-2021-0100 (AVX2 backend miscomputed long-message digests; affects **0.9.7 only**, patched ≥0.9.8). The 0.10 pin is **unaffected**. No advisories found for `digest`/`crypto-common`/`subtle`/`block-buffer` in the database at spike date (`subtle` appears only as a rustls transitive, zero entries).
- **Upgrade candidate:** sha2 0.11.3 exists (MIT OR Apache-2.0, MSRV 1.88) — API churn with no compatibility gain for byte-exact oracle work; the existing fixture suite pins behavior. **Defer** any 0.10→0.11 move; it is not a spike blocker.
- **Unsafe / reproducibility / release:** sha2 is pure Rust (no C); zero unsafe; trivially reproducible. No release impact.
- **Recommendation:** **Keep as-is.** RS-11 audit at adoption covers the pin; no action this spike.

## 8. Family 6 — Process/pipe APIs

### 8.1 tokio::process + tokio::net::unix + tokio::net::windows::named_pipe — **ADOPT**

- **Replaced responsibility:** the TS worker's process management (`spawn`/detached QEMU children, orphan reaping, `worker-main.ts` early-socket queue and stale-rebind logic) and control-socket addressing (`sock.ts`: POSIX `AF_UNIX` vs win32 named pipe `\\.\pipe\valencebox-<sha256(runtimeDir.toLowerCase()).hex[0:16]>-<name>` with `FILE_FLAG_FIRST_PIPE_INSTANCE` lock semantics).
- **API facts (verified):**
  - `tokio::process` (feature `process`): `Command`/`Child`, `kill_on_drop`, async `wait`/reaping — the mechanism for QEMU child lifetime and the M2/M3 win32 lifetime spike (§10.3).
  - `tokio::net::unix` (feature `net`, Unix-only): `UnixListener`/`UnixStream` — async-native equivalent of `std::os::unix::net` (std `UnixListener` stable since 1.70.0 per doc.rust-lang.org, but blocking; using it inside the async worker would force `spawn_blocking` per connection).
  - `tokio::net::windows::named_pipe` (feature `net`, Windows-only): `ServerOptions` with **`first_pipe_instance(bool)`** mapping to `FILE_FLAG_FIRST_PIPE_INSTANCE` (the exact lock semantics `sock.ts` relies on), `NamedPipeServer`/`NamedPipeClient`, `PipeInfo`, `PipeEnd`/`PipeMode`. Server + client covered in one crate.
  - Windows QEMU chardev is loopback **TCP** per `mux-protocol.md` — covered by `tokio::net::TcpListener`/`TcpStream`; no pipe needed for the QEMU channel on win32.
- **Licensing/advisories:** inherits tokio's (see §3.1); the named-pipe module's FFI goes through `windows-link` 0.101 (MIT OR Apache-2.0, MSRV 1.85, zero advisory-db entries).
- **Reproducibility:** no C compiler beyond what tokio/mio already need; deterministic.
- **Unsafe boundaries (transitive):** `windows-link` (small FFI), `mio` (IOCP), `libc` (waitpid/reaping internals) — dependency-level; host crates stay `forbid`.
- **Platform evidence:** POSIX Unix sockets and win32 named pipes are exactly the two control-socket shapes the oracle implements; process reaping semantics per platform are tokio's documented responsibility.
- **Release impact:** none beyond tokio's.
- **Recommendation:** **Adopt** as the single process/pipe layer.

### 8.2 Third-party named-pipe crates — **REJECT**

- **Facts (verified on crates.io at spike date):** `tokio-named-pipes` is **not on crates.io**; `mio-named-pipes` 0.1.7 (2020), `named_pipe` 0.4.1 (2019), `windows-named-pipe` 0.1.0 (2017), `winpipe` 0.1.1 (2024), `win-pipes-sys` 0.1.1 (2026, tiny), `hyper-named-pipe` 0.1.1 (2026, client-only).
- **Recommendation:** **Reject all.** tokio's built-in module covers server+client with the required first-instance lock semantics; every alternative is stale, niche, or client-only — adding one would be RS-11 unjustifiable.

### 8.3 std::os::unix::net — **HOLD (fallback only)**

- **Facts:** stable since 1.70.0; blocking API; does not integrate with the async runtime without `spawn_blocking`.
- **Recommendation:** **Hold** as the fallback if the runtime choice ever changes; not adopted alongside tokio.

### 8.4 windows-sys / windows 0.101.0 — **HOLD**

- **Facts (verified):** MIT OR Apache-2.0, MSRV 1.85; zero advisory-db entries. Needed only if the win32 pipe **ACL/DACL** hardening (the Windows analogue of POSIX 0600, which `worker-main.ts` notes `chmod` cannot do on pipes) turns out to require `CreateNamedPipe` security attributes beyond tokio's `ServerOptions` surface — that determination is spike work (§10.3).
- **Recommendation:** **Hold**; add only if the spike proves tokio's surface insufficient, with the narrowest feature set possible.

## 9. Advisory pins and lockfile policy (RS-11)

Verified floors, to be recorded as exact pins in the first lockfile that contains them:

| Crate | Pin floor | Reason (advisory-db, 2026-12-23) |
|---|---|---|
| tokio | ≥ 1.55.0 | RUSTSEC-2026-0384 (1.54.0-only UAF), -0386, 2025-0023 |
| rustls | ≥ 0.23.49 | RUSTSEC-2026-0285/0346/0347/0348/0349 |
| aws-lc-sys (via aws-lc-rs 1.20.0) | ≥ 0.48.0 (transitive) | RUSTSEC-2026-0044…0048 all patched ≤0.39.0 |
| rustls-webpki (transitive) | resolver picks ≥ 0.103.16 | RUSTSEC-2026-0382 and earlier |
| tokio-rustls | 0.26.6 | only old RUSTSEC-2020-0019 (pre-0.13) |
| quick-xml (hold; if adopted) | ≥ 0.41.0 | RUSTSEC-2026-0194/0195 |
| ring (hold; config (a) only) | ≥ 0.17.12 | RUSTSEC-2025-0009 |
| sha2 | 0.10 (unchanged) | RUSTSEC-2021-0100 affects 0.9.7 only |
| serde_json | not adopted | RUSTSEC-2026-0649/0650/0659 + V8 incompatibility (§4) |
| tiny-http | not adopted | stale (2022), blocking, no MSRV (§5.3) |
| openssl crate | not adopted | 18 advisories; system-OpenSSL dependency violates bundle-don't-assume (§6.3) |

Policy: lockfile committed with every dependency addition (RS-11); advisory-db re-audit on every update, with extra attention to aws-lc-sys and rustls-webpki (2026 churn); `brotli`/`zlib` rustls features and `tokio_unstable` cfgs permanently off.

## 10. Required runtime spikes (§8 / PLAN.md §8 "Spike timing")

This report is desk verification. Each spike below gets an owner at implementation kickoff, a bounded output, and blocks the named milestone **before** the implementation its result can invalidate. What §3–§8 pre-answers versus what the spike must prove:

1. **CA/key read + trust continuity without production TLS bypass** — blocks **M4 egress/TLS design**. (NET-02, CD-15.)
   - *Pre-answered here:* rustls 0.23.49 + rustls-pemfile 2.2.0 can load existing PEM CA/key material (API verified); no verification bypass is needed by design (CD-15).
   - *Spike must prove:* the **existing** on-disk CA/key fixtures load and work end-to-end; the frozen guest's trust store accepts the rustls-generated CA; rustls-issued MITM leaves verify under the guest's OpenSSL 3.x — including whether the `prefer-post-quantum` rustls default is compatible or must be relaxed for the guest-facing listener (frozen Ubuntu 24.04 guest OpenSSL predates hybrid PQ key shares).
2. **Frozen-guest WebDAV method/path compatibility** — blocks **M4 share substitution**.
   - *Pre-answered:* hand-rolled HTTP/1.1 + XML decision (§5); davfs2 speaks HTTP/1.1.
   - *Spike must prove:* real `davfs2` mount against the Rust share server passes the method/path fixture corpus (PROPFIND depth semantics, LOCK surface, error shapes) that the TS server passes.
3. **Windows lock/pipe + QEMU process lifetime** — blocks **M2/M3 win32 shapes**.
   - *Pre-answered:* tokio named-pipe `first_pipe_instance` maps to `FILE_FLAG_FIRST_PIPE_INSTANCE` (§8.1); pipe naming scheme from `sock.ts`.
   - *Spike must prove:* first-instance lock + stale-rebind behavior against the real worker-main.ts semantics on Windows; **ACL/DACL protection replacing POSIX 0600** (does tokio's surface suffice, or is windows-sys needed — §8.4); QEMU child lifetime/reaping on win32 (job-object behavior, orphan cases).
4. **Real guest mux interoperability/backpressure** — blocks **M4 mux supervision**.
   - *Pre-answered:* framing is pure (`vb-mux`), protocol documented (`mux-protocol.md`); tokio supplies the transport.
   - *Spike must prove:* Rust host channel ↔ real `guest-mux` daemon interop with bounded backpressure (RS-05) under load, including the win32 loopback-TCP chardev shape.
5. **Native package relocation/direct launch** — blocks **M5 packaging**.
   - *Pre-answered:* no runtime Node dependency by design; injected `Paths` pattern; rustls/aws-lc add a C-compiler build prerequisite (§6.1) that packaging must satisfy.
   - *Spike must prove:* staged worker binary launches from a relocated root on all three platforms without Node/Electron; resource/image path precedence intact.

**Build matrix required by §6.1/§10.5 (spike-time, all three platforms × x86_64/aarch64):** aws-lc-sys vs ring compile check; MSRV 1.93.1 compile of the chosen tokio feature set; unsafe inventory of the resolved tree written up per RS-07 (dependency-level exposure list: mio, socket2, windows-link, libc, aws-lc-sys, [ring if config (a)]).

**Deferrable (explicitly not spike blockers):** exact tokio feature-subset tuning; HTTP/2 (guest is HTTP/1.1); brotli/zlib (off); rustls 0.24 provider crates (dev-only); post-quantum tuning beyond the guest-compat check in spike 1; sha2 0.10→0.11 upgrade; quick-xml/roxmltree adoption (only if spike 2 fails hand-rolled XML); hyper adoption (only if §5.1 hits adversarial-fixture failures); windows-sys adoption (only if spike 3 proves the need).

## 11. Summary of recommendations

| Family | Decision | Crate(s) | Status |
|---|---|---|---|
| Async runtime | Adopt tokio feature-minimal | tokio 1.55.0 (≥1.55.0 floor) | adopt; smol/hand-rolled rejected |
| JSON | Keep in-repo hand-rolled | vb-model::json, vb-config | settled; serde_json rejected (+3 Dec-2026 advisories) |
| HTTP | Keep hand-rolled on tokio | (none new; tokio-util optional hold) | hyper hold; tiny-http/axum rejected |
| WebDAV/XML | Keep hand-rolled vb-webdav | (none new) | quick-xml/roxmltree hold (pins noted); serde-xml-rs rejected |
| TLS/X.509 | Adopt rustls stack | rustls 0.23.49, tokio-rustls 0.26.6, rcgen 0.14.12, rustls-pemfile 2.2.0 | openssl rejected; 0.24 hold; aws-lc/ring alignment = spike build matrix |
| Hashing | Keep in-repo vb-hash | sha2 0.10 (only dep at spike date) | settled; only advisory affects 0.9.7; 0.11 upgrade deferred |
| Process/pipes | Adopt tokio process/unix/named-pipe | tokio (same pin) | third-party pipe crates rejected; std unix-socket + windows-sys hold |

No dependency is added to any manifest by this report. Locking happens in the first implementation PR per RS-11, with the §9 pins and the §10 spike gates respected.

## 12. What this report does not claim

- No runtime behavior was executed: no TLS handshake, no davfs2 mount, no named-pipe lock test, no QEMU launch. Those are §10 spikes.
- "No advisories" means zero advisory-db entries for that package name at 2026-12-23; it is not an audit and not a guarantee.
- Licensing statements reflect crates.io/repo declarations at spike date; the workspace's own `UNLICENSED` placeholder remains a separate decision.
- The MITM design remains un-audited (per `sandbox/HARDENING.md`); adopting rustls changes the implementation substrate, not the security-audit status.

## 13. Sources (accessed 2026-12-23)

- crates.io API: `rustls`, `tokio`, `tokio-rustls`, `tokio-util`, `rcgen`, `rustls-pemfile`, `aws-lc-rs` 1.20.0 dependency record, `quick-xml`, `roxmltree`, `serde-xml-rs`, `hyper`, `hyper-util`, `axum`, `tiny_http`, `openssl`, `windows-sys`, `smol`, `mio`, `sha2`, named-pipe crate search results — versions, licenses, `rust_version`, published features, release dates, normal-dependency records.
- rustsec/advisory-db (git clone, `crates/` layout): full per-crate greps for tokio, rustls, tokio-rustls, rustls-webpki, rustls-pki-types, aws-lc-rs, aws-lc-sys, ring, quick-xml, roxmltree, serde-xml-rs, serde_json, tiny_http, openssl, hyper, hyper-util, smol, axum, windows-sys, once_cell, subtle, zeroize, mio, socket2, windows-link, libc, httparse, h2, http, sha2, digest-family.
- docs.rs / official docs via Context7: tokio feature graph and `net`/`process`/`windows::named_pipe` modules (`ServerOptions::first_pipe_instance`), rustls 0.23 config/provider defaults and README (0.24 provider split), rcgen API surface, quick-xml feature list, std `os::unix::net` stability (1.70.0).
- In-repo oracles (read-only): `sandbox/src/core/egress-proxy.ts`, `sandbox/src/core/sock.ts`, `sandbox/src/core/worker-main.ts`, `sandbox/docs/mux-protocol.md`, `sandbox/HARDENING.md`.
- `docs/rewrite/ARCHITECTURE.md` §8, `docs/rewrite/PLAN.md` §8 + M1–M6 rows, `docs/rewrite/contracts.md` (CD-15, NET-02), `docs/rewrite/RUST-STANDARDS.md` (RS-04/05/07/08/11).