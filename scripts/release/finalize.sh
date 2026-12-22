#!/usr/bin/env bash
# Operator fallback: flip a draft release (created by .github/workflows/release.yml)
# public, after verifying its assets are complete. Use only when the workflow's
# own "Flip release public" step failed or a draft was deliberately held back.
# The workflow already does this automatically on success — this script is the
# manual path, nothing more. Requires: gh (authenticated, contents: write).
set -euo pipefail

tag="${1:?usage: scripts/release/finalize.sh <tag>   e.g. v0.1.1}"

command -v gh >/dev/null 2>&1 || { echo "ERROR: gh CLI not found" >&2; exit 1; }
gh auth status >/dev/null 2>&1 || { echo "ERROR: gh is not authenticated" >&2; exit 1; }

state="$(gh release view "$tag" --json isDraft --jq .isDraft)" || {
  echo "ERROR: release '$tag' not found in the current repo" >&2; exit 1; }

if [ "$state" = "false" ]; then
  echo "release $tag is already public — nothing to do"
  exit 0
fi

# Fail closed: every package + the checksums file must be attached.
assets="$(gh release view "$tag" --json assets --jq '.assets[].name')"
for want in linux-x64.tar.gz win-x64.zip mac-arm64.tar.gz; do
  grep -q -- "$want" <<<"$assets" || {
    echo "ERROR: release $tag is missing an asset matching '$want':" >&2
    echo "$assets" >&2
    exit 1
  }
done
grep -qx "SHA256SUMS.txt" <<<"$assets" || {
  echo "ERROR: release $tag is missing SHA256SUMS.txt" >&2; exit 1; }

gh release edit "$tag" --draft=false
echo "release $tag is now public:"
gh release view "$tag"
