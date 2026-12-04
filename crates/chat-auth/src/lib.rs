//! Registration, TOTP login and stateful session primitives; no network server yet.
//! Callers must provide rate limiting, breached-password screening, passkeys,
//! network-wide rate limiting, secure key custody, recovery, and a full security audit.
pub mod breached;
pub mod piv;
use argon2::{
    Algorithm, Argon2, Params, PasswordHash, PasswordHasher, PasswordVerifier, Version,
    password_hash::SaltString,
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chacha20poly1305::{
    XChaCha20Poly1305, XNonce,
    aead::{Aead, KeyInit, Payload},
};
use hmac::{Hmac, Mac};
use rand_core::{OsRng, RngCore};
use sha2::{Digest, Sha256, Sha512};
use sqlx::{PgPool, Row};
use subtle::ConstantTimeEq;
use uuid::Uuid;
use zeroize::Zeroizing;

const SECRET_SIZE: usize = 64;
const NONCE_SIZE: usize = 24;
const ENROLLMENT_ATTEMPTS: i32 = 5;
#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    InvalidInput,
    UsernameTaken,
    InvalidCredentials,
    InvalidInvite,
    EnrollmentUnavailable,
    InvalidCode,
    Entropy,
    Crypto,
    Database,
    Busy,
}
pub type AuthError = Error;
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for Error {}

/// Validate a client-side device vault unlock PIN: 6-12 non-whitespace,
/// non-control characters, rejecting all-identical or sequential digits.
pub fn validate_pin(pin: &str) -> Result<(), Error> {
    let char_count = pin.chars().count();
    if !(6..=12).contains(&char_count)
        || pin.len() > 48
        || pin.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(Error::InvalidInput);
    }
    let mut chars = pin.chars();
    let Some(first) = chars.next() else {
        return Err(Error::InvalidInput);
    };
    if chars.all(|c| c == first) {
        return Err(Error::InvalidInput);
    }
    let bytes = pin.as_bytes();
    if bytes.iter().all(u8::is_ascii_digit) {
        let mut inc_mod = true;
        let mut dec_mod = true;
        for pair in bytes.windows(2) {
            let a = pair[0] - b'0';
            let b = pair[1] - b'0';
            if (b + 10 - a) % 10 != 1 {
                inc_mod = false;
            }
            if (a + 10 - b) % 10 != 1 {
                dec_mod = false;
            }
        }
        if inc_mod || dec_mod {
            return Err(Error::InvalidInput);
        }
    } else if bytes.iter().all(u8::is_ascii_alphanumeric) {
        let mut inc = true;
        let mut dec = true;
        for pair in bytes.windows(2) {
            if pair[1] != pair[0].wrapping_add(1) {
                inc = false;
            }
            if pair[0] != pair[1].wrapping_add(1) {
                dec = false;
            }
        }
        if inc || dec {
            return Err(Error::InvalidInput);
        }
    }
    Ok(())
}

/// Minimum floor only; a deployment must also block known breached passwords.
pub fn validate_password(password: &str) -> Result<(), Error> {
    validate_password_with_context(password, &[])
}
fn validate_password_with_context(password: &str, user_inputs: &[&str]) -> Result<(), Error> {
    let n = password.chars().count();
    if !(15..=256).contains(&n)
        || password.len() > 1024
        || password.trim() != password
        || password.chars().any(char::is_control)
    {
        return Err(Error::InvalidInput);
    }
    let distinct = password
        .chars()
        .collect::<std::collections::BTreeSet<_>>()
        .len();
    if distinct < 8 {
        return Err(Error::InvalidInput);
    }
    let lower = Zeroizing::new(password.to_lowercase());
    if [
        "password123456",
        "correcthorsebatterystaple",
        "123456789012345",
    ]
    .iter()
    .any(|weak| lower.contains(weak))
    {
        return Err(Error::InvalidInput);
    }
    if zxcvbn::zxcvbn(password, user_inputs).score() < zxcvbn::Score::Three {
        return Err(Error::InvalidInput);
    }
    Ok(())
}
fn argon() -> Result<Argon2<'static>, Error> {
    let params = Params::new(19_456, 2, 1, Some(32)).map_err(|_| Error::Crypto)?;
    Ok(Argon2::new(Algorithm::Argon2id, Version::V0x13, params))
}
pub fn hash_password(password: &str) -> Result<String, Error> {
    validate_password(password)?;
    hash_validated_password(password)
}
fn hash_validated_password(password: &str) -> Result<String, Error> {
    let salt = SaltString::generate(&mut OsRng);
    argon()?
        .hash_password(password.as_bytes(), &salt)
        .map(|p| p.to_string())
        .map_err(|_| Error::Crypto)
}
pub fn verify_password(password: &str, hash: &str) -> Result<(), Error> {
    if password.len() > 1024 {
        return Err(Error::InvalidCredentials);
    }
    let parsed = PasswordHash::new(hash).map_err(|_| Error::Crypto)?;
    // Never let an attacker-provided PHC string choose unaudited work factors.
    let params = Params::try_from(&parsed).map_err(|_| Error::Crypto)?;
    if parsed.algorithm.as_str() != "argon2id"
        || parsed.version != Some(19)
        || params.m_cost() != 19_456
        || params.t_cost() != 2
        || params.p_cost() != 1
        || params.output_len() != Some(32)
    {
        return Err(Error::Crypto);
    }
    argon()?
        .verify_password(password.as_bytes(), &parsed)
        .map_err(|_| Error::InvalidCredentials)
}

/// 256-bit bearer token, whose digest alone is stored in PostgreSQL.
fn token() -> Result<Zeroizing<String>, Error> {
    let mut bytes = Zeroizing::new([0u8; 32]);
    OsRng
        .try_fill_bytes(bytes.as_mut())
        .map_err(|_| Error::Entropy)?;
    Ok(Zeroizing::new(URL_SAFE_NO_PAD.encode(bytes.as_ref())))
}
fn digest(domain: &[u8], token: &str) -> Result<[u8; 32], Error> {
    if token.len() != 43
        || URL_SAFE_NO_PAD
            .decode(token)
            .map_err(|_| Error::InvalidInput)?
            .len()
            != 32
    {
        return Err(Error::InvalidInput);
    }
    let mut hash = Sha256::new();
    hash.update(domain);
    hash.update(token.as_bytes());
    Ok(hash.finalize().into())
}

/// RFC 6238, HMAC-SHA-512, 8 digits, 30-second step.
pub fn totp_sha512(secret: &[u8], unix_seconds: u64) -> Result<[u8; 8], Error> {
    let counter = unix_seconds / 30;
    let mut mac = <Hmac<Sha512> as Mac>::new_from_slice(secret).map_err(|_| Error::Crypto)?;
    mac.update(&counter.to_be_bytes());
    let result = mac.finalize().into_bytes();
    let offset = (result[63] & 15) as usize;
    let n = u32::from_be_bytes(
        result[offset..offset + 4]
            .try_into()
            .map_err(|_| Error::Crypto)?,
    ) & 0x7fff_ffff;
    let code = n % 100_000_000;
    let mut digits = [b'0'; 8];
    let mut n = code;
    for digit in digits.iter_mut().rev() {
        *digit += (n % 10) as u8;
        n /= 10;
    }
    Ok(digits)
}
fn verify_totp(
    secret: &[u8],
    code: &str,
    now: u64,
    last_counter: Option<i64>,
) -> Result<i64, Error> {
    if code.len() != 8 || !code.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Error::InvalidCode);
    }
    let current = now / 30;
    let mut matched = None;
    for counter in [
        current.saturating_sub(1),
        current,
        current.saturating_add(1),
    ] {
        let expected = totp_sha512(secret, counter.checked_mul(30).ok_or(Error::InvalidCode)?)?;
        if bool::from(expected.as_slice().ct_eq(code.as_bytes()))
            && i64::try_from(counter)
                .ok()
                .is_some_and(|c| last_counter.is_none_or(|last| c > last))
        {
            matched = i64::try_from(counter).ok();
        }
    }
    matched.ok_or(Error::InvalidCode)
}

/// 32-byte encryption key is supplied by the deployment's secret manager.
#[derive(Clone)]
pub struct Registration {
    pool: PgPool,
    encryption_key: Zeroizing<[u8; 32]>,
    hash_slots: std::sync::Arc<tokio::sync::Semaphore>,
    breached_passwords: Option<std::sync::Arc<breached::BreachedPasswords>>,
}
pub struct PendingAccount {
    pub user_id: Uuid,
    pub enrollment_token: Zeroizing<String>,
}
impl Registration {
    pub fn new(pool: PgPool, encryption_key: [u8; 32]) -> Self {
        Self {
            pool,
            encryption_key: Zeroizing::new(encryption_key),
            hash_slots: std::sync::Arc::new(tokio::sync::Semaphore::new(4)),
            breached_passwords: None,
        }
    }
    /// Configure an immutable local hash corpus. Existing accounts are not modified.
    pub fn with_breached_passwords(mut self, list: breached::BreachedPasswords) -> Self {
        self.breached_passwords = Some(std::sync::Arc::new(list));
        self
    }
    fn try_hash_slot(&self) -> Result<tokio::sync::OwnedSemaphorePermit, Error> {
        self.hash_slots
            .clone()
            .try_acquire_owned()
            .map_err(|error| match error {
                tokio::sync::TryAcquireError::NoPermits => Error::Busy,
                tokio::sync::TryAcquireError::Closed => Error::Crypto,
            })
    }
    pub async fn migrate(&self) -> Result<(), Error> {
        sqlx::raw_sql(include_str!("../migrations/0001_registration.sql"))
            .execute(&self.pool)
            .await
            .map_err(|_| Error::Database)?;
        sqlx::raw_sql(include_str!("../migrations/0002_piv.sql"))
            .execute(&self.pool)
            .await
            .map_err(|_| Error::Database)?;
        sqlx::raw_sql(include_str!("../migrations/0003_auth_extensions.sql"))
            .execute(&self.pool)
            .await
            .map_err(|_| Error::Database)?;
        Ok(())
    }
    /// Local operator action only; do not expose this as a network admin API.
    pub async fn create_invite(&self, lifetime_seconds: i64) -> Result<Zeroizing<String>, Error> {
        if !(60..=604_800).contains(&lifetime_seconds) {
            return Err(Error::InvalidInput);
        }
        let value = token()?;
        let hash = digest(b"chat-invite-v1:", &value)?;
        sqlx::query("INSERT INTO auth_invites (digest, expires_at) VALUES ($1, now() + $2 * interval '1 second')").bind(hash.as_slice()).bind(lifetime_seconds).execute(&self.pool).await.map_err(|_| Error::Database)?;
        Ok(value)
    }
    /// Local operator action only. Returns false if the invite is missing,
    /// expired, already consumed, or already revoked. Never expose as an API.
    pub async fn revoke_invite(&self, invite: &str) -> Result<bool, Error> {
        let hash = digest(b"chat-invite-v1:", invite).map_err(|_| Error::InvalidInvite)?;
        let mut tx = self.pool.begin().await.map_err(|_| Error::Database)?;
        // Lock first, then recheck the predicates after any concurrent
        // registration or revocation has finished.
        sqlx::query("SELECT digest FROM auth_invites WHERE digest=$1 FOR UPDATE")
            .bind(hash.as_slice())
            .fetch_optional(&mut *tx)
            .await
            .map_err(|_| Error::Database)?;
        let changed = sqlx::query("UPDATE auth_invites SET expires_at=clock_timestamp() WHERE digest=$1 AND used_at IS NULL AND expires_at>clock_timestamp()")
            .bind(hash.as_slice()).execute(&mut *tx).await.map_err(|_| Error::Database)?.rows_affected();
        tx.commit().await.map_err(|_| Error::Database)?;
        Ok(changed == 1)
    }
    /// Delete one expired, never-activated registration. Local operator only;
    /// referenced accounts are retained by database foreign key constraints.
    pub async fn purge_expired_pending(&self, user: Uuid) -> Result<bool, Error> {
        let mut tx = self.pool.begin().await.map_err(|_| Error::Database)?;
        // Activation uses this same row lock. Recheck state and expiry only
        // after any concurrent activation transaction has finished.
        sqlx::query("SELECT id FROM auth_users WHERE id=$1 FOR UPDATE")
            .bind(user)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|_| Error::Database)?;
        let removed = sqlx::query("DELETE FROM auth_users WHERE id=$1 AND state='pending_mfa' AND enrollment_expires_at<=clock_timestamp()")
            .bind(user).execute(&mut *tx).await.map_err(|_| Error::Database)?.rows_affected();
        tx.commit().await.map_err(|_| Error::Database)?;
        Ok(removed == 1)
    }
    /// A successful registration is still not an authenticated account: MFA
    /// must be enrolled and verified within ten minutes.
    pub async fn register(
        &self,
        invite: &str,
        username: &str,
        password: &str,
    ) -> Result<PendingAccount, Error> {
        if !(3..=32).contains(&username.len())
            || !username
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
        {
            return Err(Error::InvalidInput);
        }
        let invite_hash = digest(b"chat-invite-v1:", invite).map_err(|_| Error::InvalidInvite)?;
        let permit = self.try_hash_slot()?;
        // Reject unusable invites before expensive Argon2 work. This is only a
        // precheck: the transaction below must still atomically consume the invite.
        let usable: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM auth_invites WHERE digest=$1 AND used_at IS NULL AND expires_at > clock_timestamp())",
        )
        .bind(invite_hash.as_slice())
        .fetch_one(&self.pool)
        .await
        .map_err(|_| Error::Database)?;
        if !usable {
            return Err(Error::InvalidInvite);
        }
        let password = Zeroizing::new(password.to_owned());
        let username_for_check = username.to_owned();
        let breached_passwords = self.breached_passwords.clone();
        let password_hash = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            if breached_passwords
                .as_ref()
                .is_some_and(|list| list.contains(&password))
            {
                return Err(Error::InvalidInput);
            }
            validate_password_with_context(&password, &[&username_for_check])?;
            hash_validated_password(&password)
        })
        .await
        .map_err(|_| Error::Crypto)??;
        let enrollment_token = token()?;
        let enrollment_hash = digest(b"chat-enroll-v1:", &enrollment_token)?;
        let user_id = Uuid::new_v4();
        let mut tx = self.pool.begin().await.map_err(|_| Error::Database)?;
        // Acquire the row first: a predicate evaluated before a lock wait can
        // otherwise accept an invite that expired while waiting.
        sqlx::query("SELECT digest FROM auth_invites WHERE digest=$1 FOR UPDATE")
            .bind(invite_hash.as_slice())
            .fetch_optional(&mut *tx)
            .await
            .map_err(|_| Error::Database)?;
        let used = sqlx::query("UPDATE auth_invites SET used_at = clock_timestamp() WHERE digest = $1 AND used_at IS NULL AND expires_at > clock_timestamp() RETURNING digest").bind(invite_hash.as_slice()).fetch_optional(&mut *tx).await.map_err(|_| Error::Database)?;
        if used.is_none() {
            return Err(Error::InvalidInvite);
        }
        sqlx::query("INSERT INTO auth_users (id, username, password_hash, state, enrollment_digest, enrollment_expires_at) VALUES ($1,$2,$3,'pending_mfa',$4,clock_timestamp() + interval '10 minutes')")
            .bind(user_id).bind(username).bind(password_hash).bind(enrollment_hash.as_slice()).execute(&mut *tx).await.map_err(|err| match &err {
                sqlx::Error::Database(db)
                    if db.code().as_deref() == Some("23505")
                        && db.constraint() == Some("auth_users_username_key") =>
                {
                    Error::UsernameTaken
                }
                _ => Error::Database,
            })?;
        tx.commit().await.map_err(|_| Error::Database)?;
        Ok(PendingAccount {
            user_id,
            enrollment_token,
        })
    }
    fn generate_and_encrypt_totp(
        &self,
        user: Uuid,
    ) -> Result<(Zeroizing<[u8; SECRET_SIZE]>, Vec<u8>), Error> {
        let mut secret = Zeroizing::new([0u8; SECRET_SIZE]);
        OsRng
            .try_fill_bytes(secret.as_mut())
            .map_err(|_| Error::Entropy)?;
        let mut nonce = [0u8; NONCE_SIZE];
        OsRng
            .try_fill_bytes(&mut nonce)
            .map_err(|_| Error::Entropy)?;
        let cipher = XChaCha20Poly1305::new_from_slice(self.encryption_key.as_ref())
            .map_err(|_| Error::Crypto)?;
        let ciphertext = cipher
            .encrypt(
                XNonce::from_slice(&nonce),
                Payload {
                    msg: secret.as_ref(),
                    aad: user.as_bytes(),
                },
            )
            .map_err(|_| Error::Crypto)?;
        let mut encoded = nonce.to_vec();
        encoded.extend_from_slice(&ciphertext);
        Ok((secret, encoded))
    }
    /// Returns a fresh secret once. Only a holder of the enrollment bearer may
    /// replace it; prior unconfirmed secrets stop working.
    pub async fn start_totp(
        &self,
        user: Uuid,
        enrollment_token: &str,
    ) -> Result<Zeroizing<[u8; SECRET_SIZE]>, Error> {
        let hash = digest(b"chat-enroll-v1:", enrollment_token)
            .map_err(|_| Error::EnrollmentUnavailable)?;
        let (secret, encoded) = self.generate_and_encrypt_totp(user)?;
        let mut tx = self.pool.begin().await.map_err(|_| Error::Database)?;
        sqlx::query("SELECT id FROM auth_users WHERE id=$1 FOR UPDATE")
            .bind(user)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|_| Error::Database)?;
        let count = sqlx::query("UPDATE auth_users SET totp_ciphertext = $1 WHERE id = $2 AND state = 'pending_mfa' AND enrollment_digest = $3 AND enrollment_expires_at > clock_timestamp() AND enrollment_attempts < $4")
            .bind(encoded).bind(user).bind(hash.as_slice()).bind(ENROLLMENT_ATTEMPTS).execute(&mut *tx).await.map_err(|_| Error::Database)?.rows_affected();
        if count != 1 {
            return Err(Error::EnrollmentUnavailable);
        }
        tx.commit().await.map_err(|_| Error::Database)?;
        Ok(secret)
    }
    /// Enroll backup TOTP for an already-active account (such as a passkey-first
    /// user) that does not yet have TOTP configured.
    pub async fn enroll_totp_for_active_user(
        &self,
        session: &str,
    ) -> Result<Zeroizing<[u8; SECRET_SIZE]>, Error> {
        let mut tx = self.pool.begin().await.map_err(|_| Error::Database)?;
        let (_, user) = self.lock_session_exclusive(&mut tx, session).await?;
        let has_totp: bool = sqlx::query_scalar(
            "SELECT totp_ciphertext IS NOT NULL FROM auth_users WHERE id = $1 AND state = 'active'",
        )
        .bind(user)
        .fetch_one(&mut *tx)
        .await
        .map_err(|_| Error::Database)?;
        if has_totp {
            return Err(Error::EnrollmentUnavailable);
        }
        let (secret, encoded) = self.generate_and_encrypt_totp(user)?;
        let updated = sqlx::query(
            "UPDATE auth_users
             SET totp_ciphertext = $1,
                 last_totp_counter = floor(extract(epoch from clock_timestamp()) / 30)::bigint - 2
             WHERE id = $2 AND state = 'active' AND totp_ciphertext IS NULL",
        )
        .bind(encoded)
        .bind(user)
        .execute(&mut *tx)
        .await
        .map_err(|_| Error::Database)?
        .rows_affected();
        if updated != 1 {
            return Err(Error::EnrollmentUnavailable);
        }
        tx.commit().await.map_err(|_| Error::Database)?;
        Ok(secret)
    }
    /// Construct step-up TOTP verification for PIV enrollment/revocation without exposing the key.
    pub fn piv_totp_verification<'a>(&'a self, code: &'a str) -> piv::PivVerification<'a> {
        piv::PivVerification::Totp {
            code,
            encryption_key: &self.encryption_key,
        }
    }

    /// Construct combined step-up TOTP + live mTLS PIV proof verification without exposing the key.
    pub fn piv_totp_and_mtls_verification<'a>(
        &'a self,
        code: &'a str,
        peer_cert_der: &'a [u8],
    ) -> piv::PivVerification<'a> {
        piv::PivVerification::TotpAndLiveMtls {
            code,
            encryption_key: &self.encryption_key,
            peer_cert_der,
        }
    }

    /// Verify a fresh TOTP code for an already-active user session (e.g. after active-user TOTP enrollment).
    pub async fn verify_active_totp(&self, session: &str, code: &str) -> Result<(), Error> {
        let mut tx = self.pool.begin().await.map_err(|_| Error::Database)?;
        let (_, user) = self.lock_session_exclusive(&mut tx, session).await?;
        let res = verify_fresh_totp_with_key(&mut tx, &self.encryption_key, user, code).await;
        tx.commit().await.map_err(|_| Error::Database)?;
        res
    }

    pub async fn confirm_totp(
        &self,
        user: Uuid,
        enrollment_token: &str,
        code: &str,
    ) -> Result<(), Error> {
        let hash = digest(b"chat-enroll-v1:", enrollment_token)
            .map_err(|_| Error::EnrollmentUnavailable)?;
        let mut tx = self.pool.begin().await.map_err(|_| Error::Database)?;
        sqlx::query("SELECT id FROM auth_users WHERE id=$1 FOR UPDATE")
            .bind(user)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|_| Error::Database)?;
        let row = sqlx::query("SELECT totp_ciphertext, floor(extract(epoch from clock_timestamp()))::bigint AS unix_seconds FROM auth_users WHERE id = $1 AND state = 'pending_mfa' AND enrollment_digest = $2 AND enrollment_expires_at > clock_timestamp() AND enrollment_attempts < $3")
            .bind(user).bind(hash.as_slice()).bind(ENROLLMENT_ATTEMPTS).fetch_optional(&mut *tx).await.map_err(|_| Error::Database)?.ok_or(Error::EnrollmentUnavailable)?;
        let encoded: Option<Vec<u8>> = row.get(0);
        let encoded = encoded.ok_or(Error::EnrollmentUnavailable)?;
        let secret = decrypt_totp_secret(&self.encryption_key, user, &encoded)?;
        let now: i64 = row.get("unix_seconds");
        let counter = match verify_totp(
            &secret,
            code,
            u64::try_from(now).map_err(|_| Error::Crypto)?,
            None,
        ) {
            Ok(counter) => counter,
            Err(Error::InvalidCode) => {
                sqlx::query("UPDATE auth_users SET enrollment_attempts = enrollment_attempts + 1 WHERE id = $1").bind(user).execute(&mut *tx).await.map_err(|_| Error::Database)?;
                tx.commit().await.map_err(|_| Error::Database)?;
                return Err(Error::InvalidCode);
            }
            Err(error) => return Err(error),
        };
        sqlx::query("UPDATE auth_users SET state = 'active', enrollment_digest = NULL, enrollment_expires_at = NULL, last_totp_counter = $1 WHERE id = $2").bind(counter).bind(user).execute(&mut *tx).await.map_err(|_| Error::Database)?;
        tx.commit().await.map_err(|_| Error::Database)
    }
}

pub(crate) fn decrypt_totp_secret(
    encryption_key: &[u8; 32],
    user: Uuid,
    encoded: &[u8],
) -> Result<Zeroizing<Vec<u8>>, Error> {
    if encoded.len() < NONCE_SIZE + 16 {
        return Err(Error::Crypto);
    }
    let cipher = XChaCha20Poly1305::new_from_slice(encryption_key).map_err(|_| Error::Crypto)?;
    Ok(Zeroizing::new(
        cipher
            .decrypt(
                XNonce::from_slice(&encoded[..NONCE_SIZE]),
                Payload {
                    msg: &encoded[NONCE_SIZE..],
                    aad: user.as_bytes(),
                },
            )
            .map_err(|_| Error::Crypto)?,
    ))
}

/// Verify a fresh TOTP code for an active user while holding `auth_users FOR UPDATE`.
/// Updates `last_totp_counter` on success or increments `mfa_attempts` on invalid code.
pub(crate) async fn verify_fresh_totp_with_key(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    encryption_key: &[u8; 32],
    user: Uuid,
    code: &str,
) -> Result<(), Error> {
    const MFA_LIMIT: i32 = 5;
    let row = sqlx::query(
        "SELECT totp_ciphertext,last_totp_counter,mfa_attempts,mfa_window_start < clock_timestamp()-interval '15 minutes' AS expired, floor(extract(epoch from clock_timestamp()))::bigint AS unix_seconds FROM auth_users WHERE id=$1 AND state='active'",
    )
    .bind(user)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|_| Error::Database)?
    .ok_or(Error::InvalidCredentials)?;
    let expired: bool = row.get("expired");
    let attempts: i32 = row.get("mfa_attempts");
    if !expired && attempts >= MFA_LIMIT {
        return Err(Error::InvalidCredentials);
    }
    let bytes: Option<Vec<u8>> = row.get("totp_ciphertext");
    let Some(bytes) = bytes else {
        return Err(Error::InvalidCredentials);
    };
    let secret = decrypt_totp_secret(encryption_key, user, &bytes)?;
    let now: i64 = row.get("unix_seconds");
    let last: Option<i64> = row.get("last_totp_counter");
    match verify_totp(
        &secret,
        code,
        u64::try_from(now).map_err(|_| Error::Crypto)?,
        last,
    ) {
        Ok(counter) => {
            sqlx::query(
                "UPDATE auth_users SET last_totp_counter=$1,mfa_attempts=0,mfa_window_start=clock_timestamp() WHERE id=$2",
            )
            .bind(counter)
            .bind(user)
            .execute(&mut **tx)
            .await
            .map_err(|_| Error::Database)?;
            Ok(())
        }
        Err(Error::InvalidCode) => {
            sqlx::query(
                "UPDATE auth_users SET mfa_attempts=CASE WHEN $2 THEN 1 ELSE mfa_attempts+1 END,mfa_window_start=CASE WHEN $2 THEN clock_timestamp() ELSE mfa_window_start END WHERE id=$1",
            )
            .bind(user)
            .bind(expired)
            .execute(&mut **tx)
            .await
            .map_err(|_| Error::Database)?;
            Err(Error::InvalidCode)
        }
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rfc6238_sha512_vectors_and_replay_boundary() {
        let secret = b"1234567890123456789012345678901234567890123456789012345678901234";
        for (time, expected) in [
            (59, "90693936"),
            (1_111_111_109, "25091201"),
            (1_111_111_111, "99943326"),
            (1_234_567_890, "93441116"),
            (2_000_000_000, "38618901"),
            (20_000_000_000, "47863826"),
        ] {
            assert_eq!(
                std::str::from_utf8(&totp_sha512(secret, time).unwrap()).unwrap(),
                expected
            );
        }
        assert_eq!(verify_totp(secret, "90693936", 59, None).unwrap(), 1);
        assert_eq!(
            verify_totp(secret, "90693936", 59, Some(1)),
            Err(Error::InvalidCode)
        );
        assert_eq!(
            verify_totp(secret, "123", 59, None),
            Err(Error::InvalidCode)
        );
    }
    #[test]
    fn password_hash_roundtrip_and_strength_floor() {
        assert!(validate_password("aaaaaaaaaaaaaaaa").is_err());
        assert!(validate_password("qwertyuiop123456").is_err());
        assert!(validate_password("abcdefghijklmno").is_err());
        assert!(
            validate_password_with_context("xm7qv93franapple2026", &["xm7qv93franapple"]).is_err()
        );
        let password = "A unique, long passphrase 437!";
        let hash = hash_password(password).unwrap();
        assert!(hash.starts_with("$argon2id$v=19$m=19456,t=2,p=1$"));
        assert!(verify_password(password, &hash).is_ok());
        assert_eq!(
            verify_password("not the password", &hash),
            Err(Error::InvalidCredentials)
        );
    }

    #[test]
    fn existing_hashes_are_verified_without_reapplying_registration_policy() {
        let legacy = "qwertyuiop123456";
        assert!(validate_password(legacy).is_err());
        let salt = SaltString::generate(&mut OsRng);
        let hash = argon()
            .unwrap()
            .hash_password(legacy.as_bytes(), &salt)
            .unwrap()
            .to_string();
        assert!(verify_password(legacy, &hash).is_ok());
    }

    #[tokio::test]
    async fn saturated_hash_slots_reject_before_database_or_account_attempts() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://unused:unused@127.0.0.1:1/unused")
            .unwrap();
        let auth = Registration::new(pool, [7; 32]);
        let permits: Vec<_> = (0..4).map(|_| auth.try_hash_slot().unwrap()).collect();
        assert_eq!(
            auth.begin_login("valid_user", "password").await.err(),
            Some(Error::Busy)
        );
        let invite = token().unwrap();
        assert_eq!(
            auth.register(&invite, "valid_user", "A long, unique passphrase 437!")
                .await
                .err(),
            Some(Error::Busy)
        );
        drop(permits);
        assert!(auth.try_hash_slot().is_ok());
    }

    #[test]
    fn validate_pin_enforces_length_chars_identical_and_sequential_rules() {
        for bad in [
            "",
            "12345",
            "1234567890123",
            "000000",
            "111111111111",
            "aaaaaa",
            "123456",
            "012345",
            "654321",
            "987654",
            "789012",
            "210987",
            "0123456789",
            "abcdef",
            "fedcba",
            "123 456",
            "123\t456",
            "123\n456",
            "123\x00456",
        ] {
            assert_eq!(validate_pin(bad), Err(Error::InvalidInput), "bad pin: {bad:?}");
        }
        for good in [
            "482913",
            "112358",
            "948271048291",
            "a9#kP2",
            "7x!Q92mZ",
        ] {
            assert_eq!(validate_pin(good), Ok(()), "good pin: {good:?}");
        }
    }
}

pub mod passkey_registry;
pub mod passkeys;
pub mod sessions;
