//! Experimental TLS/QUIC configuration; not connected to the public API.
//! Hybrid key exchange protects the handshake only when negotiated. Certificate
//! authentication remains classical, and classical fallback is an explicit choice.
use rustls::{
    crypto::aws_lc_rs,
    pki_types::{CertificateDer, PrivateKeyDer},
};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyExchangePolicy {
    /// Prefer hybrid; permit X25519-only peers for interoperability.
    PreferHybrid,
    /// Reject peers that do not support X25519MLKEM768.
    RequireHybrid,
}

/// Construct a TLS 1.3-only server config for HTTP/3. No 0-RTT is accepted.
/// The caller is responsible for certificate provisioning, rotation, names,
/// authentication, rate limiting, and binding only to an authorized address.
pub fn h3_tls_config(
    certificates: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
    policy: KeyExchangePolicy,
) -> Result<rustls::ServerConfig, rustls::Error> {
    let mut provider = aws_lc_rs::default_provider();
    provider.kx_groups = match policy {
        KeyExchangePolicy::PreferHybrid => vec![
            aws_lc_rs::kx_group::X25519MLKEM768,
            aws_lc_rs::kx_group::X25519,
        ],
        KeyExchangePolicy::RequireHybrid => vec![aws_lc_rs::kx_group::X25519MLKEM768],
    };
    let mut config = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_no_client_auth()
        .with_single_cert(certificates, key)?;
    config.alpn_protocols = vec![b"h3".to_vec()];
    config.max_early_data_size = 0;
    Ok(config)
}

/// TLS 1.3-only TCP bootstrap for browsers. HTTP/3 is advertised separately
/// with Alt-Svc. Uses the same key-exchange policy and never permits 0-RTT.
pub fn tcp_tls_config(
    certificates: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
    policy: KeyExchangePolicy,
) -> Result<rustls::ServerConfig, rustls::Error> {
    let mut config = h3_tls_config(certificates, key, policy)?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(config)
}

/// Reject an absent, malformed or wrong-name leaf before opening a listener.
/// This checks only the DNS name, not trust, expiry, revocation or chain validity.
pub fn validate_network_certificate(
    certificates: &[CertificateDer<'static>],
) -> Result<(), rustls::Error> {
    let certificate = certificates
        .first()
        .ok_or_else(|| rustls::Error::General("missing certificate".into()))?;
    let parsed = rustls::server::ParsedCertificate::try_from(certificate)?;
    let name = rustls::pki_types::ServerName::try_from("chat.apich.org")
        .map_err(|_| rustls::Error::General("invalid server name".into()))?;
    rustls::client::verify_server_name(&parsed, &name)
}

/// Construct a TLS 1.3-only server config for HTTP/3 with optional PIV client-certificate verification.
pub fn h3_tls_config_with_piv(
    certificates: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
    policy: KeyExchangePolicy,
    piv_ca_certs: Vec<CertificateDer<'static>>,
) -> Result<rustls::ServerConfig, rustls::Error> {
    if piv_ca_certs.is_empty() {
        return h3_tls_config(certificates, key, policy);
    }
    let mut provider = aws_lc_rs::default_provider();
    provider.kx_groups = match policy {
        KeyExchangePolicy::PreferHybrid => vec![
            aws_lc_rs::kx_group::X25519MLKEM768,
            aws_lc_rs::kx_group::X25519,
        ],
        KeyExchangePolicy::RequireHybrid => vec![aws_lc_rs::kx_group::X25519MLKEM768],
    };
    let mut roots = rustls::RootCertStore::empty();
    for cert in piv_ca_certs {
        roots.add(cert)?;
    }
    let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
        Arc::new(roots),
        Arc::new(provider.clone()),
    )
    .allow_unauthenticated()
    .build()
    .map_err(|e| rustls::Error::General(format!("invalid PIV verifier: {e}")))?;
    let mut config = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_client_cert_verifier(verifier)
        .with_single_cert(certificates, key)?;
    config.alpn_protocols = vec![b"h3".to_vec()];
    config.max_early_data_size = 0;
    Ok(config)
}

/// TLS 1.3-only TCP bootstrap with optional PIV client-certificate verification.
pub fn tcp_tls_config_with_piv(
    certificates: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
    policy: KeyExchangePolicy,
    piv_ca_certs: Vec<CertificateDer<'static>>,
) -> Result<rustls::ServerConfig, rustls::Error> {
    let mut config = h3_tls_config_with_piv(certificates, key, policy, piv_ca_certs)?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(config)
}

/// Adapt the TLS config to Quinn without opening a network listener.
pub fn quic_server_config(
    certificates: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
    policy: KeyExchangePolicy,
) -> Result<quinn::ServerConfig, Box<dyn std::error::Error + Send + Sync>> {
    quic_server_config_with_piv(certificates, key, policy, Vec::new())
}

/// Adapt the TLS config (with optional PIV client-certificate verification) to Quinn.
pub fn quic_server_config_with_piv(
    certificates: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
    policy: KeyExchangePolicy,
    piv_ca_certs: Vec<CertificateDer<'static>>,
) -> Result<quinn::ServerConfig, Box<dyn std::error::Error + Send + Sync>> {
    let config = h3_tls_config_with_piv(certificates, key, policy, piv_ca_certs)?;
    let quic = quinn::crypto::rustls::QuicServerConfig::try_from(config)?;
    Ok(quinn::ServerConfig::with_crypto(Arc::new(quic)))
}
