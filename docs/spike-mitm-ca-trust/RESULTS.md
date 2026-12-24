# Spike: rcgen-generated MITM CA trust in the frozen guest (§10 item 1)

- **Date of verification pass:** 2026-12-24
- **Gate:** `docs/rewrite/spike-dependencies.md` §10 item 1 (NET-02, CD-15) — prove the frozen
  Ubuntu 24.04 guest's trust store accepts a rustls-stack-generated CA and that MITM leaves
  signed by it verify under the guest's OpenSSL 3.x, including the `prefer-post-quantum`
  compatibility question.
- **Overall result: PASS.** Both rcgen 0.14.12 CA variants (default params and explicit
  ECDSA P-256) are trusted by the frozen guest; the negative-control CA is correctly rejected;
  rustls 0.23.49's default `prefer-post-quantum` server config interoperates with the guest's
  OpenSSL 3.0.13 without relaxation. **No cert-generation parameter tweak is required for
  guest trust** (a determinism recommendation is made below).
- **Provenance:** this spike was resumed from a dead predecessor. Reused as-is (verified, not
  redone): the cert-generation project `/tmp/opencode/spike-mitm-ca/` (rcgen `=0.14.12`,
  lockfile-verified), the running disposable VM `mitmca-spike` (worktree `/tmp/opencode/wt-mitm-ca`
  @ c76f6c9, CA bundle delivered via `-fw_cfg name=opt/org.valencebox.mitm-ca`), and the
  predecessor's three `openssl s_server` instances on 127.0.0.1:4443/4444/4445. Completed here:
  host-side cert forensics, in-guest trust verification (curl + python-ssl), the rustls-listener
  PQ-compatibility test, this writeup, and teardown.

## 1. What was generated (predecessor's `out/`, forensics done here)

`/tmp/opencode/spike-mitm-ca/src/main.rs` generates three (CA, leaf-for-`localhost`) pairs with
rcgen 0.14.12 (default features `crypto,pem,ring`):

| Variant | CA key / sig algorithm | Leaf key / sig algorithm | Installed in guest trust store? |
|---|---|---|---|
| `default` (`KeyPair::generate()`) | **ECDSA P-384 (secp384r1), `ecdsa-with-SHA384`** | ECDSA P-384, `ecdsa-with-SHA384` | yes (via bundle) |
| `ecdsa-p256` (`KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)`) | ECDSA P-256 (prime256v1), `ecdsa-with-SHA256` | ECDSA P-256, `ecdsa-with-SHA256` | yes (via bundle) |
| `untrusted` (P-256, negative control) | ECDSA P-256, `ecdsa-with-SHA256` | ECDSA P-256, `ecdsa-with-SHA256` | **no** |

**Key finding — rcgen 0.14.12 default signature algorithm:** `KeyPair::generate()` defaults to
**classic ECDSA P-384 with `ecdsa-with-SHA384`** (verified with `openssl x509 -text`:
`Public-Key: (384 bit)`, `NIST CURVE: P-384`, `Signature Algorithm: ecdsa-with-SHA384`).
It is **not** post-quantum and **not** hybrid ML-DSA — rcgen has no PQ signing support at 0.14.12;
the `prefer-post-quantum` concern from §10.1 applies only to rustls TLS key-share groups, not to
issued certificates. Leaves carry `DNS:localhost` SAN, EKU ServerAuth, AKI; CAs are unconstrained
roots with `DigitalSignature, Certificate Sign, CRL Sign` KU.

## 2. Guest environment under test

Frozen guest image (worktree `sandbox/images`), VM `mitmca-spike` (KVM/microvm, strict
containment, `-nic none`):

- `Ubuntu 24.04.4 LTS`, kernel 6.8.0-155-generic
- **`OpenSSL 3.0.13 30 Jan 2024`** (system trust store `/etc/ssl/certs/ca-certificates.crt`)
- `curl 8.5.0 (x86_64-pc-linux-gnu) libcurl/8.5.0 OpenSSL/3.0.13`
- python3 3.12 (`ssl` module on the same OpenSSL, system default context)

CA delivery path (production path, not a shortcut): `sandbox.config.json → egress.guestCaFile`
→ worker writes `mitm-ca.pem` → `-fw_cfg opt/org.valencebox.mitm-ca` → guest
`mount-share.sh` writes `/usr/local/share/ca-certificates/valencebox-mitm.crt` →
`update-ca-certificates`. The delivered bundle was the two trusted CAs concatenated
(`out/guest-ca-bundle.pem`), so one boot covered both variants.

Trust-store installation evidence (`journalctl -u mount-share -b`):

```
Dec 24 11:05:08 sandbox mount-share.sh[356]: Updating certificates in /etc/ssl/certs...
Dec 24 11:05:10 mitmca-spike mount-share.sh[356]: 1 added, 0 removed; done.
Dec 24 11:05:10 mitmca-spike mount-share.sh[302]: Installed MITM CA certificate
```

("1 added" counts the one `.crt` file; `update-ca-certificates` splits the multi-cert file —
both subjects confirmed present in the system bundle below.)

## 3. Test topology

The guest has no NIC; loopback destinations are explicitly excluded from the transparent
REDIRECT (`iptables -t nat OUTPUT -d 127.0.0.0/8 -j RETURN` in `mount-share.sh`), so guest→host
tests go through the **explicit egress proxy** (mux relay `127.0.0.1:3128`, Basic-auth token,
policy `none`, `allowPorts [80,443,4443,4444,4445]`): the guest CONNECTs `localhost:<port>`,
the host-side proxy dials the host's `127.0.0.1:<port>` TLS server. Guest access was via the
named SSH forward socket (`nc -U …/ssh.sock` as `ProxyCommand`).

Host TLS servers (leaf-only chains, root not sent — same shape as the production MITM leaf):

- 4443 `openssl s_server` (host OpenSSL 3.6.4) — `default-leaf` (P-384)
- 4444 `openssl s_server` — `ecdsa-p256-leaf`; later reused for `rustls-srv` + P-256 leaf
- 4445 `openssl s_server` — `untrusted-leaf` (negative control); later reused for
  `rustls-srv` + default (P-384) leaf
- `rustls-srv` (`/tmp/opencode/spike-mitm-ca/rustls-srv/`, rustls `=0.23.49` +
  rustls-pemfile `=2.2.0`, **default `ServerConfig`** — aws-lc-rs provider,
  `prefer-post-quantum` group preference, nothing relaxed)

## 4. Results

| # | Server / leaf | Guest verifier | Result |
|---|---|---|---|
| 1 | s_server / rcgen default CA leaf (P-384) | curl 8.5.0 | **PASS** — `http_code=200 ssl_verify_result=0`, `SSL certificate verify ok` |
| 2 | s_server / rcgen ECDSA P-256 CA leaf | curl 8.5.0 | **PASS** — `http_code=200 ssl_verify_result=0` |
| 3 | s_server / untrusted control leaf | curl 8.5.0 | **PASS (correctly rejected)** — `curl: (60) … unable to get local issuer certificate`, exit 60 |
| 4 | same three leaves | python3 `ssl.create_default_context()` over a manual CONNECT tunnel | **PASS** — 4443/4444 `TRUST-OK version=TLSv1.3 cipher=TLS_AES_256_GCM_SHA384`; 4445 `REJECT 'unable to get local issuer certificate'` |
| 5 | **rustls 0.23.49 default config** / default CA leaf (P-384) | curl 8.5.0 | **PASS** — `TLSv1.3 / TLS_AES_256_GCM_SHA384 / secp384r1`, `SSL certificate verify ok`, issuer `CN=ValenceBox Spike Root CA (default)` |
| 6 | **rustls 0.23.49 default config** / ECDSA P-256 CA leaf | curl 8.5.0 | **PASS** — `SSL certificate verify ok`, issuer `CN=ValenceBox Spike Root CA (ecdsa-p256)` |
| 7 | rustls-srv (same listener as #5) | host `openssl s_client` (OpenSSL 3.6.4, PQ-capable) | `Negotiated TLS1.3 group: X25519MLKEM768` — proves the PQ preference is **active** in the tested build |

Representative trimmed outputs:

```
$ # inside guest, via egress proxy:
$ curl -sS --noproxy '' --proxy 'http://valencebox:<token>@127.0.0.1:3128' \
      -o /dev/null -w 'code=%{http_code} verify=%{ssl_verify_result}\n' https://localhost:4443/
code=200 verify=0
$ curl -v … https://localhost:4443/ 2>&1 | grep -E 'SSL connection|issuer|verify'
* SSL connection using TLSv1.3 / TLS_AES_256_GCM_SHA384 / X25519 / id-ecPublicKey
*  issuer: CN=ValenceBox Spike Root CA (default); O=valencebox mitm-ca spike
*  SSL certificate verify ok.
$ curl … https://localhost:4445/          # untrusted control
curl: (60) SSL certificate problem: unable to get local issuer certificate   (exit 60)

$ # trust-store membership:
$ openssl crl2pkcs7 -nocrl -certfile /etc/ssl/certs/ca-certificates.crt | openssl pkcs7 -print_certs -noout | grep -i valencebox
subject=CN = ValenceBox Spike Root CA (default), O = valencebox mitm-ca spike
subject=CN = ValenceBox Spike Root CA (ecdsa-p256), O = valencebox mitm-ca spike
```

**`prefer-post-quantum` verdict (§10.1):** compatible as-is, **no relaxation needed** for the
guest-facing listener. The guest's OpenSSL 3.0.13 does not offer `X25519MLKEM768`; the rustls
default-config server negotiated a classic group (curl reported `secp384r1`) and the leaf
verified (rows 5–6), while a PQ-capable client on the same listener got the hybrid group
(row 7). rustls selects groups from the intersection with the client's offers, so old guests are
served without config changes.

**Secondary observation (proxy policy, not the gate):** CONNECT attempts to ports outside
`allowPorts` (4446/4447) were refused with `403` by the Rust egress proxy — port policy is
enforced before dial, consistent with RS-08.

## 5. Recommendation for the MITM port (cert-generation seam)

- **Guest trust requires no parameter tweak.** rcgen 0.14.12 defaults (ECDSA P-384 /
  `ecdsa-with-SHA384`) are accepted by the frozen guest's OpenSSL 3.0.13, and leaves signed by
  such CAs verify through both `openssl s_server` and rustls-terminated handshakes.
- **Still pin the algorithm explicitly behind the seam:** use
  `KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)` for both the persistent CA and
  generated leaves. Rationale: (a) determinism — `KeyPair::generate()`'s default is an rcgen
  implementation choice that could change across rcgen releases, and a CA that persists across
  restarts (NET-02 continuity) must not silently change key type on a dependency bump;
  (b) P-256 is the broadest-compatibility leaf curve and is proven trusted here (rows 2, 4, 6);
  (c) smaller wire size than P-384 for per-host leaves. P-384 (the rcgen default) is equally
  trusted — if the port prefers to match rcgen defaults, pinning
  `PKCS_ECDSA_P384_SHA384` explicitly is the equivalent safe choice. Do **not** rely on the
  unpinned default.
- **No PQ knobs needed in cert-gen or the rustls listener config** for guest compatibility;
  keep rustls defaults (`prefer-post-quantum` on).
- rustls 0.23.49 default `ServerConfig::builder().with_no_client_auth().with_single_cert(leaf_chain, pkcs8_key)`
  loads rcgen output (PKCS#8 `BEGIN PRIVATE KEY` leaf keys, leaf-only chains) without
  adaptation — verified by `rustls-srv` compiling and serving with `rustls-pemfile` 2.2.0 only.

## 6. Caveats

- Trust was verified through the **explicit egress-proxy CONNECT path** (the production MITM
  shape); the transparent tproxy path was not re-exercised (loopback targets are excluded from
  it by design).
- The guest-side verifier set is curl 8.5.0 + python3-ssl, both on the system OpenSSL 3.0.13
  store. `openssl s_client` itself cannot speak HTTP CONNECT, so it was not used in-guest;
  python-ssl provides the independent non-curl OpenSSL check.
- The rustls listener test used plain `rustls::ServerConnection` (std), not `tokio-rustls`; the
  handshake/cert stack is identical, the async wrapper is orthogonal to trust.
- Leaf hostname was `localhost` (the CONNECT target the proxy dialed on the host). Trust of the
  **chain** is what the gate asks; per-host SAN handling is unchanged from the TS oracle design.
- The predecessor's `s_server` instances ran with `-naccept 16`; after their tests completed,
  ports 4444/4445 were reused for `rustls-srv` (the s_server results were already recorded).
- This spike proves **trust and interop**, not MITM security posture: the MITM design remains
  unaudited (`sandbox/HARDENING.md`), and CD-15 (no production verification bypass) is upheld —
  every accept above came from the guest's real trust store, with the untrusted control rejected.
- The `(config changed)` marker `vb ls` showed for the VM (config edited after boot by the
  predecessor) does not affect the delivered fw_cfg CA used for this boot.

## 7. Artifacts and teardown

- Certs + generator: `/tmp/opencode/spike-mitm-ca/` (`src/main.rs`, `out/`, left in place).
- rustls listener: `/tmp/opencode/spike-mitm-ca/rustls-srv/` (left in place).
- VM scratch `/tmp/opencode/spike-mitm-ca/vm/` (state/runtime/disks): **removed** after
  `vb stop` + `vb rm` via the worktree's `engine-rs/target/debug/vb-bin`.
- Worktree `/tmp/opencode/wt-mitm-ca` left in place (untouched source).
- Live VM `mytestvm` and `~/.local/share/valencebox` untouched throughout (`vb ls` correctly
  flagged the foreign qemu pid 286624 and did not act on it).
