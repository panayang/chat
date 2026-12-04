//! PIV / X.509 client-certificate credential management and verification.
//! The TLS layer (or an explicit verified peer certificate extractor) is
//! responsible for chain validation, trust anchors, and revocation/OCSP/CRL
//! checks before passing the peer leaf certificate DER here.

use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row};
use uuid::Uuid;

pub const MAX_CERT_DER_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PivCredential {
    pub id: Uuid,
    pub label: String,
    pub subject_cn: String,
    pub active: bool,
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

fn valid_label(value: &str) -> bool {
    let trimmed = value.trim();
    !trimmed.is_empty() && trimmed.len() <= 128 && !trimmed.chars().any(char::is_control)
}

pub async fn enroll_credential(
    pool: &PgPool,
    user_id: Uuid,
    label: &str,
    subject_cn: &str,
    cert_der: &[u8],
) -> Result<Uuid, PivError> {
    if !valid_label(label) || !valid_label(subject_cn) {
        return Err(PivError::InvalidInput);
    }
    let fingerprint = fingerprint_der(cert_der)?;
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
    let inserted = sqlx::query(
        "INSERT INTO auth_piv_credentials (id, user_id, label, subject_cn, sha256_fingerprint)
         VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (sha256_fingerprint) DO NOTHING",
    )
    .bind(id)
    .bind(user_id)
    .bind(label.trim())
    .bind(subject_cn.trim())
    .bind(fingerprint.as_slice())
    .execute(&mut *tx)
    .await
    .map_err(|_| PivError::Database)?;
    if inserted.rows_affected() == 0 {
        return Err(PivError::AlreadyEnrolled);
    }
    tx.commit().await.map_err(|_| PivError::Database)?;
    Ok(id)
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

pub async fn revoke_credential(
    pool: &PgPool,
    user_id: Uuid,
    credential_id: Uuid,
) -> Result<(), PivError> {
    let updated = sqlx::query(
        "UPDATE auth_piv_credentials
         SET revoked_at = now()
         WHERE id = $1 AND user_id = $2 AND revoked_at IS NULL",
    )
    .bind(credential_id)
    .bind(user_id)
    .execute(pool)
    .await
    .map_err(|_| PivError::Database)?;
    if updated.rows_affected() == 0 {
        return Err(PivError::NotFound);
    }
    Ok(())
}

/// Look up an active user owning a non-revoked PIV certificate matching `cert_der`.
pub async fn verify_peer_certificate(pool: &PgPool, cert_der: &[u8]) -> Result<Uuid, PivError> {
    let fingerprint = fingerprint_der(cert_der)?;
    let row = sqlx::query(
        "SELECT u.id
         FROM auth_piv_credentials c
         JOIN auth_users u ON u.id = c.user_id
         WHERE c.sha256_fingerprint = $1
           AND c.revoked_at IS NULL
           AND u.state = 'active'",
    )
    .bind(fingerprint.as_slice())
    .fetch_optional(pool)
    .await
    .map_err(|_| PivError::Database)?;
    row.map(|r| r.get("id")).ok_or(PivError::Unauthorized)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_rejects_empty_oversized_and_non_der() {
        assert_eq!(fingerprint_der(&[]), Err(PivError::InvalidCertificate));
        assert_eq!(fingerprint_der(&[0x04, 0x01, 0x00]), Err(PivError::InvalidCertificate));
        let oversized = vec![0x30u8; MAX_CERT_DER_BYTES + 1];
        assert_eq!(fingerprint_der(&oversized), Err(PivError::InvalidCertificate));
        let valid = [0x30, 0x82, 0x01, 0x00];
        let fp = fingerprint_der(&valid).unwrap();
        assert_eq!(fp.len(), 32);
    }
}
