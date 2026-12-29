//! Help / usage text builders (oracle: `vb.ts` `help()`, printed verbatim on
//! `vb` / `vb help` / `vb --help`, exit 0).

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

/// The one-line usage summary (`usage: vb <verb> [args] [--flags]`), exposed
/// separately so error paths / wrappers can reuse the exact wording.
pub fn usage_line() -> String {
    "usage: vb <verb> [args] [--flags]".to_string()
}

/// The exit-code legend ("0 ok/no-op · 1 error · …"), assembled from
/// [`crate::exit::ExitCode`] so it cannot drift from the contract. Two lines
/// matching the `vb.ts` `help()` layout exactly.
pub fn exit_codes_legend() -> String {
    let entries = crate::exit::ExitCode::ALL
        .iter()
        .map(|c| format!("{} {}", c.as_u8(), c.legend()))
        .collect::<Vec<_>>();
    format!(
        "exit codes\n  {} · {} · {} · {}\n  {} · {} · {}",
        entries[0], entries[1], entries[2], entries[3], entries[4], entries[5], entries[6]
    )
}

/// The full help text — `vb.ts` `help()` shape plus one deliberate
/// deviation: the M6-R1 data-preservation note (the Rust CLI supersedes the
/// TS `gracefulStop` shortcut, so the override flag must be discoverable).
/// Ends with a single trailing newline: print it without adding another (the
/// TS `console.log` appends exactly one).
pub fn help_text() -> String {
    format!(
        "vb — ValenceBox CLI\n\
         \n\
         usage: vb <verb> [args] [--flags]\n\
         \n\
         verbs\n\
         \x20 ls                                   list VMs (+ probe live state, egress policy)\n\
         \x20 create <id> [--workspace <dir>] [--mem <MiB>] [--cpus <n>]\n\
         \x20        [--egress none|allowlist:h1,h2] [--user-data <path>] [--guest x86_64|aarch64]\n\
         \x20 start <id> [--allow-base-mismatch]  spawn the detached worker and connect\n\
         \x20 stop <id>                            graceful stop (waits out the stop grace)\n\
         \x20 attach <id>                          serial console over the worker socket\n\
         \x20 ssh <id> [-- <ssh args...>]          ssh via ProxyCommand (vb __sshbridge)\n\
         \x20 logs <id> [file] [-f]                per-VM log files (worker.log, proxy.log)\n\
         \x20 rebuild <id> [--yes]                 discard overlay + workspace disk, re-materialize\n\
         \x20 rm <id> [--yes]                      delete the VM (host workspace is NEVER touched)\n\
         \x20 doctor [--repair]                    reconcile + integrity pass\n\
         \n\
         data preservation\n\
         \x20 rm/rebuild refuse when the last stop could not confirm the final\n\
         \x20 guest→host sync; override with --force-after-uncertain-sync\n\
         \n\
         global flags\n\
         \x20 --state-dir <dir> --runtime-dir <dir> --resources-root <dir> --images-root <dir>\n\
         \x20 --config <file>   --yes\n\
         \n\
         {legend}",
        legend = exit_codes_legend()
    )
}

#[cfg(test)]
mod tests {
    extern crate std;

    #[test]
    fn help_matches_oracle_shape() {
        let h = super::help_text();
        assert!(h.starts_with("vb — ValenceBox CLI\n\nusage: vb <verb> [args] [--flags]"));
        assert!(h.contains("__sshbridge"));
        assert!(h.contains("stop <id>"));
        assert!(h.contains("doctor [--repair]"));
        assert!(h.contains("--egress none|allowlist:h1,h2"));
        assert!(h.contains("--config <file>   --yes"));
        assert!(h.contains("exit codes"));
        assert!(h.contains("--force-after-uncertain-sync"));
        assert!(h.contains("0 ok/no-op · 1 error · 2 base-hash mismatch · 3 free-disk floor"));
        assert!(h.contains("4 workspace conflict/nested · 5 already running · 6 protocol-version mismatch"));
    }

    #[test]
    fn usage_line_exact() {
        assert_eq!(super::usage_line(), "usage: vb <verb> [args] [--flags]");
    }

    #[test]
    fn legend_lines_match_help() {
        let legend = super::exit_codes_legend();
        assert!(legend.starts_with("exit codes\n  0 ok/no-op"));
        assert!(legend.contains("· 6 protocol-version mismatch"));
    }
}
