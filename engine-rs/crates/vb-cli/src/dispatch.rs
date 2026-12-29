//! The verb-dispatch contract: the [`VmCommand`] trait a real client
//! implements, plus [`dispatch`] mapping a parsed command to the trait call.
//!
//! This is the *intent* model: start/stop/status (ls probe, ssh gate),
//! ssh bridge and friends are trait methods, NOT socket calls — the sockets,
//! registry I/O, child spawns, TTY gates and output streams all belong to
//! the implementing client (a later work item).

use alloc::string::String;
use alloc::vec::Vec;

use vb_model::domain::VmId;

use crate::command::{
    AttachCommand, CreateCommand, DoctorCommand, LogsCommand, LsCommand, ParsedCommand,
    RebuildCommand, RmCommand, SshBridgeCommand, SshCommand, StartCommand, StopCommand,
};
use crate::exit::CliError;

/// What a command expects the caller to emit (the exit code is always 0 for
/// `Ok`/`Message`; every refusal is a [`CliError`] carrying its code).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommandOutcome {
    /// Success, nothing to print (exit 0).
    Ok,
    /// Success with one line to print (exit 0).
    Message(String),
    /// The verb delegated to a child process and must terminate with its raw
    /// exit code (the oracle's `vb ssh`: `resolve(code ?? EXIT.GENERIC)`).
    /// Deliberately outside the 0..=6 refusal-code contract: this is the
    /// child's status, not a `vb` decision.
    Exit(u8),
}

impl CommandOutcome {
    pub fn message(m: impl Into<String>) -> CommandOutcome {
        CommandOutcome::Message(m.into())
    }
}

/// The declared outcome of a per-VM status probe (`vm.get` RPC intent) —
/// enough for `ls`'s live-state column and `ssh`'s running gate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VmStatusProbe {
    pub id: VmId,
    /// The derived state token (`running`, `stopped`, … — `VmState::as_str`).
    pub state: String,
    /// Extra status conditions etc. rendered by the client (opaque here:
    /// this layer only needs the state token).
    pub detail: Vec<String>,
}

/// The intent model for the `vb` verbs. A real client (registry adapter +
/// worker-socket RPC + ssh/qemu child management) implements this trait;
/// verbs that refuse do so by returning the exit-code-bearing
/// [`CliError`]s built in [`crate::messages`].
pub trait VmCommand {
    /// Probe one VM's live state (`vm.get` intent). Pure decision data: the
    /// client fills it from the worker socket / registry; `ssh`'s
    /// "start it first" gate and `ls`'s live probe consume it.
    fn probe_status(&mut self, id: &VmId) -> Result<VmStatusProbe, CliError>;

    /// `vb ls` — enumerate VMs ("one line per VM + reconcile-on-touch" is
    /// the implementation's job; the empty-state hint is
    /// [`crate::messages::no_vms_hint`]).
    fn list(&mut self, cmd: &LsCommand) -> Result<CommandOutcome, CliError>;

    /// `vb create <id> …` — registry create behind the workspace/
    /// disk gates.
    fn create(&mut self, cmd: &CreateCommand) -> Result<CommandOutcome, CliError>;

    /// `vb start <id> [--allow-base-mismatch]` — spawn the detached worker
    /// and connect.
    fn start(&mut self, cmd: &StartCommand) -> Result<CommandOutcome, CliError>;

    /// `vb stop <id>` — graceful stop with the no-op contract for a stopped
    /// VM (exit 0, [`crate::messages::stop_noop`]).
    fn stop(&mut self, cmd: &StopCommand) -> Result<CommandOutcome, CliError>;

    /// `vb attach <id>` — serial console over the worker socket.
    fn attach(&mut self, cmd: &AttachCommand) -> Result<CommandOutcome, CliError>;

    /// `vb ssh <id> [-- args…]` — ssh over the VM's named forward via the
    /// internal bridge. The "start it first" state gate is
    /// [`crate::messages::refuse_not_running`] (check
    /// [`VmCommand::probe_status`] first).
    fn ssh(&mut self, cmd: &SshCommand) -> Result<CommandOutcome, CliError>;

    /// `vb __sshbridge <id> <forward>` — bridge stdio to
    /// `<runtime>/<id>/<forward>.sock`.
    fn ssh_bridge(&mut self, cmd: &SshBridgeCommand) -> Result<CommandOutcome, CliError>;

    /// `vb logs <id> [file] [-f]` — list / print / follow per-VM logs.
    fn logs(&mut self, cmd: &LogsCommand) -> Result<CommandOutcome, CliError>;

    /// `vb rebuild <id> [--yes] [--force]` — discard overlay + workspace
    /// disk, re-materialize from the base.
    fn rebuild(&mut self, cmd: &RebuildCommand) -> Result<CommandOutcome, CliError>;

    /// `vb rm <id> [--yes] [--force]` — delete the VM directory; the host
    /// workspace is NEVER touched.
    fn remove(&mut self, cmd: &RmCommand) -> Result<CommandOutcome, CliError>;

    /// `vb doctor [--repair]` — reconcile + integrity pass.
    fn doctor(&mut self, cmd: &DoctorCommand) -> Result<CommandOutcome, CliError>;
}

/// Dispatch a parsed command to its trait method (the `run()` switch port,
/// minus prints). `help` short-circuits to the help text without consulting
/// the client.
pub fn dispatch(client: &mut dyn VmCommand, cmd: &ParsedCommand) -> Result<CommandOutcome, CliError> {
    match cmd {
        ParsedCommand::Help => Ok(CommandOutcome::message(crate::usage::help_text())),
        ParsedCommand::Ls(c) => client.list(c),
        ParsedCommand::Create(c) => client.create(c),
        ParsedCommand::Start(c) => client.start(c),
        ParsedCommand::Stop(c) => client.stop(c),
        ParsedCommand::Attach(c) => client.attach(c),
        ParsedCommand::Ssh(c) => client.ssh(c),
        ParsedCommand::SshBridge(c) => client.ssh_bridge(c),
        ParsedCommand::Logs(c) => client.logs(c),
        ParsedCommand::Rebuild(c) => client.rebuild(c),
        ParsedCommand::Rm(c) => client.remove(c),
        ParsedCommand::Doctor(c) => client.doctor(c),
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use alloc::string::ToString;

    /// A recording stub client proving dispatch wiring: every verb lands on
    /// its own trait method.
    #[derive(Default)]
    struct Stub {
        called: String,
    }

    impl VmCommand for Stub {
        fn probe_status(&mut self, id: &VmId) -> Result<VmStatusProbe, CliError> {
            Ok(VmStatusProbe {
                id: id.clone(),
                state: "stopped".into(),
                detail: Vec::new(),
            })
        }
        fn list(&mut self, _: &LsCommand) -> Result<CommandOutcome, CliError> {
            self.called = "list".into();
            Ok(CommandOutcome::Ok)
        }
        fn create(&mut self, _: &CreateCommand) -> Result<CommandOutcome, CliError> {
            self.called = "create".into();
            Ok(CommandOutcome::Ok)
        }
        fn start(&mut self, _: &StartCommand) -> Result<CommandOutcome, CliError> {
            self.called = "start".into();
            Ok(CommandOutcome::Ok)
        }
        fn stop(&mut self, _: &StopCommand) -> Result<CommandOutcome, CliError> {
            self.called = "stop".into();
            Ok(CommandOutcome::Ok)
        }
        fn attach(&mut self, _: &AttachCommand) -> Result<CommandOutcome, CliError> {
            self.called = "attach".into();
            Ok(CommandOutcome::Ok)
        }
        fn ssh(&mut self, _: &SshCommand) -> Result<CommandOutcome, CliError> {
            self.called = "ssh".into();
            Ok(CommandOutcome::Ok)
        }
        fn ssh_bridge(&mut self, _: &SshBridgeCommand) -> Result<CommandOutcome, CliError> {
            self.called = "ssh_bridge".into();
            Ok(CommandOutcome::Ok)
        }
        fn logs(&mut self, _: &LogsCommand) -> Result<CommandOutcome, CliError> {
            self.called = "logs".into();
            Ok(CommandOutcome::Ok)
        }
        fn rebuild(&mut self, _: &RebuildCommand) -> Result<CommandOutcome, CliError> {
            self.called = "rebuild".into();
            Ok(CommandOutcome::Ok)
        }
        fn remove(&mut self, _: &RmCommand) -> Result<CommandOutcome, CliError> {
            self.called = "remove".into();
            Ok(CommandOutcome::Ok)
        }
        fn doctor(&mut self, _: &DoctorCommand) -> Result<CommandOutcome, CliError> {
            self.called = "doctor".into();
            Ok(CommandOutcome::Ok)
        }
    }

    fn dispatch_to_stub(argv: &[&str]) -> (CommandOutcome, String) {
        let args = crate::args::Args::parse(
            &argv.iter().map(|a| a.to_string()).collect::<Vec<_>>(),
        );
        let cmd = ParsedCommand::from_args(&args).expect("parses");
        let mut stub = Stub::default();
        let out = dispatch(&mut stub, &cmd).expect("dispatches");
        (out, stub.called)
    }

    #[test]
    fn help_short_circuits_to_help_text() {
        let (out, called) = dispatch_to_stub(&[]);
        assert!(matches!(&out, CommandOutcome::Message(m) if *m == crate::usage::help_text()));
        assert_eq!(called, "", "no client call for help");
    }

    #[test]
    fn every_verb_reaches_its_trait_method() {
        for (argv, expected) in [
            (&["ls"][..], "list"),
            (&["create", "t"], "create"),
            (&["start", "t"], "start"),
            (&["stop", "t"], "stop"),
            (&["attach", "t"], "attach"),
            (&["ssh", "t"], "ssh"),
            (&["__sshbridge", "t", "ssh"], "ssh_bridge"),
            (&["logs", "t"], "logs"),
            (&["rebuild", "t"], "rebuild"),
            (&["rm", "t"], "remove"),
            (&["doctor"], "doctor"),
        ] {
            let (out, called) = dispatch_to_stub(argv);
            assert_eq!(called, expected, "argv {argv:?}");
            assert_eq!(out, CommandOutcome::Ok);
        }
    }

    #[test]
    fn probe_status_is_the_state_intent() {
        let mut stub = Stub::default();
        let id = VmId::new("web").expect("valid");
        let probe = stub.probe_status(&id).unwrap();
        assert_eq!(probe.state, "stopped");
        assert_eq!(probe.id, id);
    }

    #[test]
    fn refusal_errors_flow_through_dispatch() {
        struct Refusing;
        impl VmCommand for Refusing {
            fn probe_status(&mut self, _: &VmId) -> Result<VmStatusProbe, CliError> {
                Ok(VmStatusProbe {
                    id: VmId::new("t").expect("valid"),
                    state: "stopped".into(),
                    detail: Vec::new(),
                })
            }
            fn list(&mut self, _: &LsCommand) -> Result<CommandOutcome, CliError> {
                Err(crate::exit::CliError::generic(crate::messages::no_vms_hint()))
            }
            fn create(&mut self, _: &CreateCommand) -> Result<CommandOutcome, CliError> {
                Err(crate::messages::refuse_workspace_conflict(
                    "/a/ws",
                    "t2",
                    "/a/ws",
                    crate::validate::ConflictKind::Equal,
                ))
            }
            fn start(&mut self, _: &StartCommand) -> Result<CommandOutcome, CliError> {
                Err(crate::messages::refuse_base_mismatch("hash", "t"))
            }
            fn stop(&mut self, _: &StopCommand) -> Result<CommandOutcome, CliError> {
                Ok(CommandOutcome::Ok)
            }
            fn attach(&mut self, _: &AttachCommand) -> Result<CommandOutcome, CliError> {
                Ok(CommandOutcome::Ok)
            }
            fn ssh(&mut self, _: &SshCommand) -> Result<CommandOutcome, CliError> {
                Err(crate::messages::refuse_not_running("t", "stopped"))
            }
            fn ssh_bridge(&mut self, _: &SshBridgeCommand) -> Result<CommandOutcome, CliError> {
                Err(crate::messages::bridge_error("connect ENOENT"))
            }
            fn logs(&mut self, _: &LogsCommand) -> Result<CommandOutcome, CliError> {
                Ok(CommandOutcome::Ok)
            }
            fn rebuild(&mut self, _: &RebuildCommand) -> Result<CommandOutcome, CliError> {
                Ok(CommandOutcome::Ok)
            }
            fn remove(&mut self, _: &RmCommand) -> Result<CommandOutcome, CliError> {
                Ok(CommandOutcome::Ok)
            }
            fn doctor(&mut self, _: &DoctorCommand) -> Result<CommandOutcome, CliError> {
                Err(crate::messages::protocol_mismatch("v1 vs v2"))
            }
        }

        let mut r = Refusing;
        let cmd = ParsedCommand::parse(&["create".to_string(), "t".to_string()]).unwrap();
        let e = dispatch(&mut r, &cmd).unwrap_err();
        assert_eq!(e.code, crate::exit::ExitCode::WorkspaceConflict);
        let cmd = ParsedCommand::parse(&["start".to_string(), "t".to_string()]).unwrap();
        let e = dispatch(&mut r, &cmd).unwrap_err();
        assert_eq!(e.code, crate::exit::ExitCode::BaseMismatch);
        let cmd = ParsedCommand::parse(&["doctor".to_string()]).unwrap();
        let e = dispatch(&mut r, &cmd).unwrap_err();
        assert_eq!(e.code, crate::exit::ExitCode::ProtocolMismatch);
    }
}
