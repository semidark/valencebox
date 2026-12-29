//! §2 config load + boot refusal gates (oracle `worker-main.ts:318-416`).
//!
//! Order: meta.json (schema/id) → HostConfig → base-hash refusal (item 22)
//! → boot-generation marker → arbitration (caller: needs qemu-img). Any
//! failure here is a config-error death: recorded to `state/last-exit`
//! (oracle `recordConfigError`) before exit 1.

use std::path::Path;

use vb_hash::base::{
    upgrade_hint_text, verify_base_image_decision, Arch, HintSide, ManifestProbe,
};
use vb_model::dto::last_exit::{format_last_exit, LastExit};
use vb_model::json::Value;
use vb_registry::meta::{parse_meta, VmMeta};

/// Gate failures; the string is the exact oracle-shaped message (worker logs
/// `config error: <msg>` and records it as `failed/config-error`).
#[derive(Debug)]
pub struct GateError(pub String);

impl std::fmt::Display for GateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Load and validate `meta.json` for `vm_id` (schemaVersion is enforced by
/// `parse_meta`; the id equality check is the worker's own guard).
pub fn load_meta(vm_dir: &Path, vm_id: &str) -> Result<VmMeta, GateError> {
    let text = std::fs::read_to_string(vm_dir.join("meta.json"))
        .map_err(|e| GateError(format!("meta.json: {e}")))?;
    let meta = parse_meta(&text).map_err(|e| GateError(format!("{e:?}")))?;
    if meta.id != vm_id {
        return Err(GateError(format!(
            "meta.json id '{}' != vm id '{vm_id}'",
            meta.id
        )));
    }
    Ok(meta)
}

/// Read the `hash` (+ optional `version`) field of a `base-manifest*.json`.
/// The per-arch name `build-guest.sh` stages (`base-manifest-arm64.json`
/// for aarch64 guests) wins; the suffix-free `base-manifest.json` stays as
/// fallback for hand-assembled dirs (same precedence as the CLI's
/// `read_base_manifest`).
fn read_manifest(dir: &Path, arch: Arch) -> Option<(String, Option<String>)> {
    let mut text = None;
    for name in [arch.manifest_name(), "base-manifest.json"] {
        if let Ok(t) = std::fs::read_to_string(dir.join(name)) {
            text = Some(t);
            break;
        }
    }
    let text = text?;
    let value = vb_model::json::parse(&text).ok()?;
    let hash = value.get("hash")?.as_str()?.to_string();
    let version = value.get("version").and_then(|v| v.as_str()).map(String::from);
    Some((hash, version))
}

/// Base-image refusal gate (design item 22): `verifyBaseImage` on the
/// registered base plus the `baseUpgradeHint` comparison against the current
/// images dir. `arch` selects the per-arch images manifest name. Returns
/// `Ok(warning)` when the gates fail but `allow_override` is set (the worker
/// logs the warning and proceeds), `Err(message)` when the boot must be
/// refused.
pub fn base_gate(
    bases_dir: &Path,
    images_dir: &Path,
    base_hash: &str,
    allow_override: bool,
    arch: Arch,
) -> Result<Option<String>, GateError> {
    let dir = bases_dir.join(base_hash);
    let root_exists = dir.join("root.qcow2").exists();
    let manifest = match read_manifest(&dir, arch) {
        Some((h, _)) => ManifestProbe::Present(h),
        None => ManifestProbe::Unreadable {
            detail: "base-manifest.json missing or unreadable".into(),
        },
    };
    let verify = verify_base_image_decision(base_hash, &dir.display().to_string(), root_exists, manifest);

    // baseUpgradeHint: current images manifest hash vs the registered base.
    let upgrade: Option<String> = (|| {
        let (cur_hash, cur_version) = read_manifest(images_dir, arch)?;
        if cur_hash == base_hash {
            return None;
        }
        let (prev_hash, prev_version) = match read_manifest(&dir, arch) {
            Some(pair) => pair,
            None => (base_hash.to_string(), None),
        };
        Some(upgrade_hint_text(
            &HintSide {
                version: prev_version,
                hash: prev_hash,
            },
            &HintSide {
                version: cur_version,
                hash: cur_hash,
            },
        ))
    })();

    match (verify, upgrade) {
        (Ok(()), None) => Ok(None),
        (Err(reason), None) => refuse(allow_override, format!("base image check failed: {reason}")),
        (Ok(()), Some(hint)) => refuse(
            allow_override,
            format!("base image check failed: base upgrade available ({hint})"),
        ),
        (Err(reason), Some(hint)) => refuse(
            allow_override,
            format!("base image check failed: {reason} (override: --allow-base-mismatch) upgrade {hint}"),
        ),
    }
}

fn refuse(allow_override: bool, msg: String) -> Result<Option<String>, GateError> {
    if allow_override {
        Ok(Some(format!(
            "WARNING: base image mismatch ({msg}) — proceeding per --allow-base-mismatch"
        )))
    } else {
        Err(GateError(format!("{msg} (override: --allow-base-mismatch)")))
    }
}

/// Boot-generation marker (`start` writes it; reconcile's "marker booted, no
/// recorded exit" ⇒ host-shutdown). Value: `<generation>:boot-<nonce8>`.
pub fn write_boot_generation(vm_dir: &Path, generation: &str, nonce: &str) -> Result<(), GateError> {
    let marker = format!("{generation}:boot-{}\n", &nonce[..8.min(nonce.len())]);
    std::fs::write(vm_dir.join("boot-generation"), marker).map_err(|e| GateError(e.to_string()))
}

/// `recordConfigError`: a config-error death before the VM instance exists
/// still records an honest last-exit so reconcile derives the right state.
/// Byte-faithful to the oracle: `{kind, failure, at, error(≤500)}` written
/// via tmp+rename, best-effort (reconcile derives from process truth anyway).
pub fn record_config_error(vm_dir: &Path, msg: &str, at: &str) -> Result<(), GateError> {
    let state_dir = vm_dir.join("state");
    std::fs::create_dir_all(&state_dir).map_err(|e| GateError(e.to_string()))?;
    let file = state_dir.join("last-exit");
    let tmp = format!("{}.tmp-{}", file.display(), std::process::id());
    // JSON.stringify key order of the oracle literal: kind, failure, at, error.
    let truncated: String = msg.chars().take(500).collect();
    let body = format!(
        "{{\"kind\":\"failed\",\"failure\":\"config-error\",\"at\":\"{}\",\"error\":\"{}\"}}\n",
        at,
        vb_model::json::json_escape(&truncated)
    );
    std::fs::write(&tmp, body).map_err(|e| GateError(e.to_string()))?;
    std::fs::rename(&tmp, &file).map_err(|e| GateError(e.to_string()))
}

/// Parse a HostConfig JSON document (the client wrote it to
/// `--host-config`; vb-config validated it at resolution time — the worker
/// re-parses fail-closed and hands the value to the service assembly).
pub fn load_host_config(path: &Path) -> Result<Value, GateError> {
    let text = std::fs::read_to_string(path).map_err(|e| GateError(format!("host-config: {e}")))?;
    vb_model::json::parse(&text).map_err(|e| GateError(format!("host-config: {e:?}")))
}

/// `writeLastExit`: persist a derived last-exit record via tmp+rename
/// (byte-faithful to the oracle: `formatLastExit(record) + "\n"`, best
/// effort — reconcile derives from process truth anyway).
pub fn write_last_exit(vm_dir: &Path, record: &LastExit) -> Result<(), GateError> {
    let state_dir = vm_dir.join("state");
    std::fs::create_dir_all(&state_dir).map_err(|e| GateError(e.to_string()))?;
    let file = state_dir.join("last-exit");
    let tmp = format!("{}.tmp-{}", file.display(), std::process::id());
    std::fs::write(&tmp, format!("{}\n", format_last_exit(record)))
        .map_err(|e| GateError(e.to_string()))?;
    std::fs::rename(&tmp, &file).map_err(|e| GateError(e.to_string()))
}
