//! Base-image hash boundary: `registry.ts:47-93` (`archSuffix`, `baseFiles`,
//! `computeBaseHash`) plus the pure pieces of the manifest-shortcut (B) and
//! cheap-verification (C) paths (`docs/rewrite/hash-boundary.md` §5).
//!
//! Per §6 the crate is pure: it assembles the domain-separated digest from
//! per-file SHA-256 hex strings in the fixed `root.qcow2, vmlinuz.bin,
//! initramfs.bin` order. Reading file bytes (including multi-GB streaming)
//! belongs to the engine/worker I/O layer, which feeds the helper functions
//! here.

use crate::hash::sha256_hex;

/// Fixed normalized destination set + emission order (`baseFiles`,
/// `registry.ts:52-59`).
pub const BASE_FILES: [&str; 3] = ["root.qcow2", "vmlinuz.bin", "initramfs.bin"];

/// Domain prefix of the base digest (`registry.ts:84`).
pub const BASE_DOMAIN_PREFIX: &str = "valencebox-base-v1\n";

/// Guest architectures the base-hash boundary knows about (`GuestArch`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Arch {
    X86_64,
    Aarch64,
}

impl Arch {
    /// The `<arch>` token used verbatim in the domain prefix.
    pub fn domain_name(self) -> &'static str {
        match self {
            Arch::X86_64 => "x86_64",
            Arch::Aarch64 => "aarch64",
        }
    }

    /// Image-file suffix in the images dir (`archSuffix`, `registry.ts:47-49`);
    /// `-arm64` for aarch64, otherwise empty.
    pub fn source_suffix(self) -> &'static str {
        match self {
            Arch::X86_64 => "",
            Arch::Aarch64 => "-arm64",
        }
    }

    /// Source filename for a normalized dst (e.g. `root.qcow2` →
    /// `root-arm64.qcow2` on aarch64). The suffix is inserted before the file
    /// extension.
    pub fn source_name(self, dst: &str) -> String {
        match dst.rfind('.') {
            Some(idx) => {
                let (stem, ext) = dst.split_at(idx);
                format!("{}{}{}", stem, self.source_suffix(), ext)
            }
            None => format!("{}{}", dst, self.source_suffix()),
        }
    }

    /// Per-arch `base-manifest` file name in the images dir: `build-guest.sh`
    /// stages `base-manifest-arm64.json` for arm64 and the suffix-free name
    /// for amd64. Readers keep the suffix-free `base-manifest.json` as a
    /// fallback for hand-assembled dirs (same precedence as `import_into`).
    pub fn manifest_name(self) -> &'static str {
        match self {
            Arch::X86_64 => "base-manifest.json",
            Arch::Aarch64 => "base-manifest-arm64.json",
        }
    }

    /// Parse from the TS `GuestArch` spellings.
    pub fn parse(s: &str) -> Option<Arch> {
        match s {
            "x86_64" => Some(Arch::X86_64),
            "aarch64" => Some(Arch::Aarch64),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HashError {
    pub message: String,
}

impl std::fmt::Display for HashError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for HashError {}

/// `computeBaseHash` digest body (the pure part of `registry.ts:81-93`):
///
/// ```text
/// sha256("valencebox-base-v1\n" + arch + "\n" +
///        "root.qcow2\n"      + rootSha256 + "\n" +
///        "vmlinuz.bin\n"     + vmlinuzSha256 + "\n" +
///        "initramfs.bin\n"   + initramfsSha256 + "\n")
/// ```
///
/// `entries` must contain the three dst→file-SHA-256 pairs in the fixed
/// `BASE_FILES` order; anything else is a `HashError`. Returns the full
/// 64-hex digest.
pub fn base_digest(arch: Arch, entries: &[(&str, &str)]) -> Result<String, HashError> {
    if entries.len() != BASE_FILES.len() {
        return Err(HashError {
            message: format!(
                "base digest requires exactly {} file entries, got {}",
                BASE_FILES.len(),
                entries.len()
            ),
        });
    }
    let mut hasher_message = String::new();
    hasher_message.push_str(BASE_DOMAIN_PREFIX);
    hasher_message.push_str(arch.domain_name());
    hasher_message.push('\n');
    for (i, (dst, hex)) in entries.iter().enumerate() {
        if *dst != BASE_FILES[i] {
            return Err(HashError {
                message: format!(
                    "base digest entry {} must be {}, got {}",
                    i, BASE_FILES[i], dst
                ),
            });
        }
        if !is_sha256_hex(hex) {
            return Err(HashError {
                message: format!("file hash for {} is not sha256 hex", dst),
            });
        }
        hasher_message.push_str(dst);
        hasher_message.push('\n');
        hasher_message.push_str(hex);
        hasher_message.push('\n');
    }
    Ok(sha256_hex(hasher_message.as_bytes()))
}

/// `^[0-9a-f]{64}$` — the shape gate in `verifyBaseImage` (`registry.ts:158`).
pub fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

// ---------------------------------------------------------------------------
// B path — `baseUpgradeHint` pure helpers (`registry.ts:118-145`)
// ---------------------------------------------------------------------------

/// One side of the upgrade hint (`<prev.version ?? hash12> → <cur.version ?? hash12>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HintSide {
    pub version: Option<String>,
    pub hash: String,
}

impl HintSide {
    fn label(&self) -> String {
        match &self.version {
            Some(v) => v.clone(),
            None => self.hash[..12.min(self.hash.len())].to_string(),
        }
    }
}

/// Render control reached the full-rehash compare and the hashes differ:
/// `registry.ts:144` `\`${prev?.version ?? baseHash.slice(0, 12)} → ${cur?.version ?? curHash.slice(0, 12)}\``.
pub fn upgrade_hint_text(prev: &HintSide, cur: &HintSide) -> String {
    format!("{} → {}", prev.label(), cur.label())
}

/// The order-sensitive string compare `JSON.stringify(prev.files) ===
/// JSON.stringify(cur.files)` (`registry.ts:131-134`).
///
/// `files` is an ordered list of (dst, sha256hex) pairs **in the order read
/// from the manifest document** — JSON.stringify preserves that order (none of
/// the dsts are integer-index keys, so no index hoisting applies). Reordered
/// maps must NOT compare equal, or the shortcut would wrongly report
/// "no change" instead of degrading to the full rehash.
pub fn files_maps_stringify_equal(a: &[(String, String)], b: &[(String, String)]) -> bool {
    files_map_string(a) == files_map_string(b)
}

/// Compact `JSON.stringify(files)` bytes for an ordered map.
pub fn files_map_string(files: &[(String, String)]) -> String {
    let mut out = String::new();
    out.push('{');
    for (i, (k, v)) in files.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push('"');
        out.push_str(k);
        out.push('"');
        out.push(':');
        out.push('"');
        out.push_str(v);
        out.push('"');
    }
    out.push('}');
    out
}

// ---------------------------------------------------------------------------
// C path — `verifyBaseImage` pure decision (`registry.ts:157-172`)
// ---------------------------------------------------------------------------

/// What the I/O layer learned about a candidate base dir's manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManifestProbe {
    /// `base-manifest.json` read and parsed; JSON string of the `hash` field.
    Present(String),
    /// Read or parse failed (`verifyBaseImage`'s catch-all).
    Unreadable {
        /// The V8/Node parse error text carried into the reason string.
        detail: String,
    },
}

/// Pure `verifyBaseImage`: shape gate + `root.qcow2` existence + manifest
/// self-attestation. `dir` is the content-addressed dir path (used verbatim
/// in reason strings, matching `registry.ts:158-170`). Returns `Ok(())` when
/// attested, else the exact reason string the TS oracle emits.
///
/// Deliberately does **not** rehash file contents (`registry.ts` §5.3): the
/// manifest's `hash` is self-attested.
pub fn verify_base_image_decision(
    hash: &str,
    dir: &str,
    root_qcow2_exists: bool,
    manifest: ManifestProbe,
) -> Result<(), String> {
    if !is_sha256_hex(hash) {
        return Err(format!("base hash '{}' is not sha256 hex", hash));
    }
    if !root_qcow2_exists {
        return Err(format!("base image {}/root.qcow2 missing", dir));
    }
    match manifest {
        ManifestProbe::Present(manifest_hash) => {
            if manifest_hash != hash {
                return Err(format!("base manifest hash mismatch in {}", dir));
            }
            Ok(())
        }
        ManifestProbe::Unreadable { detail } => {
            Err(format!("base manifest unreadable in {}: {}", dir, detail))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILES: [(&str, &str); 3] = [
        (
            "root.qcow2",
            "b69df2f68d0369cadbc5367bc2493c7f23a73707f06a115da38bd8332a45818a",
        ),
        (
            "vmlinuz.bin",
            "ea4af1b71bf427735b1b1c1c7854b866912e09ffbda5f23c813619e3218a2360",
        ),
        (
            "initramfs.bin",
            "7d27da4e496231a0b244d864ba049cd51bb6566c5032865c59d6898236903055",
        ),
    ];

    #[test]
    fn b1_arch_domain_differs() {
        assert_eq!(
            base_digest(Arch::X86_64, &FILES).unwrap(),
            "73f88ba9e4c8ad72fe5e6b2a789ef571267973c6c709432be5c78137a5a4dfd1"
        );
        assert_eq!(
            base_digest(Arch::Aarch64, &FILES).unwrap(),
            "1213f233b300a19b7f3233bd79f720bf9d0fe57a1d060f5e4d0edd24aae3e14c"
        );
    }

    #[test]
    fn source_names_have_suffix_only_for_aarch64() {
        assert_eq!(Arch::X86_64.source_name("root.qcow2"), "root.qcow2");
        assert_eq!(Arch::Aarch64.source_name("root.qcow2"), "root-arm64.qcow2");
        assert_eq!(
            Arch::Aarch64.source_name("vmlinuz.bin"),
            "vmlinuz-arm64.bin"
        );
        assert_eq!(
            Arch::Aarch64.source_name("initramfs.bin"),
            "initramfs-arm64.bin"
        );
    }

    #[test]
    fn wrong_order_or_shape_rejected() {
        let swapped = [FILES[1], FILES[0], FILES[2]];
        assert!(base_digest(Arch::X86_64, &swapped).is_err());
        let bad_hex = [("root.qcow2", "xyz"), FILES[1], FILES[2]];
        assert!(base_digest(Arch::X86_64, &bad_hex).is_err());
        assert!(base_digest(Arch::X86_64, &FILES[..2]).is_err());
    }

    #[test]
    fn map_equality_is_order_sensitive() {
        let a = vec![
            ("root.qcow2".to_string(), FILES[0].1.to_string()),
            ("vmlinuz.bin".to_string(), FILES[1].1.to_string()),
        ];
        let b = vec![
            ("vmlinuz.bin".to_string(), FILES[1].1.to_string()),
            ("root.qcow2".to_string(), FILES[0].1.to_string()),
        ];
        assert!(!files_maps_stringify_equal(&a, &b));
        assert_eq!(
            files_map_string(&a),
            r#"{"root.qcow2":"b69df2f68d0369cadbc5367bc2493c7f23a73707f06a115da38bd8332a45818a","vmlinuz.bin":"ea4af1b71bf427735b1b1c1c7854b866912e09ffbda5f23c813619e3218a2360"}"#
        );
    }

    #[test]
    fn verify_reason_strings_match_ts() {
        let dir = "/x/bases/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        assert_eq!(
            verify_base_image_decision("xyz", dir, true, ManifestProbe::Present("h".into())),
            Err("base hash 'xyz' is not sha256 hex".to_string())
        );
        let h = "a".repeat(64);
        assert_eq!(
            verify_base_image_decision(&h, dir, false, ManifestProbe::Present(h.clone())),
            Err(format!("base image {}/root.qcow2 missing", dir))
        );
        assert_eq!(
            verify_base_image_decision(&h, dir, true, ManifestProbe::Present("b".repeat(64))),
            Err(format!("base manifest hash mismatch in {}", dir))
        );
        assert_eq!(
            verify_base_image_decision(
                &h,
                dir,
                true,
                ManifestProbe::Unreadable {
                    detail: "boom".into()
                }
            ),
            Err(format!("base manifest unreadable in {}: boom", dir))
        );
        assert_eq!(
            verify_base_image_decision(&h, dir, true, ManifestProbe::Present(h.clone())),
            Ok(())
        );
    }

    #[test]
    fn upgrade_hint_labels() {
        let prev = HintSide {
            version: Some("1.0.0".into()),
            hash: "a".repeat(64),
        };
        let cur = HintSide {
            version: Some("2.0.0".into()),
            hash: "b".repeat(64),
        };
        assert_eq!(upgrade_hint_text(&prev, &cur), "1.0.0 → 2.0.0");
        let fallback = HintSide {
            version: None,
            hash: "c".repeat(64),
        };
        assert_eq!(
            upgrade_hint_text(&fallback, &fallback),
            "cccccccccccc → cccccccccccc"
        );
    }
}
