//! WebAuthn ceremony primitives, not an account or session authorization API.
//!
//! The caller must authorize the account before issuing registration and
//! transactionally recheck authorization,
//! credential ownership/revocation and counter updates before granting a session.
//! State is process-local, bounded, expires, and is consumed before verification;
//! a restart invalidates all outstanding ceremonies. No state is sent to clients.
//! Each ceremony is bound to the digest of a 256-bit existing session token or
//! password-stage challenge; the caller must still check its validity and expiry.
use crate::{Error, digest, token};
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Row};
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant, SystemTime},
};
use subtle::ConstantTimeEq;
use uuid::Uuid;
use webauthn_rs::prelude::*;
use zeroize::Zeroizing;

const MAX_CEREMONIES: usize = 1024;
const MAX_KEYS: usize = 32;
const TTL: Duration = Duration::from_secs(120);
const TTL_SECONDS: i64 = 120;
const DOMAIN: &[u8] = b"chat-passkey-ceremony-v1:";

enum State {
    Registration(PasskeyRegistration),
    Authentication {
        state: PasskeyAuthentication,
        keys: Vec<Passkey>,
    },
}

#[derive(Serialize, Deserialize)]
enum PersistedKind {
    Registration(PasskeyRegistration),
    Authentication {
        state: PasskeyAuthentication,
        keys: Vec<Passkey>,
    },
}

#[derive(Serialize, Deserialize)]
struct PersistedCeremony {
    binding: [u8; 32],
    handle_digest: [u8; 32],
    kind: PersistedKind,
}

struct Entry {
    account: Uuid,
    binding: [u8; 32],
    deadline: Instant,
    wall_deadline: SystemTime,
    state: State,
}
pub struct PasskeyCeremonies {
    webauthn: Webauthn,
    pending: Mutex<HashMap<[u8; 32], Entry>>,
    pool: Option<PgPool>,
}
impl PasskeyCeremonies {
    /// Accept an exact HTTPS origin for the exact RP hostname. This deliberately
    /// does not accept subdomains, wildcard origins, URL paths or HTTP.
    pub fn new(rp_id: &str, origin: &str) -> Result<Self, Error> {
        let origin = Url::parse(origin).map_err(|_| Error::InvalidInput)?;
        if origin.scheme() != "https"
            || origin.host_str() != Some(rp_id)
            || !origin.username().is_empty()
            || origin.password().is_some()
            || origin.path() != "/"
            || origin.query().is_some()
            || origin.fragment().is_some()
        {
            return Err(Error::InvalidInput);
        }
        let webauthn = WebauthnBuilder::new(rp_id, &origin)
            .map_err(|_| Error::InvalidInput)?
            .build()
            .map_err(|_| Error::InvalidInput)?;
        Ok(Self {
            webauthn,
            pending: Mutex::new(HashMap::new()),
            pool: None,
        })
    }

    /// Attach an optional PostgreSQL pool for persisted ceremony storage.
    pub fn with_pool(mut self, pool: PgPool) -> Self {
        self.pool = Some(pool);
        self
    }

    pub fn pool(&self) -> Option<&PgPool> {
        self.pool.as_ref()
    }
    fn insert(
        &self,
        account: Uuid,
        authorization: &str,
        state: State,
    ) -> Result<Zeroizing<String>, Error> {
        let binding = digest(b"chat-passkey-binding-v1:", authorization)
            .map_err(|_| Error::InvalidCredentials)?;
        let mut pending = self.pending.lock().map_err(|_| Error::Crypto)?;
        let now = Instant::now();
        let wall_now = SystemTime::now();
        pending.retain(|_, entry| entry.deadline > now && entry.wall_deadline > wall_now);
        // A bearer may own at most one ceremony of each kind. Restarting it
        // supersedes the earlier one and bounds memory for pending enrollment.
        pending.retain(|_, entry| {
            let same_kind = matches!(
                (&state, &entry.state),
                (State::Registration(_), State::Registration(_))
                    | (State::Authentication { .. }, State::Authentication { .. })
            );
            !(entry.account == account && bool::from(entry.binding.ct_eq(&binding)) && same_kind)
        });
        if pending.len() >= MAX_CEREMONIES {
            return Err(Error::Busy);
        }
        let value = token()?;
        let hash = digest(DOMAIN, &value)?;
        let deadline = now.checked_add(TTL).ok_or(Error::Crypto)?;
        let wall_deadline = wall_now.checked_add(TTL).ok_or(Error::Crypto)?;
        if pending.contains_key(&hash) {
            return Err(Error::Crypto);
        }
        pending.insert(
            hash,
            Entry {
                account,
                binding,
                deadline,
                wall_deadline,
                state,
            },
        );
        Ok(value)
    }
    fn take(&self, account: Uuid, authorization: &str, value: &str) -> Result<State, Error> {
        let hash = digest(DOMAIN, value).map_err(|_| Error::InvalidCredentials)?;
        let binding = digest(b"chat-passkey-binding-v1:", authorization)
            .map_err(|_| Error::InvalidCredentials)?;
        let mut pending = self.pending.lock().map_err(|_| Error::Crypto)?;
        let entry = pending.get(&hash).ok_or(Error::InvalidCredentials)?;
        if entry.deadline <= Instant::now() || entry.wall_deadline <= SystemTime::now() {
            pending.remove(&hash);
            return Err(Error::InvalidCredentials);
        }
        if entry.account != account || !bool::from(entry.binding.ct_eq(&binding)) {
            return Err(Error::InvalidCredentials);
        }
        Ok(pending
            .remove(&hash)
            .ok_or(Error::InvalidCredentials)?
            .state)
    }
    fn prepare_registration(
        &self,
        account: Uuid,
        name: &str,
        existing: &[Passkey],
    ) -> Result<(CreationChallengeResponse, PasskeyRegistration), Error> {
        if name.is_empty()
            || name.len() > 128
            || name.chars().any(char::is_control)
            || existing.len() >= MAX_KEYS
        {
            return Err(Error::InvalidInput);
        }
        let excluded = existing.iter().map(|key| key.cred_id().clone()).collect();
        self.webauthn
            .start_passkey_registration(account, name, name, Some(excluded))
            .map_err(|_| Error::Crypto)
    }

    fn prepare_authentication(
        &self,
        keys: &[Passkey],
    ) -> Result<(RequestChallengeResponse, PasskeyAuthentication), Error> {
        if keys.is_empty() || keys.len() > MAX_KEYS {
            return Err(Error::InvalidCredentials);
        }
        self.webauthn
            .start_passkey_authentication(keys)
            .map_err(|_| Error::Crypto)
    }

    fn complete_authentication(
        &self,
        state: &PasskeyAuthentication,
        keys: Vec<Passkey>,
        response: &PublicKeyCredential,
    ) -> Result<(AuthenticationResult, Passkey), Error> {
        let result = self
            .webauthn
            .finish_passkey_authentication(response, state)
            .map_err(|_| Error::InvalidCredentials)?;
        let key = keys
            .into_iter()
            .find(|key| key.cred_id() == result.cred_id())
            .ok_or(Error::InvalidCredentials)?;
        Ok((result, key))
    }

    fn ceremony_id_from_handle(handle: &str) -> Result<(Uuid, [u8; 32]), Error> {
        let handle_digest = digest(DOMAIN, handle)?;
        let id_bytes: [u8; 16] = handle_digest[..16]
            .try_into()
            .map_err(|_| Error::Crypto)?;
        Ok((Uuid::from_bytes(id_bytes), handle_digest))
    }

    fn valid_purpose(purpose: &str) -> bool {
        !purpose.trim().is_empty() && purpose.len() <= 64 && !purpose.chars().any(char::is_control)
    }

    async fn insert_pg(
        &self,
        pool: &PgPool,
        account: Uuid,
        authorization: &str,
        purpose: &str,
        kind: PersistedKind,
    ) -> Result<Zeroizing<String>, Error> {
        if !Self::valid_purpose(purpose) {
            return Err(Error::InvalidInput);
        }
        let binding = digest(b"chat-passkey-binding-v1:", authorization)
            .map_err(|_| Error::InvalidCredentials)?;
        let value = token()?;
        let (id, handle_digest) = Self::ceremony_id_from_handle(&value)?;
        let payload = PersistedCeremony {
            binding,
            handle_digest,
            kind,
        };
        let challenge_json = serde_json::to_string(&payload).map_err(|_| Error::Crypto)?;
        let mut tx = pool.begin().await.map_err(|_| Error::Database)?;
        sqlx::query("DELETE FROM auth_webauthn_ceremonies WHERE expires_at <= clock_timestamp()")
            .execute(&mut *tx)
            .await
            .map_err(|_| Error::Database)?;
        sqlx::query(
            "INSERT INTO auth_webauthn_ceremonies (id, user_id, purpose, challenge_json, expires_at)
             VALUES ($1, $2, $3, $4, clock_timestamp() + $5 * interval '1 second')",
        )
        .bind(id)
        .bind(account)
        .bind(purpose)
        .bind(challenge_json)
        .bind(TTL_SECONDS)
        .execute(&mut *tx)
        .await
        .map_err(|_| Error::Database)?;
        tx.commit().await.map_err(|_| Error::Database)?;
        Ok(value)
    }

    async fn take_pg(
        &self,
        pool: &PgPool,
        account: Uuid,
        authorization: &str,
        purpose: &str,
        handle: &str,
    ) -> Result<PersistedKind, Error> {
        if !Self::valid_purpose(purpose) {
            return Err(Error::InvalidInput);
        }
        let (id, handle_digest) =
            Self::ceremony_id_from_handle(handle).map_err(|_| Error::InvalidCredentials)?;
        let binding = digest(b"chat-passkey-binding-v1:", authorization)
            .map_err(|_| Error::InvalidCredentials)?;
        let mut tx = pool.begin().await.map_err(|_| Error::Database)?;
        let row = sqlx::query(
            "SELECT user_id, purpose, challenge_json, (expires_at > clock_timestamp()) AS valid
             FROM auth_webauthn_ceremonies
             WHERE id = $1
             FOR UPDATE",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|_| Error::Database)?
        .ok_or(Error::InvalidCredentials)?;
        let valid: bool = row.get("valid");
        if !valid {
            sqlx::query("DELETE FROM auth_webauthn_ceremonies WHERE id = $1")
                .bind(id)
                .execute(&mut *tx)
                .await
                .map_err(|_| Error::Database)?;
            tx.commit().await.map_err(|_| Error::Database)?;
            return Err(Error::InvalidCredentials);
        }
        let row_user: Option<Uuid> = row.get("user_id");
        let row_purpose: String = row.get("purpose");
        let challenge_json: String = row.get("challenge_json");
        let payload: PersistedCeremony =
            serde_json::from_str(&challenge_json).map_err(|_| Error::Crypto)?;
        if row_user != Some(account)
            || row_purpose != purpose
            || !bool::from(payload.binding.ct_eq(&binding))
            || !bool::from(payload.handle_digest.ct_eq(&handle_digest))
        {
            return Err(Error::InvalidCredentials);
        }
        let deleted = sqlx::query("DELETE FROM auth_webauthn_ceremonies WHERE id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(|_| Error::Database)?
            .rows_affected();
        if deleted != 1 {
            return Err(Error::InvalidCredentials);
        }
        tx.commit().await.map_err(|_| Error::Database)?;
        Ok(payload.kind)
    }

    /// Delete expired persisted ceremonies from PostgreSQL.
    pub async fn prune_expired_pg(pool: &PgPool) -> Result<u64, Error> {
        let deleted = sqlx::query("DELETE FROM auth_webauthn_ceremonies WHERE expires_at <= clock_timestamp()")
            .execute(pool)
            .await
            .map_err(|_| Error::Database)?
            .rows_affected();
        Ok(deleted)
    }

    /// PostgreSQL-persisted variant of `start_registration`.
    pub async fn start_registration_pg(
        &self,
        pool: &PgPool,
        account: Uuid,
        authorization: &str,
        purpose: &str,
        name: &str,
        existing: &[Passkey],
    ) -> Result<(CreationChallengeResponse, Zeroizing<String>), Error> {
        let (options, state) = self.prepare_registration(account, name, existing)?;
        let handle = self
            .insert_pg(
                pool,
                account,
                authorization,
                purpose,
                PersistedKind::Registration(state),
            )
            .await?;
        Ok((options, handle))
    }

    /// PostgreSQL-persisted variant of `finish_registration`.
    pub async fn finish_registration_pg(
        &self,
        pool: &PgPool,
        account: Uuid,
        authorization: &str,
        purpose: &str,
        handle: &str,
        response: &RegisterPublicKeyCredential,
    ) -> Result<Passkey, Error> {
        let PersistedKind::Registration(state) =
            self.take_pg(pool, account, authorization, purpose, handle).await?
        else {
            return Err(Error::InvalidCredentials);
        };
        self.webauthn
            .finish_passkey_registration(response, &state)
            .map_err(|_| Error::InvalidCredentials)
    }

    /// PostgreSQL-persisted variant of `start_authentication`.
    pub async fn start_authentication_pg(
        &self,
        pool: &PgPool,
        account: Uuid,
        authorization: &str,
        purpose: &str,
        keys: &[Passkey],
    ) -> Result<(RequestChallengeResponse, Zeroizing<String>), Error> {
        let (options, state) = self.prepare_authentication(keys)?;
        let handle = self
            .insert_pg(
                pool,
                account,
                authorization,
                purpose,
                PersistedKind::Authentication {
                    state,
                    keys: keys.to_vec(),
                },
            )
            .await?;
        Ok((options, handle))
    }

    /// PostgreSQL-persisted variant of `finish_authentication`.
    pub async fn finish_authentication_pg(
        &self,
        pool: &PgPool,
        account: Uuid,
        authorization: &str,
        purpose: &str,
        handle: &str,
        response: &PublicKeyCredential,
    ) -> Result<(AuthenticationResult, Passkey), Error> {
        let PersistedKind::Authentication { state, keys } =
            self.take_pg(pool, account, authorization, purpose, handle).await?
        else {
            return Err(Error::InvalidCredentials);
        };
        self.complete_authentication(&state, keys, response)
    }

    /// Caller must first verify that the user is authorized to add a credential.
    pub fn start_registration(
        &self,
        account: Uuid,
        authorization: &str,
        name: &str,
        existing: &[Passkey],
    ) -> Result<(CreationChallengeResponse, Zeroizing<String>), Error> {
        let (options, state) = self.prepare_registration(account, name, existing)?;
        Ok((
            options,
            self.insert(account, authorization, State::Registration(state))?,
        ))
    }
    /// Caller must transactionally verify authorization and globally unique
    /// credential ID before committing this credential to the account.
    pub fn finish_registration(
        &self,
        account: Uuid,
        authorization: &str,
        handle: &str,
        response: &RegisterPublicKeyCredential,
    ) -> Result<Passkey, Error> {
        let State::Registration(state) = self.take(account, authorization, handle)? else {
            return Err(Error::InvalidCredentials);
        };
        self.webauthn
            .finish_passkey_registration(response, &state)
            .map_err(|_| Error::InvalidCredentials)
    }
    /// Caller must bind this to the password-authenticated login attempt and
    /// provide only active credentials belonging to the account.
    pub fn start_authentication(
        &self,
        account: Uuid,
        authorization: &str,
        keys: &[Passkey],
    ) -> Result<(RequestChallengeResponse, Zeroizing<String>), Error> {
        let (options, state) = self.prepare_authentication(keys)?;
        Ok((
            options,
            self.insert(
                account,
                authorization,
                State::Authentication {
                    state,
                    keys: keys.to_vec(),
                },
            )?,
        ))
    }
    /// A valid signature alone does not grant a session. The caller must lock
    /// the account and credential, recheck revocation and persist any updated
    /// counter/backup state atomically with issuing a session.
    pub fn finish_authentication(
        &self,
        account: Uuid,
        authorization: &str,
        handle: &str,
        response: &PublicKeyCredential,
    ) -> Result<(AuthenticationResult, Passkey), Error> {
        let State::Authentication { state, keys } = self.take(account, authorization, handle)?
        else {
            return Err(Error::InvalidCredentials);
        };
        self.complete_authentication(&state, keys, response)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};
    use webauthn_authenticator_rs::{WebauthnAuthenticator, softpasskey::SoftPasskey};

    #[test]
    fn simulated_passkey_checks_binding_origin_expiry_and_concurrent_replay() {
        let service =
            Arc::new(PasskeyCeremonies::new("chat.apich.org", "https://chat.apich.org").unwrap());
        let origin = Url::parse("https://chat.apich.org").unwrap();
        let account = Uuid::new_v4();
        let session = token().unwrap();
        let other_session = token().unwrap();
        // Software-only authenticator simulates user verification; it is not a hardware test.
        let mut authenticator = WebauthnAuthenticator::new(SoftPasskey::new(true));
        let (options, handle) = service
            .start_registration(account, &session, "test-user", &[])
            .unwrap();
        let response = authenticator
            .do_registration(origin.clone(), options)
            .unwrap();
        assert!(
            service
                .finish_registration(account, &other_session, &handle, &response)
                .is_err()
        );
        assert!(
            service
                .finish_registration(Uuid::new_v4(), &session, &handle, &response)
                .is_err()
        );
        let key = service
            .finish_registration(account, &session, &handle, &response)
            .unwrap();
        assert!(
            service
                .finish_registration(account, &session, &handle, &response)
                .is_err()
        );
        let (options, handle) = service
            .start_authentication(account, &session, std::slice::from_ref(&key))
            .unwrap();
        let response = authenticator
            .do_authentication(origin.clone(), options)
            .unwrap();
        let barrier = Arc::new(Barrier::new(2));
        let successes = std::thread::scope(|scope| {
            let a = {
                let service = service.clone();
                let barrier = barrier.clone();
                let response = &response;
                let handle = &handle;
                let session = &session;
                scope.spawn(move || {
                    barrier.wait();
                    service
                        .finish_authentication(account, session, handle, response)
                        .is_ok()
                })
            };
            let b = {
                let service = service.clone();
                let barrier = barrier.clone();
                let response = &response;
                let handle = &handle;
                let session = &session;
                scope.spawn(move || {
                    barrier.wait();
                    service
                        .finish_authentication(account, session, handle, response)
                        .is_ok()
                })
            };
            usize::from(a.join().unwrap()) + usize::from(b.join().unwrap())
        });
        assert_eq!(successes, 1);
        let (options, wrong_origin_handle) = service
            .start_registration(account, &session, "test-user", &[])
            .unwrap();
        let wrong_origin = Url::parse("https://chat.apich.org:8443").unwrap();
        let response = authenticator
            .do_registration(wrong_origin, options)
            .unwrap();
        assert!(
            service
                .finish_registration(account, &session, &wrong_origin_handle, &response)
                .is_err()
        );
        assert!(
            service
                .finish_registration(account, &session, &wrong_origin_handle, &response)
                .is_err()
        );
        let (options, expired_handle) = service
            .start_registration(account, &session, "test-user", &[])
            .unwrap();
        let response = authenticator.do_registration(origin, options).unwrap();
        let hash = digest(DOMAIN, &expired_handle).unwrap();
        service
            .pending
            .lock()
            .unwrap()
            .get_mut(&hash)
            .unwrap()
            .deadline = Instant::now();
        assert!(
            service
                .finish_registration(account, &session, &expired_handle, &response)
                .is_err()
        );
    }
    #[test]
    fn ceremony_capacity_is_bounded_and_expired_entries_are_pruned() {
        let service = PasskeyCeremonies::new("chat.apich.org", "https://chat.apich.org").unwrap();
        let account = Uuid::new_v4();
        let session = token().unwrap();
        let (_, state) = service
            .webauthn
            .start_passkey_registration(account, "test-user", "test-user", None)
            .unwrap();
        let binding = digest(b"chat-passkey-binding-v1:", &session).unwrap();
        let mut pending = service.pending.lock().unwrap();
        for n in 0..MAX_CEREMONIES {
            let mut key = [0; 32];
            key[..8].copy_from_slice(&(n as u64).to_le_bytes());
            pending.insert(
                key,
                Entry {
                    account,
                    binding,
                    deadline: Instant::now() + TTL,
                    wall_deadline: SystemTime::now() + TTL,
                    state: State::Registration(state.clone()),
                },
            );
        }
        drop(pending);
        assert!(matches!(
            service.insert(Uuid::new_v4(), &session, State::Registration(state.clone())),
            Err(Error::Busy)
        ));
        for entry in service.pending.lock().unwrap().values_mut() {
            entry.wall_deadline = SystemTime::now();
        }
        assert!(
            service
                .insert(account, &session, State::Registration(state))
                .is_ok()
        );
        assert_eq!(service.pending.lock().unwrap().len(), 1);
    }
    #[test]
    fn registration_requires_user_verification() {
        let service = PasskeyCeremonies::new("chat.apich.org", "https://chat.apich.org").unwrap();
        let account = Uuid::new_v4();
        let session = token().unwrap();
        let (mut options, handle) = service
            .start_registration(account, &session, "test-user", &[])
            .unwrap();
        // A malicious client can change its copy of the creation options.
        // The server must still enforce the original user-verification policy.
        options.public_key.authenticator_selection = None;
        let mut authenticator = WebauthnAuthenticator::new(SoftPasskey::new(false));
        let response = authenticator
            .do_registration(Url::parse("https://chat.apich.org").unwrap(), options)
            .unwrap();
        assert!(
            service
                .finish_registration(account, &session, &handle, &response)
                .is_err()
        );
    }
    #[test]
    fn configuration_requires_exact_https_origin() {
        assert!(PasskeyCeremonies::new("chat.apich.org", "http://chat.apich.org").is_err());
        assert!(PasskeyCeremonies::new("chat.apich.org", "https://other.apich.org").is_err());
        assert!(PasskeyCeremonies::new("chat.apich.org", "https://chat.apich.org/path").is_err());
        assert!(
            PasskeyCeremonies::new("chat.apich.org", "https://chat.apich.org?query=1").is_err()
        );
        assert!(PasskeyCeremonies::new("chat.apich.org", "https://chat.apich.org").is_ok());
    }

    #[test]
    fn persisted_ceremony_json_roundtrip_verifies_passkey() {
        let service = PasskeyCeremonies::new("chat.apich.org", "https://chat.apich.org").unwrap();
        let origin = Url::parse("https://chat.apich.org").unwrap();
        let account = Uuid::new_v4();
        let session = token().unwrap();
        let binding = digest(b"chat-passkey-binding-v1:", &session).unwrap();
        let handle = token().unwrap();
        let (id_a, handle_digest) = PasskeyCeremonies::ceremony_id_from_handle(&handle).unwrap();
        let (id_b, _) = PasskeyCeremonies::ceremony_id_from_handle(&handle).unwrap();
        assert_eq!(id_a, id_b);
        assert!(PasskeyCeremonies::valid_purpose("registration"));
        assert!(!PasskeyCeremonies::valid_purpose(""));
        assert!(!PasskeyCeremonies::valid_purpose("bad\npurpose"));

        let (options, state) = service
            .prepare_registration(account, "test-user", &[])
            .unwrap();
        let json = serde_json::to_string(&PersistedCeremony {
            binding,
            handle_digest,
            kind: PersistedKind::Registration(state),
        })
        .unwrap();
        let restored: PersistedCeremony = serde_json::from_str(&json).unwrap();
        let PersistedKind::Registration(restored_state) = restored.kind else {
            panic!("expected registration state");
        };
        let mut authenticator = WebauthnAuthenticator::new(SoftPasskey::new(true));
        let response = authenticator
            .do_registration(origin.clone(), options)
            .unwrap();
        let passkey = service
            .webauthn
            .finish_passkey_registration(&response, &restored_state)
            .unwrap();

        let (auth_options, auth_state) = service
            .prepare_authentication(std::slice::from_ref(&passkey))
            .unwrap();
        let auth_json = serde_json::to_string(&PersistedCeremony {
            binding,
            handle_digest,
            kind: PersistedKind::Authentication {
                state: auth_state,
                keys: vec![passkey],
            },
        })
        .unwrap();
        let restored_auth: PersistedCeremony = serde_json::from_str(&auth_json).unwrap();
        let PersistedKind::Authentication { state, keys } = restored_auth.kind else {
            panic!("expected authentication state");
        };
        let auth_response = authenticator
            .do_authentication(origin, auth_options)
            .unwrap();
        let (auth_result, _) = service
            .complete_authentication(&state, keys, &auth_response)
            .unwrap();
        assert!(auth_result.user_verified());
    }
}
