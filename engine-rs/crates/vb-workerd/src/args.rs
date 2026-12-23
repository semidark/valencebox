//! §0 argv contract — mirrors `parseWorkerArgv` (`worker-main.ts:84-120`).
//!
//! Every location is passed explicitly by the spawning client (the worker
//! never guesses roots): `--vm-id --state-dir --runtime-dir --resource-root
//! --images-root --host-config --protocol-version [--op <id>]
//! [--allow-base-mismatch]`. Errors carry the usage line, like the oracle.

use vb_cli::validate::parse_vm_id;

/// Parsed worker arguments (identical field set to the TS `WorkerArgs`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkerArgs {
    pub vm_id: String,
    pub state_dir: String,
    pub runtime_dir: String,
    pub resource_root: String,
    pub images_root: String,
    pub host_config_path: String,
    /// Protocol version the spawning client claims; the worker's compiled-in
    /// `vb_rpc::PROTOCOL_VERSION` stays authoritative (handshake refusal).
    pub client_protocol_version: i64,
    /// Override the refuse-boot base-hash check (design item 22).
    pub allow_base_mismatch: bool,
    /// Operation id of the spawning client action (Per-VM observability).
    pub op: Option<String>,
}

const USAGE: &str = "usage: worker-main --vm-id <id> --state-dir <dir> --runtime-dir <dir> \
--resource-root <dir> --images-root <dir> --host-config <path> --protocol-version <n> \
[--op <id>] [--allow-base-mismatch]";

/// Parse `argv` (without program name). Error strings match the oracle's
/// `worker: ...` prefixes plus the usage line.
pub fn parse_worker_argv(argv: &[String]) -> Result<WorkerArgs, String> {
    let mut flags: Vec<(String, String)> = Vec::new();
    let mut allow_base_mismatch = false;
    let mut i = 0;
    while i < argv.len() {
        let a = &argv[i];
        if a == "--allow-base-mismatch" {
            allow_base_mismatch = true;
            i += 1;
            continue;
        }
        if !a.starts_with("--") {
            return Err(format!("worker: unexpected argument '{a}'\n{USAGE}"));
        }
        let value = argv.get(i + 1);
        if value.is_none() || value.is_some_and(|v| v.starts_with("--")) {
            return Err(format!("worker: {a} requires a value\n{USAGE}"));
        }
        flags.push((a[2..].to_string(), value.unwrap().clone()));
        i += 2;
    }
    let need = |name: &str| -> Result<String, String> {
        flags
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.clone())
            .ok_or_else(|| format!("worker: missing --{name}\n{USAGE}"))
    };
    let vm_id = need("vm-id")?;
    // Same id rules as the CLI (VM_ID_RE: ^[a-z0-9._-]{1,32}$, no `.`/`..`).
    parse_vm_id(&vm_id).map_err(|e| format!("worker: {e}\n{USAGE}"))?;
    let protocol = need("protocol-version")?;
    let client_protocol_version: i64 = protocol
        .parse::<i64>()
        .map_err(|_| format!("worker: --protocol-version must be an integer\n{USAGE}"))?;
    Ok(WorkerArgs {
        vm_id,
        state_dir: need("state-dir")?,
        runtime_dir: need("runtime-dir")?,
        resource_root: need("resource-root")?,
        images_root: need("images-root")?,
        host_config_path: need("host-config")?,
        client_protocol_version,
        allow_base_mismatch,
        op: flags
            .iter()
            .find(|(k, _)| k == "op")
            .map(|(_, v)| v.clone()),
    })
}
