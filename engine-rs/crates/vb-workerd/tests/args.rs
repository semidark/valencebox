//! §0 argv contract tests (oracle `parseWorkerArgv` behavior).

use vb_workerd::parse_worker_argv;

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

fn full() -> Vec<String> {
    s(&[
        "--vm-id", "demo",
        "--state-dir", "/s",
        "--runtime-dir", "/r",
        "--resource-root", "/res",
        "--images-root", "/img",
        "--host-config", "/hc.json",
        "--protocol-version", "1",
    ])
}

#[test]
fn parses_all_required_flags() {
    let a = parse_worker_argv(&full()).unwrap();
    assert_eq!(a.vm_id, "demo");
    assert_eq!(a.state_dir, "/s");
    assert_eq!(a.runtime_dir, "/r");
    assert_eq!(a.resource_root, "/res");
    assert_eq!(a.images_root, "/img");
    assert_eq!(a.host_config_path, "/hc.json");
    assert_eq!(a.client_protocol_version, 1);
    assert!(!a.allow_base_mismatch);
    assert_eq!(a.op, None);
}

#[test]
fn parses_optional_flags() {
    let mut argv = full();
    argv.extend(s(&["--op", "op-42", "--allow-base-mismatch"]));
    let a = parse_worker_argv(&argv).unwrap();
    assert_eq!(a.op.as_deref(), Some("op-42"));
    assert!(a.allow_base_mismatch);
}

#[test]
fn missing_flag_names_it_and_shows_usage() {
    let mut argv = full();
    argv.retain(|x| x != "/img");
    argv.retain(|x| x != "--images-root");
    let err = parse_worker_argv(&argv).unwrap_err();
    assert!(err.starts_with("worker: missing --images-root"), "{err}");
    assert!(err.contains("usage: worker-main"));
}

#[test]
fn valueless_flag_is_refused() {
    let mut argv = full();
    argv.push("--op".into());
    let err = parse_worker_argv(&argv).unwrap_err();
    assert!(err.contains("--op requires a value"), "{err}");
}

#[test]
fn unexpected_positional_is_refused() {
    let mut argv = full();
    argv.push("stray".into());
    let err = parse_worker_argv(&argv).unwrap_err();
    assert!(err.contains("unexpected argument 'stray'"), "{err}");
}

#[test]
fn bad_vm_id_is_refused() {
    let mut argv = full();
    let i = argv.iter().position(|x| x == "demo").unwrap();
    argv[i] = "Bad Id!".into();
    let err = parse_worker_argv(&argv).unwrap_err();
    assert!(err.starts_with("worker:"), "{err}");
}

#[test]
fn non_integer_protocol_version_is_refused() {
    let mut argv = full();
    let i = argv.iter().position(|x| x == "1").unwrap();
    argv[i] = "one".into();
    let err = parse_worker_argv(&argv).unwrap_err();
    assert!(err.contains("must be an integer"), "{err}");
}
