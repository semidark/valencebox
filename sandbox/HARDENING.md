# Sandbox hardening — current implementation notes

These notes describe isolation-relevant behavior in the current QEMU source and
assertions present in current tests. They are **not a security audit**, a proof of
confinement, or a claim that all hardening work is complete. Source and test files
were inspected for this docs-only update. `test:unit`, `test:share`, and
`test:egress` passed, as did `tsc --noEmit -p .`. No integration tests, builds,
UI tests, or VM boots were run. Passing those suites does not validate the
uncovered guarantees discussed below. Paths are relative to `sandbox/`. Unless a
bullet says otherwise, every claim here is about this TypeScript implementation;
the native Rust rewrite in `../engine-rs/` is a separate implementation, and
where a capability is TypeScript-only that is called out explicitly (see
"MITM and credentials", which now covers both implementations).

## Filesystem boundary and renderer

- **No QEMU filesystem passthrough, but there is a guest WebDAV mount.**
  `src/main/qemu.ts` attaches root and workspace qcow2 images through virtio-blk;
  it does not configure 9p/virtfs or another host-directory passthrough device.
  `guest/usr/local/libexec/mount-share.sh` formats `/dev/vdb` as ext4 only when
  `blkid` finds no filesystem, then mounts it at `/workspace`.
  `guest/usr/local/libexec/workspace-sync.sh` separately mounts the host HTTP
  WebDAV share with davfs at `/host-workspace`, and unison mirrors it into the
  native `/workspace` working tree. Thus “no filesystem passthrough” does not
  mean “no live network filesystem mount” or “no host-file access.”
- **Host share root and traversal test scope.** `src/main/http-share.ts` passes
  `workspaceDir` as the Nephele `FileSystemAdapter` root, binds the plain-HTTP
  server to `127.0.0.1`, and uses Basic authentication with username `valence`
  and a random per-instance token. The guest reaches it at `127.0.0.1:<relay>`
  through the mux tunnel. `test/share.test.ts` contains auth and WebDAV CRUD assertions, raw
  traversal PUT/GET error assertions, and checks that selected encoded PUT
  paths do not create the specified files/directories outside the share root.
  Encoded paths are not all required to return errors. These are selected path
  traversal cases, **not proof of symlink confinement** or arbitrary-host-path
  isolation; the test does not exercise symlinks or filesystem races. The share
  wrapper delegates filesystem handling to the adapter rather than implementing
  a separate realpath/symlink confinement check.
- **Boot assertion scope.** `test/boot.test.ts` starts a real host WebDAV share
  and verifies `/workspace` is `/dev/vdb` ext4, root login, active `mount-share` /
  `workspace-sync` units, the fw_cfg share-config read, **bidirectional**
  host↔guest file-sync round-trips, and recursive metadata-sidecar checks.
  `test/boot:strict` additionally runs under strict containment
  (`-nic none`) and exercises the mux tunnel, share-over-tunnel sync, the
  transparent proxy and Fake-DNS, and SSH over a mux forward. These are
  functional round-trip checks, not proof of crash-safety, disconnect-recovery,
  or unlimited durability; snapshot save/restore is unimplemented.
- **Renderer Node isolation is configured; Electron's renderer sandbox is not.**
  `src/main/main.ts` sets `contextIsolation: true` and `nodeIntegration: false`,
  but explicitly sets `sandbox: false` for the preload. `src/main/preload.ts`
  exposes the typed `window.sandbox` IPC surface (terminal, status, clipboard,
  balloon, and snapshot calls). This is not a claim of Chromium OS-level
  renderer sandboxing or a review of the IPC boundary.
- **Guest sessions run as root.** `guest/Dockerfile` configures root serial
  auto-login and root SSH key access; `guest/etc/systemd/system/pty-daemon.service`
  uses `User=root`. A non-root build user and capability reduction remain
  follow-ups, not implemented confinement to `/workspace`.

## Network and proxy policy

- **Strict containment mediates all guest egress by construction,
  not by convention — and is the only mode.** The VM always boots with
  `-nic none`: there is no SLIRP device, no guest NIC, and therefore no UDP or
  ICMP path at all. The only guest↔host channel is the virtio-serial mux
  tunnel (`src/main/mux-channel.ts` + `guest/guest-mux/`), whose streams are
  injected into `EgressProxy` / `HttpShare` (protocol in `docs/mux-protocol.md`,
  architecture and verification scope in `docs/NET-CONTAINMENT.md`).
  Non-proxy-aware guest TCP clients are steered through the same `EgressProxy`
  policy via Fake-DNS (`127.0.0.1:53`, `198.18.0.0/15`), a default route over
  guest `lo`, and netfilter `OUTPUT REDIRECT` to `valencebox-mux` (`127.0.0.1:3129`,
  `SO_ORIGINAL_DST` → `tproxy:<host>:<port>` → `injectTransparentConnection`);
  raw-IP connects are evaluated strictly as IP literals (TLS SNI is not trusted
  for policy).
  `protocol: "udp"` port forwards are rejected at config load. The tunnel is
  **not** a guest-compartment boundary: a compromised root guest can open
  arbitrary mux streams either way — host policy (allowlist/denylist/ports,
  rate limits) at `EgressProxy` is the enforcement point, and the guest can
  only reach the two services the host routes. `test:boot:strict` asserts the
  no-NIC state, daemon liveness, share-over-tunnel sync, a proxied HTTP round
  trip, and SSH over a host-initiated mux forward on microvm/KVM and pc/TCG.
- **The legacy SLIRP mode was deleted** (design P1): there is no
  `egress.enforce` opt-out, no `-netdev user` emission, and no platform
  fallback. Configs that still set `enforce`/`listenPort`/`listenHost` fail at
  config load instead of booting a less-contained network.
- **WebDAV is separate from the egress proxy.** `NO_PROXY`/`no_proxy` includes
  `127.0.0.1,localhost,::1`. The share and proxy are separate HTTP
  servers. This configures proxy bypass for cooperating clients accessing the
  local relays; it is not an isolation mechanism — the guest has no NIC, so
  every external request reaches the host through the tunnel regardless of
  these variables. The proxy's host-side TCP listener is always `127.0.0.1`
  (not configurable), like the loopback share.
- **Basic proxy authentication, not bearer authentication.** `main.ts` generates
  a per-start token using `generatePlaceholder()` (`psbx-sec-` plus 12 random
  bytes as hex). `qemu.ts` delivers proxy port/token and `ENV=placeholder`
  mappings via kernel cmdline. `EgressProxy.authenticate()` accepts
  `Proxy-Authorization: Basic <base64(username:token)>`, compares the password
  token, and does not validate the username. Missing/bad credentials produce
  407 when a token is configured; an empty runtime token disables auth. The
  helper uses `timingSafeEqual` for equal-length tokens; this is not a verified
  timing-attack-resistance claim. Integration assertions cover valid, missing,
  and wrong tokens, not a timing analysis.
- **Host and port checks are separate.** `hostAllowed()` implements normalized
  target-host matching, exact/wildcard patterns, and deny priority under
  allowlist/denylist policies. Policy `"none"` returns true before consulting
  either host list; `allowAll: true` bypasses host filtering in both outer
  request handlers. **Neither bypasses `allowPorts`**, authentication, or the
  applicable limits. CONNECT and forward handlers reject ports outside a
  nonempty `allowPorts`; an empty array disables port filtering. `main.ts`
  defaults to policy `"none"`, `allowAll: false`, and ports `[80, 443]` even
  when `egress` is absent. That default is open host policy at the proxy, not
  unrestricted proxy ports and not a network restriction.
  `test/egress-proxy.unit.ts` contains host-policy/normalization assertions;
  integration tests contain CONNECT host allow/deny assertions. Port enforcement
  and bypass semantics above are source observations, not a claim of dedicated
  test coverage for all combinations.
- **Host forwards default to loopback.** `src/core/port-forwards.ts` defaults each `hostIp` to
  `127.0.0.1`; explicit overrides can expose the listener on another interface.
  Forwards are host listeners bridged over the mux tunnel, not QEMU arguments.
  `main.ts` defaults to SSH host port 2222 → guest port 22; `portForwards: []`
  disables forwards. `test/config.unit.ts` asserts the default and empty-list
  resolution; UDP forwards are rejected at validation.
- **Limits exist, with a connection accounting gap.** `main.ts` defaults
  `maxConnections` to 256 and `rateLimitPerMin` to 0 (off).
  `EgressProxy.trackConnection()` increments the count and rejects over-limit
  sockets with a 503 write/destroy, but returns **before registering the close
  decrement** on those rejected sockets. The counter therefore retains those
  increments; this is a source-level accounting gap, not a tested exhaustion
  exploit. `testMaxConnectionLimit` asserts one over-limit 503, not subsequent
  count recovery. Per-client-IP rate buckets count outer requests/CONNECTs
  and return 429 above the configured limit; the MITM inner request handler
  does not apply that check per inner request. `testRateLimit` asserts a third
  outer HTTP request is limited when the limit is two.

## MITM and credentials

**Scope of this section: the TypeScript implementation in `sandbox/` is the
behavioral oracle; since the 2026-12 MITM port, every capability below is also
implemented in the native Rust runtime (`engine-rs/`), without a security
audit.** The native implementation lives in
`engine-rs/crates/vb-egress-io/src/certs.rs` (CA + leaf issuance, persistence)
and `engine-rs/crates/vb-egress-io/src/mitm.rs` (TLS termination, rewriting,
re-encryption, response sanitization), driven by `vb-workerd/src/main.rs` and
`src/assembly.rs` (config + secret resolution, kernel cmdline placeholders,
CA fw_cfg delivery). The earlier fail-closed rejection of `enableMitm: true`
and nonempty `secrets` at config load (2026-12-24 review H1/R3) was superseded
by this work: `vb-egress/src/config.rs` now accepts both knobs and the worker
plumbs them through (see `accepts_enable_mitm` / `accepts_nonempty_secrets`
in `vb-egress/tests/config.rs`). Bullets below hold in both implementations
unless marked TS-only or native-only. These are implementation observations,
not an audit and not a guest-trust proof.

- **Optional CONNECT interception uses a persistent CA.** With
  `enableMitm: true`, CONNECT to a declared secret host is TLS-terminated;
  other CONNECT traffic is an opaque TCP tunnel. MITM defaults off. Both
  implementations keep a persistent CA: TS under application
  `userData/mitm-ca/`, native under `<state-dir>/mitm-ca` (overridable via
  `hostCfg.mitmCaDir`) — not an ephemeral per-session CA. New cert/key files
  use modes 0644/0600, directory 0755; existence of both files selects reuse,
  and the native test asserts the reloaded cert and key are byte-identical
  across restarts. Leaves are cached under `mitm-ca/certs/` by normalized-host
  hash (native: `sha256(normalizedHost)`, `<hash>.pem` + `.key`).
  TS runtime generation uses `selfsigned` / `@peculiar/x509`; the native
  runtime uses rcgen + rustls (pinned `rcgen 0.14.12`, `rustls 0.23.49`,
  `tokio-rustls 0.26.6`, `rustls-pemfile 2.2.0`), never a host `openssl`
  subprocess. Integration assertions cover issuance, leaf SAN shape (IP
  literal ⇒ IP SAN, else DNS — TS `isIpAddress`), and `openssl verify` of an
  issued leaf, which skips itself when `openssl` is absent; the fixture
  helper still invokes `openssl` for its upstream. These are not evidence of
  audit-grade crypto.
- **Guest CA delivery and trust are setup behavior, not a tested guest
  guarantee (no parity claim).** QEMU entry `opt/org.valencebox.mitm-ca` is
  read at `/sys/firmware/qemu_fw_cfg/by_name/opt/org.valencebox.mitm-ca/raw`.
  `mount-share.sh` installs it as
  `/usr/local/share/ca-certificates/valencebox-mitm.crt`, attempts
  `update-ca-certificates` (failure is tolerated), and configures
  `NODE_EXTRA_CA_CERTS`. Native fw_cfg precedence matches the TS oracle:
  `egress.guestCaFile` wins; otherwise the proxy's own MITM CA cert is
  delivered as `<runtimeDir>/mitm-ca.pem` (0600). No real guest has been
  booted against the native leaf/CA to verify trust-store acceptance; that
  proof belongs to a future guest-trust spike.
- **Secret placeholder replacement is header- and body-scoped.** `resolveSecrets()`
  validates env names and resolves `value` > `fromFile` > `fromEnv`; guest boot
  receives placeholders, not those resolved values (native:
  `secret_placeholders_arg` renders `ENV=placeholder,ENV=placeholder` on the
  kernel cmdline; an empty secret list emits no `valencebox.secrets=` at all).
  `rewriteHeaders()` checks each encountered placeholder against that secret's
  declared hosts and fails with `PlaceholderViolation` on mismatch (native:
  403 fail-closed before any upstream byte, including a body violation that
  aborts the upstream connection mid-body). The TS oracle injects exclusively
  into request headers; the native driver additionally rewrites placeholders
  in **streamed request bodies** with a chunk-boundary-split-aware rewriter
  (native-only extension — framing consequences below). Both MITM and
  plain-HTTP forwarding call `rewriteHeaders()`. Opaque tunnels and CONNECT
  bypasses do not provide global placeholder scanning. Do not infer that
  every unauthorized placeholder use returns 403, or that real credentials
  can never reach a guest.
- **Native request-body framing rules (native-only).** Only
  Content-Length-framed guest bodies are relayed; guest
  `transfer-encoding: chunked` request bodies fail closed with 501
  (the TS oracle pipes chunked bodies through). Because the rewritten body
  length can differ, the guest's Content-Length is stripped and bodies are
  re-framed upstream as `transfer-encoding: chunked` with a terminating
  `0\r\n\r\n` and `connection: close`. One request per TLS connection; no
  keep-alive reuse upstream or back to the guest. The response body is
  relayed raw (no response-body rewriting in either implementation).
- **Plain HTTP requests inspect headers and inject real secrets, even with MITM disabled.**
  `forwardRequest()` runs `forwardRequestWithSecrets()` for plain HTTP requests;
  that path validates placeholders and forwards
  rewritten credentials via `http.request`, in plaintext to the upstream.
  Request bodies are streamed via `req.pipe()` without buffering; chunked transfer
  encoding is supported on both HTTP and HTTPS MITM paths. These are implementation observations, not exploit tests.
- **Upstream TLS verification: strict in the native runtime, env-dependent in TS (native-only divergence).**
  Native re-encryption uses rustls with the system trust bundle plus the
  mandatory-read `egress.caCertFile` (a read failure is a hard error,
  fail-closed — like the TS `readFileSync`); verification stays ON, there is
  no `NODE_TLS_REJECT_UNAUTHORIZED` equivalent, and an empty root set means
  every upstream validation fails. TS instead honors
  `process.env.NODE_TLS_REJECT_UNAUTHORIZED !== "0"` and appends `caCertFile`
  to `tls.rootCertificates`; `testCustomUpstreamCa` removes that variable for
  its strict-upstream assertion, and `testMitmSecretInjection` uses a
  self-signed upstream without a configured upstream CA — not evidence of
  strict verification in the default environment.
- **Response header sanitization has a defined scope.** HSTS, HPKP (including
  report-only), and Expect-CT are removed from forwarded HTTP/MITM responses
  (native: `sanitize_response_headers` on the decrypted response head).
  Unit assertions cover stripping and nonmutation. Opaque CONNECT tunnels
  cannot sanitize encrypted headers. This is not general content filtering.

## Control-plane transport access control

The per-VM control plane (`worker.sock`, forward sockets) is the trust
boundary for root-equivalent operations: serial-console attach, VM start/stop,
port-forward bridging.

- **Protocol-level authentication (all platforms):** every control connection
  must present the worker's **pidfile nonce** in `vm.hello` before ANY
  request is served — `vm.stop` included. The nonce is 128 bits of CSPRNG,
  written to the 0600 `worker.pid` in the owner-only runtime dir, and
  compared with `crypto.timingSafeEqual` (`core/mux-rpc.ts`, `authNonce`).
  A process that cannot read the owner's pidfile cannot drive the worker,
  regardless of transport-level permissions. Cost: one ~330 ns comparison per
  connection (measured); streams (serial console, SSH forwards) ride the
  authenticated session with no per-byte crypto.
- **POSIX:** additionally, AF_UNIX socket files are `chmod 0600`
  (`worker-main.ts`) — the nonce is defense-in-depth.
- **win32:** Node/libuv has no AF_UNIX, so the control plane uses named pipes
  (`core/sock.ts`). libuv calls `CreateNamedPipeW` with
  `lpSecurityAttributes = NULL`, so each pipe instance gets the process
  token's default DACL and libuv exposes no per-pipe SDDL hook. **The nonce
  handshake is therefore the actual access boundary on win32**: a stranger
  who can open a pipe instance at most consumes one (and can DoS by instance
  exhaustion on a multi-user host) but gets zero protocol responses — no
  console, no control, not even the version string. The pipe name embeds
  `sha256(runtimeDir)[0:16]`; that scopes the machine-global pipe namespace
  per state root, it is not an access boundary.
- **Residual win32 multi-user note:** instance-exhaustion (a local user
  holding pipe instances open) remains a local-DoS surface inherent to named
  pipes; control and observation of another user's VM traffic are not.

## Persistence and resource sizing

## QEMU process containment (deferred — maintainer decision)

Strict network mode removes the guest's NIC, but the **QEMU process itself**
still runs with the full socket and filesystem reach of the launching user. A
hypothetical QEMU device-emulation exploit (guest-controlled input reaching
host-side code) would inherit that reach and could dial the corporate
network or read user-writable files directly, outside every EgressProxy
policy.

A defense-in-depth backstop was evaluated: wrap the QEMU process in an
unprivileged user + network namespace (fresh netns: no routes, nothing
dialable), a minimal mount view (only images, firmware, sockets, `/dev/kvm`),
and QEMU's built-in seccomp allow-list (`-sandbox enable=on`). This is the
same pattern QEMU's virtiofsd and Firecracker's jailer use; unprivileged
user namespaces were verified to work on the reference Linux host. It is
orthogonal to the mux tunnel — it constrains the QEMU *process*, applies no
policy filtering, and fails closed if namespace setup fails.

**Decision (maintainer, 2026-10): deferred until further notice.** The
technique is Linux-only; shipping a containment layer on a single platform
was judged not worth the added launcher complexity and boot-matrix risk at
this time. If QEMU-process containment is revisited, the requirements
recorded here apply: Linux-only and purely additive (other platforms keep
today's guarantees, no silent claim of parity); fail-closed on setup failure
in strict mode (refuse to start rather than run uncontained); KVM **and**
TCG must pass the strict boot gate under the sandbox; and the launcher must
stay unprivileged (user namespaces, no root helper, no setuid).


- **Host-canonical is a sync preference, not a durability guarantee.** `main.ts`
  starts the host share and writes `.valence-sync-marker`. At sync-script
  startup, `workspace-sync.sh` checks mount usability, attempts stale-mount
  recovery, waits for that marker, clears `/root/.unison/*`, then execs unison
  with host preference and polling. The marker check is **startup-only**, not
  an ongoing check on every sync iteration. Archive clearing and
  `-prefer /host-workspace` express reconciliation behavior; they do not prove
  crash safety, prevention of deletion on later disconnects, or preservation
  of unsynced guest edits. The exclusions are `node_modules`, `.git`,
  `.DS_Store`, `lost+found`, `.nephelemeta`, and the marker. In addition, the
  `HttpShare` filesystem adapter is configured with `properties: "disallow"` and
  `locks: "disallow"` to prevent `.nephelemeta` metadata sidecars from being
  created in the host workspace. No current end-to-end durability
  test was found in `test/`.
- **Snapshots are unimplemented.** The v86-era `saveSnapshot` renderer button,
  preload bridge, and no-op IPC handler were deleted (design P1 item 16).
  Current
  `VmManager` has no snapshot backend manager, save/restore, cadence, or atomic
  snapshot writer. Generic QMP command support is not an implemented snapshot
  lifecycle. Snapshot crash safety, encryption, size, and restore timings are
  not current guarantees.
- **Application RAM defaults to 4096 MB**, with 2 vCPUs (`core/spec.ts`); the boot
  test fixture explicitly uses **512 MB** and 1 vCPU. Fixture sizing is not
  the app default. The balloon floor defaults to 512 MB (`balloonFloorMb`,
  design decision C18) and the serial log keeps
  the last 65536 characters; these are specific source
  bounds, not proof that all process buffers or resource usage are bounded.
