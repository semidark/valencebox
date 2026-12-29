//! [`Cli`] — the real [`VmCommand`] implementation: registry enumeration over
//! the fs store, worker-socket RPC through the injected `Connector`, and
//! worker launch through the injected `Spawn` (tests inject fakes; the
//! binary wires the real adapters).
//!
//! Every refusal is produced by the pinned `vb-cli` message builders, so the
//! exit-code contract is enforced by construction. Verbs whose effects need
//! tooling this crate must not assume fail closed with an explicit message
//! instead of half-doing the work.

use std::path::{Path, PathBuf};

use vb_cli::command::{
    AttachCommand, CreateCommand, DoctorCommand, LogsCommand, LsCommand, ParsedCommand,
    RebuildCommand, RmCommand, SshBridgeCommand, SshCommand, StartCommand, StopCommand,
};
use vb_cli::dispatch::{CommandOutcome, VmCommand, VmStatusProbe};
use vb_cli::egress::EgressConfig;
use vb_cli::exit::CliError;
use vb_cli::messages;
use vb_cli::ssh::{build_ssh_proxy_command, QuoteStyle};
use vb_arbitrate::{HostProbe, MemSpec};
use vb_client::client::read_worker_nonce;
use vb_client::spawn::{spawn_and_connect, Spawn, SpawnAndConnectOptions, WorkerArgs};
use vb_client::transport::{Clock, ConnectRequest, Connector, TransportError};
use vb_client::{ClientError, ConnectOptions, VmClient};
use vb_model::domain::{EgressPolicy, VmId, VmState};
use vb_model::json::{json_number, Value};
use vb_paths::Paths;
use vb_registry::registry::{unclean_start_block, OverlayVerdict, Registry, RegistryEntry};
use vb_registry::RegistryStore;
use vb_rpc::codec::RpcErrorCode;
use vb_transform::state::state_line;

use crate::envio::Env;
use crate::paths::workerd_path;
use crate::store::FsRegistryStore;
use crate::uncertain;

/// The injected effects a `Cli` runs on. The binary wires the real adapters;
/// tests inject a fake worker connector and a recording spawn.
pub struct Effects<'a> {
    pub connector: &'a dyn Connector,
    pub spawn: &'a dyn Spawn,
    pub clock: &'a dyn Clock,
    /// Host reads for the arbitration legs (free disk / total RAM; M4). The
    /// binary wires [`vb_arbitrate::DEFAULT_HOST_PROBE`]; tests inject fixed
    /// numbers to pin exit-code 3 and the memory warning.
    pub probe: &'a dyn HostProbe,
}

/// Map a typed client failure onto the CLI exit-code contract (protocol
/// mismatch is code 6; everything else is the generic 1 with the oracle's
/// message).
pub fn client_err(err: ClientError) -> CliError {
    match &err {
        ClientError::ProtocolMismatch(m) => messages::protocol_mismatch(&m.message),
        ClientError::Rpc(r) if r.code == RpcErrorCode::ProtocolMismatch => {
            messages::protocol_mismatch(&r.message)
        }
        _ => CliError::generic(err.to_string()),
    }
}

fn registry_err(err: vb_registry::RegistryError) -> CliError {
    CliError::generic(err.to_string())
}

/// Map an arbitration refusal onto the CLI exit-code contract (the
/// `ArbitrationError` carries its own `vb` exit code — 3 for the disk floor,
/// 1 for the gate).
fn arbitrate_err(err: vb_arbitrate::ArbitrationError) -> CliError {
    CliError::with_code(err.exit_code, err.message)
}

/// Read the `hash` (+ optional `version`) member of a `base-manifest*.json`.
/// The per-arch name `build-guest.sh` stages (`base-manifest-arm64.json`
/// for aarch64 guests) wins; the suffix-free `base-manifest.json` stays as
/// fallback for hand-assembled dirs. `None` when no candidate file is
/// present, unparsable, or has no string `hash` member — the same contract
/// as the worker gate's `read_manifest`.
fn read_base_manifest(dir: &Path, arch: vb_hash::Arch) -> Option<(String, Option<String>)> {
    let mut text = None;
    for name in [arch.manifest_name(), "base-manifest.json"] {
        if let Ok(t) = std::fs::read_to_string(dir.join(name)) {
            text = Some(t);
            break;
        }
    }
    let text = text?;
    let value = vb_model::json::parse(&text).ok()?;
    let hash = value.get("hash")?.as_str()?.to_string();
    let version = value
        .get("version")
        .and_then(|v| v.as_str())
        .map(String::from);
    Some((hash, version))
}

/// CLI-side `baseUpgradeHint` (oracle `registry.ts` `baseUpgradeHint`, CUJ
/// 4): the current images manifest names a different base than the VM's
/// registered one. Manifest-based only — no image re-hash (see the start
/// verb's gate comment). `None` = no hint (manifest absent/unreadable, no
/// `hash` member, or the hashes match). The description renders
/// `<prev.version ?? hash12> → <cur.version ?? hash12>` via the shared
/// `vb-hash` helpers, mirroring the worker gate.
fn base_upgrade_hint(
    images_dir: &Path,
    bases_dir: &Path,
    base_hash: &str,
    arch: vb_hash::Arch,
) -> Option<String> {
    let (cur_hash, cur_version) = read_base_manifest(images_dir, arch)?;
    if cur_hash == base_hash {
        return None;
    }
    let (prev_hash, prev_version) = match read_base_manifest(&bases_dir.join(base_hash), arch) {
        Some(pair) => pair,
        None => (base_hash.to_string(), None),
    };
    Some(vb_hash::base::upgrade_hint_text(
        &vb_hash::base::HintSide {
            version: prev_version,
            hash: prev_hash,
        },
        &vb_hash::base::HintSide {
            version: cur_version,
            hash: cur_hash,
        },
    ))
}

/// The live CLI: resolved paths + config + injected effects.
pub struct Cli<'a> {
    pub store: FsRegistryStore,
    pub paths: Paths<'static>,
    pub env: &'a dyn Env,
    pub effects: &'a Effects<'a>,
    /// The resolved host config object (written to `host-config.json` on
    /// start; consulted for the stop-grace window).
    pub cfg: Value,
    pub stop_grace_ms: u64,
    /// Observability op id stamped onto worker argv + RPCs.
    pub op: String,
    pub stdin_tty: bool,
}

impl<'a> Cli<'a> {
    fn registry(&self) -> Registry<FsRegistryStore> {
        Registry::new(self.store.clone())
    }

    fn runtime_dir_str(&self, id: &str) -> String {
        self.paths.vm_runtime_dir(id).display().to_string()
    }

    fn state_dir_str(&self) -> String {
        self.paths.state_dir().display().to_string()
    }

    /// `connectVm` (oracle): connector + pidfile nonce + `vm.hello`.
    fn connect_vm(&self, id: &str, timeout_ms: u64) -> Result<VmClient, ClientError> {
        let runtime_dir = self.runtime_dir_str(id);
        let conn = self
            .effects
            .connector
            .connect(&ConnectRequest {
                runtime_dir: runtime_dir.clone(),
                connect_timeout_ms: timeout_ms,
            })
            .map_err(ClientError::Transport)?;
        let nonce = self
            .effects
            .spawn
            .read_pidfile(&runtime_dir)
            .as_deref()
            .and_then(read_worker_nonce);
        VmClient::connect(
            conn,
            ConnectOptions {
                build_version: Some(env!("CARGO_PKG_VERSION").to_string()),
                nonce,
                op: Some(self.op.clone()),
            },
        )
    }

    fn status_entry(&self, id: &str) -> Result<RegistryEntry, CliError> {
        self.registry().status(id).map_err(registry_err)
    }

    /// The oracle's interactive gate: `--yes` passes, a TTY prompts (the
    /// non-interactive refusal is pinned), anything else fails closed.
    fn confirm(&self, question: &str, yes: bool) -> Result<(), CliError> {
        if yes {
            return Ok(());
        }
        if !self.stdin_tty {
            return Err(messages::refuse_gate_not_tty(question));
        }
        eprint!("{question} [y/N] ");
        let mut answer = String::new();
        if std::io::stdin()
            .read_line(&mut answer)
            .map_err(|e| CliError::generic(format!("readline: {e}")))?
            == 0
        {
            return Err(CliError::generic("aborted"));
        }
        let answer = answer.trim().to_lowercase();
        if answer == "y" || answer == "yes" {
            Ok(())
        } else {
            Err(CliError::generic("aborted"))
        }
    }

    /// The oracle's `askYesNo` (`vb.ts:209-214`): the create workspace gate's
    /// interactive leg — prompt `<question> [y/N] ` on stdout, read one line;
    /// only `y`/`yes` affirms. EOF reads as a decline (fail-closed; the
    /// oracle's readline promise would hang instead). Only reached when stdin
    /// is a TTY — [`gate_workspace_dir`](vb_arbitrate::gate_workspace_dir)
    /// fails closed on non-TTY before calling this.
    fn ask_yes_no(&self, question: &str) -> bool {
        use std::io::Write as _;
        let mut out = std::io::stdout();
        let _ = out.write_all(format!("{question} [y/N] ").as_bytes());
        let _ = out.flush();
        let mut answer = String::new();
        if std::io::stdin().read_line(&mut answer).unwrap_or(0) == 0 {
            return false;
        }
        let answer = answer.trim().to_lowercase();
        answer == "y" || answer == "yes"
    }

    /// Live status refinement: registry-derived state, upgraded by the
    /// worker's `vm.get` when its socket answers (oracle `verbLs` probe).
    fn live_status(&self, entry: &RegistryEntry) -> (String, Vec<String>) {
        let mut state = entry.status.state_line();
        let mut detail = Vec::new();
        if entry.meta.is_none() {
            return (state, detail);
        }
        if let Ok(mut client) = self.connect_vm(&entry.id, 1_500) {
            if let Ok(got) = client.get() {
                // Oracle `verbLs`: `status = g.state` then `stateLine(status)`
                // — the worker's VmStatus object renders the one-liner.
                state = state_line(&got.state);
                // M7: conditions are typed by the client decode now (they
                // ride inside `status`; a pre-M7 worker yields an empty
                // vec). Rendered like the oracle `verbLs`:
                // `\t! ${name}/${code}: ${message}`.
                for cond in &got.conditions {
                    let code = cond.code.as_deref().unwrap_or("?");
                    detail.push(format!("{}/{code}: {}", cond.name, cond.message));
                }
            }
            client.close();
        }
        (state, detail)
    }

    /// The `vb ls` columns for a resolved spec payload. `host_gen` feeds the
    /// M8 drift marker (oracle `verbLs`): the sizing column gains
    /// ` (config changed)` when the spec's `configGeneration` differs from
    /// the current host-config generation.
    fn spec_columns(spec: Option<&Value>, host_gen: Option<&str>) -> (String, String) {
        let Some(spec) = spec.filter(|s| matches!(s, Value::Obj(_))) else {
            return ("—".to_string(), "—".to_string());
        };
        let egress = spec.get("egress").map(egress_from_value);
        let egress = egress.map(|e| e.summary()).unwrap_or_else(|| "—".to_string());
        let mem = spec.get("memMb").and_then(Value::as_f64);
        let smp = spec.get("smp").and_then(Value::as_f64);
        let drift = match (spec.get("configGeneration").and_then(Value::as_str), host_gen) {
            (Some(spec_gen), Some(host_gen)) if spec_gen != host_gen => " (config changed)",
            _ => "",
        };
        let sizing = match (mem, smp) {
            (Some(m), Some(c)) => format!(
                "{}MiB/{}cpu{}",
                json_number(m),
                json_number(c),
                drift
            ),
            _ => "—".to_string(),
        };
        (egress, sizing)
    }

    /// `vb ssh`'s running gate input.
    fn is_live_state(state: &str) -> bool {
        state == "running" || state == "starting"
    }

    /// Best-effort graceful stop used by `rm --force` / `rebuild --force`
    /// (the oracle's `gracefulStop`; failures are tolerated — `destroy`
    /// still kills through the store).
    /// `<vm dir>` for M6-R1 marker files (same dir as `meta.json`/`state/`).
    fn vm_dir(&self, id: &str) -> PathBuf {
        self.store.vm_dir(id)
    }

    /// Persist that the final guest→host sync is unconfirmed (M6-R1).
    fn record_uncertain(&self, id: &str, reason: &str) {
        if let Err(err) = uncertain::record(&self.vm_dir(id), reason, &crate::envio::now_iso()) {
            // L2: the marker is best-effort but never silently dropped — a
            // failed write is logged (the destructive verb still refuses on
            // derived-state uncertainty; the marker only strengthens it).
            eprintln!(
                "warning: could not record stop uncertainty for '{}': {}",
                id, err
            );
        }
    }

    /// M6-R1: the VM's persisted spec grace (`meta.json` → `spec.stopGraceMs`)
    /// drives stop waits, not the current host config value.
    fn effective_stop_grace_ms(&self, entry: Option<&RegistryEntry>) -> u64 {
        entry
            .and_then(|e| e.meta.as_ref())
            .and_then(|m| m.spec.get("stopGraceMs"))
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v > 0.0)
            .map(|v| v as u64)
            .unwrap_or(self.stop_grace_ms)
    }

    /// M6-R1: why a destructive verb must refuse for this (not-running) VM,
    /// if it must. A recorded marker wins; otherwise the derived state itself
    /// must positively prove a clean last shutdown.
    fn sync_uncertainty(&self, id: &str) -> Option<String> {
        if let Some(reason) = uncertain::read(&self.vm_dir(id)) {
            return Some(format!("a previous stop attempt recorded unconfirmed sync ({reason})"));
        }
        uncertain::status_uncertainty(&self.status_entry(id).ok()?.status)
    }

    /// M6-R1: ask the worker for a clean stop and WAIT for a terminal state,
    /// so the guest's shutdown flush is proven to have run. `Err(detail)`
    /// when the final sync could not be confirmed (unreachable worker, RPC
    /// failure, failed exit, or grace-window timeout).
    fn stop_and_verify(&mut self, id: &str) -> Result<(), String> {
        let entry = self.status_entry(id).map_err(|e| e.message)?;
        let mut client = self.connect_vm(id, 3_000).map_err(|_| {
            format!(
                "the worker is unreachable while the vm is {} — a clean stop cannot be requested",
                entry.status.state.as_str()
            )
        })?;
        if let Err(err) = client.stop() {
            client.close();
            return Err(format!("the stop request failed ({err})"));
        }
        let deadline = self.effects.clock.now_ms()
            + self.effective_stop_grace_ms(Some(&entry))
            + 15_000;
        loop {
            let entry = self.status_entry(id).map_err(|e| e.message)?;
            if matches!(
                entry.status.state,
                VmState::Stopped | VmState::Failed
            ) {
                client.close();
                return match uncertain::status_uncertainty(&entry.status) {
                    None => {
                        uncertain::clear(&self.vm_dir(id));
                        Ok(())
                    }
                    Some(detail) => Err(detail),
                };
            }
            if self.effects.clock.now_ms() > deadline {
                client.close();
                return Err(format!(
                    "still {} after the stop grace window",
                    entry.status.state.as_str()
                ));
            }
            self.effects.clock.sleep_ms(500);
        }
    }

    /// `verbCreate`'s arch resolution: `--guest` wins, then `cfg.guest`,
    /// then `selectGuest` — Apple Silicon auto-selects aarch64 when both the
    /// staged binary and the arm64 root image exist; otherwise x86-64.
    fn resolve_guest_arch(&self, flag: Option<vb_cli::command::GuestArch>) -> vb_registry::GuestArch {
        use vb_registry::GuestArch;
        if let Some(g) = flag {
            return match g {
                vb_cli::command::GuestArch::X86_64 => GuestArch::X86_64,
                vb_cli::command::GuestArch::Aarch64 => GuestArch::Aarch64,
            };
        }
        if let Some(g) = self
            .cfg
            .get("guest")
            .and_then(Value::as_str)
            .and_then(GuestArch::parse)
        {
            return g;
        }
        // The host-arch test is compile-time: this binary is built per
        // platform, so `cfg!` matches the oracle's `process.arch` exactly.
        if cfg!(target_os = "macos")
            && cfg!(target_arch = "aarch64")
            && self
                .paths
                .qemu_binary_exists(Some(vb_paths::GuestArch::Aarch64))
            && self
                .paths
                .root_qcow2_path(Some(vb_paths::GuestArch::Aarch64))
                .exists()
        {
            return GuestArch::Aarch64;
        }
        GuestArch::X86_64
    }
}

/// `vb_registry::GuestArch` → the `vb-hash` base-domain arch.
fn hash_arch(arch: vb_registry::GuestArch) -> vb_hash::Arch {
    match arch {
        vb_registry::GuestArch::X86_64 => vb_hash::Arch::X86_64,
        vb_registry::GuestArch::Aarch64 => vb_hash::Arch::Aarch64,
    }
}

/// Serialize a `vb-model` JSON value back to text (the `host-config.json`
/// the worker consumes). `vb-model`'s parser is parse-only, so the CLI owns
/// this minimal writer; strings escape exactly what JSON requires.
fn json_text(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => json_number(*n),
        Value::Str(s) => json_string(s),
        Value::Arr(items) => {
            format!("[{}]", items.iter().map(json_text).collect::<Vec<_>>().join(","))
        }
        Value::Obj(fields) => format!(
            "{{{}}}",
            fields
                .iter()
                .map(|(k, v)| format!("{}:{}", json_string(k), json_text(v)))
                .collect::<Vec<_>>()
                .join(",")
        ),
    }
}

fn json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// `spec.egress` JSON → the `vb-cli` egress summary model.
fn egress_from_value(value: &Value) -> EgressConfig {
    let policy = match value.get("policy").and_then(Value::as_str) {
        Some("allowlist") => EgressPolicy::Allowlist,
        Some("denylist") => EgressPolicy::Denylist,
        _ => EgressPolicy::None,
    };
    let hosts = |key: &str| -> Vec<String> {
        match value.get(key) {
            Some(Value::Arr(arr)) => arr
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect(),
            _ => Vec::new(),
        }
    };
    EgressConfig {
        policy,
        allow_hosts: hosts("allowHosts"),
        deny_hosts: hosts("denyHosts"),
        allow_all: value
            .get("allowAll")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    }
}

impl VmCommand for Cli<'_> {
    fn probe_status(&mut self, id: &VmId) -> Result<VmStatusProbe, CliError> {
        let entry = self.status_entry(id.as_str())?;
        let (state, detail) = self.live_status(&entry);
        Ok(VmStatusProbe {
            id: id.clone(),
            state,
            detail,
        })
    }

    fn list(&mut self, _cmd: &LsCommand) -> Result<CommandOutcome, CliError> {
        let reg = self.registry();
        // Reconcile-on-touch (design): client enumeration is the v1 trigger.
        let reconcile = reg
            .reconcile(true, &crate::envio::now_iso())
            .map_err(registry_err)?;
        let entries = reg.list().map_err(registry_err)?;
        if entries.is_empty() {
            return Ok(CommandOutcome::message(messages::no_vms_hint()));
        }
        let mut lines: Vec<String> = Vec::new();
        // M8: config-generation baseline for the drift marker — a VM whose
        // spec was resolved from an older host config shows " (config
        // changed)" (oracle `verbLs`: `configGenerationOf(loadHost(...).host)`).
        let host_gen = vb_hash::config_generation_of_json(&json_text(&self.cfg)).ok();
        for entry in &entries {
            let (state, conditions) = self.live_status(entry);
            let meta = entry.meta.as_ref();
            let (egress, sizing) = Self::spec_columns(meta.map(|m| &m.spec), host_gen.as_deref());
            let workspace = match meta {
                Some(m) => m.workspace_dir.clone(),
                None => format!("({})", entry.meta_error.as_deref().unwrap_or("no meta")),
            };
            lines.push(format!(
                "{}\t{state}\t{egress}\t{sizing}\t{workspace}",
                entry.id
            ));
            for c in conditions {
                lines.push(format!("\t! {c}"));
            }
        }
        for r in &reconcile.reaped {
            eprintln!("reaped orphan qemu for '{}' (pid {})", r.id, r.pid);
        }
        for rec in &reconcile.recorded {
            eprintln!("recorded '{}': {}", rec.id, rec.reason.as_str());
        }
        for fq in &reconcile.foreign {
            eprintln!("foreign qemu (no vm dir): pid {}", fq.pid);
        }
        Ok(CommandOutcome::message(lines.join("\n")))
    }

    fn create(&mut self, cmd: &CreateCommand) -> Result<CommandOutcome, CliError> {
        let id = cmd.id.as_str();
        let workspace = cmd
            .workspace
            .as_deref()
            .map(expand_home)
            .unwrap_or_else(|| self.paths.state_dir().join("workspaces").join(id).display().to_string());
        // Workspace arbitration (exit 4) runs before the base import so a
        // refused create never touches the base store. (The TS oracle
        // imports the base first and arbitrates after — the arbitration
        // outcome and messages are identical; documented deviation.) The VM
        // being created is excluded from the check (oracle `runArbitration`
        // passes `vmId`), so a duplicate id falls through to the registry's
        // `already exists` refusal instead of a self-conflict. H-24: the
        // shared `vb-arbitrate` check is the single implementation — it
        // canonicalizes like the oracle (deepest-existing-ancestor realpath +
        // case-insensitive lowercasing), so a symlinked workspace root is
        // caught as the equal/nested conflict it is.
        vb_arbitrate::check_workspace_uniqueness(
            &self.registry(),
            id,
            Path::new(&workspace),
            self.paths.platform(),
        )
        .map_err(arbitrate_err)?;
        // Workspace confirmation gate (oracle `gateWorkspaceDir` via
        // `runArbitration`, `arbitration.ts:173-191` + `:226`): confirmation
        // is required ONLY when the workspace falls outside the default
        // allowlist `<state-dir>/workspaces` — the per-VM default nests
        // inside it and passes silently, so scripted creates without
        // `--yes` proceed. The gate policy lives in `vb-arbitrate`; the CLI
        // wires the interactive leg ([`Cli::ask_yes_no`], the oracle's
        // `askYesNo`). `--yes` bypasses; without it a non-TTY fails closed
        // (exit 1, oracle message). Ordering matches `runArbitration`:
        // uniqueness (4) → gate (1) → disk (3) → memory warning.
        vb_arbitrate::gate_workspace_dir(vb_arbitrate::GateInput {
            workspace_dir: Path::new(&workspace),
            allowlist: vb_arbitrate::default_allowlist(&self.paths),
            stdin_is_tty: self.stdin_tty,
            yes: cmd.globals.yes,
            confirm: Some(&|question| self.ask_yes_no(question)),
            platform: self.paths.platform(),
        })
        .map_err(arbitrate_err)?;
        // M4: free-disk floor (oracle `checkFreeDisk` → exit 3) on the state
        // dir — the filesystem the overlay grows on. At create there is no
        // overlay yet, so the growth reserve is 0 (the oracle passes
        // `overlayActualBytes: undefined → 0` at create).
        vb_arbitrate::check_free_disk(vb_arbitrate::DiskCheckInput {
            state_dir: self.paths.state_dir(),
            overlay_actual_bytes: 0,
            probe: Some(self.effects.probe),
            floor_bytes: None,
        })
        .map_err(arbitrate_err)?;
        // Guest arch (oracle: --guest > cfg.guest > selectGuest asset probe).
        let arch = self.resolve_guest_arch(cmd.guest);
        // resolveVmSpec + the flag overrides (`--mem`/`--cpus`/`--egress`).
        let spec = crate::spec::resolve_vm_spec(
            &self.cfg,
            &crate::spec::SpecOverrides {
                mem_mb: cmd.mem_mb.map(|m| m as f64),
                cpus: cmd.cpus.map(|c| c as f64),
                egress: cmd.egress.as_ref().map(crate::spec::egress_flag_value),
            },
        )
        .map_err(CliError::generic)?;
        // M4: memory-overcommit warning (oracle `checkMemoryCommitment` —
        // overcommit is allowed, the warning is the contract). The
        // commitment counts this VM plus every non-terminal VM.
        let mut committed = vec![MemSpec {
            mem_mb: spec
                .get("memMb")
                .and_then(Value::as_f64)
                .map(|m| m as i64)
                .unwrap_or(0),
            balloon_floor_mb: spec
                .get("balloonFloorMb")
                .and_then(Value::as_f64)
                .map(|b| b as i64)
                .unwrap_or(0),
        }];
        for entry in self.registry().list().map_err(registry_err)? {
            if entry.id == id {
                continue;
            }
            let Some(m) = entry.meta.as_ref() else {
                continue;
            };
            if matches!(
                entry.status.state,
                VmState::Starting | VmState::Running | VmState::Stopping | VmState::Orphaned
            ) {
                committed.push(MemSpec {
                    mem_mb: m
                        .spec
                        .get("memMb")
                        .and_then(Value::as_f64)
                        .map(|v| v as i64)
                        .unwrap_or(0),
                    balloon_floor_mb: m
                        .spec
                        .get("balloonFloorMb")
                        .and_then(Value::as_f64)
                        .map(|v| v as i64)
                        .unwrap_or(0),
                });
            }
        }
        if let Some(warning) =
            vb_arbitrate::check_memory_commitment(&committed, self.effects.probe)
        {
            // Oracle `verbStart` surfaces warnings as stderr
            // `warning: …` lines; the oracle create computes the same
            // warning inside `runArbitration` but never prints it — surfacing
            // it here is the parity the review asked for.
            eprintln!("warning: {warning}");
        }
        // Base import: content-addressed copy into bases/<hash>, idempotent.
        let bases_dir = self.paths.bases_dir();
        let images_dir = self.paths.images_dir().to_path_buf();
        let imp = crate::base::import_base(
            &bases_dir,
            &images_dir,
            hash_arch(arch),
            "0.0.0",
        )
        .map_err(CliError::generic)?;
        // Only after arbitration: a refused create must not leave a directory
        // behind (it may sit inside another VM's workspace and get synced there).
        std::fs::create_dir_all(&workspace)
            .map_err(|e| CliError::generic(format!("{workspace}: {e}")))?;
        let user_data = match cmd.user_data.as_deref() {
            Some(p) => {
                let path = expand_home(p);
                let bytes = std::fs::read(&path)
                    .map_err(|e| CliError::generic(format!("{path}: {e}")))?;
                // Node readFileSync(…, "utf8") replaces invalid sequences.
                Some(String::from_utf8_lossy(&bytes).into_owned())
            }
            None => None,
        };
        let workspace_mb = match cmd.workspace_mb {
            Some(mb) => Some(i64::try_from(mb).map_err(|_| {
                CliError::generic(format!(
                    "workspaceMb must be an integer in 512..1048576 MiB, got {mb}"
                ))
            })?),
            None => None,
        };
        // The oracle's create gate: full base verification (manifest
        // self-attestation), then validation + the atomic publish.
        crate::base::verify_base_image(&bases_dir, &imp.hash)
            .map_err(|reason| CliError::generic(format!("cannot create VM: {reason}")))?;
        let created = crate::create::now_iso8601();
        let generation = crate::create::new_generation();
        let meta = self
            .registry()
            .create(vb_registry::registry::CreateInput {
                id,
                name: None,
                guest: arch,
                base_hash: &imp.hash,
                workspace_dir: &workspace,
                spec,
                workspace_mb,
                generation: &generation,
                created: &created,
            })
            .map_err(registry_err)?;
        let qemu_img = self
            .paths
            .qemu_img_path()
            .map_err(|e| CliError::generic(e.to_string()))?;
        crate::create::materialize(&crate::create::Materialize {
            vms_dir: &self.paths.vms_dir(),
            final_dir: &self.paths.vm_dir(id),
            base_root: &bases_dir.join(&imp.hash).join("root.qcow2"),
            qemu_img: &qemu_img,
            meta: &meta,
            user_data: user_data.as_deref(),
        })
        .map_err(CliError::generic)?;
        Ok(CommandOutcome::message(format!(
            "created vm '{id}' (base {}{}, workspace {})",
            &imp.hash[..12],
            if imp.already { ", existing" } else { "" },
            meta.workspace_dir,
        )))
    }

    fn start(&mut self, cmd: &StartCommand) -> Result<CommandOutcome, CliError> {
        let id = cmd.id.as_str();
        let entry = self.status_entry(id)?;
        let Some(meta) = entry.meta.as_ref() else {
            return Err(CliError::generic(format!(
                "cannot start '{id}': {} (create it first)",
                entry.meta_error.as_deref().unwrap_or("no meta")
            )));
        };
        // Base-image gate (exit 2): the existence/attestation half runs
        // through the store; the upgrade hint is manifest-based only — the
        // CLI reads the `hash`/`version` members of the per-arch
        // `<images-dir>/base-manifest[-arm64].json` and NEVER re-hashes the
        // multi-GB image files (the oracle's digest short-circuit + full
        // rehash stay in the worker gate, which still runs as defense in
        // depth). A missing, unparsable or hash-less images manifest, or a
        // manifest whose hash equals the registered base, yields no hint —
        // exactly like the worker gate's `read_manifest`.
        let mut extra_args: Vec<String> = Vec::new();
        if let Err(reason) = self.store.base_image_ok(&meta.base_hash) {
            if !cmd.allow_base_mismatch {
                return Err(messages::refuse_base_mismatch(&reason, id));
            }
            extra_args.push("--allow-base-mismatch".to_string());
        }
        if let Some(desc) = base_upgrade_hint(
            self.paths.images_dir(),
            &self.paths.bases_dir(),
            &meta.base_hash,
            hash_arch(meta.guest),
        ) {
            if !cmd.allow_base_mismatch {
                return Err(messages::refuse_base_upgrade(
                    &desc,
                    id,
                    &meta.base_hash[..meta.base_hash.len().min(12)],
                ));
            }
            eprintln!(
                "warning: base upgrade available ({desc}) — proceeding per --allow-base-mismatch"
            );
            if extra_args.is_empty() {
                extra_args.push("--allow-base-mismatch".to_string());
            }
        }
        if matches!(
            entry.status.state,
            VmState::Running | VmState::Starting | VmState::Stopping
        ) {
            return Err(messages::refuse_already_running(
                id,
                entry.status.state.as_str(),
                entry.worker_pid.map(|p| p as u64),
            ));
        }
        // Dirty-overlay gate (CLI-02).
        if entry.status.state == VmState::Stopped
            && matches!(
                entry.status.reason,
                Some(vb_model::domain::StopReason::HostShutdown)
                    | Some(vb_model::domain::StopReason::Unknown)
            )
        {
            let verdict = match self.store.check_overlay(id, false) {
                Ok(output) => OverlayVerdict {
                    clean: true,
                    output,
                },
                Err(output) => OverlayVerdict {
                    clean: false,
                    output,
                },
            };
            if let Some(block) = unclean_start_block(entry.status.reason, &verdict) {
                if !cmd.allow_unclean {
                    return Err(CliError::generic(block));
                }
                eprintln!("warning: {block} — proceeding per --allow-unclean");
            }
        }
        // H-25: pre-spawn arbitration (oracle `verbStart` → `runArbitration`,
        // vb.ts:417-429). Without it the exit-3 (disk floor) and exit-4
        // (workspace conflict) refusals only surface inside the worker — as a
        // slow exit-1 `WorkerDidNotComeUp` timeout — and the memory-overcommit
        // warning never reaches the CLI's stderr. The confirmation gate is
        // skipped: it ran at create and `meta.json` is authoritative (oracle
        // `skipGate: true`).
        let spec_workspace = meta
            .spec
            .get("workspaceDir")
            .and_then(Value::as_str)
            .unwrap_or(&meta.workspace_dir);
        let spec_i64 = |key: &str| {
            meta.spec
                .get(key)
                .and_then(Value::as_f64)
                .map(|n| n as i64)
                .unwrap_or(0)
        };
        let arb = vb_arbitrate::run_arbitration(
            &self.paths,
            vb_arbitrate::ArbitrationInput {
                registry: &self.registry(),
                vm_id: id,
                workspace_dir: Path::new(spec_workspace),
                mem_mb: spec_i64("memMb"),
                balloon_floor_mb: spec_i64("balloonFloorMb"),
                overlay_actual_bytes: overlay_actual_bytes(&self.paths, id),
                allowlist: None,
                stdin_is_tty: self.stdin_tty,
                yes: cmd.globals.yes,
                confirm: None,
                probe: Some(self.effects.probe),
                skip_gate: true,
            },
        )
        .map_err(arbitrate_err)?;
        for w in &arb.warnings {
            eprintln!("warning: {w}");
        }

        // Launch intent: resolved workerd binary + the frozen worker argv.
        // The real spawn is behind the injected `Spawn` trait.
        let runtime_dir = self.paths.vm_runtime_dir(id);
        create_dir_0700(&runtime_dir)?;
        let host_config_path = runtime_dir.join("host-config.json");
        std::fs::write(&host_config_path, json_text(&self.cfg))
            .map_err(|e| CliError::generic(format!("{host_config_path:?}: {e}")))?;
        let worker_binary = workerd_path(self.env, &self.paths).display().to_string();
        let state_dir = self.state_dir_str();
        let runtime_dir_str = runtime_dir.display().to_string();
        let resource_root = self.paths.resource_root().display().to_string();
        let images_root = self.paths.images_root().display().to_string();
        let host_config_path_str = host_config_path.display().to_string();
        let worker = WorkerArgs {
            vm_id: id,
            state_dir: &state_dir,
            runtime_dir: &runtime_dir_str,
            resource_root: &resource_root,
            images_root: &images_root,
            host_config_path: &host_config_path_str,
            op: Some(&self.op),
            extra_args,
        };
        let opts = SpawnAndConnectOptions {
            worker,
            env: self.env.vars(),
            worker_binary,
            build_version: Some(env!("CARGO_PKG_VERSION")),
            op: Some(&self.op),
            connect_timeout_ms: None,
        };
        let mut client = spawn_and_connect(
            self.effects.spawn,
            self.effects.connector,
            self.effects.clock,
            &opts,
        )
        .map_err(client_err)?;
        let got = client.get().map_err(client_err)?;
        client.close();
        // Oracle `verbStart`: `stateLine(g.state)` on the worker's VmStatus.
        Ok(CommandOutcome::message(format!(
            "vm '{id}' {} — worker started (op={}; poll with 'vb ls')",
            state_line(&got.state),
            self.op
        )))
    }

    fn stop(&mut self, cmd: &StopCommand) -> Result<CommandOutcome, CliError> {
        let id = cmd.id.as_str();
        // Non-fatal: the no-op contract below must hold even for unknown or
        // invalid ids (the oracle only asks the worker, never the registry).
        let entry = self.status_entry(id).ok();
        let mut client = match self.connect_vm(id, 3_000) {
            Ok(client) => client,
            // No-op contract: stopping a stopped VM succeeds.
            Err(_) => return Ok(CommandOutcome::message(messages::stop_noop(id))),
        };
        if let Err(err) = client.stop() {
            client.close();
            self.record_uncertain(id, "the stop request failed before the worker accepted it");
            return Err(client_err(err));
        }
        // Wait out the stop grace so scripts can sequence on `vb stop`.
        // M6-R1: the VM's persisted spec grace drives the wait.
        let deadline = self.effects.clock.now_ms()
            + self.effective_stop_grace_ms(entry.as_ref())
            + 15_000;
        loop {
            let entry = self.status_entry(id)?;
            if matches!(
                entry.status.state,
                VmState::Stopped | VmState::Failed
            ) {
                client.close();
                // M6-R1: a clean terminal stop proves the guest flush ran
                // (clear any older marker); anything else records the
                // uncertainty for the destructive-verb gate.
                match uncertain::status_uncertainty(&entry.status) {
                    None => uncertain::clear(&self.vm_dir(id)),
                    Some(detail) => self.record_uncertain(id, &detail),
                }
                return Ok(CommandOutcome::message(format!(
                    "vm '{id}' {}",
                    entry.status.state_line()
                )));
            }
            if self.effects.clock.now_ms() > deadline {
                client.close();
                self.record_uncertain(
                    id,
                    &format!(
                        "still {} after the stop grace window",
                        entry.status.state.as_str()
                    ),
                );
                return Err(CliError::generic(format!(
                    "vm '{id}' still {} after stop grace window",
                    entry.status.state.as_str()
                )));
            }
            self.effects.clock.sleep_ms(500);
        }
    }

    fn attach(&mut self, cmd: &AttachCommand) -> Result<CommandOutcome, CliError> {
        use std::io::{Read as _, Write as _};

        let id = cmd.id.as_str();
        // Oracle `verbAttach`: `connectVm` (default 5 s budget) then the
        // `attach` stream. Not running → the transport's "no worker … (not
        // running)" refusal (exit 1); a busy console propagates the worker's
        // OPEN_FAIL text ("already attached …") verbatim (exit 1).
        let mut client = self.connect_vm(id, 5_000).map_err(client_err)?;
        let mut stream = match client.attach() {
            Ok(stream) => stream,
            Err(err) => {
                client.close();
                return Err(client_err(err));
            }
        };
        // Raw mode only when stdin is a TTY (the oracle's `setRawMode`
        // gate); the guard restores the saved terminal on every exit path.
        let _raw = RawTerminal::enable(self.stdin_tty);
        // The oracle pipes stdin and the stream concurrently; the
        // `ByteStream` is `!Send`, so instead the read polls with a short
        // budget: a timeout just re-drains queued stdin and re-issues the
        // read (the transport cancels the abandoned read, so a retry can
        // never starve or swallow a chunk). Without this, input typed on a
        // silent console would sit in the queue until the console next
        // speaks.
        stream.set_read_deadline(Some(std::time::Duration::from_millis(100)));
        // stdin → stream rides a helper thread (its reads block until input
        // arrives); the `ByteStream` is `!Send`, so the stream itself stays
        // on this thread and queued input is interleaved between stream
        // reads. When the bridge ends the thread may stay parked on stdin —
        // the process exits right after, so nothing outlives the session.
        let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
        let chord_enabled = self.stdin_tty;
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                match std::io::stdin().read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if tx.send(buf[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        });
        // stream → stdout until the bridge closes (the oracle resolves on
        // the stream's close/error event and returns EXIT.OK).
        let stdout = std::io::stdout();
        let mut out = stdout.lock();
        let mut buf = [0u8; 32 * 1024];
        'pump: loop {
            while let Ok(bytes) = rx.try_recv() {
                // H-26 detach chord: Ctrl-] as the first byte of a stdin
                // chunk ends the session through the normal exit path
                // (terminal restored by the `RawTerminal` drop) instead of
                // killing the CLI. The chord byte is consumed, not forwarded.
                if chord_enabled && detach_chord_hit(&bytes) {
                    break 'pump;
                }
                if stream.write_all(&bytes).is_err() {
                    break 'pump;
                }
            }
            match stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if out.write_all(&buf[..n]).and_then(|()| out.flush()).is_err() {
                        break;
                    }
                }
                // A poll-budget expiry is not an error: loop, drain queued
                // stdin, re-issue the read (see the `set_read_deadline`
                // call above). Any other read failure ends the session with
                // exit 0 (the oracle's stream-error path): peer FIN is
                // `Ok(0)` above, and connection death fails the parked
                // read.
                Err(TransportError::NoResponse { .. }) => continue,
                Err(_) => break,
            }
        }
        stream.close();
        client.close();
        Ok(CommandOutcome::Ok)
    }

    fn ssh(&mut self, cmd: &SshCommand) -> Result<CommandOutcome, CliError> {
        let id = cmd.id.as_str();
        let probe = self.probe_status(&cmd.id)?;
        if !Self::is_live_state(&probe.state) {
            return Err(messages::refuse_not_running(id, &probe.state));
        }
        // Fail-closed credential check before anything is spawned (oracle
        // `sshDebugKeyProblem`, dev-layout wording: this binary is never a
        // packaged release).
        let key_path = self.paths.images_dir().join("vm-debug");
        if !key_path.exists() {
            return Err(CliError::generic(format!(
                "ssh: debug key not found at {} — build guest images first ('bash scripts/build-guest.sh') or point --images-root/VALENCEBOX_IMAGES_ROOT at the images dir containing vm-debug",
                key_path.display()
            )));
        }
        // The oracle spawns `ssh` with this ProxyCommand (the bridge process
        // re-resolves the same dirs through the forwarded global flags).
        let exe = self.env.exec_path();
        let state_dir = self.state_dir_str();
        let runtime_dir = self.paths.runtime_root().display().to_string();
        let proxy = build_ssh_proxy_command(
            id,
            "ssh",
            &exe,
            &exe,
            &["--state-dir", &state_dir, "--runtime-dir", &runtime_dir],
            if cfg!(windows) { QuoteStyle::Win32 } else { QuoteStyle::Posix },
        );
        // Oracle `verbSsh` arg vector, in order; `--` passthrough last.
        // `UserKnownHostsFile` is double-quoted (H-29): ssh parses `-o`
        // values with its ssh_config tokenizer, which splits on whitespace,
        // so a state dir containing a space (macOS `Application Support`,
        // Windows user profiles) would otherwise truncate the value at the
        // first space. The arg rides argv (no shell), so ssh-level quoting is
        // the only layer; embedded quotes are backslash-escaped for its
        // parser. R2-M12: `%` is doubled — ssh applies its percent-token
        // expansion to `UserKnownHostsFile` values, so a state dir like
        // `C:\Users\100%\vb` would otherwise lose the `%` (or eat the next
        // char as a token); `%%` is ssh's escape for a literal `%`.
        let known_hosts = self.paths.state_dir().join("known_hosts");
        let kh_value = known_hosts
            .display()
            .to_string()
            .replace('%', "%%")
            .replace('"', "\\\"");
        let mut ssh_args: Vec<String> = vec![
            "-o".to_string(),
            format!("ProxyCommand={proxy}"),
            "-o".to_string(),
            "StrictHostKeyChecking=accept-new".to_string(),
            "-o".to_string(),
            format!("UserKnownHostsFile=\"{kh_value}\""),
            "-i".to_string(),
            key_path.display().to_string(),
            "-o".to_string(),
            "IdentitiesOnly=yes".to_string(),
            format!("root@{id}"),
        ];
        ssh_args.extend(cmd.passthrough.iter().cloned());
        let mut child = std::process::Command::new("ssh");
        child
            .args(&ssh_args)
            .stdin(std::process::Stdio::inherit())
            .stdout(std::process::Stdio::inherit())
            .stderr(std::process::Stdio::inherit());
        if let Some(path) = self.env.var("PATH") {
            // Resolve `ssh` through the CLI's env view (identical to the
            // default in production; tests inject a fake-ssh PATH).
            child.env("PATH", path);
        }
        match child.status() {
            // The child's raw status is the CLI's exit code (the oracle's
            // `resolve(code ?? EXIT.GENERIC)`); stdio was inherited, so
            // there is nothing else to print.
            Ok(status) => Ok(CommandOutcome::Exit(
                status.code().and_then(|c| u8::try_from(c).ok()).unwrap_or(1),
            )),
            // Oracle `child.on("error")`: `error: ssh: <message>`, exit 1.
            Err(err) => Err(CliError::generic(format!("ssh: {err}"))),
        }
    }

    fn ssh_bridge(&mut self, cmd: &SshBridgeCommand) -> Result<CommandOutcome, CliError> {
        let runtime_dir = self.paths.vm_runtime_dir(cmd.id.as_str());
        // POSIX: the worker's forward socket file `<runtimeDir>/<name>.sock`.
        // win32: the worker serves each forward as the scoped named pipe
        // `\\.\pipe\valencebox-<scope16>-<name>`; the scope is the lowercased
        // runtime-dir digest the worker's forward arm derives (mirrored in
        // `transport::forward_scope_hex16`, vectors pinned cross-crate).
        let address = if cfg!(unix) {
            runtime_dir.join(format!("{}.sock", cmd.forward.as_str()))
        } else {
            std::path::PathBuf::from(crate::transport::forward_pipe_address(
                &runtime_dir,
                cmd.forward.as_str(),
            ))
        };
        crate::transport::bridge_socket_to_stdio(&address)
            .map_err(|e| messages::bridge_error(&e))?;
        Ok(CommandOutcome::Ok)
    }

    fn logs(&mut self, cmd: &LogsCommand) -> Result<CommandOutcome, CliError> {
        let logs_dir = self.store.vm_dir(cmd.id.as_str()).join("logs");
        if !logs_dir.is_dir() {
            return Err(CliError::generic(format!(
                "no logs for '{}' ({} missing)",
                cmd.id,
                logs_dir.display()
            )));
        }
        let mut files: Vec<String> = std::fs::read_dir(&logs_dir)
            .map_err(|e| CliError::generic(format!("{logs_dir:?}: {e}")))?
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.ends_with(".log"))
            .collect();
        files.sort();
        let Some(which) = cmd.file.as_deref() else {
            return Ok(CommandOutcome::message(if files.is_empty() {
                "(no log files)".to_string()
            } else {
                files.join("\n")
            }));
        };
        let name = if which.ends_with(".log") {
            which.to_string()
        } else {
            format!("{which}.log")
        };
        // M-21: the file argument must be a PLAIN name inside `logs/` —
        // absolute paths and anything with directory components (`..`
        // traversal, subdirs) are rejected before the join. The log set is
        // a flat directory of `*.log` files.
        let mut comps = Path::new(name.as_str()).components();
        let plain = matches!(comps.next(), Some(std::path::Component::Normal(_)))
            && comps.next().is_none();
        if !plain {
            return Err(CliError::generic(format!(
                "invalid log name '{which}' (expected a file name inside the VM's logs dir)"
            )));
        }
        let file = logs_dir.join(name);
        // Oracle order: existence gate first (`log not found`), then the
        // byte-exact `drain()` (raw bytes, truncation rewinds the position).
        if !file.exists() {
            return Err(CliError::generic(format!("log not found: {}", file.display())));
        }
        if !cmd.follow {
            let mut contents: Vec<u8> = Vec::new();
            let mut pos = 0u64;
            drain_log(&file, &mut pos, &mut contents).map_err(|e| {
                CliError::generic(format!("{}: {e}", file.display()))
            })?;
            return Ok(CommandOutcome::message(
                String::from_utf8_lossy(&contents).into_owned(),
            ));
        }
        // `-f`: the oracle polls every 500 ms until SIGINT. No signal-handling
        // crate is permitted here, so the DEFAULT SIGINT disposition
        // (terminate; shell exit code 130) is the accepted exit path — a
        // deliberate deviation from the oracle's clean `return EXIT.OK`.
        // Output streams straight to stdout: the captured `CommandOutcome`
        // channel cannot carry an unbounded stream.
        let stdout = std::io::stdout();
        let mut out = stdout.lock();
        use std::io::Write as _;
        let mut pos = 0u64;
        loop {
            drain_log(&file, &mut pos, &mut out)
                .map_err(|e| CliError::generic(format!("{}: {e}", file.display())))?;
            out.flush()
                .map_err(|e| CliError::generic(format!("stdout: {e}")))?;
            self.effects.clock.sleep_ms(500);
        }
    }

    fn rebuild(&mut self, cmd: &RebuildCommand) -> Result<CommandOutcome, CliError> {
        let id = cmd.id.as_str();
        let entry = self.status_entry(id)?;
        let Some(old_meta) = entry.meta.as_ref() else {
            return Err(CliError::generic(format!(
                "cannot rebuild '{id}': {}",
                entry.meta_error.as_deref().unwrap_or("no meta")
            )));
        };
        let running = matches!(
            entry.status.state,
            VmState::Running | VmState::Starting | VmState::Stopping
        );
        if running && !cmd.force {
            return Err(messages::refuse_rebuild_running(id, entry.status.state.as_str()));
        }
        // M6-R1: a VM that is not running may still carry unconfirmed sync
        // from its last run (crash, reap, failed exit, earlier bad stop) —
        // the workspace disk is discarded, so the same gate as `rm` applies.
        if !running {
            if let Some(detail) = self.sync_uncertainty(id) {
                if !cmd.force_after_uncertain_sync {
                    return Err(messages::refuse_uncertain_sync(id, &detail));
                }
            }
        }
        self.confirm(
            &format!(
                "rebuild '{id}': discards the overlay and workspace disk and re-materializes from the current base image (adopts any base upgrade and re-runs cloud-init){}",
                if running { " (the VM is running and will be stopped)" } else { "" }
            ),
            cmd.yes,
        )?;
        if running {
            // M6-R1: the forced stop must be VERIFIED (guest flush proven)
            // before the workspace disk is discarded; an uncertain stop is
            // recorded and refuses unless the separate override was given.
            if let Err(detail) = self.stop_and_verify(id) {
                self.record_uncertain(id, &detail);
                if !cmd.force_after_uncertain_sync {
                    return Err(messages::refuse_uncertain_sync(id, &detail));
                }
            }
        }
        let qemu_img = self
            .paths
            .qemu_img_path()
            .map_err(|e| CliError::generic(e.to_string()))?;
        // The file choreography lives in `rebuild.rs`; the pure meta
        // decision in `vb-registry`. The meta update (meta.json rename) is
        // the last committed step, so a crash mid-rebuild leaves a
        // rebuildable state.
        let meta = crate::rebuild::rebuild_vm(
            &crate::rebuild::RebuildSpec {
                id,
                vms_dir: &self.paths.vms_dir(),
                vm_dir: &self.paths.vm_dir(id),
                bases_dir: &self.paths.bases_dir(),
                images_dir: self.paths.images_dir(),
                runtime_dir: &self.paths.vm_runtime_dir(id),
                qemu_img: &qemu_img,
                meta: old_meta,
            },
            &self.store,
        )
        .map_err(CliError::generic)?;
        // M6-R1 / M-19: the rebuild discarded the overlay and workspace
        // disks — the only holders of the unconfirmed guest edits the marker
        // refers to. A fresh instance makes the recorded uncertainty moot;
        // clearing it keeps the next `vb rm`/`vb rebuild` from being poisoned
        // by a marker about state that no longer exists.
        uncertain::clear(&self.vm_dir(id));
        Ok(CommandOutcome::message(format!(
            "rebuilt vm '{id}' (generation {}{})",
            meta.generation,
            if meta.base_hash != old_meta.base_hash {
                format!(", base {} → {}", &old_meta.base_hash[..12], &meta.base_hash[..12])
            } else {
                String::new()
            }
        )))
    }

    fn remove(&mut self, cmd: &RmCommand) -> Result<CommandOutcome, CliError> {
        let id = cmd.id.as_str();
        let entry = self.status_entry(id)?;
        let workspace = entry
            .meta
            .as_ref()
            .map(|m| m.workspace_dir.clone())
            .ok_or_else(|| {
                CliError::generic(format!(
                    "cannot delete '{id}': {}",
                    entry.meta_error.as_deref().unwrap_or("no meta")
                ))
            })?;
        let running = matches!(
            entry.status.state,
            VmState::Running | VmState::Starting | VmState::Stopping
        );
        if running && !cmd.force {
            return Err(messages::refuse_remove_running(id, entry.status.state.as_str()));
        }
        // M6-R1: a VM that is not running may still carry unconfirmed sync
        // from its last run (crash, reap, failed exit, earlier bad stop).
        if !running {
            if let Some(detail) = self.sync_uncertainty(id) {
                if !cmd.force_after_uncertain_sync {
                    return Err(messages::refuse_uncertain_sync(id, &detail));
                }
            }
        }
        self.confirm(
            &format!(
                "delete vm '{id}'? The VM dir and its disks are removed; the host workspace '{workspace}' is NOT touched{}",
                if running { " (the VM is running and will be stopped)" } else { "" }
            ),
            cmd.yes,
        )?;
        if running {
            // M6-R1: the forced stop must be VERIFIED (guest flush proven);
            // an uncertain stop is recorded and refuses unless the separate
            // --force-after-uncertain-sync override was given.
            if let Err(detail) = self.stop_and_verify(id) {
                self.record_uncertain(id, &detail);
                if !cmd.force_after_uncertain_sync {
                    return Err(messages::refuse_uncertain_sync(id, &detail));
                }
            }
        }
        self.registry().destroy(id, true).map_err(registry_err)?;
        Ok(CommandOutcome::message(format!(
            "deleted vm '{id}' (host workspace '{workspace}' untouched)"
        )))
    }

    fn doctor(&mut self, cmd: &DoctorCommand) -> Result<CommandOutcome, CliError> {
        let report = self
            .registry()
            .doctor(cmd.repair, &crate::envio::now_iso())
            .map_err(registry_err)?;
        let mut lines = vec![format!(
            "reconcile: reaped={} recorded={} foreign={} skipped={}",
            report.reconcile.reaped.len(),
            report.reconcile.recorded.len(),
            report.reconcile.foreign.len(),
            report.reconcile.skipped.len(),
        )];
        for r in &report.reconcile.reaped {
            lines.push(format!("  reaped {} (pid {})", r.id, r.pid));
        }
        for fq in &report.reconcile.foreign {
            let cmd: String = fq.cmdline.chars().take(120).collect();
            lines.push(format!("  foreign qemu pid {}: {cmd}", fq.pid));
        }
        for s in &report.reconcile.skipped {
            lines.push(format!("  skipped {}: {}", s.id, s.why.as_str()));
        }
        for o in &report.overlays {
            lines.push(format!(
                "overlay {}: {}",
                o.id,
                if o.clean { "clean" } else { "DIRTY" }
            ));
        }
        for c in &report.cleaned {
            lines.push(format!(
                "cleaned: {}",
                match c {
                    vb_registry::registry::Cleaned::Socket { id } =>
                        format!("stale worker.sock of '{id}'"),
                    vb_registry::registry::Cleaned::PidFile { id } =>
                        format!("stale worker.pid of '{id}'"),
                    vb_registry::registry::Cleaned::TmpDir { root, name } =>
                        format!("tmp dir {root:?}/{name}"),
                }
            ));
        }
        if !report.errors.is_empty() {
            for e in &report.errors {
                eprintln!("error: {e}");
            }
            return Err(CliError::generic("doctor reported errors"));
        }
        Ok(CommandOutcome::message(lines.join("\n")))
    }
}

/// The oracle's `verbLogs` `drain()`: emit everything appended to `file`
/// since `*pos` into `out`, then advance `*pos` to the file's current size.
/// A shrink (truncation/rotation) emits nothing and rewinds `*pos` — the
/// oracle's `else { pos = stat.size }` branch, byte for byte.
pub fn drain_log(file: &Path, pos: &mut u64, out: &mut dyn std::io::Write) -> std::io::Result<()> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let size = std::fs::metadata(file)?.len();
    if size > *pos {
        let mut handle = std::fs::File::open(file)?;
        handle.seek(SeekFrom::Start(*pos))?;
        let mut buf = Vec::new();
        handle.take(size - *pos).read_to_end(&mut buf)?;
        *pos = size;
        out.write_all(&buf)?;
    } else {
        *pos = size;
    }
    Ok(())
}

/// The `stty` runner signature injected into [`RawTerminal`] (tests inject a
/// fake to pin the exit-status contract and the drop-time restore).
#[cfg(unix)]
type SttyRunner =
    std::sync::Arc<dyn Fn(&[&str]) -> std::io::Result<std::process::Output>>;

/// Raw-mode capture for `attach` (the oracle's `process.stdin.setRawMode`).
/// No libc and no unsafe: the terminal is reconfigured through `stty`
/// subprocesses — the saved state (`stty -g`) is applied as `raw -echo` and
/// restored on drop. Non-unix platforms and non-TTY stdin keep cooked mode
/// (the oracle requests raw mode only when stdin `isTTY`; the pipe stays
/// byte-transparent either way).
///
/// Residuals (documented, not fixable under `unsafe_code = "forbid"` and the
/// minimal-dependency doctrine):
/// * win32 raw mode requires `SetConsoleMode` (Win32 FFI). The win32 console
///   stays cooked, so typed input is echoed twice (console + guest). Closing
///   this needs a `windows-sys` wrapper crate with the vb-qemu-proc-style
///   lint exception — a product decision, not a CLI-local fix.
/// * An unhandled `SIGTERM`/`SIGHUP` kills the process without running
///   destructors, leaving the terminal raw. std exposes no signal API;
///   handling them needs a libc/signal-hook dependency (out of the allowed
///   set). `SIGINT` is already safe in raw mode (delivered as a byte, not a
///   signal), and the Ctrl-] detach chord removes the main reason to
///   kill-switch an attach: the session ends through the normal `Drop` path.
pub struct RawTerminal {
    #[cfg_attr(not(unix), allow(dead_code))]
    saved: Option<String>,
    #[cfg(unix)]
    stty: SttyRunner,
}

impl RawTerminal {
    pub fn enable(stdin_tty: bool) -> RawTerminal {
        #[cfg(unix)]
        {
            RawTerminal::enable_with(std::sync::Arc::new(stty_run), stdin_tty)
        }
        #[cfg(not(unix))]
        {
            let _ = stdin_tty;
            RawTerminal { saved: None }
        }
    }

    /// Testable core of [`Self::enable`]: `run` executes one `stty`
    /// invocation (injected so tests can pin the exit-status contract).
    /// A failed save or apply leaves the terminal untouched (cooked),
    /// exactly the oracle's non-TTY behavior — never a half-raw tty.
    /// H-26: the apply must EXIT 0, not merely spawn — `is_ok()` proved
    /// nothing about the terminal state, so a failing `raw -echo` used to
    /// leave `saved` set while the console stayed cooked.
    #[cfg(unix)]
    fn enable_with(run: SttyRunner, stdin_tty: bool) -> RawTerminal {
        if !stdin_tty {
            return RawTerminal {
                saved: None,
                stty: run,
            };
        }
        let saved = run(&["-g"])
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim_end().to_string())
            .filter(|s| !s.is_empty());
        let applied = saved.is_some()
            && run(&["raw", "-echo"])
                .map(|o| o.status.success())
                .unwrap_or(false);
        RawTerminal {
            saved: if applied { saved } else { None },
            stty: run,
        }
    }
}

impl Drop for RawTerminal {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(saved) = &self.saved {
            let _ = (self.stty)(&[saved.as_str()]);
        }
    }
}

/// One `stty` invocation. `stty` configures the terminal on its own stdin,
/// so stdin must be inherited (not nulled) for this to touch the console.
#[cfg(unix)]
fn stty_run(args: &[&str]) -> std::io::Result<std::process::Output> {
    std::process::Command::new("stty")
        .args(args)
        .stdin(std::process::Stdio::inherit())
        .output()
}

/// Telnet-style detach chord (H-26): `Ctrl-]` (`0x1D`, the ASCII group
/// separator) as the FIRST byte of a stdin chunk ends the attach session
/// cleanly — the chord is consumed, never forwarded to the guest. Only
/// active when raw mode was requested (`stdin_tty`), so piped stdin stays
/// byte-transparent.
const DETACH_CHORD: u8 = 0x1d;

fn detach_chord_hit(chunk: &[u8]) -> bool {
    chunk.first() == Some(&DETACH_CHORD)
}

/// `expandHome` (oracle): a leading `~` or `~/` maps to the home dir.
fn expand_home(path: &str) -> String {
    if path == "~" || path.starts_with("~/") || path.starts_with("~\\") {
        let home = crate::envio::home_dir(&crate::envio::RealEnv);
        let rest = path.trim_start_matches('~').trim_start_matches(['/', '\\']);
        return if rest.is_empty() {
            home.display().to_string()
        } else {
            home.join(rest).display().to_string()
        };
    }
    path.to_string()
}

/// The overlay's actual on-disk size for the disk-floor growth reserve
/// (oracle `verbStart`: `imageInfo(overlay.qcow2)["actual-size"]` — any
/// failure means 0 and the floor-only check applies). Best-effort by
/// contract: a missing staged `qemu-img`, a missing overlay, or a failing
/// probe never blocks a start on its own.
fn overlay_actual_bytes(paths: &Paths<'_>, id: &str) -> u64 {
    let Ok(qemu_img) = paths.qemu_img_path() else {
        return 0;
    };
    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return 0;
    };
    rt.block_on(vb_qemu_img::QemuImg::new(qemu_img).info(paths.vm_dir(id).join("overlay.qcow2")))
        .map(|info| info.actual_size)
        .unwrap_or(0)
}

fn create_dir_0700(path: &Path) -> Result<(), CliError> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(path)
        .map_err(|e| CliError::generic(format!("{path:?}: {e}")))
}

/// Extract the global flags from any parsed command (`Logs` carries none —
/// the pure parser dropped them there; env/default resolution applies).
pub fn globals_of(cmd: &ParsedCommand) -> vb_cli::command::GlobalArgs {
    use vb_cli::command::GlobalArgs;
    match cmd {
        ParsedCommand::Help => GlobalArgs::default(),
        ParsedCommand::Ls(c) => c.globals.clone(),
        ParsedCommand::Create(c) => c.globals.clone(),
        ParsedCommand::Start(c) => c.globals.clone(),
        ParsedCommand::Stop(c) => c.globals.clone(),
        ParsedCommand::Attach(c) => c.globals.clone(),
        ParsedCommand::Ssh(c) => c.globals.clone(),
        ParsedCommand::SshBridge(c) => c.globals.clone(),
        ParsedCommand::Logs(c) => c.globals.clone(),
        ParsedCommand::Rebuild(c) => c.globals.clone(),
        ParsedCommand::Rm(c) => c.globals.clone(),
        ParsedCommand::Doctor(c) => c.globals.clone(),
    }
}

/// Build the store adapter from resolved paths (staged `qemu-img` / QEMU dir
/// probed fail-closed through `vb-paths`).
pub fn store_for(paths: &Paths<'static>) -> FsRegistryStore {
    let qemu_img = paths.qemu_img_path().ok();
    let qemu_dir = paths.qemu_platform_dir();
    let staged = if qemu_dir.is_dir() { Some(qemu_dir) } else { None };
    FsRegistryStore::new(
        paths.state_dir().to_path_buf(),
        paths.runtime_root().to_path_buf(),
        qemu_img,
        staged,
    )
}

/// The op id for this invocation (observability only).
pub fn new_op() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    format!("{:x}{:x}", std::process::id(), nanos)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;
    use std::sync::Arc;
    use std::sync::Mutex;

    fn output(raw_status: i32, stdout: &[u8]) -> std::process::Output {
        std::process::Output {
            status: std::process::ExitStatus::from_raw(raw_status),
            stdout: stdout.to_vec(),
            stderr: Vec::new(),
        }
    }

    #[derive(Clone, Default)]
    struct Log(Arc<Mutex<Vec<Vec<String>>>>);

    impl Log {
        fn call(&self, args: &[&str]) {
            self.0
                .lock()
                .unwrap()
                .push(args.iter().map(|s| s.to_string()).collect());
        }
        fn calls(&self) -> Vec<Vec<String>> {
            self.0.lock().unwrap().clone()
        }
    }

    #[test]
    fn raw_apply_failure_leaves_terminal_cooked() {
        // H-26 regression: `stty raw -echo` merely SPAWNING is not enough —
        // a non-zero exit must not claim raw mode (`saved` stays None) and
        // the drop must not attempt a restore of a mode never applied.
        let log = Log::default();
        let log2 = log.clone();
        let term = RawTerminal::enable_with(
            std::sync::Arc::new(move |args| {
                log2.call(args);
                if args == ["-g"] {
                    Ok(output(0, b"42:1200:5301:8a3b:3:1c:7f:15\n"))
                } else {
                    Ok(output(256, b"")) // exit 1: apply failed
                }
            }),
            true,
        );
        assert!(term.saved.is_none(), "a failed apply must not claim raw mode");
        drop(term);
        assert_eq!(log.calls().len(), 2, "no restore may run: {:?}", log.calls());
    }

    #[test]
    fn raw_apply_success_saves_and_drop_restores() {
        let log = Log::default();
        let log2 = log.clone();
        let term = RawTerminal::enable_with(
            std::sync::Arc::new(move |args| {
                log2.call(args);
                if args == ["-g"] {
                    Ok(output(0, b"SAVED\n"))
                } else {
                    Ok(output(0, b""))
                }
            }),
            true,
        );
        assert_eq!(term.saved.as_deref(), Some("SAVED"));
        drop(term);
        let calls = log.calls();
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[2], vec!["SAVED".to_string()]);
    }

    #[test]
    fn raw_noop_without_tty() {
        let term = RawTerminal::enable_with(
            std::sync::Arc::new(
                |_: &[&str]| -> std::io::Result<std::process::Output> { panic!("stty must not run") },
            ),
            false,
        );
        assert!(term.saved.is_none());
    }

    #[test]
    fn detach_chord_only_leading_ctrl_bracket() {
        assert!(detach_chord_hit(&[0x1d]));
        assert!(detach_chord_hit(&[0x1d, b'l', b's']));
        assert!(!detach_chord_hit(&[b'l', 0x1d]));
        assert!(!detach_chord_hit(&[]));
    }
}
