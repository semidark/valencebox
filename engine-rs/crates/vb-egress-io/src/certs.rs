//! MITM CA + leaf certificate generation — the `ensureMitmCa` /
//! `ensureLeafCertificate` ports (`sandbox/src/core/egress-proxy.ts`),
//! including the on-disk persistence contract.
//!
//! **Parameter seam**: every certificate-generation parameter choice lives
//! in this module (a one-line algorithm tweak for key size, validity,
//! extensions, …): **ECDSA P-256 keys** (rcgen `PKCS_ECDSA_P256_SHA256`,
//! `ecdsa-with-SHA256`) for both the CA and leaves, a 3650-day CA validity
//! (TS `notAfterDate`), the DN values ("ValenceBox MITM CA" / "ValenceBox" /
//! the normalized host CN), the extension sets (basicConstraints + keyUsage
//! for the CA; basicConstraints + keyUsage + extKeyUsage serverAuth + SAN
//! for leaves) and the SAN shape (IP literal ⇒ IP SAN, anything else ⇒ DNS
//! SAN — TS `isIpAddress`). `KeyUsagePurpose::KeyEncipherment` on leaves is
//! retained for oracle (RSA-era) parity and is inert on ECDSA keys.
//!
//! **The key algorithm is pinned explicitly** (`generate_for(&PKCS_ECDSA_P256_SHA256)`)
//! instead of relying on rcgen's unpinned `KeyPair::generate()` default,
//! per the frozen-guest trust spike `docs/spike-mitm-ca-trust/RESULTS.md`
//! (§5 recommendation): (a) determinism — the CA persists across restarts
//! (NET-02), and a change of rcgen's default algorithm on a dependency bump
//! must not silently change the persisted CA's key type; (b) P-256 is the
//! broadest-compatibility leaf curve, proven trusted by the freeze's
//! OpenSSL 3.0.13 (spike rows 2/4/6). The spike also PASSed the rcgen
//! default (ECDSA P-384) and needs no `prefer-post-quantum` relaxation;
//! TLS config keeps rustls defaults. This spike proves cert-chain
//! trust/interop only, not MITM security posture (unaudited;
//! sandbox/HARDENING.md).
//!
//! Persistence mirrors the oracle exactly, hardened per the pre-merge
//! review (H-06/H-07, docs/REVIEW-2026-12-28-pre-merge.md):
//! - `<caDir>/mitm-ca-cert.pem` (0644) + `<caDir>/mitm-ca-key.pem` (0600),
//!   dir 0700; both present AND a mutually consistent pair ⇒ reload (reuse
//!   across restarts), else generate once under an exclusive flock;
//! - `<caDir>/certs/<sha256(normalizedHost)>.pem` (0644) + `.key` (0600),
//!   dir 0700; both present, pair-consistent AND inside the current leaf
//!   validity window ⇒ reload (the stable-CA leaf cache), else regenerate
//!   (in-flight deduplicated per host).
//!
//! All writes are atomic: content lands in a unique temp file in the same
//! directory, created with `create_new` and the final permission bits at
//! open (no default-umask window), fsynced, then renamed into place
//! (atomic on POSIX). CA creation is additionally serialised across
//! processes with an exclusive flock on `<caDir>/.ca.lock` (the same safe
//! `fs2` pattern as the vb-workerd worker lock, H-18). A parseable but
//! mismatched `.pem`/`.key` pair — the torn-write failure mode of the
//! pre-fix `fs::write` path — is detected and regenerated, never reused.
//!
//! Load failures on existing files are hard errors (fail-closed: silently
//! regenerating a CA would invalidate every previously issued leaf); only
//! an *inconsistent or out-of-window cache entry* is regenerated (a leaf
//! is rebuildable, a broken pair is unusable either way).

use std::collections::HashMap;
use std::io::{self, BufReader};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use rcgen::{
    date_time_ymd, BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa,
    Issuer, KeyPair, KeyUsagePurpose, PublicKeyData, SanType, PKCS_ECDSA_P256_SHA256,
};
use vb_egress::host::normalize_host;

/// CA validity length, days since not-before (TS `3650 * 24 * 60 * 60 * 1000`).
const MITM_CA_VALIDITY_DAYS: i64 = 3650;

/// Leaf validity window (H-07): `not_before = now − 1 day`,
/// `not_after = now + 365 days` — inside the CA/B Forum 398-day ceiling,
/// comfortably inside 32-bit `time_t`, and day-granular (UTC midnight
/// bounds, like the CA window). Cached leaves outside the window
/// regenerate instead of being reused.
const LEAF_NOT_BEFORE_SKEW_DAYS: i64 = 1;
const LEAF_VALIDITY_DAYS: i64 = 365;
const DAY_SECS: i64 = 86_400;

/// A loaded/generated MITM CA, ready for leaf issuance. The key pair is
/// shared through an `Arc` (rcgen `KeyPair` is not `Clone`; concurrent leaf
/// issuance only reads the CA key). The on-disk layout is the caller's
/// contract: `<caDir>/mitm-ca-cert.pem` + `mitm-ca-key.pem`.
#[derive(Clone)]
pub(crate) struct MitmCa {
    key_pair: Arc<KeyPair>,
    /// The CA certificate DER (H-04): the AKI/SKI issuer check on cached
    /// leaves must compare against the CURRENT CA certificate, not just the
    /// key — a rotated CA mints a new key with the SAME fixed DN.
    cert_der: Vec<u8>,
}

/// Issued leaf material for one normalized host (DER forms ready for
/// `rustls` on the intercepting side).
#[derive(Clone)]
pub(crate) struct LeafMaterial {
    pub(crate) cert_der: Vec<u8>,
    /// PKCS#8 private key DER.
    pub(crate) key_der: Vec<u8>,
}

/// Load, or generate on first run, the per-proxy MITM CA under `ca_dir`.
/// Mirrors `ensureMitmCa`: reuse when both files exist and form a
/// consistent pair, otherwise generate once and persist. H-06: creation is
/// serialised in-process (per-dir lock) and cross-process (exclusive flock
/// on `<ca_dir>/.ca.lock`), writes are atomic temp+rename, and a
/// parseable-but-mismatched pair is regenerated, never reused.
pub(crate) fn ensure_ca(ca_dir: &Path) -> io::Result<MitmCa> {
    std::fs::create_dir_all(ca_dir)?;
    chmod(ca_dir, 0o700)?;
    let cert_path = ca_dir.join("mitm-ca-cert.pem");
    let key_path = ca_dir.join("mitm-ca-key.pem");
    let lock_key = format!("ca:{}", ca_dir.display());
    run_generated(lock_key, || {
        // Cross-process serialisation: only one creator may run the
        // generate + persist + reload sequence. Pre-fix, two racing
        // workers interleaved `fs::write` calls and permanently mismatched
        // the .pem/.key pair. The flock is taken INSIDE the process lock:
        // two fds for the same file conflict under flock(2), so a second
        // thread in this process would otherwise deadlock on itself.
        let _flock = dir_flock(ca_dir, "ca")?;
        // Double-checked load: the flock owner may have finished while we
        // waited. `try_load_ca` returns `Ok(None)` only for a parseable
        // but inconsistent pair (torn write) — which is regenerated below.
        if cert_path.is_file() && key_path.is_file() {
            if let Some(ca) = try_load_ca(&cert_path, &key_path)? {
                return Ok(ca);
            }
        }
        // Parameter seam: the CA key is ECDSA P-256, pinned explicitly for
        // determinism across rcgen upgrades (the CA persists across restarts;
        // spike-trusted by the frozen guest — docs/spike-mitm-ca-trust/RESULTS.md).
        let key_pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).map_err(io_error)?;
        let mut params = ca_dn_params();
        let ((nb_y, nb_mo, nb_d), (na_y, na_mo, na_d)) = ca_validity();
        params.not_before = date_time_ymd(nb_y, nb_mo, nb_d);
        params.not_after = date_time_ymd(na_y, na_mo, na_d);
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        let cert = params.self_signed(&key_pair).map_err(io_error)?;
        // Key first, cert second: if the process dies between the two
        // renames, the next load's pair check detects the mismatch and
        // regenerates under the flock (self-heal, H-06).
        write_private(&key_path, key_pair.serialize_pem().as_bytes())?;
        write_public(&cert_path, cert.pem().as_bytes())?;
        // Reload the persisted pair instead of returning the in-memory
        // one: the returned CA is exactly what is on disk, and the pair
        // check runs once more as the final guard.
        try_load_ca(&cert_path, &key_path)?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "freshly written CA failed the pair check",
            )
        })
    })
}

/// Load the CA pair when it is present AND consistent: both halves parse
/// and the certificate's embedded public key equals the private key's
/// public half (torn-write detection, H-06). `Ok(None)` = files exist but
/// the pair does not match — the caller regenerates under the creation
/// lock. `Err` = unreadable/corrupt files (fail-closed hard error).
fn try_load_ca(cert_path: &Path, key_path: &Path) -> io::Result<Option<MitmCa>> {
    let key_pair = load_key_pair(key_path)?;
    let cert_der = load_cert_der(cert_path)?;
    if !cert_matches_key(&cert_der, &key_pair) {
        return Ok(None);
    }
    Ok(Some(MitmCa { key_pair: Arc::new(key_pair), cert_der }))
}

/// First certificate in a PEM file as DER; `InvalidData` when none.
fn load_cert_der(cert_path: &Path) -> io::Result<Vec<u8>> {
    let pem = std::fs::read_to_string(cert_path)?;
    let mut cursor = BufReader::new(pem.as_bytes());
    let der = rustls_pemfile::certs(&mut cursor)
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "PEM contains no certificate"))??;
    Ok(der.as_ref().to_vec())
}

/// Does the certificate's embedded public key equal the key pair's public
/// half? (SPKI subject-key byte comparison; ECDSA P-256 point encodings
/// are canonical, so byte equality is key equality.) The pair check that
/// turns a torn `.pem`/`.key` write into a regeneration instead of a
/// silently broken CA/leaf (H-06).
fn cert_matches_key(cert_der: &[u8], key_pair: &KeyPair) -> bool {
    let Ok((_, cert)) = x509_parser::parse_x509_certificate(cert_der) else {
        return false;
    };
    let Ok(spki) = rcgen::SubjectPublicKeyInfo::from_der(cert.public_key().raw) else {
        return false;
    };
    spki.der_bytes() == key_pair.public_key_raw()
}

/// Load-or-generate the leaf for `host`, cached under `certs/` keyed by
/// `sha256(normalizeHost(host))`. Mirrors `ensureLeafCertificate`.
///
/// H-06: in-flight dedup — concurrent callers for the same host share one
/// generation and one on-disk write (the per-host process lock below); the
/// losers reload the winner's files, so every caller receives identical
/// material. H-04: the same serialisation is enforced across processes
/// with a flock on the shared `certs/` dir (one cache dir is shared by
/// every VM worker). H-07: the leaf's validity window is `[now − 1d,
/// now + 365d]` and a cached entry outside the current window (expired,
/// future-dated, or a pre-fix 1975→4096 leaf), signed by a rotated CA, or
/// corrupt regenerates instead of being reused.
pub(crate) fn generate_leaf(host: &str, ca: &MitmCa, cache_dir: &Path) -> io::Result<LeafMaterial> {
    std::fs::create_dir_all(cache_dir)?;
    chmod(cache_dir, 0o700)?;
    let normalized = normalize_host(host);
    let hash = vb_hash::sha256_hex(normalized.as_bytes());
    let cert_path = cache_dir.join(format!("{hash}.pem"));
    let key_path = cache_dir.join(format!("{hash}.key"));
    // Per-host in-flight dedup: parallel HTTPS connections for the same
    // host (each a std::thread ahead of a key generation) serialize here;
    // the losers re-check the on-disk cache and reload instead of racing a
    // second generation + write.
    let lock_key = format!("leaf:{hash}");
    run_generated(lock_key, || {
        // H-04: cross-process serialisation — the certs/ dir is shared
        // across every VM worker on the host, and two processes would
        // otherwise interleave generate+rename and hand back mismatched
        // pairs (the CA path's H-06 fix, applied to leaves). The flock is
        // taken INSIDE the per-host process lock: two fds for the same
        // file conflict under flock(2), so a second thread in this process
        // would otherwise deadlock on itself.
        let _flock = dir_flock(cache_dir, "leaf")?;
        if cert_path.is_file() && key_path.is_file() {
            // `try_load_leaf` returns `Ok(None)` for an out-of-window,
            // wrong-CA, or unreadable cache entry — regenerate it below.
            if let Some(material) = try_load_leaf(&cert_path, &key_path, ca)? {
                return Ok(material);
            }
        }
        let (key_pair, cert) = issue_leaf(&normalized, ca, leaf_validity())?;
        write_private(&key_path, key_pair.serialize_pem().as_bytes())?;
        write_public(&cert_path, cert.pem().as_bytes())?;
        // Reload: the returned material is the persisted pair (the single
        // source of truth; on-disk wins over in-memory), and the window +
        // pair checks run once more as the final guard.
        try_load_leaf(&cert_path, &key_path, ca)?.ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "freshly written leaf failed the cache check")
        })
    })
}

/// Load a cached leaf entry ONLY when it is reusable (H-06/H-07/H-04): it
/// must parse, the certificate's validity window must be inside the current
/// `[now − 1d, now + 365d]` cache window, the key must match the cert, and
/// the leaf must be signed by the CURRENT CA. `Ok(None)` = entry present
/// but stale, inconsistent, or **corrupt** — the caller regenerates. A
/// broken cache file is a rebuildable leaf, never a hard error (H-04: a
/// corrupt entry must not brick MITM with a permanent 502).
fn try_load_leaf(
    cert_path: &Path,
    key_path: &Path,
    ca: &MitmCa,
) -> io::Result<Option<LeafMaterial>> {
    let (cert_pem, key_pem) = match (std::fs::read_to_string(cert_path), std::fs::read_to_string(key_path))
    {
        (Ok(c), Ok(k)) => (c, k),
        // Unreadable (truncated by a crash, removed by another process,
        // permission race): regenerate under the flock.
        _ => return Ok(None),
    };
    let mut cursor = BufReader::new(cert_pem.as_bytes());
    let cert_der = match rustls_pemfile::certs(&mut cursor).next() {
        Some(Ok(der)) => der.as_ref().to_vec(),
        _ => return Ok(None),
    };
    let key_pair = match KeyPair::from_pem(&key_pem) {
        Ok(k) => k,
        Err(_) => return Ok(None),
    };
    if !leaf_reusable(&cert_der, ca) || !cert_matches_key(&cert_der, &key_pair) {
        return Ok(None);
    }
    Ok(Some(LeafMaterial {
        cert_der,
        key_der: key_pair.serialize_der(),
    }))
}

/// Is the cached leaf reusable as-is? (H-04, used by the on-disk loader
/// and the in-memory `RealMitmLeafProvider` alike): inside the issued-leaf
/// window AND signed by the current CA.
pub(crate) fn leaf_reusable(cert_der: &[u8], ca: &MitmCa) -> bool {
    leaf_in_cache_window(cert_der) && leaf_matches_ca(cert_der, ca)
}

/// Is the certificate currently inside the issued-leaf window
/// `[now − 1d, now + 365d]`? Reuse requires the current time inside the
/// leaf's own validity bounds AND a total span at most the issued window
/// (H-04: the pre-fix pair of one-sided checks expired valid leaves after
/// 24–48 h — a 365-day leaf minted 3 days ago has `now − nb ≈ 4 d`, which
/// tripped the `now − nb ≤ 2 d` side check and regenerated every two days,
/// churning keys + on-disk writes forever). An expired leaf, a future-dated
/// leaf, or a pre-fix unlimited leaf (1975→4096) all regenerate (H-07).
fn leaf_in_cache_window(cert_der: &[u8]) -> bool {
    let Ok((_, cert)) = x509_parser::parse_x509_certificate(cert_der) else {
        return false;
    };
    let validity = cert.validity();
    let now = now_secs();
    let nb = validity.not_before.timestamp();
    let na = validity.not_after.timestamp();
    nb <= now
        && now <= na
        && na.saturating_sub(nb) <= (LEAF_VALIDITY_DAYS + LEAF_NOT_BEFORE_SKEW_DAYS + 1) * DAY_SECS
}

/// Is `leaf_der` signed by the CURRENT CA? (H-04): the leaf's issuer DN
/// must equal the CA's subject DN, and the leaf's AuthorityKeyIdentifier
/// must equal the CA's SubjectKeyIdentifier. Both derive from the CA key
/// (rcgen's SHA-256 key-id method writes the CA SKI and mirrors it into
/// every leaf's AKI), so a rotated CA — same fixed DN, NEW key — fails the
/// AKI arm and the stale leaf regenerates (CA-rotation self-heal). Fails
/// closed (false) when either certificate does not parse or the key-ids
/// are absent.
fn leaf_matches_ca(leaf_der: &[u8], ca: &MitmCa) -> bool {
    use x509_parser::extensions::ParsedExtension;
    let Ok((_, leaf)) = x509_parser::parse_x509_certificate(leaf_der) else {
        return false;
    };
    let Ok((_, ca_cert)) = x509_parser::parse_x509_certificate(&ca.cert_der) else {
        return false;
    };
    if leaf.issuer().as_raw() != ca_cert.subject().as_raw() {
        return false;
    }
    let aki = leaf.extensions().iter().find_map(|e| match e.parsed_extension() {
        ParsedExtension::AuthorityKeyIdentifier(a) => a.key_identifier.as_ref().map(|k| k.0.to_vec()),
        _ => None,
    });
    let ski = ca_cert.extensions().iter().find_map(|e| match e.parsed_extension() {
        ParsedExtension::SubjectKeyIdentifier(k) => Some(k.0.to_vec()),
        _ => None,
    });
    match (aki, ski) {
        (Some(a), Some(s)) => a == s,
        _ => false,
    }
}

/// Generate (not yet persisted) a leaf for `normalized` signed by `ca`
/// with the given validity bounds. Parameter seam — validity is supplied
/// for testability; production passes [`leaf_validity`], the tests pass
/// expired / pre-fix windows.
#[allow(clippy::type_complexity)]
fn issue_leaf(
    normalized: &str,
    ca: &MitmCa,
    ((nb_y, nb_mo, nb_d), (na_y, na_mo, na_d)): ((i32, u8, u8), (i32, u8, u8)),
) -> io::Result<(KeyPair, rcgen::Certificate)> {
    // Parameter seam (leaf): ECDSA P-256, same pinned algorithm as the CA.
    let key_pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).map_err(io_error)?;
    let mut params = CertificateParams::new(Vec::new()).map_err(io_error)?;
    params.distinguished_name.push(DnType::CommonName, normalized);
    params.not_before = date_time_ymd(nb_y, nb_mo, nb_d);
    params.not_after = date_time_ymd(na_y, na_mo, na_d);
    params.is_ca = IsCa::ExplicitNoCa;
    params.key_usages = vec![
        KeyUsagePurpose::DigitalSignature,
        KeyUsagePurpose::KeyEncipherment,
    ];
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    // H-04: the leaf must carry its AuthorityKeyIdentifier (rcgen's default
    // is `false`) — the AKI ↔ CA-SKI comparison is what makes a rotated CA
    // invalidate stale leaves. Pre-H-04 cache entries regenerate once.
    params.use_authority_key_identifier_extension = true;
    params.subject_alt_names = if let Some(ip) = ip_literal(normalized) {
        vec![SanType::IpAddress(ip)]
    } else {
        let dns = rcgen::string::Ia5String::try_from(normalized.to_string()).map_err(io_error)?;
        vec![SanType::DnsName(dns)]
    };
    let cert = params
        .signed_by(&key_pair, &Issuer::new(ca_dn_params(), ca.key_pair.as_ref()))
        .map_err(io_error)?;
    Ok((key_pair, cert))
}

/// Rebuild the CA subject DN as a fresh param set for `Issuer` (the issuer
/// side only consumes distinguished_name + key_identifier_method, both
/// derived from the CA key).
fn ca_dn_params() -> CertificateParams {
    let mut params = CertificateParams::new(Vec::new()).expect("empty SAN params");
    params
        .distinguished_name
        .push(DnType::CommonName, "ValenceBox MITM CA");
    params
        .distinguished_name
        .push(DnType::OrganizationName, "ValenceBox");
    params
}

/// Parameter seam: CA validity window = [now (midnight UTC), +3650 days]
/// (rcgen defaults of 1975→4096 would diverge from the oracle). Returns
/// Y/M/D triples; the callers wrap them with rcgen's `date_time_ymd`.
fn ca_validity() -> ((i32, u8, u8), (i32, u8, u8)) {
    let days = now_days();
    let (y, mo, d) = civil_from_days(days);
    let (y2, mo2, d2) = civil_from_days(days + MITM_CA_VALIDITY_DAYS);
    ((y as i32, mo as u8, d as u8), (y2 as i32, mo2 as u8, d2 as u8))
}

/// Parameter seam: leaf validity window = [now − 1 day, now + 365 days]
/// (H-07). Same midnight-UTC day granularity as the CA window.
fn leaf_validity() -> ((i32, u8, u8), (i32, u8, u8)) {
    let days = now_days();
    let (y, mo, d) = civil_from_days(days - LEAF_NOT_BEFORE_SKEW_DAYS);
    let (y2, mo2, d2) = civil_from_days(days + LEAF_VALIDITY_DAYS);
    ((y as i32, mo as u8, d as u8), (y2 as i32, mo2 as u8, d2 as u8))
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Days since the Unix epoch (UTC).
fn now_days() -> i64 {
    now_secs() / 86_400
}

/// Bracketed/bare IP literal → `Some(IpAddr)` (TS `isIpAddress`, brackets
/// stripped); `None` for DNS names.
fn ip_literal(host: &str) -> Option<std::net::IpAddr> {
    let bare = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    bare.parse().ok()
}

fn load_key_pair(key_path: &Path) -> io::Result<KeyPair> {
    let pem = std::fs::read_to_string(key_path)?;
    KeyPair::from_pem(&pem).map_err(io_error)
}

/// Write private material (keys/tokens): content is created 0600 from the
/// very first open (no default-umask window, H-06) and installed via an
/// atomic temp+rename. See [`atomic_write`].
fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    atomic_write(path, bytes, 0o600)
}

/// Write public material (certificates): same atomic temp+rename as
/// [`write_private`], with the 0644 mode the oracle pins (inside the 0700
/// store dirs the bits are only cosmetic, but parity is kept).
fn write_public(path: &Path, bytes: &[u8]) -> io::Result<()> {
    atomic_write(path, bytes, 0o644)
}

/// Atomically replace `path` with `bytes` (H-06): the content goes to a
/// unique temp file in the SAME directory — created with `create_new` and
/// the final permission bits applied at open — is fsynced, then renamed
/// over the target (atomic on POSIX). A concurrent or crashed writer can
/// never leave a torn or partially written target; at worst an inert temp
/// survives a kill. On Windows `rename` over an existing file is refused
/// (std uses MoveFileExW without REPLACE_EXISTING), so the target is
/// removed first on that platform only — the create_new temp + unique
/// name still guarantee every complete file is one writer's full output.
fn atomic_write(path: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no parent dir for atomic write"))?;
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no file name for atomic write"))?
        .to_string_lossy()
        .into_owned();
    let (tmp, mut file) = create_temp(dir, &name, mode)?;
    let write_result = (|| {
        use std::io::Write as _;
        file.write_all(bytes)?;
        file.sync_all()
    })();
    // H-04: close the temp handle BEFORE the rename — on Windows an open
    // handle on the source path makes MoveFileExW fail with
    // ERROR_SHARING_VIOLATION.
    drop(file);
    let outcome = write_result.and_then(|_| rename_over(&tmp, path));
    if outcome.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    outcome
}

/// `rename(tmp, path)`, tolerating a pre-existing target on Windows
/// (POSIX rename replaces the target atomically and never takes this
/// branch).
fn rename_over(tmp: &Path, path: &Path) -> io::Result<()> {
    match std::fs::rename(tmp, path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            std::fs::remove_file(path)?;
            std::fs::rename(tmp, path)
        }
        Err(e) => Err(e),
    }
}

/// Per-process unique temp-name sequence (pid + counter).
static NEXT_TMP: AtomicU64 = AtomicU64::new(0);

/// Open a unique `.name.tmp<pid>-<seq>` file next to `dir` with
/// `create_new` and the final mode applied at creation (unix:
/// `OpenOptionsExt::mode`; the umask can only remove bits, and 0600 has
/// none to spare — then re-applied by [`chmod`] before any content is
/// written, so the file is never observable with umask-derived
/// permissions, H-06). `create_new` also makes concurrent writers in one
/// directory collide on nothing — each gets its own temp; the first
/// rename wins and later identical writes converge on the same content.
fn create_temp(dir: &Path, name: &str, mode: u32) -> io::Result<(PathBuf, std::fs::File)> {
    for _ in 0..64 {
        let seq = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
        let candidate = dir.join(format!(".{name}.tmp{}-{seq}", std::process::id()));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(mode);
        }
        match opts.open(&candidate) {
            Ok(f) => {
                chmod(&candidate, mode)?;
                return Ok((candidate, f));
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate a unique temp file name",
    ))
}

/// In-process serialisation for CA creation and per-host leaf generation
/// (H-06 in-flight dedup): one mutex per CA dir / per host hash, so
/// concurrent threads in this process share one creation and one disk
/// write. Entries are removed when the holder's guard is dropped (see
/// [`run_generated`]); a panicked holder is recovered through into_inner,
/// same as the vb-workerd lock registry.
static GEN_LOCKS: std::sync::LazyLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

/// Run `f` under the per-key in-process lock, removing the lock entry
/// when the guard drops (keeps [`GEN_LOCKS`] bounded by live concurrency).
fn run_generated<T>(key: String, f: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    let lock = GEN_LOCKS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(key)
        .or_default()
        .clone();
    let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let result = f();
    drop(guard);
    let mut map = GEN_LOCKS.lock().unwrap_or_else(|e| e.into_inner());
    // Only prune when nobody else is waiting on this lock.
    let active = Arc::strong_count(&lock);
    if active <= 2 {
        map.retain(|_, v| !Arc::ptr_eq(v, &lock));
    }
    result
}

/// Take an exclusive advisory lock on `<dir>/.<name>.lock` (H-06): the
/// cross-process CA-creation lock — POSIX flock / Windows LockFileEx via
/// the safe `fs2` wrapper (same approach as the vb-workerd worker lock,
/// H-18). The lock file is never unlinked (create-then-unlink would
/// reintroduce a race; the lock dies with its fd). DO NOT take a second
/// flock in the same process on the same file — flock(2) treats the fds
/// as independent holders; the per-process [`GEN_LOCKS`] guard above is
/// what prevents self-deadlock.
fn dir_flock(dir: &Path, name: &str) -> io::Result<std::fs::File> {
    let lock_path = dir.join(format!(".{name}.lock"));
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&lock_path, std::fs::Permissions::from_mode(0o600));
    }
    fs2::FileExt::lock_exclusive(&file)?;
    Ok(file)
}

fn chmod(path: &Path, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
    }
    Ok(())
}

fn io_error(e: rcgen::Error) -> io::Error {
    io::Error::other(format!("cert generation failed: {e}"))
}

/// Howard Hinnant's `civil_from_days` (days since 1970-01-01 → Y-M-D UTC;
/// same helper as vb-workerd's `now_iso`).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Barrier};
    use std::thread;

    const DAY: i64 = 86_400;
    /// The issued leaf window [now − 1d, now + 365d] is day-granular
    /// (UTC-midnight bounds), so observed slack is at most one extra day.
    const MIN_NB_SLACK: i64 = 2 * DAY;
    const MAX_NA_SLACK: i64 = 366 * DAY;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "vb-egress-certs-{name}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn now_ts() -> i64 {
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0)
    }

    fn first_cert_der(pem: &str) -> Vec<u8> {
        let mut cursor = BufReader::new(pem.as_bytes());
        let der = rustls_pemfile::certs(&mut cursor)
            .next()
            .expect("pem contains a certificate")
            .expect("parse certificate");
        der.as_ref().to_vec()
    }

    /// Is the on-disk `.pem`/`.key` pair consistent — the certificate's
    /// embedded public key must equal the private key's public half
    /// (torn-write detection, H-06). Test-local (uses only public rcgen /
    /// x509-parser APIs) so it works against the pre-fix code too.
    fn pair_matches(cert_der: &[u8], key_pem: &str) -> bool {
        let Ok(key) = KeyPair::from_pem(key_pem) else {
            return false;
        };
        let Ok((_, cert)) = x509_parser::parse_x509_certificate(cert_der) else {
            return false;
        };
        let Ok(spki) = rcgen::SubjectPublicKeyInfo::from_der(cert.public_key().raw) else {
            return false;
        };
        spki.der_bytes() == key.public_key_raw()
    }

    /// Sign a leaf for `host` under `ca` with an arbitrary validity window
    /// (test-only; mirrors the production leaf extension set).
    fn sign_leaf_with(
        ca: &MitmCa,
        host: &str,
        nb: (i32, u8, u8),
        na: (i32, u8, u8),
    ) -> (String, String) {
        let key_pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).expect("leaf key");
        let mut params = CertificateParams::new(Vec::new()).expect("leaf params");
        params.distinguished_name.push(DnType::CommonName, normalize_host(host));
        params.not_before = date_time_ymd(nb.0, nb.1, nb.2);
        params.not_after = date_time_ymd(na.0, na.1, na.2);
        params.is_ca = IsCa::ExplicitNoCa;
        params.key_usages = vec![
            KeyUsagePurpose::DigitalSignature,
            KeyUsagePurpose::KeyEncipherment,
        ];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        // H-04: AKI must be present for the leaf↔CA affinity check.
        params.use_authority_key_identifier_extension = true;
        params.subject_alt_names = vec![SanType::DnsName(
            rcgen::string::Ia5String::try_from(normalize_host(host)).expect("dns san"),
        )];
        let cert = params
            .signed_by(&key_pair, &Issuer::new(ca_dn_params(), ca.key_pair.as_ref()))
            .expect("sign leaf");
        (cert.pem(), key_pair.serialize_pem())
    }

    fn cache_files(cache_dir: &Path, host: &str) -> (PathBuf, PathBuf) {
        let hash = vb_hash::sha256_hex(normalize_host(host).as_bytes());
        (
            cache_dir.join(format!("{hash}.pem")),
            cache_dir.join(format!("{hash}.key")),
        )
    }

    fn no_temp_leftovers(dir: &Path) {
        for entry in std::fs::read_dir(dir).expect("read dir") {
            let name = entry.expect("dir entry").file_name().to_string_lossy().into_owned();
            assert!(!name.contains(".tmp"), "temp file left behind: {name}");
        }
    }

    #[cfg(unix)]
    fn file_mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).expect("metadata").permissions().mode() & 0o777
    }

    // ---------------------------------------------------------------- H-07

    /// H-07: the generated leaf must carry a bounded validity window
    /// [now − 1 day, now + 365 days] (rcgen's 1975→4096 default would be a
    /// 2,121-year leaf). Pre-fix the window assertions fail.
    #[test]
    fn leaf_cert_carries_bounded_validity_window() {
        let dir = scratch("leaf-window");
        let ca = ensure_ca(&dir).expect("ca");
        let cache = dir.join("certs");
        let material = generate_leaf("api.example.com", &ca, &cache).expect("leaf");
        let (_, cert) = x509_parser::parse_x509_certificate(&material.cert_der).expect("parse leaf");
        let v = cert.validity();
        let now = now_ts();
        let nb = v.not_before.timestamp();
        let na = v.not_after.timestamp();
        assert!(nb <= now, "not_before {nb} is in the future (now {now})");
        assert!(now <= na, "not_after {na} already expired (now {now})");
        assert!(
            now - nb <= MIN_NB_SLACK,
            "not_before too far back: {}s (window is now − 1d)",
            now - nb
        );
        assert!(
            na - now <= MAX_NA_SLACK,
            "not_after too far ahead: {}s (window is now + 365d)",
            na - now
        );
        // The persisted copy must carry the same bounded window (the
        // reloaded material is what guests actually see).
        let cert_pem = std::fs::read_to_string(cache_files(&cache, "api.example.com").0).unwrap();
        let cached = first_cert_der(&cert_pem);
        let (_, ccert) = x509_parser::parse_x509_certificate(&cached).expect("parse cached");
        let cn = ccert.validity().not_after.timestamp();
        assert!(cn >= now, "persisted leaf not_after {cn} expired");
        assert!(cn - now <= MAX_NA_SLACK);
    }

    /// H-07: a cached leaf whose expiry has passed must regenerate instead
    /// of being reused. Pre-fix the expired material is served back.
    #[test]
    fn expired_cached_leaf_is_not_reused() {
        let dir = scratch("leaf-expired");
        let ca = ensure_ca(&dir).expect("ca");
        let cache = dir.join("certs");
        let first = generate_leaf("api.example.com", &ca, &cache).expect("leaf");
        // Replace the cache entry with an expired leaf (signed by the same
        // CA, so only the window is wrong — like a leaf cached before a
        // long VM downtime / clock jump).
        let (cert_pem, key_pem) = sign_leaf_with(&ca, "api.example.com", (2020, 1, 1), (2021, 1, 1));
        let (cp, kp) = cache_files(&cache, "api.example.com");
        std::fs::write(&cp, cert_pem).unwrap();
        std::fs::write(&kp, key_pem).unwrap();

        let second = generate_leaf("api.example.com", &ca, &cache).expect("regenerated leaf");
        let (_, cert) = x509_parser::parse_x509_certificate(&second.cert_der).expect("parse");
        let nb = cert.validity().not_before.timestamp();
        let now = now_ts();
        assert!(
            now - nb <= MIN_NB_SLACK,
            "expired cached leaf was NOT regenerated (not_before {}s in the past)",
            now - nb
        );
        // A regeneration mints a new key pair, so the material must differ.
        assert_ne!(second.cert_der, first.cert_der, "expired leaf material reused");
    }

    /// H-07: a pre-fix cache entry with the rcgen default (1975→4096, the
    /// reported 2,121-year window) lies outside the current window and must
    /// regenerate.
    #[test]
    fn pre_fix_unlimited_leaf_is_not_reused() {
        let dir = scratch("leaf-1975");
        let ca = ensure_ca(&dir).expect("ca");
        let cache = dir.join("certs");
        let (cert_pem, key_pem) = sign_leaf_with(&ca, "api.example.com", (1975, 1, 1), (4096, 1, 1));
        let (cp, kp) = cache_files(&cache, "api.example.com");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(&cp, cert_pem).unwrap();
        std::fs::write(&kp, key_pem).unwrap();

        let material = generate_leaf("api.example.com", &ca, &cache).expect("regenerated leaf");
        let (_, cert) = x509_parser::parse_x509_certificate(&material.cert_der).expect("parse");
        let v = cert.validity();
        let now = now_ts();
        assert!(
            now - v.not_before.timestamp() <= MIN_NB_SLACK,
            "pre-fix 1975 leaf NOT regenerated"
        );
        assert!(
            v.not_after.timestamp() - now <= MAX_NA_SLACK,
            "pre-fix 4096 leaf NOT regenerated"
        );
    }

    // ---------------------------------------------------------------- H-04

    /// H-04: the leaf window check must judge the TOTAL span
    /// `na − nb ≤ 367 d`, not one-sided slack. The pre-fix checks expired a
    /// perfectly valid 365-day leaf after 24–48 h (a leaf minted 3 days
    /// ago has `now − nb ≈ 4 d` > the 2-day not-before slack and was
    /// regenerated every two days, churning keys + disk writes forever).
    /// This cached entry is mid-life and reusable: it must be served back
    /// byte-identically.
    #[test]
    fn mid_life_full_span_leaf_is_reused_not_reissued() {
        let dir = scratch("leaf-midlife");
        let ca = ensure_ca(&dir).expect("ca");
        let cache = dir.join("certs");
        // Plant a leaf minted ~3 days ago: nb = today − 4 d (grid), na =
        // today + 362 d — the issued window shape, but now − nb ≈ 4 d
        // trips the pre-fix one-sided not-before check.
        let (cert_pem, key_pem) = sign_leaf_with(
            &ca,
            "api.example.com",
            civil_y_m_d(now_days() - 4),
            civil_y_m_d(now_days() + 362),
        );
        let (cp, kp) = cache_files(&cache, "api.example.com");
        std::fs::create_dir_all(&cache).unwrap();
        let planted_der = first_cert_der(&cert_pem);
        std::fs::write(&cp, cert_pem).unwrap();
        std::fs::write(&kp, key_pem).unwrap();

        let second = generate_leaf("api.example.com", &ca, &cache).expect("reused leaf");
        assert_eq!(
            second.cert_der, planted_der,
            "mid-life full-span leaf must be REUSED, not reissued (24–48 h expiry bug)"
        );
    }

    /// H-04: a leaf with a legal-looking one-sided window but an OVER-WIDE
    /// total span (nb = now − 200 d, na = now + 200 d — 400 days) must
    /// regenerate: it is not an issued leaf of this store's shape.
    #[test]
    fn over_wide_total_span_leaf_is_not_reused() {
        let dir = scratch("leaf-widespan");
        let ca = ensure_ca(&dir).expect("ca");
        let cache = dir.join("certs");
        let (cert_pem, key_pem) = sign_leaf_with(
            &ca,
            "api.example.com",
            civil_y_m_d(now_days() - 200),
            civil_y_m_d(now_days() + 200),
        );
        let (cp, kp) = cache_files(&cache, "api.example.com");
        std::fs::create_dir_all(&cache).unwrap();
        let planted = first_cert_der(&cert_pem);
        std::fs::write(&cp, cert_pem).unwrap();
        std::fs::write(&kp, key_pem).unwrap();

        let material = generate_leaf("api.example.com", &ca, &cache).expect("regenerated leaf");
        assert_ne!(
            material.cert_der, planted,
            "over-wide leaf must regenerate"
        );
        let (_, cert) = x509_parser::parse_x509_certificate(&material.cert_der).unwrap();
        let v = cert.validity();
        let now = now_ts();
        assert!(
            v.not_after.timestamp() - now <= MAX_NA_SLACK,
            "regenerated leaf must carry the issued window"
        );
    }

    /// H-04: CA rotation — a cached leaf signed by the OLD CA (same fixed
    /// DN, different key) must regenerate. The AKI/SKI comparison is the
    /// only signal that survives the unchanged DN.
    #[test]
    fn rotated_ca_invalidates_cached_leaf() {
        let dir = scratch("leaf-rotation");
        let ca = ensure_ca(&dir).expect("ca");
        let cache = dir.join("certs");
        generate_leaf("api.example.com", &ca, &cache).expect("leaf");
        // A second CA with the SAME DN (the fixed "ValenceBox MITM CA"
        // subject) but a fresh key — exactly what a rotation writes into a
        // new state dir while the old cache dir is still around.
        let rotated = ensure_ca(&scratch("leaf-rotation-ca2")).expect("rotated ca");
        let ((nb_y, nb_mo, nb_d), (na_y, na_mo, na_d)) = leaf_validity();
        let (rot_cert, rot_key) =
            sign_leaf_with(&rotated, "api.example.com", (nb_y, nb_mo, nb_d), (na_y, na_mo, na_d));
        let (cp, kp) = cache_files(&cache, "api.example.com");
        let planted = first_cert_der(&rot_cert);
        std::fs::write(&cp, rot_cert).unwrap();
        std::fs::write(&kp, rot_key).unwrap();

        let material = generate_leaf("api.example.com", &ca, &cache).expect("regenerated leaf");
        assert_ne!(
            material.cert_der, planted,
            "stale-CA leaf must NOT be reused after rotation"
        );
        // The regenerated material must be signed by the CURRENT CA.
        assert!(leaf_matches_ca(&material.cert_der, &ca), "regenerated leaf must match the current CA");
    }

    /// H-04: a corrupt cached leaf file (truncated garbage in a cache dir
    /// shared across VM workers) must regenerate, not hard-error — a
    /// broken cache entry is a rebuildable leaf, never a permanent 502.
    #[test]
    fn corrupt_cached_leaf_regenerates_instead_of_hard_error() {
        let dir = scratch("leaf-corrupt");
        let ca = ensure_ca(&dir).expect("ca");
        let cache = dir.join("certs");
        let (cp, kp) = cache_files(&cache, "api.example.com");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(&cp, b"not a pem at all\x00\x01\x02").unwrap();
        std::fs::write(&kp, b"also not a key").unwrap();

        let material = generate_leaf("api.example.com", &ca, &cache).expect("regenerated leaf");
        let (_, cert) = x509_parser::parse_x509_certificate(&material.cert_der).expect("parse leaf");
        assert!(cert.validity().not_after.timestamp() >= now_ts(), "regenerated leaf must be fresh");
        // And a half-torn pair: valid key, garbage cert.
        let other = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).expect("key");
        std::fs::write(&kp, other.serialize_pem()).unwrap();
        std::fs::write(&cp, b"\x30\x03\x02\x01\x00").unwrap();
        let material = generate_leaf("api.example.com", &ca, &cache).expect("regenerated leaf again");
        assert!(leaf_matches_ca(&material.cert_der, &ca), "second regeneration must match the CA");
    }

    /// H-04: `generate_leaf` takes the cross-process `certs/` flock — a
    /// second process (a thread here; flock(2) treats independent fds as
    /// independent holders, same as another process) must block until the
    /// holder releases.
    #[test]
    fn generate_leaf_takes_the_cache_flock() {
        let dir = scratch("leaf-flock");
        let ca = ensure_ca(&dir).expect("ca");
        let cache = dir.join("certs");
        std::fs::create_dir_all(&cache).unwrap();
        let held = dir_flock(&cache, "leaf").expect("hold the leaf flock");
        let (ca2, cache2) = (ca.clone(), cache.clone());
        let done = Arc::new(AtomicBool::new(false));
        let d2 = Arc::clone(&done);
        let t = thread::spawn(move || {
            generate_leaf("blocked.example.com", &ca2, &cache2).expect("leaf");
            d2.store(true, Ordering::SeqCst);
        });
        thread::sleep(std::time::Duration::from_millis(200));
        assert!(
            !done.load(Ordering::SeqCst),
            "generate_leaf must block on the cross-process flock while it is held"
        );
        drop(held);
        t.join().expect("generation thread");
        assert!(done.load(Ordering::SeqCst), "generate_leaf completes once the flock is free");
    }

    /// Days-since-epoch → (y, m, d) via the module's civil calendar (same
    /// conversion the production windows use), for test leaf windows.
    fn civil_y_m_d(days: i64) -> (i32, u8, u8) {
        let (y, m, d) = civil_from_days(days);
        (y as i32, m as u8, d as u8)
    }

    // ---------------------------------------------------------------- H-06

    /// H-06: parallel first-time generations for the same host must share
    /// one result — identical material, one disk write, consistent on-disk
    /// state. Pre-fix every thread mints its own leaf and returns it.
    #[test]
    fn parallel_generate_leaf_same_host_yields_identical_material() {
        let dir = scratch("leaf-dedup");
        let ca = ensure_ca(&dir).expect("ca");
        let cache = dir.join("certs");
        const N: usize = 8;
        let barrier = Arc::new(Barrier::new(N));
        let mut handles = Vec::new();
        for _ in 0..N {
            let b = Arc::clone(&barrier);
            let ca = ca.clone();
            let cache = cache.clone();
            handles.push(thread::spawn(move || {
                b.wait();
                generate_leaf("api.example.com", &ca, &cache).expect("leaf")
            }));
        }
        let materials: Vec<LeafMaterial> = handles
            .into_iter()
            .map(|h| h.join().expect("thread"))
            .collect();
        let first = &materials[0];
        for m in &materials[1..] {
            assert_eq!(m.cert_der, first.cert_der, "parallel leaves diverge (multiple generations?)");
            assert_eq!(m.key_der, first.key_der, "parallel leaf keys diverge");
        }
        // The on-disk pair is the shared material, and no temp litter remains.
        let (cp, kp) = cache_files(&cache, "api.example.com");
        let on_disk_cert = first_cert_der(&std::fs::read_to_string(&cp).unwrap());
        assert_eq!(on_disk_cert, first.cert_der, "on-disk leaf is not the shared material");
        let on_disk_key = std::fs::read_to_string(&kp).unwrap();
        assert!(pair_matches(&first.cert_der, &on_disk_key), "on-disk leaf pair inconsistent");
        no_temp_leftovers(&cache);
    }

    /// H-06: N concurrent `ensure_ca` calls (fresh dir, as two racing
    /// workers/threads would hit it) must yield one consistent CA pair and
    /// no partial files.
    #[test]
    fn concurrent_ensure_ca_yields_one_consistent_pair() {
        let dir = scratch("ca-concurrent");
        const N: usize = 8;
        let barrier = Arc::new(Barrier::new(N));
        let mut handles = Vec::new();
        for _ in 0..N {
            let b = Arc::clone(&barrier);
            let d = dir.clone();
            handles.push(thread::spawn(move || {
                b.wait();
                ensure_ca(&d).expect("ca")
            }));
        }
        for h in handles {
            h.join().expect("thread");
        }
        // Final on-disk state: a parseable, self-consistent pair.
        let cert_pem = std::fs::read_to_string(dir.join("mitm-ca-cert.pem")).unwrap();
        let key_pem = std::fs::read_to_string(dir.join("mitm-ca-key.pem")).unwrap();
        assert!(
            pair_matches(&first_cert_der(&cert_pem), &key_pem),
            "concurrent ensure_ca left a mismatched .pem/.key pair"
        );
        no_temp_leftovers(&dir);
    }

    /// H-06: a torn CA pair (parseable files whose halves do not match —
    /// exactly what the pre-fix interleaved `fs::write` crashes left
    /// behind) must be detected and regenerated, not silently reused.
    /// Pre-fix the mismatched pair is loaded as the CA.
    #[test]
    fn torn_ca_pair_is_detected_and_regenerated() {
        let dir = scratch("ca-torn");
        let _ = ensure_ca(&dir).expect("ca");
        // Simulate a torn write: keep the old cert, overwrite the key with
        // a different valid key (both files parse — the old code's failure
        // mode was silent mismatch, not parse failure).
        let other = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).expect("other key");
        let key_path = dir.join("mitm-ca-key.pem");
        std::fs::write(&key_path, other.serialize_pem()).unwrap();

        let ca = ensure_ca(&dir).expect("ca after torn pair");
        let key_pem = std::fs::read_to_string(&key_path).unwrap();
        let cert_pem = std::fs::read_to_string(dir.join("mitm-ca-cert.pem")).unwrap();
        assert!(
            pair_matches(&first_cert_der(&cert_pem), &key_pem),
            "torn CA pair was not regenerated — mismatched pair persisted"
        );
        // The returned CA corresponds to what is on disk (reload, not the
        // in-memory clone) and is genuinely fresh.
        assert_eq!(ca.key_pair.serialize_pem(), key_pem, "returned CA must match the on-disk pair");
        assert_ne!(ca.key_pair.serialize_pem(), other.serialize_pem(), "torn key reused as the CA");
    }

    /// H-06: the CA store and leaf cache directories are 0700 and private
    /// key material is 0600 at rest. Pre-fix the dirs are 0755.
    #[test]
    fn ca_store_dirs_are_0700_and_keys_0600() {
        let dir = scratch("ca-modes");
        let ca = ensure_ca(&dir).expect("ca");
        let cache = dir.join("certs");
        generate_leaf("api.example.com", &ca, &cache).expect("leaf");
        #[cfg(unix)]
        {
            assert_eq!(file_mode(&dir), 0o700, "CA dir must be 0700");
            assert_eq!(file_mode(&cache), 0o700, "leaf cache dir must be 0700");
            assert_eq!(file_mode(&dir.join("mitm-ca-key.pem")), 0o600, "CA key must be 0600");
            let (_, kp) = cache_files(&cache, "api.example.com");
            assert_eq!(file_mode(&kp), 0o600, "leaf key must be 0600");
        }
        #[cfg(not(unix))]
        {
            let _ = (dir, cache);
        }
    }

    /// H-06: `write_private` output is 0600 from creation and survives
    /// overwrite (the atomic rename must keep the private mode); a failed
    /// write never leaves a partial target or temp litter.
    #[test]
    fn write_private_is_0600_and_failures_leave_no_partials() {
        let dir = scratch("write-private");
        std::fs::create_dir_all(&dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let path = dir.join("token");
        write_private(&path, b"first").expect("write");
        #[cfg(unix)]
        assert_eq!(file_mode(&path), 0o600, "private file must be 0600");
        assert_eq!(std::fs::read(&path).unwrap(), b"first");

        // Overwrite keeps 0600 (the temp the rename installs is private).
        write_private(&path, b"second").expect("rewrite");
        #[cfg(unix)]
        assert_eq!(file_mode(&path), 0o600, "overwritten private file must stay 0600");
        assert_eq!(std::fs::read(&path).unwrap(), b"second");

        #[cfg(unix)]
        {
            // Simulate a crash/write failure: the directory becomes
            // unwritable mid-write. The existing file must survive intact
            // and no temp may remain. (No-ops the assertions when running
            // as root — chmod 0500 does not bind root.)
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
            let result = write_private(&path, b"third");
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
            if let Err(e) = &result {
                assert_eq!(e.kind(), io::ErrorKind::PermissionDenied, "expected EACCES, got {e}");
                assert_eq!(
                    std::fs::read(&path).unwrap(),
                    b"second",
                    "failed write must not touch the target"
                );
            }
        }
        no_temp_leftovers(&dir);
    }
}
