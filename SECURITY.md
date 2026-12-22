# Security

ValenceBox's core promise is that a guest VM has **no network interface at
all** and can only reach the rest of the world through a host-side policy
proxy. That claim has limits, and we want both the claim and the limits to be
easy for independent reviewers to check.

Before making trust decisions, please read:

- [Threat model & explicit non-goals](sandbox/docs/THREAT-MODEL.md) — what
  containment protects, what it deliberately does not.
- [Implementation notes and known gaps](sandbox/HARDENING.md) — evidence and
  limitations of the current implementation (not an audit).

## Reporting a vulnerability

- **Private, please.** Open a GitHub Security Advisory (private by default)
  at <https://github.com/semidark/valencebox/security/advisories/new>.
  Do not file a public issue for an unpatched security problem.
- **Include:** affected version/commit, a minimal reproduction, and the
  expected vs observed behavior. Screenshots/`vb` logs help.
- **Response:** acknowledgment within 7 days, initial assessment within 14
  days. We coordinate disclosure and credit reporters unless they prefer
  otherwise.

## Scope

**In scope:** guest → host isolation claims; egress-policy bypass (including
the MITM "secret injection" path); any way a guest reaches the network
outside the host-side proxy; workspace-sync integrity issues that could
compromise the host directory.

**Out of scope (by design):** guest-internal behavior — the guest runs as
root inside its own VM and is not a hardened compartment; lack of RAM/device
snapshots; the absence of code signing (see
[CODE_SIGNING.md](CODE_SIGNING.md)); issues in upstream components
(QEMU, the guest kernel) unless ValenceBox misuses them.
