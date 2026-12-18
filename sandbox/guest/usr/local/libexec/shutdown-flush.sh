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

# Arm the shutdown progress guard (see shutdown-guard.sh for why). This unit
# stops on every shutdown/reboot path, so arming here covers them all.
# DefaultDependencies=no is REQUIRED: a transient unit created while the
# shutdown transaction is running otherwise gets the implicit
# Conflicts=shutdown.target edge, and systemd refuses the start ("Transaction
# ... is destructive") — verified on this image. KillMode=none plus setsid
# lets the guard survive shutdown: the transient unit's main process exits
# immediately after setsid-ing the real guard, so its (re)start completes
# instantly and cannot stall the transaction; a healthy shutdown reaps the
# guard in the final kill-all phase.
systemd-run --collect --unit=valencebox-shutdown-guard \
  --property=KillMode=none --property=DefaultDependencies=no \
  /bin/sh -c 'setsid /usr/local/libexec/shutdown-guard.sh >/dev/null 2>&1 </dev/null & exit 0' \
  >/dev/null 2>&1 || true

if ! mountpoint -q /workspace; then
  log "/workspace not mounted — nothing to flush"
  exit 0
fi

# Usable mount check (same as workspace-sync.sh): a stale davfs mount passes
# mountpoint -q but any I/O fails (ENOTCONN).
host_ws_ok() {
  mountpoint -q /host-workspace && ls /host-workspace >/dev/null 2>&1
}

# The davfs daemon may have been a child of workspace-sync's cgroup, so
# stopping the sync loop (which this unit orders Before, i.e. runs first at
# shutdown) takes the mount down with it. Repair/remount the share here —
# the mux tunnel and the davfs secrets (mount-share) are still alive at this
# point in the shutdown ordering.
if ! host_ws_ok; then
  # Unmount unconditionally: on a stale FUSE endpoint `mountpoint -q` itself
  # fails (ENOTCONN), so a mountpoint guard would skip the very umount the
  # stale case needs. `umount -l` on a not-mounted path is a harmless error.
  umount -l /host-workspace 2>/dev/null || true
  rm -f /var/run/mount.davfs/host-workspace.pid
  share_url=$(grep -v '^#' /etc/davfs2/secrets 2>/dev/null | grep -v '^$' | head -1 | awk '{print $1}')
  if [ -n "$share_url" ]; then
    for attempt in 1 2 3; do
      host_ws_ok && break
      mount -t davfs "$share_url" /host-workspace >/dev/null 2>&1 || true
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

# Detach the davfs mirror now, while the mux relay is still alive (this unit is
# ordered After=valencebox-mux, so the tunnel is up here). If we leave it
# mounted, the final shutdown umount runs AFTER valencebox-mux is gone and
# davfs blocks on the dead WebDAV backend — stalling the guest until the host
# force-kills (exactly what made `vb stop` burn the full grace). Lazy umount
# detaches the mount from the namespace immediately and never blocks.
umount -l /host-workspace 2>/dev/null || true

log "done"
exit 0
