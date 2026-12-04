//! Loopback boundary checks require no database connection.
use axum::{
    body::Body,
    extract::ConnectInfo,
    http::{Request, StatusCode},
};
use chat_auth::Registration;
use chat_server::{AppState, router};
use sqlx::postgres::PgPoolOptions;
use std::net::SocketAddr;
use tower::ServiceExt;

fn app() -> axum::Router {
    let pool = PgPoolOptions::new()
        .connect_lazy("postgres://test:test@127.0.0.1/test")
        .unwrap();
    router(AppState::new(Registration::new(pool, [7; 32]), 3001))
}
fn request(hosts: &[&str], origins: &[&str]) -> Request<Body> {
    let mut builder = Request::builder().uri("/health");
    for value in hosts {
        builder = builder.header("host", *value);
    }
    for value in origins {
        builder = builder.header("origin", *value);
    }
    let mut request = builder.body(Body::empty()).unwrap();
    request.extensions_mut().insert(ConnectInfo(
        "127.0.0.1:12345".parse::<SocketAddr>().unwrap(),
    ));
    request
}
#[tokio::test]
async fn rejected_origins_do_not_consume_legitimate_quota() {
    let app = app();
    for _ in 0..50 {
        let response = app
            .clone()
            .oneshot(request(&["localhost:3001"], &["https://attacker.example"]))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(response.headers().get("cache-control").unwrap(), "no-store");
    }
    for _ in 0..120 {
        let response = app
            .clone()
            .oneshot(request(&["localhost:3001"], &["http://localhost:3001"]))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }
    assert_eq!(
        app.oneshot(request(&["localhost:3001"], &[]))
            .await
            .unwrap()
            .status(),
        StatusCode::TOO_MANY_REQUESTS
    );
}
#[tokio::test]
async fn ambiguous_host_and_origin_headers_are_rejected_without_using_quota() {
    let app = app();
    for _ in 0..35 {
        let duplicate_origin = request(
            &["localhost:3001"],
            &["http://localhost:3001", "https://attacker.example"],
        );
        assert_eq!(
            app.clone()
                .oneshot(duplicate_origin)
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        let duplicate_host = request(&["localhost:3001", "attacker.example"], &[]);
        assert_eq!(
            app.clone().oneshot(duplicate_host).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
    }
    assert_eq!(
        app.oneshot(request(&["localhost:3001"], &[]))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
}

#[tokio::test]
async fn authentication_has_a_separate_bounded_quota_and_ignores_forwarded_ip() {
    let app = app();
    for n in 0..13 {
        let mut req = Request::builder()
            .method("POST")
            .uri("/api/login/password")
            .header("host", "localhost:3001")
            .header("x-forwarded-for", format!("203.0.113.{}", n + 1))
            .body(Body::empty())
            .unwrap();
        req.extensions_mut().insert(ConnectInfo(
            "127.0.0.1:12345".parse::<SocketAddr>().unwrap(),
        ));
        let status = app.clone().oneshot(req).await.unwrap().status();
        if n < 12 {
            assert_ne!(status, StatusCode::TOO_MANY_REQUESTS);
        } else {
            assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        }
    }
    // Exhausting only the authentication bucket must not consume extra
    // general quota, so normal requests remain available.
    assert_eq!(
        app.oneshot(request(&["localhost:3001"], &[]))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
}

#[tokio::test]
async fn simultaneous_authentication_attempts_cannot_exceed_quota() {
    let app = app();
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..24 {
        let app = app.clone();
        tasks.spawn(async move {
            let mut req = Request::builder()
                .method("POST")
                .uri("/api/login/totp")
                .header("host", "localhost:3001")
                .body(Body::empty())
                .unwrap();
            req.extensions_mut().insert(ConnectInfo(
                "127.0.0.1:12345".parse::<SocketAddr>().unwrap(),
            ));
            app.oneshot(req).await.unwrap().status()
        });
    }
    let mut rejected = 0;
    while let Some(result) = tasks.join_next().await {
        if result.unwrap() == StatusCode::TOO_MANY_REQUESTS {
            rejected += 1;
        }
    }
    assert_eq!(rejected, 12);
}

#[tokio::test]
async fn credential_management_has_a_separate_bounded_quota() {
    let app = app();
    let send = |method: &'static str, path: &'static str| {
        let app = app.clone();
        async move {
            let mut request = Request::builder()
                .method(method)
                .uri(path)
                .header("host", "localhost:3001")
                .body(Body::empty())
                .unwrap();
            request.extensions_mut().insert(ConnectInfo(
                "127.0.0.1:12345".parse::<SocketAddr>().unwrap(),
            ));
            app.oneshot(request).await.unwrap().status()
        }
    };
    for _ in 0..12 {
        assert_ne!(
            send("POST", "/api/login/totp").await,
            StatusCode::TOO_MANY_REQUESTS
        );
    }
    assert_eq!(
        send("POST", "/api/login/totp").await,
        StatusCode::TOO_MANY_REQUESTS
    );
    for _ in 0..12 {
        assert_ne!(
            send("POST", "/api/passkeys/register/start").await,
            StatusCode::TOO_MANY_REQUESTS
        );
    }
    assert_eq!(
        send("POST", "/api/passkeys/register/start").await,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        send(
            "DELETE",
            "/api/passkeys/00000000-0000-0000-0000-000000000001"
        )
        .await,
        StatusCode::TOO_MANY_REQUESTS
    );
    for _ in 0..96 {
        assert_eq!(send("GET", "/health").await, StatusCode::OK);
    }
    assert_eq!(send("GET", "/health").await, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn network_boundary_never_accepts_plaintext_or_forwarded_transport() {
    let pool = PgPoolOptions::new()
        .connect_lazy("postgres://test:test@127.0.0.1/test")
        .unwrap();
    let app =
        router(AppState::new(Registration::new(pool, [7; 32]), 443).with_public_https_boundary());
    for (host, origin) in [
        ("chat.apich.org", "https://chat.apich.org"),
        ("localhost:443", "http://localhost:443"),
    ] {
        let mut req = Request::builder()
            .uri("/health")
            .header("host", host)
            .header("origin", origin)
            .header("x-forwarded-proto", "https")
            .body(Body::empty())
            .unwrap();
        req.extensions_mut().insert(ConnectInfo(
            "198.51.100.10:12345".parse::<SocketAddr>().unwrap(),
        ));
        assert_eq!(
            app.clone().oneshot(req).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
    }
}
