//! The `vb` binary: argv → [`vb_bin::run`] with real effects → print → exit.

use std::io::Write as _;
use std::process::ExitCode;

fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let env = vb_bin::envio::RealEnv;
    let effects = vb_bin::real_effects();
    let out = vb_bin::run(&argv, &env, &effects);
    let mut stdout = std::io::stdout();
    let mut stderr = std::io::stderr();
    let _ = stdout.write_all(out.stdout.as_bytes());
    let _ = stdout.flush();
    let _ = stderr.write_all(out.stderr.as_bytes());
    let _ = stderr.flush();
    ExitCode::from(out.code)
}
