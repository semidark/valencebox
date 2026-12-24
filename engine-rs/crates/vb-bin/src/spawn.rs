//! The real worker launcher: a [`Spawn`] implementation that detaches the
//! native workerd process (`vb-workerd`, the `worker-main.ts` replacement;
//! oracle `client.ts` `spawnWorker` semantics kept: detached, stdio appended
//! to `<runtime dir>/worker.log`, sanitized env).
//!
//! Tests never construct this — they inject a fake `Spawn` (no workerd, no
//! QEMU). The launch is fire-and-forget: `spawn_and_connect` proves liveness
//! by connecting, exactly like the oracle.

use std::fs::OpenOptions;
use std::process::{Command, Stdio};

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
        let child = Command::new(req.worker_binary)
            .args(req.argv)
            .env_clear()
            .envs(req.env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::null())
            .stdout(Stdio::from(log))
            .stderr(Stdio::from(log_err))
            .spawn()
            .map_err(|e| format!("failed to spawn worker: {e}"))?;
        // Detach semantics: std has no setsid/`unref`; a plain child already
        // outlives this short-lived CLI process on unix (no job control kill).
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
