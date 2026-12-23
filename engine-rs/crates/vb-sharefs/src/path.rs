//! Root-anchored segment paths for the share store, plus canonical URL
//! encoding.
//!
//! The model works on *segments*, never on URL strings, for two reasons:
//!
//! 1. **Confinement is structural.** A [`StorePath`] is only ever built by
//!    cloning the already-decoded-and-clamped segments of a
//!    `vb_share::path::NormalizedPath` (or from store listings/seed data),
//!    so there is no representation of "outside the workspace root" at all —
//!    escaping the root is unrepresentable, exactly the property
//!    `sandbox/test/share.test.ts` asserts for encoded traversal ("nothing is
//!    written outside the root", which vb-share's clamp already guarantees).
//! 2. **Names survive intact.** A real filesystem adapter maps each segment
//!    to one host path component, the same way
//!    `@nephele/adapter-file-system`'s `urlToRelativePath` hands decoded
//!    segments to `path.join`. A literal `%` in a name (e.g. `100%.txt`)
//!    must never be re-decoded or re-encoded on the write path — building a
//!    path from a raw URL string and calling `normalize_target` again would
//!    fail fail-closed on such names. (Percent-encoding is only applied when
//!    rendering the canonical URL for a list entry, mirroring the adapter's
//!    `getCanonicalUrl` which applies `encodeURIComponent` per component.)
//!
//! A [`StorePath`] mirrors the shape of `NormalizedPath` (a segment list) but
//! is a separate type because `NormalizedPath` keeps its fields private and
//! cannot be constructed from parts; `From<&NormalizedPath>` is the only
//! sanctioned entry point from request policy.
use std::fmt;

use vb_share::path::NormalizedPath;

/// A root-anchored, share-relative path as a segment list (never empty —
/// an empty list is the root). Segments are single URL units: no `/`, `""`,
/// `.`, `..`, or NUL. Violations are impossible for paths derived from
/// [`NormalizedPath`] (vb-share's raw-segment check + NUL check + clamp) and
/// are the caller's contract for manually seeded segments.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct StorePath {
    segments: Vec<String>,
}

impl StorePath {
    /// The share root (`/`).
    #[must_use]
    pub fn root() -> Self {
        Self::default()
    }

    /// Build from validated segments (tests, store listings, the future
    /// filesystem adapter). Callers must uphold the single-segment contract.
    #[must_use]
    pub fn from_segments(segments: Vec<String>) -> Self {
        Self { segments }
    }

    /// The normalized segments (root = empty).
    #[must_use]
    pub fn segments(&self) -> &[String] {
        &self.segments
    }

    /// True for the workspace root.
    #[must_use]
    pub fn is_root(&self) -> bool {
        self.segments.is_empty()
    }

    /// The parent path, or `None` for the root.
    #[must_use]
    pub fn parent(&self) -> Option<Self> {
        if self.is_root() {
            return None;
        }
        Some(Self {
            segments: self.segments[..self.segments.len() - 1].to_vec(),
        })
    }

    /// Append one validated segment.
    #[must_use]
    pub fn child(&self, name: &str) -> Self {
        let mut segments = self.segments.clone();
        segments.push(name.to_string());
        Self { segments }
    }

    /// The chain of ancestors including `self`, root first
    /// (`/a/b` → `[/, /a, /a/b]`). Used by the service for the symlink
    /// traversal check and by containment tests.
    #[must_use]
    pub fn ancestors_including_self(&self) -> Vec<Self> {
        let mut out = Vec::with_capacity(self.segments.len() + 1);
        for i in 0..=self.segments.len() {
            out.push(Self {
                segments: self.segments[..i].to_vec(),
            });
        }
        out
    }

    /// The canonical share-relative URL path (`/`, `/a`, `/a/b`), with each
    /// segment percent-encoded exactly like the source's
    /// `getCanonicalUrl` (`encodeURIComponent` per component — unreserved
    /// plus `! ~ * ' ( )` stay literal). Trailing-slash/collection marking
    /// is the resource layer's job ([`crate::model::Entry`]), not this
    /// type's.
    #[must_use]
    pub fn to_url(&self) -> String {
        if self.is_root() {
            return "/".to_string();
        }
        let mut out = String::from("/");
        for (i, segment) in self.segments.iter().enumerate() {
            if i > 0 {
                out.push('/');
            }
            out.push_str(&percent_encode(segment));
        }
        out
    }
}

impl From<&NormalizedPath> for StorePath {
    /// Adopt the already-decoded, clamped, NUL-checked segments of the
    /// vb-share policy output. See the module docs for why this is the only
    /// sanctioned conversion direction.
    fn from(path: &NormalizedPath) -> Self {
        Self {
            segments: path.segments().to_vec(),
        }
    }
}

impl fmt::Display for StorePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_url())
    }
}

/// JS `encodeURIComponent` equivalent: leave `A-Za-z0-9` and `-_.!~*'()`
/// literal, UTF-8-encode everything else as uppercase `%XX` escapes.
#[must_use]
pub fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        if is_unreserved_component(b) {
            out.push(char::from(b));
        } else {
            out.push('%');
            out.push(HEX_DIGITS[(b >> 4) as usize] as char);
            out.push(HEX_DIGITS[(b & 0x0f) as usize] as char);
        }
    }
    out
}

const HEX_DIGITS: &[u8; 16] = b"0123456789ABCDEF";

fn is_unreserved_component(b: u8) -> bool {
    matches!(b,
        b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9'
        | b'-' | b'_' | b'.' | b'~' | b'!' | b'\'' | b'(' | b')' | b'*')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sp(parts: &[&str]) -> StorePath {
        StorePath::from_segments(parts.iter().map(|s| (*s).to_string()).collect())
    }

    #[test]
    fn root_and_segments() {
        assert!(StorePath::root().is_root());
        assert!(sp(&[]).is_root());
        assert!(sp(&["a"]).parent().is_some());
        assert_eq!(sp(&["a", "b"]).segments(), ["a", "b"]);
    }

    #[test]
    fn converted_from_normalized_path_keeps_clamped_segments() {
        // vb-share clamps encoded traversal to the root; the store path must
        // adopt exactly those (root-confinement end to end).
        let normalized = vb_share::path::normalize_target("/..%2Fetc/passwd").expect("ok");
        assert_eq!(StorePath::from(&normalized).segments(), ["etc", "passwd"]);

        let normalized = vb_share::path::normalize_target("/").expect("ok");
        assert!(StorePath::from(&normalized).is_root());
    }

    #[test]
    fn parent_and_child_round_trip() {
        let root = StorePath::root();
        assert_eq!(root.parent(), None);
        let a = root.child("a");
        let ab = a.child("b.txt");
        assert_eq!(ab.parent(), Some(a.clone()));
        assert_eq!(ab.segments(), ["a", "b.txt"]);
        assert_eq!(a.parent(), Some(root));
    }

    #[test]
    fn ancestor_chain_root_first() {
        let ab = sp(&["a", "b"]);
        let chain = ab.ancestors_including_self();
        assert_eq!(chain, vec![StorePath::root(), sp(&["a"]), ab]);
        assert_eq!(StorePath::root().ancestors_including_self(), vec![StorePath::root()]);
    }

    #[test]
    fn to_url_is_percent_encoded_per_segment() {
        assert_eq!(StorePath::root().to_url(), "/");
        assert_eq!(sp(&["a"]).to_url(), "/a");
        assert_eq!(sp(&["a", "b.txt"]).to_url(), "/a/b.txt");
        // encodeURIComponent semantics per component.
        assert_eq!(sp(&["a b"]).to_url(), "/a%20b");
        assert_eq!(sp(&["100%.txt"]).to_url(), "/100%25.txt");
        assert_eq!(sp(&["café"]).to_url(), "/caf%C3%A9");
    }

    #[test]
    fn percent_encode_matches_encode_uri_component_sets() {
        assert_eq!(percent_encode("aB9-_.!~*'()"), "aB9-_.!~*'()");
        assert_eq!(percent_encode("a b"), "a%20b");
        assert_eq!(percent_encode("%"), "%25");
        assert_eq!(percent_encode("/"), "%2F");
    }

    #[test]
    fn display_uses_canonical_url() {
        assert_eq!(sp(&["dir", "x y"]).to_string(), "/dir/x%20y");
    }
}
