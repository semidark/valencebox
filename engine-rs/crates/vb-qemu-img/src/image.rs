//! Structured `qemu-img info` results, parsed from the child's JSON stdout.
//!
//! Field set mirrors the TS oracle (`sandbox/src/core/registry.ts`
//! `Registry.imageInfo`), which the arbitration / doctor / tests consume:
//! `virtual-size`, `actual-size`, `backing-filename` (plus `format`, kept
//! because it is part of the same flat document and free to surface).
//!
//! Parsing uses the workspace's hand-rolled JSON value parser
//! (`vb_model::json`, spike-dependencies.md §4 "keep as-is") — the `info`
//! document is a flat JSON object, exactly the shape that parser targets.
//! Sizes arrive as JSON numbers and are surfaced as `u64` bytes.

use vb_model::json::{self, Value};

use crate::error::QemuImgError;

/// One JSON number boundary: the parser keeps numbers as `f64` (TS
/// `JSON.parse` semantics), while disk sizes are byte counts. Exact up to
/// 2^53-1 (≈9 PB), far beyond any ValenceBox image; anything outside that
/// range is rejected rather than truncated.
const MAX_EXACT_U64: f64 = 9_007_199_254_740_992.0;

/// Structured result of `qemu-img info --output=json --force-share <file>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageInfo {
    /// Virtual image size in bytes (`virtual-size`).
    pub virtual_size: u64,
    /// Host storage actually consumed in bytes (`actual-size`).
    ///
    /// The boot arbitration reads this and treats *any* info failure as 0
    /// (docs/rewrite/worker-entry-design.md §2 item 6: "overlay
    /// `qemu-img info` actual-size (0 on failure, floor still applies)").
    pub actual_size: u64,
    /// Image format (`format`), e.g. `"qcow2"`.
    pub format: Option<String>,
    /// Backing file as recorded by the image (`backing-filename`);
    /// `None` for a base image. Present only when the image has a backing
    /// chain (overlay create passes `-b`).
    pub backing_filename: Option<String>,
}

impl ImageInfo {
    /// Parse the `qemu-img info` JSON stdout. Fail-closed: a malformed
    /// document or a missing / non-numeric required field is
    /// [`QemuImgError::Malformed`], never a default.
    pub(crate) fn parse(action: &'static str, stdout: &str) -> Result<Self, QemuImgError> {
        let value = json::parse(stdout).map_err(|e| QemuImgError::Malformed {
            action,
            detail: format!("JSON parse failed: {e:?}"),
        })?;
        let virtual_size = required_size(action, &value, "virtual-size")?;
        let actual_size = required_size(action, &value, "actual-size")?;
        let format = value
            .get("format")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let backing_filename = value
            .get("backing-filename")
            .and_then(Value::as_str)
            .map(str::to_owned);
        Ok(Self {
            virtual_size,
            actual_size,
            format,
            backing_filename,
        })
    }
}

fn required_size(
    action: &'static str,
    value: &Value,
    key: &str,
) -> Result<u64, QemuImgError> {
    let malformed = |detail: String| QemuImgError::Malformed { action, detail };
    let n = value
        .get(key)
        .and_then(Value::as_f64)
        .ok_or_else(|| malformed(format!("missing or non-numeric field '{key}'")))?;
    // Reject NaN/inf and anything outside the exactly-representable byte
    // range (rather than truncating).
    let in_byte_range = (0.0..MAX_EXACT_U64).contains(&n);
    if !n.is_finite() || !in_byte_range {
        return Err(malformed(format!("field '{key}' out of byte-count range: {n}")));
    }
    Ok(n as u64)
}