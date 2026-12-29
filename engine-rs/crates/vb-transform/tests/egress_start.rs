//! Golden tests for pure egress-policy summary (spec.ts egressSummary) and the
//! dirty-overlay start gate (registry.ts uncleanStartBlock).

use vb_model::domain::{EgressPolicy, StopReason};
use vb_transform::egress::egress_summary;
use vb_transform::start_block::unclean_start_block;

#[test]
fn egress_summary_golden() {
    // No egress config => OPEN (policy none)
    assert_eq!(egress_summary(None, false, 0, 0), "OPEN (policy none)");
    // allowAll short-circuits before policy
    assert_eq!(
        egress_summary(Some(EgressPolicy::Allowlist), true, 5, 0),
        "OPEN (allowAll)"
    );
    // allowlist(N) counts allow hosts
    assert_eq!(
        egress_summary(Some(EgressPolicy::Allowlist), false, 3, 0),
        "allowlist(3)"
    );
    // denylist(M) counts deny hosts
    assert_eq!(
        egress_summary(Some(EgressPolicy::Denylist), false, 0, 2),
        "denylist(2)"
    );
    // policy none => OPEN (policy none)
    assert_eq!(
        egress_summary(Some(EgressPolicy::None), false, 9, 9),
        "OPEN (policy none)"
    );
}

#[test]
fn unclean_start_block_allows_non_blocking_reasons() {
    for reason in [
        None,
        Some(StopReason::UserStop),
        Some(StopReason::WorkerCrash),
        Some(StopReason::Reaped),
        Some(StopReason::GraceTimeout),
    ] {
        assert_eq!(
            unclean_start_block(reason, false, None),
            None,
            "expected allow for {reason:?}"
        );
    }
}

#[test]
fn unclean_start_block_clean_overlay_allows() {
    // host-shutdown/unknown + clean overlay => allow
    assert_eq!(
        unclean_start_block(Some(StopReason::HostShutdown), true, Some("no errors found")),
        None
    );
    assert_eq!(
        unclean_start_block(Some(StopReason::Unknown), true, None),
        None
    );
}

#[test]
fn unclean_start_block_refuses_dirty_overlay() {
    let msg = unclean_start_block(Some(StopReason::HostShutdown), false, Some("overlay is corrupt")).unwrap();
    assert!(
        msg.starts_with("last shutdown was unclean (host-shutdown) and the overlay fails 'qemu-img check': overlay is corrupt"),
        "unexpected message: {msg}"
    );
    assert!(msg.contains("vb doctor --repair"), "missing repair guidance: {msg}");
    assert!(msg.contains("--allow-unclean"), "missing override guidance: {msg}");

    let msg = unclean_start_block(Some(StopReason::Unknown), false, None).unwrap();
    assert!(
        msg.starts_with("last shutdown was unclean (unknown) and the overlay fails 'qemu-img check'"),
        "unexpected message: {msg}"
    );
}
