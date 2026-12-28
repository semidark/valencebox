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
//! Persistence mirrors the oracle exactly:
//! - `<caDir>/mitm-ca-cert.pem` (0644) + `<caDir>/mitm-ca-key.pem` (0600),
//!   dir 0755; both present ⇒ reload (reuse across restarts), else generate
//!   once;
//! - `<caDir>/certs/<sha256(normalizedHost)>.pem` (0644) + `.key` (0600),
//!   dir 0755; both present ⇒ reload (the stable-CA leaf cache).
//!
//! Load failures on existing files are hard errors (fail-closed: silently
//! regenerating a CA would invalidate every previously issued leaf).

use std::io::{self, BufReader};
use std::path::Path;
use std::sync::Arc;
use std::time::SystemTime;

use rcgen::{
    date_time_ymd, BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa,
    Issuer, KeyPair, KeyUsagePurpose, SanType, PKCS_ECDSA_P256_SHA256,
};
use vb_egress::host::normalize_host;

/// CA validity length, days since not-before (TS `3650 * 24 * 60 * 60 * 1000`).
const MITM_CA_VALIDITY_DAYS: i64 = 3650;

/// A loaded/generated MITM CA, ready for leaf issuance. The key pair is
/// shared through an `Arc` (rcgen `KeyPair` is not `Clone`; concurrent leaf
/// issuance only reads the CA key). The on-disk layout is the caller's
/// contract: `<caDir>/mitm-ca-cert.pem` + `mitm-ca-key.pem`.
#[derive(Clone)]
pub(crate) struct MitmCa {
    key_pair: Arc<KeyPair>,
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
/// Mirrors `ensureMitmCa`: reuse when both files exist, otherwise generate
/// once and persist.
pub(crate) fn ensure_ca(ca_dir: &Path) -> io::Result<MitmCa> {
    std::fs::create_dir_all(ca_dir)?;
    chmod(ca_dir, 0o755)?;
    let cert_path = ca_dir.join("mitm-ca-cert.pem");
    let key_path = ca_dir.join("mitm-ca-key.pem");
    if cert_path.is_file() && key_path.is_file() {
        let key_pair = load_key_pair(&key_path)?;
        return Ok(MitmCa { key_pair: Arc::new(key_pair) });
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
    write_private(&key_path, key_pair.serialize_pem().as_bytes())?;
    write_public(&cert_path, cert.pem().as_bytes())?;
    Ok(MitmCa { key_pair: Arc::new(key_pair) })
}

/// Load-or-generate the leaf for `host`, cached under `certs/` keyed by
/// `sha256(normalizeHost(host))`. Mirrors `ensureLeafCertificate`.
pub(crate) fn generate_leaf(host: &str, ca: &MitmCa, cache_dir: &Path) -> io::Result<LeafMaterial> {
    std::fs::create_dir_all(cache_dir)?;
    chmod(cache_dir, 0o755)?;
    let normalized = normalize_host(host);
    let hash = vb_hash::sha256_hex(normalized.as_bytes());
    let cert_path = cache_dir.join(format!("{hash}.pem"));
    let key_path = cache_dir.join(format!("{hash}.key"));
    if cert_path.is_file() && key_path.is_file() {
        return load_leaf(&cert_path, &key_path);
    }
    // Parameter seam (leaf): ECDSA P-256, same pinned algorithm as the CA.
    let key_pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).map_err(io_error)?;
    let mut params = CertificateParams::new(Vec::new()).map_err(io_error)?;
    params.distinguished_name.push(DnType::CommonName, &normalized);
    params.is_ca = IsCa::ExplicitNoCa;
    params.key_usages = vec![
        KeyUsagePurpose::DigitalSignature,
        KeyUsagePurpose::KeyEncipherment,
    ];
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    params.subject_alt_names = if let Some(ip) = ip_literal(&normalized) {
        vec![SanType::IpAddress(ip)]
    } else {
        let dns = rcgen::string::Ia5String::try_from(normalized.clone()).map_err(io_error)?;
        vec![SanType::DnsName(dns)]
    };
    let issuer = Issuer::new(ca_dn_params(), ca.key_pair.as_ref());
    let cert = params.signed_by(&key_pair, &issuer).map_err(io_error)?;
    write_private(&key_path, key_pair.serialize_pem().as_bytes())?;
    write_public(&cert_path, cert.pem().as_bytes())?;
    Ok(LeafMaterial {
        cert_der: cert.der().as_ref().to_vec(),
        key_der: key_pair.serialize_der(),
    })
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
    let days = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64 / 86_400)
        .unwrap_or(0);
    let (y, mo, d) = civil_from_days(days);
    let (y2, mo2, d2) = civil_from_days(days + MITM_CA_VALIDITY_DAYS);
    ((y as i32, mo as u8, d as u8), (y2 as i32, mo2 as u8, d2 as u8))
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

fn load_leaf(cert_path: &Path, key_path: &Path) -> io::Result<LeafMaterial> {
    let cert_pem = std::fs::read_to_string(cert_path)?;
    let key_pem = std::fs::read_to_string(key_path)?;
    let mut cursor = BufReader::new(cert_pem.as_bytes());
    let cert_der = rustls_pemfile::certs(&mut cursor)
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "leaf PEM contains no certificate"))??;
    let key_pair = KeyPair::from_pem(&key_pem).map_err(io_error)?;
    Ok(LeafMaterial {
        cert_der: cert_der.as_ref().to_vec(),
        key_der: key_pair.serialize_der(),
    })
}

fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    std::fs::write(path, bytes)?;
    chmod(path, 0o600)
}

fn write_public(path: &Path, bytes: &[u8]) -> io::Result<()> {
    std::fs::write(path, bytes)?;
    chmod(path, 0o644)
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
