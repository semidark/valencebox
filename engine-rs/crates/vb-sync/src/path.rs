//! `RelPath`: the minimal deterministic relative-path value used as the key
//! for the injected workspace store ([`crate::store`]) and the sync policy
//! ([`crate::policy`]).
//!
//! Mirrors the *shape* of the paths the TS oracles hand around
//! (`workspace.ts` joins `defaultRoot/workspaces/<vmId>`; the guest sync
//! script walks `/workspace` and `/host-workspace`), but as a pure value: no
//! filesystem access, no normalization against a real filesystem. Segments
//! are exactly the non-empty, non-`.`/`..` components split on `/`, so a
//! `RelPath` can never express traversal or empty components.

use std::fmt::{self, Display, Formatter};

/// Error from [`RelPath::parse`]; carries the offending raw input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelPathError {
    raw: String,
}

impl Display for RelPathError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "invalid relative path {:?} (empty segments and '.'/'..' components are rejected)",
            self.raw
        )
    }
}

impl std::error::Error for RelPathError {}

/// An owned relative path: an ordered list of non-empty segments.
///
/// The empty path is the share root (see [`RelPath::root`]). Ordering is
/// lexicographic over the joined representation, which keeps store maps
/// deterministic.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RelPath(Vec<String>);

impl RelPath {
    /// The share root: the empty segment list.
    pub fn root() -> Self {
        Self(Vec::new())
    }

    /// Parse a `/`-separated relative path.
    ///
    /// Fails on an empty input and on any empty, `.` or `..` component
    /// (fail-closed: traversal is not expressible). Use [`RelPath::root`]
    /// for the root itself.
    pub fn parse(raw: &str) -> Result<Self, RelPathError> {
        if raw.is_empty() {
            return Err(RelPathError { raw: raw.to_string() });
        }
        let mut segments = Vec::new();
        for segment in raw.split('/') {
            if segment.is_empty() || segment == "." || segment == ".." {
                return Err(RelPathError { raw: raw.to_string() });
            }
            segments.push(segment.to_string());
        }
        Ok(Self(segments))
    }

    /// Append one child segment, validating it like [`RelPath::parse`].
    pub fn child(&self, name: &str) -> Result<Self, RelPathError> {
        if name.is_empty() || name == "." || name == ".." {
            return Err(RelPathError { raw: name.to_string() });
        }
        let mut segments = self.0.clone();
        segments.push(name.to_string());
        Ok(Self(segments))
    }

    /// The segments, root first.
    pub fn segments(&self) -> &[String] {
        &self.0
    }

    /// True for [`RelPath::root`].
    pub fn is_root(&self) -> bool {
        self.0.is_empty()
    }

    /// The last segment (the entry name), or `None` for the root.
    pub fn file_name(&self) -> Option<&str> {
        self.0.last().map(String::as_str)
    }
}

impl Display for RelPath {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        if self.0.is_empty() {
            return f.write_str("/");
        }
        f.write_str(&self.0.join("/"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_is_empty_and_displays_as_slash() {
        let root = RelPath::root();
        assert!(root.is_root());
        assert_eq!(root.segments(), &[] as &[String]);
        assert_eq!(root.file_name(), None);
        assert_eq!(root.to_string(), "/");
    }

    #[test]
    fn parse_splits_segments() {
        let p = RelPath::parse("workspaces/vm-1/project.txt").unwrap();
        assert_eq!(p.segments(), &["workspaces", "vm-1", "project.txt"]);
        assert_eq!(p.file_name(), Some("project.txt"));
        assert_eq!(p.to_string(), "workspaces/vm-1/project.txt");
    }

    #[test]
    fn parse_rejects_empty_and_traversal() {
        for raw in ["", "/", "a//b", ".", "..", "a/.", "a/../b", "./a"] {
            assert!(RelPath::parse(raw).is_err(), "expected rejection: {raw:?}");
        }
    }

    #[test]
    fn child_validates_name() {
        let base = RelPath::parse("a/b").unwrap();
        assert_eq!(base.child("c").unwrap().to_string(), "a/b/c");
        assert!(base.child("..").is_err());
        assert!(base.child("").is_err());
        assert!(base.child(".").is_err());
    }

    #[test]
    fn ordering_is_deterministic() {
        let a = RelPath::parse("a/b").unwrap();
        let b = RelPath::parse("a/c").unwrap();
        assert!(a < b);
    }
}