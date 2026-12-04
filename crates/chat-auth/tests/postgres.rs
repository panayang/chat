//! Requires a new disposable PostgreSQL database.
use chat_auth::{Error, Registration, totp_sha512};
use sqlx::{Row, postgres::PgPoolOptions};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a disposable PostgreSQL database"]
async fn purge_only_removes_expired_pending_accounts_and_respects_activation() {
    use std::time::Duration;
    let url = std::env::var("CHAT_TEST_DATABASE_URL").expect("disposable database required");
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect(&url)
        .await
        .unwrap();
    let auth = Registration::new(pool.clone(), [48; 32]);
    auth.migrate().await.unwrap();
    let invite = auth.create_invite(600).await.unwrap();
    let pending = auth
        .register(&invite, "purge_expired", "A unique mountain lantern 839!")
        .await
        .unwrap();
    assert!(!auth.purge_expired_pending(pending.user_id).await.unwrap());
    sqlx::query("UPDATE auth_users SET enrollment_expires_at=clock_timestamp()-interval '1 second' WHERE id=$1").bind(pending.user_id).execute(&pool).await.unwrap();
    assert!(auth.purge_expired_pending(pending.user_id).await.unwrap());
    assert!(!auth.purge_expired_pending(pending.user_id).await.unwrap());
    assert!(matches!(
        auth.register(&invite, "purge_expired", "A unique mountain lantern 839!")
            .await,
        Err(Error::InvalidInvite)
    ));
    let fresh_invite = auth.create_invite(600).await.unwrap();
    let pending = auth
        .register(
            &fresh_invite,
            "purge_expired",
            "A unique mountain lantern 839!",
        )
        .await
        .unwrap();

    // Hold the activation lock while purge waits; an active account must never
    // be removed even if a purge was already requested.
    let mut activation = pool.begin().await.unwrap();
    sqlx::query("UPDATE auth_users SET state='active',enrollment_digest=NULL,enrollment_expires_at=NULL,totp_ciphertext=decode(repeat('00',40),'hex'),last_totp_counter=1 WHERE id=$1")
        .bind(pending.user_id).execute(&mut *activation).await.unwrap();
    let copy = auth.clone();
    let id = pending.user_id;
    let mut task = tokio::spawn(async move { copy.purge_expired_pending(id).await });
    assert!(
        tokio::time::timeout(Duration::from_millis(250), &mut task)
            .await
            .is_err()
    );
    activation.commit().await.unwrap();
    assert!(!task.await.unwrap().unwrap());
    let state: String = sqlx::query_scalar("SELECT state FROM auth_users WHERE id=$1")
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(state, "active");
    let another = auth.create_invite(600).await.unwrap();
    let referenced = auth
        .register(
            &another,
            "purge_referenced",
            "A unique mountain lantern 839!",
        )
        .await
        .unwrap();
    sqlx::query("UPDATE auth_users SET enrollment_expires_at=clock_timestamp()-interval '1 second' WHERE id=$1").bind(referenced.user_id).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO auth_sessions (id,user_id,digest,device_label,expires_at) VALUES ($1,$2,$3,'test',clock_timestamp()+interval '1 hour')")
        .bind(uuid::Uuid::new_v4()).bind(referenced.user_id).bind([3u8;32].as_slice()).execute(&pool).await.unwrap();
    assert!(matches!(
        auth.purge_expired_pending(referenced.user_id).await,
        Err(Error::Database)
    ));
    let retained: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM auth_users WHERE id=$1)")
        .bind(referenced.user_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(retained);
    pool.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a disposable PostgreSQL database"]
async fn revoked_invites_cannot_register_even_when_registration_races() {
    let url = std::env::var("CHAT_TEST_DATABASE_URL").expect("disposable database required");
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect(&url)
        .await
        .unwrap();
    let auth = Registration::new(pool.clone(), [47; 32]);
    auth.migrate().await.unwrap();
    let invite = auth.create_invite(600).await.unwrap();
    assert!(auth.revoke_invite(&invite).await.unwrap());
    assert!(!auth.revoke_invite(&invite).await.unwrap());
    assert!(matches!(
        auth.register(&invite, "revoke_first", "A unique mountain lantern 839!")
            .await,
        Err(Error::InvalidInvite)
    ));
    assert!(matches!(
        auth.revoke_invite("not-an-invite").await,
        Err(Error::InvalidInvite)
    ));

    let invite = auth.create_invite(600).await.unwrap();
    let (revoked, registered) = tokio::join!(
        auth.revoke_invite(&invite),
        auth.register(&invite, "revoke_racing", "A unique mountain lantern 839!")
    );
    match (revoked.unwrap(), registered) {
        (true, Err(Error::InvalidInvite)) | (false, Ok(_)) => {}
        _ => panic!("registration and revocation must not both succeed"),
    }
    pool.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a disposable PostgreSQL database"]
async fn expiry_is_rechecked_after_waiting_for_row_locks() {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use sha2::{Digest, Sha256};
    use std::time::Duration;
    let url = std::env::var("CHAT_TEST_DATABASE_URL").expect("disposable database required");
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect(&url)
        .await
        .unwrap();
    let auth = Registration::new(pool.clone(), [43; 32]);
    auth.migrate().await.unwrap();
    let invite = auth.create_invite(600).await.unwrap();
    let pending = auth
        .register(
            &invite,
            "lock_expiry_test",
            "A unique mountain lantern 839!",
        )
        .await
        .unwrap();

    sqlx::query("UPDATE auth_users SET enrollment_expires_at=clock_timestamp()+interval '2 seconds' WHERE id=$1")
        .bind(pending.user_id).execute(&pool).await.unwrap();
    let mut blocker = pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM auth_users WHERE id=$1 FOR UPDATE")
        .bind(pending.user_id)
        .fetch_one(&mut *blocker)
        .await
        .unwrap();
    let auth_copy = auth.clone();
    let user = pending.user_id;
    let enrollment = pending.enrollment_token.to_string();
    let mut task = tokio::spawn(async move { auth_copy.start_totp(user, &enrollment).await });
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

    // Install a known test session directly to isolate the session-lock race.
    sqlx::query("UPDATE auth_users SET state='active', enrollment_digest=NULL, enrollment_expires_at=NULL, totp_ciphertext=decode(repeat('00',40),'hex'), last_totp_counter=1 WHERE id=$1")
        .bind(user)
        .execute(&pool)
        .await
        .unwrap();
    let session_token = URL_SAFE_NO_PAD.encode([7u8; 32]);
    let mut hash = Sha256::new();
    hash.update(b"chat-session-v1:");
    hash.update(session_token.as_bytes());
    let session_id = uuid::Uuid::new_v4();
    sqlx::query("INSERT INTO auth_sessions (id,user_id,digest,device_label,expires_at) VALUES ($1,$2,$3,'test',clock_timestamp()+interval '2 seconds')")
        .bind(session_id).bind(user).bind(hash.finalize().to_vec()).execute(&pool).await.unwrap();
    let mut blocker = pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM auth_sessions WHERE id=$1 FOR UPDATE")
        .bind(session_id)
        .fetch_one(&mut *blocker)
        .await
        .unwrap();
    let auth_copy = auth.clone();
    let mut task =
        tokio::spawn(async move { auth_copy.authenticate_session(&session_token).await });
    assert!(
        tokio::time::timeout(Duration::from_millis(250), &mut task)
            .await
            .is_err()
    );
    tokio::time::sleep(Duration::from_secs(3)).await;
    blocker.commit().await.unwrap();
    assert!(matches!(
        task.await.unwrap(),
        Err(Error::InvalidCredentials)
    ));

    let challenge = URL_SAFE_NO_PAD.encode([8u8; 32]);
    let mut hash = Sha256::new();
    hash.update(b"chat-login-challenge-v1:");
    hash.update(challenge.as_bytes());
    let digest = hash.finalize().to_vec();
    sqlx::query("INSERT INTO auth_login_challenges (digest,user_id,expires_at) VALUES ($1,$2,clock_timestamp()+interval '2 seconds')")
        .bind(&digest).bind(user).execute(&pool).await.unwrap();
    let mut blocker = pool.begin().await.unwrap();
    sqlx::query("SELECT digest FROM auth_login_challenges WHERE digest=$1 FOR UPDATE")
        .bind(&digest)
        .fetch_one(&mut *blocker)
        .await
        .unwrap();
    let auth_copy = auth.clone();
    let mut task =
        tokio::spawn(async move { auth_copy.finish_login(&challenge, "00000000", "test").await });
    assert!(
        tokio::time::timeout(Duration::from_millis(250), &mut task)
            .await
            .is_err()
    );
    tokio::time::sleep(Duration::from_secs(3)).await;
    blocker.commit().await.unwrap();
    assert!(matches!(
        task.await.unwrap(),
        Err(Error::InvalidCredentials)
    ));
    let attempts: i32 = sqlx::query_scalar("SELECT mfa_attempts FROM auth_users WHERE id=$1")
        .bind(user)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        attempts, 0,
        "an expired challenge cannot consume an MFA attempt"
    );
    pool.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a disposable PostgreSQL database"]
async fn invite_expiring_while_registration_waits_is_not_consumed() {
    use sha2::{Digest, Sha256};
    use std::time::Duration;
    let url = std::env::var("CHAT_TEST_DATABASE_URL").expect("disposable database required");
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect(&url)
        .await
        .unwrap();
    let auth = Registration::new(pool.clone(), [44; 32]);
    auth.migrate().await.unwrap();
    let invite = auth.create_invite(600).await.unwrap();
    let mut hash = Sha256::new();
    hash.update(b"chat-invite-v1:");
    hash.update(invite.as_bytes());
    let digest = hash.finalize().to_vec();
    sqlx::query(
        "UPDATE auth_invites SET expires_at=clock_timestamp()+interval '4 seconds' WHERE digest=$1",
    )
    .bind(&digest)
    .execute(&pool)
    .await
    .unwrap();
    let mut blocker = pool.begin().await.unwrap();
    sqlx::query("SELECT digest FROM auth_invites WHERE digest=$1 FOR UPDATE")
        .bind(&digest)
        .fetch_one(&mut *blocker)
        .await
        .unwrap();
    let auth_copy = auth.clone();
    let invite_copy = invite.to_string();
    let task = tokio::spawn(async move {
        auth_copy
            .register(
                &invite_copy,
                "expired_invite_wait",
                "Unusual amber riverside 528!",
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            let waiting: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE datname=current_database() AND wait_event_type='Lock' AND query LIKE '%SELECT digest FROM auth_invites WHERE digest=%FOR UPDATE%')")
                .fetch_one(&pool).await.unwrap();
            if waiting { break; }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }).await.expect("registration must wait for the invite lock");
    tokio::time::sleep(Duration::from_secs(5)).await;
    blocker.commit().await.unwrap();
    assert!(matches!(task.await.unwrap(), Err(Error::InvalidInvite)));
    let unused: bool =
        sqlx::query_scalar("SELECT used_at IS NULL FROM auth_invites WHERE digest=$1")
            .bind(&digest)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(unused);
    pool.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a disposable PostgreSQL database"]
async fn invites_and_enrollment_are_single_use_and_transactional() {
    let url = std::env::var("CHAT_TEST_DATABASE_URL")
        .expect("set CHAT_TEST_DATABASE_URL to a disposable database");
    let pool = PgPoolOptions::new()
        .max_connections(12)
        .connect(&url)
        .await
        .unwrap();
    let auth = Registration::new(pool.clone(), [23; 32]);
    auth.migrate().await.unwrap();
    // A used invite is rejected before password-policy evaluation/Argon2 work.
    let unusable = auth.create_invite(600).await.unwrap();
    let mut hasher = <sha2::Sha256 as sha2::Digest>::new();
    sha2::Digest::update(&mut hasher, b"chat-invite-v1:");
    sha2::Digest::update(&mut hasher, unusable.as_bytes());
    let digest = sha2::Digest::finalize(hasher).to_vec();
    sqlx::query("UPDATE auth_invites SET used_at=clock_timestamp() WHERE digest=$1")
        .bind(digest)
        .execute(&pool)
        .await
        .unwrap();
    assert!(matches!(
        auth.register(&unusable, "unused_invite_probe", "short")
            .await,
        Err(Error::InvalidInvite)
    ));
    // Password rejection must not consume a valid invite.
    let available = auth.create_invite(600).await.unwrap();
    assert!(matches!(
        auth.register(&available, "weak_password_probe", "short")
            .await,
        Err(Error::InvalidInput)
    ));
    let valid = auth
        .register(
            &available,
            "weak_password_probe",
            "A long, unique passphrase 437!",
        )
        .await
        .unwrap();
    assert!(
        auth.start_totp(valid.user_id, &valid.enrollment_token)
            .await
            .is_ok()
    );
    let invite = auth.create_invite(600).await.unwrap();
    let mut tasks = Vec::new();
    for i in 0..4 {
        let auth = auth.clone();
        let invite = invite.to_string();
        tasks.push(tokio::spawn(async move {
            auth.register(
                &invite,
                &format!("user{i}"),
                "A long, unique passphrase 437!",
            )
            .await
        }));
    }
    let mut account = None;
    for task in tasks {
        match task.await.unwrap() {
            Ok(value) => {
                assert!(account.is_none());
                account = Some(value);
            }
            Err(e) => assert_eq!(e, Error::InvalidInvite),
        }
    }
    let account = account.expect("one registration should win");
    let row =
        sqlx::query("SELECT state, password_hash, totp_ciphertext FROM auth_users WHERE id=$1")
            .bind(account.user_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(row.get::<String, _>(0), "pending_mfa");
    assert!(row.get::<String, _>(1).starts_with("$argon2id$"));
    assert!(row.get::<Option<Vec<u8>>, _>(2).is_none());
    assert!(matches!(
        auth.start_totp(account.user_id, "wrong").await,
        Err(Error::EnrollmentUnavailable)
    ));
    let secret = auth
        .start_totp(account.user_id, &account.enrollment_token)
        .await
        .unwrap();
    let stored: Vec<u8> = sqlx::query_scalar("SELECT totp_ciphertext FROM auth_users WHERE id=$1")
        .bind(account.user_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(
        !stored
            .windows(secret.len())
            .any(|window| window == secret.as_ref())
    );
    assert_eq!(
        auth.confirm_totp(account.user_id, &account.enrollment_token, "bad")
            .await,
        Err(Error::InvalidCode)
    );
    let now: i64 =
        sqlx::query_scalar("SELECT floor(extract(epoch from clock_timestamp()))::bigint")
            .fetch_one(&pool)
            .await
            .unwrap();
    let code = totp_sha512(secret.as_ref(), now as u64).unwrap();
    auth.confirm_totp(
        account.user_id,
        &account.enrollment_token,
        std::str::from_utf8(&code).unwrap(),
    )
    .await
    .unwrap();
    let row = sqlx::query(
        "SELECT state, enrollment_digest, last_totp_counter FROM auth_users WHERE id=$1",
    )
    .bind(account.user_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(row.get::<String, _>(0), "active");
    assert!(row.get::<Option<Vec<u8>>, _>(1).is_none());
    assert!(row.get::<Option<i64>, _>(2).is_some());
    assert_eq!(
        auth.confirm_totp(
            account.user_id,
            &account.enrollment_token,
            std::str::from_utf8(&code).unwrap()
        )
        .await,
        Err(Error::EnrollmentUnavailable)
    );

    let invite = auth.create_invite(600).await.unwrap();
    let locked = auth
        .register(
            &invite,
            "locked_user",
            "Another long and unique passphrase 918!",
        )
        .await
        .unwrap();
    auth.start_totp(locked.user_id, &locked.enrollment_token)
        .await
        .unwrap();
    for _ in 0..5 {
        assert_eq!(
            auth.confirm_totp(locked.user_id, &locked.enrollment_token, "invalid")
                .await,
            Err(Error::InvalidCode)
        );
    }
    assert_eq!(
        auth.confirm_totp(locked.user_id, &locked.enrollment_token, "invalid")
            .await,
        Err(Error::EnrollmentUnavailable)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a disposable PostgreSQL database"]
async fn sessions_require_mfa_reject_replay_and_can_be_revoked() {
    let url = std::env::var("CHAT_TEST_DATABASE_URL")
        .expect("set CHAT_TEST_DATABASE_URL to a disposable database");
    let pool = PgPoolOptions::new()
        .max_connections(12)
        .connect(&url)
        .await
        .unwrap();
    let auth = Registration::new(pool.clone(), [37; 32]);
    auth.migrate().await.unwrap();
    let invite = auth.create_invite(600).await.unwrap();
    let username = format!("u{}", uuid::Uuid::new_v4().simple());
    let username = &username[..32];
    let password = "A different, long passphrase 482!";
    let account = auth.register(&invite, username, password).await.unwrap();
    assert_eq!(
        auth.begin_login(username, password).await.err(),
        Some(Error::InvalidCredentials)
    );
    let secret = auth
        .start_totp(account.user_id, &account.enrollment_token)
        .await
        .unwrap();
    let now: i64 =
        sqlx::query_scalar("SELECT floor(extract(epoch from clock_timestamp()))::bigint")
            .fetch_one(&pool)
            .await
            .unwrap();
    let code = totp_sha512(secret.as_ref(), now as u64).unwrap();
    auth.confirm_totp(
        account.user_id,
        &account.enrollment_token,
        std::str::from_utf8(&code).unwrap(),
    )
    .await
    .unwrap();
    // Simulate the passage to a new TOTP step without sleeping in the test.
    sqlx::query("UPDATE auth_users SET last_totp_counter = floor(extract(epoch from clock_timestamp()) / 30)::bigint - 1 WHERE id=$1").bind(account.user_id).execute(&pool).await.unwrap();
    assert_eq!(
        auth.begin_login(username, "incorrect password").await.err(),
        Some(Error::InvalidCredentials)
    );
    let first = auth.begin_login(username, password).await.unwrap();
    let second = auth.begin_login(username, password).await.unwrap();
    let now: i64 =
        sqlx::query_scalar("SELECT floor(extract(epoch from clock_timestamp()))::bigint")
            .fetch_one(&pool)
            .await
            .unwrap();
    let code = totp_sha512(secret.as_ref(), now as u64).unwrap();
    let code = std::str::from_utf8(&code).unwrap();
    let (a, b) = tokio::join!(
        auth.finish_login(&first, code, "desktop"),
        auth.finish_login(&second, code, "other")
    );
    let session = match (a, b) {
        (Ok(s), Err(Error::InvalidCredentials)) | (Err(Error::InvalidCredentials), Ok(s)) => s,
        _ => panic!("one TOTP use must succeed"),
    };
    assert_eq!(
        auth.authenticate_session(&session.token).await.unwrap(),
        (session.id, account.user_id)
    );
    let second_challenge = auth.begin_login(username, password).await.unwrap();
    let now: i64 =
        sqlx::query_scalar("SELECT floor(extract(epoch from clock_timestamp()))::bigint")
            .fetch_one(&pool)
            .await
            .unwrap();
    let future = totp_sha512(secret.as_ref(), (now + 30) as u64).unwrap();
    let session2 = auth
        .finish_login(
            &second_challenge,
            std::str::from_utf8(&future).unwrap(),
            "laptop",
        )
        .await
        .unwrap();
    assert_eq!(auth.list_sessions(&session.token).await.unwrap().len(), 2);
    auth.revoke_session(&session.token, session2.id)
        .await
        .unwrap();
    assert_eq!(
        auth.authenticate_session(&session2.token).await.err(),
        Some(Error::InvalidCredentials)
    );
    assert!(auth.authenticate_session(&session.token).await.is_ok());
    let challenge_a = auth.begin_login(username, password).await.unwrap();
    let challenge_b = auth.begin_login(username, password).await.unwrap();
    for _ in 0..2 {
        assert_eq!(
            auth.finish_login(&challenge_a, "bad", "device").await.err(),
            Some(Error::InvalidCredentials)
        );
    }
    for _ in 0..3 {
        assert_eq!(
            auth.finish_login(&challenge_b, "bad", "device").await.err(),
            Some(Error::InvalidCredentials)
        );
    }
    assert_eq!(
        auth.finish_login(
            &challenge_b,
            std::str::from_utf8(&future).unwrap(),
            "device"
        )
        .await
        .err(),
        Some(Error::InvalidCredentials)
    );
    let attempts: i32 = sqlx::query_scalar("SELECT mfa_attempts FROM auth_users WHERE id=$1")
        .bind(account.user_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(attempts, 5);
    sqlx::query(
        "UPDATE auth_users SET password_attempts=0, password_window_start=now() WHERE id=$1",
    )
    .bind(account.user_id)
    .execute(&pool)
    .await
    .unwrap();
    for _ in 0..5 {
        assert_eq!(
            auth.begin_login(username, "incorrect").await.err(),
            Some(Error::InvalidCredentials)
        );
    }
    assert_eq!(
        auth.begin_login(username, password).await.err(),
        Some(Error::InvalidCredentials)
    );
    sqlx::query("UPDATE auth_sessions SET last_seen_at=now()-interval '31 minutes' WHERE id=$1")
        .bind(session.id)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        auth.authenticate_session(&session.token).await.err(),
        Some(Error::InvalidCredentials)
    );
    // Restore the idle clock so the following rejection is due to disabling.
    sqlx::query("UPDATE auth_sessions SET last_seen_at=clock_timestamp() WHERE id=$1")
        .bind(session.id)
        .execute(&pool)
        .await
        .unwrap();
    let mut disable = pool.begin().await.unwrap();
    sqlx::query("UPDATE auth_users SET state='disabled' WHERE id=$1")
        .bind(account.user_id)
        .execute(&mut *disable)
        .await
        .unwrap();
    let waiting_auth = auth.clone();
    let waiting_token = session.token.clone();
    let waiting =
        tokio::spawn(async move { waiting_auth.authenticate_session(&waiting_token).await });
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let blocked: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE datname=current_database() AND wait_event_type='Lock' AND query LIKE '%SELECT id FROM auth_users WHERE id=%FOR SHARE%')")
                .fetch_one(&pool).await.unwrap();
            if blocked { break; }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }).await.expect("authorization must wait for account update");
    disable.commit().await.unwrap();
    assert_eq!(waiting.await.unwrap(), Err(Error::InvalidCredentials));

    // Exercise the local operation, including cancellation of old challenges.
    sqlx::query("UPDATE auth_users SET state='active' WHERE id=$1")
        .bind(account.user_id)
        .execute(&pool)
        .await
        .unwrap();
    auth.disable_user(account.user_id).await.unwrap();
    assert_eq!(
        auth.authenticate_session(&session.token).await,
        Err(Error::InvalidCredentials)
    );
    assert_eq!(
        auth.begin_login(username, password).await.err(),
        Some(Error::InvalidCredentials)
    );
    assert_eq!(
        auth.finish_login(&challenge_a, "00000000", "device")
            .await
            .err(),
        Some(Error::InvalidCredentials)
    );
    let remaining: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM auth_login_challenges WHERE user_id=$1 AND consumed_at IS NULL",
    )
    .bind(account.user_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(remaining, 0);
    assert_eq!(
        auth.disable_user(account.user_id).await,
        Err(Error::InvalidInput)
    );
}

#[tokio::test]
#[ignore = "requires a disposable PostgreSQL database"]
async fn migration_upgrades_existing_account_constraints_without_data_loss() {
    let url = std::env::var("CHAT_TEST_DATABASE_URL").expect("disposable database required");
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await
        .unwrap();
    let schema = format!("auth_upgrade_{}", uuid::Uuid::new_v4().simple());
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(&admin)
        .await
        .unwrap();
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .after_connect(move |conn, _| {
            let sql = format!("SET search_path TO {schema}");
            Box::pin(async move {
                sqlx::query(&sql).execute(conn).await?;
                Ok(())
            })
        })
        .connect(&url)
        .await
        .unwrap();
    sqlx::raw_sql("CREATE TABLE auth_users (id uuid PRIMARY KEY, username text NOT NULL UNIQUE, password_hash text NOT NULL, state text NOT NULL CHECK (state IN ('pending_mfa', 'active')), enrollment_digest bytea UNIQUE, enrollment_expires_at timestamptz, enrollment_attempts integer NOT NULL DEFAULT 0 CHECK (enrollment_attempts >= 0), totp_ciphertext bytea, last_totp_counter bigint, created_at timestamptz NOT NULL DEFAULT now(), CHECK ((state = 'pending_mfa' AND enrollment_digest IS NOT NULL AND enrollment_expires_at IS NOT NULL) OR (state = 'active' AND enrollment_digest IS NULL AND enrollment_expires_at IS NULL AND totp_ciphertext IS NOT NULL AND last_totp_counter IS NOT NULL)))")
        .execute(&pool).await.unwrap();
    let user = uuid::Uuid::new_v4();
    sqlx::query("INSERT INTO auth_users (id,username,password_hash,state,totp_ciphertext,last_totp_counter) VALUES ($1,'existing','existing-hash','active',$2,7)")
        .bind(user).bind(vec![1u8]).execute(&pool).await.unwrap();
    let auth = Registration::new(pool.clone(), [3; 32]);
    auth.migrate().await.unwrap();
    auth.migrate().await.unwrap();
    auth.disable_user(user).await.unwrap();
    auth.migrate().await.unwrap();
    let row = sqlx::query(
        "SELECT state,password_hash,last_totp_counter,share_generation FROM auth_users WHERE id=$1",
    )
    .bind(user)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(row.get::<String, _>(0), "disabled");
    assert_eq!(row.get::<String, _>(1), "existing-hash");
    assert_eq!(row.get::<i64, _>(2), 7);
    assert_eq!(row.get::<i64, _>(3), 1);
    // A disabled account that predates the epoch column must not revive its
    // legacy generation-zero shares after a later database reactivation.
    sqlx::query("UPDATE auth_users SET share_generation=0 WHERE id=$1")
        .bind(user)
        .execute(&pool)
        .await
        .unwrap();
    auth.migrate().await.unwrap();
    let generation: i64 = sqlx::query_scalar("SELECT share_generation FROM auth_users WHERE id=$1")
        .bind(user)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(generation, 1);
}

#[tokio::test]
#[ignore = "requires a disposable PostgreSQL database"]
async fn offline_breached_password_rejection_does_not_consume_invitation() {
    use sha1::{Digest, Sha1};
    let url = std::env::var("CHAT_TEST_DATABASE_URL").expect("disposable database required");
    let pool = PgPoolOptions::new().connect(&url).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("password-hashes.txt");
    let leaked = "Lemon mosaic wilderness 8769!";
    std::fs::write(&path, format!("{:X}:42\n", Sha1::digest(leaked.as_bytes()))).unwrap();
    let list = chat_auth::breached::BreachedPasswords::from_file(&path).unwrap();
    let auth = chat_auth::Registration::new(pool.clone(), [88; 32]).with_breached_passwords(list);
    auth.migrate().await.unwrap();
    let invite = auth.create_invite(600).await.unwrap();
    assert!(matches!(
        auth.register(&invite, "offline_test", leaked).await,
        Err(chat_auth::Error::InvalidInput)
    ));
    assert!(
        auth.register(
            &invite,
            "offline_test",
            "Another uncommon coral hillside 2845!"
        )
        .await
        .is_ok()
    );
    pool.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a disposable PostgreSQL database"]
async fn phase3_auth_extensions_username_rotation_totp_piv_and_pg_ceremonies() {
    use chat_auth::passkey_registry::PasskeyRegistry;
    use chat_auth::passkeys::PasskeyCeremonies;
    use chat_auth::piv::{
        PivError, PivVerification, enroll_credential_verified, list_credentials,
        revoke_credential_verified,
    };
    use rcgen::{CertificateParams, DnType, KeyPair};
    use webauthn_authenticator_rs::{WebauthnAuthenticator, softpasskey::SoftPasskey};
    use webauthn_rs::prelude::Url;

    let url = std::env::var("CHAT_TEST_DATABASE_URL").expect("disposable database required");
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect(&url)
        .await
        .unwrap();
    let key = [61u8; 32];
    let auth = Registration::new(pool.clone(), key);
    auth.migrate().await.unwrap();
    auth.migrate().await.unwrap();

    // 1. Duplicate username maps to Error::UsernameTaken and does not consume invite.
    let inv1 = auth.create_invite(600).await.unwrap();
    let inv2 = auth.create_invite(600).await.unwrap();
    let username = format!("u{}", uuid::Uuid::new_v4().simple());
    let username = &username[..24];
    let acct = auth
        .register(&inv1, username, "A strong unique mountain lantern 839!")
        .await
        .unwrap();
    assert_eq!(
        auth.register(&inv2, username, "Another strong unique lantern 840!")
            .await
            .err(),
        Some(Error::UsernameTaken)
    );
    // inv2 remained unused and can register a different username.
    let passkey_username = format!("p{}", uuid::Uuid::new_v4().simple());
    let passkey_username = &passkey_username[..24];
    let passkey_pending = auth
        .register(&inv2, passkey_username, "A strong passkey first phrase 901!")
        .await
        .unwrap();

    // 2. Passkey-first registration + backup TOTP enrollment + session rotation.
    let registry =
        PasskeyRegistry::new(auth.clone(), "chat.apich.org", "https://chat.apich.org").unwrap();
    let origin = Url::parse("https://chat.apich.org").unwrap();
    let mut authenticator = WebauthnAuthenticator::new(SoftPasskey::new(true));
    let (opts, handle) = registry
        .start_initial_registration(passkey_pending.user_id, &passkey_pending.enrollment_token)
        .await
        .unwrap();
    let reg_resp = authenticator.do_registration(origin.clone(), opts).unwrap();
    registry
        .finish_initial_registration(
            passkey_pending.user_id,
            &passkey_pending.enrollment_token,
            &handle,
            &reg_resp,
            "primary",
        )
        .await
        .unwrap();

    let challenge = auth
        .begin_login(passkey_username, "A strong passkey first phrase 901!")
        .await
        .unwrap();
    let (auth_opts, auth_handle) = registry.start_login(&challenge).await.unwrap();
    let auth_resp = authenticator
        .do_authentication(origin.clone(), auth_opts)
        .unwrap();
    let session = registry
        .finish_login(&challenge, &auth_handle, &auth_resp, "workstation")
        .await
        .unwrap();

    let secret = auth
        .enroll_totp_for_active_user(&session.token)
        .await
        .unwrap();
    assert_eq!(
        auth.enroll_totp_for_active_user(&session.token).await.err(),
        Some(Error::EnrollmentUnavailable)
    );

    // Rotate session preserves user, device_label, expires_at ceiling and revokes old session.
    let old_expires: i64 = sqlx::query_scalar(
        "SELECT floor(extract(epoch from expires_at))::bigint FROM auth_sessions WHERE id=$1",
    )
    .bind(session.id)
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query("UPDATE auth_sessions SET last_seen_at = clock_timestamp() - interval '20 minutes' WHERE id=$1")
        .bind(session.id)
        .execute(&pool)
        .await
        .unwrap();
    let rotated = auth.rotate_session(&session.token).await.unwrap();
    assert_ne!(rotated.id, session.id);
    assert_eq!(
        auth.authenticate_session(&session.token).await.err(),
        Some(Error::InvalidCredentials)
    );
    assert_eq!(
        auth.authenticate_session(&rotated.token).await.unwrap(),
        (rotated.id, passkey_pending.user_id)
    );
    let rot_row = sqlx::query(
        "SELECT rotated_from, device_label, floor(extract(epoch from expires_at))::bigint AS exp FROM auth_sessions WHERE id=$1",
    )
    .bind(rotated.id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(rot_row.get::<Option<uuid::Uuid>, _>("rotated_from"), Some(session.id));
    assert_eq!(rot_row.get::<String, _>("device_label"), "workstation");
    assert_eq!(rot_row.get::<i64, _>("exp"), old_expires);

    // 3. PIV enrollment (step-up TOTP + live mTLS), security events, login_with_piv, and revocation.
    let mut cert_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    cert_params
        .distinguished_name
        .push(DnType::CommonName, "piv.user@example.org");
    let cert_kp = KeyPair::generate().unwrap();
    let cert = cert_params.self_signed(&cert_kp).unwrap();
    let now: i64 =
        sqlx::query_scalar("SELECT floor(extract(epoch from clock_timestamp()))::bigint")
            .fetch_one(&pool)
            .await
            .unwrap();
    let code = totp_sha512(secret.as_ref(), now as u64).unwrap();
    let code_str = std::str::from_utf8(&code).unwrap();
    let piv_id = enroll_credential_verified(
        &pool,
        passkey_pending.user_id,
        "YubiKey PIV",
        None,
        cert.der(),
        PivVerification::TotpAndLiveMtls {
            code: code_str,
            encryption_key: &key,
            peer_cert_der: cert.der(),
        },
        None,
    )
    .await
    .unwrap();
    let creds = list_credentials(&pool, passkey_pending.user_id).await.unwrap();
    assert_eq!(creds.len(), 1);
    assert_eq!(creds[0].subject_cn, "piv.user@example.org");
    assert!(creds[0].active);

    let piv_session = auth
        .login_with_piv(cert.der(), "PIV Smartcard")
        .await
        .unwrap();
    assert_eq!(
        auth.authenticate_session(&piv_session.token).await.unwrap().1,
        passkey_pending.user_id
    );
    revoke_credential_verified(
        &pool,
        passkey_pending.user_id,
        piv_id,
        PivVerification::LiveMtls {
            peer_cert_der: cert.der(),
        },
    )
    .await
    .unwrap();
    assert_eq!(
        auth.login_with_piv(cert.der(), "PIV Smartcard").await.err(),
        Some(Error::InvalidCredentials)
    );
    assert_eq!(
        revoke_credential_verified(
            &pool,
            passkey_pending.user_id,
            piv_id,
            PivVerification::LiveMtls {
                peer_cert_der: cert.der(),
            },
        )
        .await,
        Err(PivError::Unauthorized)
    );
    let piv_events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM auth_security_events WHERE user_id=$1 AND kind IN ('piv_added','piv_revoked','totp_activated')",
    )
    .bind(passkey_pending.user_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(piv_events, 3);

    // 4. Postgres-backed WebAuthn ceremony persistence round-trip.
    let ceremonies = PasskeyCeremonies::new("chat.apich.org", "https://chat.apich.org")
        .unwrap()
        .with_pool(pool.clone());
    let (pg_opts, pg_handle) = ceremonies
        .start_registration_pg(
            &pool,
            acct.user_id,
            &acct.enrollment_token,
            "initial_registration",
            username,
            &[],
        )
        .await
        .unwrap();
    let pg_resp = authenticator.do_registration(origin.clone(), pg_opts).unwrap();
    let pg_key = ceremonies
        .finish_registration_pg(
            &pool,
            acct.user_id,
            &acct.enrollment_token,
            "initial_registration",
            &pg_handle,
            &pg_resp,
        )
        .await
        .unwrap();
    let (pg_auth_opts, pg_auth_handle) = ceremonies
        .start_authentication_pg(
            &pool,
            acct.user_id,
            &rotated.token,
            "login",
            std::slice::from_ref(&pg_key),
        )
        .await
        .unwrap();
    let pg_auth_resp = authenticator
        .do_authentication(origin, pg_auth_opts)
        .unwrap();
    let (pg_auth_res, _) = ceremonies
        .finish_authentication_pg(
            &pool,
            acct.user_id,
            &rotated.token,
            "login",
            &pg_auth_handle,
            &pg_auth_resp,
        )
        .await
        .unwrap();
    assert!(pg_auth_res.user_verified());

    pool.close().await;
}
