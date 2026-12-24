//! `vb-bin` — the real `vb` CLI: the effectful outermost layer that turns the
//! pure `vb-cli` decisions (the `VmCommand` trait) into behavior: a real
//! filesystem registry (`store`), a real `worker.sock` RPC transport
//! (`transport`), a real detached native workerd launcher (`spawn`, execs
//! `vb-workerd`), and the env/path/config resolution glue (`envio`, `paths`).
//!
//! The binary (`main.rs`) is a three-line shell over [`run`], which returns
//! captured [`RunOutput`] so the integration tests drive the whole CLI
//! in-process (argv in, stdout/stderr/exit-code out) with fake effects.
//!
//! Scope and gaps are documented in the crate README. `vb create` is fully
//! implemented: base import (content hashing), overlay/workspace disks via
//! the staged `qemu-img`, and the byte-exact `meta.json`/`seed.img` writers.

pub mod base;
pub mod cli;
pub mod create;
pub mod envio;
pub mod jsonfmt;
pub mod mux_transport;
pub mod paths;
pub mod rebuild;
pub mod seed;
pub mod spawn;
pub mod spec;
pub mod store;
pub mod transport;
pub mod uncertain;

use vb_cli::command::ParsedCommand;
use vb_cli::dispatch::dispatch;
use vb_cli::exit::ExitCode;

use crate::cli::{globals_of, new_op, store_for, Cli, Effects};
use crate::envio::Env;
use crate::paths::{load_config, make_paths};

/// Captured process effect of one CLI invocation.
#[derive(Debug, PartialEq, Eq)]
pub struct RunOutput {
    pub stdout: String,
    pub stderr: String,
    pub code: u8,
}

impl RunOutput {
    fn ok(stdout: String) -> RunOutput {
        RunOutput {
            stdout,
            stderr: String::new(),
            code: 0,
        }
    }

    fn fail(message: &str, code: ExitCode) -> RunOutput {
        RunOutput {
            stdout: String::new(),
            stderr: format!("error: {message}\n"),
            code: code.as_u8(),
        }
    }
}

/// The real-process effects the shipped binary runs on (statics so the
/// `Effects` borrows are `'static`).
pub fn real_effects() -> Effects<'static> {
    static CONNECTOR: mux_transport::MuxConnector = mux_transport::MuxConnector;
    static SPAWN: spawn::NativeWorkerSpawn = spawn::NativeWorkerSpawn;
    static CLOCK: envio::SystemClock = envio::SystemClock;
    static PROBE: vb_arbitrate::SystemProbe = vb_arbitrate::SystemProbe;
    Effects {
        connector: &CONNECTOR,
        spawn: &SPAWN,
        clock: &CLOCK,
        probe: &PROBE,
    }
}

/// The whole CLI, testable in-process: parse → resolve paths/config → build
/// the `Cli` over the injected effects → dispatch. `argv` excludes the
/// program name (what `vb.ts` hands `parseArgs`).
pub fn run(argv: &[String], env: &dyn Env, effects: &Effects<'_>) -> RunOutput {
    let cmd = match ParsedCommand::parse(argv) {
        Ok(cmd) => cmd,
        Err(err) => return RunOutput::fail(&err.message, err.code),
    };
    let globals = globals_of(&cmd);
    let paths = match make_paths(env, &globals) {
        Ok(paths) => paths,
        Err(err) => return RunOutput::fail(&err.to_string(), ExitCode::Generic),
    };
    let config = match load_config(env, &globals, paths.state_dir()) {
        Ok(config) => config,
        Err(err) => return RunOutput::fail(&err, ExitCode::Generic),
    };
    let mut app = Cli {
        store: store_for(&paths),
        paths,
        env,
        effects,
        cfg: config.cfg,
        stop_grace_ms: config.stop_grace_ms,
        op: new_op(),
        stdin_tty: env.stdin_is_tty(),
    };
    match dispatch(&mut app, &cmd) {
        Ok(outcome) => {
            if let vb_cli::dispatch::CommandOutcome::Exit(code) = outcome {
                // Child-process delegation (`vb ssh`): the raw child status
                // is the CLI's exit code; nothing else is printed.
                return RunOutput {
                    stdout: String::new(),
                    stderr: String::new(),
                    code,
                };
            }
            let mut stdout = match outcome {
                vb_cli::dispatch::CommandOutcome::Ok => String::new(),
                vb_cli::dispatch::CommandOutcome::Message(m) => m,
                vb_cli::dispatch::CommandOutcome::Exit(_) => String::new(),
            };
            if !stdout.is_empty() && !stdout.ends_with('\n') {
                stdout.push('\n');
            }
            RunOutput::ok(stdout)
        }
        Err(err) => RunOutput::fail(&err.message, err.code),
    }
}
