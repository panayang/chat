//! This test mutates an isolated disposable PostgreSQL database.
use axum::{
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::{Request, StatusCode},
};
use chat_auth::{Registration, totp_sha512};
use chat_core::conversation::{Content, Conversation, MemoryPolicy, Role};
use chat_server::{AppState, router};
use chat_store::Store;
use serde_json::{Value, json};
use sqlx::postgres::PgPoolOptions;
use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use tower::ServiceExt;

struct MockProvider {
    calls: AtomicUsize,
    other_branch_seen: std::sync::atomic::AtomicBool,
    skill_seen: std::sync::atomic::AtomicBool,
    snapshot_seen: std::sync::atomic::AtomicBool,
    alternate_seen: std::sync::atomic::AtomicBool,
    image_seen: std::sync::atomic::AtomicBool,
}
impl chat_server::gateway::Provider for MockProvider {
    fn generate<'a>(
        &'a self,
        model: &'a chat_core::Model,
        tree: &'a Conversation,
        leaf: uuid::Uuid,
        _: u32,
        instructions: Option<&'a str>,
    ) -> chat_server::gateway::ProviderFuture<'a> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if model.model_id == "deepseek-flash" {
                self.alternate_seen.store(true, Ordering::SeqCst);
            }
            if tree
                .get(leaf)
                .is_some_and(|message| message.skill.is_some())
            {
                self.snapshot_seen.store(true, Ordering::SeqCst);
            }
            if instructions
                .is_some_and(|text| text.contains("User-selected skill instructions:\nBe concise"))
            {
                self.skill_seen.store(true, Ordering::SeqCst);
            }
            let failure = tree.get(leaf).is_some_and(|message| {
                message.content.iter().any(
                    |part| matches!(part, Content::Text { text } if text == "provider failure"),
                )
            });
            if !failure && tree.to_json().unwrap().contains("provider failure") {
                self.other_branch_seen.store(true, Ordering::SeqCst);
            }
            if failure {
                return Err(chat_providers::Error::Transport);
            }
            Ok(chat_providers::Response {
                text: "mock answer".into(),
                refusal: None,
                incomplete: false,
                usage: None,
            })
        })
    }
    fn generate_with_images<'a>(
        &'a self,
        _model: &'a chat_core::Model,
        tree: &'a Conversation,
        leaf: uuid::Uuid,
        _: u32,
        _: Option<&'a str>,
        images: &'a chat_server::gateway::ImageSet,
    ) -> chat_server::gateway::ProviderFuture<'a> {
        use chat_providers::ImageResolver;
        Box::pin(async move {
            let refs = tree.attachments().collect::<Vec<_>>();
            if refs.len() != 1
                || tree.branch(leaf).map_or(true, |v| v.len() != 1)
                || images
                    .resolve(refs[0].0)
                    .map_or(true, |image| image.bytes != b"\x89PNG\r\n\x1a\nselected")
            {
                return Err(chat_providers::Error::InvalidInput);
            }
            self.image_seen.store(true, Ordering::SeqCst);
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(chat_providers::Response {
                text: "image answer".into(),
                refusal: None,
                incomplete: false,
                usage: None,
            })
        })
    }
    fn generate_stream<'a>(
        &'a self,
        model: &'a chat_core::Model,
        tree: &'a Conversation,
        leaf: uuid::Uuid,
        _: u32,
        _: Option<&'a str>,
        on_delta: &'a mut (dyn FnMut(chat_providers::DeltaKind, &str) + Send),
    ) -> chat_server::gateway::ProviderFuture<'a> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if model.model_id == "deepseek-flash" {
                self.alternate_seen.store(true, Ordering::SeqCst);
            }
            on_delta(chat_providers::DeltaKind::Text, "provisional");
            if tree.get(leaf).is_some_and(|message| {
                message.content.iter().any(
                    |part| matches!(part, Content::Text { text } if text == "provider failure"),
                )
            }) {
                return Err(chat_providers::Error::Transport);
            }
            Ok(chat_providers::Response {
                text: "final answer".into(),
                refusal: None,
                incomplete: false,
                usage: None,
            })
        })
    }
}

#[allow(clippy::too_many_arguments)]
async fn call(
    app: &axum::Router,
    method: &str,
    path: &str,
    payload: Option<Value>,
    token: Option<&str>,
    host: &str,
    origin: Option<&str>,
    ip: &str,
) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("host", host)
        .header("content-type", "application/json");
    if let Some(token) = token {
        request = request.header("authorization", format!("Bearer {token}"));
    }
    if let Some(origin) = origin {
        request = request.header("origin", origin);
    }
    let mut request = request
        .body(Body::from(
            payload.map(|v| v.to_string()).unwrap_or_default(),
        ))
        .unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo(ip.parse::<SocketAddr>().unwrap()));
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.headers().get("cache-control").unwrap(), "no-store");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 100_000).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
#[ignore = "requires a disposable PostgreSQL database"]
async fn register_login_and_revoke_with_loopback_boundaries() {
    let url = std::env::var("CHAT_TEST_DATABASE_URL").expect("disposable database required");
    let pool = PgPoolOptions::new()
        .max_connections(12)
        .connect(&url)
        .await
        .unwrap();
    let auth = Registration::new(pool.clone(), [47; 32]);
    auth.migrate().await.unwrap();
    let invite = auth.create_invite(600).await.unwrap();
    let store = Store::new(pool.clone(), auth.clone(), [48; 32]);
    store.migrate().await.unwrap();
    let ledger = chat_budget::Ledger::new(pool.clone());
    ledger.migrate().await.unwrap();
    let app = router(
        AppState::new(auth.clone(), 3001)
            .with_store(store.clone())
            .with_ledger(ledger.clone()),
    );
    let host = "127.0.0.1:3001";
    let ip = "127.0.0.1:12345";
    assert_eq!(
        call(&app, "GET", "/health", None, None, "evil.example", None, ip)
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(
            &app,
            "GET",
            "/health",
            None,
            None,
            host,
            Some("https://evil.example"),
            ip
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(&app, "GET", "/api/admin", None, None, host, None, ip)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    let (status, registered) = call(&app,"POST","/api/register",Some(json!({"invite":invite.as_str(),"username":"alice","password":"A strong, unique example passphrase 482!"})),None,host,None,ip).await;
    assert_eq!(status, StatusCode::OK);
    let user = registered["user_id"].as_str().unwrap();
    let enrollment = registered["enrollment_token"].as_str().unwrap();
    let (status, setup) = call(
        &app,
        "POST",
        "/api/mfa/totp/start",
        Some(json!({"user_id":user,"enrollment_token":enrollment})),
        None,
        host,
        None,
        ip,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let secret = data_encoding::BASE32_NOPAD
        .decode(setup["secret_base32"].as_str().unwrap().as_bytes())
        .unwrap();
    assert_eq!(setup["algorithm"], "SHA512");
    assert_eq!(setup["digits"], 8);
    let now: i64 =
        sqlx::query_scalar("SELECT floor(extract(epoch from clock_timestamp()))::bigint")
            .fetch_one(&pool)
            .await
            .unwrap();
    let code = totp_sha512(&secret, now as u64).unwrap();
    assert_eq!(call(&app,"POST","/api/mfa/totp/confirm",Some(json!({"user_id":user,"enrollment_token":enrollment,"code":std::str::from_utf8(&code).unwrap()})),None,host,None,ip).await.0, StatusCode::NO_CONTENT);
    sqlx::query("UPDATE auth_users SET last_totp_counter=floor(extract(epoch from clock_timestamp())/30)::bigint-1 WHERE id=$1::uuid").bind(user).execute(&pool).await.unwrap();
    let (status, challenge) = call(
        &app,
        "POST",
        "/api/login/password",
        Some(json!({"username":"alice","password":"A strong, unique example passphrase 482!"})),
        None,
        host,
        None,
        ip,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let now: i64 =
        sqlx::query_scalar("SELECT floor(extract(epoch from clock_timestamp()))::bigint")
            .fetch_one(&pool)
            .await
            .unwrap();
    let code = totp_sha512(&secret, now as u64).unwrap();
    let (status, session) = call(&app,"POST","/api/login/totp",Some(json!({"challenge":challenge["challenge"],"code":std::str::from_utf8(&code).unwrap(),"device_label":"test browser"})),None,host,None,ip).await;
    assert_eq!(status, StatusCode::OK);
    let token = session["session_token"].as_str().unwrap();
    let id = session["session_id"].as_str().unwrap();
    assert_eq!(
        call(&app, "GET", "/api/budget", None, None, host, None, ip)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(
            &app,
            "GET",
            "/api/budget",
            None,
            Some(token),
            host,
            None,
            ip
        )
        .await
        .0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    ledger.set_service_limit(2_000_000).await.unwrap();
    ledger
        .set_user_limit(user.parse().unwrap(), 750_000)
        .await
        .unwrap();
    let (status, budget) = call(
        &app,
        "GET",
        "/api/budget",
        None,
        Some(token),
        host,
        None,
        ip,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(budget["service"]["limit_microusd"], 2_000_000);
    assert_eq!(budget["user"]["limit_microusd"], 750_000);
    // Exercise the same native transport used by the desktop UI over real TCP.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let network_app = router(
        AppState::new(auth.clone(), port)
            .with_store(store.clone())
            .with_ledger(ledger.clone()),
    );
    let network_task = tokio::spawn(async move {
        axum::serve(
            listener,
            network_app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    let client = chat_client::DevelopmentClient::new(port).unwrap();
    let second_invite = auth.create_invite(600).await.unwrap();
    let pending = client
        .register(
            &second_invite,
            "bob",
            "Another unique, long passphrase 976!",
        )
        .await
        .unwrap();
    assert!(
        client
            .password("bob", "Another unique, long passphrase 976!")
            .await
            .is_err()
    );
    let enrollment_secret = client.start_totp(&pending).await.unwrap();
    assert!(
        client
            .confirm_totp(&pending, "00000000-invalid")
            .await
            .is_err()
    );
    let secret_bytes = data_encoding::BASE32_NOPAD
        .decode(enrollment_secret.as_bytes())
        .unwrap();
    let now: i64 =
        sqlx::query_scalar("SELECT floor(extract(epoch from clock_timestamp()))::bigint")
            .fetch_one(&pool)
            .await
            .unwrap();
    let enrollment_code = totp_sha512(&secret_bytes, now as u64).unwrap();
    client
        .confirm_totp(&pending, std::str::from_utf8(&enrollment_code).unwrap())
        .await
        .unwrap();
    assert!(
        client
            .confirm_totp(&pending, std::str::from_utf8(&enrollment_code).unwrap())
            .await
            .is_err()
    );
    let second_challenge = client
        .password("bob", "Another unique, long passphrase 976!")
        .await
        .unwrap();
    sqlx::query("UPDATE auth_users SET last_totp_counter=floor(extract(epoch from clock_timestamp())/30)::bigint-1 WHERE id=$1").bind(pending.user_id).execute(&pool).await.unwrap();
    let now: i64 =
        sqlx::query_scalar("SELECT floor(extract(epoch from clock_timestamp()))::bigint")
            .fetch_one(&pool)
            .await
            .unwrap();
    let login_code = totp_sha512(&secret_bytes, now as u64).unwrap();
    let bob = client
        .totp(&second_challenge, std::str::from_utf8(&login_code).unwrap())
        .await
        .unwrap();
    assert!(client.conversations(&bob.token).await.unwrap().is_empty());
    let challenge = client
        .password("alice", "A strong, unique example passphrase 482!")
        .await
        .unwrap();
    sqlx::query("UPDATE auth_users SET last_totp_counter=floor(extract(epoch from clock_timestamp())/30)::bigint-1 WHERE id=$1::uuid").bind(user).execute(&pool).await.unwrap();
    let now: i64 =
        sqlx::query_scalar("SELECT floor(extract(epoch from clock_timestamp()))::bigint")
            .fetch_one(&pool)
            .await
            .unwrap();
    let code = totp_sha512(&secret, now as u64).unwrap();
    let network_token = client
        .totp(&challenge, std::str::from_utf8(&code).unwrap())
        .await
        .unwrap();
    let visible_budget = client.budget(&network_token.token).await.unwrap();
    assert_eq!(visible_budget.user.limit_microusd, 750_000);
    assert_eq!(visible_budget.service.limit_microusd, 2_000_000);
    assert!(client.budget(&bob.token).await.is_err());
    let mut tree = Conversation::new("native client test");
    let policy = MemoryPolicy {
        read: false,
        write: false,
    };
    let root = tree
        .append(
            None,
            Role::User,
            vec![Content::Text {
                text: "question".into(),
            }],
            policy,
        )
        .unwrap();
    let answer = tree
        .append(
            Some(root),
            Role::Assistant,
            vec![Content::Text {
                text: "answer".into(),
            }],
            policy,
        )
        .unwrap();
    let alternate = tree
        .regenerate(
            answer,
            vec![Content::Text {
                text: "alternate".into(),
            }],
            policy,
        )
        .unwrap();
    assert_eq!(
        client
            .save(&network_token.token, &tree, None)
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        client.load(&network_token.token, tree.id).await.unwrap(),
        (tree.clone(), 0)
    );
    assert!(
        client
            .save(&network_token.token, &tree, None)
            .await
            .unwrap_err()
            .contains("conflict")
    );
    assert_eq!(
        client
            .save(&network_token.token, &tree, Some(0))
            .await
            .unwrap(),
        1
    );
    let history = client.conversations(&network_token.token).await.unwrap();
    assert!(
        history
            .iter()
            .any(|entry| entry.id == tree.id && entry.revision == 1)
    );
    let sessions = client.sessions(&network_token.token).await.unwrap();
    assert!(sessions.iter().any(|entry| entry.id == network_token.id));
    assert_eq!(
        client.account_id(&bob.token).await.unwrap(),
        pending.user_id
    );
    // A separate listener gives this phase an independent development rate-limit window.
    network_task.abort();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let network_app = router(
        AppState::new(auth.clone(), port)
            .with_store(store.clone())
            .with_ledger(ledger.clone()),
    );
    let network_task = tokio::spawn(async move {
        axum::serve(
            listener,
            network_app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    let model = chat_core::Catalog::from_toml(include_str!("../../../config/models.example.toml"))
        .unwrap()
        .models
        .remove("openai_astra")
        .unwrap();
    let provider = Arc::new(MockProvider {
        calls: AtomicUsize::new(0),
        other_branch_seen: std::sync::atomic::AtomicBool::new(false),
        skill_seen: std::sync::atomic::AtomicBool::new(false),
        snapshot_seen: std::sync::atomic::AtomicBool::new(false),
        alternate_seen: std::sync::atomic::AtomicBool::new(false),
        image_seen: std::sync::atomic::AtomicBool::new(false),
    });
    let gateway =
        chat_server::gateway::Gateway::new(ledger.clone(), model, provider.clone(), 200_000, 100)
            .unwrap();
    let alternate_model =
        chat_core::Catalog::from_toml(include_str!("../../../config/models.example.toml"))
            .unwrap()
            .models
            .remove("deepseek_flash")
            .unwrap();
    let alternate_gateway = chat_server::gateway::Gateway::new(
        ledger.clone(),
        alternate_model,
        provider.clone(),
        125_000,
        80,
    )
    .unwrap();
    let gateways = chat_server::gateway::GatewaySet::new(
        [
            ("conversation".to_owned(), gateway.clone()),
            ("memory_summary".to_owned(), alternate_gateway),
        ]
        .into_iter()
        .collect(),
    )
    .unwrap();
    network_task.abort();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let network_app = router(
        AppState::new(auth.clone(), port)
            .with_store(store.clone())
            .with_ledger(ledger.clone())
            .with_gateways(gateways.clone()),
    );
    let test_app = network_app.clone();
    let test_port = port;
    let network_task = tokio::spawn(async move {
        axum::serve(
            listener,
            network_app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    let client = chat_client::DevelopmentClient::new(port).unwrap();
    let model_info = client.gateway_model(&network_token.token).await.unwrap();
    assert_eq!(model_info.reservation_microusd, 200_000);
    assert!(model_info.accepts_images);
    let mut prompt_tree = Conversation::new("gateway");
    let prompt = prompt_tree
        .append_with_skill(
            None,
            Role::User,
            vec![Content::Text {
                text: "hello".into(),
            }],
            MemoryPolicy {
                read: false,
                write: false,
            },
            Some(chat_core::conversation::SkillSnapshot {
                name: "Private name".into(),
                prompt: "Be concise".into(),
            }),
        )
        .unwrap();
    // A revocation holding the session row wins before the dispatch transaction:
    // the waiting request must neither reserve money nor call the provider.
    let race_challenge = auth
        .begin_login("alice", "A strong, unique example passphrase 482!")
        .await
        .unwrap();
    sqlx::query("UPDATE auth_users SET last_totp_counter=floor(extract(epoch from clock_timestamp())/30)::bigint-1 WHERE id=$1::uuid")
        .bind(user).execute(&pool).await.unwrap();
    let now: i64 =
        sqlx::query_scalar("SELECT floor(extract(epoch from clock_timestamp()))::bigint")
            .fetch_one(&pool)
            .await
            .unwrap();
    let race_code = totp_sha512(&secret, now as u64).unwrap();
    let race_session = auth
        .finish_login(
            &race_challenge,
            std::str::from_utf8(&race_code).unwrap(),
            "race test",
        )
        .await
        .unwrap();
    let mut revoke = pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM auth_sessions WHERE id=$1 FOR UPDATE")
        .bind(race_session.id)
        .fetch_one(&mut *revoke)
        .await
        .unwrap();
    let race_request = uuid::Uuid::new_v4();
    let race_gateway = gateway.clone();
    let race_auth = auth.clone();
    let race_tree = prompt_tree.clone();
    let race_token = race_session.token.clone();
    let waiting = tokio::spawn(async move {
        race_gateway
            .run(
                (&race_auth, &race_token),
                race_request,
                &race_tree,
                prompt,
                chat_core::AnswerLanguage::Auto,
                None,
            )
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let blocked: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE datname=current_database() AND wait_event_type='Lock' AND query LIKE '%SELECT id FROM auth_sessions WHERE digest=%FOR UPDATE%')")
                .fetch_one(&pool).await.unwrap();
            if blocked { break; }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }).await.expect("gateway must wait on the session row");
    sqlx::query("UPDATE auth_sessions SET revoked_at=clock_timestamp() WHERE id=$1")
        .bind(race_session.id)
        .execute(&mut *revoke)
        .await
        .unwrap();
    revoke.commit().await.unwrap();
    assert!(matches!(
        waiting.await.unwrap(),
        Err(chat_server::gateway::GatewayError::Auth(
            chat_auth::Error::InvalidCredentials
        ))
    ));
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    let reserved: i64 =
        sqlx::query_scalar("SELECT count(*) FROM budget_reservations WHERE request_id=$1")
            .bind(race_request)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(reserved, 0);
    let request_id = uuid::Uuid::new_v4();
    let conversation: Value = serde_json::from_str(&prompt_tree.to_json().unwrap()).unwrap();
    let invalid_payload = json!({"request_id":uuid::Uuid::new_v4(),"leaf":prompt,"conversation":conversation,"answer_language":"auto","skill_prompt":"x".repeat(chat_core::skills::MAX_PROMPT_BYTES+1),"expected_model_id":model_info.model_id,"expected_quote_id":model_info.quote_id,"expected_reservation_microusd":model_info.reservation_microusd});
    assert_eq!(
        call(
            &test_app,
            "POST",
            "/api/generate",
            Some(invalid_payload),
            Some(&network_token.token),
            &format!("127.0.0.1:{port}"),
            None,
            "127.0.0.1:12345"
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    let mut large_tree = Conversation::new("large");
    let large_leaf = large_tree
        .append(
            None,
            Role::User,
            vec![Content::Text {
                text: "a".repeat(60 * 1024),
            }],
            MemoryPolicy {
                read: false,
                write: false,
            },
        )
        .unwrap();
    let large_conversation: Value = serde_json::from_str(&large_tree.to_json().unwrap()).unwrap();
    let large_payload = json!({"request_id":uuid::Uuid::new_v4(),"leaf":large_leaf,"conversation":large_conversation,"answer_language":"auto","skill_prompt":"x".repeat(6*1024),"expected_model_id":model_info.model_id,"expected_quote_id":model_info.quote_id,"expected_reservation_microusd":model_info.reservation_microusd});
    assert_eq!(
        call(
            &test_app,
            "POST",
            "/api/generate",
            Some(large_payload),
            Some(&network_token.token),
            &format!("127.0.0.1:{port}"),
            None,
            "127.0.0.1:12345"
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    assert!(
        client
            .pending_reservations(&network_token.token, None)
            .await
            .unwrap()
            .items
            .is_empty()
    );
    let mut stale_quote = model_info.clone();
    stale_quote.reservation_microusd += 1;
    assert!(
        client
            .generate(
                &network_token.token,
                request_id,
                &prompt_tree,
                prompt,
                chat_core::AnswerLanguage::Auto,
                &stale_quote
            )
            .await
            .is_err()
    );
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    let generated = client
        .generate_with_skill(
            &network_token.token,
            request_id,
            &prompt_tree,
            prompt,
            chat_core::AnswerLanguage::Auto,
            &model_info,
            Some("Be concise"),
        )
        .await
        .unwrap();
    assert_eq!(generated.text, "mock answer");
    assert_eq!(generated.actual_microusd, Some(0));
    assert!(provider.skill_seen.load(Ordering::SeqCst));
    assert!(!provider.snapshot_seen.load(Ordering::SeqCst));
    assert!(
        client
            .pending_reservations(&network_token.token, None)
            .await
            .unwrap()
            .items
            .is_empty()
    );
    let failing = prompt_tree
        .edit_prompt(
            prompt,
            vec![Content::Text {
                text: "provider failure".into(),
            }],
            MemoryPolicy {
                read: false,
                write: false,
            },
        )
        .unwrap();
    let fail_request = uuid::Uuid::new_v4();
    assert!(
        client
            .generate(
                &network_token.token,
                fail_request,
                &prompt_tree,
                failing,
                chat_core::AnswerLanguage::Auto,
                &model_info,
            )
            .await
            .is_err()
    );
    assert_eq!(provider.calls.load(Ordering::SeqCst), 2);
    let pending_page = client
        .pending_reservations(&network_token.token, None)
        .await
        .unwrap();
    assert!(
        pending_page
            .items
            .iter()
            .any(|entry| entry.request_id == fail_request
                && entry.conversation_id == Some(prompt_tree.id)
                && entry.leaf_id == Some(failing))
    );
    assert!(
        client
            .pending_reservations(&bob.token, None)
            .await
            .unwrap()
            .items
            .is_empty()
    );

    // Restart the HTTP app while retaining the same PostgreSQL ledger.
    network_task.abort();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let network_state = AppState::new(auth.clone(), port)
        .with_store(store.clone())
        .with_ledger(ledger.clone())
        .with_gateways(gateways.clone());
    let live_registry = network_state.gateway_registry().unwrap();
    let network_app = router(network_state);
    let network_task = tokio::spawn(async move {
        axum::serve(
            listener,
            network_app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    let client = chat_client::DevelopmentClient::new(port).unwrap();
    assert_eq!(
        client
            .pending_generation(&network_token.token, prompt_tree.id, failing)
            .await
            .unwrap(),
        Some(fail_request)
    );
    assert_eq!(
        client
            .pending_generation(&bob.token, prompt_tree.id, failing)
            .await
            .unwrap(),
        None
    );
    assert!(
        client
            .generate(
                &network_token.token,
                uuid::Uuid::new_v4(),
                &prompt_tree,
                failing,
                chat_core::AnswerLanguage::Auto,
                &model_info
            )
            .await
            .is_err()
    );
    assert_eq!(provider.calls.load(Ordering::SeqCst), 2);
    assert!(
        client
            .generate(
                &network_token.token,
                fail_request,
                &prompt_tree,
                failing,
                chat_core::AnswerLanguage::Auto,
                &model_info
            )
            .await
            .is_err()
    );
    assert!(
        client
            .generate(
                &bob.token,
                uuid::Uuid::new_v4(),
                &prompt_tree,
                failing,
                chat_core::AnswerLanguage::Auto,
                &model_info
            )
            .await
            .is_err()
    );
    assert_eq!(provider.calls.load(Ordering::SeqCst), 2);
    let balance = ledger.user_balance(user.parse().unwrap()).await.unwrap();
    assert_eq!(balance.reserved_microusd, 200_000);
    assert_eq!(balance.spent_microusd, 0);
    let other_prompt = prompt_tree
        .edit_prompt(
            prompt,
            vec![Content::Text {
                text: "other".into(),
            }],
            MemoryPolicy {
                read: false,
                write: false,
            },
        )
        .unwrap();
    client
        .generate(
            &network_token.token,
            uuid::Uuid::new_v4(),
            &prompt_tree,
            other_prompt,
            chat_core::AnswerLanguage::Auto,
            &model_info,
        )
        .await
        .unwrap();
    ledger
        .set_user_limit(user.parse().unwrap(), 300_000)
        .await
        .unwrap();
    let over_limit = prompt_tree
        .edit_prompt(
            prompt,
            vec![Content::Text {
                text: "over limit".into(),
            }],
            MemoryPolicy {
                read: false,
                write: false,
            },
        )
        .unwrap();
    assert!(
        client
            .generate(
                &network_token.token,
                uuid::Uuid::new_v4(),
                &prompt_tree,
                over_limit,
                chat_core::AnswerLanguage::Auto,
                &model_info
            )
            .await
            .is_err()
    );
    assert_eq!(provider.calls.load(Ordering::SeqCst), 3);
    assert!(!provider.other_branch_seen.load(Ordering::SeqCst));
    ledger
        .settle(fail_request, user.parse().unwrap(), 0)
        .await
        .unwrap();
    ledger
        .set_user_limit(user.parse().unwrap(), 750_000)
        .await
        .unwrap();
    assert_eq!(
        client
            .pending_generation(&network_token.token, prompt_tree.id, failing)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        ledger
            .user_balance(user.parse().unwrap())
            .await
            .unwrap()
            .reserved_microusd,
        0
    );
    let private = client
        .create_share(
            &network_token.token,
            tree.id,
            1,
            None,
            Some(pending.user_id),
            600,
        )
        .await
        .unwrap();
    let shares = client.shares(&network_token.token).await.unwrap();
    assert!(!shares.truncated);
    assert!(
        shares
            .items
            .iter()
            .any(|item| item.id == private.id && item.recipient == Some(pending.user_id))
    );
    assert!(client.shares(&bob.token).await.unwrap().items.is_empty());
    assert!(client.open_share(&private.token, None).await.is_err());
    assert_eq!(
        client
            .open_share(&private.token, Some(&bob.token))
            .await
            .unwrap(),
        tree
    );
    client
        .revoke_share(&network_token.token, private.id)
        .await
        .unwrap();
    assert!(
        client
            .open_share(&private.token, Some(&bob.token))
            .await
            .is_err()
    );
    assert!(
        client
            .shares(&network_token.token)
            .await
            .unwrap()
            .items
            .iter()
            .all(|item| item.id != private.id)
    );
    let public = client
        .create_share(&network_token.token, tree.id, 1, Some(answer), None, 600)
        .await
        .unwrap();
    let branch = client.open_share(&public.token, None).await.unwrap();
    assert!(branch.get(answer).is_some());
    assert!(branch.get(alternate).is_none());
    client
        .revoke_share(&network_token.token, public.id)
        .await
        .unwrap();
    // Streaming keeps reservations after success and after an uncertain provider failure.
    let (_, stream_user) = auth
        .authenticate_session(&network_token.token)
        .await
        .unwrap();
    ledger.set_service_limit(9_000_000).await.unwrap();
    ledger.set_user_limit(stream_user, 9_000_000).await.unwrap();
    // Image generation uploads only the selected branch and charges the same ledger.
    // A separate listener keeps its rate-limit window independent of later tests.
    let image_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let image_port = image_listener.local_addr().unwrap().port();
    let image_app = router(
        AppState::new(auth.clone(), image_port)
            .with_ledger(ledger.clone())
            .with_gateways(gateways.clone()),
    );
    let image_server = tokio::spawn(async move {
        axum::serve(
            image_listener,
            image_app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    let image_client = chat_client::DevelopmentClient::new(image_port).unwrap();
    let mut image_tree = Conversation::new("image generation");
    let selected_id = uuid::Uuid::new_v4();
    let other_id = uuid::Uuid::new_v4();
    let policy = MemoryPolicy {
        read: false,
        write: false,
    };
    let leaf = image_tree
        .append(
            None,
            Role::User,
            vec![
                Content::Text {
                    text: "describe".into(),
                },
                Content::Attachment {
                    id: selected_id,
                    media_type: "image/png".into(),
                    name: "one.png".into(),
                },
            ],
            policy,
        )
        .unwrap();
    image_tree
        .append(
            None,
            Role::User,
            vec![Content::Attachment {
                id: other_id,
                media_type: "image/png".into(),
                name: "private.png".into(),
            }],
            policy,
        )
        .unwrap();
    let image_bundle = chat_local::bundle::Bundle::new(
        image_tree,
        [
            (selected_id, b"\x89PNG\r\n\x1a\nselected".to_vec()),
            (other_id, b"\x89PNG\r\n\x1a\nprivate".to_vec()),
        ]
        .into_iter()
        .collect(),
    )
    .unwrap();
    let (_, image_before) = ledger.balances(stream_user).await.unwrap();
    let image_request = uuid::Uuid::new_v4();
    let image_result = image_client
        .generate_with_images(
            &network_token.token,
            image_request,
            &image_bundle,
            leaf,
            chat_core::AnswerLanguage::Auto,
            &model_info,
            None,
        )
        .await
        .unwrap();
    assert_eq!(image_result.text, "image answer");
    assert!(provider.image_seen.load(Ordering::SeqCst));
    let (_, image_after) = ledger.balances(stream_user).await.unwrap();
    assert_eq!(image_result.actual_microusd, Some(0));
    assert_eq!(image_after.reserved_microusd, image_before.reserved_microusd);
    assert!(
        image_client
            .generate_with_images(
                &network_token.token,
                image_request,
                &image_bundle,
                leaf,
                chat_core::AnswerLanguage::Auto,
                &model_info,
                None
            )
            .await
            .is_err()
    );
    let alternate = image_client
        .gateway_usages(&network_token.token)
        .await
        .unwrap()
        .into_iter()
        .find(|item| item.usage == "memory_summary")
        .unwrap()
        .model;
    assert!(alternate.accepts_images);
    let mut alternate_tree = Conversation::new("image alternate usage");
    let alternate_leaf = alternate_tree
        .append(
            None,
            Role::User,
            vec![
                Content::Text {
                    text: "describe".into(),
                },
                Content::Attachment {
                    id: selected_id,
                    media_type: "image/png".into(),
                    name: "one.png".into(),
                },
            ],
            policy,
        )
        .unwrap();
    let alternate_bundle = chat_local::bundle::Bundle::new(
        alternate_tree,
        [(selected_id, b"\x89PNG\r\n\x1a\nselected".to_vec())]
            .into_iter()
            .collect(),
    )
    .unwrap();
    assert_eq!(
        image_client
            .generate_with_images_for_usage(
                &network_token.token,
                uuid::Uuid::new_v4(),
                &alternate_bundle,
                alternate_leaf,
                chat_core::AnswerLanguage::Auto,
                "memory_summary",
                &alternate,
                None
            )
            .await
            .unwrap()
            .reserved_microusd,
        125_000
    );
    image_server.abort();
    let (_, before) = ledger.balances(stream_user).await.unwrap();
    for (prompt_text, terminal) in [("stream me", "completed"), ("provider failure", "error")] {
        let mut stream_tree = Conversation::new("stream integration");
        let stream_leaf = stream_tree
            .append(
                None,
                Role::User,
                vec![Content::Text {
                    text: prompt_text.into(),
                }],
                MemoryPolicy {
                    read: false,
                    write: false,
                },
            )
            .unwrap();
        let request_id = uuid::Uuid::new_v4();
        let payload = json!({"request_id":request_id, "leaf":stream_leaf, "conversation":serde_json::from_str::<Value>(&stream_tree.to_json().unwrap()).unwrap(), "answer_language":"auto", "expected_model_id":model_info.model_id,"expected_quote_id":model_info.quote_id, "expected_reservation_microusd":model_info.reservation_microusd});
        let mut request = Request::builder()
            .method("POST")
            .uri("/api/generate/stream")
            .header("host", format!("127.0.0.1:{test_port}"))
            .header(
                "authorization",
                format!("Bearer {}", network_token.token.as_str()),
            )
            .header("content-type", "application/json")
            .body(Body::from(payload.to_string()))
            .unwrap();
        request.extensions_mut().insert(ConnectInfo(
            "127.0.0.3:12345".parse::<SocketAddr>().unwrap(),
        ));
        let response = test_app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            response
                .headers()
                .get("content-type")
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("text/event-stream")
        );
        let body = to_bytes(response.into_body(), 100_000).await.unwrap();
        let events: Vec<Value> = std::str::from_utf8(&body)
            .unwrap()
            .split("\n\n")
            .filter_map(|line| line.strip_prefix("data: "))
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(events[0]["type"], "delta");
        assert_eq!(events[0]["text"], "provisional");
        assert_eq!(events[1]["type"], terminal);
        assert_eq!(events[1]["request_id"], request_id.to_string());
        assert_eq!(events[1]["settlement"], "auto");
        if terminal == "error" {
            assert_eq!(events[1]["error"], "outcome_unknown");
        }
        assert_eq!(
            call(
                &test_app,
                "POST",
                "/api/generate/stream",
                Some(payload),
                Some(&network_token.token),
                &format!("127.0.0.1:{test_port}"),
                None,
                "127.0.0.4:12345"
            )
            .await
            .0,
            StatusCode::CONFLICT
        );
    }
    let mut disconnected_tree = Conversation::new("disconnected stream");
    let disconnected_leaf = disconnected_tree
        .append(
            None,
            Role::User,
            vec![Content::Text {
                text: "disconnect".into(),
            }],
            MemoryPolicy {
                read: false,
                write: false,
            },
        )
        .unwrap();
    let disconnected_request = uuid::Uuid::new_v4();
    let payload = json!({"request_id":disconnected_request, "leaf":disconnected_leaf, "conversation":serde_json::from_str::<Value>(&disconnected_tree.to_json().unwrap()).unwrap(), "answer_language":"auto", "expected_model_id":model_info.model_id,"expected_quote_id":model_info.quote_id, "expected_reservation_microusd":model_info.reservation_microusd});
    let mut request = Request::builder()
        .method("POST")
        .uri("/api/generate/stream")
        .header("host", format!("127.0.0.1:{test_port}"))
        .header(
            "authorization",
            format!("Bearer {}", network_token.token.as_str()),
        )
        .header("content-type", "application/json")
        .body(Body::from(payload.to_string()))
        .unwrap();
    request.extensions_mut().insert(ConnectInfo(
        "127.0.0.5:12345".parse::<SocketAddr>().unwrap(),
    ));
    let response = test_app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    drop(response);
    // Disconnecting after the headers does not establish that the provider
    // avoided billing. The same prompt remains blocked until reconciliation.
    assert_eq!(
        ledger
            .pending_for_prompt(
                user.parse().unwrap(),
                disconnected_tree.id,
                disconnected_leaf
            )
            .await
            .unwrap(),
        Some(disconnected_request)
    );
    assert_eq!(
        call(
            &test_app,
            "POST",
            "/api/generate/stream",
            Some(payload),
            Some(&network_token.token),
            &format!("127.0.0.1:{test_port}"),
            None,
            "127.0.0.6:12345"
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    let mut native_tree = Conversation::new("native streamed request");
    let native_leaf = native_tree
        .append(
            None,
            Role::User,
            vec![Content::Text {
                text: "hello".into(),
            }],
            MemoryPolicy {
                read: false,
                write: false,
            },
        )
        .unwrap();
    let mut provisional = String::new();
    let response = client
        .generate_stream_with_skill(
            &network_token.token,
            uuid::Uuid::new_v4(),
            &native_tree,
            native_leaf,
            chat_core::AnswerLanguage::Auto,
            &model_info,
            None,
            |kind, text| {
                assert_eq!(kind, chat_client::StreamDeltaKind::Text);
                provisional.push_str(text);
            },
        )
        .await
        .unwrap();
    assert_eq!(provisional, "provisional");
    assert_eq!(response.text, "final answer");
    let usages = client.gateway_usages(&network_token.token).await.unwrap();
    assert_eq!(usages.len(), 2);
    let summary = usages
        .iter()
        .find(|entry| entry.usage == "memory_summary")
        .unwrap();
    assert_eq!(summary.model.model_id, "deepseek-flash");
    assert_eq!(summary.model.reservation_microusd, 125_000);
    let mut usage_tree = Conversation::new("usage-specific request");
    let usage_leaf = usage_tree
        .append(
            None,
            Role::User,
            vec![Content::Text {
                text: "summarize".into(),
            }],
            MemoryPolicy {
                read: false,
                write: false,
            },
        )
        .unwrap();
    assert!(
        client
            .generate_stream_for_usage(
                &network_token.token,
                uuid::Uuid::new_v4(),
                &usage_tree,
                usage_leaf,
                chat_core::AnswerLanguage::Auto,
                "memory_summary",
                &model_info,
                None,
                |_, _| {}
            )
            .await
            .is_err()
    );
    let result = client
        .generate_stream_for_usage(
            &network_token.token,
            uuid::Uuid::new_v4(),
            &usage_tree,
            usage_leaf,
            chat_core::AnswerLanguage::Auto,
            "memory_summary",
            &summary.model,
            None,
            |_, _| {},
        )
        .await
        .unwrap();
    assert_eq!(result.reserved_microusd, 125_000);
    assert!(provider.alternate_seen.load(Ordering::SeqCst));
    let (_, after) = ledger.balances(stream_user).await.unwrap();
    assert_eq!(after.reserved_microusd - before.reserved_microusd, 400_000);
    // Replacing a route with the same model and price still invalidates its old quote.
    let old_snapshot = live_registry.snapshot().unwrap();
    let replacement_model =
        chat_core::Catalog::from_toml(include_str!("../../../config/models.example.toml"))
            .unwrap()
            .models
            .remove("openai_astra")
            .unwrap();
    let replacement = chat_server::gateway::Gateway::new(
        ledger.clone(),
        replacement_model,
        provider.clone(),
        200_000,
        99,
    )
    .unwrap();
    let replacement_id = replacement.quote_id();
    live_registry
        .replace(
            chat_server::gateway::GatewaySet::new(
                [("conversation".to_owned(), replacement)]
                    .into_iter()
                    .collect(),
            )
            .unwrap(),
        )
        .unwrap();
    assert_eq!(
        old_snapshot.get("conversation").unwrap().quote_id(),
        model_info.quote_id
    );
    let new_quote = client.gateway_model(&network_token.token).await.unwrap();
    assert_eq!(new_quote.model_id, model_info.model_id);
    assert_eq!(
        new_quote.reservation_microusd,
        model_info.reservation_microusd
    );
    assert_eq!(new_quote.quote_id, replacement_id);
    assert_ne!(new_quote.quote_id, model_info.quote_id);
    let mut reload_tree = Conversation::new("after reload");
    let reload_leaf = reload_tree
        .append(
            None,
            Role::User,
            vec![Content::Text {
                text: "hello".into(),
            }],
            MemoryPolicy {
                read: false,
                write: false,
            },
        )
        .unwrap();
    let calls_before = provider.calls.load(Ordering::SeqCst);
    assert!(
        client
            .generate_stream_with_skill(
                &network_token.token,
                uuid::Uuid::new_v4(),
                &reload_tree,
                reload_leaf,
                chat_core::AnswerLanguage::Auto,
                &model_info,
                None,
                |_, _| {}
            )
            .await
            .is_err()
    );
    assert_eq!(provider.calls.load(Ordering::SeqCst), calls_before);
    let (_, after_stale) = ledger.balances(stream_user).await.unwrap();
    assert_eq!(after_stale.reserved_microusd, after.reserved_microusd);
    assert!(
        client
            .generate_stream_with_skill(
                &network_token.token,
                uuid::Uuid::new_v4(),
                &reload_tree,
                reload_leaf,
                chat_core::AnswerLanguage::Auto,
                &new_quote,
                None,
                |_, _| {}
            )
            .await
            .is_ok()
    );
    let event_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let event_port = event_listener.local_addr().unwrap().port();
    let event_app = router(AppState::new(auth.clone(), event_port));
    let event_server = tokio::spawn(async move {
        axum::serve(
            event_listener,
            event_app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    let event_client = chat_client::DevelopmentClient::new(event_port).unwrap();
    let bob_events_before = event_client
        .security_events(&bob.token, None)
        .await
        .unwrap();
    sqlx::query("INSERT INTO auth_security_events(user_id,kind) SELECT $1,'passkey_added' FROM generate_series(1,55)").bind(stream_user).execute(&pool).await.unwrap();
    let first_events = event_client
        .security_events(&network_token.token, None)
        .await
        .unwrap();
    assert_eq!(first_events.items.len(), 50);
    let second_events = event_client
        .security_events(&network_token.token, first_events.next_before)
        .await
        .unwrap();
    assert!(!second_events.items.is_empty());
    assert!(first_events.items.last().unwrap().id > second_events.items.first().unwrap().id);
    let bob_events_after = event_client
        .security_events(&bob.token, None)
        .await
        .unwrap();
    assert_eq!(
        bob_events_before
            .items
            .iter()
            .map(|event| event.id)
            .collect::<Vec<_>>(),
        bob_events_after
            .items
            .iter()
            .map(|event| event.id)
            .collect::<Vec<_>>()
    );
    assert!(
        event_client
            .security_events(&network_token.token, Some(0))
            .await
            .is_err()
    );
    event_server.abort();
    client.revoke_session(&bob.token, bob.id).await.unwrap();
    client
        .revoke_session(&network_token.token, network_token.id)
        .await
        .unwrap();
    assert!(client.conversations(&network_token.token).await.is_err());
    network_task.abort();
    let mut conversation = Conversation::new("API integration");
    let leaf = conversation
        .append(
            None,
            Role::User,
            vec![Content::Text {
                text: "x".repeat(5000),
            }],
            MemoryPolicy {
                read: false,
                write: false,
            },
        )
        .unwrap();
    let path = format!("/api/conversations/{}", conversation.id);
    let save = json!({"expected_revision": null, "conversation": serde_json::from_str::<Value>(&conversation.to_json().unwrap()).unwrap()});
    assert_eq!(
        call(&app, "PUT", &path, Some(save.clone()), None, host, None, ip)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    let (status, saved) = call(
        &app,
        "PUT",
        &path,
        Some(save.clone()),
        Some(token),
        host,
        None,
        ip,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(saved["revision"], 0);
    assert_eq!(
        call(&app, "PUT", &path, Some(save), Some(token), host, None, ip)
            .await
            .0,
        StatusCode::CONFLICT
    );
    let (status, loaded) = call(&app, "GET", &path, None, Some(token), host, None, ip).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        loaded["conversation"]["conversation"]["id"],
        conversation.id.to_string()
    );
    // The binary endpoint stores one validated complete snapshot and refuses
    // legacy reads until attachment-aware clients use the bundle endpoint.
    let mut image_tree = Conversation::new("binary API");
    let image_id = uuid::Uuid::new_v4();
    image_tree
        .append(
            None,
            Role::User,
            vec![Content::Attachment {
                id: image_id,
                media_type: "image/png".into(),
                name: "x.png".into(),
            }],
            MemoryPolicy {
                read: false,
                write: false,
            },
        )
        .unwrap();
    let bundle = chat_local::bundle::Bundle::new(
        image_tree.clone(),
        [(image_id, b"png fixture".to_vec())].into_iter().collect(),
    )
    .unwrap()
    .encode()
    .unwrap();
    let bundle_path = format!("/api/conversations/{}/bundle", image_tree.id);
    let mut request = Request::builder()
        .method("PUT")
        .uri(&bundle_path)
        .header("host", host)
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/octet-stream")
        .header("x-chat-expected-revision", "new")
        .body(Body::from(bundle.to_vec()))
        .unwrap();
    request.extensions_mut().insert(ConnectInfo(
        "127.0.0.33:12000".parse::<SocketAddr>().unwrap(),
    ));
    assert_eq!(
        app.clone().oneshot(request).await.unwrap().status(),
        StatusCode::OK
    );
    let mut request = Request::builder()
        .method("GET")
        .uri(&bundle_path)
        .header("host", host)
        .header("authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    request.extensions_mut().insert(ConnectInfo(
        "127.0.0.33:12000".parse::<SocketAddr>().unwrap(),
    ));
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers().get("x-chat-revision").unwrap(), "0");
    let received = to_bytes(
        response.into_body(),
        chat_core::conversation::MAX_IMPORT_BYTES,
    )
    .await
    .unwrap();
    let loaded_bundle = chat_local::bundle::Bundle::decode(&received).unwrap();
    assert_eq!(loaded_bundle.conversation(), &image_tree);
    assert_eq!(
        loaded_bundle.attachment(image_id),
        Some(b"png fixture".as_slice())
    );
    let legacy_path = format!("/api/conversations/{}", image_tree.id);
    assert_eq!(
        call(
            &app,
            "GET",
            &legacy_path,
            None,
            Some(token),
            host,
            None,
            "127.0.0.33:12000"
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    let (status, image_share) = call(&app, "POST", "/api/shares", Some(json!({"conversation_id":image_tree.id,"revision":0,"leaf":null,"recipient":null,"lifetime_seconds":600})), Some(token), host, None, "127.0.0.44:10000").await;
    assert_eq!(status, StatusCode::OK);
    let image_token = image_share["token"].as_str().unwrap();
    let mut request = Request::builder()
        .method("POST")
        .uri("/api/shares/open-bundle")
        .header("host", host)
        .header("content-type", "application/json")
        .body(Body::from(json!({"token":image_token}).to_string()))
        .unwrap();
    request.extensions_mut().insert(ConnectInfo(
        "127.0.0.45:10000".parse::<SocketAddr>().unwrap(),
    ));
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(
        response.into_body(),
        chat_core::conversation::MAX_IMPORT_BYTES,
    )
    .await
    .unwrap();
    let shared = chat_local::bundle::Bundle::decode(&bytes).unwrap();
    assert_eq!(shared.attachment(image_id), Some(b"png fixture".as_slice()));
    assert_eq!(
        call(
            &app,
            "POST",
            "/api/shares/open",
            Some(json!({"token":image_token})),
            None,
            host,
            None,
            "127.0.0.46:10000"
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    let (status, share) = call(&app, "POST", "/api/shares", Some(json!({"conversation_id":conversation.id,"revision":0,"leaf":leaf,"recipient":null,"lifetime_seconds":600})), Some(token), host, None, ip).await;
    assert_eq!(status, StatusCode::OK);
    let share_token = share["token"].as_str().unwrap();
    assert_eq!(
        call(
            &app,
            "POST",
            "/api/shares/open",
            Some(json!({"token":share_token})),
            None,
            host,
            None,
            ip
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        call(
            &app,
            "DELETE",
            &format!("/api/shares/{}", share["id"].as_str().unwrap()),
            None,
            Some(token),
            host,
            None,
            ip
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        call(
            &app,
            "POST",
            "/api/shares/open",
            Some(json!({"token":share_token})),
            None,
            host,
            None,
            ip
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        call(
            &app,
            "DELETE",
            &path,
            Some(json!({"expected_revision":0})),
            Some(token),
            host,
            None,
            ip
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        call(&app, "GET", "/api/sessions", None, None, host, None, ip)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    let (status, sessions) = call(
        &app,
        "GET",
        "/api/sessions",
        None,
        Some(token),
        host,
        None,
        ip,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(sessions["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(
        call(
            &app,
            "DELETE",
            &format!("/api/sessions/{id}"),
            None,
            Some(token),
            host,
            None,
            ip
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        call(
            &app,
            "GET",
            "/api/sessions",
            None,
            Some(token),
            host,
            None,
            ip
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    for _ in 0..120 {
        assert_eq!(
            call(
                &app,
                "GET",
                "/health",
                None,
                None,
                host,
                None,
                "127.0.0.2:1111"
            )
            .await
            .0,
            StatusCode::OK
        );
    }
    assert_eq!(
        call(
            &app,
            "GET",
            "/health",
            None,
            None,
            host,
            None,
            "127.0.0.2:1111"
        )
        .await
        .0,
        StatusCode::TOO_MANY_REQUESTS
    );
}

#[tokio::test]
#[ignore = "requires CHAT_TEST_DATABASE_URL pointing to a disposable database"]
async fn session_rotation_dreaming_and_auto_budget_work_end_to_end() {
    struct PricedMock;
    impl chat_server::gateway::Provider for PricedMock {
        fn generate<'a>(
            &'a self,
            _model: &'a chat_core::Model,
            _tree: &'a Conversation,
            _leaf: uuid::Uuid,
            _: u32,
            instructions: Option<&'a str>,
        ) -> chat_server::gateway::ProviderFuture<'a> {
            Box::pin(async move {
                let text = if instructions
                    .is_some_and(|i| i.contains("Dream") || i.contains("L1") || i.contains("facts"))
                {
                    "L1 summary: prefers Rust and dark Zed minimalist UI.".to_owned()
                } else {
                    "priced reply".to_owned()
                };
                Ok(chat_providers::Response {
                    text,
                    refusal: None,
                    incomplete: false,
                    usage: Some(chat_providers::Usage {
                        input_tokens: 100_000,
                        output_tokens: 50_000,
                    }),
                })
            })
        }
        fn generate_with_images<'a>(
            &'a self,
            _: &'a chat_core::Model,
            _: &'a Conversation,
            _: uuid::Uuid,
            _: u32,
            _: Option<&'a str>,
            _: &'a chat_server::gateway::ImageSet,
        ) -> chat_server::gateway::ProviderFuture<'a> {
            Box::pin(async move { Err(chat_providers::Error::InvalidInput) })
        }
        fn generate_stream<'a>(
            &'a self,
            _: &'a chat_core::Model,
            _: &'a Conversation,
            _: uuid::Uuid,
            _: u32,
            _: Option<&'a str>,
            on_delta: &'a mut (dyn FnMut(chat_providers::DeltaKind, &str) + Send),
        ) -> chat_server::gateway::ProviderFuture<'a> {
            Box::pin(async move {
                on_delta(chat_providers::DeltaKind::Text, "streamed");
                Ok(chat_providers::Response {
                    text: "streamed".into(),
                    refusal: None,
                    incomplete: false,
                    usage: Some(chat_providers::Usage {
                        input_tokens: 100_000,
                        output_tokens: 50_000,
                    }),
                })
            })
        }
    }

    let url = std::env::var("CHAT_TEST_DATABASE_URL").expect("disposable database required");
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect(&url)
        .await
        .unwrap();
    let auth = Registration::new(pool.clone(), [13; 32]);
    auth.migrate().await.unwrap();
    let store = Store::new(pool.clone(), auth.clone(), [14; 32]);
    store.migrate().await.unwrap();
    let ledger = chat_budget::Ledger::new(pool.clone());
    ledger.migrate().await.unwrap();
    ledger.set_service_limit(5_000_000).await.unwrap();
    ledger.set_default_user_limit(1_500_000).await.unwrap();

    let catalog =
        chat_core::Catalog::from_toml(include_str!("../../../config/models.example.toml")).unwrap();
    let model = catalog.models["deepseek_flash"].clone();
    let priced = Arc::new(PricedMock);
    let gw_conv =
        chat_server::gateway::Gateway::new(ledger.clone(), model.clone(), priced.clone(), 400_000, 512)
            .unwrap();
    let gw_dream =
        chat_server::gateway::Gateway::new(ledger.clone(), model.clone(), priced.clone(), 400_000, 512)
            .unwrap();
    let gateways = chat_server::gateway::GatewaySet::new(
        [
            ("conversation".to_owned(), gw_conv),
            ("memory_summary".to_owned(), gw_dream),
        ]
        .into_iter()
        .collect(),
    )
    .unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = router(
        AppState::new(auth.clone(), port)
            .with_store(store)
            .with_ledger(ledger)
            .with_catalog(catalog)
            .with_gateways(gateways),
    );
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });

    let client = chat_client::DevelopmentClient::new(port).unwrap();
    let invite = auth.create_invite(600).await.unwrap();
    let pending = client
        .register(&invite, "dream_user", "Another long passphrase 918273!")
        .await
        .unwrap();
    let secret = client.start_totp(&pending).await.unwrap();
    let secret_bytes = data_encoding::BASE32_NOPAD.decode(secret.as_bytes()).unwrap();
    let now: i64 =
        sqlx::query_scalar("SELECT floor(extract(epoch from clock_timestamp()))::bigint")
            .fetch_one(&pool)
            .await
            .unwrap();
    let code = totp_sha512(&secret_bytes, now as u64).unwrap();
    client
        .confirm_totp(&pending, std::str::from_utf8(&code).unwrap())
        .await
        .unwrap();
    sqlx::query("UPDATE auth_users SET last_totp_counter=floor(extract(epoch from clock_timestamp())/30)::bigint-1 WHERE id=$1")
        .bind(pending.user_id)
        .execute(&pool)
        .await
        .unwrap();
    let challenge = client
        .password("dream_user", "Another long passphrase 918273!")
        .await
        .unwrap();
    let now: i64 =
        sqlx::query_scalar("SELECT floor(extract(epoch from clock_timestamp()))::bigint")
            .fetch_one(&pool)
            .await
            .unwrap();
    let code = totp_sha512(&secret_bytes, now as u64).unwrap();
    let session = client
        .totp(&challenge, std::str::from_utf8(&code).unwrap())
        .await
        .unwrap();

    // Default user budget limit is auto-provisioned without manual per-user intervention.
    let budget = client.budget(&session.token).await.unwrap();
    assert_eq!(budget.user.limit_microusd, 1_500_000);
    assert_eq!(budget.user.spent_microusd, 0);
    assert_eq!(budget.user.reserved_microusd, 0);

    // Catalog endpoint returns models and route mapping.
    let cat_json = client.catalog(&session.token).await.unwrap();
    assert!(!cat_json["models"].as_array().unwrap().is_empty());

    // Session rotation mints new token and revokes the previous token immediately.
    let rotated = client.rotate_session(&session.token).await.unwrap();
    assert_ne!(rotated.id, session.id);
    assert_ne!(rotated.token.as_str(), session.token.as_str());
    assert!(client.account_id(&session.token).await.is_err());
    assert_eq!(
        client.account_id(&rotated.token).await.unwrap(),
        pending.user_id
    );

    // Auto-settled non-zero spend on conversation request.
    let quote = client.gateway_model(&rotated.token).await.unwrap();
    let mut conv = Conversation::new("auto settle");
    let leaf = conv
        .append(
            None,
            Role::User,
            vec![Content::Text {
                text: "compute cost".into(),
            }],
            MemoryPolicy {
                read: false,
                write: false,
            },
        )
        .unwrap();
    let generated = client
        .generate(
            &rotated.token,
            uuid::Uuid::new_v4(),
            &conv,
            leaf,
            chat_core::AnswerLanguage::Auto,
            &quote,
        )
        .await
        .unwrap();
    assert!(generated.actual_microusd.unwrap() > 0);
    let after_gen = client.budget(&rotated.token).await.unwrap();
    assert_eq!(after_gen.user.reserved_microusd, 0);
    assert_eq!(
        after_gen.user.spent_microusd,
        generated.actual_microusd.unwrap()
    );

    // Dreaming configuration + manual L2 -> L1 compression trigger.
    let cfg = client.update_dream_config(&rotated.token, true, 3600).await.unwrap();
    assert!(cfg.enabled);
    assert_eq!(cfg.interval_seconds, 3600);
    let loaded_cfg = client.dream_status(&rotated.token).await.unwrap();
    assert!(loaded_cfg.enabled);
    let mut mem = chat_core::memory::MemoryStore::new(pending.user_id);
    mem.set_enabled(true).unwrap();
    mem.user_upsert(
        None,
        chat_core::memory::FactInput {
            category: "preference".into(),
            text: "Prefers Zed minimalist layout in Rust".into(),
            tags: Default::default(),
        },
    )
    .unwrap();
    let mem_rev = client.save_memory(&rotated.token, &mem, None).await.unwrap();
    assert_eq!(mem_rev, 0);
    let outcome = client.trigger_dream(&rotated.token).await.unwrap();
    assert_eq!(outcome.fact_count, 1);
    assert!(outcome.actual_microusd > 0);
    let (_, after_dream_mem) = client.load_memory(&rotated.token, pending.user_id).await.unwrap();
    assert!(
        after_dream_mem
            .user_summary()
            .is_some_and(|summary| !summary.is_empty())
    );

    // Memory & Skills delete endpoints cleanly remove blobs.
    client.delete_memory(&rotated.token, None).await.unwrap();
    assert!(client.load_memory(&rotated.token, pending.user_id).await.is_err());
    server.abort();
    pool.close().await;
}

#[tokio::test]
async fn loopback_listener_serves_health_over_http() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let pool = PgPoolOptions::new()
        .connect_lazy("postgres://test@localhost/test")
        .unwrap();
    let auth = Registration::new(pool, [2; 32]);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = router(AppState::new(auth, address.port()));
    let task = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    let mut socket = tokio::net::TcpStream::connect(address).await.unwrap();
    socket
        .write_all(
            format!("GET /health HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();
    let mut response = Vec::new();
    socket.read_to_end(&mut response).await.unwrap();
    let response = String::from_utf8(response).unwrap();
    assert!(response.starts_with("HTTP/1.1 200 OK"));
    assert!(response.contains("development"));
    task.abort();
}
