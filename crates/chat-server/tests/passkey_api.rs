//! Mutates an isolated disposable PostgreSQL database; software authenticator only.
use axum::{
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::{Request, StatusCode},
};
use chat_auth::{Registration, passkey_registry::PasskeyRegistry, totp_sha512};
use chat_server::{AppState, router};
use serde_json::{Value, json};
use sqlx::{PgPool, postgres::PgPoolOptions};
use std::net::SocketAddr;
use tower::ServiceExt;
use uuid::Uuid;
use webauthn_authenticator_rs::{WebauthnAuthenticator, prelude::Url, softpasskey::SoftPasskey};

async fn call(
    app: &axum::Router,
    method: &str,
    path: &str,
    body: Value,
    token: Option<&str>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header("host", "127.0.0.1:3001")
        .header("content-type", "application/json");
    if let Some(token) = token {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    let mut request = builder.body(Body::from(body.to_string())).unwrap();
    request.extensions_mut().insert(ConnectInfo(
        "127.0.0.1:12345".parse::<SocketAddr>().unwrap(),
    ));
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.headers().get("cache-control").unwrap(), "no-store");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 128 * 1024).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}
async fn fresh_code(pool: &PgPool, user: Uuid, secret: &[u8]) -> String {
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
async fn initial_passkey_routes_activate_and_log_in_without_totp() {
    let url = std::env::var("CHAT_TEST_DATABASE_URL").expect("disposable database required");
    let pool = PgPoolOptions::new()
        .max_connections(12)
        .connect(&url)
        .await
        .unwrap();
    let auth = Registration::new(pool.clone(), [72; 32]);
    auth.migrate().await.unwrap();
    let registry =
        PasskeyRegistry::new(auth.clone(), "chat.apich.org", "https://chat.apich.org").unwrap();
    let app = router(AppState::new(auth.clone(), 3001).with_passkeys(registry));
    let invite = auth.create_invite(600).await.unwrap();
    let (status, account) = call(&app, "POST", "/api/register", json!({"invite":invite.as_str(),"username":"initial_passkey_api","password":"A strong, unique password 912!"}), None).await;
    assert_eq!(status, StatusCode::OK);
    let user = account["user_id"].as_str().unwrap();
    let enrollment = account["enrollment_token"].as_str().unwrap();
    let (status, start) = call(
        &app,
        "POST",
        "/api/mfa/passkey/start",
        json!({"user_id":user,"enrollment_token":enrollment}),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let origin = Url::parse("https://chat.apich.org").unwrap();
    let mut authenticator = WebauthnAuthenticator::new(SoftPasskey::new(true));
    let credential = authenticator
        .do_registration(
            origin.clone(),
            serde_json::from_value(start["options"].clone()).unwrap(),
        )
        .unwrap();
    let body = json!({"user_id":user,"enrollment_token":enrollment,"ceremony":start["ceremony"],"credential":credential,"label":"first key"});
    let (status, _registered) =
        call(&app, "POST", "/api/mfa/passkey/finish", body.clone(), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        call(&app, "POST", "/api/mfa/passkey/finish", body, None)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    let (status, password) = call(
        &app,
        "POST",
        "/api/login/password",
        json!({"username":"initial_passkey_api","password":"A strong, unique password 912!"}),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let challenge = password["challenge"].as_str().unwrap();
    let (status, start) = call(
        &app,
        "POST",
        "/api/login/passkey/start",
        json!({"challenge":challenge}),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let assertion = authenticator
        .do_authentication(
            origin.clone(),
            serde_json::from_value(start["options"].clone()).unwrap(),
        )
        .unwrap();
    let (status, session) = call(&app, "POST", "/api/login/passkey/finish", json!({"challenge":challenge,"ceremony":start["ceremony"],"credential":assertion,"device_label":"device"}), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        call(
            &app,
            "GET",
            "/api/account",
            Value::Null,
            session["session_token"].as_str()
        )
        .await
        .0,
        StatusCode::OK
    );
    let token = session["session_token"].as_str().unwrap();
    let (status, verify) = call(
        &app,
        "POST",
        "/api/passkeys/add/passkey/verify/start",
        Value::Null,
        Some(token),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let assertion = authenticator
        .do_authentication(
            origin.clone(),
            serde_json::from_value(verify["options"].clone()).unwrap(),
        )
        .unwrap();
    let verify_body = json!({"ceremony":verify["ceremony"],"credential":assertion});
    let (status, grant) = call(
        &app,
        "POST",
        "/api/passkeys/add/passkey/verify/finish",
        verify_body.clone(),
        Some(token),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        call(
            &app,
            "POST",
            "/api/passkeys/add/passkey/verify/finish",
            verify_body,
            Some(token)
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    let (status, registration) = call(
        &app,
        "POST",
        "/api/passkeys/add/passkey/register/start",
        json!({"grant":grant["grant"]}),
        Some(token),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let mut backup = WebauthnAuthenticator::new(SoftPasskey::new(true));
    let credential = backup
        .do_registration(
            origin.clone(),
            serde_json::from_value(registration["options"].clone()).unwrap(),
        )
        .unwrap();
    let body = json!({"grant":grant["grant"],"ceremony":registration["ceremony"],"credential":credential,"label":"backup"});
    let (status, registered) = call(
        &app,
        "POST",
        "/api/passkeys/add/passkey/register/finish",
        body.clone(),
        Some(token),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        call(
            &app,
            "POST",
            "/api/passkeys/add/passkey/register/finish",
            body,
            Some(token)
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    let target = Uuid::parse_str(registered["id"].as_str().unwrap()).unwrap();
    let path = format!("/api/passkeys/{target}/revoke/passkey/start");
    let (status, start) = call(&app, "POST", &path, Value::Null, Some(token)).await;
    assert_eq!(status, StatusCode::OK);
    let assertion = authenticator
        .do_authentication(
            origin,
            serde_json::from_value(start["options"].clone()).unwrap(),
        )
        .unwrap();
    let finish_path = format!("/api/passkeys/{target}/revoke/passkey/finish");
    let body = json!({"ceremony":start["ceremony"],"credential":assertion});
    assert_eq!(
        call(&app, "POST", &finish_path, body.clone(), Some(token))
            .await
            .0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        call(&app, "POST", &finish_path, body, Some(token)).await.0,
        StatusCode::UNAUTHORIZED
    );
    let (status, page) = call(
        &app,
        "GET",
        "/api/security-events",
        Value::Null,
        Some(token),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let events = page["events"].as_array().unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|event| event["kind"] == "passkey_added")
            .count(),
        2
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event["kind"] == "passkey_revoked")
            .count(),
        1
    );
    assert!(
        events
            .iter()
            .any(|event| event["kind"] == "session_started")
    );
    assert!(
        events
            .iter()
            .all(|event| event.as_object().is_some_and(|item| item.len() == 3
                && item.contains_key("id")
                && item.contains_key("kind")
                && item.contains_key("created_unix")))
    );
    assert_eq!(
        call(
            &app,
            "GET",
            "/api/security-events?before=0",
            Value::Null,
            Some(token)
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        call(&app, "GET", "/api/security-events", Value::Null, None)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
}
#[tokio::test]
#[ignore = "requires a disposable PostgreSQL database"]
async fn passkey_routes_enroll_sign_in_and_revoke() {
    let url = std::env::var("CHAT_TEST_DATABASE_URL").expect("disposable database required");
    let pool = PgPoolOptions::new()
        .max_connections(12)
        .connect(&url)
        .await
        .unwrap();
    let auth = Registration::new(pool.clone(), [71; 32]);
    auth.migrate().await.unwrap();
    let disabled = router(AppState::new(auth.clone(), 3001));
    assert_eq!(
        call(&disabled, "GET", "/api/passkeys", Value::Null, None)
            .await
            .0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let registry =
        PasskeyRegistry::new(auth.clone(), "chat.apich.org", "https://chat.apich.org").unwrap();
    let app = router(AppState::new(auth.clone(), 3001).with_passkeys(registry));
    let invite = auth.create_invite(600).await.unwrap();
    let (status, body) = call(&app,"POST","/api/register",json!({"invite":invite.as_str(),"username":"passkey_api_user","password":"A long, unique passphrase 437!"}),None).await;
    assert_eq!(status, StatusCode::OK);
    let user = Uuid::parse_str(body["user_id"].as_str().unwrap()).unwrap();
    let enrollment = body["enrollment_token"].as_str().unwrap();
    let (status, start) = call(
        &app,
        "POST",
        "/api/mfa/totp/start",
        json!({"user_id":user,"enrollment_token":enrollment}),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let secret = data_encoding::BASE32_NOPAD
        .decode(start["secret_base32"].as_str().unwrap().as_bytes())
        .unwrap();
    let now: i64 =
        sqlx::query_scalar("SELECT floor(extract(epoch from clock_timestamp()))::bigint")
            .fetch_one(&pool)
            .await
            .unwrap();
    let code = String::from_utf8(totp_sha512(&secret, now as u64).unwrap().to_vec()).unwrap();
    assert_eq!(
        call(
            &app,
            "POST",
            "/api/mfa/totp/confirm",
            json!({"user_id":user,"enrollment_token":enrollment,"code":code}),
            None
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );
    let code = fresh_code(&pool, user, &secret).await;
    let (_, body) = call(
        &app,
        "POST",
        "/api/login/password",
        json!({"username":"passkey_api_user","password":"A long, unique passphrase 437!"}),
        None,
    )
    .await;
    let (_, session) = call(
        &app,
        "POST",
        "/api/login/totp",
        json!({"challenge":body["challenge"],"code":code,"device_label":"test"}),
        None,
    )
    .await;
    let session_token = session["session_token"].as_str().unwrap();
    let code = fresh_code(&pool, user, &secret).await;
    let (status, start) = call(
        &app,
        "POST",
        "/api/passkeys/register/start",
        json!({"code":code}),
        Some(session_token),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let mut authenticator = WebauthnAuthenticator::new(SoftPasskey::new(true));
    let origin = Url::parse("https://chat.apich.org").unwrap();
    let credential = authenticator
        .do_registration(
            origin.clone(),
            serde_json::from_value(start["options"].clone()).unwrap(),
        )
        .unwrap();
    let body = json!({"ceremony":start["ceremony"],"credential":credential,"label":"test key"});
    let (status, registered) = call(
        &app,
        "POST",
        "/api/passkeys/register/finish",
        body.clone(),
        Some(session_token),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        call(
            &app,
            "POST",
            "/api/passkeys/register/finish",
            body,
            Some(session_token)
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    let id = registered["id"].as_str().unwrap();
    let (_, keys) = call(
        &app,
        "GET",
        "/api/passkeys",
        Value::Null,
        Some(session_token),
    )
    .await;
    assert_eq!(keys["passkeys"].as_array().unwrap().len(), 1);
    let (_, password) = call(
        &app,
        "POST",
        "/api/login/password",
        json!({"username":"passkey_api_user","password":"A long, unique passphrase 437!"}),
        None,
    )
    .await;
    let challenge = password["challenge"].as_str().unwrap();
    let (status, start) = call(
        &app,
        "POST",
        "/api/login/passkey/start",
        json!({"challenge":challenge}),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let credential = authenticator
        .do_authentication(
            origin,
            serde_json::from_value(start["options"].clone()).unwrap(),
        )
        .unwrap();
    let finish = json!({"challenge":challenge,"ceremony":start["ceremony"],"credential":credential,"device_label":"passkey device"});
    let (status, login) = call(
        &app,
        "POST",
        "/api/login/passkey/finish",
        finish.clone(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let passkey_token = login["session_token"].as_str().unwrap();
    assert_eq!(
        call(
            &app,
            "GET",
            "/api/account",
            Value::Null,
            Some(passkey_token)
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        call(&app, "POST", "/api/login/passkey/finish", finish, None)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    let code = fresh_code(&pool, user, &secret).await;
    assert_eq!(
        call(
            &app,
            "DELETE",
            &format!("/api/passkeys/{id}"),
            json!({"code":code}),
            Some(session_token)
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );
    let (_, password) = call(
        &app,
        "POST",
        "/api/login/password",
        json!({"username":"passkey_api_user","password":"A long, unique passphrase 437!"}),
        None,
    )
    .await;
    assert_eq!(
        call(
            &app,
            "POST",
            "/api/login/passkey/start",
            json!({"challenge":password["challenge"]}),
            None
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    let oversized = json!({"ceremony":"a".repeat(70_000),"credential":{},"label":"test"});
    assert_eq!(
        call(
            &app,
            "POST",
            "/api/passkeys/register/finish",
            oversized,
            Some(session_token)
        )
        .await
        .0,
        StatusCode::PAYLOAD_TOO_LARGE
    );
}
