#!/bin/sh
# Final sync flush (design item 31): one-shot unison with GUEST-WINS
# preference. The running loop uses -prefer /host-workspace (host dir is
# canonical); the final push must use -prefer /workspace -force /workspace
# so guest edits always propagate to the host and conflicts never resolve
# toward the host. The running loop rebuilds its unison archive on every
# start, so the flush can safely share it (see the unison call below).
#
# Never fails shutdown: a broken mount or a hung share must not block the
# stop — the worker reports "final flush incomplete" when the grace expires.
set -e
HOME=/root; export HOME

log() {
  echo "shutdown-flush: $*"
  # Append to the log file too: at shutdown this is the only durable record
  # (stdout goes to a journal that dies with the VM).
  echo "$(date -Is) shutdown-flush: $*" >>/var/log/shutdown-flush.log 2>/dev/null || true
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

# Same ignore set as the running loop (workspace-sync.sh). No dedicated
# archive dir: unison 2.51 has no -archive command-line option, and the
# running loop rebuilds /root/.unison from scratch on every start, so
# reusing its archive is safe — and lets the flush diff against the state
# the loop last synced.
unison /host-workspace /workspace \
  -batch -auto -prefer /workspace -force /workspace \
  -ignore 'Name node_modules' \
  -ignore 'Name .git' \
  -ignore 'Name .DS_Store' \
  -ignore 'Name lost+found' \
  -ignore 'Name .valence-sync-marker' \
  -ignore 'Name .nephelemeta' \
  -ignore 'Name *.nephelemeta' \
  >>/var/log/shutdown-flush.log 2>&1 \
  || log "unison exited nonzero (see /var/log/shutdown-flush.log) — final flush may be incomplete"

# Unmount the davfs mirror now, while valencebox-mux is still alive, so davfs2
# flushes any remaining upload and exits cleanly. Fall back to lazy umount so
# a dead share relay can never stall shutdown.
umount /host-workspace 2>/dev/null || umount -l /host-workspace 2>/dev/null || true
rm -f /var/run/mount.davfs/host-workspace.pid

log "done"
exit 0
