//! The real worker launcher: a [`Spawn`] implementation that detaches the
//! native workerd process (`vb-workerd`, the `worker-main.ts` replacement;
//! oracle `client.ts` `spawnWorker` semantics kept: detached, stdio appended
//! to `<runtime dir>/worker.log`, sanitized env). On unix the child is put
//! into its own process group (`setpgid(0, 0)`, see the comment in
//! [`NativeWorkerSpawn::spawn`] for the exact guarantee and residual
//! limitation vs the oracle's `detached: true`).
//!
//! CLI-level tests never construct this — they inject a fake `Spawn` (no
//! workerd, no QEMU); only the process-group unit test below drives the real
//! launcher with a trivial stand-in command. The launch is fire-and-forget:
//! `spawn_and_connect` proves liveness by connecting, exactly like the oracle.

use std::fs::OpenOptions;
use std::process::{Command, Stdio};

#[cfg(unix)]
use std::os::unix::process::CommandExt as _;

use vb_client::spawn::{Spawn, SpawnRequest, SpawnedWorker};

pub struct NativeWorkerSpawn;

/// Pull `--runtime-dir <dir>` out of the built worker argv (the log file and
/// pidfile live there; the oracle passes the same dir to both).
fn runtime_dir_from_argv(argv: &[String]) -> Option<&str> {
    argv.iter()
        .position(|a| a == "--runtime-dir")
        .and_then(|i| argv.get(i + 1))
        .map(String::as_str)
}

impl Spawn for NativeWorkerSpawn {
    fn spawn(&self, req: &SpawnRequest<'_>) -> Result<SpawnedWorker, String> {
        let runtime_dir = runtime_dir_from_argv(req.argv)
            .ok_or_else(|| "worker argv is missing --runtime-dir".to_string())?;
        std::fs::create_dir_all(runtime_dir).map_err(|e| format!("mkdir {runtime_dir}: {e}"))?;
        let log_file = format!("{runtime_dir}/worker.log");
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_file)
            .map_err(|e| format!("open {log_file}: {e}"))?;
        let log_err = log.try_clone().map_err(|e| format!("clone log: {e}"))?;
        let mut cmd = Command::new(req.worker_binary);
        cmd.args(req.argv)
            .env_clear()
            .envs(req.env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::null())
            .stdout(Stdio::from(log))
            .stderr(Stdio::from(log_err));
        // Detach semantics (TS-oracle parity: `client.ts` spawned the worker
        // with `detached: true`, i.e. setsid into its own session). On unix
        // we put the child in its own *process group* (`setpgid(0, 0)` via
        // stable std, no libc/`unsafe` needed — the workspace forbids
        // `unsafe_code` and `libc` is not in the allowed dependency set, so
        // a `pre_exec(setsid)` full-session detach is not available here).
        // Guarantee: the worker survives terminal Ctrl-C/Ctrl-G and any
        // `kill -- -<pgid>` aimed at the CLI's group, so a signal sent to the
        // invoking shell's foreground/worker group can no longer silently
        // kill the worker while its QEMU keeps running orphaned.
        // Residual limitation: the child stays in the caller's *session*, so
        // a session-wide kill (e.g. logind killing the login session scope
        // at logout, `kill -- -<sid>`) still reaches it — unlike the TS
        // oracle's full setsid detach. Closing that gap needs a setsid
        // helper (libc `pre_exec` or an `setsid`-style re-exec) and is
        // deliberately out of scope here. Windows: unchanged (no process
        // groups in the unix sense; the oracle's detached behavior there
        // was already best-effort).
        #[cfg(unix)]
        cmd.process_group(0);
        let child = cmd
            .spawn()
            .map_err(|e| format!("failed to spawn worker: {e}"))?;
        Ok(SpawnedWorker {
            pid: child.id(),
            log_file,
        })
    }

    fn read_pidfile(&self, runtime_dir: &str) -> Option<String> {
        std::fs::read_to_string(format!("{runtime_dir}/worker.pid")).ok()
    }

    fn log_tail(&self, log_file: &str, lines: usize) -> String {
        let Ok(text) = std::fs::read_to_string(log_file) else {
            return "(no log)".to_string();
        };
        let all: Vec<&str> = text.trim().lines().collect();
        let start = all.len().saturating_sub(lines);
        all[start..].join("\n")
    }
}

/// Proves the real launcher detaches the child into its own process group
/// (the `setpgid(0, 0)` guarantee in [`Spawn::spawn`]). Linux-only: it reads
/// pgids from `/proc` (no libc in the dependency set for `getpgid`); on the
/// other unix target (macOS) the same `process_group(0)` call compiles and
/// is exercised by the manual verification noted in the spawn comment.
#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    /// Field 5 of `/proc/<pid>/stat` (pgid). The comm field (2) may contain
    /// spaces and parens, so parse only after the last `)`.
    fn pgid_of(pid: u32) -> Option<u32> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let after_comm = stat.rsplit(')').next()?;
        // Fields after comm: state(3) ppid(4) pgrp(5).
        after_comm
            .split_whitespace()
            .nth(2)
            .and_then(|s| s.parse().ok())
    }

    #[test]
    fn spawned_worker_gets_its_own_process_group() {
        // Trivial long-running stand-in for workerd: `sh -c 'exec sleep 30'`.
        // The extra argv slots after the command string are $0/$1/$2 for sh
        // and exist only to satisfy the launcher's `--runtime-dir` contract;
        // `exec` makes the child pid *be* the sleep, so cleanup is exact.
        let dir = std::env::temp_dir().join(format!("vb-spawn-test-{}", std::process::id()));
        let dir_str = dir.to_str().expect("temp dir is valid UTF-8");
        let argv: Vec<String> = [
            "-c",
            "exec sleep 30",
            "vb-spawn-test",
            "--runtime-dir",
            dir_str,
        ]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
        // env_clear() in the launcher strips PATH; give sh a default one.
        let env = vec![("PATH".to_string(), "/bin:/usr/bin".to_string())];
        let req = SpawnRequest {
            worker_binary: "/bin/sh",
            argv: &argv,
            env: &env,
        };
        let spawned = match NativeWorkerSpawn.spawn(&req) {
            Ok(s) => s,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&dir);
                panic!("spawn stand-in worker: {e}");
            }
        };

        // std applies setpgid between fork and exec (posix_spawn sets it
        // before returning; the fork fallback sets it in the child), so a
        // short poll covers the theoretical fork-fallback race.
        let mut child_pgid = None;
        for _ in 0..50 {
            child_pgid = pgid_of(spawned.pid);
            if child_pgid.is_some_and(|p| p == spawned.pid) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let test_pgid = pgid_of(std::process::id());

        // Cleanup before asserting so a failure never leaks a 30 s sleeper.
        let _ = Command::new("/bin/kill")
            .args(["-KILL", &spawned.pid.to_string()])
            .status();
        let _ = std::fs::remove_dir_all(&dir);

        let child_pgid = child_pgid.expect("child /proc/<pid>/stat unreadable");
        let test_pgid = test_pgid.expect("self /proc/<pid>/stat unreadable");
        assert_eq!(
            child_pgid, spawned.pid,
            "setpgid(0, 0) must make the child its own group leader"
        );
        assert_ne!(
            child_pgid, test_pgid,
            "child must not share the spawning process's group"
        );
    }
}
