#!/bin/sh
# Final sync flush (design item 31): one-shot unison with GUEST-WINS
# preference. The running loop uses -prefer /host-workspace (host dir is
# canonical while it runs); the final push uses -prefer /workspace so guest
# edits always reach the host and GENUINE conflicts never resolve toward the
# host.
#
# -force /workspace was REMOVED (review C-02): it turned unison into a
# destructive one-way mirror from guest to host, so stopping a VM before the
# sync loop's first pass completed (empty /workspace) silently deleted every
# non-ignored file in the canonical host workspace. The flush now only runs
# when a completed sync pass is PROVABLE:
#   - /workspace is mounted,
#   - the WebDAV share is usable (host_ws_ok), and
#   - the host-written sync marker is present, and
#   - a unison archive exists. workspace-sync.sh wipes /root/.unison/* on
#     every boot (line 68), so archive presence proves >= 1 completed unison
#     pass in THIS boot; absence is treated conservatively (skip the flush).
# With -force gone, unison diffs both trees against that archive instead of
# mirroring: host files created/edited after the last sync pass are pushed to
# the guest, never deleted, and guest preference applies only where the
# archive proves a real conflict (both sides changed).
#
# Never fails shutdown: a broken mount, a hung share, or a missing marker/
# archive must not block the stop. Every failure mode is logged and skipped —
# the worker reports "final flush incomplete" only if the whole stop grace
# expires. The flush must never delete host files.
set -e

# Test-only overrides (guest/tests drives this script without a guest rootfs);
# defaults are the production paths. Same convention as VB_EGRESS_READY_TIMEOUT
# in valencebox-egress-ready.sh.
: "${VB_FLUSH_HOME:=/root}"
: "${VB_FLUSH_LOG:=/var/log/shutdown-flush.log}"
: "${VB_FLUSH_MARKER:=/host-workspace/.valence-sync-marker}"
HOME=$VB_FLUSH_HOME; export HOME

log() {
  echo "shutdown-flush: $*"
  # Append to the log file too: at shutdown this is the only durable record
  # (stdout goes to a journal that dies with the VM).
  echo "$(date -Is) shutdown-flush: $*" >>"$VB_FLUSH_LOG" 2>/dev/null || true
}

if ! mountpoint -q /workspace; then
  log "/workspace not mounted — nothing to flush"
  exit 0
fi

# Usable mount check (same as workspace-sync.sh): a stale davfs mount passes
# mountpoint -q but any I/O fails (ENOTCONN).
host_ws_ok() {
  mountpoint -q /host-workspace && ls /host-workspace >/dev/null 2>&1
}

# workspace-sync.service mounts /host-workspace in its own private mount
# namespace and unmounts it on stop. Mount the share privately in this unit's
# namespace (PrivateMounts=yes) — the mux tunnel and davfs secrets are still
# alive at this point in the shutdown ordering, and PID 1 never sees this mount
# in /proc/self/mountinfo.
if ! host_ws_ok; then
  umount -l /host-workspace 2>/dev/null || true
  rm -f /var/run/mount.davfs/host-workspace.pid
  share_url=$(grep -v '^#' /etc/davfs2/secrets 2>/dev/null | grep -v '^$' | head -1 | awk '{print $1}')
  if [ -n "$share_url" ]; then
    for attempt in 1 2 3; do
      host_ws_ok && break
      mount -t davfs "$share_url" /host-workspace >/dev/null 2>&1 && break
      sleep 2
    done
  fi
fi
if ! host_ws_ok; then
  log "/host-workspace not usable — final flush incomplete; host dir may lack the last edits"
  exit 0
fi

# Flush guard (C-02). The sync marker is host-written once the WebDAV server
# is up; the unison archive (in $HOME/.unison, i.e. /root/.unison) is wiped by
# workspace-sync.sh on every boot, so its presence is proof that unison
# completed at least one pass against THIS tree in THIS boot. If either is
# missing the guest view of the workspace is unproven — the canonical host
# tree is left exactly as it is.
unison_archive_present() {
  for _unison_archive in "$HOME"/.unison/ar*; do
    [ -e "$_unison_archive" ] && return 0
    break
  done
  return 1
}
if [ ! -f "$VB_FLUSH_MARKER" ]; then
  log "final flush skipped: no sync marker ($VB_FLUSH_MARKER) — host workspace is canonical and untouched"
  exit 0
fi
if ! unison_archive_present; then
  log "final flush skipped: no unison archive — host workspace is canonical and untouched"
  exit 0
fi

# Same ignore set as the running loop (workspace-sync.sh). No dedicated
# archive dir: unison 2.51 has no -archive command-line option, and the
# running loop rebuilds /root/.unison from scratch on every start, so
# reusing its archive is safe — and lets the flush diff against the state
# the loop last synced. The archive presence check above is what makes that
# reuse safe: the only way an archive can exist here is a completed pass in
# this boot.
unison /host-workspace /workspace \
  -batch -auto -prefer /workspace \
  -ignore 'Name node_modules' \
  -ignore 'Name .git' \
  -ignore 'Name .DS_Store' \
  -ignore 'Name lost+found' \
  -ignore 'Name .valence-sync-marker' \
  -ignore 'Name .nephelemeta' \
  -ignore 'Name *.nephelemeta' \
  >>"$VB_FLUSH_LOG" 2>&1 \
  || log "unison exited nonzero (see $VB_FLUSH_LOG) — final flush may be incomplete"

# Unmount the davfs mirror now, while valencebox-mux is still alive, so davfs2
# flushes any remaining upload and exits cleanly. Fall back to lazy umount so
# a dead share relay can never stall shutdown.
umount /host-workspace 2>/dev/null || umount -l /host-workspace 2>/dev/null || true
rm -f /var/run/mount.davfs/host-workspace.pid

log "done"
exit 0
