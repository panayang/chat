//! In-memory TLS handshake checks; the API is not exposed by these tests.
use chat_server::transport::{KeyExchangePolicy, h3_tls_config, quic_server_config};
use rustls::{
    ClientConfig, ClientConnection, RootCertStore, ServerConfig, ServerConnection,
    crypto::aws_lc_rs,
    pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName},
};
use std::{io::Cursor, sync::Arc};

fn certificate() -> (CertificateDer<'static>, PrivateKeyDer<'static>) {
    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    (
        cert.der().clone(),
        PrivatePkcs8KeyDer::from(signing_key.serialize_der()).into(),
    )
}
fn client(cert: &CertificateDer<'static>, hybrid: bool) -> ClientConfig {
    let mut provider = aws_lc_rs::default_provider();
    provider.kx_groups = if hybrid {
        vec![
            aws_lc_rs::kx_group::X25519MLKEM768,
            aws_lc_rs::kx_group::X25519,
        ]
    } else {
        vec![aws_lc_rs::kx_group::X25519]
    };
    let mut roots = RootCertStore::empty();
    roots.add(cert.clone()).unwrap();
    let mut config = ClientConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"h3".to_vec()];
    config
}
fn handshake(
    server: ServerConfig,
    client: ClientConfig,
    hostname: &'static str,
) -> Result<(ServerConnection, ClientConnection), rustls::Error> {
    let mut server = ServerConnection::new(Arc::new(server)).unwrap();
    let mut client =
        ClientConnection::new(Arc::new(client), ServerName::try_from(hostname).unwrap()).unwrap();
    for _ in 0..20 {
        let mut data = Vec::new();
        while client.wants_write() {
            client.write_tls(&mut data).unwrap();
        }
        if !data.is_empty() {
            server.read_tls(&mut Cursor::new(data)).unwrap();
            server.process_new_packets()?;
        }
        let mut data = Vec::new();
        while server.wants_write() {
            server.write_tls(&mut data).unwrap();
        }
        if !data.is_empty() {
            client.read_tls(&mut Cursor::new(data)).unwrap();
            client.process_new_packets()?;
        }
        if !server.is_handshaking() && !client.is_handshaking() {
            return Ok((server, client));
        }
    }
    panic!("handshake did not finish");
}
#[test]
fn hybrid_is_negotiated_and_classical_fallback_is_explicit() {
    let (cert, key) = certificate();
    let config = h3_tls_config(vec![cert.clone()], key, KeyExchangePolicy::PreferHybrid).unwrap();
    assert_eq!(config.max_early_data_size, 0);
    let (server, client_conn) =
        handshake(config.clone(), client(&cert, true), "localhost").unwrap();
    assert_eq!(
        server.protocol_version(),
        Some(rustls::ProtocolVersion::TLSv1_3)
    );
    assert_eq!(client_conn.alpn_protocol(), Some(b"h3".as_slice()));
    assert_eq!(
        server.negotiated_key_exchange_group().unwrap().name(),
        rustls::NamedGroup::X25519MLKEM768
    );
    let (server, _) = handshake(config, client(&cert, false), "localhost").unwrap();
    assert_eq!(
        server.negotiated_key_exchange_group().unwrap().name(),
        rustls::NamedGroup::X25519
    );
}
#[test]
fn hybrid_required_and_certificate_names_fail_closed() {
    let (cert, key) = certificate();
    let config = h3_tls_config(vec![cert.clone()], key, KeyExchangePolicy::RequireHybrid).unwrap();
    assert!(handshake(config.clone(), client(&cert, false), "localhost").is_err());
    assert!(handshake(config, client(&cert, true), "wrong.example").is_err());
    let (other_cert, _) = certificate();
    let (_, other_key) = certificate();
    assert!(h3_tls_config(vec![other_cert], other_key, KeyExchangePolicy::PreferHybrid).is_err());
}

#[tokio::test]
async fn development_client_uses_http3_and_rejects_untrusted_certificates() {
    use axum::{
        Json, Router,
        http::HeaderMap,
        routing::{get, post},
    };
    use chat_core::conversation::{Content, Conversation, MemoryPolicy, Role};
    use serde_json::json;
    use std::time::Duration;

    tokio::time::timeout(Duration::from_secs(10), async {
        let (cert, key) = certificate();
        let config =
            quic_server_config(vec![cert.clone()], key, KeyExchangePolicy::RequireHybrid).unwrap();
        let endpoint = quinn::Endpoint::server(config, "127.0.0.1:0".parse().unwrap()).unwrap();
        let port = endpoint.local_addr().unwrap().port();
        let quote = uuid::Uuid::new_v4();
        let app = Router::new().route(
            "/api/model",
            get(move |headers: HeaderMap| async move {
                assert_eq!(headers.get("authorization").unwrap(), "Bearer test-token");
                Json(
                    json!({"name":"test model", "model_id":"test-model", "quote_id":quote,
                "reservation_microusd":100, "settlement":"auto"}),
                )
            }),
        ).route("/api/account", get(|| async move {
            let body = format!("{{\"user_id\":\"{}\"}}", uuid::Uuid::new_v4());
            let length = (body.len() + 10).to_string();
            ([("content-length", length)], body)
        })).route("/api/generate/stream", post(|headers: HeaderMap, Json(body): Json<serde_json::Value>| async move {
            let authorization = headers.get("authorization").unwrap();
            assert!(authorization == "Bearer test-token" || authorization == "Bearer truncated-token");
            assert_eq!(headers.get("accept").unwrap(), "text/event-stream");
            let delta = json!({"type":"delta", "kind":"text", "text":"hello"});
            let done = json!({"type":"completed", "request_id":body["request_id"], "settlement":"auto", "actual_microusd":0, "reserved_microusd":100, "text":"hello", "refusal":null, "incomplete":false});
            let body = format!("data: {delta}\n\ndata: {done}\n\n");
            let length = body.len() + if authorization == "Bearer truncated-token" { 10 } else { 0 };
            ([("content-type", "text/event-stream".to_owned()), ("content-length", length.to_string())], body)
        }));
        let server = tokio::spawn(chat_server::h3_loopback::serve(endpoint.clone(), app));
        let client = chat_client::DevelopmentClient::new_h3(port, cert.as_ref()).unwrap();
        let model = client.gateway_model("test-token").await.unwrap();
        assert_eq!(model.model_id, "test-model");
        assert_eq!(model.quote_id, quote);
        // Even valid JSON must be rejected when the declared body was truncated.
        assert!(client.account_id("test-token").await.is_err());
        let mut conversation = Conversation::new("test");
        let leaf = conversation.append(None, Role::User, vec![Content::Text { text: "hello".into() }], MemoryPolicy { read: false, write: false }).unwrap();
        let mut provisional = String::new();
        let result = client.generate_stream_for_usage("test-token", uuid::Uuid::new_v4(), &conversation, leaf, chat_core::AnswerLanguage::Auto, "conversation", &model, None, |_, text| provisional.push_str(text)).await.unwrap();
        assert_eq!(provisional, "hello");
        assert_eq!(result.text, "hello");
        assert!(client.generate_stream_for_usage("truncated-token", uuid::Uuid::new_v4(), &conversation, leaf, chat_core::AnswerLanguage::Auto, "conversation", &model, None, |_, _| {}).await.is_err());
        let (untrusted, _) = certificate();
        let bad = chat_client::DevelopmentClient::new_h3(port, untrusted.as_ref()).unwrap();
        assert!(bad.gateway_model("test-token").await.is_err());
        endpoint.close(0u32.into(), b"test complete");
        server.await.unwrap().unwrap();
    })
    .await
    .expect("HTTP/3 client test timed out");
}

#[tokio::test]
async fn http3_round_trip_on_loopback() {
    use bytes::{Buf, Bytes};
    use std::time::Duration;

    tokio::time::timeout(Duration::from_secs(10), async {
        let (cert, key) = certificate();
        let config =
            quic_server_config(vec![cert.clone()], key, KeyExchangePolicy::RequireHybrid).unwrap();
        let server = quinn::Endpoint::server(config, "127.0.0.1:0".parse().unwrap()).unwrap();
        let address = server.local_addr().unwrap();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
        let server_task = tokio::spawn(async move {
            let connection = server.accept().await.unwrap().await.unwrap();
            let mut h3 = h3::server::Connection::new(h3_quinn::Connection::new(connection))
                .await
                .unwrap();
            let (request, mut stream) = h3
                .accept()
                .await
                .unwrap()
                .unwrap()
                .resolve_request()
                .await
                .unwrap();
            assert_eq!(request.uri().path(), "/health");
            stream
                .send_response(
                    axum::http::Response::builder()
                        .status(200)
                        .body(())
                        .unwrap(),
                )
                .await
                .unwrap();
            stream.send_data(Bytes::from_static(b"ok")).await.unwrap();
            stream.finish().await.unwrap();
            let _ = done_rx.await;
        });
        let crypto =
            quinn::crypto::rustls::QuicClientConfig::try_from(client(&cert, true)).unwrap();
        let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        endpoint.set_default_client_config(quinn::ClientConfig::new(Arc::new(crypto)));
        let connection = endpoint
            .connect(address, "localhost")
            .unwrap()
            .await
            .unwrap();
        let (mut driver, mut sender) = h3::client::new(h3_quinn::Connection::new(connection))
            .await
            .unwrap();
        let driver_task =
            tokio::spawn(async move { std::future::poll_fn(|cx| driver.poll_close(cx)).await });
        let request = axum::http::Request::get("https://localhost/health")
            .body(())
            .unwrap();
        let mut stream = sender.send_request(request).await.unwrap();
        stream.finish().await.unwrap();
        assert_eq!(stream.recv_response().await.unwrap().status(), 200);
        let mut data = stream.recv_data().await.unwrap().unwrap();
        assert_eq!(
            data.copy_to_bytes(data.remaining()),
            Bytes::from_static(b"ok")
        );
        done_tx.send(()).unwrap();
        server_task.await.unwrap();
        driver_task.abort();
    })
    .await
    .expect("HTTP/3 round trip timed out");
}

#[tokio::test]
async fn http3_routes_through_the_development_security_boundary() {
    use std::time::Duration;
    tokio::time::timeout(Duration::from_secs(10), async {
        let (cert, key) = certificate();
        let config =
            quic_server_config(vec![cert.clone()], key, KeyExchangePolicy::RequireHybrid).unwrap();
        let server = quinn::Endpoint::server(config, "127.0.0.1:0".parse().unwrap()).unwrap();
        let address = server.local_addr().unwrap();
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://test:test@127.0.0.1/test")
            .unwrap();
        let app = chat_server::router(chat_server::AppState::new(
            chat_auth::Registration::new(pool, [7; 32]),
            address.port(),
        ));
        let server_task = tokio::spawn(chat_server::h3_loopback::serve(server.clone(), app));
        let crypto =
            quinn::crypto::rustls::QuicClientConfig::try_from(client(&cert, true)).unwrap();
        let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        endpoint.set_default_client_config(quinn::ClientConfig::new(Arc::new(crypto)));
        let connection = endpoint
            .connect(address, "localhost")
            .unwrap()
            .await
            .unwrap();
        let (mut driver, mut sender) = h3::client::new(h3_quinn::Connection::new(connection))
            .await
            .unwrap();
        let driver_task =
            tokio::spawn(async move { std::future::poll_fn(|cx| driver.poll_close(cx)).await });
        let uri = format!("https://localhost:{}/health", address.port());
        let origin = format!("https://localhost:{}", address.port());
        for (request_origin, expected) in [
            ("https://attacker.example", 403),
            (origin.as_str(), 200),
            ("http://localhost", 403),
        ] {
            let request = axum::http::Request::get(&uri)
                .header("origin", request_origin)
                .body(())
                .unwrap();
            let mut stream = sender.send_request(request).await.unwrap();
            stream.finish().await.unwrap();
            let response = stream.recv_response().await.unwrap();
            assert_eq!(response.status(), expected);
            assert_eq!(response.headers().get("cache-control").unwrap(), "no-store");
            while stream.recv_data().await.unwrap().is_some() {}
        }
        server.close(0u32.into(), b"test complete");
        server_task.await.unwrap().unwrap();
        driver_task.abort();
    })
    .await
    .expect("HTTP/3 router test timed out");
}

#[tokio::test]
async fn http3_adapter_rejects_wildcard_binding() {
    let (cert, key) = certificate();
    let config = quic_server_config(vec![cert], key, KeyExchangePolicy::RequireHybrid).unwrap();
    let endpoint = quinn::Endpoint::server(config, "0.0.0.0:0".parse().unwrap()).unwrap();
    let error = chat_server::h3_loopback::serve(endpoint, axum::Router::new())
        .await
        .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
}

#[tokio::test]
async fn http3_adapter_rejects_oversized_auth_bodies_before_dispatch() {
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        time::Duration,
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        let (cert, key) = certificate();
        let config =
            quic_server_config(vec![cert.clone()], key, KeyExchangePolicy::RequireHybrid).unwrap();
        let endpoint = quinn::Endpoint::server(config, "127.0.0.1:0".parse().unwrap()).unwrap();
        let address = endpoint.local_addr().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let app = axum::Router::new().route(
            "/api/register",
            axum::routing::post(move || {
                observed.fetch_add(1, Ordering::SeqCst);
                async { "ok" }
            }),
        );
        let server = tokio::spawn(chat_server::h3_loopback::serve(endpoint.clone(), app));
        let crypto =
            quinn::crypto::rustls::QuicClientConfig::try_from(client(&cert, true)).unwrap();
        let mut local = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        local.set_default_client_config(quinn::ClientConfig::new(Arc::new(crypto)));
        let connection = local.connect(address, "localhost").unwrap().await.unwrap();
        let (mut driver, mut sender) = h3::client::new(h3_quinn::Connection::new(connection))
            .await
            .unwrap();
        let driver =
            tokio::spawn(async move { std::future::poll_fn(|cx| driver.poll_close(cx)).await });
        let uri = format!("https://localhost:{}/api/register", address.port());
        let mut oversized = sender
            .send_request(axum::http::Request::post(&uri).body(()).unwrap())
            .await
            .unwrap();
        oversized
            .send_data(bytes::Bytes::from(vec![b'x'; 4097]))
            .await
            .unwrap();
        oversized.finish().await.unwrap();
        assert!(oversized.recv_response().await.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let mut valid = sender
            .send_request(axum::http::Request::post(&uri).body(()).unwrap())
            .await
            .unwrap();
        valid
            .send_data(bytes::Bytes::from(vec![b'x'; 4096]))
            .await
            .unwrap();
        valid.finish().await.unwrap();
        assert_eq!(valid.recv_response().await.unwrap().status(), 200);
        while valid.recv_data().await.unwrap().is_some() {}
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        endpoint.close(0u32.into(), b"test complete");
        server.await.unwrap().unwrap();
        driver.abort();
    })
    .await
    .expect("HTTP/3 body limit test timed out");
}

#[tokio::test]
async fn http3_delivers_response_chunks_before_stream_finishes() {
    use bytes::{Buf, Bytes};
    use std::{
        sync::{
            Mutex,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    tokio::time::timeout(Duration::from_secs(10), async {
        let (cert, key) = certificate();
        let config =
            quic_server_config(vec![cert.clone()], key, KeyExchangePolicy::RequireHybrid).unwrap();
        let server = quinn::Endpoint::server(config, "127.0.0.1:0".parse().unwrap()).unwrap();
        let address = server.local_addr().unwrap();
        let (sender, receiver) = tokio::sync::mpsc::channel::<Bytes>(2);
        let receiver = Arc::new(Mutex::new(Some(receiver)));
        let (error_sender, error_receiver) =
            tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(2);
        let error_receiver = Arc::new(Mutex::new(Some(error_receiver)));
        let dispatched = Arc::new(AtomicUsize::new(0));
        let dispatched_handler = dispatched.clone();
        let app = axum::Router::new()
            .route(
                "/stream",
                axum::routing::get(move || {
                    let receiver = receiver.lock().unwrap().take().unwrap();
                    async move {
                        let stream =
                            futures_util::stream::unfold(receiver, |mut receiver| async move {
                                receiver
                                    .recv()
                                    .await
                                    .map(|item| (Ok::<_, std::io::Error>(item), receiver))
                            });
                        axum::body::Body::from_stream(stream)
                    }
                }),
            )
            .route(
                "/error",
                axum::routing::get(move || {
                    let receiver = error_receiver.lock().unwrap().take().unwrap();
                    async move {
                        axum::body::Body::from_stream(futures_util::stream::unfold(
                            receiver,
                            |mut receiver| async move {
                                receiver.recv().await.map(|item| (item, receiver))
                            },
                        ))
                    }
                }),
            )
            .route(
                "/receive",
                axum::routing::post(move || {
                    dispatched_handler.fetch_add(1, Ordering::SeqCst);
                    async { "ok" }
                }),
            );
        let server_task = tokio::spawn(chat_server::h3_loopback::serve(server.clone(), app));
        let crypto =
            quinn::crypto::rustls::QuicClientConfig::try_from(client(&cert, true)).unwrap();
        let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        endpoint.set_default_client_config(quinn::ClientConfig::new(Arc::new(crypto)));
        let connection = endpoint
            .connect(address, "localhost")
            .unwrap()
            .await
            .unwrap();
        let (mut driver, mut client) = h3::client::new(h3_quinn::Connection::new(connection))
            .await
            .unwrap();
        let driver_task =
            tokio::spawn(async move { std::future::poll_fn(|cx| driver.poll_close(cx)).await });
        let request =
            axum::http::Request::get(format!("https://localhost:{}/stream", address.port()))
                .body(())
                .unwrap();
        let mut stream = client.send_request(request).await.unwrap();
        stream.finish().await.unwrap();
        assert_eq!(stream.recv_response().await.unwrap().status(), 200);
        sender.send(Bytes::from_static(b"first")).await.unwrap();
        let mut first = tokio::time::timeout(Duration::from_secs(2), stream.recv_data())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(
            first.copy_to_bytes(first.remaining()),
            Bytes::from_static(b"first")
        );
        sender.send(Bytes::from_static(b"second")).await.unwrap();
        drop(sender);
        let mut second = stream.recv_data().await.unwrap().unwrap();
        assert_eq!(
            second.copy_to_bytes(second.remaining()),
            Bytes::from_static(b"second")
        );
        assert!(stream.recv_data().await.unwrap().is_none());

        let request =
            axum::http::Request::get(format!("https://localhost:{}/error", address.port()))
                .body(())
                .unwrap();
        let mut stream = client.send_request(request).await.unwrap();
        stream.finish().await.unwrap();
        assert_eq!(stream.recv_response().await.unwrap().status(), 200);
        error_sender
            .send(Ok(Bytes::from_static(b"partial")))
            .await
            .unwrap();
        assert!(stream.recv_data().await.unwrap().is_some());
        error_sender
            .send(Err(std::io::Error::other("simulated body failure")))
            .await
            .unwrap();
        assert!(
            stream.recv_data().await.is_err(),
            "body failure must reset the stream rather than send a successful EOF"
        );

        let request =
            axum::http::Request::post(format!("https://localhost:{}/receive", address.port()))
                .header("content-length", "5")
                .body(())
                .unwrap();
        let mut stream = client.send_request(request).await.unwrap();
        stream.send_data(Bytes::from_static(b"x")).await.unwrap();
        stream.finish().await.unwrap();
        assert!(stream.recv_response().await.is_err());
        assert_eq!(dispatched.load(Ordering::SeqCst), 0);
        server.close(0u32.into(), b"test complete");
        server_task.await.unwrap().unwrap();
        driver_task.abort();
    })
    .await
    .expect("HTTP/3 streaming test timed out");
}

/// Requires a disposable PostgreSQL instance; exercises the actual binary,
/// certificate files, environment configuration and loopback HTTP/3 route.
#[tokio::test]
#[ignore = "requires CHAT_TEST_DATABASE_URL pointing to a disposable database"]
async fn http3_binary_loads_pem_and_serves_the_router() {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use std::{
        process::{Child, Command, Stdio},
        time::Duration,
    };

    struct ServerProcess {
        child: Child,
        directory: std::path::PathBuf,
    }
    impl Drop for ServerProcess {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
            let _ = std::fs::remove_dir_all(&self.directory);
        }
    }
    let database = std::env::var("CHAT_TEST_DATABASE_URL").expect("disposable database required");
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let port = socket.local_addr().unwrap().port();
    drop(socket);
    let directory =
        std::env::temp_dir().join(format!("chat-h3-test-{}-{port}", std::process::id()));
    std::fs::create_dir(&directory).unwrap();
    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let cert_path = directory.join("cert.pem");
    let key_path = directory.join("key.pem");
    std::fs::write(&cert_path, cert.pem()).unwrap();
    std::fs::write(&key_path, signing_key.serialize_pem()).unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_chat-server"))
        .arg("serve-h3")
        .env("CHAT_DEV_MODE", "1")
        .env("CHAT_DATABASE_URL", database)
        .env("CHAT_TOTP_KEY_BASE64", STANDARD.encode([1; 32]))
        .env("CHAT_DATA_KEY_BASE64", STANDARD.encode([2; 32]))
        .env("CHAT_PORT", port.to_string())
        .env("CHAT_H3_CERT_PEM", cert_path)
        .env("CHAT_H3_KEY_PEM", key_path)
        .env_remove("CHAT_H3_KEY_EXCHANGE")
        .env_remove("CHAT_GATEWAY_ENABLED")
        .env_remove("CHAT_DEV_PASSKEYS")
        .env_remove("CHAT_PASSWORD_BLOCKLIST_PATH")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut process = ServerProcess { child, directory };
    tokio::time::timeout(Duration::from_secs(15), async {
        let crypto =
            quinn::crypto::rustls::QuicClientConfig::try_from(client(cert.der(), true)).unwrap();
        let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        endpoint.set_default_client_config(quinn::ClientConfig::new(Arc::new(crypto)));
        let address = format!("127.0.0.1:{port}").parse().unwrap();
        let connection = loop {
            if let Some(status) = process.child.try_wait().unwrap() {
                panic!("server exited unexpectedly: {status}")
            }
            let connecting = endpoint.connect(address, "localhost").unwrap();
            if let Ok(Ok(connection)) =
                tokio::time::timeout(Duration::from_millis(300), connecting).await
            {
                break connection;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        let (mut driver, mut sender) = h3::client::new(h3_quinn::Connection::new(connection))
            .await
            .unwrap();
        let driver_task =
            tokio::spawn(async move { std::future::poll_fn(|cx| driver.poll_close(cx)).await });
        let request = axum::http::Request::get(format!("https://localhost:{port}/health"))
            .header("origin", format!("https://localhost:{port}"))
            .body(())
            .unwrap();
        let mut stream = sender.send_request(request).await.unwrap();
        stream.finish().await.unwrap();
        let response = stream.recv_response().await.unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers().get("cache-control").unwrap(), "no-store");
        while stream.recv_data().await.unwrap().is_some() {}
        driver_task.abort();
    })
    .await
    .expect("HTTP/3 binary did not become ready");
}

#[tokio::test]
#[ignore = "requires CHAT_TEST_DATABASE_URL pointing to a disposable database"]
async fn server_refuses_invalid_offline_password_list_at_startup() {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    let database = std::env::var("CHAT_TEST_DATABASE_URL").expect("disposable database required");
    let dir = tempfile::tempdir().unwrap();
    let invalid = dir.path().join("invalid-list");
    std::fs::write(&invalid, "invalid hash\n").unwrap();
    let output = tokio::task::spawn_blocking(move || {
        std::process::Command::new(env!("CARGO_BIN_EXE_chat-server"))
            .arg("serve-h3")
            .env("CHAT_DEV_MODE", "1")
            .env("CHAT_DATABASE_URL", database)
            .env("CHAT_TOTP_KEY_BASE64", STANDARD.encode([1; 32]))
            .env("CHAT_DATA_KEY_BASE64", STANDARD.encode([2; 32]))
            .env("CHAT_PASSWORD_BLOCKLIST_PATH", invalid)
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("invalid password blocklist"));
}

#[tokio::test]
#[ignore = "requires CHAT_TEST_DATABASE_URL pointing to a disposable database"]
async fn http3_client_auth_sync_stream_and_revoke() {
    use chat_core::conversation::{Content, Conversation, MemoryPolicy, Role};
    use chat_server::gateway::{Provider, ProviderFuture};
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        time::Duration,
    };

    struct Mock(AtomicUsize);
    impl Provider for Mock {
        fn generate<'a>(
            &'a self,
            _: &'a chat_core::Model,
            _: &'a Conversation,
            _: uuid::Uuid,
            _: u32,
            _: Option<&'a str>,
        ) -> ProviderFuture<'a> {
            Box::pin(async { Err(chat_providers::Error::UnsupportedOutput) })
        }
        fn generate_stream<'a>(
            &'a self,
            _: &'a chat_core::Model,
            _: &'a Conversation,
            _: uuid::Uuid,
            _: u32,
            _: Option<&'a str>,
            on_delta: &'a mut (dyn FnMut(chat_providers::DeltaKind, &str) + Send),
        ) -> ProviderFuture<'a> {
            Box::pin(async move {
                self.0.fetch_add(1, Ordering::SeqCst);
                on_delta(chat_providers::DeltaKind::Text, "provisional");
                Ok(chat_providers::Response {
                    text: "final answer".into(),
                    refusal: None,
                    incomplete: false,
                    usage: None,
                })
            })
        }
    }
    tokio::time::timeout(Duration::from_secs(40), async {
        let url = std::env::var("CHAT_TEST_DATABASE_URL").expect("disposable database required");
        let pool = sqlx::postgres::PgPoolOptions::new().max_connections(12).connect(&url).await.unwrap();
        let auth = chat_auth::Registration::new(pool.clone(), [71; 32]);
        auth.migrate().await.unwrap();
        let store = chat_store::Store::new(pool.clone(), auth.clone(), [72; 32]);
        store.migrate().await.unwrap();
        let ledger = chat_budget::Ledger::new(pool.clone());
        ledger.migrate().await.unwrap();
        ledger.set_service_limit(2_000_000).await.unwrap();
        let model = chat_core::Catalog::from_toml(include_str!("../../../config/models.example.toml")).unwrap().models.remove("openai_astra").unwrap();
        let provider = Arc::new(Mock(AtomicUsize::new(0)));
        let gateway = chat_server::gateway::Gateway::new(ledger.clone(), model, provider.clone(), 200_000, 100).unwrap();
        let (cert, key) = certificate();
        let config = quic_server_config(vec![cert.clone()], key, KeyExchangePolicy::RequireHybrid).unwrap();
        let endpoint = quinn::Endpoint::server(config, "127.0.0.1:0".parse().unwrap()).unwrap();
        let port = endpoint.local_addr().unwrap().port();
        let app = chat_server::router(chat_server::AppState::new(auth.clone(), port).with_store(store).with_ledger(ledger.clone()).with_gateway(gateway));
        let server = tokio::spawn(chat_server::h3_loopback::serve(endpoint.clone(), app));
        let client = chat_client::DevelopmentClient::new_h3(port, cert.as_ref()).unwrap();
        let invite = auth.create_invite(600).await.unwrap();
        let pending = client.register(&invite, "h3_integration", "A unique long passphrase for H3 879!").await.unwrap();
        ledger.set_user_limit(pending.user_id, 750_000).await.unwrap();
        let secret = client.start_totp(&pending).await.unwrap();
        let secret = data_encoding::BASE32_NOPAD.decode(secret.as_bytes()).unwrap();
        let now: i64 = sqlx::query_scalar("SELECT floor(extract(epoch from clock_timestamp()))::bigint").fetch_one(&pool).await.unwrap();
        let code = chat_auth::totp_sha512(&secret, now as u64).unwrap();
        client.confirm_totp(&pending, std::str::from_utf8(&code).unwrap()).await.unwrap();
        let challenge = client.password("h3_integration", "A unique long passphrase for H3 879!").await.unwrap();
        // Avoid waiting 30 seconds; this test-only update permits the current TOTP counter again.
        sqlx::query("UPDATE auth_users SET last_totp_counter=floor(extract(epoch from clock_timestamp())/30)::bigint-1 WHERE id=$1").bind(pending.user_id).execute(&pool).await.unwrap();
        let now: i64 = sqlx::query_scalar("SELECT floor(extract(epoch from clock_timestamp()))::bigint").fetch_one(&pool).await.unwrap();
        let code = chat_auth::totp_sha512(&secret, now as u64).unwrap();
        let session = client.totp(&challenge, std::str::from_utf8(&code).unwrap()).await.unwrap();
        assert_eq!(client.account_id(&session.token).await.unwrap(), pending.user_id);
        let mut tree = Conversation::new("HTTP/3 integration");
        let leaf = tree.append(None, Role::User, vec![Content::Text { text: "question".into() }], MemoryPolicy { read: false, write: false }).unwrap();
        let revision = client.save(&session.token, &tree, None).await.unwrap();
        assert_eq!(client.load(&session.token, tree.id).await.unwrap(), (tree.clone(), revision));
        let quote = client.gateway_model(&session.token).await.unwrap();
        let mut provisional = String::new();
        let result = client.generate_stream_for_usage(&session.token, uuid::Uuid::new_v4(), &tree, leaf, chat_core::AnswerLanguage::Auto, "conversation", &quote, None, |_, text| provisional.push_str(text)).await.unwrap();
        assert_eq!(provisional, "provisional");
        assert_eq!(result.text, "final answer");
        assert_eq!(provider.0.load(Ordering::SeqCst), 1);
        assert_eq!(result.actual_microusd, Some(0));
        assert_eq!(client.budget(&session.token).await.unwrap().user.reserved_microusd, 0);
        // Verify HTTP/3 accepts >4 KiB payloads for /api/memory and /api/skills cleanly.
        let mut memory = chat_core::memory::MemoryStore::new(pending.user_id);
        memory.set_enabled(true).unwrap();
        let big_fact = "y".repeat(6000);
        memory
            .user_upsert(
                None,
                chat_core::memory::FactInput {
                    category: "preference".into(),
                    text: big_fact,
                    tags: Default::default(),
                },
            )
            .unwrap();
        let mem_rev = client.save_memory(&session.token, &memory, None).await.unwrap();
        let (loaded_rev, loaded_mem) = client.load_memory(&session.token, pending.user_id).await.unwrap();
        assert_eq!(loaded_rev, mem_rev);
        assert!(loaded_mem.to_json().unwrap().len() > 6000);
        let mut skills = chat_core::skills::SkillLibrary::default();
        skills.upsert("large".into(), "s".repeat(6000)).unwrap();
        let sk_rev = client
            .save_skills(&session.token, &skills.to_toml().unwrap(), None)
            .await
            .unwrap();
        let (loaded_sk_rev, _) = client.load_skills(&session.token).await.unwrap();
        assert_eq!(loaded_sk_rev, sk_rev);
        client.delete_memory(&session.token, Some(mem_rev)).await.unwrap();
        client.delete_skills(&session.token, Some(sk_rev)).await.unwrap();
        assert!(!client.security_events(&session.token, None).await.unwrap().items.is_empty());
        client.revoke_session(&session.token, session.id).await.unwrap();
        assert!(client.account_id(&session.token).await.is_err());
        endpoint.close(0u32.into(), b"test complete");
        server.await.unwrap().unwrap();
        pool.close().await;
    }).await.expect("HTTP/3 integration timed out");
}

#[test]
fn network_certificate_requires_the_fixed_service_name() {
    let (other, _) = certificate();
    assert!(chat_server::transport::validate_network_certificate(&[]).is_err());
    assert!(chat_server::transport::validate_network_certificate(&[other]).is_err());
    let rcgen::CertifiedKey { cert, .. } =
        rcgen::generate_simple_self_signed(vec!["chat.apich.org".into()]).unwrap();
    assert!(chat_server::transport::validate_network_certificate(&[cert.der().clone()]).is_ok());
}

#[tokio::test]
async fn network_http3_checks_fixed_origin_after_quic_handshake() {
    use std::time::Duration;
    tokio::time::timeout(Duration::from_secs(10), async {
        let rcgen::CertifiedKey { cert, signing_key } =
            rcgen::generate_simple_self_signed(vec!["chat.apich.org".into()]).unwrap();
        let cert = cert.der().clone();
        let key = PrivatePkcs8KeyDer::from(signing_key.serialize_der()).into();
        let config =
            quic_server_config(vec![cert.clone()], key, KeyExchangePolicy::RequireHybrid).unwrap();
        let endpoint = quinn::Endpoint::server(config, "127.0.0.1:0".parse().unwrap()).unwrap();
        let address = endpoint.local_addr().unwrap();
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://test:test@127.0.0.1/test")
            .unwrap();
        let app = chat_server::router(
            chat_server::AppState::new(chat_auth::Registration::new(pool, [7; 32]), 443)
                .with_public_https_boundary(),
        );
        let server = tokio::spawn(chat_server::h3_loopback::serve_network(
            endpoint.clone(),
            app,
        ));
        let crypto =
            quinn::crypto::rustls::QuicClientConfig::try_from(client(&cert, true)).unwrap();
        let mut local = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        local.set_default_client_config(quinn::ClientConfig::new(Arc::new(crypto)));
        let connection = local
            .connect(address, "chat.apich.org")
            .unwrap()
            .await
            .unwrap();
        let (mut driver, mut sender) = h3::client::new(h3_quinn::Connection::new(connection))
            .await
            .unwrap();
        let driver =
            tokio::spawn(async move { std::future::poll_fn(|cx| driver.poll_close(cx)).await });
        for (uri, origin, status) in [
            (
                "https://chat.apich.org/health",
                "https://chat.apich.org",
                200,
            ),
            (
                "https://chat.apich.org:443/health",
                "https://chat.apich.org",
                200,
            ),
            (
                "https://chat.apich.org/health",
                "http://chat.apich.org",
                403,
            ),
            (
                "https://attacker.example/health",
                "https://attacker.example",
                403,
            ),
        ] {
            let request = axum::http::Request::get(uri)
                .header("origin", origin)
                .body(())
                .unwrap();
            let mut stream = sender.send_request(request).await.unwrap();
            stream.finish().await.unwrap();
            assert_eq!(stream.recv_response().await.unwrap().status(), status);
            while stream.recv_data().await.unwrap().is_some() {}
        }
        endpoint.close(0u32.into(), b"test complete");
        server.await.unwrap().unwrap();
        driver.abort();
    })
    .await
    .expect("network HTTP/3 test timed out");
}

#[tokio::test]
async fn tcp_tls_bootstraps_static_web_and_preserves_api_boundaries() {
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    tokio::time::timeout(Duration::from_secs(10), async {
        let rcgen::CertifiedKey { cert, signing_key } =
            rcgen::generate_simple_self_signed(vec!["chat.apich.org".into()]).unwrap();
        let cert = cert.der().clone();
        let key = PrivatePkcs8KeyDer::from(signing_key.serialize_der()).into();
        let tls = chat_server::transport::tcp_tls_config(vec![cert.clone()], key, KeyExchangePolicy::RequireHybrid).unwrap();
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("index.html"), "<html>test web<script type=\"module\">console.log(1)</script></html>").unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let pool = sqlx::postgres::PgPoolOptions::new().connect_lazy("postgres://test:test@127.0.0.1/test").unwrap();
        let app = chat_server::router(chat_server::AppState::new(chat_auth::Registration::new(pool,[7;32]),443)
            .with_public_https_boundary().with_static_dir(temp.path().into()).unwrap());
        let server = tokio::spawn(chat_server::https::serve(listener, tls, app));
        let mut config = client(&cert,true); config.alpn_protocols = vec![b"http/1.1".to_vec()];
        let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
        for (request, status, expected) in [
            ("GET / HTTP/1.1\r\nHost: chat.apich.org\r\nOrigin: https://chat.apich.org\r\nConnection: close\r\n\r\n", "200 OK", "test web"),
            ("GET /health HTTP/1.1\r\nHost: chat.apich.org\r\nOrigin: https://attacker.example\r\nConnection: close\r\n\r\n", "403 Forbidden", ""),
            ("GET /health HTTP/1.1\r\nHost: attacker.example\r\nConnection: close\r\n\r\n", "403 Forbidden", ""),
        ] {
            let socket = tokio::net::TcpStream::connect(address).await.unwrap();
            let mut stream = connector.connect(ServerName::try_from("chat.apich.org").unwrap(), socket).await.unwrap();
            stream.write_all(request.as_bytes()).await.unwrap();
            let mut body = Vec::new(); stream.read_to_end(&mut body).await.unwrap();
            let response = String::from_utf8(body).unwrap();
            assert!(response.contains(status), "{response}"); assert!(response.contains(expected));
            assert!(response.to_ascii_lowercase().contains("alt-svc: h3=\":443\""));
            if status == "200 OK" { assert!(response.contains("'wasm-unsafe-eval'")); }
        }
        server.abort();
    }).await.expect("TCP TLS test timed out");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Chrome and a current crates/chat-web/dist built by trunk"]
async fn chrome_loads_leptos_app_from_the_tls_bootstrap() {
    let dist = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../chat-web/dist");
    assert!(dist.join("index.html").is_file(), "build Web dist first");
    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(vec!["chat.apich.org".into()]).unwrap();
    let cert = cert.der().clone();
    let key = PrivatePkcs8KeyDer::from(signing_key.serialize_der()).into();
    let tls =
        chat_server::transport::tcp_tls_config(vec![cert], key, KeyExchangePolicy::RequireHybrid)
            .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://test:test@127.0.0.1/test")
        .unwrap();
    let app = chat_server::router(
        chat_server::AppState::new(chat_auth::Registration::new(pool, [7; 32]), 443)
            .with_public_https_boundary()
            .with_static_dir(dist)
            .unwrap(),
    );
    let server = tokio::spawn(chat_server::https::serve(listener, tls, app));
    let chrome_dir = tempfile::tempdir().unwrap();
    let status = std::process::Command::new("/usr/bin/google-chrome")
        .args([
            "--headless=new",
            "--no-sandbox",
            "--disable-gpu",
            "--disable-background-networking",
            "--no-proxy-server",
            "--ignore-certificate-errors",
            "--virtual-time-budget=15000",
            "--dump-dom",
        ])
        .arg(format!(
            "--host-resolver-rules=MAP chat.apich.org:443 127.0.0.1:{}, MAP * ~NOTFOUND",
            address.port()
        ))
        .arg(format!("--user-data-dir={}", chrome_dir.path().display()))
        .arg("https://chat.apich.org/")
        .output()
        .unwrap();
    server.abort();
    assert!(status.status.success());
    let dom = String::from_utf8_lossy(&status.stdout);
    assert!(
        dom.contains("aria-label=\"Message\""),
        "application did not mount: {}",
        dom.chars().take(1000).collect::<String>()
    );
}

#[tokio::test]
#[ignore = "requires CHAT_TEST_DATABASE_URL pointing to a disposable database"]
async fn h3_piv_mtls_and_session_rotation_work_end_to_end() {
    use chat_server::transport::quic_server_config_with_piv;
    use rcgen::{BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair, KeyUsagePurpose};
    use std::time::Duration;

    tokio::time::timeout(Duration::from_secs(40), async {
        let url = std::env::var("CHAT_TEST_DATABASE_URL").expect("disposable database required");
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(12)
            .connect(&url)
            .await
            .unwrap();
        let auth = chat_auth::Registration::new(pool.clone(), [81; 32]);
        auth.migrate().await.unwrap();
        let store = chat_store::Store::new(pool.clone(), auth.clone(), [82; 32]);
        store.migrate().await.unwrap();
        let ledger = chat_budget::Ledger::new(pool.clone());
        ledger.migrate().await.unwrap();

        let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        ca_params.distinguished_name.push(DnType::CommonName, "Test PIV CA");
        let ca_kp = KeyPair::generate().unwrap();
        let ca_cert = ca_params.self_signed(&ca_kp).unwrap();
        let issuer = Issuer::from_params(&ca_params, &ca_kp);

        let mut leaf_params = CertificateParams::new(Vec::<String>::new()).unwrap();
        leaf_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
        leaf_params.distinguished_name.push(DnType::CommonName, "alice.piv@apich.org");
        let leaf_kp = KeyPair::generate().unwrap();
        let leaf_cert = leaf_params.signed_by(&leaf_kp, &issuer).unwrap();

        let (srv_cert, srv_key) = certificate();
        let config = quic_server_config_with_piv(
            vec![srv_cert.clone()],
            srv_key,
            KeyExchangePolicy::RequireHybrid,
            vec![ca_cert.der().clone()],
        )
        .unwrap();
        let endpoint = quinn::Endpoint::server(config, "127.0.0.1:0".parse().unwrap()).unwrap();
        let port = endpoint.local_addr().unwrap().port();
        let app = chat_server::router(
            chat_server::AppState::new(auth.clone(), port)
                .with_store(store)
                .with_ledger(ledger),
        );
        let server = tokio::spawn(chat_server::h3_loopback::serve(endpoint.clone(), app));

        let client = chat_client::DevelopmentClient::new_h3(port, srv_cert.as_ref())
            .unwrap()
            .with_piv_identity(
                vec![leaf_cert.der().to_vec(), ca_cert.der().to_vec()],
                &leaf_kp.serialize_der(),
            )
            .unwrap();
        let invite = auth.create_invite(600).await.unwrap();
        let pending = client
            .register(&invite, "piv_h3_user", "Very long PIV test passphrase 102938!")
            .await
            .unwrap();
        let secret = client.start_totp(&pending).await.unwrap();
        let secret_bytes = data_encoding::BASE32_NOPAD.decode(secret.as_bytes()).unwrap();
        let now: i64 =
            sqlx::query_scalar("SELECT floor(extract(epoch from clock_timestamp()))::bigint")
                .fetch_one(&pool)
                .await
                .unwrap();
        let code = chat_auth::totp_sha512(&secret_bytes, now as u64).unwrap();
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
            .password("piv_h3_user", "Very long PIV test passphrase 102938!")
            .await
            .unwrap();
        let now: i64 =
            sqlx::query_scalar("SELECT floor(extract(epoch from clock_timestamp()))::bigint")
                .fetch_one(&pool)
                .await
                .unwrap();
        let code = chat_auth::totp_sha512(&secret_bytes, now as u64).unwrap();
        let session = client
            .totp(&challenge, std::str::from_utf8(&code).unwrap())
            .await
            .unwrap();

        sqlx::query("UPDATE auth_users SET last_totp_counter=floor(extract(epoch from clock_timestamp())/30)::bigint-1 WHERE id=$1")
            .bind(pending.user_id)
            .execute(&pool)
            .await
            .unwrap();
        let now: i64 =
            sqlx::query_scalar("SELECT floor(extract(epoch from clock_timestamp()))::bigint")
                .fetch_one(&pool)
                .await
                .unwrap();
        let step_up = chat_auth::totp_sha512(&secret_bytes, now as u64).unwrap();
        let piv_id = client
            .enroll_piv(
                &session.token,
                "YubiKey H3 PIV",
                None,
                None,
                Some(std::str::from_utf8(&step_up).unwrap()),
            )
            .await
            .unwrap();
        let list = client.list_piv(&session.token).await.unwrap();
        assert_eq!(list["credentials"].as_array().unwrap().len(), 1);
        assert_eq!(
            list["credentials"][0]["subject_cn"],
            "alice.piv@apich.org"
        );

        let piv_session = client
            .login_piv(Some("piv_h3_user"), Some("Hardware PIV Token"))
            .await
            .unwrap();
        assert_eq!(
            client.account_id(&piv_session.token).await.unwrap(),
            pending.user_id
        );
        let events = client.security_events(&piv_session.token, None).await.unwrap();
        assert!(events
            .items
            .iter()
            .any(|ev| ev.kind == chat_client::SecurityEventKind::PivAdded));

        client.revoke_piv(&piv_session.token, piv_id).await.unwrap();
        assert!(
            client
                .login_piv(Some("piv_h3_user"), Some("Revoked Token"))
                .await
                .is_err()
        );

        endpoint.close(0u32.into(), b"piv test complete");
        server.await.unwrap().unwrap();
        pool.close().await;
    })
    .await
    .expect("H3 PIV integration test timed out");
}
