//! `vb-accept-run` CLI: execute a JSON gate manifest, write per-gate
//! `report.json` + `output.log` artifacts under the manifest's evidence dir,
//! and emit `summary.json`.
//!
//! Exit-code contract:
//! - 0 — no gate FAILed and none is BLOCKED (all PASS/N-A)
//! - 1 — at least one gate FAILed
//! - 2 — at least one gate is BLOCKED and none FAILed
//! - 3 — manifest/usage/IO/runner failure (message on stderr)

use std::path::PathBuf;
use std::process::ExitCode;

use vb_accept_run::manifest::parse_manifest_file;
use vb_accept_run::report_json::summary_to_json;
use vb_accept_run::runner::run_all;

const USAGE: &str = "usage: vb-accept-run <manifest.json> [--summary <path>]";

fn main() -> ExitCode {
    match run() {
        Ok(code) => ExitCode::from(code),
        Err(message) => {
            eprintln!("error: {message}");
            ExitCode::from(3)
        }
    }
}

fn run() -> Result<u8, String> {
    let mut manifest_path: Option<PathBuf> = None;
    let mut summary_path: Option<PathBuf> = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--summary" => {
                let path = args.next().ok_or_else(|| format!("{USAGE}: --summary needs a path"))?;
                summary_path = Some(PathBuf::from(path));
            }
            other if other.starts_with("--") => {
                return Err(format!("unknown option '{other}'; {USAGE}"))
            }
            other => {
                if manifest_path.is_some() {
                    return Err(format!("unexpected argument '{other}'; {USAGE}"));
                }
                manifest_path = Some(PathBuf::from(other));
            }
        }
    }
    let manifest_path = manifest_path.ok_or_else(|| format!("{USAGE}: manifest path required"))?;

    let plan =
        parse_manifest_file(&manifest_path).map_err(|e| format!("manifest error: {e}"))?;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("runtime error: {e}"))?;
    let summary = runtime
        .block_on(run_all(&plan))
        .map_err(|e| format!("runner error: {e}"))?;

    let summary_path = summary_path.unwrap_or_else(|| plan.evidence_dir.join("summary.json"));
    let json = summary_to_json(&summary);
    std::fs::write(&summary_path, json)
        .map_err(|e| format!("cannot write summary {}: {e}", summary_path.display()))?;

    for gate in &summary.gates {
        println!("{}: {}", gate.name, gate.decision.disposition);
    }
    println!(
        "summary: {} (exit code {})",
        summary_path.display(),
        summary.exit_code()
    );
    Ok(summary.exit_code())
}