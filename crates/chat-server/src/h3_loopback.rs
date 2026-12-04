//! Experimental loopback-only HTTP/3 adapter for the development router.
//! This is not a production listener and deliberately rejects non-loopback binds.
use axum::{
    Router,
    body::Body,
    extract::ConnectInfo,
    http::{HeaderValue, header},
};
use bytes::{Buf, Bytes};
use http_body_util::BodyExt;
use std::{
    net::SocketAddr,
    ops::{Deref, DerefMut},
    sync::Arc,
    time::Duration,
};
use tokio::sync::Semaphore;
use tower::ServiceExt;

const MAX_BODY: usize = chat_core::conversation::MAX_IMPORT_BYTES + 65_536;
const MAX_CONNECTIONS: usize = 64;
const MAX_REQUESTS: usize = 128;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const STREAM_FRAME_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_STREAM_LIFETIME: Duration = Duration::from_secs(780);
const BUFFER_UNIT: usize = 4096;
const MAX_BUFFERED_REQUEST_BYTES: usize = 32 * 1024 * 1024;

// Match the router's per-route limits before buffering an unauthenticated body.
fn request_body_limit(path: &str) -> usize {
    if matches!(path, "/api/generate" | "/api/generate/stream") {
        crate::GATEWAY_BODY_LIMIT
    } else if path == "/api/audio/transcriptions" {
        crate::ASR_BODY_LIMIT
    } else if matches!(
        path,
        "/api/generate/images" | "/api/memory" | "/api/skills" | "/api/memory/dream"
    ) || path.starts_with("/api/tools/")
        || path
            .strip_prefix("/api/conversations/")
            .is_some_and(|suffix| {
                let id = suffix.strip_suffix("/bundle").unwrap_or(suffix);
                uuid::Uuid::parse_str(id).is_ok()
            })
    {
        MAX_BODY
    } else if path == "/api/piv" {
        32 * 1024
    } else if path == "/api/live/ephemeral" {
        64 * 1024
    } else if matches!(
        path,
        "/api/mfa/passkey/start"
            | "/api/mfa/passkey/finish"
            | "/api/login/passkey/start"
            | "/api/login/passkey/finish"
            | "/api/passkeys/register/start"
            | "/api/passkeys/register/finish"
            | "/api/passkeys/add/passkey/verify/start"
            | "/api/passkeys/add/passkey/verify/finish"
            | "/api/passkeys/add/passkey/register/start"
            | "/api/passkeys/add/passkey/register/finish"
    ) || path.strip_prefix("/api/passkeys/").is_some_and(|suffix| {
        suffix
            .strip_suffix("/revoke/passkey/start")
            .or_else(|| suffix.strip_suffix("/revoke/passkey/finish"))
            .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok())
    }) {
        crate::PASSKEY_BODY_LIMIT
    } else {
        crate::DEFAULT_BODY_LIMIT
    }
}

// Only this module can mark requests as having arrived over authenticated TLS.
#[derive(Clone)]
pub(crate) struct SecureTransport;

// Quinn otherwise finishes a dropped send stream, which would make an
// interrupted response look complete. Only an explicit finish may send FIN.
struct ResponseGuard<S: h3::quic::SendStream<Bytes>> {
    stream: h3::server::RequestStream<S, Bytes>,
    finished: bool,
}
impl<S: h3::quic::SendStream<Bytes>> ResponseGuard<S> {
    fn abort(&mut self, code: h3::error::Code) {
        self.stream.stop_stream(code);
        self.finished = true;
    }
}
impl<S: h3::quic::SendStream<Bytes>> Deref for ResponseGuard<S> {
    type Target = h3::server::RequestStream<S, Bytes>;
    fn deref(&self) -> &Self::Target {
        &self.stream
    }
}
impl<S: h3::quic::SendStream<Bytes>> DerefMut for ResponseGuard<S> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.stream
    }
}
impl<S: h3::quic::SendStream<Bytes>> Drop for ResponseGuard<S> {
    fn drop(&mut self) {
        if !self.finished {
            self.stream
                .stop_stream(h3::error::Code::H3_REQUEST_CANCELLED);
        }
    }
}

/// Serve a development router on a preconfigured loopback QUIC endpoint.
/// Closing the endpoint stops acceptance. Requests are buffered with a limit;
/// responses are sent incrementally. This is not a production listener.
pub async fn serve(endpoint: quinn::Endpoint, app: Router) -> Result<(), std::io::Error> {
    if !endpoint.local_addr()?.ip().is_loopback() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "HTTP/3 development endpoint must bind to loopback",
        ));
    }
    serve_inner(endpoint, app, false).await
}

/// Experimental direct HTTP/3 network adapter. This requires an HTTPS-only
/// boundary and must not be used as evidence of a production security audit.
/// Unlike the loopback adapter it requires QUIC Retry address validation.
pub async fn serve_network(endpoint: quinn::Endpoint, app: Router) -> Result<(), std::io::Error> {
    serve_inner(endpoint, app, true).await
}

async fn serve_inner(
    endpoint: quinn::Endpoint,
    app: Router,
    network: bool,
) -> Result<(), std::io::Error> {
    let connections = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let requests = Arc::new(Semaphore::new(MAX_REQUESTS));
    let buffers = Arc::new(Semaphore::new(MAX_BUFFERED_REQUEST_BYTES / BUFFER_UNIT));
    while let Some(incoming) = endpoint.accept().await {
        if !network && !incoming.remote_address().ip().is_loopback() {
            incoming.refuse();
            continue;
        }
        if network && !incoming.remote_address_validated() {
            let _ = incoming.retry();
            continue;
        }
        let Ok(permit) = connections.clone().try_acquire_owned() else {
            incoming.refuse();
            continue;
        };
        let app = app.clone();
        let requests = requests.clone();
        let buffers = buffers.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let Ok(Ok(connection)) = tokio::time::timeout(REQUEST_TIMEOUT, incoming).await else {
                return;
            };
            let Ok(Ok(mut h3)) = tokio::time::timeout(
                REQUEST_TIMEOUT,
                h3::server::Connection::new(h3_quinn::Connection::new(connection.clone())),
            )
            .await
            else {
                return;
            };
            while let Ok(Some(resolver)) = h3.accept().await {
                let Ok(permit) = requests.clone().try_acquire_owned() else {
                    break;
                };
                let app = app.clone();
                let buffers = buffers.clone();
                let peer = connection.remote_address();
                let peer_cert = connection
                    .peer_identity()
                    .and_then(|id| {
                        id.downcast::<Vec<rustls::pki_types::CertificateDer<'static>>>()
                            .ok()
                    })
                    .and_then(|certs| certs.into_iter().next())
                    .map(|cert| crate::https::VerifiedPeerCert(cert.as_ref().to_vec()));
                let peer_cert_clone = peer_cert.clone();
                tokio::spawn(async move {
                    let peer_cert = peer_cert_clone;
                    let _permit = permit;
                    let _ = tokio::time::timeout(MAX_STREAM_LIFETIME, async move {
                        let deadline = tokio::time::Instant::now() + REQUEST_TIMEOUT;
                        let Ok(Ok((request, stream))) =
                            tokio::time::timeout_at(deadline, resolver.resolve_request()).await
                        else {
                            return;
                        };
                        let mut stream = ResponseGuard {
                            stream,
                            finished: false,
                        };
                        let (mut parts, ()) = request.into_parts();
                        let streaming = parts.uri.path() == "/api/generate/stream";
                        let deadline = if parts.uri.path() == "/api/audio/transcriptions" {
                            tokio::time::Instant::now() + Duration::from_secs(750)
                        } else if streaming {
                            tokio::time::Instant::now() + Duration::from_secs(600)
                        } else if matches!(
                            parts.uri.path(),
                            "/api/generate" | "/api/generate/images" | "/api/memory/dream"
                        ) || parts.uri.path().starts_with("/api/tools/")
                        {
                            tokio::time::Instant::now() + Duration::from_secs(130)
                        } else {
                            deadline
                        };
                        let body_limit = request_body_limit(parts.uri.path());
                        // :authority is the HTTP/3 equivalent of Host. Reject ambiguity
                        // rather than allowing a conflicting Host to bypass the boundary.
                        let Some(authority) = parts.uri.authority().map(|a| a.as_str()) else {
                            return;
                        };
                        if parts.uri.scheme_str() != Some("https") {
                            return;
                        }
                        let mut hosts = parts.headers.get_all(header::HOST).iter();
                        if let Some(host) = hosts.next() {
                            if hosts.next().is_some() || host.as_bytes() != authority.as_bytes() {
                                return;
                            }
                        } else {
                            let Ok(host) = HeaderValue::from_str(authority) else {
                                return;
                            };
                            parts.headers.insert(header::HOST, host);
                        }
                        let mut lengths = parts.headers.get_all(header::CONTENT_LENGTH).iter();
                        let declared_length = match lengths.next() {
                            Some(value) => {
                                if lengths.next().is_some() {
                                    return;
                                }
                                let Ok(value) = value.to_str() else { return };
                                if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
                                    return;
                                }
                                let Ok(value) = value.parse::<usize>() else {
                                    return;
                                };
                                if value > body_limit {
                                    return;
                                }
                                Some(value)
                            }
                            None => None,
                        };
                        let mut body = Vec::new();
                        let mut reserved_units = 0usize;
                        let mut buffer_permits = Vec::new();
                        loop {
                            match tokio::time::timeout_at(deadline, stream.recv_data()).await {
                                Ok(Ok(Some(mut chunk))) => {
                                    if chunk.remaining() > body_limit.saturating_sub(body.len()) {
                                        return;
                                    }
                                    let len = chunk.remaining();
                                    let needed_units = (body.len() + len).div_ceil(BUFFER_UNIT);
                                    if needed_units > reserved_units {
                                        let needed = (needed_units - reserved_units) as u32;
                                        let Ok(permit) =
                                            buffers.clone().try_acquire_many_owned(needed)
                                        else {
                                            return;
                                        };
                                        buffer_permits.push(permit);
                                        reserved_units = needed_units;
                                    }
                                    body.extend_from_slice(&chunk.copy_to_bytes(len));
                                }
                                Ok(Ok(None)) => break,
                                _ => return,
                            }
                        }
                        if declared_length.is_some_and(|length| length != body.len()) {
                            return;
                        }
                        parts.extensions.insert(ConnectInfo::<SocketAddr>(peer));
                        parts.extensions.insert(SecureTransport);
                        if let Some(cert) = peer_cert {
                            parts.extensions.insert(cert);
                        }
                        let request = axum::http::Request::from_parts(parts, Body::from(body));
                        let Ok(Ok(response)) =
                            tokio::time::timeout_at(deadline, app.oneshot(request)).await
                        else {
                            return;
                        };
                        drop(buffer_permits);
                        let (parts, mut body) = response.into_parts();
                        if !matches!(
                            tokio::time::timeout(
                                REQUEST_TIMEOUT,
                                stream.send_response(axum::http::Response::from_parts(parts, ()))
                            )
                            .await,
                            Ok(Ok(()))
                        ) {
                            return;
                        }
                        let frame_timeout = if streaming {
                            STREAM_FRAME_TIMEOUT
                        } else {
                            REQUEST_TIMEOUT
                        };
                        let mut sent = 0usize;
                        loop {
                            let frame =
                                match tokio::time::timeout(frame_timeout, body.frame()).await {
                                    Ok(Some(Ok(frame))) => frame,
                                    Ok(None) => break,
                                    _ => {
                                        stream.abort(h3::error::Code::H3_INTERNAL_ERROR);
                                        return;
                                    }
                                };
                            match frame.into_data() {
                                Ok(data) => {
                                    if data.len() > MAX_BODY.saturating_sub(sent) {
                                        stream.abort(h3::error::Code::H3_EXCESSIVE_LOAD);
                                        return;
                                    }
                                    sent += data.len();
                                    if !matches!(
                                        tokio::time::timeout(
                                            REQUEST_TIMEOUT,
                                            stream.send_data(data)
                                        )
                                        .await,
                                        Ok(Ok(()))
                                    ) {
                                        return;
                                    }
                                }
                                Err(frame) => {
                                    if let Ok(trailers) = frame.into_trailers() {
                                        if !matches!(
                                            tokio::time::timeout(
                                                REQUEST_TIMEOUT,
                                                stream.send_trailers(trailers)
                                            )
                                            .await,
                                            Ok(Ok(()))
                                        ) {
                                            return;
                                        }
                                        break;
                                    }
                                }
                            }
                        }
                        if matches!(
                            tokio::time::timeout(REQUEST_TIMEOUT, stream.finish()).await,
                            Ok(Ok(()))
                        ) {
                            stream.finished = true;
                        }
                    })
                    .await;
                });
            }
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn body_limits_match_sensitive_route_classes() {
        assert_eq!(request_body_limit("/api/register"), 4096);
        assert_eq!(request_body_limit("/api/generate/stream"), 128 * 1024);
        assert_eq!(request_body_limit("/api/generate/images"), MAX_BODY);
        assert_eq!(request_body_limit("/api/memory"), MAX_BODY);
        assert_eq!(request_body_limit("/api/skills"), MAX_BODY);
        assert_eq!(request_body_limit("/api/tools/search"), MAX_BODY);
        assert_eq!(request_body_limit("/api/piv"), 32 * 1024);
        assert_eq!(request_body_limit("/api/live/ephemeral"), 64 * 1024);
        assert_eq!(
            request_body_limit("/api/audio/transcriptions"),
            crate::ASR_BODY_LIMIT
        );
        assert_eq!(
            request_body_limit("/api/passkeys/register/start"),
            64 * 1024
        );
        let id = uuid::Uuid::new_v4();
        assert_eq!(
            request_body_limit(&format!("/api/passkeys/{id}/revoke/passkey/start")),
            64 * 1024
        );
        assert_eq!(
            request_body_limit(&format!("/api/conversations/{id}")),
            MAX_BODY
        );
        assert_eq!(
            request_body_limit(&format!("/api/conversations/{id}/bundle")),
            MAX_BODY
        );
        assert_eq!(request_body_limit("/api/conversations/not-a-uuid"), 4096);
        assert_eq!(
            request_body_limit(&format!("/api/conversations/{id}/extra")),
            4096
        );
    }
}
