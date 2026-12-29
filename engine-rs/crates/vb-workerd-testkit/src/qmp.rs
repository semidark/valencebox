//! Fake QMP server: greeting + the command surface the worker uses
//! (`qmp_capabilities`, `query-status`, `query-balloon`, `balloon`,
//! `system_powerdown`, `quit`), mirroring sandbox/test/fake-qemu.js.
//!
//! Protocol fidelity (H4, review W4-1): real QMP rejects every command
//! except `qmp_capabilities` until the session is negotiated, so this fake
//! tracks a per-session `negotiated` flag and answers pre-negotiation
//! commands (including `quit`) with a `CommandNotSupported` error. Duplicate
//! `qmp_capabilities` remain accepted (idempotent, like real QEMU).

use std::io;
use std::sync::Arc;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};

use crate::json::string_field;
use crate::supervisor::{Config, Shared};
use crate::{ExitReason, FakeEvent, FakeExit};

/// Greeting line (NDJSON). Carries the `{"QMP":{"version":{"fake":true}}}`
/// shape plus the capabilities field real QMP always sends.
const GREETING: &str = "{\"QMP\":{\"version\":{\"fake\":true},\"capabilities\":[]}}\n";

/// Accept QMP connections until the supervisor aborts this task.
pub(crate) async fn serve(listener: UnixListener, shared: Arc<Shared>, cfg: Config) {
    while let Ok((stream, _)) = listener.accept().await {
        let _ = session(stream, &shared, &cfg).await;
    }
}

async fn session(stream: UnixStream, shared: &Shared, cfg: &Config) -> io::Result<()> {
    let (rd, mut wr) = stream.into_split();
    let mut lines = BufReader::new(rd).lines();
    wr.write_all(GREETING.as_bytes()).await?;
    let mut negotiated = false;
    while let Some(line) = lines.next_line().await? {
        let Some(cmd) = string_field(&line, "execute") else {
            continue; // not a command line (tolerant, like the TS fake)
        };
        let id = string_field(&line, "id");
        shared.record(FakeEvent::QmpCommand(cmd.clone()));
        let mut exit: Option<FakeExit> = None;
        let reply = if !negotiated && cmd != "qmp_capabilities" {
            // Real QMP: pre-negotiation, only qmp_capabilities is legal.
            err_reply(
                "CommandNotSupported",
                &format!("fake-qemu: command '{cmd}' requires qmp_capabilities first"),
                &id,
            )
        } else {
            match cmd.as_str() {
                "qmp_capabilities" => {
                    negotiated = true;
                    ok_reply("{}", &id)
                }
                "balloon" => ok_reply("{}", &id),
                "query-status" => {
                    ok_reply(r#"{"status":"running","running":true,"singlestep":false}"#, &id)
                }
                "query-balloon" => ok_reply(&format!("{{\"actual\":{}}}", cfg.balloon_bytes), &id),
                "system_powerdown" => {
                    shared.record(FakeEvent::Powerdown);
                    if cfg.poweroff_on_shutdown {
                        exit = Some(FakeExit::exit_code(0, ExitReason::SystemPowerdown));
                    }
                    ok_reply("{}", &id)
                }
                "quit" => {
                    exit = Some(FakeExit::exit_code(0, ExitReason::QmpQuit));
                    ok_reply("{}", &id)
                }
                other => err_reply("GenericError", &format!("fake-qemu: unsupported command '{other}'"), &id),
            }
        };
        // Flush the reply before the exit tears the socket down.
        wr.write_all(reply.as_bytes()).await?;
        if let Some(exit) = exit {
            shared.trigger_exit(exit);
            return Ok(());
        }
    }
    Ok(())
}

fn ok_reply(ret: &str, id: &Option<String>) -> String {
    match id {
        Some(id) => format!("{{\"return\":{ret},\"id\":\"{id}\"}}\n"),
        None => format!("{{\"return\":{ret}}}\n"),
    }
}

fn err_reply(class: &str, desc: &str, id: &Option<String>) -> String {
    let body = format!("{{\"class\":\"{class}\",\"desc\":\"{desc}\"}}");
    match id {
        Some(id) => format!("{{\"error\":{body},\"id\":\"{id}\"}}\n"),
        None => format!("{{\"error\":{body}}}\n"),
    }
}
