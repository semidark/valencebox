//! Worker-environment sanitization and system-Node resolution
//! (`client.ts` `WORKER_ENV_DENY`/`WORKER_ENV_DENY_RE`/`sanitizeWorkerEnv`/
//! `findNodeBinary`), transcribed as pure functions.
//!
//! Environment sanitization is load-bearing (`client.ts:5-11`): a leaked
//! `NODE_TLS_REJECT_UNAUTHORIZED=0` would silently disable the proxy's
//! upstream TLS verification, `WORKSPACE_DIR` would fight meta.json (the
//! VmSpec is authoritative), and inherited credential vars have no business
//! existing in a worker process. The patterns intentionally *over-match* —
//! fail-safe toward removal.
//!
//! The regex is transcribed byte-wise (no regex dependency): the worker and
//! pidfile parsers in `vb-worker` use the same technique for the frozen
//! `pid <digits>` text. UTF-8 continuation bytes are >= 0x80 and never equal
//! an ASCII pattern byte, so byte scanning is exact here.

/// Env vars stripped from the worker environment (exact names,
/// `client.ts:23-27`).
pub const WORKER_ENV_DENY: [&str; 3] = [
    "WORKSPACE_DIR",
    "NODE_TLS_REJECT_UNAUTHORIZED",
    "ELECTRON_RUN_AS_NODE",
];

/// Credential-shaped words (`WORKER_ENV_DENY_RE` alternative 1:
/// `(^|_)(TOKEN|SECRET|...|$|_)`).
const DENY_WORDS: [&str; 7] = [
    "TOKEN",
    "SECRET",
    "PASSWORD",
    "PASSWD",
    "PRIVATE_KEY",
    "CREDENTIAL",
    "API_KEY",
];

/// Provider-key prefixes (`WORKER_ENV_DENY_RE` alternative 2:
/// `^(AWS|GITHUB|...)_[A-Z_]*(KEY|SECRET|TOKEN)`, unanchored end).
const PROVIDER_PREFIXES: [&str; 9] = [
    "AWS",
    "GITHUB",
    "GITLAB",
    "SLACK",
    "STRIPE",
    "OPENAI",
    "AZURE",
    "GOOGLE",
    "DIGITALOCEAN",
];

/// Alternative-2 suffixes that must *start* at some split point.
const PROVIDER_SUFFIXES: [&str; 3] = ["KEY", "SECRET", "TOKEN"];

/// `(^|_)WORD($|_)`: the word occurs with a start-or-`_` byte before it and
/// an end-or-`_` byte after it.
fn matches_deny_word(key: &[u8], word: &[u8]) -> bool {
    let mut i = 0;
    while i + word.len() <= key.len() {
        if &key[i..i + word.len()] == word {
            let left_ok = i == 0 || key[i - 1] == b'_';
            let right_ok = i + word.len() == key.len() || key[i + word.len()] == b'_';
            if left_ok && right_ok {
                return true;
            }
        }
        i += 1;
    }
    false
}

/// `^(PREFIX)_[A-Z_]*(KEY|SECRET|TOKEN)`: the key starts with a provider
/// prefix plus `_`, and some suffix of the remainder starts with
/// KEY/SECRET/TOKEN while everything between is `[A-Z_]*` (existence is
/// equivalent to the JS engine's greedy match with backtracking).
fn matches_provider_key(key: &[u8]) -> bool {
    PROVIDER_PREFIXES.iter().any(|prefix| {
        let pb = prefix.as_bytes();
        if key.len() <= pb.len() || &key[..pb.len()] != pb || key[pb.len()] != b'_' {
            return false;
        }
        let mut j = pb.len() + 1;
        loop {
            if PROVIDER_SUFFIXES
                .iter()
                .any(|suffix| key[j..].starts_with(suffix.as_bytes()))
            {
                return true;
            }
            if j < key.len() && (key[j].is_ascii_uppercase() || key[j] == b'_') {
                j += 1;
            } else {
                return false;
            }
        }
    })
}

/// True when `WORKER_ENV_DENY_RE` matches `key` (either alternative).
fn is_denied_by_pattern(key: &str) -> bool {
    let bytes = key.as_bytes();
    DENY_WORDS
        .iter()
        .any(|w| matches_deny_word(bytes, w.as_bytes()))
        || matches_provider_key(bytes)
}

/// Copy `env` with the denylist applied (`sanitizeWorkerEnv`): exact-name
/// denies first, then the credential pattern; everything else is kept in
/// insertion order. Fail-safe: the patterns over-match on purpose.
pub fn sanitize_worker_env(env: &[(String, String)]) -> Vec<(String, String)> {
    env.iter()
        .filter(|(key, _)| {
            !WORKER_ENV_DENY.contains(&key.as_str()) && !is_denied_by_pattern(key)
        })
        .cloned()
        .collect()
}

/// First value for `key` (JS `env[key]` via `??`: the first *present* key
/// wins, even when its value is empty).
fn env_get<'a>(env: &'a [(String, String)], key: &str) -> Option<&'a str> {
    env.iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}

/// `path.join(dir, exe)` for the single-segment cases the oracle produces;
/// a trailing separator on `dir` is not doubled.
fn join_path(dir: &str, exe: &str, sep: char) -> String {
    if dir.ends_with(sep) {
        format!("{dir}{exe}")
    } else {
        format!("{dir}{sep}{exe}")
    }
}

/// The oracle's refusal text (`client.ts:98-101`), em-dash included.
pub const NO_SYSTEM_NODE_ERROR: &str = "no system Node binary found — workers run under \
a pinned Node LTS, not the Electron binary. Install Node or set \
VALENCEBOX_NODE=/path/to/node.";

/// Resolve the Node binary the worker runs under (`findNodeBinary`).
///
/// **Native-era note:** the workerd spawn path ([`crate::spawn`]) execs the
/// native `vb-workerd` binary and never consults this; the function remains
/// as the oracle's `findNodeBinary` mirror (characterization-pinned).
///
/// Order (`client.ts:80-102`): a non-empty `VALENCEBOX_NODE` wins; outside
/// Electron the caller's own executable path is the answer; under Electron
/// (where `exec_path` IS the Electron binary and must never be run as a
/// worker) search the PATH for `node`/`node.exe`, skipping empty directories
/// and honoring the win32 `PATH`/`Path`/`path` casing spread.
///
/// `executable` is the injected access check (`fs.accessSync(p, X_OK)`);
/// `windows` selects the delimiter (`;` vs `:`) and the `node.exe` name.
pub fn resolve_node_binary(
    env: &[(String, String)],
    exec_path: &str,
    under_electron: bool,
    windows: bool,
    executable: &dyn Fn(&str) -> bool,
) -> Result<String, String> {
    if let Some(v) = env_get(env, "VALENCEBOX_NODE") {
        if !v.is_empty() {
            return Ok(v.to_string());
        }
    }
    if !under_electron {
        return Ok(exec_path.to_string());
    }
    let exe = if windows { "node.exe" } else { "node" };
    // win32 env keys are case-insensitive at the OS level, but a spread copy
    // keeps the stored casing (`Path`), so a strict `env.PATH` lookup would
    // miss it (`client.ts:84-87`).
    let path_value = env_get(env, "PATH")
        .or_else(|| env_get(env, "Path"))
        .or_else(|| env_get(env, "path"))
        .unwrap_or("");
    let delim = if windows { ';' } else { ':' };
    for dir in path_value.split(delim) {
        if dir.is_empty() {
            continue;
        }
        let candidate = join_path(dir, exe, if windows { '\\' } else { '/' });
        if executable(&candidate) {
            return Ok(candidate);
        }
    }
    Err(NO_SYSTEM_NODE_ERROR.to_string())
}