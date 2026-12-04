//! HTTP/3 (with QUIC connection pooling) and TLS 1.3 TCP fallback transport
//! with explicit CA or WebPKI roots, optional PIV mTLS client auth, and hybrid PQC.
use bytes::{Buf, Bytes};
use http::{HeaderMap, HeaderValue, Method, Request, StatusCode, header};
use http_body_util::{BodyExt as _, Full};
use hyper_util::rt::TokioIo;
use rustls::{
    RootCertStore,
    crypto::aws_lc_rs,
    pki_types::{CertificateDer, PrivateKeyDer, ServerName},
};
use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};
use tokio::sync::Mutex;

#[derive(Clone)]
pub(crate) struct H3Client {
    port: u16,
    roots: RootCertStore,
    client_auth: Option<(Vec<CertificateDer<'static>>, Vec<u8>)>,
    quic_config: quinn::ClientConfig,
    tcp_tls_config: Arc<rustls::ClientConfig>,
    remote: bool,
    pool: Arc<Mutex<Option<PooledH3>>>,
    #[cfg(test)]
    test_address: Option<SocketAddr>,
}

struct PooledH3 {
    connection: quinn::Connection,
    sender: h3::client::SendRequest<h3_quinn::OpenStreams, Bytes>,
    guard: Arc<ConnectionGuard>,
}

fn build_tls_config(
    roots: RootCertStore,
    client_auth: Option<&(Vec<CertificateDer<'static>>, Vec<u8>)>,
    alpn: &[&[u8]],
) -> Result<rustls::ClientConfig, &'static str> {
    let mut provider = aws_lc_rs::default_provider();
    provider.kx_groups = vec![aws_lc_rs::kx_group::X25519MLKEM768];
    let builder = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|_| "invalid TLS configuration")?
        .with_root_certificates(roots);
    let mut tls = if let Some((chain, key_der)) = client_auth {
        let key = PrivateKeyDer::try_from(key_der.clone())
            .map_err(|_| "invalid client private key")?;
        builder
            .with_client_auth_cert(chain.clone(), key)
            .map_err(|_| "invalid client certificate")?
    } else {
        builder.with_no_client_auth()
    };
    tls.alpn_protocols = alpn.iter().map(|proto| proto.to_vec()).collect();
    tls.enable_early_data = false;
    Ok(tls)
}

fn build_configs(
    roots: &RootCertStore,
    client_auth: Option<&(Vec<CertificateDer<'static>>, Vec<u8>)>,
) -> Result<(quinn::ClientConfig, Arc<rustls::ClientConfig>), &'static str> {
    let h3_tls = build_tls_config(roots.clone(), client_auth, &[b"h3"])?;
    let crypto = quinn::crypto::rustls::QuicClientConfig::try_from(h3_tls)
        .map_err(|_| "invalid QUIC configuration")?;
    let tcp_tls = Arc::new(build_tls_config(
        roots.clone(),
        client_auth,
        &[b"http/1.1"],
    )?);
    Ok((quinn::ClientConfig::new(Arc::new(crypto)), tcp_tls))
}

fn route_timeout(path: &str, sse: bool) -> Duration {
    if path == "/api/audio/transcriptions" {
        Duration::from_secs(750)
    } else if sse || path == "/api/generate/stream" {
        Duration::from_secs(600)
    } else if matches!(
        path,
        "/api/generate" | "/api/generate/images" | "/api/memory/dream"
    ) || path.starts_with("/api/tools/")
    {
        Duration::from_secs(130)
    } else {
        Duration::from_secs(30)
    }
}

impl H3Client {
    pub(crate) fn new(port: u16, root_der: &[u8]) -> Result<Self, &'static str> {
        if port == 0 || root_der.is_empty() || root_der.len() > 64 * 1024 {
            return Err("invalid HTTP/3 configuration");
        }
        let mut roots = RootCertStore::empty();
        roots
            .add(CertificateDer::from(root_der.to_vec()))
            .map_err(|_| "invalid trusted certificate")?;
        let (quic_config, tcp_tls_config) = build_configs(&roots, None)?;
        Ok(Self {
            port,
            roots,
            client_auth: None,
            quic_config,
            tcp_tls_config,
            remote: false,
            pool: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            test_address: None,
        })
    }

    pub(crate) fn remote(root_der: &[u8]) -> Result<Self, &'static str> {
        let mut client = Self::new(443, root_der)?;
        client.remote = true;
        Ok(client)
    }

    /// Build a remote client for `chat.apich.org:443` using Mozilla WebPKI root CAs,
    /// TLS 1.3, hybrid PQC (`X25519MLKEM768`), QUIC pooling, and TCP TLS 1.3 fallback.
    pub(crate) fn remote_system_roots() -> Result<Self, &'static str> {
        let mut roots = RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let (quic_config, tcp_tls_config) = build_configs(&roots, None)?;
        Ok(Self {
            port: 443,
            roots,
            client_auth: None,
            quic_config,
            tcp_tls_config,
            remote: true,
            pool: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            test_address: None,
        })
    }

    /// Attach a DER client certificate chain and PKCS#8 private key for PIV mTLS auth.
    pub(crate) fn with_client_auth_cert(
        mut self,
        cert_chain_der: Vec<Vec<u8>>,
        private_key_der: &[u8],
    ) -> Result<Self, &'static str> {
        if cert_chain_der.is_empty()
            || cert_chain_der.len() > 8
            || cert_chain_der
                .iter()
                .any(|cert| cert.is_empty() || cert.len() > 64 * 1024)
            || private_key_der.is_empty()
            || private_key_der.len() > 64 * 1024
        {
            return Err("invalid client certificate configuration");
        }
        let chain: Vec<CertificateDer<'static>> = cert_chain_der
            .into_iter()
            .map(CertificateDer::from)
            .collect();
        let auth = (chain, private_key_der.to_vec());
        let (quic_config, tcp_tls_config) = build_configs(&self.roots, Some(&auth))?;
        self.client_auth = Some(auth);
        self.quic_config = quic_config;
        self.tcp_tls_config = tcp_tls_config;
        self.pool = Arc::new(Mutex::new(None));
        Ok(self)
    }

    pub(crate) async fn open(
        &self,
        method: Method,
        path: &str,
        body: Option<Vec<u8>>,
        token: Option<&str>,
        sse: bool,
    ) -> Result<H3Response, String> {
        let timeout = route_timeout(path, sse);
        tokio::time::timeout(
            timeout,
            self.open_inner(method, path, body, token, sse, None, None),
        )
        .await
        .map_err(|_| "server connection timed out".to_owned())?
    }

    pub(crate) async fn open_binary(
        &self,
        method: Method,
        path: &str,
        body: Option<Vec<u8>>,
        token: Option<&str>,
        content_type: Option<&str>,
        revision: Option<&str>,
    ) -> Result<H3Response, String> {
        let timeout = route_timeout(path, false);
        tokio::time::timeout(
            timeout,
            self.open_inner(method, path, body, token, false, content_type, revision),
        )
        .await
        .map_err(|_| "server connection timed out".to_owned())?
    }

    async fn resolve_addresses(&self, hostname: &str) -> Result<Vec<SocketAddr>, String> {
        if self.remote {
            #[cfg(test)]
            if let Some(address) = self.test_address {
                return Ok(vec![address]);
            }
            Ok(tokio::net::lookup_host((hostname, self.port))
                .await
                .map_err(|_| "server name resolution failed")?
                .take(8)
                .collect())
        } else {
            Ok(vec![SocketAddr::from((Ipv4Addr::LOCALHOST, self.port))])
        }
    }

    async fn acquire_h3(
        &self,
        addresses: &[SocketAddr],
        hostname: &str,
        force_reconnect: bool,
    ) -> Option<(
        h3::client::SendRequest<h3_quinn::OpenStreams, Bytes>,
        Arc<ConnectionGuard>,
        bool,
    )> {
        let mut pool = self.pool.lock().await;
        if force_reconnect {
            *pool = None;
        }
        if let Some(existing) = pool.as_ref()
            && existing.connection.close_reason().is_none()
            && !existing.guard.task.is_finished()
        {
            return Some((existing.sender.clone(), Arc::clone(&existing.guard), true));
        }
        *pool = None;
        for &address in addresses {
            let bind_ip = if !self.remote {
                IpAddr::V4(Ipv4Addr::LOCALHOST)
            } else if address.is_ipv4() {
                IpAddr::V4(Ipv4Addr::UNSPECIFIED)
            } else {
                IpAddr::V6(Ipv6Addr::UNSPECIFIED)
            };
            let Ok(mut endpoint) = quinn::Endpoint::client(SocketAddr::new(bind_ip, 0)) else {
                continue;
            };
            endpoint.set_default_client_config(self.quic_config.clone());
            let Ok(connecting) = endpoint.connect(address, hostname) else {
                continue;
            };
            let Ok(Ok(connection)) = tokio::time::timeout(Duration::from_secs(3), connecting).await
            else {
                continue;
            };
            let Ok((mut driver, sender)) =
                h3::client::new(h3_quinn::Connection::new(connection.clone())).await
            else {
                continue;
            };
            let task = tokio::spawn(async move {
                std::future::poll_fn(|cx| driver.poll_close(cx)).await
            });
            let guard = Arc::new(ConnectionGuard { endpoint, task });
            *pool = Some(PooledH3 {
                connection,
                sender: sender.clone(),
                guard: Arc::clone(&guard),
            });
            return Some((sender, guard, false));
        }
        None
    }

    #[allow(clippy::too_many_arguments)]
    fn build_request_headers(
        &self,
        hostname: &str,
        method: Method,
        path: &str,
        has_body: bool,
        token: Option<&str>,
        sse: bool,
        content_type: Option<&str>,
        revision: Option<&str>,
        absolute_uri: bool,
    ) -> Result<http::request::Builder, String> {
        let uri = if absolute_uri {
            format!("https://{hostname}:{}{path}", self.port)
        } else {
            path.to_owned()
        };
        let mut request = Request::builder().method(method).uri(uri);
        if !absolute_uri {
            let host = if self.port == 443 {
                hostname.to_owned()
            } else {
                format!("{hostname}:{}", self.port)
            };
            request = request.header(header::HOST, host);
        }
        if let Some(token) = token {
            let mut value = HeaderValue::from_str(&format!("Bearer {token}"))
                .map_err(|_| "invalid session token")?;
            value.set_sensitive(true);
            request = request.header(header::AUTHORIZATION, value);
        }
        if has_body {
            request = request.header(
                header::CONTENT_TYPE,
                content_type.unwrap_or("application/json"),
            );
        }
        if let Some(revision) = revision {
            request = request.header("x-chat-expected-revision", revision);
        }
        if sse {
            request = request.header(header::ACCEPT, "text/event-stream");
        }
        Ok(request)
    }

    #[allow(clippy::too_many_arguments)]
    async fn open_h3(
        &self,
        addresses: &[SocketAddr],
        hostname: &str,
        method: Method,
        path: &str,
        body: Option<Bytes>,
        token: Option<&str>,
        sse: bool,
        content_type: Option<&str>,
        revision: Option<&str>,
    ) -> Result<H3Response, String> {
        let (mut sender, mut guard, from_pool) = self
            .acquire_h3(addresses, hostname, false)
            .await
            .ok_or_else(|| "server connection failed".to_owned())?;
        let req = self
            .build_request_headers(
                hostname,
                method.clone(),
                path,
                body.is_some(),
                token,
                sse,
                content_type,
                revision,
                true,
            )?
            .body(())
            .map_err(|_| "invalid request")?;
        let mut stream = match sender.send_request(req).await {
            Ok(stream) => stream,
            Err(_) if from_pool => {
                let (fresh_sender, fresh_guard, _) = self
                    .acquire_h3(addresses, hostname, true)
                    .await
                    .ok_or_else(|| "server connection failed".to_owned())?;
                sender = fresh_sender;
                guard = fresh_guard;
                let retry_req = self
                    .build_request_headers(
                        hostname,
                        method,
                        path,
                        body.is_some(),
                        token,
                        sse,
                        content_type,
                        revision,
                        true,
                    )?
                    .body(())
                    .map_err(|_| "invalid request")?;
                sender
                    .send_request(retry_req)
                    .await
                    .map_err(|_| "server request failed")?
            }
            Err(_) => return Err("server request failed".into()),
        };
        if let Some(body) = body {
            stream
                .send_data(body)
                .await
                .map_err(|_| "server request failed")?;
        }
        stream.finish().await.map_err(|_| "server request failed")?;
        let response = stream
            .recv_response()
            .await
            .map_err(|_| "server response failed")?;
        let declared_length = content_length(response.headers())?;
        Ok(H3Response {
            inner: ResponseInner::H3 {
                _guard: guard,
                _sender: sender,
                stream,
            },
            status: response.status(),
            headers: response.headers().clone(),
            declared_length,
            received: 0,
            chunk_timeout: if sse {
                Duration::from_secs(125)
            } else {
                Duration::from_secs(30)
            },
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn open_tcp_tls(
        &self,
        addresses: &[SocketAddr],
        hostname: &str,
        method: Method,
        path: &str,
        body: Option<Bytes>,
        token: Option<&str>,
        sse: bool,
        content_type: Option<&str>,
        revision: Option<&str>,
    ) -> Result<H3Response, String> {
        let server_name = ServerName::try_from(hostname.to_owned())
            .map_err(|_| "invalid TLS server name".to_owned())?;
        let connector = tokio_rustls::TlsConnector::from(Arc::clone(&self.tcp_tls_config));
        let mut connected = None;
        for &address in addresses {
            let Ok(Ok(tcp)) =
                tokio::time::timeout(Duration::from_secs(3), tokio::net::TcpStream::connect(address))
                    .await
            else {
                continue;
            };
            let _ = tcp.set_nodelay(true);
            let Ok(Ok(tls)) =
                tokio::time::timeout(Duration::from_secs(3), connector.connect(server_name.clone(), tcp))
                    .await
            else {
                continue;
            };
            connected = Some(tls);
            break;
        }
        let tls = connected.ok_or_else(|| "server connection failed".to_owned())?;
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tls))
            .await
            .map_err(|_| "HTTPS handshake failed".to_owned())?;
        let task = tokio::spawn(async move {
            let _ = conn.await;
        });
        let req = self
            .build_request_headers(
                hostname,
                method,
                path,
                body.is_some(),
                token,
                sse,
                content_type,
                revision,
                false,
            )?
            .body(Full::new(body.unwrap_or_default()))
            .map_err(|_| "invalid request")?;
        let response = sender
            .send_request(req)
            .await
            .map_err(|_| "server response failed".to_owned())?;
        let (parts, incoming) = response.into_parts();
        let declared_length = content_length(&parts.headers)?;
        Ok(H3Response {
            inner: ResponseInner::Http1 {
                _task: TcpTaskGuard(task),
                incoming,
            },
            status: parts.status,
            headers: parts.headers,
            declared_length,
            received: 0,
            chunk_timeout: if sse {
                Duration::from_secs(125)
            } else {
                Duration::from_secs(30)
            },
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn open_inner(
        &self,
        method: Method,
        path: &str,
        body: Option<Vec<u8>>,
        token: Option<&str>,
        sse: bool,
        content_type: Option<&str>,
        revision: Option<&str>,
    ) -> Result<H3Response, String> {
        if !path.starts_with('/') || path.starts_with("//") || path.contains('#') {
            return Err("invalid server path".into());
        }
        if body.as_ref().is_some_and(|body| {
            body.len()
                > if path == "/api/audio/transcriptions" {
                    25_000_000 + 65_548
                } else {
                    chat_core::conversation::MAX_IMPORT_BYTES + 65_536
                }
        }) {
            return Err("request too large".into());
        }
        let hostname = if self.remote {
            "chat.apich.org"
        } else {
            "localhost"
        };
        let addresses = self.resolve_addresses(hostname).await?;
        let body_bytes = body.map(Bytes::from);
        match self
            .open_h3(
                &addresses,
                hostname,
                method.clone(),
                path,
                body_bytes.clone(),
                token,
                sse,
                content_type,
                revision,
            )
            .await
        {
            Ok(resp) => Ok(resp),
            Err(h3_err) if self.remote => {
                // Only fall back to TLS 1.3 TCP in remote mode (never silently bypass
                // strict H3 checks on local test listeners unless remote endpoint).
                match self
                    .open_tcp_tls(
                        &addresses,
                        hostname,
                        method,
                        path,
                        body_bytes,
                        token,
                        sse,
                        content_type,
                        revision,
                    )
                    .await
                {
                    Ok(resp) => Ok(resp),
                    Err(_) => Err(h3_err),
                }
            }
            Err(h3_err) => Err(h3_err),
        }
    }
}

struct ConnectionGuard {
    endpoint: quinn::Endpoint,
    task: tokio::task::JoinHandle<h3::error::ConnectionError>,
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.endpoint.close(0u32.into(), b"client request ended");
        self.task.abort();
    }
}

struct TcpTaskGuard(tokio::task::JoinHandle<()>);
impl Drop for TcpTaskGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

enum ResponseInner {
    H3 {
        _guard: Arc<ConnectionGuard>,
        _sender: h3::client::SendRequest<h3_quinn::OpenStreams, Bytes>,
        stream: h3::client::RequestStream<h3_quinn::BidiStream<Bytes>, Bytes>,
    },
    Http1 {
        _task: TcpTaskGuard,
        incoming: hyper::body::Incoming,
    },
}

pub(crate) struct H3Response {
    inner: ResponseInner,
    pub status: StatusCode,
    pub headers: HeaderMap,
    declared_length: Option<u64>,
    received: u64,
    chunk_timeout: Duration,
}

fn content_length(headers: &HeaderMap) -> Result<Option<u64>, String> {
    let mut values = headers.get_all(header::CONTENT_LENGTH).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err("invalid server response length".into());
    }
    let value = value
        .to_str()
        .map_err(|_| "invalid server response length")?;
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err("invalid server response length".into());
    }
    let value = value
        .parse::<u64>()
        .map_err(|_| "invalid server response length")?;
    if value > 32 * 1024 * 1024 {
        return Err("server response too large".into());
    }
    Ok(Some(value))
}

impl H3Response {
    pub async fn chunk(&mut self) -> Result<Option<Bytes>, String> {
        let part = match &mut self.inner {
            ResponseInner::H3 { stream, .. } => {
                let raw = tokio::time::timeout(self.chunk_timeout, stream.recv_data())
                    .await
                    .map_err(|_| "server response timed out")?
                    .map_err(|_| "server response failed")?;
                raw.map(|mut buf| {
                    let len = buf.remaining();
                    buf.copy_to_bytes(len)
                })
            }
            ResponseInner::Http1 { incoming, .. } => loop {
                match tokio::time::timeout(self.chunk_timeout, incoming.frame())
                    .await
                    .map_err(|_| "server response timed out")?
                {
                    None => break None,
                    Some(Err(_)) => return Err("server response failed".into()),
                    Some(Ok(frame)) => {
                        if let Ok(data) = frame.into_data() {
                            break Some(data);
                        }
                    }
                }
            },
        };
        if let Some(part) = &part {
            self.received = self
                .received
                .checked_add(part.len() as u64)
                .ok_or("server response too large")?;
            if self
                .declared_length
                .is_some_and(|length| self.received > length)
            {
                return Err("invalid server response length".into());
            }
        } else if self
            .declared_length
            .is_some_and(|length| self.received != length)
        {
            return Err("server response interrupted".into());
        }
        Ok(part)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::pki_types::PrivatePkcs8KeyDer;
    #[test]
    fn response_length_is_strict_and_bounded() {
        let mut headers = HeaderMap::new();
        assert_eq!(content_length(&headers).unwrap(), None);
        headers.insert(header::CONTENT_LENGTH, HeaderValue::from_static("12"));
        assert_eq!(content_length(&headers).unwrap(), Some(12));
        headers.append(header::CONTENT_LENGTH, HeaderValue::from_static("12"));
        assert!(content_length(&headers).is_err());
        headers.insert(header::CONTENT_LENGTH, HeaderValue::from_static("+12"));
        assert!(content_length(&headers).is_err());
        headers.insert(header::CONTENT_LENGTH, HeaderValue::from_static("33554433"));
        assert!(content_length(&headers).is_err());
    }

    #[tokio::test]
    async fn binary_request_carries_revision_and_content_type() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let rcgen::CertifiedKey { cert, signing_key } =
                rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
            let mut tls = rustls::ServerConfig::builder_with_provider(Arc::new(
                aws_lc_rs::default_provider(),
            ))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.der().clone()],
                PrivatePkcs8KeyDer::from(signing_key.serialize_der()).into(),
            )
            .unwrap();
            tls.alpn_protocols = vec![b"h3".to_vec()];
            let crypto = quinn::crypto::rustls::QuicServerConfig::try_from(tls).unwrap();
            let endpoint = quinn::Endpoint::server(
                quinn::ServerConfig::with_crypto(Arc::new(crypto)),
                "127.0.0.1:0".parse().unwrap(),
            )
            .unwrap();
            let port = endpoint.local_addr().unwrap().port();
            let server = tokio::spawn(async move {
                let connection = endpoint.accept().await.unwrap().await.unwrap();
                let mut h3 = h3::server::Connection::new(h3_quinn::Connection::new(connection))
                    .await
                    .unwrap();
                let resolver = h3.accept().await.unwrap().unwrap();
                let (request, mut stream) = resolver.resolve_request().await.unwrap();
                assert_eq!(request.method(), Method::PUT);
                assert_eq!(request.uri().path(), "/api/conversations/test/bundle");
                assert_eq!(
                    request.headers()[header::CONTENT_TYPE],
                    "application/octet-stream"
                );
                assert_eq!(request.headers()["x-chat-expected-revision"], "42");
                assert_eq!(
                    request.headers()[header::AUTHORIZATION],
                    "Bearer session-test"
                );
                let mut body = Vec::new();
                while let Some(mut chunk) = stream.recv_data().await.unwrap() {
                    let n = chunk.remaining();
                    body.extend_from_slice(&chunk.copy_to_bytes(n));
                }
                assert_eq!(body, b"binary payload");
                stream
                    .send_response(
                        http::Response::builder()
                            .status(200)
                            .header("x-chat-revision", "43")
                            .body(())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                stream.send_data(Bytes::from_static(b"ok")).await.unwrap();
                stream.finish().await.unwrap();
                tokio::time::sleep(Duration::from_millis(100)).await;
            });
            let client = H3Client::new(port, cert.der().as_ref()).unwrap();
            let mut response = client
                .open_binary(
                    Method::PUT,
                    "/api/conversations/test/bundle",
                    Some(b"binary payload".to_vec()),
                    Some("session-test"),
                    Some("application/octet-stream"),
                    Some("42"),
                )
                .await
                .unwrap();
            assert_eq!(response.headers["x-chat-revision"], "43");
            assert_eq!(response.chunk().await.unwrap().unwrap(), "ok");
            assert!(response.chunk().await.unwrap().is_none());
            // Second request reuses or cleanly re-establishes pooled endpoint.
            assert!(client.pool.lock().await.is_some());
            server.await.unwrap();
        })
        .await
        .expect("HTTP/3 binary request timed out");
    }

    #[tokio::test]
    async fn remote_uses_fixed_authority_and_checks_certificate_name() {
        tokio::time::timeout(Duration::from_secs(10), async {
            for (name, trusted, expected) in [
                ("chat.apich.org", true, true),
                ("other.example", true, false),
                ("chat.apich.org", false, false),
            ] {
                let rcgen::CertifiedKey { cert, signing_key } =
                    rcgen::generate_simple_self_signed(vec![name.into()]).unwrap();
                let mut tls = rustls::ServerConfig::builder_with_provider(Arc::new(
                    aws_lc_rs::default_provider(),
                ))
                .with_protocol_versions(&[&rustls::version::TLS13])
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(
                    vec![cert.der().clone()],
                    PrivatePkcs8KeyDer::from(signing_key.serialize_der()).into(),
                )
                .unwrap();
                tls.alpn_protocols = vec![b"h3".to_vec()];
                let crypto = quinn::crypto::rustls::QuicServerConfig::try_from(tls).unwrap();
                let endpoint = quinn::Endpoint::server(
                    quinn::ServerConfig::with_crypto(Arc::new(crypto)),
                    "127.0.0.1:0".parse().unwrap(),
                )
                .unwrap();
                let address = endpoint.local_addr().unwrap();
                let server = tokio::spawn(async move {
                    if let Some(incoming) = endpoint.accept().await
                        && let Ok(connection) = incoming.await
                    {
                        let mut h3 =
                            h3::server::Connection::new(h3_quinn::Connection::new(connection))
                                .await
                                .unwrap();
                        if let Some(resolver) = h3.accept().await.unwrap() {
                            let (request, mut stream) = resolver.resolve_request().await.unwrap();
                            assert_eq!(
                                request.uri().authority().unwrap().as_str(),
                                "chat.apich.org:443"
                            );
                            stream
                                .send_response(
                                    http::Response::builder().status(200).body(()).unwrap(),
                                )
                                .await
                                .unwrap();
                            stream.send_data(Bytes::from_static(b"ok")).await.unwrap();
                            stream.finish().await.unwrap();
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                    }
                });
                let other =
                    rcgen::generate_simple_self_signed(vec!["chat.apich.org".into()]).unwrap();
                let root = if trusted {
                    cert.der()
                } else {
                    other.cert.der()
                };
                let mut client = H3Client::remote(root.as_ref()).unwrap();
                client.test_address = Some(address);
                let result = client.open(Method::GET, "/health", None, None, false).await;
                if expected {
                    let mut response = result.unwrap();
                    assert_eq!(response.chunk().await.unwrap().unwrap(), "ok");
                    assert!(response.chunk().await.unwrap().is_none());
                } else {
                    assert!(result.is_err());
                }
                server.await.unwrap();
            }
        })
        .await
        .expect("remote TLS test timed out");
    }

    #[tokio::test]
    async fn tcp_tls13_fallback_works_when_udp_unavailable_in_remote_mode() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let rcgen::CertifiedKey { cert, signing_key } =
                rcgen::generate_simple_self_signed(vec!["chat.apich.org".into()]).unwrap();
            let mut tls = rustls::ServerConfig::builder_with_provider(Arc::new(
                aws_lc_rs::default_provider(),
            ))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.der().clone()],
                PrivatePkcs8KeyDer::from(signing_key.serialize_der()).into(),
            )
            .unwrap();
            tls.alpn_protocols = vec![b"http/1.1".to_vec()];
            let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (tcp, _) = listener.accept().await.unwrap();
                let stream = acceptor.accept(tcp).await.unwrap();
                let service = hyper::service::service_fn(|req: http::Request<hyper::body::Incoming>| async move {
                    assert_eq!(req.uri().path(), "/health");
                    Ok::<_, std::convert::Infallible>(
                        http::Response::new(Full::new(Bytes::from_static(b"ok-tcp"))),
                    )
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
            let mut client = H3Client::remote(cert.der().as_ref()).unwrap();
            client.port = address.port();
            client.test_address = Some(address);
            let mut resp = client
                .open(Method::GET, "/health", None, None, false)
                .await
                .unwrap();
            assert_eq!(resp.status, StatusCode::OK);
            assert_eq!(resp.chunk().await.unwrap().unwrap(), "ok-tcp");
            assert!(resp.chunk().await.unwrap().is_none());
            server.await.unwrap();
        })
        .await
        .expect("TCP TLS 1.3 fallback test timed out");
    }
}
