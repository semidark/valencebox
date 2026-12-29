//! The ssh `ProxyCommand` string builder (`vb.ts` `buildSshProxyCommand`).
//!
//! The exact string is asserted by `sandbox/test/cli.test.ts` (POSIX quoting
//! of metacharacters, `%` doubling for OpenSSH token expansion, win32
//! double-quote handling, global flags forwarded before the verb).
//!
//! Quoting rules (from vb.ts):
//!   - OpenSSH expands `%h`/`%p`/… in ProxyCommand BEFORE the shell runs, so
//!     every literal `%` in a path must be doubled (`%%`);
//!   - POSIX `/bin/sh`: single-quote anything a shell would touch — whitespace
//!     AND metacharacters (`'`, `"`, `$`, `(`, `;`, …);
//!   - win32 `cmd.exe`: single quotes are literal there, so use double
//!     quotes per the `CommandLineToArgvW` escaping rules (backslash-run
//!     doubling before quotes, cmd metacharacters force quoting).
//!
//! Pure: the calling client injects the node binary path, the vb entry path,
//! the runtime-quote style and the global flags to forward — nothing here
//! reads the environment.

use alloc::format;
use alloc::string::{String, ToString};

/// Shell quoting dialect (the `process.platform === "win32"` branch).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuoteStyle {
    /// POSIX `/bin/sh` single-quoting.
    Posix,
    /// win32 `cmd.exe` double-quoting.
    Win32,
}

/// Characters excluded from the free POSIX set; anything else forces
/// single-quoting (`vb.ts` `/[^A-Za-z0-9_@+=:,./-]/`).
fn needs_posix_quoting(s: &str) -> bool {
    s.chars().any(|c| {
        !c.is_ascii_alphanumeric() && !matches!(c, '_' | '@' | '+' | '=' | ':' | ',' | '.' | '/' | '-')
    })
}

fn posix_quote(s: &str) -> String {
    if needs_posix_quoting(s) {
        let inner = s.replace('\'', "'\\''");
        format!("'{inner}'")
    } else {
        s.to_string()
    }
}

/// Characters that force win32 quoting (H-29): whitespace and `"` (the argv
/// parser OpenSSH uses to re-split the ProxyCommand splits on these), the
/// `cmd.exe` metacharacters `& | < > ^ ( )` (unquoted they split the command
/// line into separate commands or redirections), and `%`. An empty token
/// still needs the empty `""` pair or it vanishes.
fn needs_win32_quoting(s: &str) -> bool {
    s.is_empty()
        || s.chars().any(|c| {
            c.is_whitespace()
                || matches!(c, '"' | '&' | '|' | '<' | '>' | '^' | '(' | ')' | '%')
        })
}

/// win32 token quoting per the `CommandLineToArgvW` rules the C runtime (and
/// therefore OpenSSH's ProxyCommand re-split) applies: wrap in double
/// quotes; a run of `n` backslashes directly before a `"` becomes `2n+1`
/// backslashes + escaped quote; a trailing run of `n` backslashes doubles to
/// `2n` so it cannot escape the closing quote.
///
/// Residual (documented, not fixable here): if the ProxyCommand is run
/// through `cmd.exe`, percent expansion (`%VAR%`) happens at cmd's parse
/// time — quoting does not stop it. The `%%` doubling in
/// [`build_ssh_proxy_command`] stops OpenSSH's own `%h`-style token
/// expansion; a path containing a literal `%` under cmd.exe remains a
/// best-effort case.
fn win32_quote(s: &str) -> String {
    if !needs_win32_quoting(s) {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for c in s.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                for _ in 0..backslashes * 2 + 1 {
                    out.push('\\');
                }
                out.push('"');
                backslashes = 0;
            }
            _ => {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                backslashes = 0;
                out.push(c);
            }
        }
    }
    for _ in 0..backslashes * 2 {
        out.push('\\');
    }
    out.push('"');
    out
}

/// Build the `vb __sshbridge <id> <forward>` ProxyCommand, mirroring
/// `vb.ts` `buildSshProxyCommand(id, forwardName, vbPath, globalFlags)`.
///
/// Returns e.g.:
/// `"/usr/bin/node /opt/vb/dist/cli/vb.js --runtime-dir '/tmp/my run' __sshbridge t9 ssh"`
///
/// `exec_path` and `vb_path` are injected by the caller (the TS defaults are
/// `process.execPath` / `process.argv[1]` — environment reads that belong to
/// the real client, not this layer).
pub fn build_ssh_proxy_command(
    id: &str,
    forward: &str,
    exec_path: &str,
    vb_path: &str,
    global_flags: &[&str],
    style: QuoteStyle,
) -> String {
    let pct = |s: String| s.replace('%', "%%");
    let q = |s: &str| match style {
        QuoteStyle::Posix => pct(posix_quote(s)),
        QuoteStyle::Win32 => pct(win32_quote(s)),
    };
    let flags: String = global_flags.iter().map(|a| format!(" {}", q(a))).collect();
    // The oracle template: `q(exec) + " " + q(vbPath) + flags + " __sshbridge id forward"`
    // — id and forward are deliberately NOT shell-quoted (they are validated
    // [a-z0-9._-] / [a-z0-9-] tokens by the command layer), exactly as in TS.
    // Native case: when the binary IS its own entry (no interpreter + script
    // pair), the second token would be a duplicated argv[0] — emit one token.
    if vb_path == exec_path {
        return format!("{}{} __sshbridge {} {}", q(exec_path), flags, id, forward);
    }
    format!("{} {}{} __sshbridge {} {}", q(exec_path), q(vb_path), flags, id, forward)
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;

    const NODE: &str = "/usr/bin/node";

    #[test]
    fn names_the_bridge_verb_and_entry_and_exec() {
        let pc = build_ssh_proxy_command("t9", "ssh", NODE, "/opt/vb/dist/cli/vb.js", &[], QuoteStyle::Posix);
        assert!(pc.contains("__sshbridge t9 ssh"), "{pc}");
        assert!(pc.contains("/opt/vb/dist/cli/vb.js"), "{pc}");
        assert!(pc.contains("/usr/bin/node"), "{pc}");
        assert!(pc.starts_with("/usr/bin/node /opt/vb/dist/cli/vb.js __sshbridge t9 ssh"), "{pc}");
    }

    #[test]
    fn native_binary_emits_one_token_when_binary_is_its_own_entry() {
        // The native `vb` has no interpreter+script pair: duplicating the
        // binary would make ssh exec `vb vb …` (argv[1] = the path → unknown
        // verb). One token only.
        let pc = build_ssh_proxy_command(
            "t9",
            "ssh",
            "/opt/vb/vb-bin",
            "/opt/vb/vb-bin",
            &["--state-dir", "/tmp/my run"],
            QuoteStyle::Posix,
        );
        assert_eq!(pc, "/opt/vb/vb-bin --state-dir '/tmp/my run' __sshbridge t9 ssh");
    }

    #[test]
    fn forwards_global_flags_before_the_verb_quoted() {
        let pc = build_ssh_proxy_command(
            "t9",
            "ssh",
            NODE,
            "/opt/vb/dist/cli/vb.js",
            &["--runtime-dir", "/tmp/my run"],
            QuoteStyle::Posix,
        );
        assert!(pc.contains("vb.js --runtime-dir '/tmp/my run' __sshbridge t9 ssh"), "{pc}");
    }

    #[test]
    fn posix_quotes_metachars_and_doubles_percent() {
        // Oracle test vector: `--state-dir '/tmp/it'\''s $(x) %%h'`.
        let pc = build_ssh_proxy_command(
            "t9",
            "ssh",
            NODE,
            "/opt/vb/dist/cli/vb.js",
            &["--state-dir", "/tmp/it's $(x) %h"],
            QuoteStyle::Posix,
        );
        assert!(pc.contains("--state-dir '/tmp/it'\\''s $(x) %%h'"), "{pc}");
    }

    #[test]
    fn win32_double_quotes_spaced_paths() {
        let pc = build_ssh_proxy_command(
            "t9",
            "ssh",
            "C:\\Program Files\\nodejs\\node.exe",
            "C:\\vb\\dist\\cli\\vb.js",
            &["--state-dir", "C:\\Users\\Jane Doe\\vb"],
            QuoteStyle::Win32,
        );
        assert!(pc.contains("\"C:\\Users\\Jane Doe\\vb\""), "{pc}");
        // Single quotes are literal in cmd.exe — a single-quoted token must
        // never appear.
        assert!(!pc.contains('\''), "{pc}");
    }

    // H-29: the hardened win32 quoting contract.
    #[test]
    fn win32_quotes_cmd_metachars() {
        // Unquoted, these split the cmd.exe command line into separate
        // commands / redirections.
        for meta in ["&", "|", "<", ">", "^", "(", ")"] {
            let token = format!("C:\\vb\\a{meta}b");
            let pc =
                build_ssh_proxy_command("t9", "ssh", "vb", "vb", &["--state-dir", &token], QuoteStyle::Win32);
            assert!(
                pc.contains(&format!("\"{token}\"")),
                "metachar {meta:?} must be inside a quoted token: {pc}"
            );
        }
    }

    #[test]
    fn win32_quotes_percent() {
        // `%` forces quoting on top of the `%%` doubling (which stops
        // OpenSSH's own token expansion).
        let pc = build_ssh_proxy_command(
            "t9",
            "ssh",
            "vb",
            "vb",
            &["--state-dir", "C:\\vb\\100%\\run"],
            QuoteStyle::Win32,
        );
        assert!(pc.contains("\"C:\\vb\\100%%\\run\""), "{pc}");
    }

    #[test]
    fn win32_escapes_embedded_quotes() {
        // A `"` inside the path must not terminate the quoted token.
        assert_eq!(win32_quote("a\"b"), "\"a\\\"b\"");
    }

    #[test]
    fn win32_doubles_backslash_run_before_quote() {
        // `foo\"` — the 1-backslash run becomes 3 (`\\\"`): the doubled
        // backslash stays literal, the last one escapes the quote.
        assert_eq!(win32_quote("foo\\\"bar"), "\"foo\\\\\\\"bar\"");
    }

    #[test]
    fn win32_doubles_trailing_backslashes() {
        // A trailing `\` INSIDE a quoted token would escape the closing
        // quote, so the run doubles. An unquoted token needs nothing: a
        // backslash is inert unless it precedes a `"`.
        assert_eq!(win32_quote("C:\\my share\\"), "\"C:\\my share\\\\\"");
        assert_eq!(win32_quote("C:\\share\\"), "C:\\share\\");
    }

    #[test]
    fn win32_empty_token_still_quotes() {
        assert_eq!(win32_quote(""), "\"\"");
    }

    #[test]
    fn win32_free_tokens_stay_unquoted() {
        // Backslashes alone are not cmd metacharacters.
        assert_eq!(win32_quote("C:\\vb\\dist\\cli\\vb.js"), "C:\\vb\\dist\\cli\\vb.js");
    }

    #[test]
    fn free_posix_tokens_stay_unquoted() {
        let pc = build_ssh_proxy_command(
            "t9",
            "ssh",
            NODE,
            "vb",
            &["--images-root", "/home/u/.local/share/valencebox-images"],
            QuoteStyle::Posix,
        );
        assert!(
            pc.contains("--images-root /home/u/.local/share/valencebox-images __sshbridge t9 ssh"),
            "{pc}"
        );
    }
}
