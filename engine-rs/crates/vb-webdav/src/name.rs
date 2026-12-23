//! Namespace-qualified names, with the oracle's exact key conventions.
//!
//! The oracle (`Method.parseXml`/`renderXml`) collapses every element in the
//! `DAV:` namespace to its **bare local name** (`getlastmodified`), while
//! elements in any other namespace become `uri%%local` keys (e.g.
//! `LCGDM:%%mode`). [`QName`] models that pair and reproduces both spellings
//! so later integration with vb-sharefs/vb-share property lookups lines up.
//! Whether a name is "the DAV one" is [`QName::is_dav`]: namespace `Some("DAV:")`
//! *or* `None` — `None` is how an unprefixed element with no default `xmlns`
//! parses, and per the crate docs that is accepted as `DAV:` (tolerance).
/// The WebDAV XML namespace (RFC 4918).
pub const DAV_NAMESPACE: &str = "DAV:";

/// Separator the oracle uses for non-DAV element keys (`uri%%local`).
const ORACLE_SEP: &str = "%%";

/// A namespace-qualified WebDAV element/property name.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct QName {
    /// The namespace URI; `None` = no namespace (accepted as `DAV:`).
    pub namespace: Option<String>,
    /// The local (prefix-stripped) name.
    pub local: String,
}

impl QName {
    /// A `DAV:`-namespaced name.
    #[must_use]
    pub fn in_dav(local: impl Into<String>) -> Self {
        Self {
            namespace: Some(DAV_NAMESPACE.to_string()),
            local: local.into(),
        }
    }

    /// A name with an explicit (non-DAV) namespace URI.
    #[must_use]
    pub fn in_ns(namespace: impl Into<String>, local: impl Into<String>) -> Self {
        Self {
            namespace: Some(namespace.into()),
            local: local.into(),
        }
    }

    /// A name with no namespace at all (`None` — tolerated as `DAV:`).
    #[must_use]
    pub fn in_no_namespace(local: impl Into<String>) -> Self {
        Self {
            namespace: None,
            local: local.into(),
        }
    }

    /// True when this name belongs to `DAV:` (or has no namespace, which this
    /// codec tolerates as `DAV:` for request-level elements).
    #[must_use]
    pub fn is_dav(&self) -> bool {
        match &self.namespace {
            None => true,
            Some(uri) => uri == DAV_NAMESPACE,
        }
    }

    /// The oracle's element key: bare local name for `DAV:`, `uri%%local`
    /// otherwise (`parseXml` in `Methods/Method.js`).
    #[must_use]
    pub fn oracle_key(&self) -> String {
        if self.is_dav() {
            self.local.clone()
        } else {
            // `is_dav` guarantees the namespace is present and non-DAV here.
            let uri = self.namespace.as_deref().unwrap_or(DAV_NAMESPACE);
            format!("{uri}{ORACLE_SEP}{}", self.local)
        }
    }

    /// Parse an oracle element key: bare `name` → `DAV:name`; `uri%%local`
    /// → the pair. Inverse of [`QName::oracle_key`].
    #[must_use]
    pub fn from_oracle_key(key: &str) -> Self {
        match key.split_once(ORACLE_SEP) {
            Some((uri, local)) => Self {
                namespace: Some(uri.to_string()),
                local: local.to_string(),
            },
            None => Self {
                namespace: None,
                local: key.to_string(),
            },
        }
    }
}

impl std::fmt::Display for QName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.oracle_key())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dav_names_bare_in_oracle_convention() {
        let lm = QName::in_dav("getlastmodified");
        assert!(lm.is_dav());
        assert_eq!(lm.oracle_key(), "getlastmodified");
        assert_eq!(lm.namespace.as_deref(), Some(DAV_NAMESPACE));
    }

    #[test]
    fn no_namespace_tolerated_as_dav() {
        let bare = QName::in_no_namespace("resourcetype");
        assert!(bare.is_dav());
        assert_eq!(bare.oracle_key(), "resourcetype");
    }

    #[test]
    fn foreign_namespace_uses_uri_sep_local() {
        let mode = QName::in_ns("LCGDM:", "mode");
        assert!(!mode.is_dav());
        assert_eq!(mode.oracle_key(), "LCGDM:%%mode");
    }

    #[test]
    fn oracle_key_round_trip() {
        for key in ["getlastmodified", "displayname", "LCGDM:%%mode", "urn:x%%y", "a%%b%%c"] {
            assert_eq!(QName::from_oracle_key(key).oracle_key(), key, "key {key}");
        }
        // Bare keys round-trip as no-namespace (→ DAV:tolerated).
        assert_eq!(QName::from_oracle_key("foo"), QName::in_no_namespace("foo"));
    }
}
