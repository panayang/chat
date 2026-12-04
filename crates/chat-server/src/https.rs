//! Bounded direct TLS 1.3 HTTP/1.1 bootstrap for the experimental network service.
//! It does not trust forwarding headers; HTTP/3 runs on the same numeric UDP port.
use axum::{Router, body::Body, extract::ConnectInfo, http::Request};
use hyper::{body::Incoming, service::service_fn};
use hyper_util::rt::{TokioIo, TokioTimer};
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::{net::TcpListener, sync::Semaphore};
use tokio_rustls::TlsAcceptor;
use tower::ServiceExt;

#[derive(Clone)]
pub struct VerifiedPeerCert(pub Vec<u8>);

const MAX_CONNECTIONS: usize = 32;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_CONNECTION_LIFETIME: Duration = Duration::from_secs(780);

/// Hash Trunk's literal bootstrap module instead of allowing arbitrary inline
/// scripts. The directory is trusted build output and must not be writable by
/// remote users. A changed index requires restarting to refresh this policy.
pub fn web_content_policy(dir: &std::path::Path) -> Result<axum::http::HeaderValue, String> {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut text = String::new();
    std::fs::File::open(dir.join("index.html"))
        .map_err(|_| "missing web index")?
        .take(1024 * 1024 + 1)
        .read_to_string(&mut text)
        .map_err(|_| "invalid web index")?;
    if text.len() > 1024 * 1024 {
        return Err("web index too large".into());
    }
    let tag = "<script type=\"module\">";
    if text.matches("<script").count() != 1 || text.matches(tag).count() != 1 {
        return Err("web index must have exactly one Trunk module bootstrap".into());
    }
    let body = text
        .split_once(tag)
        .ok_or("missing bootstrap")?
        .1
        .split_once("</script>")
        .ok_or("unclosed bootstrap")?
        .0;
    let hash = STANDARD.encode(Sha256::digest(body.as_bytes()));
    let policy = format!(
        "default-src 'none'; script-src 'self' 'wasm-unsafe-eval' 'sha256-{hash}'; style-src 'self' 'unsafe-inline'; connect-src 'self' https://api.openai.com wss://api.openai.com https://api.deepseek.com wss://api.deepseek.com https://generativelanguage.googleapis.com wss://generativelanguage.googleapis.com https://apihub.agnes-ai.com https://api.agnes-ai.cn; img-src 'self' data: blob:; media-src 'self' data: blob:; worker-src 'self' blob:; font-src 'self' data:; base-uri 'self'; form-action 'self'; object-src 'none'; frame-ancestors 'none'"
    );
    axum::http::HeaderValue::from_str(&policy).map_err(|_| "invalid web policy".into())
}

pub async fn serve(
    listener: TcpListener,
    tls: rustls::ServerConfig,
    app: Router,
) -> Result<(), std::io::Error> {
    let tls = TlsAcceptor::from(Arc::new(tls));
    let permits = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    loop {
        let (socket, peer) = listener.accept().await?;
        let Ok(permit) = permits.clone().try_acquire_owned() else {
            drop(socket);
            continue;
        };
        let tls = tls.clone();
        let app = app.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let Ok(Ok(stream)) = tokio::time::timeout(REQUEST_TIMEOUT, tls.accept(socket)).await
            else {
                return;
            };
            let peer_cert = stream
                .get_ref()
                .1
                .peer_certificates()
                .and_then(|certs| certs.first())
                .map(|cert| VerifiedPeerCert(cert.as_ref().to_vec()));
            let service = service_fn(move |request: Request<Incoming>| {
                let app = app.clone();
                let peer_cert = peer_cert.clone();
                async move {
                    let (mut parts, body) = request.into_parts();
                    let timeout = if parts.uri.path() == "/api/audio/transcriptions" {
                        Duration::from_secs(750)
                    } else if parts.uri.path() == "/api/generate/stream" {
                        Duration::from_secs(600)
                    } else if matches!(
                        parts.uri.path(),
                        "/api/generate" | "/api/generate/images" | "/api/memory/dream"
                    ) || parts.uri.path().starts_with("/api/tools/")
                    {
                        Duration::from_secs(130)
                    } else {
                        REQUEST_TIMEOUT
                    };
                    parts.extensions.insert(ConnectInfo::<SocketAddr>(peer));
                    parts.extensions.insert(crate::h3_loopback::SecureTransport);
                    if let Some(cert) = peer_cert {
                        parts.extensions.insert(cert);
                    }
                    let request = Request::from_parts(parts, Body::new(body));
                    match tokio::time::timeout(timeout, app.oneshot(request)).await {
                        Ok(Ok(response)) => Ok::<_, std::convert::Infallible>(response),
                        _ => Ok(axum::http::StatusCode::REQUEST_TIMEOUT.into_response()),
                    }
                }
            });
            let mut builder = hyper::server::conn::http1::Builder::new();
            builder
                .keep_alive(false)
                .max_buf_size(64 * 1024)
                .timer(TokioTimer::new())
                .header_read_timeout(REQUEST_TIMEOUT);
            let _ = tokio::time::timeout(
                MAX_CONNECTION_LIFETIME,
                builder.serve_connection(TokioIo::new(stream), service),
            )
            .await;
        });
    }
}
use axum::response::IntoResponse;

#[cfg(test)]
mod tests {
    #[test]
    fn browser_policy_allows_supported_byok_hosts_without_wildcards() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.html"), "<script type=\"module\">import '/app.js';</script>").unwrap();
        let policy = super::web_content_policy(dir.path()).unwrap();
        let policy = policy.to_str().unwrap();
        let connect = policy.split(';').find(|directive| directive.trim_start().starts_with("connect-src ")).unwrap();
        for origin in ["https://api.openai.com", "https://api.deepseek.com", "https://apihub.agnes-ai.com", "https://generativelanguage.googleapis.com"] {
            assert!(connect.split_whitespace().any(|entry| entry == origin));
        }
        assert!(!connect.split_whitespace().any(|entry| entry == "*" || entry == "https:"));
    }
}
