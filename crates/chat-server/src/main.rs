//! Development entry point; no public binding or remote administration.
use base64::{Engine as _, engine::general_purpose::STANDARD};
use chat_auth::Registration;
use chat_budget::Ledger;
use chat_server::{AppState, gateway::Gateway, router};
use chat_store::Store;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
use sqlx::postgres::PgPoolOptions;
use std::{
    error::Error,
    net::{Ipv4Addr, SocketAddr},
};
use zeroize::Zeroizing;

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args().skip(1);
    let command = args.next().unwrap_or_default();
    if !matches!(
        command.as_str(),
        "migrate"
            | "invite"
            | "revoke-invite"
            | "purge-expired-pending"
            | "serve"
            | "serve-h3"
            | "serve-h3-network"
            | "budget-service"
            | "budget-user"
            | "budget-settle"
            | "budget-release"
            | "disable-user"
    ) {
        return Err(
            "usage: chat-server migrate|invite|revoke-invite|purge-expired-pending USER_UUID|serve|serve-h3|serve-h3-network|disable-user USER_UUID|budget-service MICROS|budget-user UUID MICROS|budget-settle REQUEST_UUID USER_UUID ACTUAL_MICROS|budget-release REQUEST_UUID USER_UUID"
                .into(),
        );
    }
    let argument_one = args.next();
    let argument_two = args.next();
    let argument_three = args.next();
    if args.next().is_some() {
        return Err("too many arguments".into());
    }
    let database = Zeroizing::new(std::env::var("CHAT_DATABASE_URL")?);
    let encoded = Zeroizing::new(std::env::var("CHAT_TOTP_KEY_BASE64")?);
    let decoded = Zeroizing::new(STANDARD.decode(encoded.as_bytes())?);
    let key: [u8; 32] = decoded
        .as_slice()
        .try_into()
        .map_err(|_| "TOTP key must be 32 bytes")?;
    let pool = PgPoolOptions::new()
        .max_connections(12)
        .connect(&database)
        .await?;
    let mut auth = Registration::new(pool.clone(), key);
    if matches!(command.as_str(), "serve" | "serve-h3" | "serve-h3-network") {
        if let Some(path) = std::env::var_os("CHAT_PASSWORD_BLOCKLIST_PATH") {
            let list =
                chat_auth::breached::BreachedPasswords::from_file(std::path::Path::new(&path))?;
            auth = auth.with_breached_passwords(list);
        } else if command == "serve-h3-network" {
            return Err("CHAT_PASSWORD_BLOCKLIST_PATH required for network mode".into());
        } else {
            eprintln!("development server: no offline breached-password list configured");
        }
    }
    match command.as_str() {
        "migrate" => {
            let data_key = read_data_key()?;
            if data_key == key {
                return Err("data and TOTP keys must differ".into());
            }
            if argument_one.is_some() || argument_two.is_some() || argument_three.is_some() {
                return Err("unexpected arguments".into());
            }
            auth.migrate().await?;
            Ledger::new(pool.clone()).migrate().await?;
            Store::new(pool.clone(), auth.clone(), data_key)
                .migrate()
                .await?;
        }
        "invite" => {
            if argument_one.is_some() || argument_two.is_some() || argument_three.is_some() {
                return Err("unexpected arguments".into());
            }
            let invite = auth.create_invite(86_400).await?;
            println!("{}", invite.as_str());
        }
        "revoke-invite" => {
            if argument_one.is_some() || argument_two.is_some() || argument_three.is_some() {
                return Err(
                    "revoke-invite reads the invite from standard input, not arguments".into(),
                );
            }
            use std::io::Read;
            let mut input = Zeroizing::new(Vec::new());
            std::io::stdin().lock().take(46).read_to_end(&mut input)?;
            if input.last() == Some(&b'\n') {
                input.pop();
                if input.last() == Some(&b'\r') {
                    input.pop();
                }
            }
            let invite = std::str::from_utf8(&input).map_err(|_| "invalid invite")?;
            if auth.revoke_invite(invite).await? {
                println!("invite revoked");
            } else {
                return Err(
                    "invite is unavailable (missing, expired, used, or already revoked)".into(),
                );
            }
        }
        "disable-user" => {
            if argument_two.is_some() || argument_three.is_some() {
                return Err("unexpected arguments".into());
            }
            let user = argument_one
                .ok_or("missing user ID")?
                .parse::<uuid::Uuid>()?;
            auth.disable_user(user).await?;
        }
        "purge-expired-pending" => {
            if argument_two.is_some() || argument_three.is_some() {
                return Err("unexpected arguments".into());
            }
            let user = argument_one
                .ok_or("missing user ID")?
                .parse::<uuid::Uuid>()?;
            if auth.purge_expired_pending(user).await? {
                println!("expired pending account removed");
            } else {
                return Err("account is missing, activated, disabled, or not expired".into());
            }
        }
        "budget-service" => {
            if argument_two.is_some() || argument_three.is_some() {
                return Err("unexpected arguments".into());
            }
            let limit = argument_one.ok_or("missing limit")?.parse::<i64>()?;
            Ledger::new(pool.clone()).set_service_limit(limit).await?;
        }
        "budget-user" => {
            if argument_three.is_some() {
                return Err("unexpected arguments".into());
            }
            let user = argument_one
                .ok_or("missing user ID")?
                .parse::<uuid::Uuid>()?;
            let limit = argument_two.ok_or("missing limit")?.parse::<i64>()?;
            Ledger::new(pool.clone())
                .set_user_limit(user, limit)
                .await?;
        }
        "budget-release" => {
            if argument_three.is_some() {
                return Err("unexpected arguments".into());
            }
            let request = argument_one
                .ok_or("missing request ID")?
                .parse::<uuid::Uuid>()?;
            let user = argument_two
                .ok_or("missing user ID")?
                .parse::<uuid::Uuid>()?;
            Ledger::new(pool.clone())
                .release_before_dispatch(request, user)
                .await?;
        }
        "budget-settle" => {
            let request = argument_one
                .ok_or("missing request ID")?
                .parse::<uuid::Uuid>()?;
            let user = argument_two
                .ok_or("missing user ID")?
                .parse::<uuid::Uuid>()?;
            let actual = argument_three
                .ok_or("missing confirmed cost")?
                .parse::<i64>()?;
            Ledger::new(pool.clone())
                .settle(request, user, actual)
                .await?;
        }
        "serve" | "serve-h3" | "serve-h3-network" => {
            if argument_one.is_some() || argument_two.is_some() || argument_three.is_some() {
                return Err("unexpected arguments".into());
            }
            let network = command == "serve-h3-network";
            if network {
                if std::env::var("CHAT_NETWORK_MODE").ok().as_deref() != Some("1") {
                    return Err(
                        "set CHAT_NETWORK_MODE=1 to enable experimental network mode".into(),
                    );
                }
                if std::env::var("CHAT_DEV_PASSKEYS").ok().as_deref() != Some("1") {
                    return Err("CHAT_DEV_PASSKEYS=1 required in network mode".into());
                }
            } else if std::env::var("CHAT_DEV_MODE").ok().as_deref() != Some("1") {
                return Err("serve is development-only; set CHAT_DEV_MODE=1".into());
            }
            let port = std::env::var("CHAT_PORT")
                .unwrap_or_else(|_| if network { "443" } else { "3001" }.into())
                .parse::<u16>()?;
            if port == 0 || (network && port != 443) {
                return Err(
                    "port must be nonzero; network mode requires 443 for the Passkey origin".into(),
                );
            }
            let data_key = read_data_key()?;
            if data_key == key {
                return Err("data and TOTP keys must differ".into());
            }
            let store = Store::new(pool.clone(), auth.clone(), data_key);
            let ledger = Ledger::new(pool.clone());
            let default_user_limit = match std::env::var("CHAT_DEFAULT_USER_LIMIT_MICROUSD") {
                Ok(raw) => Some(raw.parse::<i64>()?),
                Err(std::env::VarError::NotPresent) => {
                    if ledger.default_user_limit().await?.is_none() {
                        Some(20_000_000)
                    } else {
                        None
                    }
                }
                Err(err) => return Err(err.into()),
            };
            if let Some(limit) = default_user_limit {
                ledger.set_default_user_limit(limit).await?;
            }
            if let Ok(service_limit) = std::env::var("CHAT_DEFAULT_SERVICE_LIMIT_MICROUSD") {
                ledger
                    .set_service_limit(service_limit.parse::<i64>()?)
                    .await?;
            }
            let mut state = AppState::new(auth, port)
                .with_store(store.clone())
                .with_ledger(ledger.clone());
            if let Some(catalog_path) = std::env::var_os("CHAT_MODELS_PATH") {
                let catalog_path = std::path::PathBuf::from(catalog_path);
                let catalog = chat_core::Catalog::from_toml(
                    &read_bounded(&catalog_path, 512 * 1024)?,
                )?;
                state = state.with_catalog(catalog);
            }
            if std::env::var("CHAT_DEV_PASSKEYS").ok().as_deref() == Some("1") {
                let rp_id = std::env::var("CHAT_WEBAUTHN_RP_ID")
                    .unwrap_or_else(|_| "chat.apich.org".into());
                let origin = std::env::var("CHAT_WEBAUTHN_ORIGIN")
                    .unwrap_or_else(|_| "https://chat.apich.org".into());
                let registry = chat_auth::passkey_registry::PasskeyRegistry::new(
                    state.auth.clone(),
                    &rp_id,
                    &origin,
                )?;
                state = state.with_passkeys(registry);
                eprintln!(
                    "passkey API enabled (RP ID: {rp_id}); ensure origin matches deployed host"
                );
            }
            let mut _dream_worker = None;
            if std::env::var("CHAT_GATEWAY_ENABLED").ok().as_deref() == Some("1") {
                let catalog_path = std::path::PathBuf::from(
                    std::env::var_os("CHAT_MODELS_PATH").ok_or("CHAT_MODELS_PATH required")?,
                );
                if let Some(policy_path) = std::env::var_os("CHAT_GATEWAY_ROUTES_PATH") {
                    let policy_path = std::path::PathBuf::from(policy_path);
                    let gateways =
                        load_gateway_policy(&catalog_path, &policy_path, ledger.clone())?;
                    state = state.with_gateways(gateways);
                    #[cfg(unix)]
                    install_policy_reload(
                        state.gateway_registry().ok_or("gateway not initialized")?,
                        catalog_path.clone(),
                        policy_path,
                        ledger.clone(),
                    )?;
                } else {
                    let catalog =
                        chat_core::Catalog::from_toml(&read_bounded(&catalog_path, 512 * 1024)?)?;
                    let model_id = std::env::var("CHAT_GATEWAY_MODEL")?;
                    let model = catalog
                        .models
                        .get(&model_id)
                        .ok_or("gateway model not found")?
                        .clone();
                    let provider_key = Zeroizing::new(std::env::var("CHAT_GATEWAY_KEY")?);
                    let max_cost =
                        std::env::var("CHAT_GATEWAY_VERIFIED_MAX_MICROUSD")?.parse::<i64>()?;
                    let output_limit =
                        std::env::var("CHAT_GATEWAY_MAX_OUTPUT_TOKENS")?.parse::<u32>()?;
                    let gateway = Gateway::fixed(
                        ledger,
                        model,
                        provider_key.to_string(),
                        max_cost,
                        output_limit,
                    )?;
                    state = state.with_gateway(gateway);
                }
                if let Some(gateways) = state.gateway_registry() {
                    _dream_worker = Some(chat_server::dreaming::spawn_dreaming_worker(
                        store.clone(),
                        gateways,
                    ));
                }
                eprintln!(
                    "gateway enabled with automatic micro-USD settlement and background dreaming worker"
                );
            }
            let address = if network {
                let address: SocketAddr = std::env::var("CHAT_LISTEN_ADDR")?.parse()?;
                if address.port() != port || address.ip().is_loopback() {
                    return Err("network address must be non-loopback with CHAT_PORT".into());
                }
                address
            } else {
                SocketAddr::from((Ipv4Addr::LOCALHOST, port))
            };
            if command == "serve-h3" || network {
                let cert_path =
                    std::env::var_os("CHAT_H3_CERT_PEM").ok_or("CHAT_H3_CERT_PEM required")?;
                let key_path =
                    std::env::var_os("CHAT_H3_KEY_PEM").ok_or("CHAT_H3_KEY_PEM required")?;
                let certs =
                    CertificateDer::pem_file_iter(cert_path)?.collect::<Result<Vec<_>, _>>()?;
                let private_key = PrivateKeyDer::from_pem_file(key_path)?;
                if network {
                    chat_server::transport::validate_network_certificate(&certs)?;
                }
                let policy = match std::env::var("CHAT_H3_KEY_EXCHANGE").as_deref() {
                    Err(std::env::VarError::NotPresent) | Ok("require-hybrid") => {
                        chat_server::transport::KeyExchangePolicy::RequireHybrid
                    }
                    Ok("prefer-hybrid") if !network => {
                        chat_server::transport::KeyExchangePolicy::PreferHybrid
                    }
                    _ => {
                        return Err(
                            "CHAT_H3_KEY_EXCHANGE must be require-hybrid or prefer-hybrid".into(),
                        );
                    }
                };
                let piv_ca_certs = match std::env::var_os("CHAT_PIV_CA_PATH") {
                    Some(path) => CertificateDer::pem_file_iter(path)?
                        .collect::<Result<Vec<_>, _>>()?,
                    None => Vec::new(),
                };
                let tcp_tls = if network {
                    Some(chat_server::transport::tcp_tls_config_with_piv(
                        certs.clone(),
                        private_key.clone_key(),
                        policy,
                        piv_ca_certs.clone(),
                    )?)
                } else {
                    None
                };
                let config = chat_server::transport::quic_server_config_with_piv(
                    certs,
                    private_key,
                    policy,
                    piv_ca_certs,
                )
                .map_err(|error| -> Box<dyn Error> { error })?;
                let tcp = if network {
                    Some(tokio::net::TcpListener::bind(address).await?)
                } else {
                    None
                };
                let endpoint = quinn::Endpoint::server(config, address)?;
                if network {
                    let web_root = std::fs::canonicalize(
                        std::env::var_os("CHAT_WEB_ROOT").ok_or("CHAT_WEB_ROOT required")?,
                    )?;
                    if !web_root.is_dir() || !web_root.join("index.html").is_file() {
                        return Err(
                            "CHAT_WEB_ROOT must contain the trusted Web build index.html".into(),
                        );
                    }
                    state = state
                        .with_public_https_boundary()
                        .with_static_dir(web_root)?;
                    eprintln!(
                        "experimental direct HTTPS and HTTP/3 endpoint listening on {address}; not security audited"
                    );
                    let app = router(state);
                    let tcp = tcp.ok_or("missing TCP listener")?;
                    let tls = tcp_tls.ok_or("missing TCP TLS configuration")?;
                    tokio::select! {
                        result = chat_server::h3_loopback::serve_network(endpoint, app.clone()) => result?,
                        result = chat_server::https::serve(tcp, tls, app) => result?,
                    }
                } else {
                    eprintln!(
                        "experimental HTTP/3 development server listening on {address}; do not proxy publicly"
                    );
                    chat_server::h3_loopback::serve(endpoint, router(state)).await?;
                }
            } else {
                let listener = tokio::net::TcpListener::bind(address).await?;
                eprintln!(
                    "development server listening on loopback; HTTP without TLS; do not proxy publicly"
                );
                axum::serve(
                    listener,
                    router(state).into_make_service_with_connect_info::<SocketAddr>(),
                )
                .await?;
            }
        }
        _ => unreachable!(),
    }
    Ok(())
}

fn read_bounded(path: &std::path::Path, max: u64) -> Result<String, Box<dyn Error>> {
    use std::io::Read;
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(max + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max {
        return Err("configuration file too large".into());
    }
    Ok(String::from_utf8(bytes)?)
}
fn load_gateway_policy(
    catalog_path: &std::path::Path,
    policy_path: &std::path::Path,
    ledger: Ledger,
) -> Result<chat_server::gateway::GatewaySet, Box<dyn Error>> {
    let catalog = chat_core::Catalog::from_toml(&read_bounded(catalog_path, 512 * 1024)?)?;
    let policy = read_bounded(policy_path, 128 * 1024)?;
    Ok(chat_server::gateway::from_policy_toml(
        &policy,
        &catalog,
        ledger,
        |source| match source {
            chat_server::gateway::KeySource::Environment(name) => {
                std::env::var(name).ok().map(Zeroizing::new)
            }
            chat_server::gateway::KeySource::File(path) => read_key_file(path),
        },
    )?)
}

/// No symlinks, special files, other owners, or group/world access. Keeping
/// the open descriptor through validation avoids final-component races.
#[cfg(unix)]
fn read_key_file(path: &std::path::Path) -> Option<Zeroizing<String>> {
    use std::{
        io::Read,
        os::unix::{
            fs::PermissionsExt,
            fs::{MetadataExt, OpenOptionsExt},
        },
    };
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    // SAFETY: geteuid has no preconditions or memory effects.
    let current_uid = unsafe { libc::geteuid() };
    if !metadata.is_file()
        || metadata.uid() != current_uid
        || metadata.permissions().mode() & 0o077 != 0
    {
        return None;
    }
    let mut bytes = Zeroizing::new(Vec::new());
    file.take(4099).read_to_end(&mut bytes).ok()?;
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
        if bytes.last() == Some(&b'\r') {
            bytes.pop();
        }
    }
    if bytes.is_empty() || bytes.len() > 4096 || !bytes.iter().all(|b| (0x21..=0x7e).contains(b)) {
        return None;
    }
    Some(Zeroizing::new(std::str::from_utf8(&bytes).ok()?.to_owned()))
}

#[cfg(not(unix))]
fn read_key_file(_path: &std::path::Path) -> Option<Zeroizing<String>> {
    None
}

#[cfg(unix)]
fn install_policy_reload(
    registry: chat_server::gateway::GatewayRegistry,
    catalog_path: std::path::PathBuf,
    policy_path: std::path::PathBuf,
    ledger: Ledger,
) -> Result<(), Box<dyn Error>> {
    let mut signal = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?;
    tokio::spawn(async move {
        while signal.recv().await.is_some() {
            let catalog = catalog_path.clone();
            let policy = policy_path.clone();
            let ledger = ledger.clone();
            let candidate = tokio::task::spawn_blocking(move || {
                load_gateway_policy(&catalog, &policy, ledger).map_err(|_| ())
            })
            .await;
            let changed = match candidate {
                Ok(Ok(candidate)) => registry.replace(candidate).is_ok(),
                _ => false,
            };
            if changed {
                eprintln!(
                    "development gateway configuration reloaded; clients must refresh quotes"
                );
            } else {
                eprintln!("development gateway reload rejected; previous configuration retained");
            }
        }
    });
    Ok(())
}

fn read_data_key() -> Result<[u8; 32], Box<dyn Error>> {
    let encoded = Zeroizing::new(std::env::var("CHAT_DATA_KEY_BASE64")?);
    let decoded = Zeroizing::new(STANDARD.decode(encoded.as_bytes())?);
    Ok(decoded
        .as_slice()
        .try_into()
        .map_err(|_| "data key must be 32 bytes")?)
}

#[cfg(all(test, unix))]
mod key_file_tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn secret_files_require_owner_only_regular_files_and_bounded_content() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("secret");
        std::fs::write(&path, "test-key\r\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(read_key_file(&path).unwrap().as_str(), "test-key");
        let link = directory.path().join("link");
        symlink(&path, &link).unwrap();
        assert!(read_key_file(&link).is_none());
        assert!(read_key_file(directory.path()).is_none());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read_key_file(&path).is_none());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::write(&path, b"bad key\n").unwrap();
        assert!(read_key_file(&path).is_none());
        std::fs::write(&path, vec![b'a'; 4097]).unwrap();
        assert!(read_key_file(&path).is_none());
    }
}
