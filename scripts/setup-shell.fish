# setup-shell.fish — ValenceBox session hook for fish.
#
# Source this in a dev shell to get VALENCEBOX_* exports + stage/bin on PATH
# for THIS session only (no rc edits). Run `bash scripts/setup.sh` first (or
# rerun it after pulls) to build/refresh binaries + staged artifacts; this
# hook just wires the shell to them.
#
#   source scripts/setup-shell.fish
#
# Product doctrine: never builds sandbox/ (the frozen TS oracle).

# Resolve the repo root from this file's own path (absolute).
set -l SCRIPT (path resolve (status filename))
set -l DIR (path dirname "$SCRIPT")
set -l ROOT (path resolve "$DIR/..")

if not test -e "$ROOT/stage/bin/vb"
    echo "setup-shell: launcher not found at $ROOT/stage/bin/vb — run: bash $ROOT/scripts/setup.sh" >&2
end

set -gx VALENCEBOX_RESOURCES_ROOT (test -n "$VALENCEBOX_RESOURCES_ROOT"; and echo "$VALENCEBOX_RESOURCES_ROOT"; or echo "$ROOT/stage/resources")
set -gx VALENCEBOX_IMAGES_ROOT (test -n "$VALENCEBOX_IMAGES_ROOT"; and echo "$VALENCEBOX_IMAGES_ROOT"; or echo "$ROOT/stage/images")

if not contains -- "$ROOT/stage/bin" $PATH
    set -gx PATH "$ROOT/stage/bin" $PATH
end

echo "setup-shell: vb ready (root $ROOT) — try: vb ls"
