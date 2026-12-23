//! WebDAV request-target policy: raw dot-segment refusal, percent-decoding,
//! and clamp-to-root normalization.
//!
//! Two distinct source behaviours are preserved (and their difference is the
//! whole point of `sandbox/test/share.test.ts`'s traversal section):
//!
//! 1. **Raw `..`/`.` segments are refused outright with 400.**
//!    `nephele`'s `createServer.js` middleware `checkRequestPath` splits the
//!    *raw* (still percent-encoded) `request.path` on `/` and returns
//!    `400 "Bad request."` if any segment is `..` or `.`. Because this check
//!    runs on the encoded form, `%2e%2e` slips past it.
//!
//! 2. **Encoded traversal is decoded and clamped to the share root.**
//!    `@nephele/adapter-file-system`'s `Adapter.urlToRelativePath` applies
//!    `decodeURIComponent` to the pathname and then `path.join(path.sep, …)`,
//!    whose normalization can never ascend past the root: `/../x` becomes
//!    `/x`, `/subdir/../../x` becomes `/x`, `/../../etc/passwd` becomes
//!    `/etc/passwd` — all *inside* the served tree. The share test asserts
//!    exactly this security property ("nothing is written outside the
//!    root") rather than a specific status code for the encoded cases.
//!
//! `decodeURIComponent` throws a `URIError` on malformed percent-escapes
//! (`%zz`, a trailing `%`, overlong/invalid UTF-8 like `%C0%80` or `%FF`).
//! In the TS stack that error is unhandled (it escapes `catchErrors`) and
//! surfaces as a 500 from Express. This crate fails closed with a typed
//! error that the policy maps to 400 — a deliberate, documented hardening
//! deviation (see [`PathError::MalformedPercentEncoding`]).
//!
//! Normalization note: the result is a URL-level segment list, not a host
//! path. POSIX `path.join` semantics are what the source adapter applies on
//! Linux/macOS; on a Windows host `path.join` would additionally treat `\`
//! as a separator. Backslash handling for a Windows-hosted share is listed
//! as remaining interop work (no filesystem backend exists yet, so no host
//! path is produced here either way).
use std::fmt;

/// Why a request target was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PathError {
    /// Empty request target.
    EmptyTarget,
    /// Target is not origin-form (does not start with `/`): absolute-form
    /// (`http://host/…`), authority-form, or `*`. The frozen guest's davfs2
    /// always sends origin-form; rejecting the others is fail-closed.
    NotAbsolutePath,
    /// Raw (encoded) target contains a `..` or `.` segment — the source's
    /// `checkRequestPath` 400 "Bad request.".
    RawDotSegment,
    /// Percent-decoding failed (source: unhandled `URIError` → 500; this
    /// policy fails closed — the policy layer maps this to 400).
    MalformedPercentEncoding,
    /// The decoded path contains a NUL byte. Fail-closed (the future
    /// filesystem adapter must never see one).
    NulInPath,
}

impl PathError {
    /// The message the source would use (or, for the fail-closed variants,
    /// the policy's message).
    #[must_use]
    pub fn message(&self) -> &'static str {
        match self {
            PathError::EmptyTarget => "Bad request.",
            PathError::NotAbsolutePath => "Bad request.",
            PathError::RawDotSegment => "Bad request.",
            PathError::MalformedPercentEncoding => "Bad request: malformed percent-encoding.",
            PathError::NulInPath => "Bad request: NUL byte in path.",
        }
    }
}

impl fmt::Display for PathError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for PathError {}

/// Strip the query component: `request.path` in Express excludes the search
/// part (`parseurl`), and the adapter works on `url.pathname`. Fragments
/// (`#…`) never reach an HTTP server in practice; both are cut here.
#[must_use]
pub fn split_query(target: &str) -> &str {
    let end = target
        .find(['?', '#'])
        .unwrap_or(target.len());
    &target[..end]
}

/// The source's `checkRequestPath`: split the RAW target on `/`; refuse if
/// any segment is `..` or `.`.
///
/// This runs on the *encoded* form, so `%2e%2e` / `%2F` pass this check and
/// are handled by [`normalize`] instead (decoded, then clamped).
pub fn check_raw_segments(raw_path: &str) -> Result<(), PathError> {
    if raw_path.is_empty() {
        return Err(PathError::EmptyTarget);
    }
    if !raw_path.starts_with('/') {
        return Err(PathError::NotAbsolutePath);
    }
    for segment in raw_path.split('/') {
        if segment == ".." || segment == "." {
            return Err(PathError::RawDotSegment);
        }
    }
    Ok(())
}

/// Decode a percent-encoded string with `decodeURIComponent` semantics:
/// `%XX` escapes become bytes; the whole result must be valid UTF-8, and
/// malformed escapes or invalid UTF-8 are errors (the source's `URIError`).
///
/// Note `+` is *not* decoded to a space (that is form-encoding, not URI
/// decoding — `decodeURIComponent` leaves `+` alone).
pub fn percent_decode(input: &str) -> Result<String, PathError> {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(PathError::MalformedPercentEncoding);
            }
            let hi = bytes[i + 1].hex_value().ok_or(PathError::MalformedPercentEncoding)?;
            let lo = bytes[i + 2].hex_value().ok_or(PathError::MalformedPercentEncoding)?;
            out.push(hi << 4 | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| PathError::MalformedPercentEncoding)
}

trait HexValue {
    fn hex_value(self) -> Option<u8>;
}

impl HexValue for u8 {
    fn hex_value(self) -> Option<u8> {
        match self {
            b'0'..=b'9' => Some(self - b'0'),
            b'a'..=b'f' => Some(self - b'a' + 10),
            b'A'..=b'F' => Some(self - b'A' + 10),
            _ => None,
        }
    }
}

/// A normalized, root-anchored, share-relative path.
///
/// Produced by decoding the raw target and applying `path.join(path.sep, …)`
/// clamp semantics: empty segments and `.` segments vanish, and `..` pops
/// the previous segment *but can never ascend past the root* — encoded
/// traversal therefore lands inside the share instead of escaping it.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct NormalizedPath {
    segments: Vec<String>,
}

impl NormalizedPath {
    /// True for the share root (`/`).
    #[must_use]
    pub fn is_root(&self) -> bool {
        self.segments.is_empty()
    }

    /// The normalized segments (no empty/`.`/`..` entries, never escapes the
    /// root).
    #[must_use]
    pub fn segments(&self) -> &[String] {
        &self.segments
    }

    /// The URL path form (`/`, `/a`, `/a/b`, …). Trailing-slash/collection
    /// information is intentionally dropped — whether a target denotes a
    /// collection is a resource-layer question, not a policy one.
    #[must_use]
    pub fn to_url_path(&self) -> String {
        if self.segments.is_empty() {
            return "/".to_string();
        }
        let mut out = String::from("/");
        for (i, segment) in self.segments.iter().enumerate() {
            if i > 0 {
                out.push('/');
            }
            out.push_str(segment);
        }
        out
    }
}

/// Decode + NUL-check + clamp-normalize a raw (still encoded) request path.
///
/// `check_raw_segments` must have passed first (the source order:
/// `checkRequestPath` runs before the adapter decodes anything); this
/// function is the adapter's `urlToRelativePath` + `path.join` equivalent.
pub fn normalize_target(raw_path: &str) -> Result<NormalizedPath, PathError> {
    check_raw_segments(raw_path)?;
    let decoded = percent_decode(raw_path)?;
    if decoded.contains('\0') {
        return Err(PathError::NulInPath);
    }
    Ok(normalize(&decoded))
}

/// `path.join(path.sep, ...decoded.split('/'))` clamp semantics.
fn normalize(decoded: &str) -> NormalizedPath {
    let mut segments: Vec<String> = Vec::new();
    for segment in decoded.split('/') {
        match segment {
            // Empty segments (from `//` or the leading `/`) and `.` vanish.
            "" | "." => {}
            // `..` pops, clamped at the root — this is the clamp that keeps
            // encoded traversal inside the share.
            ".." => {
                segments.pop();
            }
            other => segments.push(other.to_string()),
        }
    }
    NormalizedPath { segments }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn segs(p: &NormalizedPath) -> Vec<&str> {
        p.segments().iter().map(String::as_str).collect()
    }

    // ---- raw dot-segment refusal (checkRequestPath) ----

    #[test]
    fn raw_dot_segments_refused() {
        // share.test.ts: raw traversal must be rejected outright.
        for target in [
            "/../vb-escape-target.txt",
            "/subdir/../../vb-escape-target.txt",
            "/../etc/passwd",
            "/..",
            "/.",
            "/a/./b",
            "/a/../b",
            "/foo/..",
        ] {
            assert_eq!(
                check_raw_segments(target),
                Err(PathError::RawDotSegment),
                "target {target}"
            );
        }
    }

    #[test]
    fn raw_dot_check_accepts_normal_paths() {
        for target in ["/", "/a", "/a/b.txt", "/dir/", "/a%2eb", "/..%2Fx"] {
            assert_eq!(check_raw_segments(target), Ok(()), "target {target}");
        }
    }

    #[test]
    fn non_origin_form_refused() {
        assert_eq!(check_raw_segments(""), Err(PathError::EmptyTarget));
        assert_eq!(check_raw_segments("http://host/x"), Err(PathError::NotAbsolutePath));
        assert_eq!(check_raw_segments("*"), Err(PathError::NotAbsolutePath));
        assert_eq!(check_raw_segments("host:x"), Err(PathError::NotAbsolutePath));
    }

    // ---- percent decoding (decodeURIComponent semantics) ----

    #[test]
    fn percent_decode_basics() {
        assert_eq!(percent_decode("/a%20b").unwrap(), "/a b");
        assert_eq!(percent_decode("/%C3%A9").unwrap(), "/é"); // 2-byte UTF-8
        assert_eq!(percent_decode("/a+b").unwrap(), "/a+b"); // '+' is NOT a space
        assert_eq!(percent_decode("/plain").unwrap(), "/plain");
    }

    #[test]
    fn percent_decode_encoded_slash_becomes_separator_after_decode() {
        // %2F decodes to '/' *before* splitting, so it acts as a separator —
        // this is why "/..%2F..%2Fetc/passwd" normalizes like "/../../etc/passwd".
        assert_eq!(percent_decode("/..%2Fetc").unwrap(), "/../etc");
    }

    #[test]
    fn percent_decode_malformed_is_error() {
        for bad in ["/%zz", "/%", "/%2", "/%0", "/%GG", "/%C0%80", "/%FF", "/%E0%80%80"] {
            assert_eq!(percent_decode(bad), Err(PathError::MalformedPercentEncoding), "input {bad}");
        }
    }

    // ---- clamp normalization (adapter urlToRelativePath + path.join) ----

    #[test]
    fn normalize_root_and_simple() {
        assert!(normalize("/").is_root());
        assert_eq!(segs(&normalize("/")), [] as [&str; 0]);
        assert_eq!(segs(&normalize("/a")), ["a"]);
        assert_eq!(segs(&normalize("/a/b.txt")), ["a", "b.txt"]);
        // Trailing slash / duplicate slashes vanish (segment list form).
        assert_eq!(segs(&normalize("/a/")), ["a"]);
        assert_eq!(segs(&normalize("//a//b//")), ["a", "b"]);
    }

    #[test]
    fn normalize_clamps_encoded_traversal_to_root() {
        // share.test.ts's exact encoded-traversal fixtures: nothing may
        // escape the root; everything clamps inside it.
        let p = normalize_target("/..%2Fvb-escape-target.txt").expect("raw check passes");
        assert_eq!(segs(&p), ["vb-escape-target.txt"]);
        assert_eq!(p.to_url_path(), "/vb-escape-target.txt");

        let p = normalize_target("/%2e%2e/vb-escape-target.txt").expect("raw check passes");
        assert_eq!(segs(&p), ["vb-escape-target.txt"]);

        let p = normalize_target("/..%2f..%2fetc/passwd").expect("raw check passes");
        assert_eq!(segs(&p), ["etc", "passwd"]); // clamped to root/etc/passwd

        let p = normalize_target("/subdir/%2e%2e/%2e%2e/escape.txt").expect("raw check passes");
        assert_eq!(segs(&p), ["escape.txt"]);

        // Over-clamping: more '..' than depth still cannot escape.
        let p = normalize_target("/%2e%2e/%2e%2e/%2e%2e/%2e%2e/x").expect("raw check passes");
        assert_eq!(segs(&p), ["x"]);
    }

    #[test]
    fn normalize_target_end_to_end() {
        let p = normalize_target("/newfile.txt").expect("ok");
        assert_eq!(segs(&p), ["newfile.txt"]);
        let p = normalize_target("/").expect("ok");
        assert!(p.is_root());
        let p = normalize_target("/subdir/inner.txt").expect("ok");
        assert_eq!(segs(&p), ["subdir", "inner.txt"]);
    }

    #[test]
    fn normalize_target_refuses_raw_and_nul() {
        // Raw traversal never reaches normalization (refused earlier).
        assert_eq!(normalize_target("/../x"), Err(PathError::RawDotSegment));
        // NUL survives decoding and is refused fail-closed.
        assert_eq!(normalize_target("/a%00b"), Err(PathError::NulInPath));
        assert_eq!(normalize_target("/%00"), Err(PathError::NulInPath));
    }

    #[test]
    fn normalize_target_rejects_malformed_encoding() {
        assert_eq!(normalize_target("/%zz"), Err(PathError::MalformedPercentEncoding));
    }

    #[test]
    fn query_is_stripped_before_policy() {
        // Express req.path excludes the search part.
        let path = split_query("/file.txt?x=1&y=2");
        assert_eq!(path, "/file.txt");
        assert_eq!(segs(&normalize_target(split_query("/dir/?q")).expect("ok")), ["dir"]);
        // Fragment cut too (never sent by real clients; defensive).
        assert_eq!(split_query("/a#frag"), "/a");
    }

    #[test]
    fn normalized_url_path_round_trip() {
        let p = normalize_target("/a/b/c.txt").expect("ok");
        assert_eq!(p.to_url_path(), "/a/b/c.txt");
        assert!(normalize_target("/").expect("ok").is_root());
        assert_eq!(normalize_target("/").expect("ok").to_url_path(), "/");
    }
}
