//! Mutates an isolated disposable PostgreSQL database.
use chat_auth::{Error, Registration, passkey_registry::PasskeyRegistry, totp_sha512};
use sqlx::{PgPool, postgres::PgPoolOptions};
use uuid::Uuid;
use webauthn_authenticator_rs::{WebauthnAuthenticator, softpasskey::SoftPasskey};
use webauthn_rs::prelude::Url;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a disposable PostgreSQL database"]
async fn initial_passkey_enrollment_rechecks_expiry_after_lock_wait() {
    use std::time::Duration;
    let url = std::env::var("CHAT_TEST_DATABASE_URL").expect("disposable database required");
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect(&url)
        .await
        .unwrap();
    let auth = Registration::new(pool.clone(), [23; 32]);
    auth.migrate().await.unwrap();
    let registry =
        PasskeyRegistry::new(auth.clone(), "chat.apich.org", "https://chat.apich.org").unwrap();
    let account = auth
        .register(
            &auth.create_invite(600).await.unwrap(),
            "passkey_expiry",
            "Distinct green nebula 721!",
        )
        .await
        .unwrap();
    sqlx::query("UPDATE auth_users SET enrollment_expires_at=clock_timestamp()+interval '2 seconds' WHERE id=$1")
        .bind(account.user_id).execute(&pool).await.unwrap();
    let mut blocker = pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM auth_users WHERE id=$1 FOR UPDATE")
        .bind(account.user_id)
        .fetch_one(&mut *blocker)
        .await
        .unwrap();
    let mut task = tokio::spawn(async move {
        registry
            .start_initial_registration(account.user_id, &account.enrollment_token)
            .await
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(250), &mut task)
            .await
            .is_err()
    );
    tokio::time::sleep(Duration::from_secs(3)).await;
    blocker.commit().await.unwrap();
    assert!(matches!(
        task.await.unwrap(),
        Err(Error::EnrollmentUnavailable)
    ));
    pool.close().await;
}

async fn fresh_code(pool: &PgPool, user: Uuid, secret: &[u8]) -> String {
    // Test-only clock adjustment avoids sleeping through multiple 30 s windows.
    let now: i64 =
        sqlx::query_scalar("SELECT floor(extract(epoch from clock_timestamp()))::bigint")
            .fetch_one(pool)
            .await
            .unwrap();
    sqlx::query("UPDATE auth_users SET last_totp_counter=$1 WHERE id=$2")
        .bind(now / 30 - 2)
        .bind(user)
        .execute(pool)
        .await
        .unwrap();
    String::from_utf8(totp_sha512(secret, now as u64).unwrap().to_vec()).unwrap()
}

#[tokio::test]
#[ignore = "requires a disposable PostgreSQL database"]
async fn passkey_add_grant_rechecks_session_signer_and_expiry() {
    let url = std::env::var("CHAT_TEST_DATABASE_URL").expect("disposable database required");
    let pool = PgPoolOptions::new()
        .max_connections(12)
        .connect(&url)
        .await
        .unwrap();
    let auth = Registration::new(pool.clone(), [53; 32]);
    auth.migrate().await.unwrap();
    let registry =
        PasskeyRegistry::new(auth.clone(), "chat.apich.org", "https://chat.apich.org").unwrap();
    let account = auth
        .register(
            &auth.create_invite(600).await.unwrap(),
            "passkey_add_test",
            "A strong unique passphrase 552!",
        )
        .await
        .unwrap();
    let origin = Url::parse("https://chat.apich.org").unwrap();
    let mut device = WebauthnAuthenticator::new(SoftPasskey::new(true));
    let (options, handle) = registry
        .start_initial_registration(account.user_id, &account.enrollment_token)
        .await
        .unwrap();
    let credential = device.do_registration(origin.clone(), options).unwrap();
    let first_id = registry
        .finish_initial_registration(
            account.user_id,
            &account.enrollment_token,
            &handle,
            &credential,
            "first",
        )
        .await
        .unwrap();
    let challenge = auth
        .begin_login("passkey_add_test", "A strong unique passphrase 552!")
        .await
        .unwrap();
    let (options, handle) = registry.start_login(&challenge).await.unwrap();
    let assertion = device.do_authentication(origin.clone(), options).unwrap();
    let first = registry
        .finish_login(&challenge, &handle, &assertion, "first session")
        .await
        .unwrap();
    let challenge = auth
        .begin_login("passkey_add_test", "A strong unique passphrase 552!")
        .await
        .unwrap();
    let (options, handle) = registry.start_login(&challenge).await.unwrap();
    let assertion = device.do_authentication(origin.clone(), options).unwrap();
    let second = registry
        .finish_login(&challenge, &handle, &assertion, "second session")
        .await
        .unwrap();

    let (options, handle) = registry
        .start_passkey_add_verification(&second.token)
        .await
        .unwrap();
    let assertion = device.do_authentication(origin.clone(), options).unwrap();
    let grant = registry
        .finish_passkey_add_verification(&second.token, &handle, &assertion)
        .await
        .unwrap();
    assert!(
        registry
            .start_passkey_add_registration(&first.token, &grant)
            .await
            .is_err()
    );
    let (options, ceremony) = registry
        .start_passkey_add_registration(&second.token, &grant)
        .await
        .unwrap();
    let mut backup = WebauthnAuthenticator::new(SoftPasskey::new(true));
    let response = backup.do_registration(origin.clone(), options).unwrap();
    auth.revoke_session(&first.token, second.id).await.unwrap();
    assert!(
        registry
            .finish_passkey_add_registration(
                &second.token,
                &grant,
                &ceremony,
                &response,
                "revoked session"
            )
            .await
            .is_err()
    );

    let (options, handle) = registry
        .start_passkey_add_verification(&first.token)
        .await
        .unwrap();
    let assertion = device.do_authentication(origin.clone(), options).unwrap();
    let grant = registry
        .finish_passkey_add_verification(&first.token, &handle, &assertion)
        .await
        .unwrap();
    let (options, ceremony) = registry
        .start_passkey_add_registration(&first.token, &grant)
        .await
        .unwrap();
    let response = backup.do_registration(origin.clone(), options).unwrap();
    registry
        .finish_passkey_add_registration(&first.token, &grant, &ceremony, &response, "backup")
        .await
        .unwrap();
    assert!(
        registry
            .start_passkey_add_registration(&first.token, &grant)
            .await
            .is_err()
    );

    // Revoking the authorizing key between start and finish invalidates the grant.
    let (options, handle) = registry
        .start_passkey_add_verification(&first.token)
        .await
        .unwrap();
    let assertion = device.do_authentication(origin.clone(), options).unwrap();
    let grant = registry
        .finish_passkey_add_verification(&first.token, &handle, &assertion)
        .await
        .unwrap();
    let (options, ceremony) = registry
        .start_passkey_add_registration(&first.token, &grant)
        .await
        .unwrap();
    let mut third = WebauthnAuthenticator::new(SoftPasskey::new(true));
    let response = third.do_registration(origin.clone(), options).unwrap();
    let (options, handle) = registry
        .start_passkey_revoke(&first.token, first_id)
        .await
        .unwrap();
    let assertion = backup.do_authentication(origin.clone(), options).unwrap();
    registry
        .finish_passkey_revoke(&first.token, first_id, &handle, &assertion)
        .await
        .unwrap();
    assert!(
        registry
            .finish_passkey_add_registration(&first.token, &grant, &ceremony, &response, "late")
            .await
            .is_err()
    );
    assert_eq!(registry.list(&first.token).await.unwrap().len(), 1);

    let (options, handle) = registry
        .start_passkey_add_verification(&first.token)
        .await
        .unwrap();
    let assertion = backup.do_authentication(origin, options).unwrap();
    let grant = registry
        .finish_passkey_add_verification(&first.token, &handle, &assertion)
        .await
        .unwrap();
    sqlx::query("UPDATE auth_passkey_add_grants SET expires_at=clock_timestamp()-interval '1 second' WHERE user_id=$1").bind(account.user_id).execute(&pool).await.unwrap();
    assert!(
        registry
            .start_passkey_add_registration(&first.token, &grant)
            .await
            .is_err()
    );
}

#[tokio::test]
#[ignore = "requires a disposable PostgreSQL database"]
async fn initial_passkey_can_activate_without_totp_and_cannot_remove_last_factor() {
    let url = std::env::var("CHAT_TEST_DATABASE_URL").expect("disposable database required");
    let pool = PgPoolOptions::new()
        .max_connections(12)
        .connect(&url)
        .await
        .unwrap();
    let auth = Registration::new(pool.clone(), [52; 32]);
    auth.migrate().await.unwrap();
    let registry =
        PasskeyRegistry::new(auth.clone(), "chat.apich.org", "https://chat.apich.org").unwrap();
    let account = auth
        .register(
            &auth.create_invite(600).await.unwrap(),
            "passkey_first",
            "A long, unique passphrase 995!",
        )
        .await
        .unwrap();
    assert!(
        auth.begin_login("passkey_first", "A long, unique passphrase 995!")
            .await
            .is_err()
    );
    // An unconfirmed TOTP secret must not accidentally become active.
    auth.start_totp(account.user_id, &account.enrollment_token)
        .await
        .unwrap();
    let (old_options, old_handle) = registry
        .start_initial_registration(account.user_id, &account.enrollment_token)
        .await
        .unwrap();
    let mut device = WebauthnAuthenticator::new(SoftPasskey::new(true));
    let origin = Url::parse("https://chat.apich.org").unwrap();
    let old_response = device.do_registration(origin.clone(), old_options).unwrap();
    let (options, handle) = registry
        .start_initial_registration(account.user_id, &account.enrollment_token)
        .await
        .unwrap();
    let response = device.do_registration(origin.clone(), options).unwrap();
    assert!(
        registry
            .finish_initial_registration(
                account.user_id,
                &account.enrollment_token,
                &old_handle,
                &old_response,
                "old"
            )
            .await
            .is_err()
    );
    assert!(
        registry
            .finish_initial_registration(account.user_id, "wrong", &handle, &response, "key")
            .await
            .is_err()
    );
    let credential = registry
        .finish_initial_registration(
            account.user_id,
            &account.enrollment_token,
            &handle,
            &response,
            "key",
        )
        .await
        .unwrap();
    assert!(
        registry
            .finish_initial_registration(
                account.user_id,
                &account.enrollment_token,
                &handle,
                &response,
                "key"
            )
            .await
            .is_err()
    );
    let (state, totp): (String, Option<Vec<u8>>) =
        sqlx::query_as("SELECT state,totp_ciphertext FROM auth_users WHERE id=$1")
            .bind(account.user_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(state, "active");
    assert!(totp.is_none());
    let challenge = auth
        .begin_login("passkey_first", "A long, unique passphrase 995!")
        .await
        .unwrap();
    assert!(
        auth.finish_login(&challenge, "00000000", "totp")
            .await
            .is_err()
    );
    let (options, handle) = registry.start_login(&challenge).await.unwrap();
    let assertion = device.do_authentication(origin.clone(), options).unwrap();
    let session = registry
        .finish_login(&challenge, &handle, &assertion, "passkey")
        .await
        .unwrap();
    assert_eq!(
        auth.authenticate_session(&session.token).await.unwrap().1,
        account.user_id
    );
    // The database invariant prevents accidentally revoking the only factor.
    let before_events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM auth_security_events WHERE user_id=$1 AND kind='passkey_revoked'",
    )
    .bind(account.user_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        sqlx::query("UPDATE auth_passkeys SET revoked_at=clock_timestamp() WHERE id=$1")
            .bind(credential)
            .execute(&pool)
            .await
            .is_err()
    );
    let after_events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM auth_security_events WHERE user_id=$1 AND kind='passkey_revoked'",
    )
    .bind(account.user_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(before_events, after_events);
    let active: bool =
        sqlx::query_scalar("SELECT revoked_at IS NULL FROM auth_passkeys WHERE id=$1")
            .bind(credential)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(active);
    let extra = Uuid::new_v4();
    sqlx::query("INSERT INTO auth_passkeys (id,user_id,credential_id,credential_json,rp_id,label) SELECT $1,user_id,decode('010203040506','hex'),credential_json,rp_id,'second' FROM auth_passkeys WHERE id=$2")
        .bind(extra).bind(credential).execute(&pool).await.unwrap();
    let (options, handle) = registry
        .start_passkey_revoke(&session.token, extra)
        .await
        .unwrap();
    let assertion = device.do_authentication(origin.clone(), options).unwrap();
    assert!(
        registry
            .finish_passkey_revoke(&session.token, credential, &handle, &assertion)
            .await
            .is_err()
    );
    registry
        .finish_passkey_revoke(&session.token, extra, &handle, &assertion)
        .await
        .unwrap();
    assert!(
        registry
            .finish_passkey_revoke(&session.token, extra, &handle, &assertion)
            .await
            .is_err()
    );
    let foreign = Uuid::new_v4();
    sqlx::query("INSERT INTO auth_passkeys (id,user_id,credential_id,credential_json,rp_id,label) SELECT $1,user_id,decode('010203040508','hex'),credential_json,'other.example','foreign' FROM auth_passkeys WHERE id=$2")
        .bind(foreign).bind(credential).execute(&pool).await.unwrap();
    let (options, handle) = registry
        .start_passkey_revoke(&session.token, credential)
        .await
        .unwrap();
    let assertion = device.do_authentication(origin.clone(), options).unwrap();
    assert!(matches!(
        registry
            .finish_passkey_revoke(&session.token, credential, &handle, &assertion)
            .await,
        Err(Error::InvalidInput)
    ));
    sqlx::query("UPDATE auth_passkeys SET revoked_at=clock_timestamp() WHERE id=$1")
        .bind(foreign)
        .execute(&pool)
        .await
        .unwrap();
    let extra = Uuid::new_v4();
    sqlx::query("INSERT INTO auth_passkeys (id,user_id,credential_id,credential_json,rp_id,label) SELECT $1,user_id,decode('010203040507','hex'),credential_json,rp_id,'third' FROM auth_passkeys WHERE id=$2")
        .bind(extra).bind(credential).execute(&pool).await.unwrap();
    let first = sqlx::query("UPDATE auth_passkeys SET revoked_at=clock_timestamp() WHERE id=$1")
        .bind(credential)
        .execute(&pool);
    let second = sqlx::query("UPDATE auth_passkeys SET revoked_at=clock_timestamp() WHERE id=$1")
        .bind(extra)
        .execute(&pool);
    let (first, second) = tokio::join!(first, second);
    assert_ne!(first.is_ok(), second.is_ok());
    let remaining: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM auth_passkeys WHERE user_id=$1 AND revoked_at IS NULL",
    )
    .bind(account.user_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(remaining, 1);

    // A competing successful TOTP enrollment invalidates the old passkey ceremony.
    let other = auth
        .register(
            &auth.create_invite(600).await.unwrap(),
            "passkey_race",
            "Another long, unique passphrase 446!",
        )
        .await
        .unwrap();
    let (options, handle) = registry
        .start_initial_registration(other.user_id, &other.enrollment_token)
        .await
        .unwrap();
    let response = device.do_registration(origin, options).unwrap();
    let secret = auth
        .start_totp(other.user_id, &other.enrollment_token)
        .await
        .unwrap();
    let now: i64 =
        sqlx::query_scalar("SELECT floor(extract(epoch from clock_timestamp()))::bigint")
            .fetch_one(&pool)
            .await
            .unwrap();
    let code =
        String::from_utf8(totp_sha512(secret.as_ref(), now as u64).unwrap().to_vec()).unwrap();
    auth.confirm_totp(other.user_id, &other.enrollment_token, &code)
        .await
        .unwrap();
    assert!(
        registry
            .finish_initial_registration(
                other.user_id,
                &other.enrollment_token,
                &handle,
                &response,
                "late"
            )
            .await
            .is_err()
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM auth_passkeys WHERE user_id=$1")
        .bind(other.user_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
}

#[tokio::test]
#[ignore = "requires a disposable PostgreSQL database"]
async fn passkeys_require_step_up_and_recheck_session_before_commit() {
    let url = std::env::var("CHAT_TEST_DATABASE_URL").expect("disposable database required");
    let pool = PgPoolOptions::new()
        .max_connections(12)
        .connect(&url)
        .await
        .unwrap();
    let auth = Registration::new(pool.clone(), [51; 32]);
    auth.migrate().await.unwrap();
    let invite = auth.create_invite(600).await.unwrap();
    let account = auth
        .register(
            &invite,
            "passkey_test_user",
            "A long, unique passphrase 437!",
        )
        .await
        .unwrap();
    let secret = auth
        .start_totp(account.user_id, &account.enrollment_token)
        .await
        .unwrap();
    let now: i64 =
        sqlx::query_scalar("SELECT floor(extract(epoch from clock_timestamp()))::bigint")
            .fetch_one(&pool)
            .await
            .unwrap();
    let initial =
        String::from_utf8(totp_sha512(secret.as_ref(), now as u64).unwrap().to_vec()).unwrap();
    auth.confirm_totp(account.user_id, &account.enrollment_token, &initial)
        .await
        .unwrap();
    let code = fresh_code(&pool, account.user_id, secret.as_ref()).await;
    let challenge = auth
        .begin_login("passkey_test_user", "A long, unique passphrase 437!")
        .await
        .unwrap();
    let first = auth.finish_login(&challenge, &code, "first").await.unwrap();
    let code = fresh_code(&pool, account.user_id, secret.as_ref()).await;
    let challenge = auth
        .begin_login("passkey_test_user", "A long, unique passphrase 437!")
        .await
        .unwrap();
    let second = auth
        .finish_login(&challenge, &code, "second")
        .await
        .unwrap();
    let registry =
        PasskeyRegistry::new(auth.clone(), "chat.apich.org", "https://chat.apich.org").unwrap();
    assert!(matches!(
        registry.start_registration(&first.token, "bad").await,
        Err(Error::InvalidCredentials)
    ));
    let attempts: i32 = sqlx::query_scalar("SELECT mfa_attempts FROM auth_users WHERE id=$1")
        .bind(account.user_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(attempts, 1);
    let code = fresh_code(&pool, account.user_id, secret.as_ref()).await;
    let (options, handle) = registry
        .start_registration(&first.token, &code)
        .await
        .unwrap();
    assert!(matches!(
        registry.start_registration(&first.token, &code).await,
        Err(Error::InvalidCredentials)
    ));
    let mut device = WebauthnAuthenticator::new(SoftPasskey::new(true));
    let origin = Url::parse("https://chat.apich.org").unwrap();
    let response = device.do_registration(origin.clone(), options).unwrap();
    assert!(matches!(
        registry
            .finish_registration(&second.token, &handle, &response, "key one")
            .await,
        Err(Error::InvalidCredentials)
    ));
    let id = registry
        .finish_registration(&first.token, &handle, &response, "key one")
        .await
        .unwrap();
    assert!(matches!(
        registry
            .finish_registration(&first.token, &handle, &response, "key one")
            .await,
        Err(Error::InvalidCredentials)
    ));
    let keys = registry.list(&first.token).await.unwrap();
    assert_eq!(keys.len(), 1);
    assert_eq!(keys[0].id, id);
    let duplicate = sqlx::query("INSERT INTO auth_passkeys (id,user_id,credential_id,credential_json,rp_id,label) SELECT $1,user_id,credential_id,credential_json,rp_id,'duplicate' FROM auth_passkeys WHERE id=$2").bind(Uuid::new_v4()).bind(id).execute(&pool).await;
    assert!(duplicate.is_err());
    // Password plus a valid passkey creates a normal revocable session.
    let challenge = auth
        .begin_login("passkey_test_user", "A long, unique passphrase 437!")
        .await
        .unwrap();
    let (old_options, old_handle) = registry.start_login(&challenge).await.unwrap();
    let old_assertion = device
        .do_authentication(origin.clone(), old_options)
        .unwrap();
    let (options, login_handle) = registry.start_login(&challenge).await.unwrap();
    let assertion = device.do_authentication(origin.clone(), options).unwrap();
    assert!(matches!(
        registry
            .finish_login(&challenge, &old_handle, &old_assertion, "superseded")
            .await,
        Err(Error::InvalidCredentials)
    ));
    let mut wrong_user = assertion.clone();
    wrong_user.response.user_handle = Some(Uuid::new_v4().as_bytes().to_vec().into());
    assert!(matches!(
        registry
            .finish_login(&challenge, &login_handle, &wrong_user, "wrong user")
            .await,
        Err(Error::InvalidCredentials)
    ));
    assert!(matches!(
        registry
            .finish_login(&challenge, &login_handle, &assertion, "replayed ceremony")
            .await,
        Err(Error::InvalidCredentials)
    ));
    let challenge = auth
        .begin_login("passkey_test_user", "A long, unique passphrase 437!")
        .await
        .unwrap();
    let (options, login_handle) = registry.start_login(&challenge).await.unwrap();
    let assertion = device.do_authentication(origin.clone(), options).unwrap();
    let signed_in = registry
        .finish_login(&challenge, &login_handle, &assertion, "passkey device")
        .await
        .unwrap();
    assert_eq!(
        auth.authenticate_session(&signed_in.token).await.unwrap().1,
        account.user_id
    );
    assert!(matches!(
        registry
            .finish_login(&challenge, &login_handle, &assertion, "passkey device")
            .await,
        Err(Error::InvalidCredentials)
    ));
    assert!(matches!(
        auth.finish_login(&challenge, "00000000", "device").await,
        Err(Error::InvalidCredentials)
    ));
    // Complete a newer counter before an older in-flight assertion; the old
    // snapshot must not overwrite the newer credential state.
    let challenge_a = auth
        .begin_login("passkey_test_user", "A long, unique passphrase 437!")
        .await
        .unwrap();
    let challenge_b = auth
        .begin_login("passkey_test_user", "A long, unique passphrase 437!")
        .await
        .unwrap();
    let (options_a, handle_a) = registry.start_login(&challenge_a).await.unwrap();
    let (options_b, handle_b) = registry.start_login(&challenge_b).await.unwrap();
    let assertion_a = device.do_authentication(origin.clone(), options_a).unwrap();
    let assertion_b = device.do_authentication(origin.clone(), options_b).unwrap();
    registry
        .finish_login(&challenge_b, &handle_b, &assertion_b, "newer")
        .await
        .unwrap();
    assert!(matches!(
        registry
            .finish_login(&challenge_a, &handle_a, &assertion_a, "older")
            .await,
        Err(Error::InvalidCredentials)
    ));
    let expired_challenge = auth
        .begin_login("passkey_test_user", "A long, unique passphrase 437!")
        .await
        .unwrap();
    let (expired_options, expired_handle) = registry.start_login(&expired_challenge).await.unwrap();
    let expired_assertion = device
        .do_authentication(origin.clone(), expired_options)
        .unwrap();
    let mut hasher = <sha2::Sha256 as sha2::Digest>::new();
    sha2::Digest::update(&mut hasher, b"chat-login-challenge-v1:");
    sha2::Digest::update(&mut hasher, expired_challenge.as_bytes());
    let expired_hash = sha2::Digest::finalize(hasher).to_vec();
    sqlx::query("UPDATE auth_login_challenges SET expires_at=clock_timestamp()-interval '1 second' WHERE digest=$1").bind(expired_hash).execute(&pool).await.unwrap();
    assert!(matches!(
        registry
            .finish_login(
                &expired_challenge,
                &expired_handle,
                &expired_assertion,
                "expired"
            )
            .await,
        Err(Error::InvalidCredentials)
    ));
    let code = fresh_code(&pool, account.user_id, secret.as_ref()).await;
    let (options, handle) = registry
        .start_registration(&first.token, &code)
        .await
        .unwrap();
    let mut another_device = WebauthnAuthenticator::new(SoftPasskey::new(true));
    let response = another_device
        .do_registration(origin.clone(), options)
        .unwrap();
    auth.revoke_session(&second.token, first.id).await.unwrap();
    assert!(matches!(
        registry
            .finish_registration(&first.token, &handle, &response, "revoked session")
            .await,
        Err(Error::InvalidCredentials)
    ));
    assert_eq!(registry.list(&second.token).await.unwrap().len(), 1);
    let revoked_challenge = auth
        .begin_login("passkey_test_user", "A long, unique passphrase 437!")
        .await
        .unwrap();
    let (revoked_options, revoked_handle) = registry.start_login(&revoked_challenge).await.unwrap();
    let revoked_assertion = device
        .do_authentication(origin.clone(), revoked_options)
        .unwrap();
    assert!(matches!(
        registry.revoke(&second.token, "bad", id).await,
        Err(Error::InvalidCredentials)
    ));
    let code = fresh_code(&pool, account.user_id, secret.as_ref()).await;
    registry.revoke(&second.token, &code, id).await.unwrap();
    assert!(matches!(
        registry
            .finish_login(
                &revoked_challenge,
                &revoked_handle,
                &revoked_assertion,
                "revoked"
            )
            .await,
        Err(Error::InvalidCredentials)
    ));
    assert!(registry.list(&second.token).await.unwrap().is_empty());
    let reserved: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM auth_passkeys WHERE id=$1 AND revoked_at IS NOT NULL",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(reserved, 1);
    // Concurrent reuse of the same step-up code can authorize at most one start.
    let code = fresh_code(&pool, account.user_id, secret.as_ref()).await;
    let (a, b) = tokio::join!(
        registry.start_registration(&second.token, &code),
        registry.start_registration(&second.token, &code)
    );
    assert_ne!(a.is_ok(), b.is_ok());
    let (options, handle) = a.or(b).unwrap();
    let mut device = WebauthnAuthenticator::new(SoftPasskey::new(true));
    let response = device
        .do_registration(Url::parse("https://chat.apich.org").unwrap(), options)
        .unwrap();
    auth.disable_user(account.user_id).await.unwrap();
    assert!(matches!(
        registry
            .finish_registration(&second.token, &handle, &response, "disabled user")
            .await,
        Err(Error::InvalidCredentials)
    ));
    let all: i64 = sqlx::query_scalar("SELECT count(*) FROM auth_passkeys WHERE user_id=$1")
        .bind(account.user_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(all, 1);
}
