#!/usr/bin/env bash
# setup.sh — ValenceBox Rust product: one command to build/refresh the
# binaries + staged artifacts and make `vb` available on PATH.
#
# Product doctrine (docs/rewrite/oracle-freeze-build-decoupling.md): the
# product is engine-rs + the vb CLI + the staged assets under stage/.
# sandbox/ is the frozen TS oracle — this script never builds or touches it.
#
# Usage:
#   bash scripts/setup.sh                 # full setup/update (interactive: asks
#                                         #   before long artifact builds)
#   bash scripts/setup.sh --yes           # same, no prompts (CI-friendly)
#   bash scripts/setup.sh --fast          # skip both builds; assume binaries +
#                                         #   staged artifacts are current
#   bash scripts/setup.sh --install       # full setup + symlink ~/.local/bin/vb
#   source scripts/setup.sh               # session-only: export VALENCEBOX_*
#                                         #   + prepend stage/bin to PATH
#                                         #   (no build — run this script to build)
#   bash scripts/setup.sh --help
#
# Re-runs are cheap: each phase is a no-op when already current. This script
# is the "update" path — run it again after pulling to refresh.
#
# This is a bash script (H-36): the shebang is bash, and the self-location
# block below deliberately avoids bash-array syntax in the parsed code path
# so it also survives `sh scripts/setup.sh` parsing on dash systems.
#
# Exit codes: 0 ok, 1 error, 2 missing prerequisite.

# ---- locate the repo root (works when executed AND when sourced) ------------
# zsh: `$0` is this script's own path BOTH when executed and when sourced
# (FUNCTION_ARGZERO) — verified for `zsh setup.sh`, `zsh -c 'source ...'` and
# interactive `source`. The old `eval 'SELF="${(%):-%N}"'` resolved to
# "(eval)" instead (the eval context), so ROOT pointed at the parent of the
# caller's cwd and the sourced session exported wrong VALENCEBOX_* roots
# (H16 verification found this on top of the terminal-kill it fixes).
# bash: ${BASH_SOURCE} without a subscript expands to element 0 (the script
# path when sourced, the script name when executed) — no array syntax.
# plain sh: $0.
if [ -n "${ZSH_VERSION:-}" ]; then
    SELF="$0"
else
    SELF="${BASH_SOURCE:-$0}"
fi
ROOT="$(CDPATH= cd -- "$(dirname -- "$SELF")/.." && pwd -P)" || {
    echo "setup: cannot resolve repo root" >&2
    # H16 (M-34 residual): when this file is SOURCED the failure must return
    # to the caller — a bare `exit 1` here killed the caller's terminal
    # before the sourced/executed detection below ever ran.
    return 1 2>/dev/null || exit 1
}

# Sourced or executed? (sourced: interactive shells like bash/zsh/fish shim)
# H16 (M-34 residual): the `$0` case alone is NOT sufficient. Under zsh
# (FUNCTION_ARGZERO) `$0` is this script's own path even when SOURCED, so the
# match below set EXECUTED=1 and ran the executed path (`set -u`, builds,
# final `exit 0`) inside the caller's terminal — killing default macOS zsh
# shells on `source scripts/setup.sh`. Empirically verified (zsh 5.9):
# executed `zsh setup.sh` -> ZSH_EVAL_CONTEXT="toplevel"; sourced ->
# "cmdarg:file" (carries a `file` component). bash: sourced -> BASH_SOURCE
# differs from `$0` (`$0` stays the shell name). Both shells are corrected
# here; plain sh/dash has neither var and keeps the `$0` case.
case "$0" in
    *setup\.sh|*setup\.sh\ *) EXECUTED=1 ;;
    *) EXECUTED=0 ;;
esac
if [ -n "${ZSH_VERSION:-}" ]; then
    case "${ZSH_EVAL_CONTEXT:-}" in
        *:file*) EXECUTED=0 ;;
    esac
elif [ -n "${BASH_VERSION:-}" ]; then
    if [ "${BASH_SOURCE:-}" != "$0" ]; then EXECUTED=0; fi
fi

# ---- sourced mode: session exports ONLY (M-34) -------------------------------
# Sourcing must never mutate the caller beyond the documented session vars:
# no `set -u` (applied below, only on the executed path), no `exit` (killing
# an interactive shell — macOS zsh terminals died on this), no builds. The
# heavy phases are the `bash scripts/setup.sh` job.
if [ "$EXECUTED" = 0 ]; then
    export VALENCEBOX_RESOURCES_ROOT="${VALENCEBOX_RESOURCES_ROOT:-$ROOT/stage/resources}"
    export VALENCEBOX_IMAGES_ROOT="${VALENCEBOX_IMAGES_ROOT:-$ROOT/stage/images}"
    [ -n "${VALENCEBOX_STATE_DIR:-}" ] && export VALENCEBOX_STATE_DIR="$VALENCEBOX_STATE_DIR"
    case ":$PATH:" in
        *":$ROOT/stage/bin:"*) ;;
        *) export PATH="$ROOT/stage/bin:$PATH" ;;
    esac
    if [ ! -e "$ROOT/stage/bin/vb" ]; then
        echo "setup: session wired, but no launcher yet — run: bash scripts/setup.sh"
    else
        echo "setup: session ready: vb = $ROOT/stage/bin/vb (try: vb ls)"
    fi
    return 0 2>/dev/null || exit 0
fi

set -u

# ---- configuration ----------------------------------------------------------
VB_RELEASE="$ROOT/engine-rs/target/release/vb-bin"
VB_DEBUG="$ROOT/engine-rs/target/debug/vb-bin"
# M16 (C-19a/H-37 residual): the product is BOTH binaries — needs_rust_build
# must not call a vb-bin-only tree "current" (a `cargo build -p vb-bin` tree
# passed the old check and then died at `vb start` on the missing worker).
VB_WORKER_RELEASE="$ROOT/engine-rs/target/release/vb-workerd"
STAGE_RESOURCES="$ROOT/stage/resources"
STAGE_IMAGES="$ROOT/stage/images"
LAUNCHER="$ROOT/stage/bin/vb"
PLATFORM="$(uname -s 2>/dev/null | tr '[:upper:]' '[:lower:]' || echo unknown)"

YES=0 FAST=0 INSTALL=0
for a in "$@"; do
    case "$a" in
        --yes) YES=1 ;;
        --fast) FAST=1 ;;
        --install) INSTALL=1 ;;
        --help|-h)
            sed -n '2,28p' "$SELF" | sed 's/^# \{0,1\}//'
            exit 0 ;;
        --skip-builds) FAST=1 ;;
        *) echo "setup: unknown option: $a" >&2; exit 1 ;;
    esac
done

say() { echo "setup: $*"; }
die() { echo "setup: ERROR: $*" >&2; [ "${2:-1}" ] && exit "${2:-1}"; exit 1; }

# ---- phase 0: prerequisites -------------------------------------------------
has() { command -v "$1" >/dev/null 2>&1; }

PHASE_PREREQ=1
MISSING=""
for tool in cargo; do
    has "$tool" || MISSING="$MISSING $tool"
done
if [ "$FAST" = 0 ]; then
    # Guest images always need docker (build-guest.sh, on every platform —
    # H-37: darwin used to pass preflight without it and then fail 60-120 min
    # into the QEMU build). darwin QEMU builds additionally need brew.
    has docker || MISSING="$MISSING docker"
    if [ "$PLATFORM" = "darwin" ]; then
        has brew || MISSING="$MISSING brew"
    fi
fi
if [ -n "$MISSING" ]; then
    die "missing prerequisites:$MISSING (install then re-run)" 2
fi

# ---- phase 1: Rust binaries (the "update" core) -----------------------------
run_rust_build() {
    say "building release binaries (cargo build --release)…"
    ( cd "$ROOT/engine-rs" && cargo build --release 2>&1 ) || die "cargo build failed"
}

needs_rust_build() {
    # stale iff any source under engine-rs is newer than the release vb-bin.
    # H-37: `find -quit` is a BSD-only primary — GNU find errors out (the
    # error was swallowed by 2>/dev/null), the pipeline saw no output and
    # needs_rust_build() was always false, silently skipping rebuilds.
    # `head -n 1` is portable. Sources = *.rs + the workspace manifests
    # (H-37: Cargo.toml/Cargo.lock changes — e.g. a new dependency — used to
    # be ignored; *.rs already covers every crate including vb-workerd).
    # engine-rs/target is pruned: build outputs are never inputs.
    [ -x "$VB_RELEASE" ] || return 0
    # M16: both release binaries must exist — vb-bin alone is not a usable
    # product (C-19a/H-37 residual).
    [ -x "$VB_WORKER_RELEASE" ] || return 0
    find "$ROOT/engine-rs" \( -path "$ROOT/engine-rs/target" -prune \) -o \
        \( -name '*.rs' -o -name 'Cargo.toml' -o -name 'Cargo.lock' \) \
        -newer "$VB_RELEASE" -print | head -n 1 | grep -q .
}

if [ "$FAST" = 0 ] && needs_rust_build; then
    run_rust_build
else
    say "rust binaries: $( [ -x "$VB_RELEASE" ] && echo current || echo 'missing (--fast)')"
fi
[ -x "$VB_RELEASE" ] || VB_RELEASE="$VB_DEBUG"
if [ ! -x "$VB_RELEASE" ]; then
    if [ "$FAST" = 1 ]; then
        die "no built binary (target/release|debug/vb-bin) and --fast skips the build — run without --fast" 1
    else
        say "sanity: release build did not produce an executable; continuing with debug if present"
    fi
fi

# ---- phase 2: staged artifacts (QEMU + guest images) ------------------------
artifact_dir() {
    # QEMU lived at stage/resources/qemu/<platform>; guest images at stage/images
    case "$PLATFORM" in
        linux|darwin) printf '%s' "$STAGE_RESOURCES/qemu/$PLATFORM" ;;
        *) printf '%s' "$STAGE_RESOURCES/qemu/linux" ;;
    esac
}

needs_artifacts() {
    # need QEMU binary + guest kernel/rootfs + the debug key (build-guest.sh
    # generates it) — missing any => not ready.
    # H-37: build-guest.sh suffixes images with -arm64 for arm64 targets
    # (its default --arch is the HOST arch). The old un-suffixed checks never
    # matched on Apple Silicon, so needs_artifacts() was always true and the
    # script demanded (or ran) a full rebuild every single time.
    qemu=$(artifact_dir)
    [ -x "$qemu/qemu-system-x86_64" ] || [ -x "$qemu/qemu-system-aarch64" ] || return 0
    case "$(uname -m 2>/dev/null)" in
        aarch64|arm64) img_suffix="-arm64" ;;
        *) img_suffix="" ;;
    esac
    [ -f "$STAGE_IMAGES/root${img_suffix}.qcow2" ] || return 0
    [ -f "$STAGE_IMAGES/vmlinuz${img_suffix}.bin" ] || return 0
    [ -f "$STAGE_IMAGES/vm-debug" ] || return 0
    return 1
}

build_artifacts() {
    say "building QEMU ($PLATFORM) and guest images — this is the long step (~8 GB disk, network)…"
    ( cd "$ROOT" && bash scripts/build-qemu.sh "$PLATFORM" 2>&1 ) || die "build-qemu.sh failed"
    ( cd "$ROOT" && bash scripts/build-guest.sh 2>&1 ) || die "build-guest.sh failed"
}

if [ "$FAST" = 0 ] && needs_artifacts; then
    if [ "$YES" = 1 ]; then
        build_artifacts
    else
        printf 'setup: staged artifacts are missing; build QEMU + guest images now? [y/N] '
        read -r REPLY
        case "$REPLY" in y|Y|yes) build_artifacts ;; *) say "artifacts NOT built — vb will fail at start until you run this without --fast";; esac
    fi
else
    say "staged artifacts: $( needs_artifacts; [ $? -eq 1 ] && echo already-built || echo 'missing (--fast)')"
fi

# ---- phase 3: install the launcher ------------------------------------------
# Self-locating (survives the ~/.local/bin symlink), bakes the staged roots so
# a plain `vb` works in any shell/terminal. Engine precedence is flag > env >
# default (see vb-bin/src/paths.rs), so the launcher passes a flag ONLY when
# the env var is unset — any VALENCEBOX_* override reaches vb intact.
mkdir -p "$ROOT/stage/bin"
{
    printf '%s\n' '#!/bin/sh'
    printf '%s\n' '# vb — ValenceBox CLI launcher (self-locating; managed by scripts/setup.sh)'
    printf '%s\n' '# This file is generated — edit scripts/setup.sh instead.'
    printf '%s\n' "# This launcher was created for the repo at: $ROOT"
    printf '%s\n' '# It resolves its own path so it keeps working if you move the repo.'
    printf '%s\n' '# ---- auto-derived (edit scripts/setup.sh to change) ----'
    printf '%s\n' 'SELF="$0"'
    printf '%s\n' 'while [ -L "$SELF" ]; do'
    printf '%s\n' '    LINK="$(readlink "$SELF")"'
    printf '%s\n' '    case "$LINK" in'
    printf '%s\n' '        /*) SELF="$LINK" ;;'
    printf '%s\n' '        *)  SELF="$(CDPATH= cd -- "$(dirname -- "$SELF")" && pwd -P)/$LINK" ;;'
    printf '%s\n' '    esac'
    printf '%s\n' 'done'
    printf '%s\n' 'ROOT="$(CDPATH= cd -- "$(dirname -- "$SELF")/../.." && pwd -P)"'
    printf '%s\n' 'BIN="$ROOT/engine-rs/target/release/vb-bin"'
    printf '%s\n' '[ -x "$BIN" ] || BIN="$ROOT/engine-rs/target/debug/vb-bin"'
    printf '%s\n' '[ -x "$BIN" ] || { echo "vb: engine-rs binary not built — run scripts/setup.sh" >&2; exit 1; }'
    printf '%s\n' '# Staged roots are baked in; flags only when the env var is unset (engine: flag > env).'
    printf '%s\n' '[ -n "${VALENCEBOX_RESOURCES_ROOT:-}" ] || set -- --resources-root "$ROOT/stage/resources" "$@"'
    printf '%s\n' '[ -n "${VALENCEBOX_IMAGES_ROOT:-}" ] || set -- --images-root "$ROOT/stage/images" "$@"'
    printf '%s\n' 'exec "$BIN" "$@"'
} > "$LAUNCHER"
chmod +x "$LAUNCHER"
say "launcher installed: $LAUNCHER"

# ---- phase 4: shell visibility ----------------------------------------------
if [ "$INSTALL" = 1 ]; then
    mkdir -p "$HOME/.local/bin"
    if ln -sf "$LAUNCHER" "$HOME/.local/bin/vb" 2>/dev/null; then
        say "symlinked ~/.local/bin/vb (make sure that dir is on your PATH)"
    else
        say "could not symlink ~/.local/bin/vb — add $ROOT/stage/bin to your PATH"
    fi
fi

# ---- executed mode: final status --------------------------------------------
say "done — add to your shell config once:"
say "  export PATH=\"$ROOT/stage/bin:\$PATH\""
[ "$INSTALL" = 1 ] || say "  (or rerun: bash scripts/setup.sh --install for ~/.local/bin/vb)"
say "then: vb ls"
exit 0
