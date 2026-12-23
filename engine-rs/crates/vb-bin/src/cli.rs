//! [`Cli`] — the real [`VmCommand`] implementation: registry enumeration over
//! the fs store, worker-socket RPC through the injected `Connector`, and
//! worker launch through the injected `Spawn` (tests inject fakes; the
//! binary wires the real adapters).
//!
//! Every refusal is produced by the pinned `vb-cli` message builders, so the
//! exit-code contract is enforced by construction. Verbs whose effects need
//! tooling this crate must not assume (base-image hashing, overlay rebuild,
//! the interactive console) fail closed with an explicit gap message instead
//! of half-doing the work.

use std::path::Path;

use vb_cli::command::{
    AttachCommand, CreateCommand, DoctorCommand, LogsCommand, LsCommand, ParsedCommand,
    RebuildCommand, RmCommand, SshBridgeCommand, SshCommand, StartCommand, StopCommand,
};
use vb_cli::dispatch::{CommandOutcome, VmCommand, VmStatusProbe};
use vb_cli::egress::EgressConfig;
use vb_cli::exit::CliError;
use vb_cli::messages;
use vb_cli::ssh::{build_ssh_proxy_command, QuoteStyle};
use vb_client::client::read_worker_nonce;
use vb_client::spawn::{spawn_and_connect, Spawn, SpawnAndConnectOptions, WorkerArgs};
use vb_client::transport::{Clock, ConnectRequest, Connector};
use vb_client::{ClientError, ConnectOptions, VmClient};
use vb_model::domain::{EgressPolicy, VmId, VmState};
use vb_model::json::{json_number, Value};
use vb_paths::Paths;
use vb_registry::registry::{unclean_start_block, OverlayVerdict, Registry, RegistryEntry};
use vb_registry::RegistryStore;
use vb_rpc::codec::RpcErrorCode;

use crate::envio::Env;
use crate::paths::worker_entry_path;
use crate::store::FsRegistryStore;

/// The injected effects a `Cli` runs on. The binary uses [`Effects::real`];
/// tests inject a fake worker connector and a recording spawn.
pub struct Effects<'a> {
    pub connector: &'a dyn Connector,
    pub spawn: &'a dyn Spawn,
    pub clock: &'a dyn Clock,
    /// Executability probe for Node-binary resolution.
    pub executable: &'a dyn Fn(&str) -> bool,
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
                state = got.state.as_str().to_string();
                if let Some(vb_rpc::json::Value::Arr(conds)) =
                    got.status.get("conditions")
                {
                    for cond in conds {
                        let name = cond
                            .get("name")
                            .and_then(vb_rpc::json::Value::as_str)
                            .unwrap_or("?");
                        let code = cond
                            .get("code")
                            .and_then(vb_rpc::json::Value::as_str)
                            .unwrap_or("?");
                        let msg = cond
                            .get("message")
                            .and_then(vb_rpc::json::Value::as_str)
                            .unwrap_or("");
                        detail.push(format!("{name}/{code}: {msg}"));
                    }
                }
            }
            client.close();
        }
        (state, detail)
    }

    /// The `vb ls` columns for a resolved spec payload.
    fn spec_columns(spec: Option<&Value>) -> (String, String) {
        let Some(spec) = spec.filter(|s| matches!(s, Value::Obj(_))) else {
            return ("—".to_string(), "—".to_string());
        };
        let egress = spec.get("egress").map(egress_from_value);
        let egress = egress.map(|e| e.summary()).unwrap_or_else(|| "—".to_string());
        let mem = spec.get("memMb").and_then(Value::as_f64);
        let smp = spec.get("smp").and_then(Value::as_f64);
        let sizing = match (mem, smp) {
            (Some(m), Some(c)) => format!("{}MiB/{}cpu", json_number(m), json_number(c)),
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
    fn stop_best_effort(&self, id: &str) {
        if let Ok(mut client) = self.connect_vm(id, 3_000) {
            let _ = client.stop();
            client.close();
        }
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
        for entry in &entries {
            let (state, conditions) = self.live_status(entry);
            let meta = entry.meta.as_ref();
            let (egress, sizing) = Self::spec_columns(meta.map(|m| &m.spec));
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
        self.confirm(
            &format!("create vm '{id}' with workspace '{workspace}'?"),
            cmd.globals.yes,
        )?;
        // Workspace arbitration (exit 4) runs before the base import so a
        // refused create never touches the base store.
        for entry in self.registry().list().map_err(registry_err)? {
            let Some(other) = entry.meta.as_ref().map(|m| m.workspace_dir.clone()) else {
                continue;
            };
            if let Some(kind) = vb_cli::validate::workspace_conflict_kind_any(
                &canonical(&workspace),
                &canonical(&other),
            ) {
                return Err(messages::refuse_workspace_conflict(
                    &workspace,
                    &entry.id,
                    &other,
                    kind,
                ));
            }
        }
        Err(CliError::generic(
            "create: base-image import (content hash of root.qcow2) is not implemented in the Rust CLI yet — create VMs with the TypeScript CLI",
        ))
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
        // Base-image gate (exit 2). The upgrade hint (image rescan) is a
        // gap; the existence/attestation half runs through the store.
        let mut extra_args: Vec<String> = Vec::new();
        if let Err(reason) = self.store.base_image_ok(&meta.base_hash) {
            if !cmd.allow_base_mismatch {
                return Err(messages::refuse_base_mismatch(&reason, id));
            }
            extra_args.push("--allow-base-mismatch".to_string());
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

        // Launch intent: staged worker path + the frozen worker argv. The
        // real spawn is behind the injected `Spawn` trait.
        let runtime_dir = self.paths.vm_runtime_dir(id);
        create_dir_0700(&runtime_dir)?;
        let host_config_path = runtime_dir.join("host-config.json");
        std::fs::write(&host_config_path, json_text(&self.cfg))
            .map_err(|e| CliError::generic(format!("{host_config_path:?}: {e}")))?;
        let worker_entry = worker_entry_path(&self.paths, self.env);
        let exec_path = self.env.exec_path();
        let state_dir = self.state_dir_str();
        let runtime_dir_str = runtime_dir.display().to_string();
        let resource_root = self.paths.resource_root().display().to_string();
        let images_root = self.paths.images_root().display().to_string();
        let host_config_path_str = host_config_path.display().to_string();
        let worker_entry_str = worker_entry.display().to_string();
        let worker = WorkerArgs {
            worker_entry: &worker_entry_str,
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
            node_binary: None,
            exec_path: &exec_path,
            under_electron: false,
            windows: cfg!(windows),
            build_version: Some(env!("CARGO_PKG_VERSION")),
            op: Some(&self.op),
            connect_timeout_ms: None,
        };
        let mut client = spawn_and_connect(
            self.effects.spawn,
            self.effects.connector,
            self.effects.clock,
            self.effects.executable,
            &opts,
        )
        .map_err(client_err)?;
        let got = client.get().map_err(client_err)?;
        client.close();
        Ok(CommandOutcome::message(format!(
            "vm '{id}' {} — worker started (op={}; poll with 'vb ls')",
            got.state.as_str(),
            self.op
        )))
    }

    fn stop(&mut self, cmd: &StopCommand) -> Result<CommandOutcome, CliError> {
        let id = cmd.id.as_str();
        let mut client = match self.connect_vm(id, 3_000) {
            Ok(client) => client,
            // No-op contract: stopping a stopped VM succeeds.
            Err(_) => return Ok(CommandOutcome::message(messages::stop_noop(id))),
        };
        if let Err(err) = client.stop() {
            client.close();
            return Err(client_err(err));
        }
        // Wait out the stop grace so scripts can sequence on `vb stop`.
        let deadline = self.effects.clock.now_ms() + self.stop_grace_ms + 15_000;
        loop {
            let entry = self.status_entry(id)?;
            if matches!(
                entry.status.state,
                VmState::Stopped | VmState::Failed
            ) {
                client.close();
                return Ok(CommandOutcome::message(format!(
                    "vm '{id}' {}",
                    entry.status.state_line()
                )));
            }
            if self.effects.clock.now_ms() > deadline {
                client.close();
                return Err(CliError::generic(format!(
                    "vm '{id}' still {} after stop grace window",
                    entry.status.state.as_str()
                )));
            }
            self.effects.clock.sleep_ms(500);
        }
    }

    fn attach(&mut self, cmd: &AttachCommand) -> Result<CommandOutcome, CliError> {
        let _ = cmd;
        Err(CliError::generic(
            "attach: the interactive serial console is not implemented in the Rust CLI yet (gap)",
        ))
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
                "ssh: debug key not found at {} — build guest images first ('npm run images') or point --images-root/VALENCEBOX_IMAGES_ROOT at the images dir containing vm-debug",
                key_path.display()
            )));
        }
        // The oracle spawns `ssh` with this ProxyCommand; the Rust adapter
        // prints it (spawning ssh is a documented gap), so the bridge wiring
        // is asserted end-to-end without a child process.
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
        Ok(CommandOutcome::message(format!(
            "ProxyCommand={proxy}\nssh -o ProxyCommand='{proxy}' -o StrictHostKeyChecking=accept-new -o UserKnownHostsFile={} -i {} -o IdentitiesOnly=yes root@{id}",
            self.paths.state_dir().join("known_hosts").display(),
            key_path.display(),
        )))
    }

    fn ssh_bridge(&mut self, cmd: &SshBridgeCommand) -> Result<CommandOutcome, CliError> {
        let sock = self
            .paths
            .vm_runtime_dir(cmd.id.as_str())
            .join(format!("{}.sock", cmd.forward.as_str()));
        crate::transport::bridge_socket_to_stdio(&sock)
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
        let file = logs_dir.join(name);
        let contents = std::fs::read_to_string(&file)
            .map_err(|_| CliError::generic(format!("log not found: {}", file.display())))?;
        // `-f` (follow) prints the current contents and returns; the
        // poll-until-SIGINT loop is a documented gap.
        Ok(CommandOutcome::message(contents))
    }

    fn rebuild(&mut self, cmd: &RebuildCommand) -> Result<CommandOutcome, CliError> {
        let id = cmd.id.as_str();
        let entry = self.status_entry(id)?;
        if entry.meta.is_none() {
            return Err(CliError::generic(format!(
                "cannot rebuild '{id}': {}",
                entry.meta_error.as_deref().unwrap_or("no meta")
            )));
        }
        let running = matches!(
            entry.status.state,
            VmState::Running | VmState::Starting | VmState::Stopping
        );
        if running && !cmd.force {
            return Err(messages::refuse_rebuild_running(id, entry.status.state.as_str()));
        }
        self.confirm(
            &format!(
                "rebuild '{id}': discards the overlay and workspace disk and re-materializes from the current base image (adopts any base upgrade and re-runs cloud-init){}",
                if running { " (the VM is running and will be stopped)" } else { "" }
            ),
            cmd.yes,
        )?;
        Err(CliError::generic(
            "rebuild: overlay/workspace re-materialization (qemu-img) is not implemented in the Rust CLI yet — use the TypeScript CLI",
        ))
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
        self.confirm(
            &format!(
                "delete vm '{id}'? The VM dir and its disks are removed; the host workspace '{workspace}' is NOT touched{}",
                if running { " (the VM is running and will be stopped)" } else { "" }
            ),
            cmd.yes,
        )?;
        if running {
            self.stop_best_effort(id);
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

/// Best-effort canonicalization for workspace-conflict comparison (paths that
/// do not exist yet compare raw).
fn canonical(path: &str) -> String {
    match std::fs::canonicalize(path) {
        Ok(p) => p.display().to_string(),
        Err(_) => path.to_string(),
    }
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
        ParsedCommand::SshBridge(_) => GlobalArgs::default(),
        ParsedCommand::Logs(_) => GlobalArgs::default(),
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
