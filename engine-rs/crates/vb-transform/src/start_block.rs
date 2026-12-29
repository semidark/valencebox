//! Pure `vb start` dirty-overlay gate — `registry.ts` `uncleanStartBlock`.

use vb_model::domain::StopReason;

/// Pure decision for the `vb start` dirty-overlay gate (PLAN.md NET-R1,
/// `registry.ts` `uncleanStartBlock`): after an unclean host shutdown (derived
/// `host-shutdown` or `unknown`), start refuses until the overlay passes
/// `qemu-img check` (doctor --repair) or the user passes the override. Any
/// other reason (or none) never blocks; a clean overlay never blocks either.
///
/// Returns the refusal message, or `None` to allow the start.
pub fn unclean_start_block(
    reason: Option<StopReason>,
    overlay_clean: bool,
    overlay_output: Option<&str>,
) -> Option<String> {
    let reason = match reason {
        Some(r) if r == StopReason::HostShutdown || r == StopReason::Unknown => r,
        _ => return None,
    };
    if overlay_clean {
        return None;
    }
    let mut msg = String::from("last shutdown was unclean (")
        + reason.as_str()
        + ") and the overlay fails 'qemu-img check'";
    if let Some(out) = overlay_output {
        msg.push_str(": ");
        msg.push_str(out);
    }
    msg.push_str(" — run 'vb doctor --repair' or pass --allow-unclean to start anyway");
    Some(msg)
}
