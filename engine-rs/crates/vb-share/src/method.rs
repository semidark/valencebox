//! WebDAV method recognition and support classification.
//!
//! Sources:
//! - `nephele/dist/createServer.js` registers routes for exactly
//!   OPTIONS, GET, HEAD, PUT, DELETE, COPY, MOVE, MKCOL, LOCK, UNLOCK
//!   (Express method routes) plus PROPFIND/PROPPATCH via the `app.all`
//!   switch. Method matching is case-sensitive throughout (`app.get` only
//!   matches `GET`; the switch only matches the exact spellings), so a
//!   lowercase `get` falls into the default branch.
//! - `@nephele/adapter-file-system` `Adapter.getMethod(method)` is the
//!   default branch's dispatcher:
//!   - `POST` / `PATCH` → `MethodNotSupportedError` → **405**;
//!   - everything else → `MethodNotImplementedError` → **501**.
//!
//! LOCK/UNLOCK are routed but the product pins `locks: "disallow"` (see
//! [`crate::config::ShareAdapterPolicy`]): no DAV class-2 compliance is
//! advertised and the frozen guest's davfs2 runs with `use_locks 0`, so
//! LOCK/UNLOCK never arrive from the guest in practice.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebDavMethod {
    Options,
    Get,
    Head,
    Put,
    Delete,
    Copy,
    Move,
    Mkcol,
    Lock,
    Unlock,
    Propfind,
    Proppatch,
    /// Explicitly rejected with 405 by `Adapter.getMethod`.
    Post,
    Patch,
    /// Any other method token (case-sensitive: `"get"` lands here, not in
    /// [`WebDavMethod::Get`]).
    Other(String),
}

impl WebDavMethod {
    /// Case-sensitive exact match, mirroring the Express route table and the
    /// `app.all` switch in `createServer.js`.
    #[must_use]
    pub fn parse(token: &str) -> Self {
        match token {
            "OPTIONS" => Self::Options,
            "GET" => Self::Get,
            "HEAD" => Self::Head,
            "PUT" => Self::Put,
            "DELETE" => Self::Delete,
            "COPY" => Self::Copy,
            "MOVE" => Self::Move,
            "MKCOL" => Self::Mkcol,
            "LOCK" => Self::Lock,
            "UNLOCK" => Self::Unlock,
            "PROPFIND" => Self::Propfind,
            "PROPPATCH" => Self::Proppatch,
            "POST" => Self::Post,
            "PATCH" => Self::Patch,
            other => Self::Other(other.to_string()),
        }
    }

    /// The canonical wire spelling.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Options => "OPTIONS",
            Self::Get => "GET",
            Self::Head => "HEAD",
            Self::Put => "PUT",
            Self::Delete => "DELETE",
            Self::Copy => "COPY",
            Self::Move => "MOVE",
            Self::Mkcol => "MKCOL",
            Self::Lock => "LOCK",
            Self::Unlock => "UNLOCK",
            Self::Propfind => "PROPFIND",
            Self::Proppatch => "PROPPATCH",
            Self::Post => "POST",
            Self::Patch => "PATCH",
            Self::Other(s) => s,
        }
    }
}

impl std::fmt::Display for WebDavMethod {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How the server treats a method, per the source's dispatch chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MethodClass {
    /// Has a nephele route: handled by a method implementation (future
    /// resource layer) after auth + path policy.
    Routed,
    /// `Adapter.getMethod` → `MethodNotSupportedError` → 405 (`POST`, `PATCH`).
    Unsupported,
    /// `Adapter.getMethod` default → `MethodNotImplementedError` → 501.
    NotImplemented,
}

/// Classify a method exactly as the source stack would.
#[must_use]
pub fn classify(method: &WebDavMethod) -> MethodClass {
    match method {
        WebDavMethod::Options
        | WebDavMethod::Get
        | WebDavMethod::Head
        | WebDavMethod::Put
        | WebDavMethod::Delete
        | WebDavMethod::Copy
        | WebDavMethod::Move
        | WebDavMethod::Mkcol
        | WebDavMethod::Lock
        | WebDavMethod::Unlock
        | WebDavMethod::Propfind
        | WebDavMethod::Proppatch => MethodClass::Routed,
        WebDavMethod::Post | WebDavMethod::Patch => MethodClass::Unsupported,
        WebDavMethod::Other(_) => MethodClass::NotImplemented,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_exact_spellings() {
        for (token, expected) in [
            ("OPTIONS", WebDavMethod::Options),
            ("GET", WebDavMethod::Get),
            ("HEAD", WebDavMethod::Head),
            ("PUT", WebDavMethod::Put),
            ("DELETE", WebDavMethod::Delete),
            ("COPY", WebDavMethod::Copy),
            ("MOVE", WebDavMethod::Move),
            ("MKCOL", WebDavMethod::Mkcol),
            ("LOCK", WebDavMethod::Lock),
            ("UNLOCK", WebDavMethod::Unlock),
            ("PROPFIND", WebDavMethod::Propfind),
            ("PROPPATCH", WebDavMethod::Proppatch),
            ("POST", WebDavMethod::Post),
            ("PATCH", WebDavMethod::Patch),
        ] {
            assert_eq!(WebDavMethod::parse(token), expected, "token {token}");
            assert_eq!(expected.as_str(), token);
        }
    }

    #[test]
    fn parse_is_case_sensitive() {
        // Express routes and the app.all switch are case-sensitive, so
        // lowercase methods fall through to Adapter.getMethod → 501.
        assert_eq!(WebDavMethod::parse("get"), WebDavMethod::Other("get".into()));
        assert_eq!(WebDavMethod::parse("propfind"), WebDavMethod::Other("propfind".into()));
        assert_eq!(WebDavMethod::parse("Put"), WebDavMethod::Other("Put".into()));
    }

    #[test]
    fn classify_routed_set() {
        for method in [
            WebDavMethod::Options,
            WebDavMethod::Get,
            WebDavMethod::Head,
            WebDavMethod::Put,
            WebDavMethod::Delete,
            WebDavMethod::Copy,
            WebDavMethod::Move,
            WebDavMethod::Mkcol,
            WebDavMethod::Lock,
            WebDavMethod::Unlock,
            WebDavMethod::Propfind,
            WebDavMethod::Proppatch,
        ] {
            assert_eq!(classify(&method), MethodClass::Routed, "{method}");
        }
    }

    #[test]
    fn classify_post_patch_405() {
        assert_eq!(classify(&WebDavMethod::Post), MethodClass::Unsupported);
        assert_eq!(classify(&WebDavMethod::Patch), MethodClass::Unsupported);
    }

    #[test]
    fn classify_unknown_501() {
        assert_eq!(classify(&WebDavMethod::Other("FOO".into())), MethodClass::NotImplemented);
        assert_eq!(classify(&WebDavMethod::Other("SUBSCRIBE".into())), MethodClass::NotImplemented);
        // Lowercase spellings are "unknown" (case-sensitive matching).
        assert_eq!(classify(&WebDavMethod::parse("get")), MethodClass::NotImplemented);
    }
}
