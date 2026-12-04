//! Loopback-only development API. Not a production TLS/HTTP3 server.
pub mod dreaming;
pub mod gateway;
pub mod h3_loopback;
pub mod https;
pub mod transport;
use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{ConnectInfo, DefaultBodyLimit, Path, Query, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, post, put},
};
use chat_auth::{Error as AuthError, Registration, passkey_registry::PasskeyRegistry};
use chat_budget::Ledger;
use chat_core::{
    Storage,
    conversation::{Conversation, MAX_IMPORT_BYTES},
};
use chat_store::{Error as StoreError, ShareOptions, Store};
use data_encoding::BASE32_NOPAD;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use uuid::Uuid;
use zeroize::Zeroizing;

#[derive(Clone)]
pub struct AppState {
    pub auth: Registration,
    pub port: u16,
    public_https: bool,
    static_dir: Option<std::path::PathBuf>,
    static_csp: Option<HeaderValue>,
    store: Option<Store>,
    ledger: Option<Ledger>,
    gateway: Option<gateway::GatewayRegistry>,
    catalog: Option<Arc<chat_core::Catalog>>,
    passkeys: Option<PasskeyRegistry>,
    limiter: Arc<Mutex<HashMap<IpAddr, RateWindow>>>,
}
struct RateWindow {
    last_activity: Instant,
    requests: VecDeque<Instant>,
    authentication_requests: VecDeque<Instant>,
    credential_requests: VecDeque<Instant>,
    static_requests: VecDeque<Instant>,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum RequestClass {
    General,
    Authentication,
    CredentialManagement,
    Static,
}
impl RateWindow {
    fn admit(&mut self, now: Instant, class: RequestClass) -> bool {
        while self
            .requests
            .front()
            .is_some_and(|then| now.duration_since(*then) >= Duration::from_secs(60))
        {
            self.requests.pop_front();
        }
        while self
            .authentication_requests
            .front()
            .is_some_and(|then| now.duration_since(*then) >= Duration::from_secs(60))
        {
            self.authentication_requests.pop_front();
        }
        while self
            .credential_requests
            .front()
            .is_some_and(|then| now.duration_since(*then) >= Duration::from_secs(60))
        {
            self.credential_requests.pop_front();
        }
        while self
            .static_requests
            .front()
            .is_some_and(|then| now.duration_since(*then) >= Duration::from_secs(60))
        {
            self.static_requests.pop_front();
        }
        if class == RequestClass::Static {
            if self.static_requests.len() >= 240 {
                return false;
            }
            self.static_requests.push_back(now);
            self.last_activity = now;
            return true;
        }
        if self.requests.len() >= 120
            || (class == RequestClass::Authentication && self.authentication_requests.len() >= 12)
            || (class == RequestClass::CredentialManagement && self.credential_requests.len() >= 12)
        {
            return false;
        }
        self.requests.push_back(now);
        self.last_activity = now;
        match class {
            RequestClass::Authentication => self.authentication_requests.push_back(now),
            RequestClass::CredentialManagement => self.credential_requests.push_back(now),
            RequestClass::General | RequestClass::Static => {}
        }
        true
    }
}
impl AppState {
    pub fn new(auth: Registration, port: u16) -> Self {
        Self {
            auth,
            port,
            public_https: false,
            static_dir: None,
            static_csp: None,
            store: None,
            ledger: None,
            gateway: None,
            catalog: None,
            passkeys: None,
            limiter: Arc::new(Mutex::new(HashMap::new())),
        }
    }
    pub fn with_catalog(mut self, catalog: chat_core::Catalog) -> Self {
        self.catalog = Some(Arc::new(catalog));
        self
    }
    /// Strict direct-HTTPS boundary for the fixed service origin. The actual
    /// transport must attach the private SecureTransport marker; plaintext or
    /// forwarded HTTP requests cannot opt into this boundary.
    pub fn with_public_https_boundary(mut self) -> Self {
        self.public_https = true;
        self
    }
    /// Static assets are operator-provided trusted build output, not uploads.
    pub fn with_static_dir(mut self, dir: std::path::PathBuf) -> Result<Self, String> {
        self.static_csp = Some(https::web_content_policy(&dir)?);
        self.static_dir = Some(dir);
        Ok(self)
    }
    pub fn with_passkeys(mut self, passkeys: PasskeyRegistry) -> Self {
        self.passkeys = Some(passkeys);
        self
    }
    pub fn with_gateway(mut self, gateway: gateway::Gateway) -> Self {
        self.gateway = Some(gateway::GatewayRegistry::new(
            gateway::GatewaySet::new(
                [(String::from("conversation"), gateway)]
                    .into_iter()
                    .collect(),
            )
            .expect("fixed conversation usage is valid"),
        ));
        self
    }
    pub fn with_gateways(mut self, gateways: gateway::GatewaySet) -> Self {
        self.gateway = Some(gateway::GatewayRegistry::new(gateways));
        self
    }
    pub fn gateway_registry(&self) -> Option<gateway::GatewayRegistry> {
        self.gateway.clone()
    }
    pub fn with_ledger(mut self, ledger: Ledger) -> Self {
        self.ledger = Some(ledger);
        self
    }
    pub fn with_store(mut self, store: Store) -> Self {
        self.store = Some(store);
        self
    }
}

pub(crate) const DEFAULT_BODY_LIMIT: usize = 4096;
pub(crate) const PASSKEY_BODY_LIMIT: usize = 64 * 1024;
pub(crate) const GATEWAY_BODY_LIMIT: usize = 128 * 1024;

pub fn router(state: AppState) -> Router {
    let passkey_routes = Router::new()
        .route("/api/mfa/passkey/start", post(initial_passkey_start))
        .route("/api/mfa/passkey/finish", post(initial_passkey_finish))
        .route(
            "/api/passkeys/add/passkey/verify/start",
            post(passkey_add_verify_start),
        )
        .route(
            "/api/passkeys/add/passkey/verify/finish",
            post(passkey_add_verify_finish),
        )
        .route(
            "/api/passkeys/add/passkey/register/start",
            post(passkey_add_register_start),
        )
        .route(
            "/api/passkeys/add/passkey/register/finish",
            post(passkey_add_register_finish),
        )
        .route(
            "/api/passkeys/register/start",
            post(passkey_registration_start),
        )
        .route(
            "/api/passkeys/register/finish",
            post(passkey_registration_finish),
        )
        .route("/api/passkeys", get(passkey_list))
        .route("/api/passkeys/{id}", delete(passkey_revoke))
        .route(
            "/api/passkeys/{id}/revoke/passkey/start",
            post(passkey_revoke_start),
        )
        .route(
            "/api/passkeys/{id}/revoke/passkey/finish",
            post(passkey_revoke_finish),
        )
        .route("/api/login/passkey/start", post(passkey_login_start))
        .route("/api/login/passkey/finish", post(passkey_login_finish))
        .layer(DefaultBodyLimit::max(PASSKEY_BODY_LIMIT));
    let gateway_routes = Router::new()
        .route("/api/generate", post(generate))
        .route("/api/generate/stream", post(generate_stream))
        .layer(DefaultBodyLimit::max(GATEWAY_BODY_LIMIT));
    let audio_gateway_routes = Router::new()
        .route("/api/audio/transcriptions", post(transcribe_audio))
        .layer(DefaultBodyLimit::max(ASR_BODY_LIMIT));
    let image_gateway_routes = Router::new()
        .route("/api/generate/images", post(generate_images))
        .layer(DefaultBodyLimit::max(MAX_IMPORT_BYTES + 65_536));
    let tool_gateway_routes = Router::new()
        .route("/api/tools/search", post(tool_search))
        .route("/api/tools/fetch", post(tool_fetch))
        .route("/api/tools/tts", post(tool_tts))
        .route("/api/tools/image-gen", post(tool_image_gen))
        .route("/api/tools/ocr", post(tool_ocr))
        .layer(DefaultBodyLimit::max(MAX_IMPORT_BYTES + 65_536));
    let piv_routes = Router::new()
        .route("/api/piv", get(list_piv).post(enroll_piv))
        .route("/api/piv/{id}", delete(revoke_piv))
        .layer(DefaultBodyLimit::max(32 * 1024));
    let live_routes = Router::new()
        .route("/api/live/models", get(live_models))
        .route("/api/live/ephemeral", post(live_ephemeral))
        .layer(DefaultBodyLimit::max(64 * 1024));
    let data_routes = Router::new()
        .route(
            "/api/conversations/{id}",
            get(get_conversation)
                .put(save_conversation)
                .delete(delete_conversation),
        )
        .route(
            "/api/conversations/{id}/bundle",
            get(get_conversation_bundle).put(save_conversation_bundle),
        )
        .route(
            "/api/memory",
            get(get_memory).put(save_memory).delete(delete_memory),
        )
        .route("/api/memory/dream", post(trigger_dream))
        .route("/api/memory/dream/status", get(dream_status))
        .route("/api/memory/dream/config", put(update_dream_config))
        .route(
            "/api/skills",
            get(get_skills).put(save_skills).delete(delete_skills),
        )
        .layer(DefaultBodyLimit::max(MAX_IMPORT_BYTES + 65_536));
    let static_dir = state.static_dir.clone();
    let app = Router::new()
        .route("/health", get(health))
        .route("/api/register", post(register))
        .route("/api/mfa/totp/start", post(start_totp))
        .route("/api/mfa/totp/confirm", post(confirm_totp))
        .route("/api/mfa/totp/enroll", post(enroll_active_totp))
        .route("/api/mfa/totp/enroll/confirm", post(confirm_active_totp))
        .route("/api/login/password", post(login_password))
        .route("/api/login/totp", post(login_totp))
        .route("/api/account", get(account))
        .route("/api/budget", get(budget))
        .route("/api/budget/pending", get(pending_budget))
        .route("/api/catalog", get(gateway_catalog))
        .route("/api/model", get(gateway_model))
        .route("/api/models", get(gateway_models))
        .route("/api/audio/models", get(audio_models))
        .route("/api/tools/models", get(tool_models))
        .route(
            "/api/generation/pending/{conversation}/{leaf}",
            get(pending_generation),
        )
        .route("/api/sessions", get(list_sessions))
        .route("/api/sessions/rotate", post(rotate_session))
        .route("/api/security-events", get(security_events))
        .route("/api/sessions/{id}", delete(revoke_session))
        .route("/api/login/piv", post(login_piv))
        .route("/api/conversations", get(list_conversations))
        .route("/api/shares", post(create_share).get(list_shares))
        .route("/api/shares/open", post(open_share))
        .route("/api/shares/open-bundle", post(open_share_bundle))
        .route("/api/shares/{id}", delete(revoke_share))
        .layer(DefaultBodyLimit::max(DEFAULT_BODY_LIMIT))
        .merge(data_routes)
        .merge(piv_routes)
        .merge(live_routes)
        .merge(gateway_routes)
        .merge(image_gateway_routes)
        .merge(audio_gateway_routes)
        .merge(tool_gateway_routes)
        .merge(passkey_routes)
        .with_state(state.clone());
    let app = if let Some(dir) = static_dir {
        app.fallback_service(tower_http::services::ServeDir::new(dir))
    } else {
        app
    };
    app.layer(middleware::from_fn_with_state(state, boundary))
}

fn request_class(method: &axum::http::Method, path: &str) -> RequestClass {
    if (*method == axum::http::Method::POST || *method == axum::http::Method::DELETE)
        && (path.starts_with("/api/passkeys/")
            || path == "/api/piv"
            || path.starts_with("/api/piv/")
            || path.starts_with("/api/mfa/totp/enroll"))
    {
        return RequestClass::CredentialManagement;
    }
    if *method == axum::http::Method::POST
        && (matches!(
            path,
            "/api/register"
                | "/api/mfa/totp/start"
                | "/api/mfa/totp/confirm"
                | "/api/login/password"
                | "/api/login/totp"
                | "/api/login/piv"
        ) || path.starts_with("/api/login/passkey/")
            || path.starts_with("/api/mfa/passkey/"))
    {
        RequestClass::Authentication
    } else {
        RequestClass::General
    }
}

/// Ignore forwarded IP headers. Accept only the actual loopback listener host
/// and same-origin browser requests to reduce DNS rebinding / cross-site abuse.
async fn boundary(State(state): State<AppState>, request: Request<Body>, next: Next) -> Response {
    let mut hosts = request.headers().get_all(header::HOST).iter();
    let host = hosts.next().and_then(|value| value.to_str().ok());
    let secure = request
        .extensions()
        .get::<h3_loopback::SecureTransport>()
        .is_some();
    let valid_host = hosts.next().is_none()
        && host.is_some_and(|host| {
            if state.public_https {
                secure
                    && if state.port == 443 {
                        host == "chat.apich.org" || host == "chat.apich.org:443"
                    } else {
                        host == format!("chat.apich.org:{}", state.port)
                    }
            } else {
                host == format!("127.0.0.1:{}", state.port)
                    || host == format!("localhost:{}", state.port)
            }
        });
    let mut origins = request.headers().get_all(header::ORIGIN).iter();
    let origin_ok = match origins.next() {
        None => true,
        Some(value) => {
            origins.next().is_none()
                && host.is_some_and(|host| {
                    let scheme = if request
                        .extensions()
                        .get::<h3_loopback::SecureTransport>()
                        .is_some()
                    {
                        "https"
                    } else {
                        "http"
                    };
                    value.to_str().is_ok_and(|origin| {
                        if state.public_https {
                            origin == "https://chat.apich.org"
                        } else {
                            origin == format!("{scheme}://{host}")
                        }
                    })
                })
        }
    };
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|peer| peer.0.ip());
    let is_static = state.public_https
        && state.static_dir.is_some()
        && matches!(
            *request.method(),
            axum::http::Method::GET | axum::http::Method::HEAD
        )
        && request.uri().path() != "/health"
        && !request.uri().path().starts_with("/api/");
    let class = if is_static {
        RequestClass::Static
    } else {
        request_class(request.method(), request.uri().path())
    };
    let allowed = valid_host
        && origin_ok
        && peer.is_some_and(|ip| {
            if !state.public_https && !ip.is_loopback() {
                return false;
            }
            let Ok(mut slots) = state.limiter.lock() else {
                return false;
            };
            let now = Instant::now();
            slots.retain(|_, window| {
                now.duration_since(window.last_activity) < Duration::from_secs(60)
            });
            if !slots.contains_key(&ip) && slots.len() >= 4096 {
                return false;
            }
            let bucket = slots.entry(ip).or_insert(RateWindow {
                last_activity: now,
                requests: VecDeque::new(),
                authentication_requests: VecDeque::new(),
                credential_requests: VecDeque::new(),
                static_requests: VecDeque::new(),
            });
            bucket.admit(now, class)
        });
    let mut response = if !valid_host || !origin_ok {
        StatusCode::FORBIDDEN.into_response()
    } else if !allowed {
        StatusCode::TOO_MANY_REQUESTS.into_response()
    } else {
        next.run(request).await
    };
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    let policy = if is_static {
        state.static_csp.clone().unwrap_or_else(|| {
            HeaderValue::from_static("default-src 'none'; frame-ancestors 'none'")
        })
    } else {
        HeaderValue::from_static("default-src 'none'; frame-ancestors 'none'")
    };
    response
        .headers_mut()
        .insert(header::CONTENT_SECURITY_POLICY, policy);
    if state.public_https && secure {
        response.headers_mut().insert(
            header::ALT_SVC,
            HeaderValue::from_static("h3=\":443\"; ma=3600"),
        );
        response.headers_mut().insert(
            header::STRICT_TRANSPORT_SECURITY,
            HeaderValue::from_static("max-age=31536000"),
        );
    }
    response
}
async fn health() -> Json<Value> {
    Json(json!({"status":"development"}))
}
fn failure(error: AuthError) -> StatusCode {
    match error {
        AuthError::InvalidInput => StatusCode::BAD_REQUEST,
        AuthError::Busy => StatusCode::SERVICE_UNAVAILABLE,
        AuthError::Database | AuthError::Crypto | AuthError::Entropy => {
            StatusCode::INTERNAL_SERVER_ERROR
        }
        _ => StatusCode::UNAUTHORIZED,
    }
}
fn bearer(headers: &HeaderMap) -> Result<&str, StatusCode> {
    let mut entries = headers.get_all(header::AUTHORIZATION).iter();
    let value = entries
        .next()
        .and_then(|v| v.to_str().ok())
        .ok_or(StatusCode::UNAUTHORIZED)?;
    if entries.next().is_some() {
        return Err(StatusCode::UNAUTHORIZED);
    }
    value
        .strip_prefix("Bearer ")
        .filter(|v| !v.is_empty())
        .ok_or(StatusCode::UNAUTHORIZED)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Register {
    invite: String,
    username: String,
    password: String,
}
async fn register(
    State(state): State<AppState>,
    Json(body): Json<Register>,
) -> Result<Json<Value>, StatusCode> {
    let invite = Zeroizing::new(body.invite);
    let password = Zeroizing::new(body.password);
    let pending = state
        .auth
        .register(&invite, &body.username, &password)
        .await
        .map_err(failure)?;
    Ok(Json(
        json!({"user_id":pending.user_id, "enrollment_token":pending.enrollment_token.as_str()}),
    ))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Enroll {
    user_id: Uuid,
    enrollment_token: String,
}
async fn start_totp(
    State(state): State<AppState>,
    Json(body): Json<Enroll>,
) -> Result<Json<Value>, StatusCode> {
    let token = Zeroizing::new(body.enrollment_token);
    let secret = state
        .auth
        .start_totp(body.user_id, &token)
        .await
        .map_err(failure)?;
    Ok(Json(
        json!({"secret_base32":BASE32_NOPAD.encode(secret.as_ref()),"algorithm":"SHA512","digits":8,"period":30}),
    ))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Confirm {
    user_id: Uuid,
    enrollment_token: String,
    code: String,
}
async fn confirm_totp(
    State(state): State<AppState>,
    Json(body): Json<Confirm>,
) -> Result<StatusCode, StatusCode> {
    let token = Zeroizing::new(body.enrollment_token);
    let code = Zeroizing::new(body.code);
    state
        .auth
        .confirm_totp(body.user_id, &token, &code)
        .await
        .map_err(failure)?;
    Ok(StatusCode::NO_CONTENT)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Login {
    username: String,
    password: String,
}
async fn login_password(
    State(state): State<AppState>,
    Json(body): Json<Login>,
) -> Result<Json<Value>, StatusCode> {
    let password = Zeroizing::new(body.password);
    let challenge = state
        .auth
        .begin_login(&body.username, &password)
        .await
        .map_err(failure)?;
    Ok(Json(json!({"challenge":challenge.as_str()})))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LoginTotp {
    challenge: String,
    code: String,
    device_label: String,
}
async fn login_totp(
    State(state): State<AppState>,
    Json(body): Json<LoginTotp>,
) -> Result<Json<Value>, StatusCode> {
    let challenge = Zeroizing::new(body.challenge);
    let code = Zeroizing::new(body.code);
    let session = state
        .auth
        .finish_login(&challenge, &code, &body.device_label)
        .await
        .map_err(failure)?;
    Ok(Json(
        json!({"session_id":session.id, "session_token":session.token.as_str()}),
    ))
}

async fn enroll_active_totp(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    let token = bearer(&headers)?;
    let secret = state
        .auth
        .enroll_totp_for_active_user(token)
        .await
        .map_err(|e| match e {
            AuthError::EnrollmentUnavailable => StatusCode::CONFLICT,
            other => failure(other),
        })?;
    Ok(Json(json!({
        "secret_base32": BASE32_NOPAD.encode(secret.as_ref()),
        "algorithm": "SHA512",
        "digits": 8,
        "period": 30
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfirmActiveTotp {
    code: String,
}

async fn confirm_active_totp(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<ConfirmActiveTotp>,
) -> Result<StatusCode, StatusCode> {
    let token = bearer(&headers)?;
    let code = Zeroizing::new(body.code);
    state
        .auth
        .verify_active_totp(token, &code)
        .await
        .map_err(failure)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LoginPiv {
    device_label: String,
    #[serde(default)]
    username: Option<String>,
}

async fn login_piv(
    State(state): State<AppState>,
    extensions: axum::http::Extensions,
    Json(body): Json<LoginPiv>,
) -> Result<Json<Value>, StatusCode> {
    if body.username.as_deref().is_some_and(|u| u.len() > 128) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let cert = extensions
        .get::<crate::https::VerifiedPeerCert>()
        .ok_or(StatusCode::UNAUTHORIZED)?;
    let session = state
        .auth
        .login_with_piv(&cert.0, &body.device_label)
        .await
        .map_err(failure)?;
    Ok(Json(
        json!({"session_id":session.id, "session_token":session.token.as_str()}),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EnrollPiv {
    label: String,
    #[serde(default)]
    subject_cn: Option<String>,
    #[serde(default)]
    cert_der_base64: Option<String>,
    #[serde(default)]
    totp_code: Option<String>,
}

async fn enroll_piv(
    State(state): State<AppState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Json(body): Json<EnrollPiv>,
) -> Result<Json<Value>, StatusCode> {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    let token = bearer(&headers)?;
    let (_session_id, user_id) = state.auth.authenticate_session(&token).await.map_err(failure)?;
    let peer_cert = extensions
        .get::<crate::https::VerifiedPeerCert>()
        .map(|c| c.0.as_slice());
    let decoded_cert;
    let cert_der = match (body.cert_der_base64.as_deref(), peer_cert) {
        (Some(b64), _) => {
            decoded_cert = STANDARD
                .decode(b64.as_bytes())
                .map_err(|_| StatusCode::BAD_REQUEST)?;
            decoded_cert.as_slice()
        }
        (None, Some(peer)) => peer,
        (None, None) => return Err(StatusCode::BAD_REQUEST),
    };
    let parsed_cn = chat_auth::piv::parse_certificate(cert_der)
        .map_err(|_| StatusCode::BAD_REQUEST)?
        .subject_cn;
    let subject_cn = body.subject_cn.as_deref().or(parsed_cn.as_deref());
    let totp = body.totp_code.map(Zeroizing::new);
    let result = match (totp.as_deref(), peer_cert) {
        (Some(code), Some(peer)) => {
            chat_auth::piv::enroll_credential_verified(
                state.auth.pool(),
                user_id,
                &body.label,
                subject_cn,
                cert_der,
                state.auth.piv_totp_and_mtls_verification(code.as_str(), peer),
                None,
            )
            .await
        }
        (Some(code), None) => {
            chat_auth::piv::enroll_credential_verified(
                state.auth.pool(),
                user_id,
                &body.label,
                subject_cn,
                cert_der,
                state.auth.piv_totp_verification(code.as_str()),
                None,
            )
            .await
        }
        (None, Some(peer)) => {
            chat_auth::piv::enroll_credential_verified(
                state.auth.pool(),
                user_id,
                &body.label,
                subject_cn,
                cert_der,
                chat_auth::piv::PivVerification::LiveMtls { peer_cert_der: peer },
                None,
            )
            .await
        }
        (None, None) => {
            chat_auth::piv::enroll_credential(
                state.auth.pool(),
                user_id,
                &body.label,
                subject_cn.ok_or(StatusCode::BAD_REQUEST)?,
                cert_der,
            )
            .await
        }
    };
    let id = result.map_err(|e| match e {
        chat_auth::piv::PivError::InvalidCertificate | chat_auth::piv::PivError::InvalidInput => {
            StatusCode::BAD_REQUEST
        }
        chat_auth::piv::PivError::AlreadyEnrolled => StatusCode::CONFLICT,
        chat_auth::piv::PivError::Unauthorized => StatusCode::UNAUTHORIZED,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    })?;
    Ok(Json(json!({"id": id})))
}

async fn list_piv(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    let token = bearer(&headers)?;
    let (_session_id, user_id) = state.auth.authenticate_session(&token).await.map_err(failure)?;
    let items = chat_auth::piv::list_credentials(state.auth.pool(), user_id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(json!({
        "credentials": items.into_iter().map(|c| json!({
            "id": c.id,
            "label": c.label,
            "subject_cn": c.subject_cn,
            "active": c.active,
        })).collect::<Vec<_>>()
    })))
}

async fn revoke_piv(
    State(state): State<AppState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    axum::extract::Path(id): axum::extract::Path<Uuid>,
) -> Result<StatusCode, StatusCode> {
    let token = bearer(&headers)?;
    let (_session_id, user_id) = state.auth.authenticate_session(&token).await.map_err(failure)?;
    let peer_cert = extensions
        .get::<crate::https::VerifiedPeerCert>()
        .map(|c| c.0.as_slice());
    let res = if let Some(peer) = peer_cert {
        chat_auth::piv::revoke_credential_verified(
            state.auth.pool(),
            user_id,
            id,
            chat_auth::piv::PivVerification::LiveMtls { peer_cert_der: peer },
        )
        .await
    } else {
        chat_auth::piv::revoke_credential(state.auth.pool(), user_id, id).await
    };
    res.map_err(|e| match e {
        chat_auth::piv::PivError::NotFound => StatusCode::NOT_FOUND,
        chat_auth::piv::PivError::Unauthorized => StatusCode::UNAUTHORIZED,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    })?;
    Ok(StatusCode::NO_CONTENT)
}
fn passkeys(state: &AppState) -> Result<&PasskeyRegistry, StatusCode> {
    state
        .passkeys
        .as_ref()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PasskeyStepUp {
    code: String,
}
async fn passkey_registration_start(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<PasskeyStepUp>,
) -> Result<Json<Value>, StatusCode> {
    let code = Zeroizing::new(body.code);
    let (options, ceremony) = passkeys(&state)?
        .start_registration(bearer(&headers)?, &code)
        .await
        .map_err(failure)?;
    Ok(Json(
        json!({"options":options,"ceremony":ceremony.as_str()}),
    ))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InitialPasskeyStart {
    user_id: Uuid,
    enrollment_token: String,
}
async fn initial_passkey_start(
    State(state): State<AppState>,
    Json(body): Json<InitialPasskeyStart>,
) -> Result<Json<Value>, StatusCode> {
    let token = Zeroizing::new(body.enrollment_token);
    let (options, ceremony) = passkeys(&state)?
        .start_initial_registration(body.user_id, &token)
        .await
        .map_err(failure)?;
    Ok(Json(
        json!({"options":options,"ceremony":ceremony.as_str()}),
    ))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InitialPasskeyFinish {
    user_id: Uuid,
    enrollment_token: String,
    ceremony: String,
    credential: Value,
    label: String,
}
async fn initial_passkey_finish(
    State(state): State<AppState>,
    Json(body): Json<InitialPasskeyFinish>,
) -> Result<Json<Value>, StatusCode> {
    let token = Zeroizing::new(body.enrollment_token);
    let ceremony = Zeroizing::new(body.ceremony);
    let credential =
        serde_json::from_value(body.credential).map_err(|_| StatusCode::BAD_REQUEST)?;
    let id = passkeys(&state)?
        .finish_initial_registration(body.user_id, &token, &ceremony, &credential, &body.label)
        .await
        .map_err(failure)?;
    Ok(Json(json!({"id":id})))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PasskeyRegistrationFinish {
    ceremony: String,
    credential: Value,
    label: String,
}
async fn passkey_registration_finish(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<PasskeyRegistrationFinish>,
) -> Result<Json<Value>, StatusCode> {
    let ceremony = Zeroizing::new(body.ceremony);
    let credential =
        serde_json::from_value(body.credential).map_err(|_| StatusCode::BAD_REQUEST)?;
    let id = passkeys(&state)?
        .finish_registration(bearer(&headers)?, &ceremony, &credential, &body.label)
        .await
        .map_err(failure)?;
    Ok(Json(json!({"id":id})))
}
async fn passkey_list(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    let keys = passkeys(&state)?
        .list(bearer(&headers)?)
        .await
        .map_err(failure)?;
    Ok(Json(
        json!({"passkeys":keys.into_iter().map(|key| json!({"id":key.id,"label":key.label,"created_unix":key.created_unix})).collect::<Vec<_>>()}),
    ))
}
async fn passkey_revoke(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<PasskeyStepUp>,
) -> Result<StatusCode, StatusCode> {
    let code = Zeroizing::new(body.code);
    passkeys(&state)?
        .revoke(bearer(&headers)?, &code, id)
        .await
        .map_err(failure)?;
    Ok(StatusCode::NO_CONTENT)
}
async fn passkey_revoke_start(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, StatusCode> {
    let (options, ceremony) = passkeys(&state)?
        .start_passkey_revoke(bearer(&headers)?, id)
        .await
        .map_err(failure)?;
    Ok(Json(
        json!({"options":options,"ceremony":ceremony.as_str()}),
    ))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PasskeyAssertion {
    ceremony: String,
    credential: Value,
}
async fn passkey_add_verify_start(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    let (options, ceremony) = passkeys(&state)?
        .start_passkey_add_verification(bearer(&headers)?)
        .await
        .map_err(failure)?;
    Ok(Json(
        json!({"options":options,"ceremony":ceremony.as_str()}),
    ))
}
async fn passkey_add_verify_finish(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<PasskeyAssertion>,
) -> Result<Json<Value>, StatusCode> {
    let ceremony = Zeroizing::new(body.ceremony);
    let credential =
        serde_json::from_value(body.credential).map_err(|_| StatusCode::BAD_REQUEST)?;
    let grant = passkeys(&state)?
        .finish_passkey_add_verification(bearer(&headers)?, &ceremony, &credential)
        .await
        .map_err(failure)?;
    Ok(Json(json!({"grant":grant.as_str()})))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PasskeyAddGrant {
    grant: String,
}
async fn passkey_add_register_start(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<PasskeyAddGrant>,
) -> Result<Json<Value>, StatusCode> {
    let grant = Zeroizing::new(body.grant);
    let (options, ceremony) = passkeys(&state)?
        .start_passkey_add_registration(bearer(&headers)?, &grant)
        .await
        .map_err(failure)?;
    Ok(Json(
        json!({"options":options,"ceremony":ceremony.as_str()}),
    ))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PasskeyAddFinish {
    grant: String,
    ceremony: String,
    credential: Value,
    label: String,
}
async fn passkey_add_register_finish(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<PasskeyAddFinish>,
) -> Result<Json<Value>, StatusCode> {
    let grant = Zeroizing::new(body.grant);
    let ceremony = Zeroizing::new(body.ceremony);
    let credential =
        serde_json::from_value(body.credential).map_err(|_| StatusCode::BAD_REQUEST)?;
    let id = passkeys(&state)?
        .finish_passkey_add_registration(
            bearer(&headers)?,
            &grant,
            &ceremony,
            &credential,
            &body.label,
        )
        .await
        .map_err(failure)?;
    Ok(Json(json!({"id":id})))
}
async fn passkey_revoke_finish(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<PasskeyAssertion>,
) -> Result<StatusCode, StatusCode> {
    let ceremony = Zeroizing::new(body.ceremony);
    let credential =
        serde_json::from_value(body.credential).map_err(|_| StatusCode::BAD_REQUEST)?;
    passkeys(&state)?
        .finish_passkey_revoke(bearer(&headers)?, id, &ceremony, &credential)
        .await
        .map_err(failure)?;
    Ok(StatusCode::NO_CONTENT)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PasskeyLoginStart {
    challenge: String,
}
async fn passkey_login_start(
    State(state): State<AppState>,
    Json(body): Json<PasskeyLoginStart>,
) -> Result<Json<Value>, StatusCode> {
    let challenge = Zeroizing::new(body.challenge);
    let (options, ceremony) = passkeys(&state)?
        .start_login(&challenge)
        .await
        .map_err(failure)?;
    Ok(Json(
        json!({"options":options,"ceremony":ceremony.as_str()}),
    ))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PasskeyLoginFinish {
    challenge: String,
    ceremony: String,
    credential: Value,
    device_label: String,
}
async fn passkey_login_finish(
    State(state): State<AppState>,
    Json(body): Json<PasskeyLoginFinish>,
) -> Result<Json<Value>, StatusCode> {
    let challenge = Zeroizing::new(body.challenge);
    let ceremony = Zeroizing::new(body.ceremony);
    let credential =
        serde_json::from_value(body.credential).map_err(|_| StatusCode::BAD_REQUEST)?;
    let session = passkeys(&state)?
        .finish_login(&challenge, &ceremony, &credential, &body.device_label)
        .await
        .map_err(failure)?;
    Ok(Json(
        json!({"session_id":session.id,"session_token":session.token.as_str()}),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PendingQuery {
    after: Option<Uuid>,
}
async fn pending_budget(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<PendingQuery>,
) -> Result<Json<Value>, StatusCode> {
    let (_, user_id) = state
        .auth
        .authenticate_session(bearer(&headers)?)
        .await
        .map_err(failure)?;
    let page = state
        .ledger
        .as_ref()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?
        .pending_page(user_id, query.after)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(Json(
        json!({"items":page.items.into_iter().map(|item| json!({"request_id":item.request_id,"conversation_id":item.conversation_id,"leaf_id":item.leaf_id,"state":item.state,"reserved_microusd":item.reserved_microusd,"created_unix":item.created_unix})).collect::<Vec<_>>(),"next":page.next}),
    ))
}
async fn pending_generation(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((conversation, leaf)): Path<(Uuid, Uuid)>,
) -> Result<Json<Value>, StatusCode> {
    let (_, user_id) = state
        .auth
        .authenticate_session(bearer(&headers)?)
        .await
        .map_err(failure)?;
    let ledger = state
        .ledger
        .as_ref()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let pending = ledger
        .pending_for_prompt(user_id, conversation, leaf)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(Json(json!({"request_id": pending})))
}
async fn gateway_catalog(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    state
        .auth
        .authenticate_session(bearer(&headers)?)
        .await
        .map_err(failure)?;
    let snapshot = state
        .gateway
        .as_ref()
        .and_then(|g| g.snapshot().ok());
    let catalog = state
        .catalog
        .as_deref()
        .or_else(|| snapshot.as_ref().and_then(|s| s.catalog()))
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let models: Vec<Value> = catalog
        .models
        .iter()
        .map(|(id, m)| {
            json!({
                "id": id,
                "name": m.name,
                "provider": m.provider,
                "model_id": m.model_id,
                "kind": m.kind,
                "protocol": m.protocol,
                "capabilities": m.capabilities,
                "input": m.input,
                "output": m.output,
                "documentation": m.documentation,
                "pricing": m.pricing,
            })
        })
        .collect();
    Ok(Json(json!({
        "models": models,
        "routes": catalog.routes,
    })))
}

async fn gateway_model(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    state
        .auth
        .authenticate_session(bearer(&headers)?)
        .await
        .map_err(failure)?;
    let gateways = state
        .gateway
        .as_ref()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?
        .snapshot()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let gateway = gateways
        .get("conversation")
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(Json(
        json!({"name":gateway.model_name(),"model_id":gateway.model_id(),"quote_id":gateway.quote_id(),"reservation_microusd":gateway.max_cost(),"settlement":"auto","accepts_images":gateway.accepts_images(),"accepts_modalities":gateway.accepts_modalities()}),
    ))
}
async fn gateway_models(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    state
        .auth
        .authenticate_session(bearer(&headers)?)
        .await
        .map_err(failure)?;
    let gateways = state
        .gateway
        .as_ref()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?
        .snapshot()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(Json(
        json!({"usages":gateways.iter().map(|(usage, gateway)| json!({"usage":usage, "capability":"chat", "name":gateway.model_name(), "model_id":gateway.model_id(), "quote_id":gateway.quote_id(), "reservation_microusd":gateway.max_cost(), "settlement":"auto", "accepts_images":gateway.accepts_images(), "accepts_modalities":gateway.accepts_modalities()})).collect::<Vec<_>>()}),
    ))
}
pub const ASR_BODY_LIMIT: usize = 25_000_000 + 65_548;
async fn audio_models(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    state
        .auth
        .authenticate_session(bearer(&headers)?)
        .await
        .map_err(failure)?;
    let gateways = state
        .gateway
        .as_ref()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?
        .snapshot()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(Json(
        json!({"usages":gateways.asr_iter().map(|(usage, gateway)| json!({"usage":usage, "capability":"asr", "name":gateway.model_name(), "model_id":gateway.model_id(), "protocol":gateway.protocol(), "quote_id":gateway.quote_id(), "reservation_microusd":gateway.max_cost(), "settlement":"auto"})).collect::<Vec<_>>()}),
    ))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TranscribeMetadata {
    usage: String,
    request_id: Uuid,
    expected_model_id: String,
    expected_quote_id: Uuid,
    expected_reservation_microusd: i64,
    options: gateway::AsrOptions,
}
/// CHATASR1, little-endian metadata length, JSON metadata and audio bytes.
async fn transcribe_audio(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, StatusCode> {
    let token = bearer(&headers)?;
    state
        .auth
        .authenticate_session(token)
        .await
        .map_err(failure)?;
    if headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        != Some("application/octet-stream")
        || body.len() < 13
        || &body[..8] != b"CHATASR1"
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    let length = u32::from_le_bytes(
        body[8..12]
            .try_into()
            .map_err(|_| StatusCode::BAD_REQUEST)?,
    ) as usize;
    let end = 12usize
        .checked_add(length)
        .filter(|end| length <= 65_536 && *end < body.len())
        .ok_or(StatusCode::BAD_REQUEST)?;
    let metadata: TranscribeMetadata =
        serde_json::from_slice(&body[12..end]).map_err(|_| StatusCode::BAD_REQUEST)?;
    let gateways = state
        .gateway
        .as_ref()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?
        .snapshot()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let gateway = gateways.asr(&metadata.usage).ok_or(StatusCode::NOT_FOUND)?;
    if metadata.expected_quote_id != gateway.quote_id()
        || metadata.expected_model_id != gateway.model_id()
        || metadata.expected_reservation_microusd != gateway.max_cost()
    {
        return Err(StatusCode::CONFLICT);
    }
    let audio = Zeroizing::new(body[end..].to_vec());
    let result = gateway
        .run(
            (&state.auth, token),
            metadata.request_id,
            audio,
            metadata.options,
        )
        .await
        .map_err(gateway_error)?;
    Ok(Json(
        json!({"request_id":metadata.request_id,"text":result.text,"duration_ms":result.duration_ms,"languages":result.languages,"usage":result.usage,"provider_request_id":result.provider_request_id,"settlement":"auto","actual_microusd":result.actual_microusd,"reserved_microusd":gateway.max_cost()}),
    ))
}

async fn live_models(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    state
        .auth
        .authenticate_session(bearer(&headers)?)
        .await
        .map_err(failure)?;
    let gateways = state
        .gateway
        .as_ref()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?
        .snapshot()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(Json(json!({
        "usages": gateways.live_iter().map(|(usage, gateway)| json!({
            "usage": usage,
            "capability": gateway.capability(),
            "name": gateway.model_name(),
            "model_id": gateway.model_id(),
            "protocol": gateway.protocol(),
            "quote_id": gateway.quote_id(),
            "reservation_microusd": gateway.max_cost(),
            "settlement": "auto"
        })).collect::<Vec<_>>()
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LiveEphemeralRequest {
    #[serde(flatten)]
    quote: ToolQuoteCheck,
    #[serde(default)]
    target_language: Option<String>,
    #[serde(default)]
    instructions: Option<String>,
    #[serde(default)]
    voice: Option<String>,
}

async fn live_ephemeral(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<LiveEphemeralRequest>,
) -> Result<Json<Value>, StatusCode> {
    let token = bearer(&headers)?;
    state.auth.authenticate_session(token).await.map_err(failure)?;
    let gateways = state
        .gateway
        .as_ref()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?
        .snapshot()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let gateway = gateways
        .live(&body.quote.usage)
        .ok_or(StatusCode::NOT_FOUND)?;
    if body.quote.expected_quote_id != gateway.quote_id()
        || body.quote.expected_model_id != gateway.model_id()
        || body.quote.expected_reservation_microusd != gateway.max_cost()
    {
        return Err(StatusCode::CONFLICT);
    }
    let session = gateway
        .create_ephemeral(
            (&state.auth, token),
            body.quote.request_id,
            body.target_language.as_deref(),
            body.instructions.as_deref(),
            body.voice.as_deref(),
        )
        .await
        .map_err(gateway_error)?;
    Ok(Json(json!({
        "request_id": body.quote.request_id,
        "endpoint": session.endpoint,
        "model_id": session.model_id,
        "protocol": session.protocol,
        "ephemeral_secret": session.ephemeral_secret,
        "expires_at": session.expires_at,
        "setup": session.setup,
        "settlement": "auto",
        "actual_microusd": session.actual_microusd,
        "reserved_microusd": gateway.max_cost(),
    })))
}

async fn tool_models(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    state
        .auth
        .authenticate_session(bearer(&headers)?)
        .await
        .map_err(failure)?;
    let gateways = state
        .gateway
        .as_ref()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?
        .snapshot()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(Json(json!({
        "usages": gateways.tool_iter().map(|(usage, gateway)| json!({
            "usage": usage,
            "capability": gateway.capability(),
            "name": gateway.model_name(),
            "model_id": gateway.model_id(),
            "protocol": gateway.protocol(),
            "quote_id": gateway.quote_id(),
            "reservation_microusd": gateway.max_cost(),
            "settlement": "auto"
        })).collect::<Vec<_>>()
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolQuoteCheck {
    usage: String,
    request_id: Uuid,
    expected_model_id: String,
    expected_quote_id: Uuid,
    expected_reservation_microusd: i64,
}

fn resolve_tool_gateway(
    state: &AppState,
    check: &ToolQuoteCheck,
) -> Result<gateway::ToolGateway, StatusCode> {
    let gateways = state
        .gateway
        .as_ref()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?
        .snapshot()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let gateway = gateways.tool(&check.usage).ok_or(StatusCode::NOT_FOUND)?;
    if check.expected_quote_id != gateway.quote_id()
        || check.expected_model_id != gateway.model_id()
        || check.expected_reservation_microusd != gateway.max_cost()
    {
        return Err(StatusCode::CONFLICT);
    }
    Ok(gateway.clone())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolSearchRequest {
    #[serde(flatten)]
    quote: ToolQuoteCheck,
    query: String,
    #[serde(default = "default_search_count")]
    count: u8,
    #[serde(default)]
    need_content: bool,
}
fn default_search_count() -> u8 {
    5
}

async fn tool_search(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<ToolSearchRequest>,
) -> Result<Json<Value>, StatusCode> {
    let token = bearer(&headers)?;
    state.auth.authenticate_session(token).await.map_err(failure)?;
    let gateway = resolve_tool_gateway(&state, &body.quote)?;
    let out = gateway
        .run_search(
            (&state.auth, token),
            body.quote.request_id,
            &body.query,
            body.count,
            body.need_content,
        )
        .await
        .map_err(gateway_error)?;
    let results: Vec<Value> = out
        .value
        .results
        .into_iter()
        .map(|r| {
            json!({
                "title": r.title,
                "url": r.url,
                "snippet": r.snippet,
                "summary": r.summary,
                "content": r.content,
            })
        })
        .collect();
    Ok(Json(json!({
        "request_id": body.quote.request_id,
        "results": results,
        "actual_microusd": out.actual_microusd,
        "reserved_microusd": gateway.max_cost(),
        "settlement": "auto"
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolFetchRequest {
    #[serde(flatten)]
    quote: ToolQuoteCheck,
    url: String,
}

async fn tool_fetch(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<ToolFetchRequest>,
) -> Result<Json<Value>, StatusCode> {
    let token = bearer(&headers)?;
    state.auth.authenticate_session(token).await.map_err(failure)?;
    let gateway = resolve_tool_gateway(&state, &body.quote)?;
    let out = gateway
        .run_fetch((&state.auth, token), body.quote.request_id, &body.url)
        .await
        .map_err(gateway_error)?;
    Ok(Json(json!({
        "request_id": body.quote.request_id,
        "title": out.value.title,
        "content": out.value.content,
        "actual_microusd": out.actual_microusd,
        "reserved_microusd": gateway.max_cost(),
        "settlement": "auto"
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolOcrRequest {
    #[serde(flatten)]
    quote: ToolQuoteCheck,
    document_base64: String,
    #[serde(default)]
    rich_layout: bool,
}

async fn tool_ocr(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<ToolOcrRequest>,
) -> Result<Json<Value>, StatusCode> {
    use base64::Engine as _;
    let token = bearer(&headers)?;
    state.auth.authenticate_session(token).await.map_err(failure)?;
    let gateway = resolve_tool_gateway(&state, &body.quote)?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(body.document_base64.as_bytes())
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    let purpose = if body.rich_layout {
        chat_providers::deepseek_tools::OcrPurpose::RichLayout
    } else {
        chat_providers::deepseek_tools::OcrPurpose::Text
    };
    let out = gateway
        .run_ocr((&state.auth, token), body.quote.request_id, bytes, purpose)
        .await
        .map_err(gateway_error)?;
    let pages: Vec<Value> = out
        .value
        .pages
        .into_iter()
        .map(|p| json!({"index": p.index, "text": p.text, "finish_reason": p.finish_reason}))
        .collect();
    Ok(Json(json!({
        "request_id": body.quote.request_id,
        "pages": pages,
        "actual_microusd": out.actual_microusd,
        "reserved_microusd": gateway.max_cost(),
        "settlement": "auto"
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolTtsRequest {
    #[serde(flatten)]
    quote: ToolQuoteCheck,
    text: String,
    #[serde(default)]
    voice: Option<String>,
    #[serde(default)]
    language_code: Option<String>,
    #[serde(default)]
    filter_markdown: bool,
}

async fn tool_tts(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<ToolTtsRequest>,
) -> Result<Json<Value>, StatusCode> {
    use base64::Engine as _;
    let token = bearer(&headers)?;
    state.auth.authenticate_session(token).await.map_err(failure)?;
    let gateway = resolve_tool_gateway(&state, &body.quote)?;
    let out = gateway
        .run_tts(
            (&state.auth, token),
            body.quote.request_id,
            &body.text,
            body.voice.as_deref(),
            body.language_code.as_deref(),
            chat_providers::deepseek_tools::AudioFormat::Wav,
            body.filter_markdown,
        )
        .await
        .map_err(gateway_error)?;
    let (mime, audio_bytes) = out.value;
    Ok(Json(json!({
        "request_id": body.quote.request_id,
        "audio_base64": base64::engine::general_purpose::STANDARD.encode(&audio_bytes),
        "mime": mime,
        "actual_microusd": out.actual_microusd,
        "reserved_microusd": gateway.max_cost(),
        "settlement": "auto"
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolImageGenRequest {
    #[serde(flatten)]
    quote: ToolQuoteCheck,
    prompt: String,
    #[serde(default)]
    size: Option<String>,
    #[serde(default)]
    quality: Option<String>,
}

async fn tool_image_gen(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<ToolImageGenRequest>,
) -> Result<Json<Value>, StatusCode> {
    use base64::Engine as _;
    let token = bearer(&headers)?;
    state.auth.authenticate_session(token).await.map_err(failure)?;
    let gateway = resolve_tool_gateway(&state, &body.quote)?;
    let options = chat_providers::openai_images::CreateRequest {
        prompt: body.prompt,
        n: 1,
        output_format: chat_providers::openai_images::Format::Png,
        size: body.size.filter(|s| !s.is_empty()),
        quality: body.quality.filter(|q| !q.is_empty()),
        background: None,
        complexity: None,
        moderation: None,
        output_compression: None,
        frame_count: None,
        frame_duration_ms: None,
        safety_identifier: None,
        svg: None,
    };
    let out = gateway
        .run_image_gen((&state.auth, token), body.quote.request_id, options)
        .await
        .map_err(gateway_error)?;
    let images: Vec<Value> = out
        .value
        .images
        .into_iter()
        .map(|img| {
            let mime = match img.format {
                chat_providers::openai_images::Format::Png => "image/png",
                chat_providers::openai_images::Format::Jpeg => "image/jpeg",
                chat_providers::openai_images::Format::Webp => "image/webp",
                chat_providers::openai_images::Format::Gif => "image/gif",
                chat_providers::openai_images::Format::Svg => "image/svg+xml",
            };
            json!({
                "mime": mime,
                "data_base64": base64::engine::general_purpose::STANDARD.encode(img.bytes.as_slice()),
            })
        })
        .collect();
    Ok(Json(json!({
        "request_id": body.quote.request_id,
        "images": images,
        "actual_microusd": out.actual_microusd,
        "reserved_microusd": gateway.max_cost(),
        "settlement": "auto"
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SaveMemoryRequest {
    memory_json: String,
    #[serde(default)]
    expected_revision: Option<i64>,
}

async fn get_memory(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    let token = bearer(&headers)?;
    let (revision, memory) = store(&state)?
        .load_memory(token)
        .await
        .map_err(store_error)?;
    let memory_json = memory
        .to_json()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(json!({ "revision": revision, "memory_json": memory_json })))
}

async fn save_memory(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<SaveMemoryRequest>,
) -> Result<Json<Value>, StatusCode> {
    let token = bearer(&headers)?;
    let (_, user) = state
        .auth
        .authenticate_session(token)
        .await
        .map_err(failure)?;
    let memory = chat_core::memory::MemoryStore::from_json(user, &body.memory_json)
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    let revision = store(&state)?
        .save_memory(
            token,
            chat_core::Storage::Synced,
            &memory,
            body.expected_revision,
        )
        .await
        .map_err(store_error)?;
    Ok(Json(json!({ "revision": revision })))
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct OptionalRevision {
    #[serde(default)]
    expected_revision: Option<i64>,
}

/// Extract an optional optimistic-locking revision from query parameters and/or JSON body.
fn parse_optional_revision(
    query: OptionalRevision,
    body: &[u8],
) -> Result<Option<i64>, StatusCode> {
    let body_rev = if body.is_empty() {
        None
    } else {
        serde_json::from_slice::<OptionalRevision>(body)
            .map_err(|_| StatusCode::BAD_REQUEST)?
            .expected_revision
    };
    match (query.expected_revision, body_rev) {
        (Some(q), Some(b)) if q != b => Err(StatusCode::BAD_REQUEST),
        (q, b) => Ok(b.or(q)),
    }
}

/// Format a Dreaming configuration record as JSON.
fn dream_config_json(cfg: &chat_store::DreamConfigRecord) -> Value {
    json!({
        "owner_id": cfg.owner_id,
        "enabled": cfg.enabled,
        "interval_seconds": cfg.interval_seconds,
        "next_due_unix": cfg.next_due_unix,
        "last_run_unix": cfg.last_run_unix,
    })
}

fn dream_error(error: dreaming::DreamError) -> StatusCode {
    match error {
        dreaming::DreamError::NoRoute | dreaming::DreamError::NotFound => StatusCode::NOT_FOUND,
        dreaming::DreamError::Disabled => StatusCode::CONFLICT,
        dreaming::DreamError::Memory(_) => StatusCode::BAD_REQUEST,
        dreaming::DreamError::Store(e) => store_error(e),
        dreaming::DreamError::Gateway(e) => gateway_error(e),
    }
}

async fn delete_memory(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<OptionalRevision>,
    body: bytes::Bytes,
) -> Result<StatusCode, StatusCode> {
    let expected_revision = parse_optional_revision(query, &body)?;
    store(&state)?
        .delete_memory(bearer(&headers)?, expected_revision)
        .await
        .map_err(store_error)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn dream_status(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    let cfg = store(&state)?
        .get_dream_config(bearer(&headers)?)
        .await
        .map_err(store_error)?;
    Ok(Json(dream_config_json(&cfg)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateDreamConfigRequest {
    enabled: bool,
    interval_seconds: i64,
}

async fn update_dream_config(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<UpdateDreamConfigRequest>,
) -> Result<Json<Value>, StatusCode> {
    let cfg = store(&state)?
        .set_dream_config(bearer(&headers)?, body.enabled, body.interval_seconds)
        .await
        .map_err(store_error)?;
    Ok(Json(dream_config_json(&cfg)))
}

async fn trigger_dream(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    let (_, user) = state
        .auth
        .authenticate_session(bearer(&headers)?)
        .await
        .map_err(failure)?;
    let store = store(&state)?;
    let gateways = state.gateway.as_ref().ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let outcome = dreaming::run_dream_for_owner(store, gateways, user)
        .await
        .map_err(dream_error)?;
    Ok(Json(json!({
        "revision": outcome.revision,
        "store_revision": outcome.store_revision,
        "actual_microusd": outcome.actual_microusd,
        "fact_count": outcome.fact_count,
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SaveSkillsRequest {
    toml: String,
    #[serde(default)]
    expected_revision: Option<i64>,
}

async fn get_skills(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    let token = bearer(&headers)?;
    let (revision, skills) = store(&state)?
        .load_skills(token)
        .await
        .map_err(store_error)?;
    let toml = skills.to_toml().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(json!({ "revision": revision, "toml": toml })))
}

async fn save_skills(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<SaveSkillsRequest>,
) -> Result<Json<Value>, StatusCode> {
    let token = bearer(&headers)?;
    let skills = chat_core::skills::SkillLibrary::from_toml(&body.toml)
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    let revision = store(&state)?
        .save_skills(token, &skills, body.expected_revision)
        .await
        .map_err(store_error)?;
    Ok(Json(json!({ "revision": revision })))
}

async fn delete_skills(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<OptionalRevision>,
    body: bytes::Bytes,
) -> Result<StatusCode, StatusCode> {
    let expected_revision = parse_optional_revision(query, &body)?;
    store(&state)?
        .delete_skills(bearer(&headers)?, expected_revision)
        .await
        .map_err(store_error)?;
    Ok(StatusCode::NO_CONTENT)
}

fn default_usage() -> String {
    "conversation".into()
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GenerateRequest {
    #[serde(default = "default_usage")]
    usage: String,
    request_id: Uuid,
    leaf: Uuid,
    conversation: Value,
    #[serde(default)]
    answer_language: chat_core::AnswerLanguage,
    #[serde(default)]
    skill_prompt: Option<String>,
    expected_model_id: String,
    expected_quote_id: Uuid,
    expected_reservation_microusd: i64,
}
async fn generate(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<GenerateRequest>,
) -> Result<Json<Value>, StatusCode> {
    let token = bearer(&headers)?;
    state
        .auth
        .authenticate_session(token)
        .await
        .map_err(failure)?;
    let gateways = state
        .gateway
        .as_ref()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?
        .snapshot()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let gateway = gateways.get(&body.usage).ok_or(StatusCode::NOT_FOUND)?;
    if body.expected_quote_id != gateway.quote_id()
        || body.expected_model_id != gateway.model_id()
        || body.expected_reservation_microusd != gateway.max_cost()
    {
        return Err(StatusCode::CONFLICT);
    }
    let encoded = Zeroizing::new(
        serde_json::to_string(&body.conversation).map_err(|_| StatusCode::BAD_REQUEST)?,
    );
    let conversation = Conversation::from_json(&encoded).map_err(|_| StatusCode::BAD_REQUEST)?;
    let response = gateway
        .run(
            (&state.auth, token),
            body.request_id,
            &conversation,
            body.leaf,
            body.answer_language,
            body.skill_prompt.as_deref(),
        )
        .await
        .map_err(gateway_error)?;
    Ok(Json(
        json!({"request_id":body.request_id,"text":response.text,"refusal":response.refusal,"incomplete":response.incomplete,"settlement":"auto","actual_microusd":response.actual_microusd,"reserved_microusd":gateway.max_cost()}),
    ))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GenerateImagesMetadata {
    #[serde(default = "default_usage")]
    usage: String,
    request_id: Uuid,
    leaf: Uuid,
    #[serde(default)]
    answer_language: chat_core::AnswerLanguage,
    #[serde(default)]
    skill_prompt: Option<String>,
    expected_model_id: String,
    expected_quote_id: Uuid,
    expected_reservation_microusd: i64,
}
/// Request envelope: ASCII CHATIMG1, little-endian u32 metadata length, JSON
/// metadata and a bounded CHATBL01 bundle. Only the selected branch is sent.
async fn generate_images(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: bytes::Bytes,
) -> Result<Json<Value>, StatusCode> {
    let token = bearer(&headers)?;
    state
        .auth
        .authenticate_session(token)
        .await
        .map_err(failure)?;
    if headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        != Some("application/octet-stream")
        || body.len() < 12
        || &body[..8] != b"CHATIMG1"
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    let length = u32::from_le_bytes(
        body[8..12]
            .try_into()
            .map_err(|_| StatusCode::BAD_REQUEST)?,
    ) as usize;
    if length > 65_536
        || 12usize
            .checked_add(length)
            .is_none_or(|end| end >= body.len())
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    let end = 12 + length;
    let metadata: GenerateImagesMetadata =
        serde_json::from_slice(&body[12..end]).map_err(|_| StatusCode::BAD_REQUEST)?;
    let gateways = state
        .gateway
        .as_ref()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?
        .snapshot()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let gateway = gateways.get(&metadata.usage).ok_or(StatusCode::NOT_FOUND)?;
    if metadata.expected_quote_id != gateway.quote_id()
        || metadata.expected_model_id != gateway.model_id()
        || metadata.expected_reservation_microusd != gateway.max_cost()
    {
        return Err(StatusCode::CONFLICT);
    }
    let bundle =
        chat_local::bundle::Bundle::decode(&body[end..]).map_err(|_| StatusCode::BAD_REQUEST)?;
    let (tree, images) =
        gateway::ImageSet::from_bundle(bundle, metadata.leaf).map_err(gateway_error)?;
    if images.is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let response = gateway
        .run_with_images(
            (&state.auth, token),
            metadata.request_id,
            &tree,
            metadata.leaf,
            metadata.answer_language,
            metadata.skill_prompt.as_deref(),
            &images,
        )
        .await
        .map_err(gateway_error)?;
    Ok(Json(
        json!({"request_id":metadata.request_id,"text":response.text,"refusal":response.refusal,"incomplete":response.incomplete,"settlement":"auto","actual_microusd":response.actual_microusd,"reserved_microusd":gateway.max_cost()}),
    ))
}
fn gateway_error(error: gateway::GatewayError) -> StatusCode {
    match error {
        gateway::GatewayError::Invalid => StatusCode::BAD_REQUEST,
        gateway::GatewayError::Auth(error) => failure(error),
        gateway::GatewayError::Budget(chat_budget::DispatchError::Reservation(
            chat_budget::Error::LimitExceeded,
        )) => StatusCode::PAYMENT_REQUIRED,
        gateway::GatewayError::Budget(chat_budget::DispatchError::Reservation(
            chat_budget::Error::DuplicateRequest | chat_budget::Error::PromptUnsettled,
        )) => StatusCode::CONFLICT,
        gateway::GatewayError::Budget(chat_budget::DispatchError::UnknownOutcome) => {
            StatusCode::BAD_GATEWAY
        }
        _ => StatusCode::SERVICE_UNAVAILABLE,
    }
}
async fn generate_stream(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<GenerateRequest>,
) -> Result<Response, StatusCode> {
    use futures_util::StreamExt;
    let token = bearer(&headers)?;
    state
        .auth
        .authenticate_session(token)
        .await
        .map_err(failure)?;
    let gateways = state
        .gateway
        .as_ref()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?
        .snapshot()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let gateway = gateways.get(&body.usage).ok_or(StatusCode::NOT_FOUND)?;
    if body.expected_quote_id != gateway.quote_id()
        || body.expected_model_id != gateway.model_id()
        || body.expected_reservation_microusd != gateway.max_cost()
    {
        return Err(StatusCode::CONFLICT);
    }
    let encoded = Zeroizing::new(
        serde_json::to_string(&body.conversation).map_err(|_| StatusCode::BAD_REQUEST)?,
    );
    let conversation = Conversation::from_json(&encoded).map_err(|_| StatusCode::BAD_REQUEST)?;
    let events = gateway
        .start_stream(
            (&state.auth, token),
            body.request_id,
            conversation,
            body.leaf,
            body.answer_language,
            body.skill_prompt.as_deref(),
        )
        .await
        .map_err(gateway_error)?;
    let stream = tokio_stream::wrappers::ReceiverStream::new(events).map(|event| {
        Ok::<_, std::convert::Infallible>(bytes::Bytes::from(format!("data: {event}\n\n")))
    });
    Ok((
        [(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")],
        Body::from_stream(stream),
    )
        .into_response())
}
async fn budget(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    let (_, user_id) = state
        .auth
        .authenticate_session(bearer(&headers)?)
        .await
        .map_err(failure)?;
    let ledger = state
        .ledger
        .as_ref()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    if let Ok(Some(default_limit)) = ledger.default_user_limit().await {
        let _ = ledger.ensure_user_account(user_id, default_limit).await;
    }
    let (service, user) = ledger
        .balances(user_id)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let encode = |balance: chat_budget::Balance| json!({"limit_microusd":balance.limit_microusd,"spent_microusd":balance.spent_microusd,"reserved_microusd":balance.reserved_microusd});
    Ok(Json(json!({"service":encode(service),"user":encode(user)})))
}
async fn rotate_session(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    let session = state
        .auth
        .rotate_session(bearer(&headers)?)
        .await
        .map_err(failure)?;
    Ok(Json(
        json!({"session_id":session.id,"session_token":session.token.as_str()}),
    ))
}
async fn account(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    let (_, user_id) = state
        .auth
        .authenticate_session(bearer(&headers)?)
        .await
        .map_err(failure)?;
    Ok(Json(json!({"user_id":user_id})))
}
async fn list_sessions(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    let sessions = state
        .auth
        .list_sessions(bearer(&headers)?)
        .await
        .map_err(failure)?;
    Ok(Json(
        json!({"sessions": sessions.into_iter().map(|s| json!({"id":s.id,"device_label":s.device_label,"created_unix":s.created_unix,"last_seen_unix":s.last_seen_unix,"expires_unix":s.expires_unix})).collect::<Vec<_>>()}),
    ))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SecurityEventsQuery {
    before: Option<i64>,
}
async fn security_events(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<SecurityEventsQuery>,
) -> Result<Json<Value>, StatusCode> {
    let page = state
        .auth
        .security_events(bearer(&headers)?, query.before)
        .await
        .map_err(failure)?;
    Ok(Json(
        json!({"events":page.items.into_iter().map(|event| json!({"id":event.id,"kind":event.kind,"created_unix":event.created_unix})).collect::<Vec<_>>(),"next_before":page.next_before}),
    ))
}
async fn revoke_session(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
) -> Result<StatusCode, StatusCode> {
    state
        .auth
        .revoke_session(bearer(&headers)?, id)
        .await
        .map_err(failure)?;
    Ok(StatusCode::NO_CONTENT)
}

fn store_error(error: StoreError) -> StatusCode {
    match error {
        StoreError::Authentication => StatusCode::UNAUTHORIZED,
        StoreError::InvalidInput => StatusCode::BAD_REQUEST,
        StoreError::Conflict => StatusCode::CONFLICT,
        StoreError::NotFound => StatusCode::NOT_FOUND,
        StoreError::Forbidden => StatusCode::FORBIDDEN,
        StoreError::Crypto | StoreError::Database => StatusCode::INTERNAL_SERVER_ERROR,
    }
}
fn store(state: &AppState) -> Result<&Store, StatusCode> {
    state.store.as_ref().ok_or(StatusCode::SERVICE_UNAVAILABLE)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SaveConversation {
    expected_revision: Option<i64>,
    conversation: Value,
}
async fn save_conversation(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    Json(body): Json<SaveConversation>,
) -> Result<Json<Value>, StatusCode> {
    let encoded = Zeroizing::new(
        serde_json::to_string(&body.conversation).map_err(|_| StatusCode::BAD_REQUEST)?,
    );
    let conversation = Conversation::from_json(&encoded).map_err(|_| StatusCode::BAD_REQUEST)?;
    if conversation.id != id {
        return Err(StatusCode::BAD_REQUEST);
    }
    let revision = store(&state)?
        .save(
            bearer(&headers)?,
            Storage::Synced,
            &conversation,
            body.expected_revision,
        )
        .await
        .map_err(store_error)?;
    Ok(Json(json!({"revision":revision})))
}
/// `X-Chat-Expected-Revision: new` creates; a canonical non-negative
/// integer updates the matching revision. The body is a validated CHATBL01.
fn bundle_expected_revision(headers: &HeaderMap) -> Result<Option<i64>, StatusCode> {
    let mut values = headers.get_all("x-chat-expected-revision").iter();
    let value = values
        .next()
        .and_then(|v| v.to_str().ok())
        .ok_or(StatusCode::BAD_REQUEST)?;
    if values.next().is_some() {
        return Err(StatusCode::BAD_REQUEST);
    }
    if value == "new" {
        return Ok(None);
    }
    let revision: i64 = value.parse().map_err(|_| StatusCode::BAD_REQUEST)?;
    if revision < 0 || revision.to_string() != value {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(Some(revision))
}
async fn save_conversation_bundle(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, StatusCode> {
    let expected = bundle_expected_revision(&headers)?;
    if headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        != Some("application/octet-stream")
    {
        return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }
    let revision = store(&state)?
        .save_bundle(bearer(&headers)?, Storage::Synced, id, &body, expected)
        .await
        .map_err(store_error)?;
    Ok(Json(json!({"revision":revision})))
}
async fn get_conversation_bundle(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    let result = store(&state)?
        .get_bundle(bearer(&headers)?, id)
        .await
        .map_err(store_error)?;
    let revision = HeaderValue::from_str(&result.revision.to_string())
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let mut response = Response::new(Body::from(result.bytes.to_vec()));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    response.headers_mut().insert("x-chat-revision", revision);
    Ok(response)
}
async fn get_conversation(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    let result = store(&state)?
        .get(bearer(&headers)?, id)
        .await
        .map_err(store_error)?;
    let encoded = Zeroizing::new(
        result
            .conversation
            .to_json()
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
    );
    let conversation: Value =
        serde_json::from_str(&encoded).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(
        json!({"revision":result.revision,"conversation":conversation}),
    ))
}
async fn list_conversations(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    let entries = store(&state)?
        .list(bearer(&headers)?)
        .await
        .map_err(store_error)?;
    Ok(Json(
        json!({"conversations":entries.into_iter().map(|item| json!({"id":item.id,"revision":item.revision,"updated_unix":item.updated_unix})).collect::<Vec<_>>()}),
    ))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteConversation {
    expected_revision: i64,
}
async fn delete_conversation(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    Json(body): Json<DeleteConversation>,
) -> Result<StatusCode, StatusCode> {
    store(&state)?
        .delete(bearer(&headers)?, id, body.expected_revision)
        .await
        .map_err(store_error)?;
    Ok(StatusCode::NO_CONTENT)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateShare {
    conversation_id: Uuid,
    revision: i64,
    leaf: Option<Uuid>,
    recipient: Option<Uuid>,
    lifetime_seconds: i64,
}
async fn list_shares(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    let page = store(&state)?
        .list_active_shares(bearer(&headers)?)
        .await
        .map_err(store_error)?;
    Ok(Json(
        json!({"shares":page.items.into_iter().map(|item| json!({"id":item.id,"conversation_id":item.conversation_id,"recipient":item.recipient,"expires_unix":item.expires_unix})).collect::<Vec<_>>(),"truncated":page.truncated}),
    ))
}
async fn create_share(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<CreateShare>,
) -> Result<Json<Value>, StatusCode> {
    let options = ShareOptions {
        revision: body.revision,
        leaf: body.leaf,
        recipient: body.recipient,
        lifetime_seconds: body.lifetime_seconds,
    };
    let share = store(&state)?
        .create_share(bearer(&headers)?, body.conversation_id, options)
        .await
        .map_err(store_error)?;
    Ok(Json(json!({"id":share.id,"token":share.token.as_str()})))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OpenShare {
    token: String,
}
async fn open_share(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<OpenShare>,
) -> Result<Json<Value>, StatusCode> {
    let token = Zeroizing::new(body.token);
    let session = if headers.contains_key(header::AUTHORIZATION) {
        Some(bearer(&headers)?)
    } else {
        None
    };
    let conversation = store(&state)?
        .open_share(&token, session)
        .await
        .map_err(store_error)?;
    let encoded = Zeroizing::new(
        conversation
            .to_json()
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
    );
    let snapshot: Value =
        serde_json::from_str(&encoded).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(json!({"conversation":snapshot})))
}
async fn open_share_bundle(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<OpenShare>,
) -> Result<Response, StatusCode> {
    let token = Zeroizing::new(body.token);
    let session = if headers.contains_key(header::AUTHORIZATION) {
        Some(bearer(&headers)?)
    } else {
        None
    };
    let bytes = store(&state)?
        .open_share_bundle(&token, session)
        .await
        .map_err(store_error)?;
    let mut response = Response::new(Body::from(bytes.to_vec()));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    Ok(response)
}
async fn revoke_share(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
) -> Result<StatusCode, StatusCode> {
    store(&state)?
        .revoke_share(bearer(&headers)?, id)
        .await
        .map_err(store_error)?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod boundary_tests {
    use super::*;

    #[test]
    fn bundle_revision_header_is_required_and_canonical() {
        let mut h = HeaderMap::new();
        assert_eq!(bundle_expected_revision(&h), Err(StatusCode::BAD_REQUEST));
        h.insert("x-chat-expected-revision", HeaderValue::from_static("new"));
        assert_eq!(bundle_expected_revision(&h), Ok(None));
        h.insert("x-chat-expected-revision", HeaderValue::from_static("123"));
        assert_eq!(bundle_expected_revision(&h), Ok(Some(123)));
        for value in ["-1", "01", "+1", "9223372036854775808"] {
            h.insert(
                "x-chat-expected-revision",
                HeaderValue::from_str(value).unwrap(),
            );
            assert_eq!(bundle_expected_revision(&h), Err(StatusCode::BAD_REQUEST));
        }
        h.insert("x-chat-expected-revision", HeaderValue::from_static("0"));
        h.append("x-chat-expected-revision", HeaderValue::from_static("0"));
        assert_eq!(bundle_expected_revision(&h), Err(StatusCode::BAD_REQUEST));
    }

    #[test]
    fn auth_quota_uses_sliding_window_across_general_window_reset() {
        let start = Instant::now();
        let mut window = RateWindow {
            last_activity: start,
            requests: VecDeque::new(),
            authentication_requests: VecDeque::new(),
            credential_requests: VecDeque::new(),
            static_requests: VecDeque::new(),
        };
        assert!(window.admit(start, RequestClass::General));
        for _ in 0..12 {
            assert!(window.admit(
                start + Duration::from_secs(59),
                RequestClass::Authentication
            ));
        }
        assert!(!window.admit(
            start + Duration::from_secs(60),
            RequestClass::Authentication
        ));
        assert!(window.admit(start + Duration::from_secs(60), RequestClass::General));
        assert!(window.admit(
            start + Duration::from_secs(119),
            RequestClass::Authentication
        ));
    }

    #[test]
    fn general_quota_does_not_reset_at_a_fixed_window_boundary() {
        let start = Instant::now();
        let mut window = RateWindow {
            last_activity: start,
            requests: VecDeque::new(),
            authentication_requests: VecDeque::new(),
            credential_requests: VecDeque::new(),
            static_requests: VecDeque::new(),
        };
        assert!(window.admit(start, RequestClass::General));
        for _ in 0..119 {
            assert!(window.admit(start + Duration::from_secs(59), RequestClass::General));
        }
        assert!(window.admit(start + Duration::from_secs(60), RequestClass::General));
        assert!(!window.admit(start + Duration::from_secs(60), RequestClass::General));
        assert!(window.admit(start + Duration::from_secs(119), RequestClass::General));
    }
}
