# Code Signing Policy

This page documents how release artifacts of the ValenceBox project are
digitally signed with Authenticode certificates.

## Free code signing

Free code signing is provided by [SignPath.io](https://signpath.io), and the
code signing certificate is provided by the [SignPath Foundation](https://signpath.org).

ValenceBox is part of the SignPath OSS program: the project applies for a
code-signing certificate issued to the SignPath Foundation, whose private key
is held on SignPath's hardware security module. All signing requests are
processed through SignPath's cloud pipeline; maintainers never receive or
store the signing certificate's private key.

## What gets signed

- **Windows (x64) release artifacts** — the packaged application
  (`ValenceBox.exe`) and, subject to SignPath's review of the OSS terms,
  the bundled in-tree QEMU binaries
  (`qemu-system-x86_64.exe`, `qemu-img.exe` and their runtime DLLs).
- Signing uses SHA-256 Authenticode signatures with an RFC 3161 trusted
  timestamp, so signatures stay valid after certificate expiry.
- Self-built QEMU trees are regenerated deterministically from pinned
  sources (`scripts/qemu.version`, `scripts/qemu.sha256`) inside the release
  build; staged artifacts must pass the fail-closed package validators
  (`npm run package:check` / `package:verify`) before signing.
- macOS artifacts are currently ad-hoc signed only and are **not**
  notarized; there is no Apple Developer Program participation at this time.

Until SignPath approval, all builds ship **unsigned** (the P0 directory
package). That state is documented in `sandbox/docs/packaging.md` and
`sandbox/docs/win32-results.md`.

## Roles and responsibilities

Signing workflows require separation of duties:

| Role | Responsibility |
|---|---|
| **Author** | Prepares release artifacts (runs the package pipeline, validators passing). |
| **Reviewer** | Verifies the build provenance and artifact integrity before a signing request is submitted; checks that only intended files are signed. |
| **Approver** | Submits the signing request to SignPath and confirms the signed artifact set matches expectations. |

For the current single-maintainer project, one person holds all three roles;
as the project grows, roles should be split across at least two people.

## Privacy

Signing requests contain the artifact (or its hash) and project metadata and
are processed by SignPath.io in accordance with SignPath's privacy policy.
No personal data beyond the project maintainer contact is shared with the
SignPath Foundation for the purpose of certificate issuance.

## Certificate and key handling

- The SignPath certificate is issued to the SignPath Foundation and stored on
  SignPath's HSM — no private key material exists in this repository or on
  project infrastructure.
- Reproducible builds ensure that the exact source committed to the
  repository produces the exact artifact that is signed; the signing policy
  (test vs release) is defined in the SignPath project configuration.

## Contact

Questions about this policy: open an issue in
[github.com/semidark/valencebox/issues](https://github.com/semidark/valencebox/issues)
or contact the maintainer (see the repository commit identity).
