//! The typed parsed-command model: argv → [`ParsedCommand`].
//!
//! This is the dispatch contract surface: one variant per verb, carrying
//! typed, *validated* arguments (vm ids are [`VmId`], forward names are
//! [`ForwardName`], numerics are `u64`, the egress grammar is already
//! parsed). Validation failures produce the exact exit-1 message shapes of
//! the TS oracle (`missing argument: …`, `--name must be a number…`,
//! `--egress must be …`, `unknown verb '…'`).
//!
//! Deliberate fail-closed hardening (vs. the TS CLI, which defers): vm ids
//! and forward names are validated HERE, so a path-traversal id never
//! reaches a socket-path / registry call. Exit codes are unchanged.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use vb_model::domain::VmId;

use crate::args::Args;
use crate::egress::{parse_egress_flag, EgressConfig};
use crate::exit::CliError;
use crate::validate::{parse_vm_id, ForwardName};
use crate::verb::Verb;

/// Guest architecture for `--guest` (`config.ts` `GuestArch`; the CLI flag
/// values are `x86_64` | `aarch64`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuestArch {
    X86_64,
    Aarch64,
}

impl GuestArch {
    pub fn parse(s: &str) -> Result<GuestArch, CliError> {
        match s {
            "x86_64" => Ok(GuestArch::X86_64),
            "aarch64" => Ok(GuestArch::Aarch64),
            _ => Err(CliError::generic(format!(
                "--guest must be 'x86_64' or 'aarch64', got '{s}'"
            ))),
        }
    }
}

/// Global flags accepted before or after the verb (`vb.ts` `makePaths`
/// precedence: flag > env > layout default; the env lookups belong to the
/// real client).
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct GlobalArgs {
    pub state_dir: Option<String>,
    pub runtime_dir: Option<String>,
    pub resources_root: Option<String>,
    pub images_root: Option<String>,
    pub config: Option<String>,
    /// `-y` / `--yes`: non-interactive confirmation for every gate.
    pub yes: bool,
}

impl GlobalArgs {
    pub fn from_args(a: &Args) -> GlobalArgs {
        GlobalArgs {
            state_dir: a.str("state-dir").map(ToString::to_string),
            runtime_dir: a.str("runtime-dir").map(ToString::to_string),
            resources_root: a.str("resources-root").map(ToString::to_string),
            images_root: a.str("images-root").map(ToString::to_string),
            config: a.str("config").map(ToString::to_string),
            yes: a.yes(),
        }
    }
}

fn required_id(a: &Args) -> Result<VmId, CliError> {
    let raw = a.need_pos(0, "<id>")?;
    parse_vm_id(raw)
}

/// The parsed, validated command for one `vb` invocation (oracle: the
/// verb* functions in `vb.ts`, minus every registry/fs/net call — those are
/// the [`crate::dispatch::VmCommand`] implementation's job).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParsedCommand {
    Help,
    Ls(LsCommand),
    Create(CreateCommand),
    Start(StartCommand),
    Stop(StopCommand),
    Attach(AttachCommand),
    Ssh(SshCommand),
    SshBridge(SshBridgeCommand),
    Logs(LogsCommand),
    Rebuild(RebuildCommand),
    Rm(RmCommand),
    Doctor(DoctorCommand),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LsCommand {
    pub globals: GlobalArgs,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreateCommand {
    pub id: VmId,
    pub globals: GlobalArgs,
    /// `--workspace <dir>` (else the registry default under
    /// `<state>/workspaces/<id>` is used).
    pub workspace: Option<String>,
    pub mem_mb: Option<u64>,
    pub cpus: Option<u64>,
    pub workspace_mb: Option<u64>,
    /// `--egress none|allowlist:h1,h2` (already grammar-validated).
    pub egress: Option<EgressConfig>,
    /// `--user-data <path>` (contents read by the real client).
    pub user_data: Option<String>,
    pub guest: Option<GuestArch>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartCommand {
    pub id: VmId,
    pub globals: GlobalArgs,
    /// `--allow-base-mismatch`: keep the registered base instead of refusing
    /// (exit 2 otherwise).
    pub allow_base_mismatch: bool,
    /// `--allow-unclean`: bypass the dirty-overlay start gate.
    pub allow_unclean: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StopCommand {
    pub id: VmId,
    pub globals: GlobalArgs,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachCommand {
    pub id: VmId,
    pub globals: GlobalArgs,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SshCommand {
    pub id: VmId,
    pub globals: GlobalArgs,
    /// Args after `--`, passed to the ssh child verbatim by the client.
    pub passthrough: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SshBridgeCommand {
    pub id: VmId,
    pub forward: ForwardName,
    /// The oracle's `verbSshBridge` resolves paths from the full args
    /// (`vb.ts:616` `makePaths(f)`), and the `ssh` verb forwards the global
    /// flags into the generated ProxyCommand (`ssh.ts` builder) — so the
    /// bridge must honor `--runtime-dir`/`--state-dir` like every verb.
    pub globals: GlobalArgs,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogsCommand {
    pub id: VmId,
    /// Optional `<file>` positional (raw name or without `.log`).
    pub file: Option<String>,
    /// `-f` / `--follow`.
    pub follow: bool,
    /// The oracle's `verbLogs` resolves paths from the full args
    /// (`vb.ts:630` `makePaths(f)`), so the global flags apply.
    pub globals: GlobalArgs,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RebuildCommand {
    pub id: VmId,
    pub globals: GlobalArgs,
    pub yes: bool,
    /// `--force`: allow rebuild of a running VM (stops it first).
    pub force: bool,
    /// `--force-after-uncertain-sync` (M6-R1): proceed despite an unconfirmed
    /// final guest-edit sync (the workspace disk may hold unsynced edits).
    pub force_after_uncertain_sync: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RmCommand {
    pub id: VmId,
    pub globals: GlobalArgs,
    pub yes: bool,
    /// `--force`: allow deletion of a running VM (stops it first).
    pub force: bool,
    /// `--force-after-uncertain-sync` (M6-R1): proceed despite an unconfirmed
    /// final guest-edit sync (the workspace disk may hold unsynced edits).
    pub force_after_uncertain_sync: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DoctorCommand {
    pub globals: GlobalArgs,
    /// `--repair`: reconcile + overlay checks + cleanup.
    pub repair: bool,
}

impl ParsedCommand {
    /// Parse raw argv into a typed, validated command.
    pub fn parse(argv: &[String]) -> Result<ParsedCommand, CliError> {
        ParsedCommand::from_args(&Args::parse(argv))
    }

    /// Map parsed [`Args`] to the typed command. Unknown verbs fail with the
    /// pinned `unknown verb '…' (vb help)` message (exit 1) — the `run()`
    /// default branch.
    pub fn from_args(a: &Args) -> Result<ParsedCommand, CliError> {
        let verb = Verb::parse(&a.verb).ok_or_else(|| Verb::unknown_verb(&a.verb))?;
        let globals = GlobalArgs::from_args(a);
        match verb {
            Verb::Help => Ok(ParsedCommand::Help),
            Verb::Ls => Ok(ParsedCommand::Ls(LsCommand { globals })),
            Verb::Create => Ok(ParsedCommand::Create(CreateCommand {
                id: required_id(a)?,
                globals,
                workspace: a.str("workspace").map(ToString::to_string),
                mem_mb: a.uint("mem")?,
                cpus: a.uint("cpus")?,
                workspace_mb: a.uint("workspace-mb")?,
                egress: match a.str("egress") {
                    Some(v) => Some(parse_egress_flag(v)?),
                    None => None,
                },
                user_data: a.str("user-data").map(ToString::to_string),
                guest: match a.str("guest") {
                    Some(g) => Some(GuestArch::parse(g)?),
                    None => None,
                },
            })),
            Verb::Start => Ok(ParsedCommand::Start(StartCommand {
                id: required_id(a)?,
                globals,
                allow_base_mismatch: a.has("allow-base-mismatch"),
                allow_unclean: a.has("allow-unclean"),
            })),
            Verb::Stop => Ok(ParsedCommand::Stop(StopCommand {
                id: required_id(a)?,
                globals,
            })),
            Verb::Attach => Ok(ParsedCommand::Attach(AttachCommand {
                id: required_id(a)?,
                globals,
            })),
            Verb::Ssh => Ok(ParsedCommand::Ssh(SshCommand {
                id: required_id(a)?,
                globals,
                passthrough: a.passthrough.clone(),
            })),
            Verb::SshBridge => {
                let id = required_id(a)?;
                let name = a.need_pos(1, "<forward-name>")?;
                Ok(ParsedCommand::SshBridge(SshBridgeCommand {
                    id,
                    forward: ForwardName::new(name)?,
                    globals,
                }))
            }
            Verb::Logs => Ok(ParsedCommand::Logs(LogsCommand {
                id: required_id(a)?,
                file: a.positional.get(1).cloned(),
                follow: a.has("follow"),
                globals,
            })),
            Verb::Rebuild => Ok(ParsedCommand::Rebuild(RebuildCommand {
                id: required_id(a)?,
                globals,
                yes: a.yes(),
                force: a.has("force"),
                force_after_uncertain_sync: a.has("force-after-uncertain-sync"),
            })),
            Verb::Rm => Ok(ParsedCommand::Rm(RmCommand {
                id: required_id(a)?,
                globals,
                yes: a.yes(),
                force: a.has("force"),
                force_after_uncertain_sync: a.has("force-after-uncertain-sync"),
            })),
            Verb::Doctor => Ok(ParsedCommand::Doctor(DoctorCommand {
                globals,
                repair: a.has("repair"),
            })),
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::args::Args;
    use crate::egress::parse_egress_flag;
    use crate::exit::ExitCode;
    use std::vec;

    fn parse(argv: &[&str]) -> Result<ParsedCommand, CliError> {
        ParsedCommand::parse(&argv.iter().map(|a| a.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn every_verb_parses() {
        for argv in [
            vec!["ls"],
            vec!["create", "t1"],
            vec!["start", "t1"],
            vec!["stop", "t1"],
            vec!["attach", "t1"],
            vec!["ssh", "t1"],
            vec!["__sshbridge", "t1", "ssh"],
            vec!["logs", "t1"],
            vec!["logs", "t1", "worker.log", "-f"],
            vec!["rebuild", "t1", "--yes"],
            vec!["rm", "t1", "--yes"],
            vec!["doctor"],
            vec!["doctor", "--repair"],
            vec!["help"],
            vec![],
        ] {
            assert!(parse(&argv).is_ok(), "argv: {argv:?}");
        }
    }

    #[test]
    fn help_variants() {
        for argv in [vec![], vec!["help"], vec!["--help"], vec!["--yes", "help"]] {
            assert_eq!(parse(&argv).unwrap(), ParsedCommand::Help);
        }
    }

    #[test]
    fn unknown_verb_refusal_contract() {
        let err = parse(&["frobnicate"]).unwrap_err();
        assert_eq!(err.code, ExitCode::Generic);
        assert_eq!(err.message, "unknown verb 'frobnicate' (vb help)");
    }

    #[test]
    fn create_typed_args() {
        let p = parse(&["create", "web-1", "--workspace", "/srv/web", "--mem", "1024", "--cpus", "2", "--yes"]).unwrap();
        let ParsedCommand::Create(c) = p else {
            panic!("not create");
        };
        assert_eq!(c.id.as_str(), "web-1");
        assert_eq!(c.workspace.as_deref(), Some("/srv/web"));
        assert_eq!(c.mem_mb, Some(1024));
        assert_eq!(c.cpus, Some(2));
        assert!(c.globals.yes);
        assert_eq!(c.egress, None);
    }

    #[test]
    fn create_egress_and_guest() {
        let p = parse(&["create", "t", "--egress", "allowlist:a.com,b.com", "--guest", "aarch64"]).unwrap();
        let ParsedCommand::Create(c) = p else {
            panic!()
        };
        let e = c.egress.unwrap();
        assert_eq!(e, parse_egress_flag("allowlist:a.com,b.com").unwrap());
        assert_eq!(c.guest, Some(GuestArch::Aarch64));
    }

    #[test]
    fn create_bad_egress_and_guest_refuse() {
        let err = parse(&["create", "t", "--egress", "bogus"]).unwrap_err();
        assert_eq!(err.code, ExitCode::Generic);
        assert_eq!(err.message, "--egress must be 'none' or 'allowlist:h1,h2[,...]', got 'bogus'");
        let err = parse(&["create", "t", "--guest", "i686"]).unwrap_err();
        assert_eq!(err.message, "--guest must be 'x86_64' or 'aarch64', got 'i686'");
    }

    #[test]
    fn missing_and_invalid_ids() {
        let err = parse(&["start"]).unwrap_err();
        assert_eq!(err.message, "missing argument: <id>");
        let err = parse(&["start", "../escape"]).unwrap_err();
        assert_eq!(err.code, ExitCode::Generic);
        assert!(err.message.starts_with("invalid vm id '"));
        let err = parse(&["create", ".."]).unwrap_err();
        assert_eq!(err.message, "invalid vm id '..' (expected [a-z0-9._-]{1,32}, no '.'/'..')");
    }

    #[test]
    fn sshbridge_requires_forward_name() {
        let err = parse(&["__sshbridge", "web"]).unwrap_err();
        assert_eq!(err.message, "missing argument: <forward-name>");
        let err = parse(&["__sshbridge", "web", "ssh.sock"]).unwrap_err();
        assert!(err.message.starts_with("invalid forward name 'ssh.sock'"));
        let Ok(ParsedCommand::SshBridge(b)) = parse(&["__sshbridge", "web", "ssh"]) else {
            panic!()
        };
        assert_eq!(b.forward.as_str(), "ssh");
    }

    #[test]
    fn sshbridge_and_logs_carry_global_flags() {
        // The oracle resolves bridge and log paths from the full args
        // (`vb.ts:616`/`vb.ts:630` `makePaths(f)`) and the ssh verb
        // forwards the globals into the generated ProxyCommand, so the
        // parse must retain them (regression: they were dropped, pinning
        // the bridge to the default runtime dir).
        let Ok(ParsedCommand::SshBridge(b)) = parse(&[
            "--runtime-dir",
            "/tmp/rt",
            "--state-dir",
            "/tmp/st",
            "__sshbridge",
            "web",
            "ssh",
        ]) else {
            panic!()
        };
        assert_eq!(b.globals.runtime_dir.as_deref(), Some("/tmp/rt"));
        assert_eq!(b.globals.state_dir.as_deref(), Some("/tmp/st"));
        let Ok(ParsedCommand::Logs(l)) = parse(&["--state-dir", "/tmp/st", "logs", "web", "-f"])
        else {
            panic!()
        };
        assert_eq!(l.globals.state_dir.as_deref(), Some("/tmp/st"));
        assert!(l.follow);
    }

    #[test]
    fn ssh_passthrough_after_dash_dash() {
        let Ok(ParsedCommand::Ssh(s)) = parse(&["ssh", "web", "--", "-p", "2222"]) else {
            panic!()
        };
        assert_eq!(s.id.as_str(), "web");
        assert_eq!(s.passthrough, vec!["-p".to_string(), "2222".to_string()]);
    }

    #[test]
    fn logs_follow_and_file() {
        let Ok(ParsedCommand::Logs(l)) = parse(&["logs", "t1", "worker", "-f"]) else {
            panic!()
        };
        assert_eq!(l.file.as_deref(), Some("worker"));
        assert!(l.follow);
        let Ok(ParsedCommand::Logs(l2)) = parse(&["logs", "t1"]) else {
            panic!()
        };
        assert_eq!(l2.file, None);
        assert!(!l2.follow);
    }

    #[test]
    fn start_override_flags() {
        let Ok(ParsedCommand::Start(s)) =
            parse(&["start", "t1", "--allow-base-mismatch", "--allow-unclean"])
        else {
            panic!()
        };
        assert!(s.allow_base_mismatch);
        assert!(s.allow_unclean);
    }

    #[test]
    fn doctor_repair_flag() {
        assert!(matches!(
            parse(&["doctor", "--repair"]).unwrap(),
            ParsedCommand::Doctor(DoctorCommand { repair: true, .. })
        ));
    }

    #[test]
    fn global_flags_typed() {
        let p = parse(&["--state-dir", "/s", "--resources-root", "/r", "ls"]).unwrap();
        let ParsedCommand::Ls(l) = p else { panic!() };
        assert_eq!(l.globals.state_dir.as_deref(), Some("/s"));
        assert_eq!(l.globals.resources_root.as_deref(), Some("/r"));
        assert_eq!(l.globals.runtime_dir, None);
    }

    #[test]
    fn from_args_defaults_verb_to_help() {
        let args = Args::parse(&[]);
        assert_eq!(args.verb, "help");
        assert_eq!(ParsedCommand::from_args(&args).unwrap(), ParsedCommand::Help);
    }
}
