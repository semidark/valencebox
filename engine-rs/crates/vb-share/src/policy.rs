//! Policy orchestration: auth → path → method, in the source's exact
//! middleware order.
//!
//! The order is not arbitrary — it is the `nephele/dist/createServer.js`
//! middleware chain, verified line by line:
//!
//! 1. `loadAuthenticator` / `loadAdapter` run `decodeURIComponent(request.path)`
//!    **before** authentication (so a malformed percent-escape fails
//!    pre-auth: the TS stack surfaces the unhandled `URIError` as 500; this
//!    policy fails closed to 400 — see [`ShareError::BadRequest`]).
//! 2. `authenticate` runs next and **skips `OPTIONS`**; every
//!    `UnauthorizedError` becomes 401 (any other error class becomes 403 or
//!    500 — the authenticator only throws `UnauthorizedError`, so only 401
//!    is reachable here). Auth therefore takes precedence over everything
//!    below except the pre-auth decode.
//! 3. `checkRequestPath` splits the **raw** (still encoded) `request.path`
//!    on `/` and refuses `..`/`.` segments with 400 `"Bad request."` — this
//!    is why raw traversal is rejected but `%2e%2e` slips past to the
//!    adapter's decode+clamp (see [`crate::path`]).
//! 4. Express routes dispatch the method; unrouted methods hit the
//!    `app.all` fallback → `adapter.getMethod` → `POST`/`PATCH` 405,
//!    everything else 501 (see [`crate::method`]).
//! 5. Inside the routed method: the `Depth` header policy (PROPFIND/COPY/
//!    LOCK, case-sensitive exact values) and then the adapter's
//!    decode+clamp normalization.
//!
//! Everything after step 2 is the *encoded* path until the adapter decodes;
//! this module preserves that raw-vs-encoded split exactly.
use crate::auth::{self, ShareUser};
use crate::config::ShareConfig;
use crate::error::ShareError;
use crate::method::{MethodClass, WebDavMethod, classify};
use crate::path::{self, NormalizedPath};
use crate::request::ParsedRequest;

/// The request data the policy layer needs, borrowed from a codec result
/// (or assembled by hand in tests).
///
/// `authorization` and `depth` are the *first* header values, matching
/// express `req.get(name)` (case-insensitive lookup, first wins).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PolicyRequest<'a> {
    pub method: WebDavMethod,
    /// The raw request target exactly as sent (path + optional query).
    pub target: &'a str,
    /// `Authorization` header value, if present.
    pub authorization: Option<&'a str>,
    /// `Depth` header value, if present (PROPFIND/COPY/LOCK semantics).
    pub depth: Option<&'a str>,
}

impl<'a> PolicyRequest<'a> {
    /// Adapt a fully parsed codec request.
    #[must_use]
    pub fn from_parsed(req: &'a ParsedRequest) -> Self {
        Self {
            method: req.method.clone(),
            target: &req.target,
            authorization: req.headers.get("Authorization"),
            depth: req.headers.get("Depth"),
        }
    }
}

/// The outcome of policy evaluation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PolicyOutcome {
    /// Passed every policy check. `user` is `None` for `OPTIONS` (the
    /// source's authenticate middleware skips it); `path` is the decoded,
    /// root-clamped target the future resource layer must use.
    Allowed {
        user: Option<ShareUser>,
        path: NormalizedPath,
    },
    /// Refused; carries the typed error (status + source error class).
    Refused(ShareError),
}

impl PolicyOutcome {
    #[must_use]
    pub fn is_allowed(&self) -> bool {
        matches!(self, Self::Allowed { .. })
    }

    /// The refusal status, if refused (mirrors [`ShareError::status`]).
    #[must_use]
    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Allowed { .. } => None,
            Self::Refused(err) => Some(err.status()),
        }
    }

    /// Split into the allowed parts or the refusal.
    pub fn into_parts(self) -> Result<(Option<ShareUser>, NormalizedPath), ShareError> {
        match self {
            Self::Allowed { user, path } => Ok((user, path)),
            Self::Refused(err) => Err(err),
        }
    }
}

/// Evaluate a request against the share policy.
///
/// See the module docs for the exact source-derived ordering. Returns
/// [`PolicyOutcome::Allowed`] only when the request is authenticated (or
/// `OPTIONS`), its raw path passed the dot-segment check, its method is
/// routed, and its `Depth` header (where applicable) is valid.
#[must_use]
pub fn evaluate(config: &ShareConfig, req: &PolicyRequest<'_>) -> PolicyOutcome {
    // Express `req.path` excludes the query (parseurl).
    let raw_path = path::split_query(req.target);

    // 1. Pre-auth decode validation (source: `decodeURIComponent(request.path)`
    //    in loadAuthenticator/loadAdapter). Malformed percent-encoding is a
    //    500 there (unhandled `URIError`); fail closed to 400 here.
    if let Err(err) = path::percent_decode(raw_path) {
        return PolicyOutcome::Refused(ShareError::BadRequest(err.message().to_string()));
    }

    // 2. Authentication — OPTIONS is exempt (createServer's authenticate
    //    middleware skips it). Every auth failure is a 401 with the
    //    authenticator's exact message.
    let user = if req.method == WebDavMethod::Options {
        None
    } else {
        match auth::authenticate(req.authorization, config) {
            Ok(user) => Some(user),
            Err(err) => {
                return PolicyOutcome::Refused(ShareError::Unauthorized(err.message().to_string()));
            }
        }
    };

    // 3. Raw dot-segment check (checkRequestPath) — AFTER auth, so a request
    //    with bad credentials AND raw traversal gets 401, not 400. Runs on
    //    the raw (encoded) path: `%2e%2e` passes and is clamped below.
    if let Err(err) = path::check_raw_segments(raw_path) {
        return PolicyOutcome::Refused(ShareError::BadRequest(err.message().to_string()));
    }

    // 4. Method dispatch (Express routes + app.all → adapter.getMethod).
    match classify(&req.method) {
        MethodClass::Unsupported => {
            return PolicyOutcome::Refused(ShareError::MethodNotSupported(
                "Method not supported.".to_string(),
            ));
        }
        MethodClass::NotImplemented => {
            return PolicyOutcome::Refused(ShareError::NotImplemented(
                "Method not implemented.".to_string(),
            ));
        }
        MethodClass::Routed => {}
    }

    // 5. Depth policy inside the routed method (exact, case-sensitive values;
    //    missing header defaults to "infinity" per the source).
    let depth = req.depth.unwrap_or("infinity");
    let depth_error = match req.method {
        WebDavMethod::Propfind if !matches!(depth, "0" | "1" | "infinity") => Some(
            ShareError::BadRequest("Depth header must be one of \"0\", \"1\", or \"infinity\".".to_string()),
        ),
        WebDavMethod::Copy if !matches!(depth, "0" | "infinity") => Some(ShareError::BadRequest(
            "Depth header must be one of \"0\", or \"infinity\".".to_string(),
        )),
        WebDavMethod::Lock if !matches!(depth, "0" | "infinity") => Some(ShareError::BadRequest(
            "Depth header, if present must be one of \"0\", or \"infinity\".".to_string(),
        )),
        _ => None,
    };
    if let Some(err) = depth_error {
        return PolicyOutcome::Refused(err);
    }

    // 6. Adapter normalization: decode + NUL check + clamp-to-root
    //    (urlToRelativePath + path.join). Percent-decoding cannot fail here
    //    (validated in step 1); NUL-after-decode is the only new failure.
    match path::normalize_target(raw_path) {
        Ok(normalized) => PolicyOutcome::Allowed { user, path: normalized },
        Err(err) => PolicyOutcome::Refused(ShareError::BadRequest(err.message().to_string())),
    }
}

/// The access class the oracle's `Adapter.isAuthorized` requires for a
/// method, before any (filesystem-backed) permission check. **Reference
/// data, not enforced policy** (W5-F10): nothing in the share crates calls
/// this function today — the actual check (uid/gid/mode walks over the share
/// root) is the adapter's job, not this crate's. It is kept because the
/// mapping is a single reviewed, compiled, total function: `required_access`
/// matches exhaustively, so a new `WebDavMethod` variant cannot enter the
/// system without an explicit class decision, and a reviewer can diff the
/// table against the source in one place instead of hunting through
/// handlers.
///
/// The oracle (`@nephele/adapter-file-system` `Adapter.isAuthorized`)
/// classifies by regex, then the HTTP router shapes what actually reaches
/// authorization:
/// - read (`r`): GET, HEAD, COPY, OPTIONS, PROPFIND — all dispatched here;
/// - write (`w`): POST, PUT, DELETE, MOVE, MKCOL, PROPPATCH, LOCK, UNLOCK —
///   POST is 'w' *by regex*, but the router 405s it before authorization
///   (the oracle's method table has no POST), so the effective class
///   [`AccessClass::Deny`] is what a service layer would see;
/// - execute (`x`): SEARCH — unreachable from this enum (no `Search`
///   variant; it arrives as `Other` → Deny), and the router 501s SEARCH
///   before authorization;
/// - anything else (`'u'`): denied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccessClass {
    Read,
    Write,
    Execute,
    /// Unknown or router-rejected-before-authorization method (the source's
    /// `'u'` fallback → `false`, plus POST/PATCH/SEARCH-class shapes that
    /// never arrive). POST/PATCH/unknown never reach authorization in
    /// practice (405/501 first), but the mapping is total so the future
    /// service can rely on it. `Execute` is never produced today: SEARCH
    /// exists only as the doc-level class above.
    Deny,
}

#[must_use]
pub fn required_access(method: &WebDavMethod) -> AccessClass {
    match method {
        WebDavMethod::Get | WebDavMethod::Head | WebDavMethod::Copy | WebDavMethod::Options
        | WebDavMethod::Propfind => AccessClass::Read,
        WebDavMethod::Put | WebDavMethod::Delete | WebDavMethod::Move | WebDavMethod::Mkcol
        | WebDavMethod::Proppatch | WebDavMethod::Lock | WebDavMethod::Unlock => AccessClass::Write,
        WebDavMethod::Post | WebDavMethod::Patch | WebDavMethod::Other(_) => AccessClass::Deny,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::basic_authorization_value;
    use crate::config::ShareToken;
    use crate::request::parse_request;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";
    /// `Basic base64("valence:" + TOKEN)` — verified against Node
    /// (`Buffer.from(...).toString("base64")`), so tests can borrow it as a
    /// `'static` str without owning a temporary.
    const AUTH_HEADER: &str = "Basic dmFsZW5jZTowMTIzNDU2Nzg5YWJjZGVmMDEyMzQ1Njc4OWFiY2RlZg==";

    fn config() -> ShareConfig {
        ShareConfig::new(8081, ShareToken::parse(TOKEN).expect("fixture token"))
    }

    fn auth_header() -> String {
        basic_authorization_value("valence", TOKEN)
    }

    fn req<'a>(
        method: &str,
        target: &'a str,
        authorization: Option<&'a str>,
        depth: Option<&'a str>,
    ) -> PolicyRequest<'a> {
        PolicyRequest {
            method: WebDavMethod::parse(method),
            target,
            authorization,
            depth,
        }
    }

    fn get(target: &str) -> PolicyRequest<'_> {
        req("GET", target, Some(AUTH_HEADER), None)
    }

    fn segs(outcome: &PolicyOutcome) -> Vec<String> {
        match outcome {
            PolicyOutcome::Allowed { path, .. } => path.segments().to_vec(),
            other => panic!("expected Allowed, got {other:?}"),
        }
    }

    // ---- happy paths ----

    #[test]
    fn authenticated_get_is_allowed_with_user_and_clamped_path() {
        let outcome = evaluate(&config(), &get("/subdir/file.txt"));
        let (user, path) = outcome.into_parts().expect("allowed");
        let user = user.expect("non-OPTIONS carries the user");
        assert_eq!(user.username, "valence");
        assert_eq!(path.segments(), ["subdir", "file.txt"]);
    }

    #[test]
    fn root_target_is_allowed() {
        let outcome = evaluate(&config(), &get("/"));
        let (_, path) = outcome.into_parts().expect("allowed");
        assert!(path.is_root());
        assert_eq!(path.to_url_path(), "/");
    }

    #[test]
    fn query_is_stripped_before_every_check() {
        let outcome = evaluate(&config(), &get("/file.txt?x=1&y=../nope"));
        assert_eq!(segs(&outcome), ["file.txt"]);
    }

    // ---- auth precedence over path/method policy ----

    #[test]
    fn missing_auth_is_401_before_path_and_method_checks() {
        // No credentials at all → 401 even though the path is also bad.
        let outcome = evaluate(&config(), &req("GET", "/../x", None, None));
        assert_eq!(outcome.status(), Some(401));
        let err = outcome.into_parts().expect_err("refused");
        assert_eq!(err.message(), "You must authenticate to access this server.");
        assert_eq!(err.www_authenticate(), Some(crate::auth::WWW_AUTHENTICATE_HEADER));
    }

    #[test]
    fn bad_credentials_beat_raw_traversal_400() {
        // Auth runs before checkRequestPath: wrong password + raw ".." → 401.
        let wrong = basic_authorization_value("valence", "deadbeef".repeat(4).as_str());
        let outcome = evaluate(&config(), &req("GET", "/../escape.txt", Some(&wrong), None));
        assert_eq!(outcome.status(), Some(401));
    }

    #[test]
    fn malformed_percent_is_pre_auth_400_even_with_bad_credentials() {
        // loadAuthenticator decodes BEFORE authenticate: malformed
        // percent-encoding fails first (source: 500; policy: fail-closed 400).
        let wrong = basic_authorization_value("mallory", "x");
        let outcome = evaluate(&config(), &req("GET", "/%zz", Some(&wrong), None));
        assert_eq!(outcome.status(), Some(400));
    }

    #[test]
    fn options_is_auth_exempt() {
        // davfs2 probes with OPTIONS before it has credentials.
        let outcome = evaluate(&config(), &req("OPTIONS", "/", None, None));
        let (user, _) = outcome.into_parts().expect("allowed");
        assert!(user.is_none(), "OPTIONS skips authentication");
    }

    #[test]
    fn options_with_malformed_percent_still_fails_pre_auth() {
        // The OPTIONS exemption lives in the authenticate middleware, which
        // runs AFTER loadAuthenticator's decodeURIComponent.
        let outcome = evaluate(&config(), &req("OPTIONS", "/%ff", None, None));
        assert_eq!(outcome.status(), Some(400));
    }

    #[test]
    fn digest_and_bearer_fail_closed_401() {
        let outcome = evaluate(
            &config(),
            &req("GET", "/", Some("Digest username=\"valence\", nonce=\"n\", response=\"r\""), None),
        );
        assert_eq!(outcome.status(), Some(401));
        let err = outcome.into_parts().expect_err("refused");
        assert_eq!(err.message(), "Digest authentication is not supported on this server.");

        let outcome = evaluate(&config(), &req("GET", "/", Some("Bearer tok"), None));
        assert_eq!(outcome.status(), Some(401));
        let err = outcome.into_parts().expect_err("refused");
        assert_eq!(err.message(), "You must authenticate to access this server.");
    }

    // ---- raw vs encoded traversal ----

    #[test]
    fn raw_dot_segments_are_400_after_auth() {
        for target in ["/../vb-escape-target.txt", "/.", "/a/./b", "/subdir/../../x"] {
            let outcome = evaluate(&config(), &get(target));
            assert_eq!(outcome.status(), Some(400), "target {target}");
            let err = outcome.into_parts().expect_err("refused");
            assert_eq!(err.message(), "Bad request.");
            assert_eq!(err.source_variant(), "BadRequestError");
        }
    }

    #[test]
    fn encoded_traversal_is_decoded_and_clamped_to_root() {
        // share.test.ts's security property: nothing escapes the root.
        let outcome = evaluate(&config(), &get("/..%2Fvb-escape-target.txt"));
        assert_eq!(segs(&outcome), ["vb-escape-target.txt"]);

        let outcome = evaluate(&config(), &get("/%2e%2e/vb-escape-target.txt"));
        assert_eq!(segs(&outcome), ["vb-escape-target.txt"]);

        let outcome = evaluate(&config(), &get("/..%2f..%2fetc/passwd"));
        assert_eq!(segs(&outcome), ["etc", "passwd"]);
    }

    #[test]
    fn encoded_percent_of_dot_dot_slash_passes_raw_check() {
        // %2F is not a raw separator, so checkRequestPath passes; the decoded
        // '/' then acts as a separator in normalization.
        let outcome = evaluate(&config(), &get("/foo/%2E%2E%2Fbar"));
        assert_eq!(segs(&outcome), ["bar"]);
    }

    #[test]
    fn nul_after_decode_is_400() {
        let outcome = evaluate(&config(), &get("/a%00b"));
        assert_eq!(outcome.status(), Some(400));
    }

    #[test]
    fn non_origin_form_target_is_400() {
        // davfs2 always sends origin-form; everything else is fail-closed.
        for target in ["http://host/x", "*", ""] {
            let outcome = evaluate(&config(), &req("GET", target, Some(AUTH_HEADER), None));
            assert_eq!(outcome.status(), Some(400), "target {target:?}");
        }
    }

    // ---- method classification ----

    #[test]
    fn post_and_patch_are_405() {
        for method in ["POST", "PATCH"] {
            let outcome = evaluate(&config(), &req(method, "/x", Some(AUTH_HEADER), None));
            assert_eq!(outcome.status(), Some(405), "{method}");
            let err = outcome.into_parts().expect_err("refused");
            assert_eq!(err.source_variant(), "MethodNotSupportedError");
            assert_eq!(err.message(), "Method not supported.");
        }
    }

    #[test]
    fn unknown_and_lowercase_methods_are_501() {
        for method in ["FOO", "SUBSCRIBE", "get", "propfind", "Put"] {
            let outcome = evaluate(&config(), &req(method, "/x", Some(AUTH_HEADER), None));
            assert_eq!(outcome.status(), Some(501), "{method}");
            let err = outcome.into_parts().expect_err("refused");
            assert_eq!(err.source_variant(), "MethodNotImplementedError");
            assert_eq!(err.message(), "Method not implemented.");
        }
    }

    #[test]
    fn routed_methods_pass_policy() {
        for method in ["OPTIONS", "GET", "HEAD", "PUT", "DELETE", "COPY", "MOVE", "MKCOL", "LOCK", "UNLOCK", "PROPFIND", "PROPPATCH"] {
            // Each method gets a Depth value valid under its own rules
            // (PROPFIND: 0/1/infinity; COPY & LOCK: 0/infinity).
            let depth = match method {
                "PROPFIND" => Some("1"),
                "COPY" => Some("0"),
                "LOCK" => Some("infinity"),
                _ => None,
            };
            let outcome = evaluate(&config(), &req(method, "/x", Some(AUTH_HEADER), depth));
            assert!(outcome.is_allowed(), "{method} should pass policy: {outcome:?}");
        }
    }

    #[test]
    fn path_check_runs_before_method_dispatch() {
        // checkRequestPath is middleware before routing: POST to a raw
        // traversal target is 400, not 405.
        let outcome = evaluate(&config(), &req("POST", "/../x", Some(AUTH_HEADER), None));
        assert_eq!(outcome.status(), Some(400));
        // Unknown method to a raw traversal target is 400, not 501.
        let outcome = evaluate(&config(), &req("FOO", "/../x", Some(AUTH_HEADER), None));
        assert_eq!(outcome.status(), Some(400));
    }

    // ---- Depth policy ----

    #[test]
    fn propfind_depth_rules() {
        for depth in [None, Some("0"), Some("1"), Some("infinity")] {
            let outcome = evaluate(&config(), &req("PROPFIND", "/", Some(AUTH_HEADER), depth));
            assert!(outcome.is_allowed(), "depth {depth:?}: {outcome:?}");
        }
        for depth in [Some("2"), Some("INFINITY"), Some("0,1"), Some(""), Some(" 1")] {
            let outcome = evaluate(&config(), &req("PROPFIND", "/", Some(AUTH_HEADER), depth));
            assert_eq!(outcome.status(), Some(400), "depth {depth:?}");
            let err = outcome.into_parts().expect_err("refused");
            assert_eq!(err.message(), "Depth header must be one of \"0\", \"1\", or \"infinity\".");
        }
    }

    #[test]
    fn copy_depth_rules() {
        for depth in [None, Some("0"), Some("infinity")] {
            let outcome = evaluate(&config(), &req("COPY", "/a", Some(AUTH_HEADER), depth));
            assert!(outcome.is_allowed(), "depth {depth:?}");
        }
        let outcome = evaluate(&config(), &req("COPY", "/a", Some(AUTH_HEADER), Some("1")));
        assert_eq!(outcome.status(), Some(400));
        let err = outcome.into_parts().expect_err("refused");
        assert_eq!(err.message(), "Depth header must be one of \"0\", or \"infinity\".");
    }

    #[test]
    fn lock_depth_rules() {
        // LOCK is routed (locks are merely disallowed at the persistence
        // layer); its Depth check still applies.
        for depth in [None, Some("0"), Some("infinity")] {
            let outcome = evaluate(&config(), &req("LOCK", "/a", Some(AUTH_HEADER), depth));
            assert!(outcome.is_allowed(), "depth {depth:?}");
        }
        let outcome = evaluate(&config(), &req("LOCK", "/a", Some(AUTH_HEADER), Some("1")));
        assert_eq!(outcome.status(), Some(400));
        let err = outcome.into_parts().expect_err("refused");
        assert_eq!(err.message(), "Depth header, if present must be one of \"0\", or \"infinity\".");
    }

    #[test]
    fn depth_is_ignored_by_methods_without_depth_semantics() {
        // GET/PUT/DELETE/MOVE/MKCOL/PROPPATCH/UNLOCK never read Depth.
        for method in ["GET", "PUT", "DELETE", "MOVE", "MKCOL", "PROPPATCH", "UNLOCK", "HEAD"] {
            let outcome = evaluate(&config(), &req(method, "/x", Some(AUTH_HEADER), Some("banana")));
            assert!(outcome.is_allowed(), "{method}: {outcome:?}");
        }
    }

    #[test]
    fn unsupported_methods_are_classified_before_depth_checks() {
        // POST has no Depth policy; dispatch (405) happens first anyway.
        let outcome = evaluate(&config(), &req("POST", "/x", Some(AUTH_HEADER), Some("banana")));
        assert_eq!(outcome.status(), Some(405));
    }

    // ---- access-class reference mapping ----

    #[test]
    fn required_access_matches_adapter_is_authorized() {
        for method in ["GET", "HEAD", "COPY", "OPTIONS", "PROPFIND"] {
            assert_eq!(required_access(&WebDavMethod::parse(method)), AccessClass::Read, "{method}");
        }
        for method in ["PUT", "DELETE", "MOVE", "MKCOL", "PROPPATCH", "LOCK", "UNLOCK"] {
            assert_eq!(required_access(&WebDavMethod::parse(method)), AccessClass::Write, "{method}");
        }
        for method in ["POST", "PATCH", "FOO", "get", "SEARCH"] {
            assert_eq!(required_access(&WebDavMethod::parse(method)), AccessClass::Deny, "{method}");
        }
    }

    #[test]
    fn required_access_pins_every_method_variant_directly() {
        // W5-F10: the mapping is reference data for a future service layer.
        // Pin every variant by construction (not via `parse`, so a parse
        // regression cannot mask a flipped class) against the doc contract:
        // read = GET/HEAD/COPY/OPTIONS/PROPFIND, write = PUT/DELETE/MOVE/
        // MKCOL/PROPPATCH/LOCK/UNLOCK, everything else — including SEARCH,
        // the oracle's execute (`x`) class, which arrives as `Other` and is
        // Denied (the router 501s it before authorization) — is Deny.
        use AccessClass::{Deny, Read, Write};
        let cases = [
            (WebDavMethod::Options, Read),
            (WebDavMethod::Get, Read),
            (WebDavMethod::Head, Read),
            (WebDavMethod::Copy, Read),
            (WebDavMethod::Propfind, Read),
            (WebDavMethod::Put, Write),
            (WebDavMethod::Delete, Write),
            (WebDavMethod::Move, Write),
            (WebDavMethod::Mkcol, Write),
            (WebDavMethod::Proppatch, Write),
            (WebDavMethod::Lock, Write),
            (WebDavMethod::Unlock, Write),
            (WebDavMethod::Post, Deny),
            (WebDavMethod::Patch, Deny),
            (WebDavMethod::Other("SEARCH".to_string()), Deny),
            (WebDavMethod::Other("get".to_string()), Deny),
        ];
        for (method, expected) in cases {
            assert_eq!(required_access(&method), expected, "{method:?}");
        }
    }

    // ---- codec integration (transport independence end to end) ----

    #[test]
    fn parsed_request_flows_into_policy() {
        let input = format!(
            "PROPFIND /dir/ HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: {}\r\nDepth: 1\r\n\r\n",
            auth_header()
        );
        let parsed = parse_request(input.as_bytes()).expect("parses");
        let outcome = evaluate(&config(), &PolicyRequest::from_parsed(&parsed));
        let (user, path) = outcome.into_parts().expect("allowed");
        assert_eq!(user.expect("user").username, "valence");
        assert_eq!(path.segments(), ["dir"]);
    }

    #[test]
    fn parsed_put_with_body_and_auth_flows_into_policy() {
        let input = format!(
            "PUT /newfile.txt HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: {}\r\nContent-Length: 14\r\n\r\nsynced content",
            auth_header()
        );
        let parsed = parse_request(input.as_bytes()).expect("parses");
        let outcome = evaluate(&config(), &PolicyRequest::from_parsed(&parsed));
        let (_, path) = outcome.into_parts().expect("allowed");
        assert_eq!(path.segments(), ["newfile.txt"]);
        assert_eq!(parsed.body, b"synced content");
    }

    #[test]
    fn unauthenticated_wire_request_is_401_with_www_authenticate() {
        // The exact guest-side failure mode without credentials: davfs2's
        // first request gets 401 + the challenge.
        let input = "GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n";
        let parsed = parse_request(input.as_bytes()).expect("parses");
        let outcome = evaluate(&config(), &PolicyRequest::from_parsed(&parsed));
        assert_eq!(outcome.status(), Some(401));
        let err = outcome.into_parts().expect_err("refused");
        assert_eq!(err.message(), "You must authenticate to access this server.");
        assert_eq!(err.www_authenticate(), Some("Basic realm=\"ValenceBox Workspace\", charset=\"UTF-8\""));
    }
}