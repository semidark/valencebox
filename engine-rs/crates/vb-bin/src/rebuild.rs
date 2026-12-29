//! `vb rebuild` materialization — the file half of the oracle's
//! `Registry.rebuild` (`sandbox/src/core/registry.ts:681-768`). The gates
//! around it (running refusal, confirmation, M6-R1 stop/uncertainty
//! handling) live in `cli.rs`; the pure meta decision in
//! `vb_registry::rebuild_meta`. This module owns:
//!
//! - current-base adoption: `import_base` over the live images dir, falling
//!   back to the registered base when the current images cannot be resolved
//!   (oracle `registry.ts:695-706`), then the full `verifyBaseImage`
//!   attestation (`cannot rebuild: <reason>`);
//! - regeneration: new boot generation, fresh NoCloud seed (regenerated with
//!   the default cloud-config — custom create-time user-data is not
//!   persisted, oracle `registry.ts:723-726`), `never` boot marker, and the
//!   next meta;
//! - atomic replace: everything is built in a sibling `.tmp-<id>-<pid>` dir
//!   and renamed file-by-file onto the old VM tree in the oracle's order
//!   (`overlay.qcow2`, `workspace.qcow2`, `seed.img`, `boot-generation`,
//!   `meta.json` — meta LAST, so a crash mid-rebuild leaves old meta +
//!   partially replaced disks, i.e. a state rebuild can recover from);
//! - the fresh-instance tail: last-exit `stopped(user-stop)` (written
//!   atomically through the store) and stale `worker.sock`/`worker.pid`
//!   cleanup in the runtime dir.

use std::path::Path;

use vb_model::domain::StopReason;
use vb_qemu_img::QemuImg;
use vb_registry::meta::VmMeta;
use vb_registry::state::{format_last_exit, LastExit};
use vb_registry::RegistryStore;

use crate::base::import_base;
use crate::create::{self, BOOT_NEVER};

/// What [`rebuild_vm`] needs, resolved by the CLI verb (paths, the staged
/// `qemu-img`, the current validated meta, and the registry store for the
/// atomic last-exit write).
pub struct RebuildSpec<'a> {
    pub id: &'a str,
    /// `<state>/vms` — the tmp dir lives here as a sibling of the VM dir
    /// (same `.tmp-<id>-<pid>` convention as create).
    pub vms_dir: &'a Path,
    /// `<state>/vms/<id>` — the files are renamed onto this dir.
    pub vm_dir: &'a Path,
    /// `<state>/bases` — the content-addressed base store.
    pub bases_dir: &'a Path,
    /// The live images dir (`<images root>`); the CURRENT base for this
    /// arch is re-imported from here (base-upgrade adoption).
    pub images_dir: &'a Path,
    /// `<runtime>/<id>` — stale `worker.sock`/`worker.pid` live here.
    pub runtime_dir: &'a Path,
    /// The staged `qemu-img` binary (resolved by the caller, never `$PATH`).
    pub qemu_img: &'a Path,
    /// The current meta (pre-rebuild) — identity fields carry over.
    pub meta: &'a VmMeta,
}

/// Rebuild a VM's guest-side stores against the current base image.
/// `Ok(meta)` is the NEXT meta (new generation + adopted base hash), already
/// published as the committed `meta.json`. Refusals are `Err` display
/// strings carrying the oracle's messages (`cannot rebuild: …`).
pub fn rebuild_vm(spec: &RebuildSpec<'_>, store: &dyn RegistryStore) -> Result<VmMeta, String> {
    // Design CUJ 4 (oracle `registry.ts:690-706`): rebuild re-materializes
    // over the CURRENT images base for this arch (importing it when needed),
    // so a shipped base upgrade is adopted. Fall back to the registered base
    // only when the current images cannot be resolved (source missing for
    // this arch) — the oracle logs, then keeps going.
    let arch = match spec.meta.guest {
        vb_registry::GuestArch::X86_64 => vb_hash::Arch::X86_64,
        vb_registry::GuestArch::Aarch64 => vb_hash::Arch::Aarch64,
    };
    let target_base_hash = match import_base(spec.bases_dir, spec.images_dir, arch, "0.0.0") {
        Ok(imp) => imp.hash,
        Err(_) => spec.meta.base_hash.clone(),
    };
    // Full attestation before anything is destroyed (`cannot rebuild: …`).
    // R2-M12: the old call (`verify_base_image`) only gated `root.qcow2`
    // + manifest — a base missing kernel/initramfs passed and the rebuild
    // destroyed the VM's disks against a broken base. Use the store's
    // H-30 gate (every staged file present, regular and readable, plus
    // manifest self-attestation), the same check `vb start` applies.
    store
        .base_image_ok(&target_base_hash)
        .map_err(|reason| format!("cannot rebuild: {reason}"))?;

    let generation = create::new_generation();
    // The meta decision (pure): spread with the new generation + adopted
    // base — `vb-registry` owns it, this module only publishes the file.
    let next = vb_registry::rebuild_meta(spec.meta, &target_base_hash, &generation)
        .map_err(|e| e.to_string())?;

    // Build replacements in tmp, then rename file-by-file onto the old ones
    // (oracle `registry.ts:712-740`); meta.json is the LAST rename, so a
    // crash mid-rebuild leaves the old meta identifying the old disks.
    let id = spec.id;
    let tmp = spec.vms_dir.join(format!(".tmp-{id}-{}", std::process::id()));
    create::remove_dir_all_force(&tmp);
    create::mkdir_0700_plain(&tmp).map_err(|e| format!("{tmp:?}: {e}"))?;
    let result = publish(spec, &target_base_hash, &next, &tmp);
    if let Err(err) = &result {
        create::remove_dir_all_force(&tmp);
        return Err(err.clone());
    }
    create::remove_dir_all_force(&tmp);

    // Fresh instance (oracle `registry.ts:741-748`): the previous instance's
    // exit hint no longer applies — the closest honest value is a
    // user-initiated stop of the old instance. Written atomically through
    // the store (`writeFileAtomic`).
    store
        .write_last_exit(
            id,
            &format_last_exit(&LastExit::Stopped {
                reason: StopReason::UserStop,
                at: create::now_iso8601(),
            }),
        )
        .map_err(|e| e.to_string())?;

    // Cleared runtime dir (oracle `registry.ts:749-760`): the worker is dead
    // here (the CLI stopped it or it was already terminal); remove any stale
    // lock files. Best-effort, like the oracle's unlink-in-catch.
    for name in ["worker.sock", "worker.pid"] {
        let _ = std::fs::remove_file(spec.runtime_dir.join(name));
    }
    Ok(next)
}

fn publish(
    spec: &RebuildSpec<'_>,
    target_base_hash: &str,
    next: &VmMeta,
    tmp: &Path,
) -> Result<(), String> {
    // Relative backing path computed against the FINAL location, exactly
    // like create (qemu-img resolves it relative to the overlay's dir).
    let backing = create::relative_posix(
        spec.vm_dir,
        &spec.bases_dir.join(target_base_hash).join("root.qcow2"),
    );
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("tokio: {e}"))?;
    let img = QemuImg::new(spec.qemu_img);
    rt.block_on(img.create_overlay(tmp.join("overlay.qcow2"), Path::new(&backing)))
        .map_err(|e| e.to_string())?;
    rt.block_on(img.create_workspace(tmp.join("workspace.qcow2"), next.workspace_mb as u64))
        .map_err(|e| e.to_string())?;

    // Regenerated seed: new instance-id (generation) re-runs provisioning.
    // Custom create-time user-data is not persisted separately; the
    // regenerated seed carries the default cloud-config (design layout).
    let seed = crate::seed::build_seed_image(
        "CIDATA",
        &crate::seed::default_seed_files(spec.id, &next.generation, None, None),
        create::random_serial(),
    )?;
    create::write_seed_0600(&tmp.join("seed.img"), &seed)?;
    std::fs::write(tmp.join("boot-generation"), format!("{BOOT_NEVER}\n"))
        .map_err(|e| format!("{}: {e}", tmp.join("boot-generation").display()))?;
    std::fs::write(tmp.join("meta.json"), create::meta_text(next))
        .map_err(|e| format!("{}: {e}", tmp.join("meta.json").display()))?;

    for name in [
        "overlay.qcow2",
        "workspace.qcow2",
        "seed.img",
        "boot-generation",
        "meta.json",
    ] {
        let from = tmp.join(name);
        std::fs::rename(&from, spec.vm_dir.join(name))
            .map_err(|e| format!("{}: {e}", from.display()))?;
    }
    Ok(())
}
