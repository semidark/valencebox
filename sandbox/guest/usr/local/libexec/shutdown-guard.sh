#!/bin/sh
# ValenceBox shutdown progress guard.
#
# Armed by shutdown-flush.sh at the start of every shutdown/reboot, in a
# session that survives the shutdown (KillMode=none transient unit + setsid).
#
# Why: this image intermittently hits a systemd 255 job-scheduler lost
# wakeup during poweroff. The transaction stalls with every queued job in
# `waiting`, none `running`, and PID 1 idle in epoll_wait — it never resumes
# on its own, so the host eventually force-kills QEMU (stop reports
# `grace-timeout`). Evidence: captured `systemctl list-jobs` + PID 1 kernel
# stack mid-hang, and instant recovery (< 30 ms) from a `daemon-reload`,
# which forces systemd to re-run the job scheduler.
#
# Strategy: watch the job queue. A stalled transaction is queued jobs > 0
# with zero `running` across several consecutive samples (a legitimately
# slow stop job shows `running` > 0, so it is not touched). First try the
# gentle nudge; if nudges do not recover progress, escalate to
# `systemctl --force <target>`, which issues the reboot syscall directly
# and works even with PID 1 wedged. Everything happens well inside the
# host's 120 s stop grace. A healthy shutdown finishes long before the
# guard acts and reaps it in the final kill-all phase.

LOG=/dev/console
INTERVAL=5
STALL_LIMIT=3        # consecutive stalled samples before a nudge (15 s)
MAX_NUDGES=3
SAMPLES=16           # guard window: 20 s grace + 16 * 5 s = 100 s < 120 s

target=poweroff
if systemctl list-jobs 2>/dev/null | grep -q 'reboot\.target'; then
  target=reboot
fi
echo "valencebox-shutdown-guard: armed (target=$target)" >>"$LOG" 2>&1

# Let the normal shutdown sequence (flush, service stops) get moving first.
sleep 20

stall=0
nudges=0
i=0
while [ "$i" -lt "$SAMPLES" ]; do
  i=$((i + 1))
  sleep "$INTERVAL"
  # A failed list-jobs (transient D-Bus hiccup, e.g. right after a reload)
  # must NOT be mistaken for "transaction finished" — skip the sample.
  jl=$(systemctl list-jobs 2>/dev/null) || continue
  jobs=$(printf '%s\n' "$jl" | grep -cE ' (start|stop) (waiting|running)')
  running=$(printf '%s\n' "$jl" | grep -cE ' (start|stop) running')
  if [ "${jobs:-0}" -eq 0 ]; then
    exit 0    # transaction finished — nothing left to guard
  fi
  if [ "${running:-0}" -gt 0 ]; then
    stall=0
    continue
  fi
  stall=$((stall + 1))
  if [ "$stall" -lt "$STALL_LIMIT" ]; then
    continue
  fi
  if [ "$nudges" -lt "$MAX_NUDGES" ]; then
    nudges=$((nudges + 1))
    echo "valencebox-shutdown-guard: transaction stalled ($jobs jobs, 0 running) — nudge $nudges" >>"$LOG" 2>&1
    systemctl daemon-reload 2>&1
    stall=0
  else
    echo "valencebox-shutdown-guard: nudges did not recover — forcing $target" >>"$LOG" 2>&1
    systemctl --force "$target" 2>&1
    exit 0
  fi
done

jobs=$(systemctl list-jobs 2>/dev/null | grep -cE ' (start|stop) (waiting|running)')
if [ "${jobs:-0}" -gt 0 ]; then
  echo "valencebox-shutdown-guard: window expired with $jobs jobs pending — forcing $target" >>"$LOG" 2>&1
  systemctl --force "$target" 2>&1
fi
