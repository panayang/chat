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
const DOMAIN: &[u8] = b"chat-passkey-ceremony-v1:";

enum State {
    Registration(PasskeyRegistration),
    Authentication {
        state: PasskeyAuthentication,
        keys: Vec<Passkey>,
    },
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
        })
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
    /// Caller must first verify that the user is authorized to add a credential.
    pub fn start_registration(
        &self,
        account: Uuid,
        authorization: &str,
        name: &str,
        existing: &[Passkey],
    ) -> Result<(CreationChallengeResponse, Zeroizing<String>), Error> {
        if name.is_empty()
            || name.len() > 128
            || name.chars().any(char::is_control)
            || existing.len() >= MAX_KEYS
        {
            return Err(Error::InvalidInput);
        }
        let excluded = existing.iter().map(|key| key.cred_id().clone()).collect();
        let (options, state) = self
            .webauthn
            .start_passkey_registration(account, name, name, Some(excluded))
            .map_err(|_| Error::Crypto)?;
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
        if keys.is_empty() || keys.len() > MAX_KEYS {
            return Err(Error::InvalidCredentials);
        }
        let (options, state) = self
            .webauthn
            .start_passkey_authentication(keys)
            .map_err(|_| Error::Crypto)?;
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
        let result = self
            .webauthn
            .finish_passkey_authentication(response, &state)
            .map_err(|_| Error::InvalidCredentials)?;
        let key = keys
            .into_iter()
            .find(|key| key.cred_id() == result.cred_id())
            .ok_or(Error::InvalidCredentials)?;
        Ok((result, key))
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
}
