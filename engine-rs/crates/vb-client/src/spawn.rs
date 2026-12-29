//! Worker argv construction and the spawn-and-retry loop
//! (`client.ts` `spawnWorker` :109-139 / `spawnAndConnect` :303-323).
//!
//! Process launch, log-file handling and pidfile reads are injected via
//! [`Spawn`]; this module owns the *decision* layer: the exact argv
//! (including `--protocol-version` and the observability `--op`), the
//! sanitized environment handed to the child, and the startup retry window
//! (per-attempt 5 s connect budget, 100 ms retry interval, 15 s default
//! total budget, 20-line log tail on expiry).
//!
//! The spawn target is the **native workerd binary** (`vb-workerd`, the
//! `worker-main.ts` replacement): the caller resolves the binary path and
//! hands it as [`SpawnRequest::worker_binary`], and the argv is only the
//! worker's flags — the Node-era script-path `argv[0]` and Node-binary
//! resolution are gone (the oracle's `findNodeBinary` mirror stays in
//! [`crate::env`] for characterization, unused by this path). The built argv
//! is exactly what `vb-workerd`'s `parse_worker_argv` accepts.

use crate::client::{read_worker_nonce, ClientError, ConnectOptions, VmClient};
use crate::env::sanitize_worker_env;
use crate::transport::{Clock, ConnectRequest, Connector};

/// Total startup budget when the caller does not override
/// (`spawnAndConnect`: `connectTimeoutMs ?? 15_000`).
pub const DEFAULT_STARTUP_TIMEOUT_MS: u64 = 15_000;
/// Per-attempt connect budget (`spawnAndConnect` passes 5 000 to every
/// `VmClient.connect`).
pub const ATTEMPT_CONNECT_TIMEOUT_MS: u64 = 5_000;
/// Pause between failed attempts (`setTimeout(r, 100)`).
pub const RETRY_INTERVAL_MS: u64 = 100;
/// Log lines carried in the failure error (`tailFile(logFile, 20)`).
pub const LOG_TAIL_LINES: usize = 20;

/// Everything the worker needs from its launcher (subset of
/// `WorkerSpawnOptions` that shapes argv; paths are strings in the oracle).
/// The native workerd needs no script path — the binary *is* the entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkerArgs<'a> {
    pub vm_id: &'a str,
    pub state_dir: &'a str,
    pub runtime_dir: &'a str,
    pub resource_root: &'a str,
    pub images_root: &'a str,
    pub host_config_path: &'a str,
    /// Operation id for this client action (observability); passed as
    /// `--op` so the worker's startup trail is greppable.
    pub op: Option<&'a str>,
    /// Extra worker args (e.g. `--allow-base-mismatch`), appended verbatim.
    pub extra_args: Vec<String>,
}

/// The exact argv handed to the workerd binary — the oracle's flag list
/// (`client.ts:115-126`), protocol version included, minus the Node-era
/// script-path `argv[0]`. This is what `vb-workerd`'s `parse_worker_argv`
/// parses.
pub fn build_worker_argv(args: &WorkerArgs<'_>) -> Vec<String> {
    let mut argv = vec![
        "--vm-id".to_string(),
        args.vm_id.to_string(),
        "--state-dir".to_string(),
        args.state_dir.to_string(),
        "--runtime-dir".to_string(),
        args.runtime_dir.to_string(),
        "--resource-root".to_string(),
        args.resource_root.to_string(),
        "--images-root".to_string(),
        args.images_root.to_string(),
        "--host-config".to_string(),
        args.host_config_path.to_string(),
        "--protocol-version".to_string(),
        vb_rpc::PROTOCOL_VERSION.to_string(),
    ];
    if let Some(op) = args.op {
        argv.push("--op".to_string());
        argv.push(op.to_string());
    }
    argv.extend(args.extra_args.iter().cloned());
    argv
}

/// What the launcher started (oracle `{ pid, logFile }`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpawnedWorker {
    pub pid: u32,
    pub log_file: String,
}

/// The full launch request: resolved native workerd binary, its flag argv
/// and the *already sanitized* environment. Implementations do the real
/// work (detached spawn, stdio appended to the log file, unref); they must
/// not assume the worker stays alive — connect proves it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpawnRequest<'a> {
    pub worker_binary: &'a str,
    pub argv: &'a [String],
    pub env: &'a [(String, String)],
}

/// Injected process/file effects around the worker lifecycle.
pub trait Spawn {
    /// Launch the detached worker. `Err(message)` carries the launch
    /// failure (oracle: "failed to spawn worker").
    fn spawn(&self, req: &SpawnRequest<'_>) -> Result<SpawnedWorker, String>;

    /// Raw pidfile text at `<runtime_dir>/worker.pid`, or `None` when
    /// missing/unreadable. Parsing is [`read_worker_nonce`] (pure).
    fn read_pidfile(&self, runtime_dir: &str) -> Option<String>;

    /// Tail of the worker log (oracle `tailFile`: trimmed, last `lines`
    /// lines joined; "(no log)" when unreadable).
    fn log_tail(&self, log_file: &str, lines: usize) -> String;
}

/// Options for [`spawn_and_connect`].
#[derive(Clone, Debug)]
pub struct SpawnAndConnectOptions<'a> {
    /// Worker identity/paths (shapes argv and the pidfile lookup).
    pub worker: WorkerArgs<'a>,
    /// The environment to sanitize and hand to the worker.
    pub env: Vec<(String, String)>,
    /// The resolved native workerd binary to exec. The caller owns the
    /// resolution (env override → executable sibling → packaged resource);
    /// this crate stays pure and never probes the filesystem.
    pub worker_binary: String,
    /// Reported to the worker as `clientVersion`.
    pub build_version: Option<&'a str>,
    /// Operation id stamped onto every RPC of the session.
    pub op: Option<&'a str>,
    /// Total startup budget (default 15 s).
    pub connect_timeout_ms: Option<u64>,
}

/// `vb start` / Electron start: spawn the workerd once, then retry the
/// whole connect+handshake until the budget expires — the
/// oracle's `try { return await VmClient.connect(...) } catch` wraps the
/// handshake too, so an `auth-required` or transport failure during
/// `vm.hello` is retried like a refused connection. On expiry the error
/// carries the last failure message and the tail of `worker.log` (the
/// failure reason is also in `<vm-dir>/state/last-exit` — outside this
/// boundary).
///
/// A *protocol mismatch* is not an error here: `VmClient.connect` resolves
/// with a mismatched client and the loop returns it (escape hatch intact).
///
/// The pidfile nonce is re-read on **every** attempt (the oracle's
/// `VmClient.connect` reads it per attempt, :230), so a worker that only
/// publishes its pidfile late still authenticates.
pub fn spawn_and_connect(
    spawn: &dyn Spawn,
    connector: &dyn Connector,
    clock: &dyn Clock,
    opts: &SpawnAndConnectOptions<'_>,
) -> Result<VmClient, ClientError> {
    let argv = build_worker_argv(&opts.worker);
    // M-22: the worker runs on the same host as this process; on Windows
    // env names are case-insensitive, so the denylist must match that way.
    let sanitized = sanitize_worker_env(&opts.env, cfg!(windows));
    let spawned = spawn
        .spawn(&SpawnRequest {
            worker_binary: &opts.worker_binary,
            argv: &argv,
            env: &sanitized,
        })
        .map_err(ClientError::Spawn)?;

    let budget = opts.connect_timeout_ms.unwrap_or(DEFAULT_STARTUP_TIMEOUT_MS);
    let deadline = clock.now_ms() + budget;
    loop {
        let request = ConnectRequest {
            runtime_dir: opts.worker.runtime_dir.to_string(),
            connect_timeout_ms: ATTEMPT_CONNECT_TIMEOUT_MS,
        };
        let attempt = connector
            .connect(&request)
            .map_err(ClientError::Transport)
            .and_then(|conn| {
                let nonce = spawn
                    .read_pidfile(opts.worker.runtime_dir)
                    .and_then(|raw| read_worker_nonce(&raw));
                VmClient::connect(
                    conn,
                    ConnectOptions {
                        build_version: opts.build_version.map(str::to_string),
                        nonce,
                        op: opts.op.map(str::to_string),
                    },
                )
            });
        match attempt {
            Ok(client) => return Ok(client),
            Err(err) => {
                if clock.now_ms() >= deadline {
                    let tail = spawn.log_tail(&spawned.log_file, LOG_TAIL_LINES);
                    return Err(ClientError::WorkerDidNotComeUp {
                        last_error: err.to_string(),
                        log_tail: tail,
                    });
                }
                clock.sleep_ms(RETRY_INTERVAL_MS);
            }
        }
    }
}