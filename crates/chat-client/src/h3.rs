//! HTTP/3 transport with an explicitly trusted CA and fixed server names.
use bytes::{Buf, Bytes};
use http::{HeaderMap, HeaderValue, Method, Request, StatusCode, header};
use rustls::{RootCertStore, crypto::aws_lc_rs, pki_types::CertificateDer};
use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

#[derive(Clone)]
pub(crate) struct H3Client {
    port: u16,
    config: quinn::ClientConfig,
    remote: bool,
    #[cfg(test)]
    test_address: Option<SocketAddr>,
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
        let mut provider = aws_lc_rs::default_provider();
        provider.kx_groups = vec![aws_lc_rs::kx_group::X25519MLKEM768];
        let mut tls = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|_| "invalid TLS configuration")?
            .with_root_certificates(roots)
            .with_no_client_auth();
        tls.alpn_protocols = vec![b"h3".to_vec()];
        tls.enable_early_data = false;
        let crypto = quinn::crypto::rustls::QuicClientConfig::try_from(tls)
            .map_err(|_| "invalid QUIC configuration")?;
        Ok(Self {
            port,
            config: quinn::ClientConfig::new(Arc::new(crypto)),
            remote: false,
            #[cfg(test)]
            test_address: None,
        })
    }
    pub(crate) fn remote(root_der: &[u8]) -> Result<Self, &'static str> {
        let mut client = Self::new(443, root_der)?;
        client.remote = true;
        Ok(client)
    }
    pub(crate) async fn open(
        &self,
        method: Method,
        path: &str,
        body: Option<Vec<u8>>,
        token: Option<&str>,
        sse: bool,
    ) -> Result<H3Response, String> {
        let timeout = if path == "/api/generate" {
            Duration::from_secs(130)
        } else {
            Duration::from_secs(30)
        };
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
        tokio::time::timeout(
            if path == "/api/audio/transcriptions" {
                Duration::from_secs(750)
            } else if path == "/api/generate/images" {
                Duration::from_secs(130)
            } else {
                Duration::from_secs(30)
            },
            self.open_inner(method, path, body, token, false, content_type, revision),
        )
        .await
        .map_err(|_| "server connection timed out".to_owned())?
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
        let addresses: Vec<SocketAddr> = if self.remote {
            #[cfg(test)]
            if let Some(address) = self.test_address {
                vec![address]
            } else {
                tokio::net::lookup_host((hostname, self.port))
                    .await
                    .map_err(|_| "server name resolution failed")?
                    .take(8)
                    .collect()
            }
            #[cfg(not(test))]
            {
                tokio::net::lookup_host((hostname, self.port))
                    .await
                    .map_err(|_| "server name resolution failed")?
                    .take(8)
                    .collect()
            }
        } else {
            vec![SocketAddr::from((Ipv4Addr::LOCALHOST, self.port))]
        };
        let mut connected = None;
        for address in addresses {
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
            endpoint.set_default_client_config(self.config.clone());
            let Ok(connecting) = endpoint.connect(address, hostname) else {
                continue;
            };
            if let Ok(Ok(connection)) =
                tokio::time::timeout(Duration::from_secs(3), connecting).await
            {
                connected = Some((endpoint, connection));
                break;
            }
        }
        let (endpoint, connection) = connected.ok_or("server connection failed")?;
        let (mut driver, mut sender) = h3::client::new(h3_quinn::Connection::new(connection))
            .await
            .map_err(|_| "HTTP/3 setup failed")?;
        let task =
            tokio::spawn(async move { std::future::poll_fn(|cx| driver.poll_close(cx)).await });
        let guard = ConnectionGuard { endpoint, task };
        let mut request = Request::builder()
            .method(method)
            .uri(format!("https://{hostname}:{}{path}", self.port));
        if let Some(token) = token {
            let mut value = HeaderValue::from_str(&format!("Bearer {token}"))
                .map_err(|_| "invalid session token")?;
            value.set_sensitive(true);
            request = request.header(header::AUTHORIZATION, value);
        }
        if body.is_some() {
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
        let request = request.body(()).map_err(|_| "invalid request")?;
        let mut stream = sender
            .send_request(request)
            .await
            .map_err(|_| "server request failed")?;
        if let Some(body) = body {
            stream
                .send_data(Bytes::from(body))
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
            _guard: guard,
            _sender: sender,
            stream,
            status: response.status(),
            headers: response.headers().clone(),
            declared_length,
            received: 0,
        })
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
pub(crate) struct H3Response {
    _guard: ConnectionGuard,
    _sender: h3::client::SendRequest<h3_quinn::OpenStreams, Bytes>,
    stream: h3::client::RequestStream<h3_quinn::BidiStream<Bytes>, Bytes>,
    pub status: StatusCode,
    pub headers: HeaderMap,
    declared_length: Option<u64>,
    received: u64,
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
        let part = tokio::time::timeout(Duration::from_secs(30), self.stream.recv_data())
            .await
            .map_err(|_| "server response timed out")?
            .map_err(|_| "server response failed")?;
        let part = part.map(|mut part| {
            let len = part.remaining();
            part.copy_to_bytes(len)
        });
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
}
