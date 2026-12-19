#!/bin/sh
# Bidir sync loop between /workspace (native qcow2) and /host-workspace (WebDAV).
# Uses unison -repeat with marker-file guard.
set -e

HOME=/root; export HOME
mkdir -p /root/.unison

unison_pid=""
readdir_pid=""
cleanup() {
  trap '' TERM INT
  if [ -n "$readdir_pid" ]; then
    kill "$readdir_pid" 2>/dev/null || true
    readdir_pid=""
  fi
  if [ -n "$unison_pid" ]; then
    kill "$unison_pid" 2>/dev/null || true
    wait "$unison_pid" 2>/dev/null || true
    unison_pid=""
  fi
  umount /host-workspace 2>/dev/null || umount -l /host-workspace 2>/dev/null || true
  rm -f /var/run/mount.davfs/host-workspace.pid
  exit 0
}
trap cleanup TERM INT

# Wait for /workspace mount (belt-and-suspenders with systemd unit deps)
for i in $(seq 30); do
  mountpoint -q /workspace && break
  sleep 1 &
  wait $!
done
mountpoint -q /workspace || exit 1

# Mount WebDAV share with retries
share_url=$(grep -v '^#' /etc/davfs2/secrets 2>/dev/null | grep -v '^$' | head -1 | awk '{print $1}')
[ -n "$share_url" ] || exit 1

# Helper: check if /host-workspace is a usable mount (not stale FUSE).
# A stale davfs mount passes `mountpoint -q` but any I/O returns ENOTCONN
# ("Transport endpoint is not connected").
host_ws_ok() {
  mountpoint -q /host-workspace && ls /host-workspace >/dev/null 2>&1
}

# Clean up any leftover davfs pidfile or stale FUSE endpoint before mounting.
if ! host_ws_ok && [ -d /host-workspace ]; then
  umount -l /host-workspace 2>/dev/null || true
  rm -f /var/run/mount.davfs/host-workspace.pid
fi

for attempt in 1 2 3; do
  host_ws_ok && break
  mount -t davfs "$share_url" /host-workspace 2>/dev/null && break
  sleep 5 &
  wait $!
done
host_ws_ok || exit 1

# Wait for sync marker (host writes this after starting the WebDAV server)
while ! [ -f /host-workspace/.valence-sync-marker ]; do
  sleep 2 &
  wait $!
done

# Rebuild unison archive on each start (qcow2 is a host-canonical cache)
rm -f /root/.unison/*

# davfs2/unison cache-coherence heartbeat. From its 2nd pass, unison skips
# opendir() on a directory whose stat() mtime+inode match its archive
# (dirFastCheck, update.ml:dirContentsClearlyUnchanged). davfs2 never
# refreshes a directory's cached mtime on stat (only opendir/lookup issue a
# PROPFIND), so without a periodic readdir, a host-side file created after
# unison's last full scan is invisible forever. This loop's plain `ls`
# (opendir only, no child stats) forces one cheap PROPFIND every 2s, keeping the
# davfs2 root mtime honest so unison's dirFastCheck can never freeze.
# (Unmounted by cleanup below.)
( while :; do
    sleep 2
    ls /host-workspace >/dev/null 2>&1 || true
  done ) &
readdir_pid=$!

# Repeat sync loop — run as a tracked child so SIGTERM (via KillMode=mixed)
# triggers our trap to stop unison and cleanly unmount /host-workspace inside
# this unit's private mount namespace before mount.davfs is signaled.
# NOTE: &> is a bashism; this script runs under dash (#!/bin/sh). Use POSIX
# redirect: >/var/log/unison.log 2>&1
unison /host-workspace /workspace \
  -batch -auto -prefer /host-workspace -repeat 2 \
  -ignore 'Name node_modules' \
  -ignore 'Name .git' \
  -ignore 'Name .DS_Store' \
  -ignore 'Name lost+found' \
  -ignore 'Name .valence-sync-marker' \
  -ignore 'Name .nephelemeta' \
  -ignore 'Name *.nephelemeta' \
  >/var/log/unison.log 2>&1 &
unison_pid=$!

set +e
wait "$unison_pid"
rc=$?
unison_pid=""
if [ -n "$readdir_pid" ]; then
  kill "$readdir_pid" 2>/dev/null || true
  readdir_pid=""
fi
umount /host-workspace 2>/dev/null || umount -l /host-workspace 2>/dev/null || true
rm -f /var/run/mount.davfs/host-workspace.pid
exit "$rc"
