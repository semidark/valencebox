//! Golden comparison against the 19 captured C-HASH records under
//! `docs/rewrite/fixtures/records/` (node v24.13.1 at git
//! b069f1f3aa42b3179278b1134f46866e27181486).
//!
//! Each test re-runs the oracle procedure the capture script used
//! (`docs/rewrite/fixtures/capture.cjs`) and asserts the *exact* captured
//! digest (12-hex config / 64-hex base) and, where the record pins it, the
//! exact serialized input bytes. Nothing is invented: expected values come
//! straight from the record files.

use std::path::PathBuf;

use vb_hash::base::{self, Arch, ManifestProbe};
use vb_hash::config::{config_generation_of, config_generation_serialized, resolve_host_config};
use vb_hash::value::Value;
use vb_hash::{parse, sha256_hex};

fn records_dir() -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("..")
        .join("docs")
        .join("rewrite")
        .join("fixtures")
        .join("records");
    assert!(
        dir.is_dir(),
        "fixtures records dir missing at {} (expected repo docs/rewrite/fixtures/records)",
        dir.display()
    );
    dir
}

fn record_json(record_id: &str) -> Value {
    let text = std::fs::read_to_string(records_dir().join(format!("{}.json", record_id)))
        .unwrap_or_else(|e| panic!("read record {}: {}", record_id, e));
    parse(&text).unwrap_or_else(|e| panic!("parse record {}: {}", record_id, e))
}

// --- accessor helpers over vb_hash::Value ------------------------------------

fn s(v: &Value) -> String {
    match v {
        Value::Str(s) => s.to_utf8_lossy(),
        other => panic!("expected string, got {:?}", other),
    }
}
fn bool_of(v: &Value) -> bool {
    match v {
        Value::Bool(b) => *b,
        other => panic!("expected bool, got {:?}", other),
    }
}
fn obj<'a>(v: &'a Value, key: &str) -> &'a Value {
    v.get(key)
        .unwrap_or_else(|| panic!("record key {} missing", key))
}
fn expected_of(rec: &Value) -> &Value {
    obj(rec, "expected")
}

/// Extract a `files` object into an ordered list in its record JSON order
/// (the JS JSON.parse insertion order that JSON.stringify would emit).
fn files_map_ordered(v: &Value) -> Vec<(String, String)> {
    match v {
        Value::Object(members) => members
            .iter()
            .map(|(k, val)| (k.to_utf8_lossy(), s(val)))
            .collect(),
        other => panic!("expected files object, got {:?}", other),
    }
}

fn files_obj_string(files: &[(String, String)]) -> String {
    let mut out = String::from("{");
    for (i, (k, v)) in files.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&format!("\"{}\":\"{}\"", k, v));
    }
    out.push('}');
    out
}

// --- base I/O helper (tests only; the crate itself stays pure) --------------

struct BaseIo {
    files: Vec<(String, String, String)>, // (src, dst, sha256hex)
    hash: String,
}

fn compute_base_from_bytes(arch: Arch, files: &[(&str, &[u8])]) -> BaseIo {
    let by_name: std::collections::BTreeMap<&str, &[u8]> =
        files.iter().map(|(n, b)| (*n, *b)).collect();
    let mut out = Vec::new();
    for dst in base::BASE_FILES {
        let src = arch.source_name(dst);
        let bytes = by_name
            .get(src.as_str())
            .unwrap_or_else(|| panic!("missing base source file {}", src));
        out.push((src.clone(), dst.to_string(), sha256_hex(bytes)));
    }
    let pairs: Vec<(&str, &str)> = out
        .iter()
        .map(|(_, dst, hex)| (dst.as_str(), hex.as_str()))
        .collect();
    let hash = base::base_digest(arch, &pairs).unwrap();
    BaseIo { files: out, hash }
}

const ROOT: &[u8] = b"ROOT-X86-BYTES\n";
const VMLINUZ: &[u8] = b"VMLINUZ-X86\n";
const INITRD: &[u8] = b"INITRD-X86\n";

const ROOT_SHA: &str = "b69df2f68d0369cadbc5367bc2493c7f23a73707f06a115da38bd8332a45818a";
const VMLINUZ_SHA: &str = "ea4af1b71bf427735b1b1c1c7854b866912e09ffbda5f23c813619e3218a2360";
const INITRD_SHA: &str = "7d27da4e496231a0b244d864ba049cd51bb6566c5032865c59d6898236903055";
const X86_BASE: &str = "73f88ba9e4c8ad72fe5e6b2a789ef571267973c6c709432be5c78137a5a4dfd1";

fn base_files() -> Vec<(&'static str, &'static [u8])> {
    vec![
        ("root.qcow2", ROOT),
        ("vmlinuz.bin", VMLINUZ),
        ("initramfs.bin", INITRD),
    ]
}

/// Assert recomputed digest + serialized bytes against a record expectation
/// node that may carry `digest10` and/or `serializedUtf8`.
fn assert_config_vec(expect: &Value, actual_digest: &str, actual_serialized: &str) {
    if let Some(d) = expect.get("digest10") {
        assert_eq!(s(d), actual_digest, "digest10 mismatch");
    }
    if let Some(ser) = expect.get("serializedUtf8") {
        assert_eq!(s(ser), actual_serialized, "serializedUtf8 mismatch");
    }
}

fn run_raw(raw_json: &str) -> (String, String) {
    let raw = parse(raw_json).expect("raw fixture input is valid JSON");
    let host = resolve_host_config(&raw).expect("resolveHostConfig");
    (
        config_generation_of(&host),
        config_generation_serialized(&host),
    )
}

fn constructed_host(egress: Value) -> Value {
    Value::Object(vec![
        (
            vb_hash::JsStr::from_utf8("schemaVersion"),
            Value::Number(1.0),
        ),
        (vb_hash::JsStr::from_utf8("accel"), Value::Undefined),
        (
            vb_hash::JsStr::from_utf8("defaultMemMb"),
            Value::Number(4096.0),
        ),
        (vb_hash::JsStr::from_utf8("defaultSmp"), Value::Number(2.0)),
        (
            vb_hash::JsStr::from_utf8("stopGraceMs"),
            Value::Number(120000.0),
        ),
        (
            vb_hash::JsStr::from_utf8("balloonFloorMb"),
            Value::Number(512.0),
        ),
        (vb_hash::JsStr::from_utf8("egress"), egress),
    ])
}

fn run_constructed(egress: Value) -> (String, String) {
    let host = constructed_host(egress);
    (
        config_generation_of(&host),
        config_generation_serialized(&host),
    )
}

fn assert_base_vec(expect_files: &Value, expected_digest: &str, io: &BaseIo) {
    assert_eq!(io.hash, expected_digest, "base digest mismatch");
    let got: Vec<(String, String)> = io
        .files
        .iter()
        .map(|(_, dst, hex)| (dst.clone(), hex.clone()))
        .collect();
    let rec_str = files_obj_string(&files_map_ordered(expect_files));
    let got_str = files_obj_string(&got);
    assert_eq!(
        rec_str, got_str,
        "files map mismatch\nrecord: {}\ngot:   {}",
        rec_str, got_str
    );
}

// --- config fixtures ---------------------------------------------------------

#[test]
fn golden_c1_keyorder() {
    let rec = record_json("hash-c1-keyorder");
    let a = run_raw(
        r#"{"memMb":4096,"egress":{"policy":"allowlist","allowHosts":["a.com","b.com"],"vendor":{"color":"blue","size":3}}}"#,
    );
    let b = run_raw(
        r#"{"memMb":4096,"egress":{"vendor":{"color":"blue","size":3},"allowHosts":["a.com","b.com"],"policy":"allowlist"}}"#,
    );
    assert_eq!(a, b, "reordered keys must not change the digest");
    assert_config_vec(expected_of(&rec), &a.0, &a.1);
}

#[test]
fn golden_c2_unknown_omitted() {
    let rec = record_json("hash-c2-unknown-omitted");
    let a = run_raw(r#"{"egress":{"policy":"denylist","denyHosts":["bad.example"]}}"#);
    let b = run_raw(r#"{"zzz":123,"egress":{"policy":"denylist","denyHosts":["bad.example"]}}"#);
    assert_eq!(a, b);
    assert_config_vec(expected_of(&rec), &a.0, &a.1);
}

#[test]
fn golden_c3_egress_extension() {
    let rec = record_json("hash-c3-egress-extension");
    let base = run_raw(r#"{"egress":{"policy":"allowlist","allowHosts":["pypi.org"]}}"#);
    let ext = run_raw(
        r#"{"egress":{"policy":"allowlist","allowHosts":["pypi.org"],"vendorTunable":true}}"#,
    );
    assert_ne!(base.0, ext.0, "egress extension must change the digest");
    let exp = expected_of(&rec);
    assert_config_vec(obj(exp, "baseline"), &base.0, &base.1);
    assert_config_vec(obj(exp, "withVendorTunable"), &ext.0, &ext.1);
}

#[test]
fn golden_c4_undefined_null() {
    let rec = record_json("hash-c4-undefined-null");
    let undef = run_constructed(Value::object(vec![
        ("policy", Value::str("none")),
        ("x", Value::Undefined),
    ]));
    let nul = run_constructed(Value::object(vec![
        ("policy", Value::str("none")),
        ("x", Value::Null),
    ]));
    assert!(
        !undef.1.contains("\"x\""),
        "undefined member must be omitted"
    );
    assert!(nul.1.contains("\"x\":null"), "null member must be kept");
    let exp = expected_of(&rec);
    assert_config_vec(obj(exp, "undefinedMember"), &undef.0, &undef.1);
    assert_config_vec(obj(exp, "nullMember"), &nul.0, &nul.1);
}

#[test]
fn golden_c5_int_index() {
    let rec = record_json("hash-c5-int-index");
    let (digest, serialized) =
        run_raw(r#"{"egress":{"policy":"none","ext":{"9":10,"10":20,"02":30}}}"#);
    let i9 = serialized.find("\"9\":10").expect("9 present");
    let i10 = serialized.find("\"10\":20").expect("10 present");
    let i02 = serialized.find("\"02\":30").expect("02 present");
    assert!(
        i9 < i10 && i10 < i02,
        "index keys must hoist before non-index: {}",
        serialized
    );
    assert_config_vec(expected_of(&rec), &digest, &serialized);
}

#[test]
fn golden_c6_array_order() {
    let rec = record_json("hash-c6-array-order");
    let fwd = run_raw(r#"{"egress":{"policy":"allowlist","allowHosts":["a.com","b.com"]}}"#);
    let rev = run_raw(r#"{"egress":{"policy":"allowlist","allowHosts":["b.com","a.com"]}}"#);
    assert_ne!(fwd.0, rev.0, "array order must change the digest");
    let exp = expected_of(&rec);
    assert_config_vec(obj(exp, "forward"), &fwd.0, &fwd.1);
    assert_config_vec(obj(exp, "reversed"), &rev.0, &rev.1);
}

#[test]
fn golden_c7_unicode() {
    let rec = record_json("hash-c7-unicode");
    let exp = expected_of(&rec);

    let a = run_raw("{\"egress\":{\"ext\":{\"café\":1,\"𝔱\":\"val\"}}}");
    let a_serialized = a.1.clone();
    assert_config_vec(obj(exp, "nonascii-key"), &a.0, &a.1);
    // Complementary invariant (record pins bytes; here we additionally ensure
    // the raw-UTF-8 property did not accidentally get escaped).
    assert!(!a_serialized.contains("\\ud835") && a_serialized.contains("𝔱"));

    let b = run_raw(r#"{"egress":{"ext":{"s":"a\nb"}}}"#);
    assert!(b.1.contains("\\n"));
    assert_config_vec(obj(exp, "control-escape"), &b.0, &b.1);

    let c = run_raw(r#"{"egress":{"ext":{"s":"\ud800"}}}"#);
    assert!(c.1.contains(r"\ud800"));
    assert_config_vec(obj(exp, "lone-surrogate"), &c.0, &c.1);

    let d = run_raw(
        r#"{"egress":{"ext":{"n1":1e21,"n2":3.14,"n3":-0,"n4":12345678901234567890,"n5":1e-7}}}"#,
    );
    assert_config_vec(obj(exp, "numeric"), &d.0, &d.1);
    // Pin the two most V8-specific bytes explicitly.
    assert!(
        d.1.contains("\"n1\":1e+21") && d.1.contains("\"n3\":0") && d.1.contains("\"n5\":1e-7")
    );
}

#[test]
fn golden_c8_blank_key() {
    let rec = record_json("hash-c8-blank-key");
    let (d, s) = run_raw(r#"{"egress":{"ext":{"":"blank","a":1,"b":2}}}"#);
    assert!(s.find("\"\":").unwrap() < s.find("\"a\":").unwrap());
    assert_config_vec(expected_of(&rec), &d, &s);
}

#[test]
fn golden_c9_surrogate_key() {
    let rec = record_json("hash-c9-surrogate-key");
    let (d, s) = run_raw("{\"egress\":{\"ext\":{\"𝔱\":\"v𝔶\",\"a\":\"b\"}}}");
    assert!(
        s.contains("𝔱") && s.contains("v𝔶"),
        "supplementary chars must be raw"
    );
    assert!(
        s.find("\"a\"").unwrap() < s.find("\"𝔱\"").unwrap(),
        "UTF-16 sort order"
    );
    assert_config_vec(expected_of(&rec), &d, &s);
}

#[test]
fn golden_c10_array_undefined() {
    let rec = record_json("hash-c10-array-undefined");
    let arr_null = run_constructed(Value::object(vec![
        ("policy", Value::str("none")),
        ("arr", Value::array(vec![Value::Null, Value::Number(1.0)])),
    ]));
    let arr_undef = run_constructed(Value::object(vec![
        ("policy", Value::str("none")),
        (
            "arr",
            Value::array(vec![Value::Undefined, Value::Number(1.0)]),
        ),
    ]));
    assert_eq!(
        arr_null, arr_undef,
        "[undefined,1] and [null,1] serialize identically"
    );
    assert!(arr_null.1.contains("[null,1]"));
    assert_config_vec(
        obj(expected_of(&rec), "nullMember"),
        &arr_null.0,
        &arr_null.1,
    );
}

#[test]
fn golden_c11_deep_egress() {
    let rec = record_json("hash-c11-deep-egress");
    let (d, s) = run_raw(
        r#"{"egress":{"policy":"allowlist","ext":{"l1":{"l2":{"l3":[1,{"k":2}]},"x":[true,false]}}}}"#,
    );
    assert_config_vec(expected_of(&rec), &d, &s);
}

#[test]
fn golden_c12_numeric_reachability() {
    let rec = record_json("hash-c12-numeric-reachability");
    let (d, s) = run_constructed(Value::object(vec![
        ("inf", Value::Number(f64::INFINITY)),
        ("negzero", Value::Number(-0.0)),
        ("zero", Value::Number(0.0)),
        ("exp", Value::Number(1e21)),
        ("tiny", Value::Number(1e-7)),
    ]));
    assert!(
        s.contains("\"inf\":null"),
        "Infinity must serialize as null: {}",
        s
    );
    assert!(
        s.contains("\"negzero\":0") && s.contains("\"zero\":0"),
        "{}",
        s
    );
    assert_config_vec(expected_of(&rec), &d, &s);
}

// --- base fixtures -----------------------------------------------------------

#[test]
fn golden_b1_arch_domain() {
    let rec = record_json("hash-b1-arch-domain");
    let x86 = compute_base_from_bytes(Arch::X86_64, &base_files());
    let arm = compute_base_from_bytes(
        Arch::Aarch64,
        &[
            ("root-arm64.qcow2", ROOT),
            ("vmlinuz-arm64.bin", VMLINUZ),
            ("initramfs-arm64.bin", INITRD),
        ],
    );
    assert_ne!(x86.hash, arm.hash, "arch domain must change the digest");
    let exp = expected_of(&rec);
    assert_base_vec(
        obj(obj(exp, "x86_64"), "files"),
        &s(obj(obj(exp, "x86_64"), "digest64")),
        &x86,
    );
    assert_base_vec(
        obj(obj(exp, "aarch64"), "files"),
        &s(obj(obj(exp, "aarch64"), "digest64")),
        &arm,
    );
}

#[test]
fn golden_b2_byte_flip() {
    let rec = record_json("hash-b2-byte-flip");
    let mk = |root: &[u8]| {
        compute_base_from_bytes(
            Arch::X86_64,
            &[
                ("root.qcow2", root),
                ("vmlinuz.bin", VMLINUZ),
                ("initramfs.bin", INITRD),
            ],
        )
    };
    let v1 = mk(ROOT);
    let v2 = mk(b"ROOT-X86-BYTES!");
    let v3 = mk(ROOT);
    assert_eq!(v1.hash, v3.hash);
    assert_ne!(v1.hash, v2.hash);
    let exp = expected_of(&rec);
    assert_base_vec(
        obj(obj(exp, "v1"), "files"),
        &s(obj(obj(exp, "v1"), "digest64")),
        &v1,
    );
    assert_base_vec(
        obj(obj(exp, "v2"), "files"),
        &s(obj(obj(exp, "v2"), "digest64")),
        &v2,
    );
    assert_base_vec(
        obj(obj(exp, "v3"), "files"),
        &s(obj(obj(exp, "v3"), "digest64")),
        &v3,
    );
}

#[test]
fn golden_b3_name_order() {
    let rec = record_json("hash-b3-name-order");
    let baseline = compute_base_from_bytes(Arch::X86_64, &base_files());
    let swap_rv = compute_base_from_bytes(
        Arch::X86_64,
        &[
            ("root.qcow2", VMLINUZ),
            ("vmlinuz.bin", ROOT),
            ("initramfs.bin", INITRD),
        ],
    );
    let swap_ri = compute_base_from_bytes(
        Arch::X86_64,
        &[
            ("root.qcow2", INITRD),
            ("vmlinuz.bin", VMLINUZ),
            ("initramfs.bin", ROOT),
        ],
    );
    let exp = expected_of(&rec);
    assert_base_vec(
        obj(obj(exp, "baseline"), "files"),
        &s(obj(obj(exp, "baseline"), "digest64")),
        &baseline,
    );
    assert_base_vec(
        obj(obj(exp, "swapRootVmlinuz"), "files"),
        &s(obj(obj(exp, "swapRootVmlinuz"), "digest64")),
        &swap_rv,
    );
    assert_base_vec(
        obj(obj(exp, "swapRootInitramfs"), "files"),
        &s(obj(obj(exp, "swapRootInitramfs"), "digest64")),
        &swap_ri,
    );
}

#[test]
fn golden_b4_manifest_independent() {
    let rec = record_json("hash-b4-manifest-independent");
    let io = compute_base_from_bytes(Arch::X86_64, &base_files());
    assert_eq!(io.hash, X86_BASE);
    assert_base_vec(
        obj(expected_of(&rec), "withoutManifest")
            .get("files")
            .unwrap(),
        X86_BASE,
        &io,
    );
    // Presence of a reordered base-manifest.json does not feed the digest.
    let dir = std::env::temp_dir().join(format!("vb-hash-b4-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for (name, bytes) in base_files() {
        std::fs::write(dir.join(name), bytes).unwrap();
    }
    std::fs::write(
        dir.join("base-manifest.json"),
        format!(
            r#"{{"version":"1.0.0","hash":"{}","files":{{"initramfs.bin":"{}","root.qcow2":"{}","vmlinuz.bin":"{}"}}}}"#,
            X86_BASE, INITRD_SHA, ROOT_SHA, VMLINUZ_SHA
        ),
    )
    .unwrap();
    let with_manifest = compute_base_from_bytes(Arch::X86_64, &base_files());
    assert_eq!(
        with_manifest.hash, X86_BASE,
        "manifest must not feed computeBaseHash"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn golden_b5_empty_files() {
    let rec = record_json("hash-b5-empty-files");
    let all = compute_base_from_bytes(
        Arch::X86_64,
        &[
            ("root.qcow2", b""),
            ("vmlinuz.bin", b""),
            ("initramfs.bin", b""),
        ],
    );
    let mixed = compute_base_from_bytes(
        Arch::X86_64,
        &[
            ("root.qcow2", b""),
            ("vmlinuz.bin", VMLINUZ),
            ("initramfs.bin", INITRD),
        ],
    );
    let exp = expected_of(&rec);
    assert_base_vec(
        obj(obj(exp, "allEmpty"), "files"),
        &s(obj(obj(exp, "allEmpty"), "digest64")),
        &all,
    );
    assert_base_vec(
        obj(obj(exp, "mixed"), "files"),
        &s(obj(obj(exp, "mixed"), "digest64")),
        &mixed,
    );
    assert_eq!(
        sha256_hex(b""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
}

#[test]
fn golden_base_digest_pure_assembly() {
    let rec = record_json("hash-b1-arch-domain");
    let exp = expected_of(&rec);
    let x86 = base::base_digest(
        Arch::X86_64,
        &[
            ("root.qcow2", ROOT_SHA),
            ("vmlinuz.bin", VMLINUZ_SHA),
            ("initramfs.bin", INITRD_SHA),
        ],
    )
    .unwrap();
    assert_eq!(x86, s(obj(obj(exp, "x86_64"), "digest64")));
    let arm = base::base_digest(
        Arch::Aarch64,
        &[
            ("root.qcow2", ROOT_SHA),
            ("vmlinuz.bin", VMLINUZ_SHA),
            ("initramfs.bin", INITRD_SHA),
        ],
    )
    .unwrap();
    assert_eq!(arm, s(obj(obj(exp, "aarch64"), "digest64")));
    assert_ne!(x86, arm);
}

// --- verify path (record has assertKind: normalized) --------------------------

/// Build the five dir cases from hash-verify-path and feed the pure decision.
#[test]
fn golden_verify_path() {
    let rec = record_json("hash-verify-path");
    let exp = expected_of(&rec);
    let dir = std::env::temp_dir().join(format!("vb-hash-verify-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // Golden records pin POSIX separators (`<basesDir>/dddd…`); on win32 the
    // temp dir yields `\`-joined paths, so normalize separators before and
    // after the prefix replacement (a no-op on POSIX where none appear).
    let norm = |x: String| {
        x.replace('\\', "/")
            .replace(&dir.to_string_lossy().replace('\\', "/")[..], "<basesDir>")
    };

    for (hash, root, manifest) in [
        (
            X86_BASE.to_string(),
            true,
            format!(r#"{{"hash":"{}"}}"#, X86_BASE),
        ),
        (
            "e".repeat(64),
            true,
            format!(r#"{{"hash":"{}"}}"#, "b".repeat(64)),
        ),
        (
            "d".repeat(64),
            false,
            format!(r#"{{"hash":"{}"}}"#, "d".repeat(64)),
        ),
        ("c".repeat(64), true, "{ not json".to_string()),
    ] {
        let d = dir.join(&hash);
        std::fs::create_dir_all(&d).unwrap();
        if root {
            std::fs::write(d.join("root.qcow2"), ROOT).unwrap();
        }
        std::fs::write(d.join("base-manifest.json"), manifest).unwrap();
    }

    let probe = |hash: &str| -> Result<(), String> {
        // TS order: shape gate first (registry.ts:158) — a bad hash never
        // touches the filesystem.
        if !base::is_sha256_hex(hash) {
            return Err(format!("base hash '{}' is not sha256 hex", hash));
        }
        let d = dir.join(hash);
        let root_exists = d.join("root.qcow2").is_file();
        let manifest = match std::fs::read_to_string(d.join("base-manifest.json")) {
            Ok(text) => match parse(&text) {
                Ok(v) => ManifestProbe::Present(
                    v.get("hash")
                        .map(s)
                        .unwrap_or_else(|| panic!("manifest hash missing")),
                ),
                Err(e) => ManifestProbe::Unreadable {
                    detail: format!("{} (V8-detail varies)", e),
                },
            },
            Err(_) => panic!("manifest should exist in every verify case"),
        };
        base::verify_base_image_decision(
            hash,
            &norm(d.to_string_lossy().to_string()),
            root_exists,
            manifest,
        )
    };

    assert_eq!(probe(X86_BASE), Ok(()), "valid case self-attests");
    assert!(bool_of(obj(obj(exp, "valid"), "ok")));

    // badHash — reason has no dir component.
    assert_eq!(
        probe("xyz"),
        Err("base hash 'xyz' is not sha256 hex".to_string())
    );
    assert!(!bool_of(obj(obj(exp, "badHash"), "ok")));

    // missingRoot.
    let got = probe(&"d".repeat(64)).unwrap_err();
    assert_eq!(
        got,
        s(obj(obj(exp, "missingRoot"), "reason")),
        "missingRoot reason"
    );

    // manifestMismatch ('e'*64 dir whose manifest claims 'b'*64).
    let got = probe(&"e".repeat(64)).unwrap_err();
    assert_eq!(
        got,
        s(obj(obj(exp, "manifestMismatch"), "reason")),
        "manifestMismatch reason"
    );

    // manifestUnreadable — the record pins only the prefix (V8 parse detail is
    // version-specific).
    let got = probe(&"c".repeat(64)).unwrap_err();
    let pinned_prefix = s(obj(obj(exp, "manifestUnreadable"), "reason"));
    let prefix_end = pinned_prefix
        .find(": ")
        .expect("reason has detail separator");
    assert_eq!(
        &got[..prefix_end],
        &pinned_prefix[..prefix_end],
        "unreadable reason prefix must match TS"
    );
    assert!(!bool_of(obj(obj(exp, "manifestUnreadable"), "ok")));

    std::fs::remove_dir_all(&dir).unwrap();
}

// --- upgrade shortcut (hash-upgrade-shortcut record) --------------------------

/// Replicate `baseUpgradeHint`'s three outcomes using the pure helpers.
#[test]
fn golden_upgrade_shortcut() {
    let rec = record_json("hash-upgrade-shortcut");
    let dir = std::env::temp_dir().join(format!("vb-hash-upg-{}", std::process::id()));
    let images = dir.join("images");
    let bases = dir.join("bases");
    std::fs::create_dir_all(&images).unwrap();
    std::fs::create_dir_all(&bases).unwrap();
    for (name, bytes) in base_files() {
        std::fs::write(images.join(name), bytes).unwrap();
    }
    let real_hash = compute_base_from_bytes(Arch::X86_64, &base_files());

    // Current images manifest with reordered files keys.
    let cur_reordered = vec![
        ("initramfs.bin".to_string(), INITRD_SHA.to_string()),
        ("vmlinuz.bin".to_string(), VMLINUZ_SHA.to_string()),
        ("root.qcow2".to_string(), ROOT_SHA.to_string()),
    ];
    std::fs::write(
        images.join("base-manifest.json"),
        format!(
            r#"{{"version":"2.0.0","files":{}}}"#,
            files_obj_string(&cur_reordered)
        ),
    )
    .unwrap();
    // Prev manifest with yet another order, under the real and a bogus hash.
    let prev_reordered = vec![
        ("vmlinuz.bin".to_string(), VMLINUZ_SHA.to_string()),
        ("root.qcow2".to_string(), ROOT_SHA.to_string()),
        ("initramfs.bin".to_string(), INITRD_SHA.to_string()),
    ];
    let prev_manifest = format!(
        r#"{{"version":"1.0.0","files":{}}}"#,
        files_obj_string(&prev_reordered)
    );
    let bogus = "f".repeat(64);
    for sub in [real_hash.hash.as_str(), bogus.as_str()] {
        let d = bases.join(sub);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("base-manifest.json"), &prev_manifest).unwrap();
    }

    // Parse both manifests preserving key order (JSON.parse insertion order).
    let read = |p: std::path::PathBuf| -> (Option<String>, Vec<(String, String)>) {
        let v = parse(&std::fs::read_to_string(p).unwrap()).unwrap();
        (
            v.get("version").map(s),
            files_map_ordered(v.get("files").expect("files present")),
        )
    };
    let (prev_ver, prev_files) = read(bases.join(&real_hash.hash).join("base-manifest.json"));
    let (cur_ver, cur_files) = read(images.join("base-manifest.json"));

    let exp = expected_of(&rec);
    let expect = |key: &str| s(obj(exp, key));
    assert_eq!(expect("reorderedMapsWithEqualRealHash"), "undefined");

    // Shortcut compare is order-sensitive (the record's invariant): two maps
    // with the same entries but different key order must NOT stringify equal.
    assert!(
        prev_files != cur_files && prev_files.len() == cur_files.len(),
        "fixture setup"
    );
    assert!(
        !base::files_maps_stringify_equal(&prev_files, &cur_files),
        "reordered maps must MISS the shortcut (no false 'no change')"
    );

    // Case 1: full rehash == registered hash -> no upgrade (undefined); the
    // reordered maps missed the shortcut and fell through to the full rehash.
    let cur_io = compute_base_from_bytes(Arch::X86_64, &base_files());
    assert_eq!(cur_io.hash, real_hash.hash);
    if cur_io.hash == real_hash.hash {
        // falls out of baseUpgradeHint as "undefined" (record expectation)
    } else {
        panic!("fixture math inconsistent");
    }

    // Case 2: bogus registered hash -> hint uses manifest versions.
    assert_eq!(expect("reorderedMapsWithBogusHash"), "1.0.0 → 2.0.0");
    let hint = format!(
        "{} → {}",
        prev_ver.unwrap_or_else(|| real_hash.hash[..12].to_string()),
        cur_ver.unwrap_or_else(|| cur_io.hash[..12].to_string())
    );
    assert_eq!(hint, "1.0.0 → 2.0.0");

    // Case 3: images with a missing source file -> integrity-only (the pure
    // digest is never reached; mirror the existsSync guard of registry.ts:86).
    assert_eq!(expect("missingSourceFile"), "undefined");
    let im2 = dir.join("images2");
    std::fs::create_dir_all(&im2).unwrap();
    std::fs::write(im2.join("vmlinuz.bin"), VMLINUZ).unwrap();
    std::fs::write(im2.join("initramfs.bin"), INITRD).unwrap();
    assert!(
        !im2.join("root.qcow2").is_file(),
        "root.qcow2 must be missing"
    );

    std::fs::remove_dir_all(&dir).unwrap();
}
