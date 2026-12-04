//! PIV / X.509 client-certificate credential management and verification.
//! The TLS layer (or an explicit verified peer certificate extractor) is
//! responsible for chain validation and trust anchors; this module validates
//! X.509 DER structure, validity periods, Subject CN, SPKI SHA-256 bindings,
//! optional CRL revocation checks, and step-up MFA / live mTLS proof-of-possession.

use crate::Error as AuthError;
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, Row, Transaction};
use subtle::ConstantTimeEq;
use uuid::Uuid;
use x509_parser::x509::ReasonCode;
use x509_parser::prelude::{CertificateRevocationList, FromDer, X509Certificate};
use x509_parser::time::ASN1Time;

pub const MAX_CERT_DER_BYTES: usize = 16 * 1024;
pub const MAX_CRL_DER_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PivCredential {
    pub id: Uuid,
    pub label: String,
    pub subject_cn: String,
    pub active: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedPivCertificate {
    pub subject_cn: Option<String>,
    pub sha256_fingerprint: [u8; 32],
    pub spki_sha256_fingerprint: [u8; 32],
    pub raw_serial: Vec<u8>,
}

#[derive(Debug, Clone, Copy)]
pub enum PivVerification<'a> {
    /// Step-up MFA via fresh TOTP code for the active account.
    Totp {
        code: &'a str,
        encryption_key: &'a [u8; 32],
    },
    /// Proof-of-possession via the live mTLS verified peer certificate DER.
    LiveMtls { peer_cert_der: &'a [u8] },
    /// Require both step-up TOTP and live mTLS proof-of-possession.
    TotpAndLiveMtls {
        code: &'a str,
        encryption_key: &'a [u8; 32],
        peer_cert_der: &'a [u8],
    },
}

#[derive(Debug, PartialEq, Eq)]
pub enum PivError {
    InvalidCertificate,
    InvalidInput,
    AlreadyEnrolled,
    NotFound,
    Unauthorized,
    Database,
}

impl std::fmt::Display for PivError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for PivError {}

/// Compute the SHA-256 fingerprint of a bounded X.509 DER certificate.
pub fn fingerprint_der(cert_der: &[u8]) -> Result<[u8; 32], PivError> {
    if cert_der.is_empty() || cert_der.len() > MAX_CERT_DER_BYTES {
        return Err(PivError::InvalidCertificate);
    }
    // Minimal ASN.1 SEQUENCE tag check for X.509 DER.
    if cert_der[0] != 0x30 {
        return Err(PivError::InvalidCertificate);
    }
    let mut hasher = Sha256::new();
    hasher.update(cert_der);
    Ok(hasher.finalize().into())
}

/// Parse and validate an X.509 DER certificate using `x509-parser`, verifying
/// structural completeness, current validity period (`is_valid()`), Subject CN,
/// and SPKI SHA-256 fingerprint.
pub fn parse_certificate(cert_der: &[u8]) -> Result<ParsedPivCertificate, PivError> {
    let cert_fingerprint = fingerprint_der(cert_der)?;
    let (rem, cert) =
        X509Certificate::from_der(cert_der).map_err(|_| PivError::InvalidCertificate)?;
    if !rem.is_empty() || !cert.validity().is_valid() {
        return Err(PivError::InvalidCertificate);
    }
    let spki_raw = cert.public_key().raw;
    if cert.raw_serial().is_empty()
        || spki_raw.is_empty()
        || cert.public_key().subject_public_key.data.is_empty()
    {
        return Err(PivError::InvalidCertificate);
    }
    let subject_cn = match cert.subject().iter_common_name().next() {
        Some(attr) => {
            let cn = attr
                .as_str()
                .map_err(|_| PivError::InvalidCertificate)?
                .trim();
            if !valid_label(cn) {
                return Err(PivError::InvalidCertificate);
            }
            Some(cn.to_owned())
        }
        None => None,
    };
    let spki_fingerprint: [u8; 32] = Sha256::digest(spki_raw).into();
    Ok(ParsedPivCertificate {
        subject_cn,
        sha256_fingerprint: cert_fingerprint,
        spki_sha256_fingerprint: spki_fingerprint,
        raw_serial: cert.raw_serial().to_vec(),
    })
}

/// Compute the SHA-256 fingerprint of a certificate's DER SubjectPublicKeyInfo (SPKI).
pub fn spki_fingerprint_der(cert_der: &[u8]) -> Result<[u8; 32], PivError> {
    Ok(parse_certificate(cert_der)?.spki_sha256_fingerprint)
}

/// Verify that `cert_der` is valid and is not listed as revoked in `crl_der`.
/// Fails closed if the CRL is malformed, expired (`nextUpdate` in past), not yet
/// valid (`thisUpdate` in future), or issued by a different issuer DN.
pub fn verify_not_revoked_in_crl(cert_der: &[u8], crl_der: &[u8]) -> Result<(), PivError> {
    if cert_der.is_empty()
        || cert_der.len() > MAX_CERT_DER_BYTES
        || crl_der.is_empty()
        || crl_der.len() > MAX_CRL_DER_BYTES
    {
        return Err(PivError::InvalidCertificate);
    }
    let (rem, cert) =
        X509Certificate::from_der(cert_der).map_err(|_| PivError::InvalidCertificate)?;
    if !rem.is_empty() || !cert.validity().is_valid() {
        return Err(PivError::InvalidCertificate);
    }
    let (rem, crl) =
        CertificateRevocationList::from_der(crl_der).map_err(|_| PivError::InvalidCertificate)?;
    if !rem.is_empty() || crl.issuer() != cert.issuer() {
        return Err(PivError::InvalidCertificate);
    }
    let now = ASN1Time::now();
    if now < crl.last_update() {
        return Err(PivError::InvalidCertificate);
    }
    if let Some(next_update) = crl.next_update()
        && now > next_update
    {
        return Err(PivError::InvalidCertificate);
    }
    let target_serial = &cert.tbs_certificate.serial;
    for revoked in crl.iter_revoked_certificates() {
        if revoked.serial() == target_serial
            && !matches!(revoked.reason_code(), Some((_, ReasonCode::RemoveFromCRL)))
        {
            return Err(PivError::Unauthorized);
        }
    }
    Ok(())
}

fn valid_label(value: &str) -> bool {
    let trimmed = value.trim();
    !trimmed.is_empty() && trimmed.len() <= 128 && !trimmed.chars().any(char::is_control)
}

fn resolve_subject_cn(
    parsed: &ParsedPivCertificate,
    supplied: Option<&str>,
) -> Result<String, PivError> {
    let supplied_trimmed = match supplied {
        Some(value) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                None
            } else if !valid_label(trimmed) {
                return Err(PivError::InvalidInput);
            } else {
                Some(trimmed)
            }
        }
        None => None,
    };
    match (&parsed.subject_cn, supplied_trimmed) {
        (Some(cert_cn), Some(expected)) if cert_cn != expected => Err(PivError::InvalidInput),
        (Some(cert_cn), _) => Ok(cert_cn.clone()),
        (None, Some(expected)) => Ok(expected.to_owned()),
        (None, None) => Err(PivError::InvalidInput),
    }
}

async fn verify_step_up_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    user_id: Uuid,
    proof: PivVerification<'_>,
    expected_cert_fp: Option<&[u8; 32]>,
) -> Result<(), (PivError, bool)> {
    let (totp, peer_cert) = match proof {
        PivVerification::Totp {
            code,
            encryption_key,
        } => (Some((code, encryption_key)), None),
        PivVerification::LiveMtls { peer_cert_der } => (None, Some(peer_cert_der)),
        PivVerification::TotpAndLiveMtls {
            code,
            encryption_key,
            peer_cert_der,
        } => (Some((code, encryption_key)), Some(peer_cert_der)),
    };
    if let Some(peer_cert_der) = peer_cert {
        let peer_parsed =
            parse_certificate(peer_cert_der).map_err(|_| (PivError::Unauthorized, false))?;
        if let Some(expected_fp) = expected_cert_fp {
            if !bool::from(peer_parsed.sha256_fingerprint.ct_eq(expected_fp)) {
                return Err((PivError::Unauthorized, false));
            }
        } else {
            let owns_peer: Option<Uuid> = sqlx::query_scalar(
                "SELECT id FROM auth_piv_credentials
                 WHERE user_id = $1 AND sha256_fingerprint = $2 AND revoked_at IS NULL",
            )
            .bind(user_id)
            .bind(peer_parsed.sha256_fingerprint.as_slice())
            .fetch_optional(&mut **tx)
            .await
            .map_err(|_| (PivError::Database, false))?;
            if owns_peer.is_none() {
                return Err((PivError::Unauthorized, false));
            }
        }
    }
    if let Some((code, encryption_key)) = totp {
        match crate::verify_fresh_totp_with_key(tx, encryption_key, user_id, code).await {
            Ok(()) => {}
            Err(AuthError::InvalidCode) => return Err((PivError::Unauthorized, true)),
            Err(AuthError::InvalidCredentials) | Err(AuthError::Crypto) => {
                return Err((PivError::Unauthorized, false));
            }
            Err(_) => return Err((PivError::Database, false)),
        }
    }
    Ok(())
}

async fn enroll_inner(
    pool: &PgPool,
    user_id: Uuid,
    label: &str,
    subject_cn: Option<&str>,
    cert_der: &[u8],
    proof: Option<PivVerification<'_>>,
    crl_der: Option<&[u8]>,
) -> Result<Uuid, PivError> {
    if !valid_label(label) {
        return Err(PivError::InvalidInput);
    }
    let parsed = parse_certificate(cert_der)?;
    if let Some(crl) = crl_der {
        verify_not_revoked_in_crl(cert_der, crl)?;
    }
    let resolved_cn = resolve_subject_cn(&parsed, subject_cn)?;
    let id = Uuid::new_v4();
    let mut tx = pool.begin().await.map_err(|_| PivError::Database)?;
    let user_row = sqlx::query("SELECT state FROM auth_users WHERE id = $1 FOR UPDATE")
        .bind(user_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|_| PivError::Database)?;
    let Some(user_row) = user_row else {
        return Err(PivError::Unauthorized);
    };
    let state: String = user_row.get("state");
    if state != "active" {
        return Err(PivError::Unauthorized);
    }
    if let Some(proof) = proof {
        match verify_step_up_in_tx(&mut tx, user_id, proof, Some(&parsed.sha256_fingerprint)).await {
            Ok(()) => {}
            Err((err, true)) => {
                tx.commit().await.map_err(|_| PivError::Database)?;
                return Err(err);
            }
            Err((err, false)) => return Err(err),
        }
    }
    let inserted = sqlx::query(
        "INSERT INTO auth_piv_credentials (id, user_id, label, subject_cn, sha256_fingerprint, spki_sha256_fingerprint)
         VALUES ($1, $2, $3, $4, $5, $6)
         ON CONFLICT (sha256_fingerprint) DO NOTHING",
    )
    .bind(id)
    .bind(user_id)
    .bind(label.trim())
    .bind(resolved_cn)
    .bind(parsed.sha256_fingerprint.as_slice())
    .bind(parsed.spki_sha256_fingerprint.as_slice())
    .execute(&mut *tx)
    .await
    .map_err(|_| PivError::Database)?;
    if inserted.rows_affected() == 0 {
        return Err(PivError::AlreadyEnrolled);
    }
    tx.commit().await.map_err(|_| PivError::Database)?;
    Ok(id)
}

pub async fn enroll_credential(
    pool: &PgPool,
    user_id: Uuid,
    label: &str,
    subject_cn: &str,
    cert_der: &[u8],
) -> Result<Uuid, PivError> {
    enroll_inner(
        pool,
        user_id,
        label,
        Some(subject_cn),
        cert_der,
        None,
        None,
    )
    .await
}

/// Enroll a PIV credential after verifying X.509 validity, optional CRL check,
/// and step-up MFA and/or live mTLS proof-of-possession.
pub async fn enroll_credential_verified(
    pool: &PgPool,
    user_id: Uuid,
    label: &str,
    subject_cn: Option<&str>,
    cert_der: &[u8],
    proof: PivVerification<'_>,
    crl_der: Option<&[u8]>,
) -> Result<Uuid, PivError> {
    enroll_inner(
        pool,
        user_id,
        label,
        subject_cn,
        cert_der,
        Some(proof),
        crl_der,
    )
    .await
}

pub async fn list_credentials(pool: &PgPool, user_id: Uuid) -> Result<Vec<PivCredential>, PivError> {
    let rows = sqlx::query(
        "SELECT id, label, subject_cn, revoked_at IS NULL AS active
         FROM auth_piv_credentials
         WHERE user_id = $1
         ORDER BY created_at DESC",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await
    .map_err(|_| PivError::Database)?;
    Ok(rows
        .into_iter()
        .map(|row| PivCredential {
            id: row.get("id"),
            label: row.get("label"),
            subject_cn: row.get("subject_cn"),
            active: row.get("active"),
        })
        .collect())
}

async fn revoke_inner(
    pool: &PgPool,
    user_id: Uuid,
    credential_id: Uuid,
    proof: Option<PivVerification<'_>>,
) -> Result<(), PivError> {
    let mut tx = pool.begin().await.map_err(|_| PivError::Database)?;
    let user_row = sqlx::query(
        "SELECT state, (totp_ciphertext IS NOT NULL AND last_totp_counter IS NOT NULL) AS has_totp
         FROM auth_users WHERE id = $1 FOR UPDATE",
    )
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|_| PivError::Database)?;
    let Some(user_row) = user_row else {
        return Err(PivError::NotFound);
    };
    let state: String = user_row.get("state");
    if state != "active" {
        return Err(PivError::Unauthorized);
    }
    if let Some(proof) = proof {
        match verify_step_up_in_tx(&mut tx, user_id, proof, None).await {
            Ok(()) => {}
            Err((err, true)) => {
                tx.commit().await.map_err(|_| PivError::Database)?;
                return Err(err);
            }
            Err((err, false)) => return Err(err),
        }
    }
    let has_totp: bool = user_row.get("has_totp");
    let has_passkey: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM auth_passkeys WHERE user_id = $1 AND revoked_at IS NULL)",
    )
    .bind(user_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(|_| PivError::Database)?;
    let other_piv: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM auth_piv_credentials WHERE user_id = $1 AND id <> $2 AND revoked_at IS NULL)",
    )
    .bind(user_id)
    .bind(credential_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(|_| PivError::Database)?;
    let target_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM auth_piv_credentials WHERE id = $1 AND user_id = $2 AND revoked_at IS NULL)",
    )
    .bind(credential_id)
    .bind(user_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(|_| PivError::Database)?;
    if !target_exists {
        return Err(PivError::NotFound);
    }
    if !has_totp && !has_passkey && !other_piv {
        return Err(PivError::InvalidInput);
    }
    let updated = sqlx::query(
        "UPDATE auth_piv_credentials
         SET revoked_at = clock_timestamp()
         WHERE id = $1 AND user_id = $2 AND revoked_at IS NULL",
    )
    .bind(credential_id)
    .bind(user_id)
    .execute(&mut *tx)
    .await
    .map_err(|_| PivError::Database)?;
    if updated.rows_affected() == 0 {
        return Err(PivError::NotFound);
    }
    tx.commit().await.map_err(|_| PivError::Database)?;
    Ok(())
}

pub async fn revoke_credential(
    pool: &PgPool,
    user_id: Uuid,
    credential_id: Uuid,
) -> Result<(), PivError> {
    revoke_inner(pool, user_id, credential_id, None).await
}

/// Revoke a PIV credential after verifying step-up MFA and/or live mTLS proof-of-possession.
pub async fn revoke_credential_verified(
    pool: &PgPool,
    user_id: Uuid,
    credential_id: Uuid,
    proof: PivVerification<'_>,
) -> Result<(), PivError> {
    revoke_inner(pool, user_id, credential_id, Some(proof)).await
}

pub(crate) async fn verify_peer_certificate_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    cert_der: &[u8],
    crl_der: Option<&[u8]>,
) -> Result<Uuid, PivError> {
    let parsed = parse_certificate(cert_der)?;
    if let Some(crl) = crl_der {
        verify_not_revoked_in_crl(cert_der, crl)?;
    }
    let preliminary_user: Option<Uuid> = sqlx::query_scalar(
        "SELECT user_id FROM auth_piv_credentials WHERE sha256_fingerprint = $1",
    )
    .bind(parsed.sha256_fingerprint.as_slice())
    .fetch_optional(&mut **tx)
    .await
    .map_err(|_| PivError::Database)?;
    let user_id = preliminary_user.ok_or(PivError::Unauthorized)?;
    // Acquire auth_users lock before credential lock, matching global lock order.
    let active: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM auth_users WHERE id = $1 AND state = 'active' FOR SHARE")
            .bind(user_id)
            .fetch_optional(&mut **tx)
            .await
            .map_err(|_| PivError::Database)?;
    if active.is_none() {
        return Err(PivError::Unauthorized);
    }
    let row = sqlx::query(
        "SELECT spki_sha256_fingerprint
         FROM auth_piv_credentials
         WHERE sha256_fingerprint = $1
           AND user_id = $2
           AND revoked_at IS NULL
         FOR SHARE",
    )
    .bind(parsed.sha256_fingerprint.as_slice())
    .bind(user_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|_| PivError::Database)?
    .ok_or(PivError::Unauthorized)?;
    let stored_spki: Option<Vec<u8>> = row.get("spki_sha256_fingerprint");
    if let Some(spki) = stored_spki
        && (spki.len() != 32 || !bool::from(spki.as_slice().ct_eq(&parsed.spki_sha256_fingerprint)))
    {
        return Err(PivError::Unauthorized);
    }
    Ok(user_id)
}

/// Look up an active user owning a valid, non-revoked PIV certificate matching `cert_der`.
pub async fn verify_peer_certificate(pool: &PgPool, cert_der: &[u8]) -> Result<Uuid, PivError> {
    verify_peer_certificate_with_crl(pool, cert_der, None).await
}

/// Look up an active user owning a valid, non-revoked PIV certificate matching `cert_der`,
/// optionally enforcing CRL non-revocation against `crl_der`.
pub async fn verify_peer_certificate_with_crl(
    pool: &PgPool,
    cert_der: &[u8],
    crl_der: Option<&[u8]>,
) -> Result<Uuid, PivError> {
    let mut tx = pool.begin().await.map_err(|_| PivError::Database)?;
    let user_id = verify_peer_certificate_in_tx(&mut tx, cert_der, crl_der).await?;
    tx.commit().await.map_err(|_| PivError::Database)?;
    Ok(user_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcgen::{
        BasicConstraints, CertificateParams, CertificateRevocationListParams, DnType, IsCa,
        Issuer, KeyIdMethod, KeyPair, KeyUsagePurpose, RevocationReason, RevokedCertParams,
        SerialNumber, date_time_ymd,
    };

    #[test]
    fn fingerprint_rejects_empty_oversized_and_non_der() {
        assert_eq!(fingerprint_der(&[]), Err(PivError::InvalidCertificate));
        assert_eq!(
            fingerprint_der(&[0x04, 0x01, 0x00]),
            Err(PivError::InvalidCertificate)
        );
        let oversized = vec![0x30u8; MAX_CERT_DER_BYTES + 1];
        assert_eq!(
            fingerprint_der(&oversized),
            Err(PivError::InvalidCertificate)
        );
        let valid = [0x30, 0x82, 0x01, 0x00];
        let fp = fingerprint_der(&valid).unwrap();
        assert_eq!(fp.len(), 32);
    }

    #[test]
    fn parse_certificate_extracts_cn_spki_and_rejects_invalid_or_expired() {
        let mut params = CertificateParams::new(vec!["piv.example.org".to_string()]).unwrap();
        params
            .distinguished_name
            .push(DnType::CommonName, "alice.piv@example.org");
        let key = KeyPair::generate().unwrap();
        let cert = params.self_signed(&key).unwrap();
        let der = cert.der();

        let parsed = parse_certificate(der).unwrap();
        assert_eq!(parsed.subject_cn.as_deref(), Some("alice.piv@example.org"));
        assert_eq!(parsed.sha256_fingerprint, fingerprint_der(der).unwrap());
        assert_eq!(
            parsed.spki_sha256_fingerprint,
            spki_fingerprint_der(der).unwrap()
        );

        let mut with_trailing = der.to_vec();
        with_trailing.push(0x00);
        assert_eq!(
            parse_certificate(&with_trailing),
            Err(PivError::InvalidCertificate)
        );
        assert_eq!(
            parse_certificate(&[0x30, 0x82, 0x01, 0x00]),
            Err(PivError::InvalidCertificate)
        );

        // Expired certificate must be rejected.
        let mut expired_params =
            CertificateParams::new(vec!["expired.example.org".to_string()]).unwrap();
        expired_params.not_before = date_time_ymd(2020, 1, 1);
        expired_params.not_after = date_time_ymd(2021, 1, 1);
        let expired_cert = expired_params.self_signed(&key).unwrap();
        assert_eq!(
            parse_certificate(expired_cert.der()),
            Err(PivError::InvalidCertificate)
        );

        // Future certificate must be rejected.
        let mut future_params =
            CertificateParams::new(vec!["future.example.org".to_string()]).unwrap();
        future_params.not_before = date_time_ymd(2090, 1, 1);
        future_params.not_after = date_time_ymd(2095, 1, 1);
        let future_cert = future_params.self_signed(&key).unwrap();
        assert_eq!(
            parse_certificate(future_cert.der()),
            Err(PivError::InvalidCertificate)
        );
    }

    #[test]
    fn crl_check_allows_unrevoked_and_rejects_revoked_expired_or_mismatched_issuer() {
        let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
        ca_params
            .distinguished_name
            .push(DnType::CommonName, "Example PIV CA");
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca_params.key_usages = vec![
            KeyUsagePurpose::KeyCertSign,
            KeyUsagePurpose::DigitalSignature,
            KeyUsagePurpose::CrlSign,
        ];
        let ca_key = KeyPair::generate().unwrap();
        let issuer = Issuer::new(ca_params, ca_key);

        let mut leaf_params = CertificateParams::new(Vec::<String>::new()).unwrap();
        leaf_params
            .distinguished_name
            .push(DnType::CommonName, "bob.piv");
        leaf_params.serial_number = Some(SerialNumber::from(1001u64));
        let leaf_key = KeyPair::generate().unwrap();
        let leaf = leaf_params.signed_by(&leaf_key, &issuer).unwrap();

        let mut other_leaf_params = CertificateParams::new(Vec::<String>::new()).unwrap();
        other_leaf_params
            .distinguished_name
            .push(DnType::CommonName, "carol.piv");
        other_leaf_params.serial_number = Some(SerialNumber::from(2002u64));
        let other_key = KeyPair::generate().unwrap();
        let other_leaf = other_leaf_params.signed_by(&other_key, &issuer).unwrap();

        let crl = CertificateRevocationListParams {
            this_update: date_time_ymd(2024, 1, 1),
            next_update: date_time_ymd(2040, 1, 1),
            crl_number: SerialNumber::from(1u64),
            issuing_distribution_point: None,
            revoked_certs: vec![RevokedCertParams {
                serial_number: SerialNumber::from(1001u64),
                revocation_time: date_time_ymd(2024, 6, 1),
                reason_code: Some(RevocationReason::KeyCompromise),
                invalidity_date: None,
            }],
            key_identifier_method: KeyIdMethod::Sha256,
        }
        .signed_by(&issuer)
        .unwrap();

        assert_eq!(
            verify_not_revoked_in_crl(leaf.der(), crl.der()),
            Err(PivError::Unauthorized)
        );
        assert_eq!(
            verify_not_revoked_in_crl(other_leaf.der(), crl.der()),
            Ok(())
        );

        // Expired CRL fails closed.
        let expired_crl = CertificateRevocationListParams {
            this_update: date_time_ymd(2020, 1, 1),
            next_update: date_time_ymd(2021, 1, 1),
            crl_number: SerialNumber::from(2u64),
            issuing_distribution_point: None,
            revoked_certs: vec![],
            key_identifier_method: KeyIdMethod::Sha256,
        }
        .signed_by(&issuer)
        .unwrap();
        assert_eq!(
            verify_not_revoked_in_crl(other_leaf.der(), expired_crl.der()),
            Err(PivError::InvalidCertificate)
        );

        // CRL from an unrelated issuer fails closed.
        let mut rogue_ca = CertificateParams::new(Vec::<String>::new()).unwrap();
        rogue_ca
            .distinguished_name
            .push(DnType::CommonName, "Rogue CA");
        rogue_ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let rogue_issuer = Issuer::new(rogue_ca, KeyPair::generate().unwrap());
        let rogue_crl = CertificateRevocationListParams {
            this_update: date_time_ymd(2024, 1, 1),
            next_update: date_time_ymd(2040, 1, 1),
            crl_number: SerialNumber::from(1u64),
            issuing_distribution_point: None,
            revoked_certs: vec![],
            key_identifier_method: KeyIdMethod::Sha256,
        }
        .signed_by(&rogue_issuer)
        .unwrap();
        assert_eq!(
            verify_not_revoked_in_crl(other_leaf.der(), rogue_crl.der()),
            Err(PivError::InvalidCertificate)
        );
    }
}
