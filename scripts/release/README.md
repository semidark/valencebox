# scripts/release

One-purpose operator helpers for the GitHub Actions release pipeline
(`.github/workflows/release.yml`). The full runbook lives in
[`docs/release-pipeline.md`](../../docs/release-pipeline.md).

## finalize.sh

Flips a **draft** release created by the workflow to **public** after checking
that all three platform archives and `SHA256SUMS.txt` are attached:

```sh
scripts/release/finalize.sh v0.1.1
```

Use it only when the workflow's own "Flip release public" step failed, or you
deliberately held a draft back (e.g. to inspect it before going public). On a
green run the workflow publishes automatically — you normally never need this.
It builds nothing, uploads nothing, and changes nothing else.

Requires `gh` authenticated with `contents: write` on the target repo
(run from a clone of it, or set `GH_REPO`).

Note: the old plan's manual mac-arm64 upload helper is obsolete — macOS builds
natively in CI on arm64 runners (`macos-latest`), so nothing is packaged or
uploaded by hand anymore.
