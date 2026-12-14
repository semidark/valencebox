# Spike results: strict-network containment on macOS

**Branch:** `spike/strict-net-portability` @ e35a399
**Gate:** `GUEST_ARCH=aarch64 ACCEL=hvf SCRATCH=/tmp/vbspike npm run test:boot:strict:portable`
**Outcome:** `ALL PORTABLE STRICT BOOT TESTS PASSED` — strict containment works on macOS
(Apple Silicon, HVF, aarch64 guest). Combined with `RESULTS-windows.md`, the
"Linux-only" status is confirmed a verification gap, not an architecture gap.

## 1. Environment

- OS: macOS 27.2.1 (Build 26B131), Apple Silicon (`arm64` host), managed device
  (application firewall enabled, not user-modifiable)
- QEMU: **built by the pinned flow** — `scripts/build-qemu.sh` (darwin, native),
  version **11.1.4**, staged at `sandbox/resources/qemu/darwin/` with
  `MANIFEST.json` (`qemuVersion: 11.1.4`, `targetList: x86_64-softmmu,aarch64-softmmu`,
  tarball sha256-verified, dylibs bundled, ad-hoc signed with the checked-in
  HVF entitlement — verified via `codesign -d --entitlements`). Build required
  the `-Dpvg=disabled` configure flag — see finding **F-M2**.
- Guest image: `./scripts/build-guest.sh --arch arm64` (Docker Desktop 29.9.3),
  built fresh on this branch (includes the `valencebox-mux` Rust daemon).
- Node v26.12.1, npm 11.20.0, OpenSSH system client.
- Accelerator: **hvf** (machine `virt`, `-cpu host`); guest arch aarch64.
- Chardev transports: unix sockets (macOS path), all inside `SCRATCH`.

### Setup notes

- `npm install` on macOS with npm 11's install-script gating blocks electron's
  postinstall; the sanctioned approve path plus a manual extraction was needed
  — see finding **F-M3** (same root cause as Windows F4, now reproduced on
  darwin/Node 26.12.1).
- The default `SCRATCH` (macOS per-user `$TMPDIR`) **fails the gate outright** —
  see finding **F-M1**. The passing run used `SCRATCH=/tmp/vbspike`.
- `scripts/build-guest.sh` completed unmodified on macOS (no Windows-style F2/F3
  issues); the pre-existing `images/vm-debug` keypair from an earlier build was
  reused (script only generates when absent).

## 2. Matrix

| Check | Result | Notes |
|---|---|---|
| Node pre-flight (unit/egress/share) | partial | `test:unit` + `test:share` pass; `test:egress`: `egress-proxy.unit` and `mux-channel.unit` pass, `egress-mux.unit` test 3 (upstream chaining) fails on an environmental firewall issue — see F-M4. Not gate-blocking (gate is loopback/unix-socket only) |
| images build (Docker) | pass | `--arch arm64`, ~7 min, unmodified script |
| boot to login (`-nic none`) | pass | **0.9 s** (HVF, `virt` machine); QMP handshake 258 ms |
| only `lo` interface | pass | |
| mux HELLO received (tunnel up) | pass | `valencebox-mux` service active |
| workspace mount | pass | ext4, second virtio-blk disk |
| workspace-sync active + both file directions | pass | host→guest and guest→host verified with per-run nonce files |
| proxy round trip (207) | pass | curl → 127.0.0.1:3128 relay → mux → EgressProxy → WebDAV |
| Fake-DNS → 198.18.x.x | pass | resolved `tproxy.valencebox.test` → 198.18.0.2 |
| tproxy allow (207) | pass | env-stripped curl, iptables OUTPUT REDIRECT path |
| tproxy deny (000/403) | pass | 000; proxy log: `DENY TPROXY blocked.valencebox.test:59947 host blocked by policy` |
| SSH over mux forward | pass | banner `SSH-2.0-OpenSSH_9.6p1 Ubuntu-3ubuntu13.20` + real login |
| manual app check (5.3) | pass | `VALENCEBOX_FORCE_STRICT=1 npm start`: override line present, strict mode engaged, only `lo` in guest, `valencebox-mux` active, env-stripped `curl http://example.com` → `HTTP/1.1 200 OK` via the host proxy (see §5b) |

Chardev transports used unix sockets under `SCRATCH` (macOS path, by design).
The QEMU binary carried full provenance (MANIFEST.json, pinned 11.1.4) — unlike
the Windows run's F8, no version drift here.

## 3. Boot timing

`✓ boot to login prompt in 0.9s` (HVF + `virt`, 512 MB RAM test config, cold qcow2).
Full gate wall time ≈ 35 s including both sync round trips, proxy and SSH checks.
(For scale: the production app boots the same image with 4 GB/2 SMP in ~10 s to
SSH-ready.)

## 4. Findings

### F-M1 — default `SCRATCH` exceeds macOS's 104-byte unix-socket path limit (gate blocker)

macOS `sun_path` is 104 bytes. The default `SCRATCH` is `os.tmpdir()`, which on
macOS is the per-user `$TMPDIR` (`/var/folders/mq/<32-hex>/T/`, already 44+
bytes); the test appends `boot-strict-portable-XXXXXX/boot-strict-XXXXXX/serial.sock`
and QEMU refuses to start:

```
qemu-system-aarch64: -serial unix:/var/folders/mq/t3jlh03930zckqq8mychcgqr0000gp/T/boot-strict-portable-4fBjnZ/boot-strict-iaGIt2/serial.sock,server,nowait: UNIX socket path '…' is too long
Path must be less than 104 bytes
```

Workaround (used for the passing run): `SCRATCH=/tmp/vbspike` (disposable dir —
the test deletes `SCRATCH` on cleanup). Fix options: `SCRATCH=/tmp/vb-<pid>`
default on darwin, or shorter subdir names, or `--short tmpdir` in the test.
**HANDOVER §5.4 should list this trap.**

### F-M2 — QEMU 11.1.4 does not compile on macOS 27 SDK (`apple-gfx` / ParavirtualizedGraphics obsoleted)

`hw/display/apple-gfx.m` fails against the macOS 27 SDK: `PGTask_t`,
`createTask`, `mapMemory` etc. are `unavailable: obsoleted in macOS 27.0`.
Any macOS 27 host building QEMU 11.1.4 natively hits this (`ninja: build
stopped: subcommand failed` at `libsystem.a.p/hw_display_apple-gfx.m.o`).

Workaround applied and **committed on this branch**: `-Dpvg=disabled` added to the
darwin configure invocation in `scripts/build-qemu.sh` (with an explanatory
comment). PVG (`-device pvgsa`/macOS guest GPU passthrough) is irrelevant to
ValenceBox — guests are headless Linux — so disabling it is safe for this
product, but upstream or a smarter SDK-conditional flag would be the proper
long-term fix. The built binary was verified: `qemu-system-aarch64
--version` → 11.1.4, HVF entitlement present, boots both the gate and the app.

### F-M3 — electron binary install fails on Node 26 (reproduces Windows F4 on darwin)

npm 11's install-script gating blocked electron's postinstall (the package's
`allowScripts` pins `electron@37.10.3`, installed is 38.8.6). After
`npm install-scripts approve electron`, `npm rebuild electron` reported success
but downloaded nothing; running `node_modules/electron/install.js` directly
exits **silently with code 0** without extracting — the `extract-zip` promise
never settles (same silent non-resolution as Windows F4, now on
darwin/Node v26.12.1; the cached zip in `~/Library/Caches/electron/` was valid,
585 entries). Workaround: `ditto -x -k` the cached
`electron-v38.8.6-darwin-arm64.zip` into `node_modules/electron/dist/` and write
`path.txt` (`Electron.app/Contents/MacOS/Electron`, no trailing newline).
Blocks `npm start` (app path) only; the automated gate runs under tsx.

### F-M4 — `egress-mux.unit.ts` upstream-chaining test fails under the macOS application firewall (environmental)

Test 3 binds its echo target to the first non-loopback IPv4 (LAN IP). On this
managed Mac the macOS application firewall is enabled; accepted non-loopback
connections to `node` are killed after the handshake — the server-side socket
dies with `read ENOTCONN` and no data ever flows:

```
[egress-proxy] CONNECT  192.168.10.209:59826 tunnel established
node:events:505
    throw er; // Unhandled 'error' event
Error: read ENOTCONN   errno: -57, code: 'ENOTCONN', syscall: 'read'
```

Minimal repro (no product code): a `net.createServer(s => s.pipe(s))` bound to
the LAN IP accepts, then errors `ENOTCONN` with zero bytes echoed; the identical
server on `127.0.0.1` works. Not a product bug — but the test crashes the suite
with an unhandled socket error instead of reporting a skip. Suggested fix: bind
the chaining target to loopback (chaining is about the upstream hop, not the
target's interface) or attach an error handler and skip when non-loopback
connections are filtered.

### F-M5 — HANDOVER §5.3 quotes a log line the app doesn't print (same as Windows F6)

The actual line is `[network] mode: strict (virtio-serial mux tunnel, no NIC)`;
the absence-of-fallback-warning check works as described.

## 5. Verbatim log tail (gate)

```
✓ boot to login prompt in 0.9s
✓ root login (bash)
✓ hostname set
✓ no network interfaces except lo (strict containment)
✓ valencebox-mux service active
✓ mux HELLO received (tunnel up)
✓ /workspace mounted from second disk (ext4)
✓ mount-share service started
✓ workspace-sync active (WebDAV over the mux tunnel)
✓ host→guest sync (file written on host visible in guest)
✓ guest→host sync (file written in guest visible on host)
✓ egress round trip: curl → proxy relay → mux → EgressProxy → WebDAV (207)
✓ Fake-DNS resolved tproxy.valencebox.test → 198.18.0.2
✓ transparent proxy: env-stripped curl → Fake-DNS → iptables REDIRECT → tproxy → WebDAV (207)
✓ transparent proxy policy: denied host blocked (000)
✓ SSH banner received over host-initiated mux forward
✓ SSH debug access over host-initiated mux forward
ALL PORTABLE STRICT BOOT TESTS PASSED
```

No warnings from the gate. No `platform … falling back` warning (the test
bypasses the app platform gate by design).

## 5b. Manual app check (§5.3) — verbatim main-process log

```
[network] VALENCEBOX_FORCE_STRICT=1 — strict-mode platform gate bypassed on 'darwin' (spike override: platform is UNVERIFIED, no SLIRP fallback).
[network] mode: strict (virtio-serial mux tunnel, no NIC)
[share] WebDAV on 127.0.0.1:59980, token=ab98025d...
[egress-proxy] listening on 127.0.0.1:59981 (policy=none, mitm=false)
[qemu] accel: hvf
[qemu] machine: virt
[qemu] QMP handshake complete (513ms)
[port-forwards] SSH debug access listening
[qemu] serial connected
[egress-proxy] 2026-12-14T16:48:40.886Z HTTP-SECRET HEAD example.com:80 secret injection active
[egress-proxy] 2026-12-14T16:48:40.949Z HTTP-SECRET HEAD example.com:80 upstream responded 200
```

In-guest checks (run over the mux SSH forward, port 2222):
`ip -o link show` → only `lo`; `systemctl is-active valencebox-mux` → `active`;
`env -i PATH=/usr/bin:/bin curl -sI http://example.com` → `HTTP/1.1 200 OK`,
matching the host proxy log line above — the request rode the mux tunnel into
`EgressProxy` as designed. No `platform ... falling back` warning appeared.
Config used: `{ "egress": { "policy": "none", "enforce": true } }` in
`~/Library/Application Support/ValenceBox/sandbox.config.json` (pre-existing
user config backed up and restored afterwards).

## 6. Conclusion

Strict containment is **verified on macOS arm64 + HVF** end to end — unix-socket
chardev transports, Fake-DNS/tproxy, sync, and SSH-over-mux — via both the
automated gate and the Electron app path (`VALENCEBOX_FORCE_STRICT=1`), against
the **pinned, provenanced QEMU 11.1.4** build (closing the Windows F8-style
provenance gap for darwin).

macOS is in better shape than Windows for the rework: the image build works
unmodified (no F2/F3 equivalents) and boot is ~40× faster than the Windows/WHPX
measurement (0.9 s vs 34.5 s). Release-engineering notes: (a) the darwin QEMU
build now carries `-Dpvg=disabled` (F-M2) and is reproducible on macOS 27 SDK
hosts; (b) the gate needs the F-M1 short-`SCRATCH` default to work out of the
box on macOS (documented in HANDOVER §5.2, proper fix deferred to the rework);
(c) F-M3 (electron-on-Node-26) is a developer-workflow issue on
both OSes, not a runtime one — the shipped app bundles its Electron.
