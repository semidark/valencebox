#!/usr/bin/env bash
# Recreate (real registry) or clone (scratch) the persisted mytestvm.
#
#   ./recreate-mytestvm.sh [--id mytestvm] [--go] [--scratch] [--workspace <dir>]
#
#   (no --go)  : print the exact commands + note (dry run, changes nothing)
#   --go       : execute the commands
#   --scratch  : use /tmp/opencode/vb-repro/{state,runtime,ws} instead of the
#                real registry (default workspace: /tmp/opencode/vb-repro/ws)
#   --id <name>: VM id (default mytestvm; use a new id for a clone)
#   --workspace <dir>: override the host workspace (real mode default:
#                      /home/semidark/Projects/test)
#
# The seed + vm config are the two files that reproduce mytestvm's guest:
#   --user-data cloud-init-mytestvm.yaml   (opencode+MCP stack, provisioning)
#   --config    mytestvm.sandbox.config.json (egress/secrets/ports/balloon)
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
VB="${VB:-vb}"
ID="mytestvm"
GO=0
SCRATCH=0
WS=""

while [ "$#" -gt 0 ]; do
  case "$1" in
    --id) ID="${2:?--id needs a name}"; shift 2 ;;
    --go) GO=1; shift ;;
    --scratch) SCRATCH=1; shift ;;
    --workspace) WS="${2:?--workspace needs a dir}"; shift 2 ;;
    *) echo "unknown arg: $1" >&2; exit 2 ;;
  esac
done

GOPTS=""
BASE="--config $HERE/mytestvm.sandbox.config.json"
if [ "$SCRATCH" = 1 ]; then
  GOPTS="--state-dir /tmp/opencode/vb-repro/state --runtime-dir /tmp/opencode/vb-repro/runtime"
  [ -n "$WS" ] || WS="/tmp/opencode/vb-repro/ws/$ID"
  mkdir -p /tmp/opencode/vb-repro/state /tmp/opencode/vb-repro/runtime "/tmp/opencode/vb-repro/ws"
else
  [ -n "$WS" ] || WS="/home/semidark/Projects/test"
fi

C1="$VB --yes $GOPTS $BASE create $ID --workspace $WS --mem-mb 4096 --cpus 2 --workspace-mb 10240 --user-data $HERE/cloud-init-mytestvm.yaml"
C2="$VB $GOPTS start $ID"
C3="$VB $GOPTS ssh $ID -- 'tail -20 /root/valencebox-provision.log 2>/dev/null || echo no-log-yet'"
C4="$VB --yes $GOPTS rm $ID --yes"

echo "== host preflight =="
if [ -x "$HOME/.agents/skills/valencebox/scripts/host-status.sh" ]; then
  sh "$HOME/.agents/skills/valencebox/scripts/host-status.sh" | grep -E "verdict|mem|disk|vms" || true
elif command -v "$VB" >/dev/null; then
  "$VB" ls | head -5
fi

echo
echo "== commands =="
echo "  $C1"
echo "  $C2"
echo "  $C3"
echo "  (teardown: $C4)"
echo

if [ "$GO" = 1 ]; then
  echo "== executing =="
  eval "$C1"
  eval "$C2"
  echo "waiting for first boot + provisioning... SSH in with:"
  echo "  $C3"
fi
