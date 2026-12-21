# Threat model & non-goals

What ValenceBox's containment protects, what it assumes, and — explicitly —
what it does **not** protect. Companion to `../NET-CONTAINMENT.md` (design)
and `../HARDENING.md` (implementation evidence and known gaps); report issues
via [../../SECURITY.md](../../SECURITY.md).

## Goal

Let developers run code they don't fully trust (coding agents, unfamiliar
scripts, experimental builds) inside a real Linux VM on their own machine,
where that VM:

- cannot reach the network except through a host-side policy proxy the user
  controls — the guest has **no NIC**; the only data path is a virtio-serial
  tunnel, and all guest egress is injected into `EgressProxy` over it.
- works on a synced copy of a host directory (the host directory stays
  canonical; sync is a preference, not a durability guarantee).
- has no direct filesystem passthrough to the host; disk state persists per
  VM (qcow2), RAM/device state does not survive a stop.

## Assumptions

- **The host is trusted and uncompromised.** The host side of the tunnel,
  the egress proxy, the share server, and the host directory are all outside
  the threat boundary.
- The guest is the untrusted side. Guest processes run as root inside the
  guest; the guest kernel/environment is stock Ubuntu 24.04.
- QEMU and the guest kernel are assumed secure until evidence says otherwise
  (no hypervisor hardening, no kernel lockdown).
- The user who configured `sandbox.config.json` (egress policy, port
  forwards, workspace) is the policy author; policy only bounds the guest.

## What the containment defends

- **Network reach:** the guest cannot open sockets to any host or network
  destination directly — there is no NIC, no UDP, no ICMP. All egress passes
  the host-side proxy, where allowlist/denylist host and port policy applies,
  including for non-proxy-aware guest processes (Fake-DNS + NAT redirect into
  the transparent proxy).
- **Policy enforcement point:** deny rules and port rules are applied in the
  proxy before any upstream connection is made; `allowAll` and `policy:
  "none"` are explicit user choices (auth + port checks still apply).

## Non-goals (explicitly out of scope)

- The guest is **not a hardened compartment**: it runs as root, with stock
  Ubuntu components, no MAC/LSM lockdown, and no anti-exploitation hardening.
  A compromised guest can tamper with its own state and its synced workspace
  view (subject to sync, not security, semantics).
- No host-isolation beyond the containment mechanics: no sandboxing of the
  QEMU process itself, no seccomp/landlock profile on the worker, no
  hypervisor exploit mitigations.
- The WebDAV share / unison sync is a file-sync mechanism, not a security
  boundary. Guest-side bad writes propagate to the host directory according
  to sync heuristics; the host can always re-create the qcow2 working tree.
- No snapshots of RAM/device state (stopping a VM ends its processes).
- No code signing today: packages are unsigned (macOS ad-hoc only; Windows
  Authenticode pending) — see `../../CODE_SIGNING.md`.
- MITM TLS interception ("secret injection") is implemented but **not
  security-audited**; it cannot guarantee the guest never recovers a secret
  (limits in `../HARDENING.md`).
- Not a replacement for reviewing the code you run, and not a guarantee that
  a motivated attacker can't find a flaw in QEMU or the tunnel protocol.

## The one question we most want answered

**"Can a guest bypass the outbound host policy?"** — a focused, reproducible
challenge: configure a denylist, run code in a guest, try every path you can
think of (direct sockets, DNS tricks, the share, port forwards). If you find
a bypass, tell us via [SECURITY.md](../../SECURITY.md).
