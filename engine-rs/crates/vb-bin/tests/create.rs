//! `vb create` coverage: byte-exact goldens captured from the frozen TS
//! oracle (committed under `tests/fixtures/`) plus end-to-end `run()` tests
//! that materialize a real VM tree against a synthetic base image and the
//! staged `qemu-img` (skipped when the staged build is absent).
//!
//! The goldens were produced by `node sandbox/dist/cli/vb.js create …`
//! against disposable state dirs; the seed goldens by direct
//! `buildSeedImage` calls (the volume serial is the one injected input, see
//! `seed.rs`).

#![cfg(unix)]

use std::path::{Path, PathBuf};

use vb_bin::base::{compute_base_hash, import_base};
use vb_bin::cli::Effects;
use vb_bin::envio::{MapEnv, SystemClock};
use vb_bin::seed::{build_seed_image, default_seed_files, SeedFile};
use vb_bin::spec::{egress_flag_value, resolve_vm_spec, SpecOverrides};
use vb_bin::mux_transport::MuxConnector;
use vb_bin::{create, run, RunOutput};
use vb_client::spawn::{Spawn, SpawnRequest, SpawnedWorker};
use vb_model::json::{parse, Value};
use vb_registry::GuestArch;

/// The synthetic base trio's digests, captured from the TS
/// `computeBaseHash` over these exact bytes (x86-64 domain).
const SYNTH_ROOT: &[u8] = b"root-qcow2-bytes";
const SYNTH_VMLINUZ: &[u8] = b"vmlinuz-bytes";
const SYNTH_INITRAMFS: &[u8] = b"initramfs-bytes";
const SYNTH_HASH: &str = "521bbae73b93796097618df19cfdc69e06ff594e0fb2e67214c7d95d0f249769";
const SYNTH_ROOT_SHA: &str = "431c3394dc4e2780d6ef3db49f97d1ea90895c5d0b98666899a7335afeaead74";
const SYNTH_VMLINUZ_SHA: &str = "60645e87d31cae5380aefa798713ec4da6719079ae02620b520290411d3da324";
const SYNTH_INITRAMFS_SHA: &str = "e2ca9e428b631a1d63b5b5990c2aed75c3ff302ea19c5b5a7e42544feba2b4f2";

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn fixture_text(name: &str) -> String {
    std::fs::read_to_string(fixture(name)).expect("fixture committed")
}

fn fixture_json(name: &str) -> Value {
    parse(&fixture_text(name)).expect("fixture parses")
}

/// Scratch dir under the system temp dir, removed by the caller.
fn scratch(tag: &str) -> PathBuf {
    static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "vb-bin-create-{}-{}-{}",
        tag,
        std::process::id(),
        n
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

// ---- seed goldens (byte-exact vs the TS oracle) ----

fn write_seed_to(img: &vb_bin::seed::SeedImage, path: &Path) {
    let mut file = std::fs::File::create(path).unwrap();
    img.write_to(&mut file).unwrap();
}

#[test]
fn seed_golden_default_cli_shape() {
    // The CLI's default seed: meta-data + default user-data, no network-config.
    let img = build_seed_image(
        "CIDATA",
        &default_seed_files("goldenvm", "gen-my0tmws3-f654cd", None, None),
        [0xab, 0xd8, 0xc3, 0x70],
    )
    .unwrap();
    let dir = scratch("seed-default");
    let path = dir.join("seed.img");
    write_seed_to(&img, &path);
    assert_eq!(
        std::fs::read(&path).unwrap(),
        std::fs::read(fixture("ts-seed-golden.img")).unwrap(),
        "seed.img bytes diverge from the TS oracle"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn seed_golden_full_file_set() {
    let files = default_seed_files(
        "vm.test-1",
        "gen-golden01",
        Some("#cloud-config\npackages:\n  - curl\n"),
        Some("version: 2\nethernets:\n  id0:\n    dhcp4: true\n"),
    );
    let img = build_seed_image("CIDATA", &files, [0x64, 0x5e, 0x42, 0x2b]).unwrap();
    let dir = scratch("seed-full");
    let path = dir.join("seed.img");
    write_seed_to(&img, &path);
    assert_eq!(
        std::fs::read(&path).unwrap(),
        std::fs::read(fixture("ts-seed-golden-full.img")).unwrap(),
        "seed.img bytes diverge from the TS oracle (LFN/short-name/FAT layout)"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn seed_empty_file_rejected() {
    let err = build_seed_image(
        "CIDATA",
        &[SeedFile {
            name: "user-data".to_string(),
            content: String::new(),
        }],
        [0; 4],
    )
    .unwrap_err();
    assert_eq!(err, "seed file 'user-data' is empty");
}

// ---- meta.json / spec goldens ----

fn meta_from_fixture(name: &str, spec: Value) -> vb_registry::VmMeta {
    let doc = fixture_json(name);
    let str_field = |k: &str| doc.get(k).and_then(Value::as_str).unwrap().to_string();
    vb_registry::VmMeta {
        schema_version: 1.0,
        id: str_field("id"),
        name: str_field("name"),
        created: str_field("created"),
        base_hash: str_field("baseHash"),
        guest: GuestArch::parse(&str_field("guest")).unwrap(),
        spec,
        workspace_dir: str_field("workspaceDir"),
        generation: str_field("generation"),
        workspace_mb: doc.get("workspaceMb").and_then(Value::as_f64).unwrap(),
    }
}

#[test]
fn meta_golden_default_config() {
    // resolveVmSpec({}) must reproduce the oracle spec (order-sensitive:
    // vb_model objects compare member order), and the writer the exact file.
    let spec = resolve_vm_spec(&Value::Obj(vec![]), &SpecOverrides::default()).unwrap();
    assert_eq!(spec, fixture_json("ts-meta-golden.json").get("spec").unwrap().clone());
    let meta = meta_from_fixture("ts-meta-golden.json", spec);
    assert_eq!(create::meta_text(&meta), fixture_text("ts-meta-golden.json"));
}

#[test]
fn meta_golden_config_and_flag_overrides() {
    let cfg = parse(
        r#"{"memMb":2048,"smp":3,"balloonFloorMb":768,"stopGraceMs":30000,
             "egress":{"policy":"allowlist","allowHosts":["pypi.org","*.pythonhosted.org"],
             "allowPorts":[80,443]}}"#,
    )
    .unwrap();
    let overrides = SpecOverrides {
        mem_mb: Some(1024.0),
        cpus: Some(4.0),
        egress: Some(egress_flag_value(
            &vb_cli::egress::parse_egress_flag("allowlist:a.com,b.com").unwrap(),
        )),
    };
    let spec = resolve_vm_spec(&cfg, &overrides).unwrap();
    assert_eq!(
        spec,
        fixture_json("ts-meta-golden-cfg.json").get("spec").unwrap().clone()
    );
    let meta = meta_from_fixture("ts-meta-golden-cfg.json", spec);
    assert_eq!(
        create::meta_text(&meta),
        fixture_text("ts-meta-golden-cfg.json")
    );
}

// ---- base import ----

/// The synthetic base trio (the digests/hashes above are TS-captured).
fn synth_base(dir: &Path) {
    std::fs::write(dir.join("root.qcow2"), SYNTH_ROOT).unwrap();
    std::fs::write(dir.join("vmlinuz.bin"), SYNTH_VMLINUZ).unwrap();
    std::fs::write(dir.join("initramfs.bin"), SYNTH_INITRAMFS).unwrap();
}

#[test]
fn compute_base_hash_matches_ts_golden() {
    let dir = scratch("base-hash");
    synth_base(&dir);
    let (hash, files) = compute_base_hash(&dir, vb_hash::Arch::X86_64).unwrap();
    assert_eq!(hash, SYNTH_HASH);
    assert_eq!(
        files,
        vec![
            ("root.qcow2".to_string(), SYNTH_ROOT_SHA.to_string()),
            ("vmlinuz.bin".to_string(), SYNTH_VMLINUZ_SHA.to_string()),
            ("initramfs.bin".to_string(), SYNTH_INITRAMFS_SHA.to_string()),
        ]
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn compute_base_hash_missing_source() {
    let dir = scratch("base-missing");
    let err = compute_base_hash(&dir, vb_hash::Arch::X86_64).unwrap_err();
    assert_eq!(err, format!("base source missing: {}/root.qcow2", dir.display()));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn import_base_spread_idempotence_and_gates() {
    let root = scratch("import");
    let src = root.join("images");
    let bases = root.join("bases");
    std::fs::create_dir_all(&src).unwrap();
    synth_base(&src);
    // A shipped manifest (build-guest.sh shape): the spread keeps its member
    // order and appends `hash` — no `importedAt` on this branch.
    std::fs::write(
        src.join("base-manifest.json"),
        format!(
            "{{\n  \"schemaVersion\": 1,\n  \"version\": \"v-test\",\n  \"arch\": \"x86_64\",\n  \
             \"files\": {{\n    \"root.qcow2\": \"{SYNTH_ROOT_SHA}\",\n    \
             \"vmlinuz.bin\": \"{SYNTH_VMLINUZ_SHA}\",\n    \
             \"initramfs.bin\": \"{SYNTH_INITRAMFS_SHA}\"\n  }}\n}}\n"
        ),
    )
    .unwrap();

    let imp = import_base(&bases, &src, vb_hash::Arch::X86_64, "0.0.0").unwrap();
    assert!(!imp.already);
    assert_eq!(imp.hash, SYNTH_HASH);
    let manifest = std::fs::read_to_string(imp.dir.join("base-manifest.json")).unwrap();
    assert_eq!(
        manifest,
        format!(
            "{{\n  \"schemaVersion\": 1,\n  \"version\": \"v-test\",\n  \"arch\": \"x86_64\",\n  \
             \"files\": {{\n    \"root.qcow2\": \"{SYNTH_ROOT_SHA}\",\n    \
             \"vmlinuz.bin\": \"{SYNTH_VMLINUZ_SHA}\",\n    \
             \"initramfs.bin\": \"{SYNTH_INITRAMFS_SHA}\"\n  }},\n  \
             \"hash\": \"{SYNTH_HASH}\"\n}}\n"
        )
    );
    // Bases are read-only copies.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(imp.dir.join("root.qcow2"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o444);
    }

    // Idempotent re-import.
    let again = import_base(&bases, &src, vb_hash::Arch::X86_64, "0.0.0").unwrap();
    assert!(again.already);

    // A tampered manifest makes the existing base inconsistent (fail-closed).
    std::fs::write(
        imp.dir.join("base-manifest.json"),
        "{\"hash\":\"0000000000000000000000000000000000000000000000000000000000000000\"}",
    )
    .unwrap();
    let err = import_base(&bases, &src, vb_hash::Arch::X86_64, "0.0.0").unwrap_err();
    assert!(
        err.starts_with(&format!("base {SYNTH_HASH} exists but is inconsistent: "))
            && err.contains("base manifest hash mismatch in"),
        "unexpected: {err}"
    );
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn import_base_no_manifest_branch_has_imported_at() {
    let root = scratch("import-nomanifest");
    let src = root.join("images");
    let bases = root.join("bases");
    std::fs::create_dir_all(&src).unwrap();
    synth_base(&src);
    let imp = import_base(&bases, &src, vb_hash::Arch::X86_64, "9.9.9").unwrap();
    let doc = parse(
        &std::fs::read_to_string(imp.dir.join("base-manifest.json")).unwrap(),
    )
    .unwrap();
    let keys: Vec<&str> = match &doc {
        Value::Obj(fields) => fields.iter().map(|(k, _)| k.as_str()).collect(),
        _ => panic!("object"),
    };
    assert_eq!(
        keys,
        [
            "schemaVersion",
            "version",
            "arch",
            "hash",
            "files",
            "importedAt"
        ]
    );
    assert_eq!(doc.get("version").and_then(Value::as_str), Some("9.9.9"));
    std::fs::remove_dir_all(&root).unwrap();
}

// ---- end-to-end `vb create` ----

/// The staged `qemu-img` (built by `scripts/build-qemu.sh`); the e2e tests
/// skip themselves when the staged tree is absent (same convention as the
/// guest-mux integration suite).
fn staged_qemu_img() -> Option<PathBuf> {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../stage/resources/qemu/linux/qemu-img");
    p.exists().then(|| std::fs::canonicalize(&p).unwrap())
}

struct CFix {
    root: PathBuf,
}

impl CFix {
    fn new(tag: &str, qemu_img: &Path) -> CFix {
        let root = scratch(&format!("e2e-{tag}"));
        for dir in ["state", "runtime", "images", "resources/qemu/linux"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::os::unix::fs::symlink(qemu_img, root.join("resources/qemu/linux/qemu-img")).unwrap();
        // The synthetic base trio — but root.qcow2 must be a REAL qcow2 so
        // the overlay's backing chain validates (the oracle's own contract).
        std::fs::write(root.join("images/vmlinuz.bin"), SYNTH_VMLINUZ).unwrap();
        std::fs::write(root.join("images/initramfs.bin"), SYNTH_INITRAMFS).unwrap();
        let qcow = std::process::Command::new(qemu_img)
            .args(["create", "-f", "qcow2", "root.qcow2", "1M"])
            .current_dir(root.join("images"))
            .output()
            .expect("staged qemu-img runs");
        assert!(qcow.status.success());
        CFix { root }
    }

    fn env(&self) -> MapEnv {
        MapEnv {
            vars: vec![
                ("HOME".to_string(), self.root.display().to_string()),
                (
                    "VALENCEBOX_STATE_DIR".to_string(),
                    self.root.join("state").display().to_string(),
                ),
                (
                    "VALENCEBOX_RUNTIME_DIR".to_string(),
                    self.root.join("runtime").display().to_string(),
                ),
                (
                    "VALENCEBOX_IMAGES_ROOT".to_string(),
                    self.root.join("images").display().to_string(),
                ),
                (
                    "VALENCEBOX_RESOURCES_ROOT".to_string(),
                    self.root.join("resources").display().to_string(),
                ),
            ],
            stdin_tty: false,
            exec_path: "/usr/local/bin/vb".to_string(),
        }
    }

    fn vm_dir(&self, id: &str) -> PathBuf {
        self.root.join("state/vms").join(id)
    }
}

impl Drop for CFix {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

struct NoopSpawn;

impl Spawn for NoopSpawn {
    fn spawn(&self, _: &SpawnRequest<'_>) -> Result<SpawnedWorker, String> {
        Err("create never spawns a worker".to_string())
    }
    fn read_pidfile(&self, _: &str) -> Option<String> {
        None
    }
    fn log_tail(&self, _: &str, _: usize) -> String {
        String::new()
    }
}

fn run_create(env: &MapEnv, argv: &[&str]) -> RunOutput {
    static CONNECTOR: MuxConnector = MuxConnector;
    static CLOCK: SystemClock = SystemClock;
    let effects = Effects {
        connector: &CONNECTOR,
        spawn: &NoopSpawn,
        clock: &CLOCK,
        probe: &vb_arbitrate::DEFAULT_HOST_PROBE,
    };
    let owned: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
    run(&owned, env, &effects)
}

#[test]
fn create_e2e_materializes_the_full_vm_tree() {
    let Some(qemu_img) = staged_qemu_img() else {
        eprintln!("skip: staged qemu-img not built (scripts/build-qemu.sh)");
        return;
    };
    let fx = CFix::new("full", &qemu_img);
    // The synthetic root.qcow2 is a REAL qcow2 (so the overlay backing chain
    // validates), so its digest is qemu-img-generated — compute the expected
    // content hash the same way the CLI does instead of hardcoding.
    let (hash, _) = compute_base_hash(&fx.root.join("images"), vb_hash::Arch::X86_64).unwrap();
    let ws = fx.root.join("ws").display().to_string();
    let out = run_create(&fx.env(), &["create", "vm1", "--workspace", &ws, "--yes"]);
    assert_eq!(out.code, 0, "stderr: {}", out.stderr);
    assert_eq!(
        out.stdout,
        format!("created vm 'vm1' (base {}, workspace {ws})\n", &hash[..12])
    );

    let vm = fx.vm_dir("vm1");
    // meta.json parses with the resolved spec and the imported base hash.
    let meta = parse(&std::fs::read_to_string(vm.join("meta.json")).unwrap()).unwrap();
    assert_eq!(meta.get("id").and_then(Value::as_str), Some("vm1"));
    assert_eq!(meta.get("baseHash").and_then(Value::as_str), Some(hash.as_str()));
    assert_eq!(meta.get("guest").and_then(Value::as_str), Some("x86_64"));
    assert_eq!(meta.get("workspaceDir").and_then(Value::as_str), Some(ws.as_str()));
    assert_eq!(meta.get("workspaceMb").and_then(Value::as_f64), Some(10240.0));
    let generation = meta.get("generation").and_then(Value::as_str).unwrap();
    assert!(generation.starts_with("gen-"), "generation: {generation}");
    assert!(meta
        .get("spec")
        .and_then(|s| s.get("configGeneration"))
        .and_then(Value::as_str)
        .is_some());

    // Seed: default geometry (2125312 bytes), CIDATA label, boot signature.
    let seed = std::fs::read(vm.join("seed.img")).unwrap();
    assert_eq!(seed.len(), 2_125_312);
    assert_eq!(&seed[0..3], &[0xeb, 0x3c, 0x90]);
    assert_eq!(&seed[0x2b..0x31], b"CIDATA");
    assert_eq!(&seed[0x36..0x3e], b"FAT16   ");

    // Boot marker + dirs.
    assert_eq!(std::fs::read_to_string(vm.join("boot-generation")).unwrap(), "never\n");
    assert!(vm.join("logs").is_dir());
    assert!(vm.join("state").is_dir());

    // Content-addressed base imported read-only.
    let base = fx.root.join("state/bases").join(&hash);
    assert!(base.join("root.qcow2").is_file());
    assert!(base.join("base-manifest.json").is_file());

    // Overlay backs onto the base through the relative path (resolves from
    // the FINAL dir — the whole point of the relative backing).
    let info = std::process::Command::new(&qemu_img)
        .args(["info", "--output=json"])
        .arg(vm.join("overlay.qcow2"))
        .output()
        .unwrap();
    assert!(info.status.success());
    let info = parse(&String::from_utf8_lossy(&info.stdout)).unwrap();
    let backing = info.get("backing-filename").and_then(Value::as_str).unwrap();
    assert_eq!(backing, format!("../../bases/{hash}/root.qcow2"));
    assert!(vm.join(backing).is_file(), "backing path must resolve");

    // Workspace disk: sized, unformatted qcow2.
    let ws_info = std::process::Command::new(&qemu_img)
        .args(["info", "--output=json"])
        .arg(vm.join("workspace.qcow2"))
        .output()
        .unwrap();
    let ws_info = parse(&String::from_utf8_lossy(&ws_info.stdout)).unwrap();
    assert_eq!(
        ws_info.get("virtual-size").and_then(Value::as_f64),
        Some(10240.0 * 1024.0 * 1024.0)
    );

    // Re-creating the same id refuses; a second VM reuses the base.
    let dup = run_create(&fx.env(), &["create", "vm1", "--workspace", &ws, "--yes"]);
    assert_eq!(dup.code, 1);
    assert!(dup.stderr.contains(&format!("vm 'vm1' already exists ({})", vm.display())));
    let ws2 = fx.root.join("ws2").display().to_string();
    let second = run_create(&fx.env(), &["create", "vm2", "--workspace", &ws2, "--yes"]);
    assert_eq!(second.code, 0, "stderr: {}", second.stderr);
    assert!(second
        .stdout
        .contains(&format!("(base {}, existing, workspace {ws2})", &hash[..12])));
}

#[test]
fn create_e2e_user_data_lands_in_the_seed() {
    let Some(qemu_img) = staged_qemu_img() else {
        eprintln!("skip: staged qemu-img not built");
        return;
    };
    let fx = CFix::new("userdata", &qemu_img);
    let ws = fx.root.join("ws").display().to_string();
    let ud = fx.root.join("cloud.yaml");
    std::fs::write(&ud, "#cloud-config\npackages:\n  - curl\n").unwrap();
    let out = run_create(
        &fx.env(),
        &[
            "create",
            "vmud",
            "--workspace",
            &ws,
            "--user-data",
            &ud.display().to_string(),
            "--yes",
        ],
    );
    assert_eq!(out.code, 0, "stderr: {}", out.stderr);
    let seed = std::fs::read(fx.vm_dir("vmud").join("seed.img")).unwrap();
    let needle = b"#cloud-config\npackages:\n  - curl\n";
    assert!(
        seed.windows(needle.len()).any(|w| w == needle),
        "user-data not found in seed.img"
    );
}

#[test]
fn create_missing_base_source_exits_1() {
    // No staged qemu-img needed: the base hash fails before qemu-img runs.
    let root = scratch("gap");
    for dir in ["state", "runtime", "images", "resources"] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
    }
    let env = MapEnv {
        vars: vec![
            ("HOME".to_string(), root.display().to_string()),
            (
                "VALENCEBOX_STATE_DIR".to_string(),
                root.join("state").display().to_string(),
            ),
            (
                "VALENCEBOX_IMAGES_ROOT".to_string(),
                root.join("images").display().to_string(),
            ),
            (
                "VALENCEBOX_RESOURCES_ROOT".to_string(),
                root.join("resources").display().to_string(),
            ),
        ],
        stdin_tty: false,
        exec_path: "/usr/local/bin/vb".to_string(),
    };
    let ws = root.join("ws").display().to_string();
    let out = run_create(&env, &["create", "fresh", "--workspace", &ws, "--yes"]);
    assert_eq!(out.code, 1);
    assert!(
        out.stderr
            .contains(&format!("base source missing: {}/images/root.qcow2", root.display())),
        "stderr: {}",
        out.stderr
    );
    // Nothing was published.
    assert!(!root.join("state/vms/fresh").exists());
    std::fs::remove_dir_all(&root).unwrap();
}
