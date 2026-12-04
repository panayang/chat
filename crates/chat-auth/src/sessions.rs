//! Password -> one-time TOTP challenge -> short-lived, revocable sessions.
//! Per-account limits here do not replace IP/global throttles at the network edge.
use super::{
    Error, Registration, decrypt_totp_secret, digest, hash_password, token, verify_password,
    verify_totp,
};
use sqlx::Row;
use uuid::Uuid;
use zeroize::Zeroizing;

const PASSWORD_ATTEMPTS: i32 = 5;
const MFA_ATTEMPTS: i32 = 5;

pub struct SessionToken {
    pub id: Uuid,
    pub token: Zeroizing<String>,
}
pub type Session = SessionToken;
pub type SessionManager = Registration;
#[derive(Debug)]
pub struct SessionInfo {
    pub id: Uuid,
    pub device_label: String,
    pub created_unix: i64,
    pub last_seen_unix: i64,
    pub expires_unix: i64,
}
#[derive(Debug)]
pub struct SecurityEvent {
    pub id: i64,
    pub kind: String,
    pub created_unix: i64,
}
pub struct SecurityEventPage {
    pub items: Vec<SecurityEvent>,
    pub next_before: Option<i64>,
}

impl Registration {
    pub fn pool(&self) -> &sqlx::PgPool {
        &self.pool
    }

    pub async fn login_with_piv(
        &self,
        cert_der: &[u8],
        device_label: &str,
    ) -> Result<SessionToken, Error> {
        self.login_with_piv_with_crl(cert_der, None, device_label)
            .await
    }

    pub async fn login_with_piv_with_crl(
        &self,
        cert_der: &[u8],
        crl_der: Option<&[u8]>,
        device_label: &str,
    ) -> Result<SessionToken, Error> {
        if device_label.trim().is_empty()
            || device_label.len() > 100
            || device_label.chars().any(char::is_control)
        {
            return Err(Error::InvalidInput);
        }
        let value = token()?;
        let session_hash = digest(b"chat-session-v1:", &value)?;
        let id = Uuid::new_v4();
        let mut tx = self.pool.begin().await.map_err(|_| Error::Database)?;
        let user = crate::piv::verify_peer_certificate_in_tx(&mut tx, cert_der, crl_der)
            .await
            .map_err(|err| match err {
                crate::piv::PivError::Database => Error::Database,
                _ => Error::InvalidCredentials,
            })?;
        sqlx::query("INSERT INTO auth_sessions (id,user_id,digest,device_label,expires_at) VALUES ($1,$2,$3,$4,clock_timestamp()+interval '8 hours')")
            .bind(id)
            .bind(user)
            .bind(session_hash.as_slice())
            .bind(device_label.trim())
            .execute(&mut *tx)
            .await
            .map_err(|_| Error::Database)?;
        tx.commit().await.map_err(|_| Error::Database)?;
        Ok(SessionToken { id, token: value })
    }
    /// Local operator action: disable an active account and revoke its sessions
    /// and login challenges atomically. This is intentionally not an HTTP API.
    pub async fn disable_user(&self, user: Uuid) -> Result<(), Error> {
        let mut tx = self.pool.begin().await.map_err(|_| Error::Database)?;
        let updated =
            sqlx::query("UPDATE auth_users SET state='disabled' WHERE id=$1 AND state='active'")
                .bind(user)
                .execute(&mut *tx)
                .await
                .map_err(|_| Error::Database)?
                .rows_affected();
        if updated != 1 {
            return Err(Error::InvalidInput);
        }
        sqlx::query("UPDATE auth_sessions SET revoked_at=clock_timestamp() WHERE user_id=$1 AND revoked_at IS NULL")
            .bind(user).execute(&mut *tx).await.map_err(|_| Error::Database)?;
        sqlx::query("UPDATE auth_login_challenges SET consumed_at=clock_timestamp() WHERE user_id=$1 AND consumed_at IS NULL")
            .bind(user).execute(&mut *tx).await.map_err(|_| Error::Database)?;
        tx.commit().await.map_err(|_| Error::Database)
    }
    /// A valid password yields only a five-minute challenge, never a session.
    /// Error details must be mapped to a generic login failure by the caller.
    pub async fn begin_login(
        &self,
        username: &str,
        password: &str,
    ) -> Result<Zeroizing<String>, Error> {
        if username.len() > 32 || password.len() > 1024 {
            return Err(Error::InvalidCredentials);
        }
        // Refuse excess work before touching account attempt counters. Waiting
        // for an unbounded number of hash slots would retain requests and secrets.
        let permit = self.try_hash_slot()?;
        // Every attempt consumes one of five slots; a correct password does not
        // reset the counter. Only completion of the second factor resets it.
        let row = sqlx::query("UPDATE auth_users SET password_attempts = CASE WHEN password_window_start < clock_timestamp() - interval '15 minutes' THEN 1 ELSE password_attempts + 1 END, password_window_start = CASE WHEN password_window_start < clock_timestamp() - interval '15 minutes' THEN clock_timestamp() ELSE password_window_start END WHERE username = $1 AND state = 'active' AND (password_window_start < clock_timestamp() - interval '15 minutes' OR password_attempts < $2) RETURNING id, password_hash")
            .bind(username).bind(PASSWORD_ATTEMPTS).fetch_optional(&self.pool).await.map_err(|_| Error::Database)?;
        let credentials: Option<(Uuid, String)> = row.map(|r| (r.get(0), r.get(1)));
        let password = Zeroizing::new(password.to_owned());
        let real_hash = credentials.as_ref().map(|(_, hash)| hash.clone());
        let valid = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            // A dummy Argon2 check reduces timing differences for unknown users.
            static DUMMY: std::sync::OnceLock<String> = std::sync::OnceLock::new();
            let hash = match real_hash {
                Some(hash) => hash,
                None => DUMMY
                    .get_or_init(|| {
                        hash_password("Dummy unique login passphrase 928!")
                            .expect("valid dummy password")
                    })
                    .clone(),
            };
            verify_password(&password, &hash).is_ok()
        })
        .await
        .map_err(|_| Error::Crypto)?;
        if !valid {
            return Err(Error::InvalidCredentials);
        }
        let Some((user, _)) = credentials else {
            return Err(Error::InvalidCredentials);
        };
        let challenge = token()?;
        let hash = digest(b"chat-login-challenge-v1:", &challenge)?;
        // The account lock serializes challenge issuance against local disable.
        let mut tx = self.pool.begin().await.map_err(|_| Error::Database)?;
        let active: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM auth_users WHERE id=$1 AND state='active' FOR SHARE",
        )
        .bind(user)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|_| Error::Database)?;
        if active.is_none() {
            return Err(Error::InvalidCredentials);
        }
        sqlx::query("INSERT INTO auth_login_challenges (digest,user_id,expires_at) VALUES ($1,$2,clock_timestamp()+interval '5 minutes')")
            .bind(hash.as_slice()).bind(user).execute(&mut *tx).await.map_err(|_| Error::Database)?;
        tx.commit().await.map_err(|_| Error::Database)?;
        Ok(challenge)
    }

    /// Each code can advance the user's TOTP counter only once across all devices.
    pub async fn finish_login(
        &self,
        challenge: &str,
        code: &str,
        device_label: &str,
    ) -> Result<SessionToken, Error> {
        if device_label.trim().is_empty()
            || device_label.len() > 100
            || device_label.chars().any(char::is_control)
        {
            return Err(Error::InvalidInput);
        }
        let challenge_hash = digest(b"chat-login-challenge-v1:", challenge)
            .map_err(|_| Error::InvalidCredentials)?;
        let mut tx = self.pool.begin().await.map_err(|_| Error::Database)?;
        let user: Option<Uuid> = sqlx::query_scalar("SELECT user_id FROM auth_login_challenges WHERE digest=$1 AND consumed_at IS NULL AND expires_at > clock_timestamp()")
            .bind(challenge_hash.as_slice()).fetch_optional(&mut *tx).await.map_err(|_| Error::Database)?;
        let user = user.ok_or(Error::InvalidCredentials)?;
        // Serialize all attempts for an account before locking an individual challenge.
        sqlx::query("SELECT id FROM auth_users WHERE id=$1 FOR UPDATE")
            .bind(user)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|_| Error::Database)?;
        sqlx::query(
            "SELECT digest FROM auth_login_challenges WHERE digest=$1 AND user_id=$2 FOR UPDATE",
        )
        .bind(challenge_hash.as_slice())
        .bind(user)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|_| Error::Database)?;
        let challenge_valid = sqlx::query("SELECT 1 FROM auth_login_challenges WHERE digest=$1 AND user_id=$2 AND consumed_at IS NULL AND expires_at > clock_timestamp()")
            .bind(challenge_hash.as_slice()).bind(user).fetch_optional(&mut *tx).await.map_err(|_| Error::Database)?.is_some();
        if !challenge_valid {
            return Err(Error::InvalidCredentials);
        }
        // Sample TOTP time only after both potentially blocking locks.
        let row = sqlx::query("SELECT totp_ciphertext,last_totp_counter,mfa_attempts,mfa_window_start < clock_timestamp() - interval '15 minutes' AS expired, floor(extract(epoch from clock_timestamp()))::bigint AS unix_seconds FROM auth_users WHERE id=$1 AND state='active'")
            .bind(user).fetch_optional(&mut *tx).await.map_err(|_| Error::Database)?.ok_or(Error::InvalidCredentials)?;
        let expired: bool = row.get("expired");
        let attempts: i32 = row.get("mfa_attempts");
        if !expired && attempts >= MFA_ATTEMPTS {
            return Err(Error::InvalidCredentials);
        }
        let ciphertext: Option<Vec<u8>> = row.get("totp_ciphertext");
        let Some(ciphertext) = ciphertext else {
            sqlx::query("UPDATE auth_users SET mfa_attempts = CASE WHEN $2 THEN 1 ELSE mfa_attempts+1 END, mfa_window_start = CASE WHEN $2 THEN clock_timestamp() ELSE mfa_window_start END WHERE id=$1")
                .bind(user).bind(expired).execute(&mut *tx).await.map_err(|_| Error::Database)?;
            tx.commit().await.map_err(|_| Error::Database)?;
            return Err(Error::InvalidCredentials);
        };
        let secret = decrypt_totp_secret(&self.encryption_key, user, &ciphertext)?;
        let now: i64 = row.get("unix_seconds");
        let last: Option<i64> = row.get("last_totp_counter");
        let counter = match verify_totp(
            &secret,
            code,
            u64::try_from(now).map_err(|_| Error::Crypto)?,
            last,
        ) {
            Ok(counter) => counter,
            Err(Error::InvalidCode) => {
                sqlx::query("UPDATE auth_users SET mfa_attempts = CASE WHEN $2 THEN 1 ELSE mfa_attempts+1 END, mfa_window_start = CASE WHEN $2 THEN clock_timestamp() ELSE mfa_window_start END WHERE id=$1")
                    .bind(user).bind(expired).execute(&mut *tx).await.map_err(|_| Error::Database)?;
                tx.commit().await.map_err(|_| Error::Database)?;
                return Err(Error::InvalidCredentials);
            }
            Err(error) => return Err(error),
        };
        let value = token()?;
        let session_hash = digest(b"chat-session-v1:", &value)?;
        let id = Uuid::new_v4();
        sqlx::query("UPDATE auth_users SET last_totp_counter=$1, mfa_attempts=0, mfa_window_start=clock_timestamp(), password_attempts=0, password_window_start=clock_timestamp() WHERE id=$2")
            .bind(counter).bind(user).execute(&mut *tx).await.map_err(|_| Error::Database)?;
        let consumed = sqlx::query(
            "UPDATE auth_login_challenges SET consumed_at=clock_timestamp() WHERE digest=$1 AND consumed_at IS NULL AND expires_at>clock_timestamp()",
        )
        .bind(challenge_hash.as_slice())
        .execute(&mut *tx)
        .await
        .map_err(|_| Error::Database)?
        .rows_affected();
        if consumed != 1 {
            return Err(Error::InvalidCredentials);
        }
        sqlx::query("INSERT INTO auth_sessions (id,user_id,digest,device_label,expires_at) VALUES ($1,$2,$3,$4,clock_timestamp()+interval '8 hours')")
            .bind(id).bind(user).bind(session_hash.as_slice()).bind(device_label).execute(&mut *tx).await.map_err(|_| Error::Database)?;
        tx.commit().await.map_err(|_| Error::Database)?;
        Ok(SessionToken { id, token: value })
    }

    async fn lock_session_inner(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        value: &str,
        exclusive_user: bool,
    ) -> Result<(Uuid, Uuid), Error> {
        let hash = digest(b"chat-session-v1:", value).map_err(|_| Error::InvalidCredentials)?;
        // All authorized transactions lock the account before the session.
        // The preliminary lookup grants no authority; both rows are rechecked.
        let user: Option<Uuid> =
            sqlx::query_scalar("SELECT user_id FROM auth_sessions WHERE digest=$1")
                .bind(hash.as_slice())
                .fetch_optional(&mut **tx)
                .await
                .map_err(|_| Error::Database)?;
        let user = user.ok_or(Error::InvalidCredentials)?;
        let user_query = if exclusive_user {
            "SELECT id FROM auth_users WHERE id=$1 AND state='active' FOR UPDATE"
        } else {
            "SELECT id FROM auth_users WHERE id=$1 AND state='active' FOR SHARE"
        };
        let active: Option<Uuid> = sqlx::query_scalar(user_query)
            .bind(user)
            .fetch_optional(&mut **tx)
            .await
            .map_err(|_| Error::Database)?;
        if active.is_none() {
            return Err(Error::InvalidCredentials);
        }
        // Validate expiry only after the row lock is acquired; otherwise a
        // session may expire while waiting and still authorize this operation.
        sqlx::query("SELECT id FROM auth_sessions WHERE digest=$1 AND user_id=$2 FOR UPDATE")
            .bind(hash.as_slice())
            .bind(user)
            .fetch_optional(&mut **tx)
            .await
            .map_err(|_| Error::Database)?;
        let row = sqlx::query("SELECT s.id,s.user_id FROM auth_sessions s WHERE s.digest=$1 AND s.user_id=$2 AND s.revoked_at IS NULL AND s.expires_at > clock_timestamp() AND s.last_seen_at > clock_timestamp()-interval '30 minutes'")
            .bind(hash.as_slice()).bind(user).fetch_optional(&mut **tx).await.map_err(|_| Error::Database)?.ok_or(Error::InvalidCredentials)?;
        Ok((row.get(0), row.get(1)))
    }

    pub(crate) async fn lock_session_exclusive(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        value: &str,
    ) -> Result<(Uuid, Uuid), Error> {
        let (id, user) = self.lock_session_inner(tx, value, true).await?;
        sqlx::query("UPDATE auth_sessions SET last_seen_at=clock_timestamp() WHERE id=$1")
            .bind(id)
            .execute(&mut **tx)
            .await
            .map_err(|_| Error::Database)?;
        Ok((id, user))
    }

    /// Lock and validate a session within the caller's data transaction. The
    /// transaction must finish promptly and must not contain external calls.
    pub async fn lock_session(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        value: &str,
    ) -> Result<(Uuid, Uuid), Error> {
        let (id, user) = self.lock_session_inner(tx, value, false).await?;
        sqlx::query("UPDATE auth_sessions SET last_seen_at=clock_timestamp() WHERE id=$1")
            .bind(id)
            .execute(&mut **tx)
            .await
            .map_err(|_| Error::Database)?;
        Ok((id, user))
    }

    /// Atomically revoke the current session and issue a fresh 256-bit token,
    /// preserving `user_id`, `device_label`, and the original 8h `expires_at`
    /// ceiling while resetting the idle timer (`last_seen_at`).
    pub async fn rotate_session(&self, current_token: &str) -> Result<SessionToken, Error> {
        let new_value = token()?;
        let new_hash = digest(b"chat-session-v1:", &new_value)?;
        let new_id = Uuid::new_v4();
        let mut tx = self.pool.begin().await.map_err(|_| Error::Database)?;
        let (old_id, user) = self.lock_session_inner(&mut tx, current_token, false).await?;
        let inserted: Option<Uuid> = sqlx::query_scalar(
            "WITH revoked AS (
                UPDATE auth_sessions
                SET revoked_at = clock_timestamp()
                WHERE id = $1
                  AND user_id = $2
                  AND revoked_at IS NULL
                  AND expires_at > clock_timestamp()
                  AND last_seen_at > clock_timestamp() - interval '30 minutes'
                RETURNING id, user_id, device_label, expires_at
            )
            INSERT INTO auth_sessions (id, user_id, digest, device_label, created_at, last_seen_at, expires_at, rotated_from)
            SELECT $3, user_id, $4, device_label, clock_timestamp(), clock_timestamp(), expires_at, id
            FROM revoked
            RETURNING id",
        )
        .bind(old_id)
        .bind(user)
        .bind(new_id)
        .bind(new_hash.as_slice())
        .fetch_optional(&mut *tx)
        .await
        .map_err(|_| Error::Database)?;
        if inserted.is_none() {
            return Err(Error::InvalidCredentials);
        }
        tx.commit().await.map_err(|_| Error::Database)?;
        Ok(SessionToken {
            id: new_id,
            token: new_value,
        })
    }

    /// Validates the opaque session and enforces both absolute and idle expiry.
    pub async fn authenticate_session(&self, value: &str) -> Result<(Uuid, Uuid), Error> {
        let mut tx = self.pool.begin().await.map_err(|_| Error::Database)?;
        let session = self.lock_session(&mut tx, value).await?;
        tx.commit().await.map_err(|_| Error::Database)?;
        Ok(session)
    }

    /// Session ownership is derived from the caller's token, never supplied by a client.
    pub async fn revoke_session(&self, value: &str, target: Uuid) -> Result<(), Error> {
        let mut tx = self.pool.begin().await.map_err(|_| Error::Database)?;
        // Lock the caller so simultaneous revocation cannot authorize an action
        // after another transaction has revoked it.
        let (_, user) = self.lock_session(&mut tx, value).await?;
        let count = sqlx::query("UPDATE auth_sessions SET revoked_at=clock_timestamp() WHERE id=$1 AND user_id=$2 AND revoked_at IS NULL")
            .bind(target).bind(user).execute(&mut *tx).await.map_err(|_| Error::Database)?.rows_affected();
        if count != 1 {
            return Err(Error::InvalidCredentials);
        }
        tx.commit().await.map_err(|_| Error::Database)
    }

    pub async fn list_sessions(&self, value: &str) -> Result<Vec<SessionInfo>, Error> {
        let mut tx = self.pool.begin().await.map_err(|_| Error::Database)?;
        let (_, user) = self.lock_session(&mut tx, value).await?;
        let rows = sqlx::query("SELECT id, device_label, floor(extract(epoch from created_at))::bigint, floor(extract(epoch from last_seen_at))::bigint, floor(extract(epoch from expires_at))::bigint FROM auth_sessions WHERE user_id=$1 AND revoked_at IS NULL AND expires_at > clock_timestamp() AND last_seen_at > clock_timestamp()-interval '30 minutes' ORDER BY created_at DESC")
            .bind(user).fetch_all(&mut *tx).await.map_err(|_| Error::Database)?;
        let sessions = rows
            .into_iter()
            .map(|row| SessionInfo {
                id: row.get(0),
                device_label: row.get(1),
                created_unix: row.get(2),
                last_seen_unix: row.get(3),
                expires_unix: row.get(4),
            })
            .collect();
        tx.commit().await.map_err(|_| Error::Database)?;
        Ok(sessions)
    }
    /// Return only the authenticated account's recent events, newest ID first.
    pub async fn security_events(
        &self,
        value: &str,
        before: Option<i64>,
    ) -> Result<SecurityEventPage, Error> {
        if before.is_some_and(|id| id <= 0) {
            return Err(Error::InvalidInput);
        }
        let mut tx = self.pool.begin().await.map_err(|_| Error::Database)?;
        let (_, user) = self.lock_session(&mut tx, value).await?;
        let rows = sqlx::query("SELECT id,kind,floor(extract(epoch from created_at))::bigint AS created_unix FROM auth_security_events WHERE user_id=$1 AND ($2::bigint IS NULL OR id<$2) ORDER BY id DESC LIMIT 51")
            .bind(user).bind(before).fetch_all(&mut *tx).await.map_err(|_| Error::Database)?;
        let has_more = rows.len() > 50;
        let items: Vec<SecurityEvent> = rows
            .into_iter()
            .take(50)
            .map(|row| SecurityEvent {
                id: row.get("id"),
                kind: row.get("kind"),
                created_unix: row.get("created_unix"),
            })
            .collect();
        let next_before = if has_more {
            items.last().map(|event| event.id)
        } else {
            None
        };
        tx.commit().await.map_err(|_| Error::Database)?;
        Ok(SecurityEventPage { items, next_before })
    }
}
