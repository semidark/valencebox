// Boot-generation marker — the create-time `never` / boot-time marker pair.
//
// Oracles:
//   - create: `registry.ts` writes `never\n` at VM creation;
//   - boot: `worker-main.ts:348-352` writes `${meta.generation}:boot-${nonce.slice(0, 8)}\n`
//     BEFORE host arbitration runs (the worker.sock bind is the lock, so no
//     TOCTOU between marker write and spawn);
//   - read: `registry.ts` trims the file; `never` means never-booted, and
//     "marker booted, no recorded exit" is reconcile's `host-shutdown`
//     evidence (STATE-01, CD-09, CD-11).
//
// CD-09 disposition: the Rust writer emits the **nonce-free** form
// (`<generation>:boot\n` — no nonce-derived diagnostic bytes in markers),
// while the parser stays tolerant of the TS form (accepting the optional
// `boot-<tag>` suffix). Diagnostic nonce bytes never authenticate QEMU
// identity; generation meaning is preserved.

use alloc::string::{String, ToString};
use alloc::format;

/// The create-time marker value (`registry.ts` `BOOT_NEVER`).
pub const BOOT_NEVER: &str = "never";

/// A parsed `boot-generation` marker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BootMarker {
    /// The file is missing (read failed). Fail-closed for reaping (refuse);
    /// on unclean-host detection it records reason `unknown` (CD-11).
    Missing,
    /// Literal `never`: the VM was created but never booted.
    Never,
    /// A boot was recorded: `<generation>:boot[<...>]`.
    ///
    /// `boot_tag` is the nonce-derived suffix of the TS writer form
    /// (`boot-<8 hex>`); `None` for the CD-09 nonce-free Rust form or any
    /// other tolerated variant (the parser stays tolerant — CD-09).
    Booted {
        generation: String,
        boot_tag: Option<String>,
    },
}

impl BootMarker {
    /// Parse marker file contents (the caller trims; `registry.ts` reads and
    /// `.trim()`s). Tolerant by contract: any non-`never` content counts as
    /// booted, matching reconcile's `marker !== BOOT_NEVER` check; the
    /// generation/tag split is best-effort diagnostics only.
    pub fn parse(text: &str) -> BootMarker {
        let t = text.trim();
        if t == BOOT_NEVER {
            return BootMarker::Never;
        }
        match t.find(':') {
            Some(i) => {
                let generation = t[..i].to_string();
                let rest = &t[i + 1..];
                let boot_tag = rest.strip_prefix("boot-").map(str::to_string);
                BootMarker::Booted { generation, boot_tag }
            }
            None => BootMarker::Booted {
                generation: t.to_string(),
                boot_tag: None,
            },
        }
    }

    /// `true` for the booted variant (any content other than `never`/missing).
    pub fn is_booted(&self) -> bool {
        matches!(self, BootMarker::Booted { .. })
    }

    /// `true` for the literal `never` marker.
    pub fn is_never(&self) -> bool {
        matches!(self, BootMarker::Never)
    }
}

/// Create-time marker contents (`registry.ts`: `` `${BOOT_NEVER}\n` ``).
pub fn format_create_marker() -> &'static str {
    "never\n"
}

/// Boot-time marker written by the **Rust** worker (CD-09: nonce-free form —
/// no nonce-derived bytes in the marker).
pub fn format_boot_marker_rust(generation: &str) -> String {
    format!("{generation}:boot\n")
}

/// Boot-time marker written by the **TS** worker
/// (`worker-main.ts:352`: `` `${meta.generation}:boot-${nonce.slice(0, 8)}\n` ``).
/// Kept so fixtures can prove the tolerant parser accepts the historical
/// form; the Rust writer never emits it.
pub fn format_boot_marker_ts(generation: &str, nonce_prefix8: &str) -> String {
    format!("{generation}:boot-{nonce_prefix8}\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn never_and_missing() {
        assert_eq!(BootMarker::parse("never\n"), BootMarker::Never);
        assert_eq!(BootMarker::parse("  never  "), BootMarker::Never);
        assert!(!BootMarker::parse("never").is_booted());
        // Missing is represented by the caller (read failure) — the parser
        // only ever sees file contents; anything non-never is booted.
        assert!(BootMarker::parse("whatever").is_booted());
    }

    #[test]
    fn ts_form_parses_with_tag() {
        let text = format_boot_marker_ts("gen-lx3k9-abc123", "deadbeef");
        let m = BootMarker::parse(&text);
        assert_eq!(
            m,
            BootMarker::Booted {
                generation: "gen-lx3k9-abc123".to_string(),
                boot_tag: Some("deadbeef".to_string()),
            }
        );
        assert!(m.is_booted());
    }

    #[test]
    fn rust_form_parses_nonce_free() {
        let text = format_boot_marker_rust("gen-lx3k9-abc123");
        let m = BootMarker::parse(&text);
        assert_eq!(
            m,
            BootMarker::Booted {
                generation: "gen-lx3k9-abc123".to_string(),
                boot_tag: None,
            }
        );
        assert!(m.is_booted());
        // CD-09 no-leak property: the Rust form contains no hex tag bytes.
        assert!(!text.contains("boot-"));
    }

    #[test]
    fn tolerant_variants() {
        // Older/other tolerated shapes still count as booted.
        assert!(BootMarker::parse("gen-1:boot-extra\n").is_booted());
        assert!(BootMarker::parse("gen-without-colon\n").is_booted());
        let m = BootMarker::parse("gen-x:boot-extra");
        assert_eq!(m, BootMarker::Booted {
            generation: "gen-x".to_string(),
            boot_tag: Some("extra".to_string()),
        });
    }

    #[test]
    fn create_marker_shape() {
        assert_eq!(format_create_marker(), "never\n");
        assert_eq!(BootMarker::parse(format_create_marker()), BootMarker::Never);
    }
}