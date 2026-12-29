//! VM materialization: the filesystem half of the oracle's
//! `Registry.create` (`sandbox/src/core/registry.ts:488-575`). The pure
//! validation + `VmMeta` construction lives in `vb-registry`
//! (`Registry::create`); this module publishes the VM atomically: everything
//! is built in a sibling `.tmp-<id>-<pid>` dir and renamed into place, so a
//! crash mid-create leaves only a tmp dir for `doctor` to reap.
//!
//! Injected nondeterminism (documented ports): the `created` timestamp and
//! the boot generation come from [`now_iso8601`] / [`new_generation`]
//! (the oracle uses `Date.now()` + `crypto.randomBytes`); the seed volume
//! serial comes from [`random_bytes`].

use std::cell::Cell;
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use vb_qemu_img::QemuImg;
use vb_registry::meta::VmMeta;

/// `BOOT_NEVER` (`registry.ts`): `start` rewrites the file with a real boot
/// id; "never" means no boot has ever run.
pub const BOOT_NEVER: &str = "never";

/// Epoch milliseconds (oracle `Date.now()`).
pub fn epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// `new Date().toISOString()` — ms precision, UTC. Hand-rolled civil-date
/// math (no chrono; RS-11 minimal deps), same port as `vb-workerd`.
pub fn now_iso8601() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| (d.as_secs() as i64, d.subsec_millis()))
        .unwrap_or((0, 0));
    let (secs, millis) = now;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60,
        millis
    )
}

/// Howard Hinnant's `civil_from_days` (public domain).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

// Per-thread LCG state for the non-unix fallback: seeded once from
// time ^ pid ^ a global counter (so parallel threads' first draws diverge),
// then ADVANCED per byte, so consecutive draws differ even within the same
// millisecond. (The previous per-call re-seed returned identical bytes for
// two calls in the same millisecond — caught by `random_bytes_are_distinct`
// on the Windows CI leg.)
thread_local! {
    static FALLBACK_STATE: Cell<u64> = const { Cell::new(0) };
}

// Advances each seeding so two threads drawing at the same millisecond do
// not derive identical streams from `epoch_ms ^ pid`.
static FALLBACK_SEED_COUNTER: AtomicU64 = AtomicU64::new(0);

/// `crypto.randomBytes(n)`: the OS CSPRNG. On unix this is `/dev/urandom`;
/// elsewhere (unsupported targets) it degrades to a time/pid/thread-derived
/// pseudo-sequence — the create path only uses it for the boot generation
/// and the FAT volume serial, but the fallback is documented, not silent.
pub fn random_bytes(n: usize) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::io::Read as _;
        if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
            let mut out = vec![0u8; n];
            if f.read_exact(&mut out).is_ok() {
                return out;
            }
        }
    }
    // Fallback (non-unix or urandom unavailable): a pseudo-sequence started
    // from time ^ pid ^ a per-thread counter. NOT cryptographically strong.
    let seed = epoch_ms()
        ^ (u64::from(std::process::id()) << 32)
        ^ FALLBACK_SEED_COUNTER.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed);
    FALLBACK_STATE.with(|slot| {
        let mut state = if slot.get() == 0 { seed } else { slot.get() };
        let out: Vec<u8> = (0..n)
            .map(|_| {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                (state >> 33) as u8
            })
            .collect();
        slot.set(state);
        out
    })
}

/// Lowercase base-36 rendering of an integer (`Number.prototype.toString(36)`).
fn to_base36(mut n: u64) -> String {
    if n == 0 {
        return "0".to_string();
    }
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut out = Vec::new();
    while n > 0 {
        out.push(DIGITS[(n % 36) as usize]);
        n /= 36;
    }
    out.reverse();
    String::from_utf8(out).expect("base36 digits are ascii")
}

/// `gen-${Date.now().toString(36)}-${crypto.randomBytes(3).toString("hex")}`
/// — the boot generation for a new VM.
pub fn new_generation() -> String {
    let r = random_bytes(3);
    format!(
        "gen-{}-{:02x}{:02x}{:02x}",
        to_base36(epoch_ms()),
        r[0],
        r[1],
        r[2]
    )
}

/// `JSON.stringify(meta, null, 2) + "\n"` with the oracle's exact key order
/// (`VmMeta` literal in `registry.ts` create).
pub fn meta_text(meta: &VmMeta) -> String {
    let v = vb_model::json::Value::Obj(vec![
        (
            "schemaVersion".to_string(),
            vb_model::json::Value::Number(meta.schema_version),
        ),
        ("id".to_string(), vb_model::json::Value::Str(meta.id.clone())),
        ("name".to_string(), vb_model::json::Value::Str(meta.name.clone())),
        (
            "created".to_string(),
            vb_model::json::Value::Str(meta.created.clone()),
        ),
        (
            "baseHash".to_string(),
            vb_model::json::Value::Str(meta.base_hash.clone()),
        ),
        (
            "guest".to_string(),
            vb_model::json::Value::Str(meta.guest.as_str().to_string()),
        ),
        ("spec".to_string(), meta.spec.clone()),
        (
            "workspaceDir".to_string(),
            vb_model::json::Value::Str(meta.workspace_dir.clone()),
        ),
        (
            "generation".to_string(),
            vb_model::json::Value::Str(meta.generation.clone()),
        ),
        (
            "workspaceMb".to_string(),
            vb_model::json::Value::Number(meta.workspace_mb),
        ),
    ]);
    crate::jsonfmt::stringify_pretty_nl(&v)
}

/// Everything [`materialize`] needs, resolved by the caller (paths, the
/// staged `qemu-img`, the validated meta). `user_data` is the raw
/// `--user-data` file text (the oracle passes it straight into the seed).
pub struct Materialize<'a> {
    pub vms_dir: &'a Path,
    pub final_dir: &'a Path,
    /// `<bases>/<baseHash>/root.qcow2` — the overlay's backing file.
    pub base_root: &'a Path,
    pub qemu_img: &'a Path,
    pub meta: &'a VmMeta,
    pub user_data: Option<&'a str>,
}

/// Build the VM in a tmp dir and rename it into place (oracle `create`'s
/// publish tail: meta.json, overlay, workspace disk, seed.img,
/// boot-generation). Errors are display strings (the CLI wraps them).
pub fn materialize(opts: &Materialize<'_>) -> Result<(), String> {
    crate::base::mkdir_0700(opts.vms_dir)
        .map_err(|e| format!("{}: {e}", opts.vms_dir.display()))?;
    let id = opts.meta.id.as_str();
    let tmp = opts
        .vms_dir
        .join(format!(".tmp-{id}-{}", std::process::id()));
    remove_dir_all_force(&tmp);
    std::fs::create_dir(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
    match publish(opts, &tmp) {
        Ok(()) => Ok(()),
        Err(err) => {
            remove_dir_all_force(&tmp);
            Err(err)
        }
    }
}

fn publish(opts: &Materialize<'_>, tmp: &Path) -> Result<(), String> {
    mkdir_0700_plain(&tmp.join("logs"))?;
    mkdir_0700_plain(&tmp.join("state"))?;

    std::fs::write(tmp.join("meta.json"), meta_text(opts.meta))
        .map_err(|e| format!("{}: {e}", tmp.join("meta.json").display()))?;

    // Overlay: relative backing path so bundle/state moves never orphan it.
    // Computed against the FINAL location (qemu-img resolves backing paths
    // relative to the overlay's directory, which is `final` after rename);
    // tmp and final are siblings, so the same path resolves from tmp too.
    let backing = relative_posix(opts.final_dir, opts.base_root);

    // qemu-img is async (vb-qemu-img); drive it from a short-lived
    // current-thread runtime (the vb-workerd pattern).
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("tokio: {e}"))?;
    let img = QemuImg::new(opts.qemu_img);
    let workspace_mb = opts.meta.workspace_mb as u64;
    rt.block_on(img.create_overlay(tmp.join("overlay.qcow2"), Path::new(&backing)))
        .map_err(|e| e.to_string())?;
    rt.block_on(img.create_workspace(tmp.join("workspace.qcow2"), workspace_mb))
        .map_err(|e| e.to_string())?;

    // Seed: NoCloud CIDATA (the CLI never passes a network-config).
    let seed = crate::seed::build_seed_image(
        "CIDATA",
        &crate::seed::default_seed_files(
            opts.meta.id.as_str(),
            opts.meta.generation.as_str(),
            opts.user_data,
            None,
        ),
        random_serial(),
    )?;
    write_seed_0600(&tmp.join("seed.img"), &seed)?;

    // `start` (worker) rewrites this with a real boot id; "never" means no
    // boot has ever run, so reconcile must not infer host-shutdown from it.
    std::fs::write(tmp.join("boot-generation"), format!("{BOOT_NEVER}\n"))
        .map_err(|e| format!("{}: {e}", tmp.join("boot-generation").display()))?;

    std::fs::rename(tmp, opts.final_dir).map_err(|e| {
        let final_dir = opts.final_dir.display();
        if e.kind() == std::io::ErrorKind::AlreadyExists {
            format!("vm '{}' already exists ({final_dir})", opts.meta.id)
        } else {
            format!("{tmp:?}: {e}")
        }
    })
}

/// Lexical path resolution (Node `path.resolve` semantics without touching
/// the filesystem): absolutize against the cwd, then collapse `.`/`..`.
/// The win32 drive/UNC [`Component::Prefix`] (`C:`, `\\server\share`) is
/// PRESERVED (H-28): dropping it corrupted cross-drive overlay backing
/// paths. On unix no Prefix component is ever produced.
fn resolve_lexical(p: &Path) -> PathBuf {
    let joined = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(p))
            .unwrap_or_else(|_| p.to_path_buf())
    };
    let mut out = PathBuf::new();
    for comp in joined.components() {
        match comp {
            Component::Prefix(s) => out.push(s.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(s) => out.push(s),
        }
    }
    out
}

/// The path's anchor: the leading `Prefix` (win32 drive/UNC) plus `RootDir`
/// components. Unix paths always anchor at the single `RootDir`.
fn anchor_of(p: &Path) -> Vec<Component<'_>> {
    p.components()
        .take_while(|c| matches!(c, Component::Prefix(_) | Component::RootDir))
        .collect()
}

/// Native-absolute path rendered with forward slashes (the oracle's
/// `split(path.sep).join("/")`). Backslashes are only a separator on Windows,
/// so the substitution is gated there (a unix filename may contain `\`).
fn to_posix(p: &Path) -> String {
    let s = p.display().to_string();
    if cfg!(windows) {
        s.replace('\\', "/")
    } else {
        s
    }
}

/// `path.relative(from, to)` + the oracle's `split(path.sep).join("/")`:
/// a forward-slash relative path from `from` to `to`, computed lexically.
/// When the two paths have different anchors (cross-drive `C:` vs `D:`, or
/// drive vs UNC) no relative path exists — the absolute target is returned
/// instead (H-28), so the overlay backing file still resolves instead of a
/// corrupt `../../…` walk off the wrong volume.
/// `pub(crate)`: the rebuild materializer computes the same backing path.
pub(crate) fn relative_posix(from: &Path, to: &Path) -> String {
    let f = resolve_lexical(from);
    let t = resolve_lexical(to);
    let anchor = anchor_of(&f);
    if anchor_of(&t) != anchor {
        return to_posix(&t);
    }
    let skip = anchor.len();
    let fs: Vec<Component> = f.components().skip(skip).collect();
    let ts: Vec<Component> = t.components().skip(skip).collect();
    let common = fs
        .iter()
        .zip(ts.iter())
        .take_while(|(a, b)| a == b)
        .count();
    let mut parts: Vec<String> = vec!["..".to_string(); fs.len() - common];
    parts.extend(
        ts[common..]
            .iter()
            .map(|c| c.as_os_str().to_string_lossy().into_owned()),
    );
    parts.join("/")
}

/// The 4-byte FAT volume serial (oracle: `crypto.randomBytes(4)`).
pub(crate) fn random_serial() -> [u8; 4] {
    let r = random_bytes(4);
    [r[0], r[1], r[2], r[3]]
}

/// `fs.openSync(seed.img, "w", 0o600)` + sparse write + close.
pub(crate) fn write_seed_0600(path: &Path, seed: &crate::seed::SeedImage) -> Result<(), String> {
    let mut open = std::fs::OpenOptions::new();
    open.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open.mode(0o600);
    }
    let mut file = open
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    seed.write_to(&mut file)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    file.flush()
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// `fs.mkdirSync(dir, { mode: 0o700 })` (non-recursive, like the oracle's
/// `logs`/`state` dirs).
pub(crate) fn mkdir_0700_plain(path: &Path) -> Result<(), String> {
    // win32: the `mode()` call below is unix-only, so `mut` is unused there.
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(path)
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// `fs.rmSync(path, { recursive: true, force: true })`.
pub(crate) fn remove_dir_all_force(path: &Path) {
    match std::fs::remove_dir_all(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base36_matches_js() {
        assert_eq!(to_base36(0), "0");
        assert_eq!(to_base36(35), "z");
        assert_eq!(to_base36(36), "10");
        // Node: (new Date("2026-12-24T00:26:27.315Z").getTime()).toString(36)
        assert_eq!(to_base36(1_798_071_987_315), "my0tmws3");
    }

    #[test]
    fn iso8601_shape() {
        let s = now_iso8601();
        // e.g. 2026-12-24T00:26:27.315Z
        assert_eq!(s.len(), 24);
        assert!(s.ends_with('Z'));
        assert_eq!(&s[4..5], "-");
        assert_eq!(&s[10..11], "T");
        assert_eq!(&s[19..20], ".");
    }

    #[test]
    fn generation_shape() {
        let g = new_generation();
        assert!(g.starts_with("gen-"));
        let rest = &g[4..];
        let (time, hex) = rest.split_once('-').expect("gen-<t>-<hex>");
        assert!(!time.is_empty());
        assert_eq!(hex.len(), 6);
        assert!(hex.bytes().all(|b| b.is_ascii_hexdigit()));
    }

    #[test]
    fn relative_posix_matches_node_path_relative() {
        // Node: path.relative("/s/vms/vm1", "/s/bases/h/root.qcow2")
        assert_eq!(
            relative_posix(
                Path::new("/s/vms/vm1"),
                Path::new("/s/bases/abcd/root.qcow2")
            ),
            "../../bases/abcd/root.qcow2"
        );
        // Node: path.relative("/s/vms/a", "/s/vms") === ".."
        assert_eq!(
            relative_posix(Path::new("/s/vms/a"), Path::new("/s/vms")),
            ".."
        );
        // Lexical .. collapse before comparing.
        assert_eq!(
            relative_posix(
                Path::new("/s/vms/./vm1"),
                Path::new("/s/bases/../bases/h/root.qcow2")
            ),
            "../../bases/h/root.qcow2"
        );
    }

    #[test]
    fn random_bytes_are_distinct() {
        assert_ne!(random_bytes(16), random_bytes(16));
    }

    /// Lexical collapse on a posix-shaped absolute path (the win32 drive
    /// prefix variant lives in its `#[cfg(windows)]` sibling below — on a
    /// Windows host `/s/...` is drive-relative, not absolute).
    #[cfg(unix)]
    #[test]
    fn resolve_lexical_collapses_dots_on_absolute_paths() {
        assert_eq!(
            resolve_lexical(Path::new("/s/vms/./vm1/../vm2")),
            PathBuf::from("/s/vms/vm2")
        );
    }

    // H-28: the win32 drive/UNC prefix must survive lexical resolution, and a
    // cross-anchor relative path is impossible — the absolute target is
    // returned so the overlay backing file still resolves.
    #[cfg(windows)]
    #[test]
    fn resolve_lexical_preserves_drive_prefix() {
        assert_eq!(
            resolve_lexical(Path::new("C:\\state\\..\\state\\vms\\vm1")),
            PathBuf::from("C:\\state\\vms\\vm1")
        );
    }

    #[cfg(windows)]
    #[test]
    fn relative_posix_same_drive_is_relative() {
        assert_eq!(
            relative_posix(
                Path::new("C:\\state\\vms\\vm1"),
                Path::new("C:\\state\\bases\\abcd\\root.qcow2"),
            ),
            "../../bases/abcd/root.qcow2"
        );
    }

    #[cfg(windows)]
    #[test]
    fn relative_posix_cross_drive_returns_absolute_target() {
        // Overlay on C:, base on D: — the backing path must be the absolute
        // target (forward-slash form), not a corrupt `../../` walk.
        assert_eq!(
            relative_posix(
                Path::new("C:\\state\\vms\\vm1"),
                Path::new("D:\\bases\\abcd\\root.qcow2"),
            ),
            "D:/bases/abcd/root.qcow2"
        );
    }

    #[cfg(windows)]
    #[test]
    fn relative_posix_drive_to_unc_returns_absolute_target() {
        assert_eq!(
            relative_posix(
                Path::new("C:\\state\\vms\\vm1"),
                Path::new("\\\\fileserver\\bases\\abcd\\root.qcow2"),
            ),
            "//fileserver/bases/abcd/root.qcow2"
        );
    }
}
