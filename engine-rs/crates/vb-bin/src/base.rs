//! Base-image import: the byte-faithful port of the TS oracle's base layer
//! (`sandbox/src/core/registry.ts`: `computeBaseHash`, `verifyBaseImage`,
//! `Registry.importBase`). The pure digest/decision cores live in `vb-hash`
//! ([`vb_hash::base_digest`], [`vb_hash::verify_base_image_decision`]); this
//! module supplies the filesystem side with identical messages and ordering.
//!
//! Deviations from Node are limited to OS error *text* (a `std::fs` error
//! renders as e.g. `No such file or directory (os error 2)` where Node would
//! say `ENOENT: no such file or directory, open '<path>'`); the control flow,
//! the messages we construct ourselves, and the on-disk bytes are identical.

use std::path::{Path, PathBuf};

use vb_hash::base::{base_digest, verify_base_image_decision, ManifestProbe};
use vb_hash::{sha256_hex_streamed, Arch, BASE_FILES};

/// `BASE_MANIFEST_SCHEMA` (`registry.ts`).
pub const BASE_MANIFEST_SCHEMA: i64 = 1;

/// Result of [`import_base`] (oracle `importBase` return shape).
#[derive(Debug)]
pub struct BaseImport {
    pub hash: String,
    pub dir: PathBuf,
    pub already: bool,
}

/// The three staged source files for an arch (`baseFiles`):
/// `(source name in the images dir, content-addressed name)`.
pub fn base_files(arch: Arch) -> [(&'static str, &'static str); BASE_FILES.len()] {
    match arch {
        Arch::X86_64 => [
            ("root.qcow2", "root.qcow2"),
            ("vmlinuz.bin", "vmlinuz.bin"),
            ("initramfs.bin", "initramfs.bin"),
        ],
        Arch::Aarch64 => [
            ("root-arm64.qcow2", "root.qcow2"),
            ("vmlinuz-arm64.bin", "vmlinuz.bin"),
            ("initramfs-arm64.bin", "initramfs.bin"),
        ],
    }
}

/// `sha256File`: 1 MiB streamed reads (same chunking as the oracle).
pub fn sha256_file(path: &Path) -> std::io::Result<String> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut buf = vec![0u8; 1 << 20];
    let mut read_err: Option<std::io::Error> = None;
    let hex = {
        let chunks = std::iter::from_fn(|| loop {
            match file.read(&mut buf) {
                Ok(0) => return None,
                Ok(n) => return Some(buf[..n].to_vec()),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    read_err = Some(e);
                    return None;
                }
            }
        });
        sha256_hex_streamed(chunks)
    };
    match read_err {
        Some(e) => Err(e),
        None => Ok(hex),
    }
}

/// `computeBaseHash`: per-file digests (in `BASE_FILES` order) plus the
/// domain-separated hash. Errors carry the oracle's messages.
pub fn compute_base_hash(
    source_dir: &Path,
    arch: Arch,
) -> Result<(String, Vec<(String, String)>), String> {
    let mut files: Vec<(String, String)> = Vec::new();
    for (src, dst) in base_files(arch) {
        let src_path = source_dir.join(src);
        if !src_path.exists() {
            return Err(format!("base source missing: {}", src_path.display()));
        }
        let hex = sha256_file(&src_path).map_err(|e| format!("{}: {e}", src_path.display()))?;
        files.push((dst.to_string(), hex));
    }
    let entries: Vec<(&str, &str)> = files
        .iter()
        .map(|(dst, hex)| (dst.as_str(), hex.as_str()))
        .collect();
    let hash = base_digest(arch, &entries).map_err(|e| e.to_string())?;
    Ok((hash, files))
}

/// `verifyBaseImage`: shape gate + `root.qcow2` existence + manifest
/// self-attestation, via the pure `vb-hash` decision. `Ok(())` = attested;
/// `Err(reason)` is the exact oracle reason string.
pub fn verify_base_image(bases_dir: &Path, hash: &str) -> Result<(), String> {
    let dir = bases_dir.join(hash);
    let dir_str = dir.display().to_string();
    verify_base_image_decision(
        hash,
        &dir_str,
        dir.join("root.qcow2").exists(),
        manifest_probe(&dir),
    )
}

/// Read `<dir>/base-manifest.json` into the decision's manifest input.
/// A present document whose `hash` member is missing or not a string maps to
/// the empty string: TS compares `manifest.hash !== hash`, and `undefined`
/// never equals a shape-valid hex, so the decision is identical.
fn manifest_probe(dir: &Path) -> ManifestProbe {
    let path = dir.join("base-manifest.json");
    match std::fs::read_to_string(&path) {
        Ok(text) => match vb_hash::parse(&text) {
            Ok(value) => match value.get("hash") {
                Some(vb_hash::Value::Str(s)) => ManifestProbe::Present(s.to_utf8_lossy()),
                _ => ManifestProbe::Present(String::new()),
            },
            Err(err) => ManifestProbe::Unreadable {
                detail: err.to_string(),
            },
        },
        Err(err) => ManifestProbe::Unreadable {
            detail: err.to_string(),
        },
    }
}

/// `Registry.importBase` (idempotent, atomic copy-to-temp + rename).
/// `version` is the fallback manifest version (the CLI passes `"0.0.0"`).
pub fn import_base(
    bases_dir: &Path,
    source_dir: &Path,
    arch: Arch,
    version: &str,
) -> Result<BaseImport, String> {
    let (hash, files) = compute_base_hash(source_dir, arch)?;
    let dir = bases_dir.join(&hash);
    if dir.exists() {
        if let Err(reason) = verify_base_image(bases_dir, &hash) {
            return Err(format!("base {hash} exists but is inconsistent: {reason}"));
        }
        return Ok(BaseImport {
            hash,
            dir,
            already: true,
        });
    }
    mkdir_0700(bases_dir).map_err(|e| format!("{}: {e}", bases_dir.display()))?;
    let tmp = PathBuf::from(format!("{}.tmp-{}", dir.display(), std::process::id()));
    remove_dir_all_force(&tmp);
    std::fs::create_dir(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
    // The oracle's try/catch: any failure below reaps the tmp dir.
    let staged = (|| -> Result<(), String> {
        let manifest_text = import_into(tmp.as_path(), source_dir, arch, &hash, &files, version)?;
        let manifest_path = tmp.join("base-manifest.json");
        std::fs::write(&manifest_path, &manifest_text)
            .map_err(|e| format!("{}: {e}", manifest_path.display()))?;
        std::fs::rename(&tmp, &dir).map_err(|e| format!("{}: {e}", tmp.display()))
    })();
    if let Err(err) = staged {
        remove_dir_all_force(&tmp);
        return Err(err);
    }
    Ok(BaseImport {
        hash,
        dir,
        already: false,
    })
}

/// Copy + chmod the three files and build the manifest text (the oracle's
/// `try` body up to the write). The manifest spread keeps the shipped
/// document's member order and upserts the computed fields — a shipped
/// manifest therefore yields `[schemaVersion, version, arch, files, hash]`
/// with NO `importedAt`; the no-manifest branch yields
/// `[schemaVersion, version, arch, hash, files, importedAt]`.
fn import_into(
    tmp: &Path,
    source_dir: &Path,
    arch: Arch,
    hash: &str,
    files: &[(String, String)],
    version: &str,
) -> Result<String, String> {
    for (src, dst) in base_files(arch) {
        let from = source_dir.join(src);
        std::fs::copy(&from, tmp.join(dst)).map_err(|e| format!("{}: {e}", from.display()))?;
        set_read_only(&tmp.join(dst)).map_err(|e| format!("{}: {e}", tmp.display()))?;
    }
    // build-guest.sh may ship its own manifest (item 29); its digest fields
    // must agree with what we computed over the actual bytes. A per-arch
    // manifest wins over the suffix-free fallback (hand-assembled dirs).
    let candidates: Vec<PathBuf> = if arch == Arch::Aarch64 {
        vec![
            source_dir.join("base-manifest-arm64.json"),
            source_dir.join("base-manifest.json"),
        ]
    } else {
        vec![source_dir.join("base-manifest.json")]
    };
    let src_manifest = candidates.into_iter().find(|p| p.exists());
    let files_value = vb_model::json::Value::Obj(
        files
            .iter()
            .map(|(dst, hex)| (dst.clone(), vb_model::json::Value::Str(hex.clone())))
            .collect(),
    );
    if let Some(path) = src_manifest {
        let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let parsed = vb_model::json::parse(&text).map_err(|e| format!("{}: {e:?}", path.display()))?;
        if let Some(shipped_files) = parsed.get("files") {
            for (dst, hex) in files {
                let shipped = shipped_files.get(dst).and_then(|v| v.as_str());
                if shipped != Some(hex.as_str()) {
                    return Err(format!("base-manifest.json digest mismatch for {dst}"));
                }
            }
        }
        // `{ ...parsed, schemaVersion, arch, hash, files, version }`: keep the
        // parsed member order, overwrite in place, append missing keys in the
        // literal's order.
        let mut members: Vec<(String, vb_model::json::Value)> = match parsed {
            vb_model::json::Value::Obj(fields) => fields,
            _ => Vec::new(),
        };
        let parsed_version = members
            .iter()
            .find(|(k, _)| k == "version")
            .and_then(|(_, v)| v.as_str())
            .map(str::to_string);
        upsert(&mut members, "schemaVersion", vb_model::json::Value::Number(BASE_MANIFEST_SCHEMA as f64));
        upsert(
            &mut members,
            "arch",
            vb_model::json::Value::Str(arch.domain_name().to_string()),
        );
        upsert(
            &mut members,
            "hash",
            vb_model::json::Value::Str(hash.to_string()),
        );
        upsert(&mut members, "files", files_value);
        upsert(
            &mut members,
            "version",
            vb_model::json::Value::Str(parsed_version.unwrap_or_else(|| version.to_string())),
        );
        Ok(crate::jsonfmt::stringify_pretty_nl(&vb_model::json::Value::Obj(
            members,
        )))
    } else {
        let manifest = vb_model::json::Value::Obj(vec![
            (
                "schemaVersion".to_string(),
                vb_model::json::Value::Number(BASE_MANIFEST_SCHEMA as f64),
            ),
            (
                "version".to_string(),
                vb_model::json::Value::Str(version.to_string()),
            ),
            (
                "arch".to_string(),
                vb_model::json::Value::Str(arch.domain_name().to_string()),
            ),
            ("hash".to_string(), vb_model::json::Value::Str(hash.to_string())),
            ("files".to_string(), files_value),
            (
                "importedAt".to_string(),
                vb_model::json::Value::Str(crate::create::now_iso8601()),
            ),
        ]);
        Ok(crate::jsonfmt::stringify_pretty_nl(&manifest))
    }
}

fn upsert(members: &mut Vec<(String, vb_model::json::Value)>, key: &str, value: vb_model::json::Value) {
    if let Some(slot) = members.iter_mut().find(|(k, _)| k == key) {
        slot.1 = value;
    } else {
        members.push((key.to_string(), value));
    }
}

/// `mkdirSync(dir, { recursive: true, mode: 0o700 })` (the mode applies to
/// dirs this call creates; existing dirs keep theirs, as in Node).
pub fn mkdir_0700(path: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

/// `fs.chmodSync(path, 0o444)` — bases are read-only. On unix the exact mode;
/// elsewhere the portable std read-only bit (Node's chmod on Windows only
/// flips that bit anyway).
fn set_read_only(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o444))
    }
    #[cfg(not(unix))]
    {
        let mut perms = std::fs::metadata(path)?.permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(path, perms)
    }
}

/// `fs.rmSync(tmp, { recursive: true, force: true })`.
fn remove_dir_all_force(path: &Path) {
    match std::fs::remove_dir_all(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => {
            // A file (not a dir) at the path — remove it like rmSync would.
            let _ = std::fs::remove_file(path);
        }
    }
}
