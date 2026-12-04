//! Server-side passkey enrollment and second-factor login for existing accounts.
//! No HTTP endpoints or client integration are exposed by this module yet.
use crate::{
    ENROLLMENT_ATTEMPTS, Error, NONCE_SIZE, Registration, digest, passkeys::PasskeyCeremonies,
    sessions::SessionToken, token, verify_totp,
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chacha20poly1305::{
    XChaCha20Poly1305, XNonce,
    aead::{Aead, KeyInit, Payload},
};
use sha2::{Digest, Sha256};
use sqlx::{Postgres, Row, Transaction};
use std::sync::Arc;
use uuid::Uuid;
use webauthn_rs::prelude::{
    CreationChallengeResponse, Passkey, PublicKeyCredential, RegisterPublicKeyCredential,
    RequestChallengeResponse,
};
use zeroize::Zeroizing;

const MAX_KEYS: i64 = 32;
const MFA_ATTEMPTS: i32 = 5;
#[derive(Debug)]
pub struct PasskeyInfo {
    pub id: Uuid,
    pub label: String,
    pub created_unix: i64,
}
#[derive(Clone)]
pub struct PasskeyRegistry {
    auth: Registration,
    ceremonies: Arc<PasskeyCeremonies>,
    rp_id: Arc<str>,
}
impl PasskeyRegistry {
    pub fn new(auth: Registration, rp_id: &str, origin: &str) -> Result<Self, Error> {
        Ok(Self {
            auth,
            ceremonies: Arc::new(PasskeyCeremonies::new(rp_id, origin)?),
            rp_id: Arc::from(rp_id),
        })
    }
    fn revoke_binding(session: &str, target: Uuid) -> Result<Zeroizing<String>, Error> {
        let session_digest =
            digest(b"chat-session-v1:", session).map_err(|_| Error::InvalidCredentials)?;
        let mut hash = Sha256::new();
        hash.update(b"chat-passkey-revoke-stepup-v1:");
        hash.update(session_digest);
        hash.update(target.as_bytes());
        Ok(Zeroizing::new(URL_SAFE_NO_PAD.encode(hash.finalize())))
    }
    fn add_binding(session: &str) -> Result<Zeroizing<String>, Error> {
        let session_digest =
            digest(b"chat-session-v1:", session).map_err(|_| Error::InvalidCredentials)?;
        let mut hash = Sha256::new();
        hash.update(b"chat-passkey-add-stepup-v1:");
        hash.update(session_digest);
        Ok(Zeroizing::new(URL_SAFE_NO_PAD.encode(hash.finalize())))
    }
    /// Begin a fresh assertion, bound to adding a passkey in this session.
    pub async fn start_passkey_add_verification(
        &self,
        session: &str,
    ) -> Result<(RequestChallengeResponse, Zeroizing<String>), Error> {
        let binding = Self::add_binding(session)?;
        let mut tx = self.auth.pool.begin().await.map_err(|_| Error::Database)?;
        let (_, user) = self.lock_exclusive(&mut tx, session).await?;
        let row = sqlx::query("SELECT mfa_attempts,mfa_window_start < clock_timestamp()-interval '15 minutes' AS expired FROM auth_users WHERE id=$1 AND state='active'")
            .bind(user).fetch_one(&mut *tx).await.map_err(|_| Error::Database)?;
        if !row.get::<bool, _>("expired") && row.get::<i32, _>("mfa_attempts") >= MFA_ATTEMPTS {
            return Err(Error::InvalidCredentials);
        }
        let rows: Vec<String> = sqlx::query_scalar("SELECT credential_json FROM auth_passkeys WHERE user_id=$1 AND rp_id=$2 AND revoked_at IS NULL ORDER BY id LIMIT 33")
            .bind(user).bind(self.rp_id.as_ref()).fetch_all(&mut *tx).await.map_err(|_| Error::Database)?;
        if rows.is_empty() || rows.len() >= MAX_KEYS as usize {
            return Err(Error::InvalidInput);
        }
        let keys: Vec<Passkey> = rows
            .iter()
            .map(|value| serde_json::from_str(value).map_err(|_| Error::Crypto))
            .collect::<Result<_, _>>()?;
        let result = self
            .ceremonies
            .start_authentication(user, &binding, &keys)?;
        tx.commit().await.map_err(|_| Error::Database)?;
        Ok(result)
    }
    /// Verify the assertion and issue a short-lived, session-bound one-use grant.
    pub async fn finish_passkey_add_verification(
        &self,
        session: &str,
        handle: &str,
        response: &PublicKeyCredential,
    ) -> Result<Zeroizing<String>, Error> {
        let binding = Self::add_binding(session)?;
        let mut tx = self.auth.pool.begin().await.map_err(|_| Error::Database)?;
        let (session_id, user) = self.lock_exclusive(&mut tx, session).await?;
        let row = sqlx::query("SELECT mfa_attempts,mfa_window_start < clock_timestamp()-interval '15 minutes' AS expired FROM auth_users WHERE id=$1 AND state='active'")
            .bind(user).fetch_one(&mut *tx).await.map_err(|_| Error::Database)?;
        let expired: bool = row.get("expired");
        if !expired && row.get::<i32, _>("mfa_attempts") >= MFA_ATTEMPTS {
            return Err(Error::InvalidCredentials);
        }
        let verified = self
            .ceremonies
            .finish_authentication(user, &binding, handle, response);
        let (result, snapshot) = match verified {
            Ok(value)
                if value.0.user_verified()
                    && response
                        .response
                        .user_handle
                        .as_ref()
                        .is_none_or(|value| value.as_slice() == user.as_bytes()) =>
            {
                value
            }
            Ok(_) | Err(Error::InvalidCredentials) => {
                Self::record_login_failure(&mut tx, user, expired).await?;
                tx.commit().await.map_err(|_| Error::Database)?;
                return Err(Error::InvalidCredentials);
            }
            Err(error) => return Err(error),
        };
        let current: Option<String> = sqlx::query_scalar("SELECT credential_json FROM auth_passkeys WHERE credential_id=$1 AND user_id=$2 AND rp_id=$3 AND revoked_at IS NULL FOR UPDATE")
            .bind(result.cred_id().as_slice()).bind(user).bind(self.rp_id.as_ref()).fetch_optional(&mut *tx).await.map_err(|_| Error::Database)?;
        let mut key: Passkey = match current {
            Some(value) => serde_json::from_str(&value).map_err(|_| Error::Crypto)?,
            None => {
                Self::record_login_failure(&mut tx, user, expired).await?;
                tx.commit().await.map_err(|_| Error::Database)?;
                return Err(Error::InvalidCredentials);
            }
        };
        if serde_json::to_string(&key).map_err(|_| Error::Crypto)?
            != serde_json::to_string(&snapshot).map_err(|_| Error::Crypto)?
            || key.update_credential(&result).is_none()
        {
            Self::record_login_failure(&mut tx, user, expired).await?;
            tx.commit().await.map_err(|_| Error::Database)?;
            return Err(Error::InvalidCredentials);
        }
        let encoded = serde_json::to_string(&key).map_err(|_| Error::Crypto)?;
        sqlx::query("UPDATE auth_passkeys SET credential_json=$1 WHERE credential_id=$2 AND user_id=$3 AND revoked_at IS NULL")
            .bind(encoded).bind(result.cred_id().as_slice()).bind(user).execute(&mut *tx).await.map_err(|_| Error::Database)?;
        let grant = token()?;
        let grant_hash = digest(b"chat-passkey-add-grant-v1:", &grant)?;
        sqlx::query("DELETE FROM auth_passkey_add_grants WHERE session_id=$1 OR (user_id=$2 AND expires_at<=clock_timestamp())")
            .bind(session_id).bind(user).execute(&mut *tx).await.map_err(|_| Error::Database)?;
        sqlx::query("INSERT INTO auth_passkey_add_grants (digest,session_id,user_id,authorizing_credential_id,rp_id,expires_at) VALUES ($1,$2,$3,$4,$5,clock_timestamp()+interval '2 minutes')")
            .bind(grant_hash.as_slice()).bind(session_id).bind(user).bind(result.cred_id().as_slice()).bind(self.rp_id.as_ref()).execute(&mut *tx).await.map_err(|_| Error::Database)?;
        sqlx::query(
            "UPDATE auth_users SET mfa_attempts=0,mfa_window_start=clock_timestamp() WHERE id=$1",
        )
        .bind(user)
        .execute(&mut *tx)
        .await
        .map_err(|_| Error::Database)?;
        tx.commit().await.map_err(|_| Error::Database)?;
        Ok(grant)
    }
    async fn lock_add_grant(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        session_id: Uuid,
        user: Uuid,
        grant: &str,
    ) -> Result<Vec<u8>, Error> {
        let hash =
            digest(b"chat-passkey-add-grant-v1:", grant).map_err(|_| Error::InvalidCredentials)?;
        sqlx::query("SELECT g.digest FROM auth_passkey_add_grants g JOIN auth_passkeys p ON p.credential_id=g.authorizing_credential_id AND p.user_id=g.user_id AND p.rp_id=g.rp_id WHERE g.digest=$1 AND g.session_id=$2 AND g.user_id=$3 AND g.rp_id=$4 FOR UPDATE OF g,p")
            .bind(hash.as_slice()).bind(session_id).bind(user).bind(self.rp_id.as_ref()).fetch_optional(&mut **tx).await.map_err(|_| Error::Database)?;
        let exists = sqlx::query("SELECT g.digest FROM auth_passkey_add_grants g JOIN auth_passkeys p ON p.credential_id=g.authorizing_credential_id AND p.user_id=g.user_id AND p.rp_id=g.rp_id AND p.revoked_at IS NULL WHERE g.digest=$1 AND g.session_id=$2 AND g.user_id=$3 AND g.rp_id=$4 AND g.expires_at>clock_timestamp()")
            .bind(hash.as_slice()).bind(session_id).bind(user).bind(self.rp_id.as_ref()).fetch_optional(&mut **tx).await.map_err(|_| Error::Database)?;
        if exists.is_none() {
            return Err(Error::InvalidCredentials);
        }
        Ok(hash.to_vec())
    }
    pub async fn start_passkey_add_registration(
        &self,
        session: &str,
        grant: &str,
    ) -> Result<(CreationChallengeResponse, Zeroizing<String>), Error> {
        let mut tx = self.auth.pool.begin().await.map_err(|_| Error::Database)?;
        let (session_id, user) = self.lock_exclusive(&mut tx, session).await?;
        self.lock_add_grant(&mut tx, session_id, user, grant)
            .await?;
        let name: String = sqlx::query_scalar("SELECT username FROM auth_users WHERE id=$1")
            .bind(user)
            .fetch_one(&mut *tx)
            .await
            .map_err(|_| Error::Database)?;
        let rows: Vec<String> = sqlx::query_scalar("SELECT credential_json FROM auth_passkeys WHERE user_id=$1 AND rp_id=$2 AND revoked_at IS NULL ORDER BY id LIMIT 33").bind(user).bind(self.rp_id.as_ref()).fetch_all(&mut *tx).await.map_err(|_| Error::Database)?;
        if rows.len() >= MAX_KEYS as usize {
            return Err(Error::InvalidInput);
        }
        let keys: Vec<Passkey> = rows
            .iter()
            .map(|value| serde_json::from_str(value).map_err(|_| Error::Crypto))
            .collect::<Result<_, _>>()?;
        let result = self
            .ceremonies
            .start_registration(user, grant, &name, &keys)?;
        tx.commit().await.map_err(|_| Error::Database)?;
        Ok(result)
    }
    /// Recheck session, grant and authorizing credential before committing the new key.
    pub async fn finish_passkey_add_registration(
        &self,
        session: &str,
        grant: &str,
        handle: &str,
        response: &RegisterPublicKeyCredential,
        label: &str,
    ) -> Result<Uuid, Error> {
        if label.trim().is_empty() || label.len() > 100 || label.chars().any(char::is_control) {
            return Err(Error::InvalidInput);
        }
        let mut tx = self.auth.pool.begin().await.map_err(|_| Error::Database)?;
        let (session_id, user) = self.lock_exclusive(&mut tx, session).await?;
        let grant_hash = self
            .lock_add_grant(&mut tx, session_id, user, grant)
            .await?;
        let key = match self
            .ceremonies
            .finish_registration(user, grant, handle, response)
        {
            Ok(key) => key,
            Err(error) => {
                sqlx::query("DELETE FROM auth_passkey_add_grants WHERE digest=$1")
                    .bind(&grant_hash)
                    .execute(&mut *tx)
                    .await
                    .map_err(|_| Error::Database)?;
                tx.commit().await.map_err(|_| Error::Database)?;
                return Err(error);
            }
        };
        let encoded = serde_json::to_string(&key).map_err(|_| Error::Crypto)?;
        if encoded.len() > 65_536 || key.cred_id().is_empty() || key.cred_id().len() > 1024 {
            return Err(Error::InvalidInput);
        }
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM auth_passkeys WHERE user_id=$1 AND rp_id=$2 AND revoked_at IS NULL").bind(user).bind(self.rp_id.as_ref()).fetch_one(&mut *tx).await.map_err(|_| Error::Database)?;
        if count >= MAX_KEYS {
            return Err(Error::InvalidInput);
        }
        let id = Uuid::new_v4();
        let inserted = sqlx::query("INSERT INTO auth_passkeys (id,user_id,credential_id,credential_json,rp_id,label) VALUES ($1,$2,$3,$4,$5,$6) ON CONFLICT (credential_id) DO NOTHING")
            .bind(id).bind(user).bind(key.cred_id().as_slice()).bind(encoded).bind(self.rp_id.as_ref()).bind(label).execute(&mut *tx).await.map_err(|_| Error::Database)?.rows_affected();
        if inserted != 1 {
            return Err(Error::InvalidCredentials);
        }
        let consumed = sqlx::query(
            "DELETE FROM auth_passkey_add_grants WHERE digest=$1 AND expires_at>clock_timestamp()",
        )
        .bind(&grant_hash)
        .execute(&mut *tx)
        .await
        .map_err(|_| Error::Database)?
        .rows_affected();
        if consumed != 1 {
            return Err(Error::InvalidCredentials);
        }
        tx.commit().await.map_err(|_| Error::Database)?;
        Ok(id)
    }
    /// Begin a fresh, session- and target-bound assertion to revoke a passkey.
    pub async fn start_passkey_revoke(
        &self,
        session: &str,
        target: Uuid,
    ) -> Result<(RequestChallengeResponse, Zeroizing<String>), Error> {
        let binding = Self::revoke_binding(session, target)?;
        let mut tx = self.auth.pool.begin().await.map_err(|_| Error::Database)?;
        let (_, user) = self.lock_exclusive(&mut tx, session).await?;
        let row = sqlx::query("SELECT mfa_attempts,mfa_window_start < clock_timestamp()-interval '15 minutes' AS expired FROM auth_users WHERE id=$1 AND state='active'")
            .bind(user).fetch_one(&mut *tx).await.map_err(|_| Error::Database)?;
        if !row.get::<bool, _>("expired") && row.get::<i32, _>("mfa_attempts") >= MFA_ATTEMPTS {
            return Err(Error::InvalidCredentials);
        }
        let target_exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM auth_passkeys WHERE id=$1 AND user_id=$2 AND rp_id=$3 AND revoked_at IS NULL)")
            .bind(target).bind(user).bind(self.rp_id.as_ref()).fetch_one(&mut *tx).await.map_err(|_| Error::Database)?;
        if !target_exists {
            return Err(Error::InvalidCredentials);
        }
        let rows: Vec<String> = sqlx::query_scalar("SELECT credential_json FROM auth_passkeys WHERE user_id=$1 AND rp_id=$2 AND revoked_at IS NULL ORDER BY id LIMIT 33")
            .bind(user).bind(self.rp_id.as_ref()).fetch_all(&mut *tx).await.map_err(|_| Error::Database)?;
        if rows.is_empty() || rows.len() > MAX_KEYS as usize {
            return Err(Error::InvalidCredentials);
        }
        let keys: Vec<Passkey> = rows
            .iter()
            .map(|value| serde_json::from_str(value).map_err(|_| Error::Crypto))
            .collect::<Result<_, _>>()?;
        let ceremony = self
            .ceremonies
            .start_authentication(user, &binding, &keys)?;
        tx.commit().await.map_err(|_| Error::Database)?;
        Ok(ceremony)
    }
    /// Verify a fresh assertion and revoke the specified credential atomically.
    pub async fn finish_passkey_revoke(
        &self,
        session: &str,
        target: Uuid,
        handle: &str,
        response: &PublicKeyCredential,
    ) -> Result<(), Error> {
        let binding = Self::revoke_binding(session, target)?;
        let mut tx = self.auth.pool.begin().await.map_err(|_| Error::Database)?;
        let (_, user) = self.lock_exclusive(&mut tx, session).await?;
        let row = sqlx::query("SELECT mfa_attempts,mfa_window_start < clock_timestamp()-interval '15 minutes' AS expired,totp_ciphertext IS NOT NULL AND last_totp_counter IS NOT NULL AS has_totp FROM auth_users WHERE id=$1 AND state='active'")
            .bind(user).fetch_one(&mut *tx).await.map_err(|_| Error::Database)?;
        let expired: bool = row.get("expired");
        if !expired && row.get::<i32, _>("mfa_attempts") >= MFA_ATTEMPTS {
            return Err(Error::InvalidCredentials);
        }
        let verified = self
            .ceremonies
            .finish_authentication(user, &binding, handle, response);
        let (result, snapshot) = match verified {
            Ok(value)
                if value.0.user_verified()
                    && response
                        .response
                        .user_handle
                        .as_ref()
                        .is_none_or(|value| value.as_slice() == user.as_bytes()) =>
            {
                value
            }
            Ok(_) | Err(Error::InvalidCredentials) => {
                Self::record_login_failure(&mut tx, user, expired).await?;
                tx.commit().await.map_err(|_| Error::Database)?;
                return Err(Error::InvalidCredentials);
            }
            Err(error) => return Err(error),
        };
        let current: Option<String> = sqlx::query_scalar("SELECT credential_json FROM auth_passkeys WHERE credential_id=$1 AND user_id=$2 AND rp_id=$3 AND revoked_at IS NULL FOR UPDATE")
            .bind(result.cred_id().as_slice()).bind(user).bind(self.rp_id.as_ref()).fetch_optional(&mut *tx).await.map_err(|_| Error::Database)?;
        let mut key: Passkey = match current {
            Some(value) => serde_json::from_str(&value).map_err(|_| Error::Crypto)?,
            None => {
                Self::record_login_failure(&mut tx, user, expired).await?;
                tx.commit().await.map_err(|_| Error::Database)?;
                return Err(Error::InvalidCredentials);
            }
        };
        if serde_json::to_string(&key).map_err(|_| Error::Crypto)?
            != serde_json::to_string(&snapshot).map_err(|_| Error::Crypto)?
            || key.update_credential(&result).is_none()
        {
            Self::record_login_failure(&mut tx, user, expired).await?;
            tx.commit().await.map_err(|_| Error::Database)?;
            return Err(Error::InvalidCredentials);
        }
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM auth_passkeys WHERE user_id=$1 AND rp_id=$2 AND revoked_at IS NULL",
        )
        .bind(user)
        .bind(self.rp_id.as_ref())
        .fetch_one(&mut *tx)
        .await
        .map_err(|_| Error::Database)?;
        if !row.get::<bool, _>("has_totp") && count <= 1 {
            return Err(Error::InvalidInput);
        }
        let serialized = serde_json::to_string(&key).map_err(|_| Error::Crypto)?;
        sqlx::query("UPDATE auth_passkeys SET credential_json=$1 WHERE credential_id=$2 AND user_id=$3 AND revoked_at IS NULL")
            .bind(serialized).bind(result.cred_id().as_slice()).bind(user).execute(&mut *tx).await.map_err(|_| Error::Database)?;
        let changed = sqlx::query("UPDATE auth_passkeys SET revoked_at=clock_timestamp() WHERE id=$1 AND user_id=$2 AND rp_id=$3 AND revoked_at IS NULL")
            .bind(target).bind(user).bind(self.rp_id.as_ref()).execute(&mut *tx).await.map_err(|_| Error::Database)?.rows_affected();
        if changed != 1 {
            return Err(Error::InvalidCredentials);
        }
        sqlx::query(
            "UPDATE auth_users SET mfa_attempts=0,mfa_window_start=clock_timestamp() WHERE id=$1",
        )
        .bind(user)
        .execute(&mut *tx)
        .await
        .map_err(|_| Error::Database)?;
        tx.commit().await.map_err(|_| Error::Database)
    }
    /// Begin the first factor enrollment using the one-time registration bearer.
    /// A pending user cannot log in until this ceremony commits successfully.
    pub async fn start_initial_registration(
        &self,
        user: Uuid,
        enrollment: &str,
    ) -> Result<(CreationChallengeResponse, Zeroizing<String>), Error> {
        let hash =
            digest(b"chat-enroll-v1:", enrollment).map_err(|_| Error::EnrollmentUnavailable)?;
        let mut tx = self.auth.pool.begin().await.map_err(|_| Error::Database)?;
        sqlx::query("SELECT id FROM auth_users WHERE id=$1 FOR UPDATE")
            .bind(user)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|_| Error::Database)?;
        let name: Option<String> = sqlx::query_scalar("SELECT username FROM auth_users WHERE id=$1 AND state='pending_mfa' AND enrollment_digest=$2 AND enrollment_expires_at>clock_timestamp() AND enrollment_attempts<$3")
            .bind(user).bind(hash.as_slice()).bind(ENROLLMENT_ATTEMPTS).fetch_optional(&mut *tx).await.map_err(|_| Error::Database)?;
        let name = name.ok_or(Error::EnrollmentUnavailable)?;
        let existing: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM auth_passkeys WHERE user_id=$1 AND revoked_at IS NULL)",
        )
        .bind(user)
        .fetch_one(&mut *tx)
        .await
        .map_err(|_| Error::Database)?;
        if existing {
            return Err(Error::EnrollmentUnavailable);
        }
        let result = self
            .ceremonies
            .start_registration(user, enrollment, &name, &[])?;
        tx.commit().await.map_err(|_| Error::Database)?;
        Ok(result)
    }
    /// Activate and insert the first passkey atomically, rechecking bearer,
    /// expiry and account state after WebAuthn verification.
    pub async fn finish_initial_registration(
        &self,
        user: Uuid,
        enrollment: &str,
        handle: &str,
        response: &RegisterPublicKeyCredential,
        label: &str,
    ) -> Result<Uuid, Error> {
        if label.trim().is_empty() || label.len() > 100 || label.chars().any(char::is_control) {
            return Err(Error::InvalidInput);
        }
        let hash =
            digest(b"chat-enroll-v1:", enrollment).map_err(|_| Error::EnrollmentUnavailable)?;
        let available: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM auth_users WHERE id=$1 AND state='pending_mfa' AND enrollment_digest=$2 AND enrollment_expires_at>clock_timestamp() AND enrollment_attempts<$3)")
            .bind(user).bind(hash.as_slice()).bind(ENROLLMENT_ATTEMPTS).fetch_one(&self.auth.pool).await.map_err(|_| Error::Database)?;
        if !available {
            return Err(Error::EnrollmentUnavailable);
        }
        let key = match self
            .ceremonies
            .finish_registration(user, enrollment, handle, response)
        {
            Ok(key) => key,
            Err(error) => {
                sqlx::query("UPDATE auth_users SET enrollment_attempts=enrollment_attempts+1 WHERE id=$1 AND state='pending_mfa' AND enrollment_digest=$2 AND enrollment_expires_at>clock_timestamp() AND enrollment_attempts<$3")
                    .bind(user).bind(hash.as_slice()).bind(ENROLLMENT_ATTEMPTS).execute(&self.auth.pool).await.map_err(|_| Error::Database)?;
                return Err(error);
            }
        };
        let encoded = serde_json::to_string(&key).map_err(|_| Error::Crypto)?;
        if encoded.len() > 65_536 || key.cred_id().is_empty() || key.cred_id().len() > 1024 {
            return Err(Error::InvalidInput);
        }
        let mut tx = self.auth.pool.begin().await.map_err(|_| Error::Database)?;
        let row: Option<Uuid> = sqlx::query_scalar("SELECT id FROM auth_users WHERE id=$1 AND state='pending_mfa' AND enrollment_digest=$2 AND enrollment_expires_at>clock_timestamp() AND enrollment_attempts<$3 FOR UPDATE")
            .bind(user).bind(hash.as_slice()).bind(ENROLLMENT_ATTEMPTS).fetch_optional(&mut *tx).await.map_err(|_| Error::Database)?;
        if row.is_none() {
            return Err(Error::EnrollmentUnavailable);
        }
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM auth_passkeys WHERE user_id=$1 AND revoked_at IS NULL)",
        )
        .bind(user)
        .fetch_one(&mut *tx)
        .await
        .map_err(|_| Error::Database)?;
        if exists {
            return Err(Error::EnrollmentUnavailable);
        }
        let id = Uuid::new_v4();
        let inserted = sqlx::query("INSERT INTO auth_passkeys (id,user_id,credential_id,credential_json,rp_id,label) VALUES ($1,$2,$3,$4,$5,$6) ON CONFLICT (credential_id) DO NOTHING")
            .bind(id).bind(user).bind(key.cred_id().as_slice()).bind(encoded).bind(self.rp_id.as_ref()).bind(label).execute(&mut *tx).await.map_err(|_| Error::Database)?.rows_affected();
        if inserted != 1 {
            return Err(Error::InvalidCredentials);
        }
        let updated = sqlx::query("UPDATE auth_users SET state='active',enrollment_digest=NULL,enrollment_expires_at=NULL,totp_ciphertext=NULL,last_totp_counter=NULL WHERE id=$1 AND state='pending_mfa' AND enrollment_digest=$2 AND enrollment_expires_at>clock_timestamp() AND enrollment_attempts<$3")
            .bind(user).bind(hash.as_slice()).bind(ENROLLMENT_ATTEMPTS).execute(&mut *tx).await.map_err(|_| Error::Database)?.rows_affected();
        if updated != 1 {
            return Err(Error::EnrollmentUnavailable);
        }
        tx.commit().await.map_err(|_| Error::Database)?;
        Ok(id)
    }
    // Take the account lock before the session lock, matching all other auth
    // transactions; an exclusive account lock serializes credential changes.
    async fn lock_exclusive(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        session: &str,
    ) -> Result<(Uuid, Uuid), Error> {
        let hash = digest(b"chat-session-v1:", session).map_err(|_| Error::InvalidCredentials)?;
        let user: Option<Uuid> =
            sqlx::query_scalar("SELECT user_id FROM auth_sessions WHERE digest=$1")
                .bind(hash.as_slice())
                .fetch_optional(&mut **tx)
                .await
                .map_err(|_| Error::Database)?;
        let user = user.ok_or(Error::InvalidCredentials)?;
        let active: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM auth_users WHERE id=$1 AND state='active' FOR UPDATE",
        )
        .bind(user)
        .fetch_optional(&mut **tx)
        .await
        .map_err(|_| Error::Database)?;
        if active.is_none() {
            return Err(Error::InvalidCredentials);
        }
        let (session_id, actual_user) = self.auth.lock_session(tx, session).await?;
        if user != actual_user {
            return Err(Error::InvalidCredentials);
        }
        Ok((session_id, user))
    }
    // Caller holds the account row lock. Bad codes are recorded by the caller
    // in the same transaction, including malformed and replayed codes.
    async fn verify_fresh_totp(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        user: Uuid,
        code: &str,
    ) -> Result<(), Error> {
        let row = sqlx::query("SELECT totp_ciphertext,last_totp_counter,mfa_attempts,mfa_window_start < clock_timestamp()-interval '15 minutes' AS expired, floor(extract(epoch from clock_timestamp()))::bigint AS unix_seconds FROM auth_users WHERE id=$1 AND state='active'")
            .bind(user).fetch_one(&mut **tx).await.map_err(|_| Error::Database)?;
        let expired: bool = row.get("expired");
        let attempts: i32 = row.get("mfa_attempts");
        if !expired && attempts >= MFA_ATTEMPTS {
            return Err(Error::InvalidCredentials);
        }
        let bytes: Option<Vec<u8>> = row.get("totp_ciphertext");
        let Some(bytes) = bytes else {
            return Err(Error::InvalidCredentials);
        };
        if bytes.len() < NONCE_SIZE + 16 {
            return Err(Error::Crypto);
        }
        let cipher = XChaCha20Poly1305::new_from_slice(self.auth.encryption_key.as_ref())
            .map_err(|_| Error::Crypto)?;
        let secret = Zeroizing::new(
            cipher
                .decrypt(
                    XNonce::from_slice(&bytes[..NONCE_SIZE]),
                    Payload {
                        msg: &bytes[NONCE_SIZE..],
                        aad: user.as_bytes(),
                    },
                )
                .map_err(|_| Error::Crypto)?,
        );
        let now: i64 = row.get("unix_seconds");
        let last: Option<i64> = row.get("last_totp_counter");
        match verify_totp(
            &secret,
            code,
            u64::try_from(now).map_err(|_| Error::Crypto)?,
            last,
        ) {
            Ok(counter) => {
                sqlx::query("UPDATE auth_users SET last_totp_counter=$1,mfa_attempts=0,mfa_window_start=clock_timestamp() WHERE id=$2").bind(counter).bind(user).execute(&mut **tx).await.map_err(|_| Error::Database)?;
                Ok(())
            }
            Err(Error::InvalidCode) => {
                sqlx::query("UPDATE auth_users SET mfa_attempts=CASE WHEN $2 THEN 1 ELSE mfa_attempts+1 END,mfa_window_start=CASE WHEN $2 THEN clock_timestamp() ELSE mfa_window_start END WHERE id=$1").bind(user).bind(expired).execute(&mut **tx).await.map_err(|_| Error::Database)?;
                Err(Error::InvalidCode)
            }
            Err(error) => Err(error),
        }
    }
    async fn step_up(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        user: Uuid,
        code: &str,
    ) -> Result<bool, Error> {
        match self.verify_fresh_totp(tx, user, code).await {
            Ok(()) => Ok(true),
            Err(Error::InvalidCode) => Ok(false),
            Err(error) => Err(error),
        }
    }
    /// A valid session and a fresh, non-replayed TOTP are both required.
    pub async fn start_registration(
        &self,
        session: &str,
        code: &str,
    ) -> Result<(CreationChallengeResponse, Zeroizing<String>), Error> {
        let mut tx = self.auth.pool.begin().await.map_err(|_| Error::Database)?;
        let (_, user) = self.lock_exclusive(&mut tx, session).await?;
        if !self.step_up(&mut tx, user, code).await? {
            tx.commit().await.map_err(|_| Error::Database)?;
            return Err(Error::InvalidCredentials);
        }
        let name: String = sqlx::query_scalar("SELECT username FROM auth_users WHERE id=$1")
            .bind(user)
            .fetch_one(&mut *tx)
            .await
            .map_err(|_| Error::Database)?;
        let rows: Vec<String> = sqlx::query_scalar("SELECT credential_json FROM auth_passkeys WHERE user_id=$1 AND rp_id=$2 AND revoked_at IS NULL ORDER BY id LIMIT 33").bind(user).bind(self.rp_id.as_ref()).fetch_all(&mut *tx).await.map_err(|_| Error::Database)?;
        if rows.len() >= MAX_KEYS as usize {
            return Err(Error::InvalidInput);
        }
        let keys: Vec<Passkey> = rows
            .iter()
            .map(|json| serde_json::from_str(json).map_err(|_| Error::Crypto))
            .collect::<Result<_, _>>()?;
        let result = self
            .ceremonies
            .start_registration(user, session, &name, &keys)?;
        tx.commit().await.map_err(|_| Error::Database)?;
        Ok(result)
    }
    /// Revalidates the session under lock before inserting the globally unique key.
    pub async fn finish_registration(
        &self,
        session: &str,
        handle: &str,
        response: &RegisterPublicKeyCredential,
        label: &str,
    ) -> Result<Uuid, Error> {
        if label.trim().is_empty() || label.len() > 100 || label.chars().any(char::is_control) {
            return Err(Error::InvalidInput);
        }
        let (_, user) = self.auth.authenticate_session(session).await?;
        let key = self
            .ceremonies
            .finish_registration(user, session, handle, response)?;
        let encoded = serde_json::to_string(&key).map_err(|_| Error::Crypto)?;
        if encoded.len() > 65536 || key.cred_id().is_empty() || key.cred_id().len() > 1024 {
            return Err(Error::InvalidInput);
        }
        let mut tx = self.auth.pool.begin().await.map_err(|_| Error::Database)?;
        let (_, actual_user) = self.lock_exclusive(&mut tx, session).await?;
        if actual_user != user {
            return Err(Error::InvalidCredentials);
        }
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM auth_passkeys WHERE user_id=$1 AND rp_id=$2 AND revoked_at IS NULL").bind(user).bind(self.rp_id.as_ref()).fetch_one(&mut *tx).await.map_err(|_| Error::Database)?;
        if count >= MAX_KEYS {
            return Err(Error::InvalidInput);
        }
        let id = Uuid::new_v4();
        let inserted = sqlx::query("INSERT INTO auth_passkeys (id,user_id,credential_id,credential_json,rp_id,label) VALUES ($1,$2,$3,$4,$5,$6) ON CONFLICT (credential_id) DO NOTHING")
            .bind(id).bind(user).bind(key.cred_id().as_slice()).bind(encoded).bind(self.rp_id.as_ref()).bind(label).execute(&mut *tx).await.map_err(|_| Error::Database)?.rows_affected();
        if inserted != 1 {
            return Err(Error::InvalidCredentials);
        }
        tx.commit().await.map_err(|_| Error::Database)?;
        Ok(id)
    }
    pub async fn list(&self, session: &str) -> Result<Vec<PasskeyInfo>, Error> {
        let mut tx = self.auth.pool.begin().await.map_err(|_| Error::Database)?;
        let (_, user) = self.auth.lock_session(&mut tx, session).await?;
        let rows = sqlx::query("SELECT id,label,floor(extract(epoch from created_at))::bigint AS created_unix FROM auth_passkeys WHERE user_id=$1 AND rp_id=$2 AND revoked_at IS NULL ORDER BY created_at,id LIMIT 32").bind(user).bind(self.rp_id.as_ref()).fetch_all(&mut *tx).await.map_err(|_| Error::Database)?;
        let result = rows
            .into_iter()
            .map(|row| PasskeyInfo {
                id: row.get("id"),
                label: row.get("label"),
                created_unix: row.get("created_unix"),
            })
            .collect();
        tx.commit().await.map_err(|_| Error::Database)?;
        Ok(result)
    }
    // Lock account then password-stage challenge, matching TOTP login ordering.
    async fn lock_login_challenge(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        challenge: &str,
    ) -> Result<(Uuid, Vec<u8>, bool), Error> {
        let hash = digest(b"chat-login-challenge-v1:", challenge)
            .map_err(|_| Error::InvalidCredentials)?
            .to_vec();
        let user: Option<Uuid> = sqlx::query_scalar("SELECT user_id FROM auth_login_challenges WHERE digest=$1 AND consumed_at IS NULL AND expires_at>clock_timestamp()").bind(&hash).fetch_optional(&mut **tx).await.map_err(|_| Error::Database)?;
        let user = user.ok_or(Error::InvalidCredentials)?;
        sqlx::query("SELECT id FROM auth_users WHERE id=$1 FOR UPDATE")
            .bind(user)
            .fetch_optional(&mut **tx)
            .await
            .map_err(|_| Error::Database)?;
        sqlx::query(
            "SELECT digest FROM auth_login_challenges WHERE digest=$1 AND user_id=$2 FOR UPDATE",
        )
        .bind(&hash)
        .bind(user)
        .fetch_optional(&mut **tx)
        .await
        .map_err(|_| Error::Database)?;
        let valid = sqlx::query("SELECT 1 FROM auth_login_challenges WHERE digest=$1 AND user_id=$2 AND consumed_at IS NULL AND expires_at>clock_timestamp()").bind(&hash).bind(user).fetch_optional(&mut **tx).await.map_err(|_| Error::Database)?.is_some();
        let row = sqlx::query("SELECT mfa_attempts,mfa_window_start < clock_timestamp()-interval '15 minutes' AS expired FROM auth_users WHERE id=$1 AND state='active'").bind(user).fetch_optional(&mut **tx).await.map_err(|_| Error::Database)?.ok_or(Error::InvalidCredentials)?;
        let expired: bool = row.get("expired");
        let attempts: i32 = row.get("mfa_attempts");
        if !valid || (!expired && attempts >= MFA_ATTEMPTS) {
            return Err(Error::InvalidCredentials);
        }
        Ok((user, hash, expired))
    }
    async fn record_login_failure(
        tx: &mut Transaction<'_, Postgres>,
        user: Uuid,
        expired: bool,
    ) -> Result<(), Error> {
        sqlx::query("UPDATE auth_users SET mfa_attempts=CASE WHEN $2 THEN 1 ELSE mfa_attempts+1 END,mfa_window_start=CASE WHEN $2 THEN clock_timestamp() ELSE mfa_window_start END WHERE id=$1").bind(user).bind(expired).execute(&mut **tx).await.map_err(|_| Error::Database)?;
        Ok(())
    }
    /// A valid password-stage challenge is required; no account or credential
    /// is identified by untrusted client input.
    pub async fn start_login(
        &self,
        challenge: &str,
    ) -> Result<(RequestChallengeResponse, Zeroizing<String>), Error> {
        let mut tx = self.auth.pool.begin().await.map_err(|_| Error::Database)?;
        let (user, _, _) = self.lock_login_challenge(&mut tx, challenge).await?;
        let rows: Vec<String> = sqlx::query_scalar("SELECT credential_json FROM auth_passkeys WHERE user_id=$1 AND rp_id=$2 AND revoked_at IS NULL ORDER BY id LIMIT 33").bind(user).bind(self.rp_id.as_ref()).fetch_all(&mut *tx).await.map_err(|_| Error::Database)?;
        if rows.is_empty() || rows.len() > MAX_KEYS as usize {
            return Err(Error::InvalidCredentials);
        }
        let keys: Vec<Passkey> = rows
            .iter()
            .map(|value| serde_json::from_str(value).map_err(|_| Error::Crypto))
            .collect::<Result<_, _>>()?;
        let result = self
            .ceremonies
            .start_authentication(user, challenge, &keys)?;
        tx.commit().await.map_err(|_| Error::Database)?;
        Ok(result)
    }
    /// Atomically checks the active challenge, signature, current credential
    /// snapshot and revocation; updates credential state and issues a session.
    pub async fn finish_login(
        &self,
        challenge: &str,
        handle: &str,
        response: &PublicKeyCredential,
        device_label: &str,
    ) -> Result<SessionToken, Error> {
        if device_label.trim().is_empty()
            || device_label.len() > 100
            || device_label.chars().any(char::is_control)
        {
            return Err(Error::InvalidInput);
        }
        let mut tx = self.auth.pool.begin().await.map_err(|_| Error::Database)?;
        let (user, challenge_hash, expired) = self.lock_login_challenge(&mut tx, challenge).await?;
        let verified = self
            .ceremonies
            .finish_authentication(user, challenge, handle, response);
        let (result, snapshot) = match verified {
            Ok(value)
                if value.0.user_verified()
                    && response
                        .response
                        .user_handle
                        .as_ref()
                        .is_none_or(|handle| handle.as_slice() == user.as_bytes()) =>
            {
                value
            }
            Ok(_) | Err(Error::InvalidCredentials) => {
                Self::record_login_failure(&mut tx, user, expired).await?;
                tx.commit().await.map_err(|_| Error::Database)?;
                return Err(Error::InvalidCredentials);
            }
            Err(error) => return Err(error),
        };
        let current: Option<String> = sqlx::query_scalar("SELECT credential_json FROM auth_passkeys WHERE credential_id=$1 AND user_id=$2 AND rp_id=$3 AND revoked_at IS NULL FOR UPDATE").bind(result.cred_id().as_slice()).bind(user).bind(self.rp_id.as_ref()).fetch_optional(&mut *tx).await.map_err(|_| Error::Database)?;
        let mut key: Passkey = match current {
            Some(value) => serde_json::from_str(&value).map_err(|_| Error::Crypto)?,
            None => {
                Self::record_login_failure(&mut tx, user, expired).await?;
                tx.commit().await.map_err(|_| Error::Database)?;
                return Err(Error::InvalidCredentials);
            }
        };
        // The verifier saw a snapshot at ceremony start. Reject if a concurrent
        // login or local mutation changed it, then require a fresh ceremony.
        if serde_json::to_string(&key).map_err(|_| Error::Crypto)?
            != serde_json::to_string(&snapshot).map_err(|_| Error::Crypto)?
            || key.update_credential(&result).is_none()
        {
            Self::record_login_failure(&mut tx, user, expired).await?;
            tx.commit().await.map_err(|_| Error::Database)?;
            return Err(Error::InvalidCredentials);
        }
        let serialized = serde_json::to_string(&key).map_err(|_| Error::Crypto)?;
        sqlx::query("UPDATE auth_passkeys SET credential_json=$1 WHERE credential_id=$2 AND user_id=$3 AND revoked_at IS NULL").bind(serialized).bind(result.cred_id().as_slice()).bind(user).execute(&mut *tx).await.map_err(|_| Error::Database)?;
        let value = token()?;
        let session_hash = digest(b"chat-session-v1:", &value)?;
        let session_id = Uuid::new_v4();
        sqlx::query("UPDATE auth_users SET mfa_attempts=0,mfa_window_start=clock_timestamp(),password_attempts=0,password_window_start=clock_timestamp() WHERE id=$1").bind(user).execute(&mut *tx).await.map_err(|_| Error::Database)?;
        let consumed = sqlx::query(
            "UPDATE auth_login_challenges SET consumed_at=clock_timestamp() WHERE digest=$1 AND consumed_at IS NULL AND expires_at>clock_timestamp()",
        )
        .bind(&challenge_hash)
        .execute(&mut *tx)
        .await
        .map_err(|_| Error::Database)?
        .rows_affected();
        if consumed != 1 {
            return Err(Error::InvalidCredentials);
        }
        sqlx::query("INSERT INTO auth_sessions (id,user_id,digest,device_label,expires_at) VALUES ($1,$2,$3,$4,clock_timestamp()+interval '8 hours')").bind(session_id).bind(user).bind(session_hash.as_slice()).bind(device_label).execute(&mut *tx).await.map_err(|_| Error::Database)?;
        tx.commit().await.map_err(|_| Error::Database)?;
        Ok(SessionToken {
            id: session_id,
            token: value,
        })
    }
    /// Revocation requires a fresh TOTP; the credential ID remains reserved.
    pub async fn revoke(&self, session: &str, code: &str, id: Uuid) -> Result<(), Error> {
        let mut tx = self.auth.pool.begin().await.map_err(|_| Error::Database)?;
        let (_, user) = self.lock_exclusive(&mut tx, session).await?;
        if !self.step_up(&mut tx, user, code).await? {
            tx.commit().await.map_err(|_| Error::Database)?;
            return Err(Error::InvalidCredentials);
        }
        let count = sqlx::query("UPDATE auth_passkeys SET revoked_at=clock_timestamp() WHERE id=$1 AND user_id=$2 AND rp_id=$3 AND revoked_at IS NULL").bind(id).bind(user).bind(self.rp_id.as_ref()).execute(&mut *tx).await.map_err(|_| Error::Database)?.rows_affected();
        if count != 1 {
            return Err(Error::InvalidCredentials);
        }
        tx.commit().await.map_err(|_| Error::Database)
    }
}
