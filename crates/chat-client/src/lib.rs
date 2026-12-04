//! Client for the local development API. This is not a production transport.
use chat_core::conversation::{Conversation, MAX_IMPORT_BYTES};
use chat_local::bundle::Bundle;
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use std::time::Duration;
use uuid::Uuid;
use zeroize::Zeroizing;
mod h3;
mod stream;
pub use stream::StreamDeltaKind;

#[derive(Clone)]
pub struct Enrollment {
    pub user_id: Uuid,
    pub token: Zeroizing<String>,
}

#[derive(Clone)]
pub struct LoginSession {
    pub id: Uuid,
    pub token: Zeroizing<String>,
}

#[derive(Clone)]
pub struct Share {
    pub id: Uuid,
    pub token: Zeroizing<String>,
}

#[derive(Clone, Debug)]
pub struct GatewayModel {
    pub name: String,
    pub model_id: String,
    pub quote_id: Uuid,
    pub reservation_microusd: i64,
    pub accepts_images: bool,
}
#[derive(Clone, Debug)]
pub struct GatewayUsage {
    pub usage: String,
    pub model: GatewayModel,
}
#[derive(Clone, Debug)]
pub struct AsrQuote {
    pub usage: String,
    pub name: String,
    pub model_id: String,
    pub protocol: String,
    pub quote_id: Uuid,
    pub reservation_microusd: i64,
}
#[derive(Clone, Debug, Default)]
pub struct AsrOptions {
    pub format: String,
    pub prompt: Option<String>,
    pub keywords: Vec<String>,
    pub languages: Vec<String>,
    pub temperature: Option<f32>,
}
#[derive(Clone, Debug)]
pub struct AsrTranscript {
    pub text: String,
    pub duration_ms: Option<u64>,
    pub languages: Vec<String>,
    pub usage: Option<Value>,
    pub provider_request_id: Option<String>,
    pub reserved_microusd: i64,
    pub actual_microusd: Option<i64>,
}
#[derive(Clone, Debug)]
pub struct Generation {
    pub text: String,
    pub refusal: Option<String>,
    pub incomplete: bool,
    pub reserved_microusd: i64,
    pub actual_microusd: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TotpEnrollment {
    pub secret_base32: Zeroizing<String>,
    pub algorithm: String,
    pub digits: u8,
    pub period: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DreamConfigStatus {
    pub owner_id: Uuid,
    pub enabled: bool,
    pub interval_seconds: i64,
    pub next_due_unix: Option<i64>,
    pub last_run_unix: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DreamRunOutcome {
    pub revision: u64,
    pub store_revision: i64,
    pub actual_microusd: i64,
    pub fact_count: usize,
}

#[derive(Clone, Debug)]
pub struct LiveUsageQuote {
    pub usage: String,
    pub capability: String,
    pub name: String,
    pub model_id: String,
    pub protocol: String,
    pub quote_id: Uuid,
    pub reservation_microusd: i64,
}

#[derive(Clone, Debug)]
pub struct LiveEphemeralSession {
    pub request_id: Uuid,
    pub endpoint: String,
    pub model_id: String,
    pub protocol: String,
    pub ephemeral_secret: Option<String>,
    pub expires_at: Option<i64>,
    pub setup: Option<Value>,
    pub actual_microusd: Option<i64>,
    pub reserved_microusd: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingReservation {
    pub request_id: Uuid,
    pub conversation_id: Option<Uuid>,
    pub leaf_id: Option<Uuid>,
    pub state: String,
    pub reserved_microusd: i64,
    pub created_unix: i64,
}
#[derive(Clone, Debug)]
pub struct PendingPage {
    pub items: Vec<PendingReservation>,
    pub next: Option<Uuid>,
}
fn optional_id(value: &Value) -> Result<Option<Uuid>, String> {
    if value.is_null() {
        Ok(None)
    } else {
        identifier(value).map(Some)
    }
}

#[derive(Clone, Debug)]
pub struct Balance {
    pub limit_microusd: i64,
    pub spent_microusd: i64,
    pub reserved_microusd: i64,
}
#[derive(Clone, Debug)]
pub struct Budget {
    pub service: Balance,
    pub user: Balance,
}
fn parse_balance(value: &Value) -> Result<Balance, String> {
    let balance = Balance {
        limit_microusd: integer(value, "limit_microusd")?,
        spent_microusd: integer(value, "spent_microusd")?,
        reserved_microusd: integer(value, "reserved_microusd")?,
    };
    if balance.limit_microusd < 0 || balance.spent_microusd < 0 || balance.reserved_microusd < 0 {
        return Err("invalid server response".into());
    }
    Ok(balance)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShareInfo {
    pub id: Uuid,
    pub conversation_id: Uuid,
    pub recipient: Option<Uuid>,
    pub expires_unix: i64,
}
#[derive(Clone, Debug)]
pub struct SharePage {
    pub items: Vec<ShareInfo>,
    pub truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConversationInfo {
    pub id: Uuid,
    pub revision: i64,
    pub updated_unix: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionInfo {
    pub id: Uuid,
    pub device_label: String,
    pub created_unix: i64,
    pub last_seen_unix: i64,
    pub expires_unix: i64,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SecurityEventKind {
    PasskeyAdded,
    PasskeyRevoked,
    PasskeyRestored,
    PivAdded,
    PivRevoked,
    PivRestored,
    SessionStarted,
    SessionRevoked,
    SessionRestored,
    TotpActivated,
    AccountDisabled,
    AccountReenabled,
}
#[derive(Clone, Debug)]
pub struct SecurityEvent {
    pub id: i64,
    pub kind: SecurityEventKind,
    pub created_unix: i64,
}
#[derive(Clone, Debug)]
pub struct SecurityEventPage {
    pub items: Vec<SecurityEvent>,
    pub next_before: Option<i64>,
}

fn integer(value: &Value, name: &str) -> Result<i64, String> {
    value[name]
        .as_i64()
        .ok_or_else(|| "invalid server response".into())
}
fn identifier(value: &Value) -> Result<Uuid, String> {
    value
        .as_str()
        .and_then(|v| Uuid::parse_str(v).ok())
        .ok_or_else(|| "invalid server response".into())
}
/// Validate `"auto"` or `"manual"` settlement metadata and parse optional non-negative actual cost.
fn parse_settlement(value: &Value) -> Result<Option<i64>, String> {
    if !matches!(value["settlement"].as_str(), Some("auto" | "manual")) {
        return Err("invalid server response".into());
    }
    if value.get("actual_microusd").is_none_or(Value::is_null) {
        return Ok(None);
    }
    let amount = integer(value, "actual_microusd")?;
    if amount < 0 {
        return Err("invalid server response".into());
    }
    Ok(Some(amount))
}
fn status_error(status: StatusCode) -> String {
    match status {
        StatusCode::CONFLICT => "duplicate request or revision conflict",
        StatusCode::PAYMENT_REQUIRED => "budget limit exceeded",
        StatusCode::UNAUTHORIZED => "authentication failed or session expired",
        StatusCode::NOT_FOUND => "conversation not found",
        _ => "server request failed",
    }
    .into()
}
fn optional_accepts_images(value: &Value) -> Result<bool, String> {
    match value.get("accepts_images") {
        None => Ok(false),
        Some(value) => value
            .as_bool()
            .ok_or_else(|| "invalid server response".into()),
    }
}
fn is_sse(headers: &http::HeaderMap) -> bool {
    headers
        .get(http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("text/event-stream"))
}

fn validate_bundle_type(headers: &http::HeaderMap) -> Result<(), String> {
    let mut values = headers.get_all(http::header::CONTENT_TYPE).iter();
    let value = values
        .next()
        .and_then(|v| v.to_str().ok())
        .ok_or("invalid server content type")?;
    if values.next().is_some() || !value.eq_ignore_ascii_case("application/octet-stream") {
        return Err("invalid server content type".into());
    }
    Ok(())
}
fn bundle_revision(headers: &http::HeaderMap) -> Result<i64, String> {
    let mut values = headers.get_all("x-chat-revision").iter();
    let text = values
        .next()
        .and_then(|v| v.to_str().ok())
        .ok_or("invalid server revision")?;
    if values.next().is_some() {
        return Err("invalid server revision".into());
    }
    let n: i64 = text.parse().map_err(|_| "invalid server revision")?;
    if n < 0 || n.to_string() != text {
        return Err("invalid server revision".into());
    }
    Ok(n)
}

#[derive(Clone)]
pub struct DevelopmentClient {
    client: Client,
    base: String,
    h3: Option<h3::H3Client>,
}

impl DevelopmentClient {
    /// Development server always binds IPv4 loopback; reject port zero.
    pub fn new(port: u16) -> Result<Self, &'static str> {
        if port == 0 {
            return Err("invalid port");
        }
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|_| "client initialization failed")?;
        Ok(Self {
            client,
            base: format!("http://127.0.0.1:{port}"),
            h3: None,
        })
    }

    /// Connect only to 127.0.0.1 via HTTP/3, trusting the supplied DER CA and
    /// requiring a certificate valid for localhost and hybrid key exchange.
    pub fn new_h3(port: u16, trusted_ca_der: &[u8]) -> Result<Self, &'static str> {
        let mut client = Self::new(port)?;
        client.h3 = Some(h3::H3Client::new(port, trusted_ca_der)?);
        Ok(client)
    }

    /// Experimental remote transport: only chat.apich.org:443, with explicit
    /// CA trust, TLS 1.3, hybrid key exchange, and no plaintext fallback.
    pub fn new_h3_remote(trusted_ca_der: &[u8]) -> Result<Self, &'static str> {
        let mut client = Self::new(443)?;
        client.h3 = Some(h3::H3Client::remote(trusted_ca_der)?);
        Ok(client)
    }

    /// Connect to `chat.apich.org:443` via pooled HTTP/3 (with TLS 1.3 TCP fallback)
    /// trusting the built-in WebPKI root CAs and hybrid PQC (`X25519MLKEM768`).
    pub fn new_h3_remote_system_roots() -> Result<Self, &'static str> {
        let mut client = Self::new(443)?;
        client.h3 = Some(h3::H3Client::remote_system_roots()?);
        Ok(client)
    }

    /// Configure an mTLS client certificate chain and PKCS#8 private key (e.g. PIV smartcard)
    /// on the HTTP/3 + TLS 1.3 transport.
    pub fn with_piv_identity(
        mut self,
        cert_chain_der: Vec<Vec<u8>>,
        private_key_der: &[u8],
    ) -> Result<Self, &'static str> {
        let h3 = self
            .h3
            .take()
            .ok_or("PIV mTLS identity requires HTTP/3 or TLS transport")?;
        self.h3 = Some(h3.with_client_auth_cert(cert_chain_der, private_key_der)?);
        Ok(self)
    }

    /// Derive a readable default session device label from OS and host environment.
    pub fn default_device_label() -> String {
        let os = std::env::consts::OS;
        let host = std::env::var("HOSTNAME")
            .or_else(|_| std::env::var("COMPUTERNAME"))
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let label = match host {
            Some(host) => format!("{os} ({host})"),
            None => format!("{os}-{}", std::env::consts::ARCH),
        };
        label.chars().take(64).collect()
    }

    async fn request(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
        token: Option<&str>,
    ) -> Result<Value, String> {
        if let Some(client) = &self.h3 {
            let body = body
                .map(|value| serde_json::to_vec(&value).map_err(|_| "invalid request".to_owned()))
                .transpose()?;
            let mut response = client.open(method, path, body, token, false).await?;
            if !response.status.is_success() {
                return Err(status_error(response.status));
            }
            let mut bytes = Zeroizing::new(Vec::new());
            while let Some(chunk) = response.chunk().await? {
                if bytes.len().saturating_add(chunk.len()) > MAX_IMPORT_BYTES + 65_536 {
                    return Err("server response too large".into());
                }
                bytes.extend_from_slice(&chunk);
            }
            if bytes.is_empty() {
                return Ok(Value::Null);
            }
            return serde_json::from_slice(&bytes).map_err(|_| "invalid server response".into());
        }
        let mut req = self.client.request(method, format!("{}{path}", self.base));
        if path == "/api/audio/transcriptions" {
            req = req.timeout(Duration::from_secs(750));
        } else if matches!(
            path,
            "/api/generate" | "/api/generate/images" | "/api/memory/dream"
        ) || path.starts_with("/api/tools/")
        {
            req = req.timeout(Duration::from_secs(130));
        }
        if let Some(value) = body {
            req = req.json(&value);
        }
        if let Some(token) = token {
            req = req.bearer_auth(token);
        }
        let response = req
            .send()
            .await
            .map_err(|_| "server connection failed".to_owned())?;
        let status = response.status();
        if !status.is_success() {
            return Err(status_error(status));
        }
        if response
            .content_length()
            .is_some_and(|n| n > (MAX_IMPORT_BYTES + 65536) as u64)
        {
            return Err("server response too large".into());
        }
        let mut response = response;
        let mut bytes = Zeroizing::new(Vec::new());
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| "server response failed")?
        {
            if bytes.len().saturating_add(chunk.len()) > MAX_IMPORT_BYTES + 65536 {
                return Err("server response too large".into());
            }
            bytes.extend_from_slice(&chunk);
        }
        if bytes.is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_slice(&bytes).map_err(|_| "invalid server response".into())
    }
    /// Bounded raw transport for complete conversation bundles on both HTTP
    /// development and explicitly trusted HTTP/3 connections.
    async fn request_bundle(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Zeroizing<Vec<u8>>>,
        content_type: Option<&str>,
        expected: Option<&str>,
        token: Option<&str>,
    ) -> Result<(http::HeaderMap, Zeroizing<Vec<u8>>), String> {
        if let Some(client) = &self.h3 {
            let mut response = client
                .open_binary(
                    method,
                    path,
                    body.map(|b| b.to_vec()),
                    token,
                    content_type,
                    expected,
                )
                .await?;
            if !response.status.is_success() {
                return Err(status_error(response.status));
            }
            let headers = response.headers.clone();
            let mut bytes = Zeroizing::new(Vec::new());
            while let Some(chunk) = response.chunk().await? {
                if bytes.len().saturating_add(chunk.len()) > MAX_IMPORT_BYTES {
                    return Err("server response too large".into());
                }
                bytes.extend_from_slice(&chunk);
            }
            return Ok((headers, bytes));
        }
        let mut req = self.client.request(method, format!("{}{path}", self.base));
        if path == "/api/generate/images" {
            req = req.timeout(Duration::from_secs(130));
        }
        if path == "/api/audio/transcriptions" {
            req = req.timeout(Duration::from_secs(750));
        }
        if let Some(token) = token {
            req = req.bearer_auth(token);
        }
        if let Some(expected) = expected {
            req = req.header("x-chat-expected-revision", expected);
        }
        if let Some(body) = body {
            req = req
                .header(
                    reqwest::header::CONTENT_TYPE,
                    content_type.ok_or("invalid request")?,
                )
                .body(body.to_vec());
        }
        let mut response = req.send().await.map_err(|_| "server connection failed")?;
        if !response.status().is_success() {
            return Err(status_error(response.status()));
        }
        if response
            .content_length()
            .is_some_and(|n| n > MAX_IMPORT_BYTES as u64)
        {
            return Err("server response too large".into());
        }
        let headers = response.headers().clone();
        let mut bytes = Zeroizing::new(Vec::new());
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| "server response failed")?
        {
            if bytes.len().saturating_add(chunk.len()) > MAX_IMPORT_BYTES {
                return Err("server response too large".into());
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok((headers, bytes))
    }

    /// Save a complete tree and all attachment bytes with optimistic revision
    /// checking. A failed or interrupted request may have been committed.
    pub async fn save_bundle(
        &self,
        token: &str,
        bundle: &Bundle,
        revision: Option<i64>,
    ) -> Result<i64, String> {
        let expected = match revision {
            None => "new".to_owned(),
            Some(n) if n >= 0 => n.to_string(),
            _ => return Err("invalid revision".into()),
        };
        let next = revision
            .map_or(Some(0), |value| value.checked_add(1))
            .ok_or("invalid revision")?;
        let path = format!("/api/conversations/{}/bundle", bundle.conversation().id);
        let (_, data) = self
            .request_bundle(
                reqwest::Method::PUT,
                &path,
                Some(bundle.encode()?),
                Some("application/octet-stream"),
                Some(&expected),
                Some(token),
            )
            .await?;
        let result: Value = serde_json::from_slice(&data).map_err(|_| "invalid server response")?;
        let actual = integer(&result, "revision")?;
        if actual != next {
            return Err("invalid server response".into());
        }
        Ok(actual)
    }
    /// Retrieve and validate every referenced attachment and the requested ID.
    pub async fn load_bundle(&self, token: &str, id: Uuid) -> Result<(Bundle, i64), String> {
        let (headers, data) = self
            .request_bundle(
                reqwest::Method::GET,
                &format!("/api/conversations/{id}/bundle"),
                None,
                None,
                None,
                Some(token),
            )
            .await?;
        validate_bundle_type(&headers)?;
        let revision = bundle_revision(&headers)?;
        let bundle = Bundle::decode(&data)?;
        if bundle.conversation().id != id {
            return Err("conversation ID mismatch".into());
        }
        Ok((bundle, revision))
    }
    /// Open an authorized static share and strip skill and memory authority.
    /// A fresh conversation ID is assigned; the caller must use temporary mode.
    pub async fn open_share_bundle(
        &self,
        share_token: &str,
        session: Option<&str>,
    ) -> Result<Bundle, String> {
        let data = Zeroizing::new(
            serde_json::to_vec(&json!({"token":share_token})).map_err(|_| "invalid request")?,
        );
        let (headers, data) = self
            .request_bundle(
                reqwest::Method::POST,
                "/api/shares/open-bundle",
                Some(data),
                Some("application/json"),
                None,
                session,
            )
            .await?;
        validate_bundle_type(&headers)?;
        let bundle = Bundle::decode(&data)?;
        let (tree, attachments) = bundle.into_parts();
        let mut tree = tree.without_skills().without_memory_permissions();
        tree.id = Uuid::new_v4();
        Bundle::new(
            tree,
            attachments
                .into_iter()
                .map(|(id, data)| (id, data.to_vec()))
                .collect(),
        )
    }
    pub async fn register(
        &self,
        invite: &str,
        username: &str,
        password: &str,
    ) -> Result<Enrollment, String> {
        let result = self
            .request(
                reqwest::Method::POST,
                "/api/register",
                Some(json!({"invite":invite,"username":username,"password":password})),
                None,
            )
            .await?;
        Ok(Enrollment {
            user_id: identifier(&result["user_id"])?,
            token: Zeroizing::new(
                result["enrollment_token"]
                    .as_str()
                    .ok_or("invalid server response")?
                    .to_owned(),
            ),
        })
    }
    pub async fn start_totp(&self, enrollment: &Enrollment) -> Result<Zeroizing<String>, String> {
        let result = self.request(reqwest::Method::POST, "/api/mfa/totp/start", Some(json!({"user_id":enrollment.user_id,"enrollment_token":enrollment.token.as_str()})), None).await?;
        if result["algorithm"] != "SHA512" || result["digits"] != 8 || result["period"] != 30 {
            return Err("unsupported TOTP parameters".into());
        }
        let secret = result["secret_base32"]
            .as_str()
            .ok_or("invalid server response")?;
        if secret.is_empty()
            || !secret
                .bytes()
                .all(|b| b.is_ascii_uppercase() || (b'2'..=b'7').contains(&b))
        {
            return Err("invalid server response".into());
        }
        Ok(Zeroizing::new(secret.to_owned()))
    }
    pub async fn confirm_totp(&self, enrollment: &Enrollment, code: &str) -> Result<(), String> {
        self.request(reqwest::Method::POST, "/api/mfa/totp/confirm", Some(json!({"user_id":enrollment.user_id,"enrollment_token":enrollment.token.as_str(),"code":code})), None).await?;
        Ok(())
    }
    pub async fn password(
        &self,
        username: &str,
        password: &str,
    ) -> Result<Zeroizing<String>, String> {
        let result = self
            .request(
                reqwest::Method::POST,
                "/api/login/password",
                Some(json!({"username":username,"password":password})),
                None,
            )
            .await?;
        Ok(Zeroizing::new(
            result["challenge"]
                .as_str()
                .ok_or("invalid server response")?
                .to_owned(),
        ))
    }
    pub async fn totp(&self, challenge: &str, code: &str) -> Result<LoginSession, String> {
        self.totp_with_label(challenge, code, &Self::default_device_label())
            .await
    }
    pub async fn totp_with_label(
        &self,
        challenge: &str,
        code: &str,
        device_label: &str,
    ) -> Result<LoginSession, String> {
        let result = self
            .request(
                reqwest::Method::POST,
                "/api/login/totp",
                Some(json!({"challenge":challenge,"code":code,"device_label":device_label})),
                None,
            )
            .await?;
        Ok(LoginSession {
            id: identifier(&result["session_id"])?,
            token: Zeroizing::new(
                result["session_token"]
                    .as_str()
                    .ok_or("invalid server response")?
                    .to_owned(),
            ),
        })
    }
    pub async fn pending_reservations(
        &self,
        token: &str,
        after: Option<Uuid>,
    ) -> Result<PendingPage, String> {
        let path = match after {
            Some(id) => format!("/api/budget/pending?after={id}"),
            None => "/api/budget/pending".to_owned(),
        };
        let result = self
            .request(reqwest::Method::GET, &path, None, Some(token))
            .await?;
        let next = optional_id(result.get("next").ok_or("invalid server response")?)?;
        let items = result["items"]
            .as_array()
            .ok_or("invalid server response")?
            .iter()
            .map(|item| {
                let state = item["state"]
                    .as_str()
                    .filter(|v| matches!(*v, "reserved" | "in_flight"))
                    .ok_or("invalid server response")?
                    .to_owned();
                let reserved_microusd = integer(item, "reserved_microusd")?;
                if reserved_microusd <= 0 {
                    return Err("invalid server response".into());
                }
                Ok(PendingReservation {
                    request_id: identifier(&item["request_id"])?,
                    conversation_id: optional_id(
                        item.get("conversation_id")
                            .ok_or("invalid server response")?,
                    )?,
                    leaf_id: optional_id(item.get("leaf_id").ok_or("invalid server response")?)?,
                    state,
                    reserved_microusd,
                    created_unix: integer(item, "created_unix")?,
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        if items.len() > 100
            || next.is_some_and(|id| items.last().is_none_or(|item| item.request_id != id))
        {
            return Err("invalid server response".into());
        }
        Ok(PendingPage { items, next })
    }
    pub async fn pending_generation(
        &self,
        token: &str,
        conversation: Uuid,
        leaf: Uuid,
    ) -> Result<Option<Uuid>, String> {
        let result = self
            .request(
                reqwest::Method::GET,
                &format!("/api/generation/pending/{conversation}/{leaf}"),
                None,
                Some(token),
            )
            .await?;
        if result.get("request_id").is_none() {
            return Err("invalid server response".into());
        }
        if result["request_id"].is_null() {
            Ok(None)
        } else {
            identifier(&result["request_id"]).map(Some)
        }
    }
    pub async fn gateway_model(&self, token: &str) -> Result<GatewayModel, String> {
        let result = self
            .request(reqwest::Method::GET, "/api/model", None, Some(token))
            .await?;
        let name = result["name"]
            .as_str()
            .ok_or("invalid server response")?
            .to_owned();
        let reservation_microusd = integer(&result, "reservation_microusd")?;
        parse_settlement(&result)?;
        if reservation_microusd <= 0 {
            return Err("invalid server response".into());
        }
        let model_id = result["model_id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or("invalid server response")?
            .to_owned();
        Ok(GatewayModel {
            name,
            model_id,
            quote_id: identifier(&result["quote_id"])?,
            reservation_microusd,
            accepts_images: optional_accepts_images(&result)?,
        })
    }
    pub async fn gateway_usages(&self, token: &str) -> Result<Vec<GatewayUsage>, String> {
        let result = self
            .request(reqwest::Method::GET, "/api/models", None, Some(token))
            .await?;
        let items = result["usages"]
            .as_array()
            .filter(|items| items.len() <= 64)
            .ok_or("invalid server response")?;
        let mut seen = std::collections::BTreeSet::new();
        items
            .iter()
            .map(|value| {
                let usage = value["usage"]
                    .as_str()
                    .filter(|s| {
                        !s.is_empty()
                            && s.len() <= 64
                            && s.bytes()
                                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                    })
                    .ok_or("invalid server response")?;
                parse_settlement(value)?;
                if value["capability"] != "chat" || !seen.insert(usage.to_owned()) {
                    return Err("invalid server response".into());
                }
                let name = value["name"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or("invalid server response")?
                    .to_owned();
                let model_id = value["model_id"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or("invalid server response")?
                    .to_owned();
                let reservation_microusd = integer(value, "reservation_microusd")?;
                if reservation_microusd <= 0 {
                    return Err("invalid server response".into());
                }
                Ok(GatewayUsage {
                    usage: usage.to_owned(),
                    model: GatewayModel {
                        name,
                        model_id,
                        quote_id: identifier(&value["quote_id"])?,
                        reservation_microusd,
                        accepts_images: optional_accepts_images(value)?,
                    },
                })
            })
            .collect()
    }
    /// List server-configured transcription tasks and their reservation quotes.
    pub async fn asr_usages(&self, token: &str) -> Result<Vec<AsrQuote>, String> {
        let result = self
            .request(reqwest::Method::GET, "/api/audio/models", None, Some(token))
            .await?;
        let items = result["usages"]
            .as_array()
            .filter(|v| v.len() <= 64)
            .ok_or("invalid server response")?;
        let mut seen = std::collections::BTreeSet::new();
        items
            .iter()
            .map(|value| {
                let usage = value["usage"]
                    .as_str()
                    .filter(|s| {
                        !s.is_empty()
                            && s.len() <= 64
                            && s.bytes()
                                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                    })
                    .ok_or("invalid server response")?;
                let name = value["name"]
                    .as_str()
                    .filter(|s| !s.is_empty() && s.len() <= 512)
                    .ok_or("invalid server response")?;
                let model_id = value["model_id"]
                    .as_str()
                    .filter(|s| s.len() <= 512)
                    .ok_or("invalid server response")?;
                let protocol = value["protocol"]
                    .as_str()
                    .filter(|s| matches!(*s, "deepseek_asr" | "openai_transcription" | "gemini_asr"))
                    .ok_or("invalid server response")?;
                let amount = integer(value, "reservation_microusd")?;
                parse_settlement(value)?;
                if value["capability"] != "asr" || amount <= 0 || !seen.insert(usage.to_owned()) {
                    return Err("invalid server response".into());
                }
                Ok(AsrQuote {
                    usage: usage.into(),
                    name: name.into(),
                    model_id: model_id.into(),
                    protocol: protocol.into(),
                    quote_id: identifier(&value["quote_id"])?,
                    reservation_microusd: amount,
                })
            })
            .collect()
    }
    /// A request can incur charges even when the network response is lost.
    pub async fn transcribe(
        &self,
        token: &str,
        request_id: Uuid,
        audio: Zeroizing<Vec<u8>>,
        options: &AsrOptions,
        quote: &AsrQuote,
    ) -> Result<AsrTranscript, String> {
        if audio.is_empty()
            || audio.len() > 25_000_000
            || ![
                "flac", "mp3", "mp4", "mpeg", "mpga", "m4a", "ogg", "wav", "webm",
            ]
            .contains(&options.format.as_str())
        {
            return Err("invalid audio".into());
        }
        let metadata = Zeroizing::new(serde_json::to_vec(&json!({"usage":quote.usage,"request_id":request_id,"expected_model_id":quote.model_id,"expected_quote_id":quote.quote_id,"expected_reservation_microusd":quote.reservation_microusd,"options":{"format":options.format,"prompt":options.prompt,"keywords":options.keywords,"languages":options.languages,"temperature":options.temperature}})).map_err(|_| "invalid metadata")?);
        if metadata.len() > 65_536 {
            return Err("metadata too large".into());
        }
        let mut body = Zeroizing::new(Vec::with_capacity(12 + metadata.len() + audio.len()));
        body.extend_from_slice(b"CHATASR1");
        body.extend_from_slice(&(metadata.len() as u32).to_le_bytes());
        body.extend_from_slice(&metadata);
        body.extend_from_slice(&audio);
        let (_, data) = self
            .request_bundle(
                reqwest::Method::POST,
                "/api/audio/transcriptions",
                Some(body),
                Some("application/octet-stream"),
                None,
                Some(token),
            )
            .await?;
        let result: Value = serde_json::from_slice(&data).map_err(|_| "invalid server response")?;
        let actual_microusd = parse_settlement(&result)?;
        if identifier(&result["request_id"])? != request_id
            || integer(&result, "reserved_microusd")? != quote.reservation_microusd
        {
            return Err("invalid server response".into());
        }
        let text = result["text"]
            .as_str()
            .filter(|s| s.len() <= 1024 * 1024)
            .ok_or("invalid server response")?
            .to_owned();
        let duration_ms = if result["duration_ms"].is_null() {
            None
        } else {
            Some(
                result["duration_ms"]
                    .as_u64()
                    .ok_or("invalid server response")?,
            )
        };
        let languages = result["languages"]
            .as_array()
            .filter(|v| v.len() <= 100)
            .ok_or("invalid server response")?
            .iter()
            .map(|v| {
                v.as_str()
                    .filter(|s| !s.is_empty() && s.len() <= 32)
                    .map(str::to_owned)
                    .ok_or("invalid server response")
            })
            .collect::<Result<Vec<_>, _>>()?;
        let provider_request_id = if result["provider_request_id"].is_null() {
            None
        } else {
            Some(
                result["provider_request_id"]
                    .as_str()
                    .filter(|s| !s.is_empty() && s.len() <= 256)
                    .ok_or("invalid server response")?
                    .to_owned(),
            )
        };
        let usage = (!result["usage"].is_null()).then(|| result["usage"].clone());
        Ok(AsrTranscript {
            text,
            duration_ms,
            languages,
            usage,
            provider_request_id,
            reserved_microusd: quote.reservation_microusd,
            actual_microusd,
        })
    }
    pub async fn generate(
        &self,
        token: &str,
        request_id: Uuid,
        conversation: &Conversation,
        leaf: Uuid,
        language: chat_core::AnswerLanguage,
        quote: &GatewayModel,
    ) -> Result<Generation, String> {
        self.generate_with_skill(token, request_id, conversation, leaf, language, quote, None)
            .await
    }
    #[allow(clippy::too_many_arguments)]
    pub async fn generate_with_skill(
        &self,
        token: &str,
        request_id: Uuid,
        conversation: &Conversation,
        leaf: Uuid,
        language: chat_core::AnswerLanguage,
        quote: &GatewayModel,
        skill: Option<&str>,
    ) -> Result<Generation, String> {
        chat_core::skills::compose_instructions(language, skill)?;
        // Do not upload other branches to a server when requesting one leaf.
        let branch = conversation.branch_snapshot(leaf)?.without_skills();
        let encoded = Zeroizing::new(branch.to_json()?);
        let tree: Value = serde_json::from_str(&encoded).map_err(|_| "invalid conversation")?;
        let result = self
            .request(
                reqwest::Method::POST,
                "/api/generate",
                Some(json!({"request_id":request_id,"leaf":leaf,"conversation":tree,"answer_language":language,"skill_prompt":skill,"expected_model_id":quote.model_id,"expected_quote_id":quote.quote_id,"expected_reservation_microusd":quote.reservation_microusd})),
                Some(token),
            )
            .await?;
        let actual_microusd = parse_settlement(&result)?;
        if identifier(&result["request_id"])? != request_id {
            return Err("invalid server response".into());
        }
        let text = result["text"]
            .as_str()
            .ok_or("invalid server response")?
            .to_owned();
        let refusal = if result["refusal"].is_null() {
            None
        } else {
            Some(
                result["refusal"]
                    .as_str()
                    .ok_or("invalid server response")?
                    .to_owned(),
            )
        };
        let incomplete = result["incomplete"]
            .as_bool()
            .ok_or("invalid server response")?;
        let reserved_microusd = integer(&result, "reserved_microusd")?;
        if reserved_microusd != quote.reservation_microusd {
            return Err("invalid server response".into());
        }
        Ok(Generation {
            text,
            refusal,
            incomplete,
            reserved_microusd,
            actual_microusd,
        })
    }
    /// Send only the selected branch and its referenced image bytes. The
    /// server uses its configured provider key and retains the reservation
    /// until manual reconciliation, including on an uncertain outcome.
    #[allow(clippy::too_many_arguments)]
    pub async fn generate_with_images(
        &self,
        token: &str,
        request_id: Uuid,
        bundle: &Bundle,
        leaf: Uuid,
        language: chat_core::AnswerLanguage,
        quote: &GatewayModel,
        skill: Option<&str>,
    ) -> Result<Generation, String> {
        self.generate_with_images_for_usage(
            token,
            request_id,
            bundle,
            leaf,
            language,
            "conversation",
            quote,
            skill,
        )
        .await
    }
    /// Select a configured chat usage while sending the branch's image bytes.
    #[allow(clippy::too_many_arguments)]
    pub async fn generate_with_images_for_usage(
        &self,
        token: &str,
        request_id: Uuid,
        bundle: &Bundle,
        leaf: Uuid,
        language: chat_core::AnswerLanguage,
        usage: &str,
        quote: &GatewayModel,
        skill: Option<&str>,
    ) -> Result<Generation, String> {
        if usage.is_empty()
            || usage.len() > 64
            || !usage
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        {
            return Err("invalid usage".into());
        }
        chat_core::skills::compose_instructions(language, skill)?;
        let branch = bundle
            .conversation()
            .branch_snapshot(leaf)?
            .without_skills();
        let mut images = std::collections::BTreeMap::new();
        for (id, _, _) in branch.attachments() {
            if let std::collections::btree_map::Entry::Vacant(entry) = images.entry(id) {
                entry.insert(bundle.attachment(id).ok_or("missing image")?.to_vec());
            }
        }
        if images.is_empty() {
            return Err("no images in selected branch".into());
        }
        let filtered = Bundle::new(branch, images)?.encode()?;
        let metadata = Zeroizing::new(serde_json::to_vec(&json!({"usage":usage,"request_id":request_id,"leaf":leaf,"answer_language":language,"skill_prompt":skill,"expected_model_id":quote.model_id,"expected_quote_id":quote.quote_id,"expected_reservation_microusd":quote.reservation_microusd})).map_err(|_| "invalid metadata")?);
        if metadata.len() > 65_536 {
            return Err("metadata too large".into());
        }
        let mut body = Zeroizing::new(Vec::with_capacity(12 + metadata.len() + filtered.len()));
        body.extend_from_slice(b"CHATIMG1");
        body.extend_from_slice(&(metadata.len() as u32).to_le_bytes());
        body.extend_from_slice(&metadata);
        body.extend_from_slice(&filtered);
        let (_, data) = self
            .request_bundle(
                reqwest::Method::POST,
                "/api/generate/images",
                Some(body),
                Some("application/octet-stream"),
                None,
                Some(token),
            )
            .await?;
        let result: Value = serde_json::from_slice(&data).map_err(|_| "invalid server response")?;
        let actual_microusd = parse_settlement(&result)?;
        if identifier(&result["request_id"])? != request_id {
            return Err("invalid server response".into());
        }
        let text = result["text"]
            .as_str()
            .ok_or("invalid server response")?
            .to_owned();
        let refusal = if result["refusal"].is_null() {
            None
        } else {
            Some(
                result["refusal"]
                    .as_str()
                    .ok_or("invalid server response")?
                    .to_owned(),
            )
        };
        let incomplete = result["incomplete"]
            .as_bool()
            .ok_or("invalid server response")?;
        let reserved_microusd = integer(&result, "reserved_microusd")?;
        if reserved_microusd != quote.reservation_microusd {
            return Err("invalid server response".into());
        }
        Ok(Generation {
            text,
            refusal,
            incomplete,
            reserved_microusd,
            actual_microusd,
        })
    }
    /// Deltas are provisional; only the returned generation is authoritative.
    /// If this fails after dispatch, the reservation may still require reconciliation.
    #[allow(clippy::too_many_arguments)]
    pub async fn generate_stream_with_skill(
        &self,
        token: &str,
        request_id: Uuid,
        conversation: &Conversation,
        leaf: Uuid,
        language: chat_core::AnswerLanguage,
        quote: &GatewayModel,
        skill: Option<&str>,
        on_delta: impl FnMut(StreamDeltaKind, &str),
    ) -> Result<Generation, String> {
        self.generate_stream_for_usage(
            token,
            request_id,
            conversation,
            leaf,
            language,
            "conversation",
            quote,
            skill,
            on_delta,
        )
        .await
    }
    #[allow(clippy::too_many_arguments)]
    pub async fn generate_stream_for_usage(
        &self,
        token: &str,
        request_id: Uuid,
        conversation: &Conversation,
        leaf: Uuid,
        language: chat_core::AnswerLanguage,
        usage: &str,
        quote: &GatewayModel,
        skill: Option<&str>,
        mut on_delta: impl FnMut(StreamDeltaKind, &str),
    ) -> Result<Generation, String> {
        if usage.is_empty()
            || usage.len() > 64
            || !usage
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        {
            return Err("invalid usage".into());
        }
        chat_core::skills::compose_instructions(language, skill)?;
        let branch = conversation.branch_snapshot(leaf)?.without_skills();
        let encoded = Zeroizing::new(branch.to_json()?);
        let tree: Value = serde_json::from_str(&encoded).map_err(|_| "invalid conversation")?;
        let payload = json!({"usage":usage,"request_id":request_id,"leaf":leaf,"conversation":tree,"answer_language":language,"skill_prompt":skill,"expected_model_id":quote.model_id,"expected_quote_id":quote.quote_id,"expected_reservation_microusd":quote.reservation_microusd});
        if let Some(client) = &self.h3 {
            let payload = serde_json::to_vec(&payload).map_err(|_| "invalid request")?;
            let mut response = client
                .open(
                    reqwest::Method::POST,
                    "/api/generate/stream",
                    Some(payload),
                    Some(token),
                    true,
                )
                .await?;
            if !response.status.is_success() {
                return Err(status_error(response.status));
            }
            if !is_sse(&response.headers) {
                return Err("invalid server response".into());
            }
            let mut decoder = stream::Decoder::new(request_id, quote.reservation_microusd);
            return tokio::time::timeout(Duration::from_secs(600), async {
                let mut completed = None;
                while let Some(chunk) = response.chunk().await? {
                    if let Some(result) = decoder.push(&chunk, &mut on_delta)? {
                        completed = Some(result);
                    }
                }
                completed.ok_or_else(|| {
                    "server stream interrupted; reservation may require reconciliation".into()
                })
            })
            .await
            .map_err(|_| {
                "server stream timed out; reservation may require reconciliation".to_owned()
            })?;
        }
        let mut response = self
            .client
            .post(format!("{}/api/generate/stream", self.base))
            .timeout(Duration::from_secs(600))
            .bearer_auth(token)
            .header(reqwest::header::ACCEPT, "text/event-stream")
            .json(&payload)
            .send()
            .await
            .map_err(|_| "server connection failed")?;
        if !response.status().is_success() {
            return Err(match response.status() {
                StatusCode::CONFLICT => "duplicate request or revision conflict",
                StatusCode::PAYMENT_REQUIRED => "budget limit exceeded",
                StatusCode::UNAUTHORIZED => "authentication failed or session expired",
                _ => "server request failed",
            }
            .into());
        }
        if !is_sse(response.headers()) {
            return Err("invalid server response".into());
        }
        let mut decoder = stream::Decoder::new(request_id, quote.reservation_microusd);
        let mut completed = None;
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| "server stream interrupted")?
        {
            if let Some(result) = decoder.push(&chunk, &mut on_delta)? {
                completed = Some(result);
            }
        }
        completed.ok_or_else(|| {
            "server stream interrupted; reservation may require reconciliation".into()
        })
    }
    pub async fn budget(&self, token: &str) -> Result<Budget, String> {
        let result = self
            .request(reqwest::Method::GET, "/api/budget", None, Some(token))
            .await?;
        Ok(Budget {
            service: parse_balance(&result["service"])?,
            user: parse_balance(&result["user"])?,
        })
    }
    pub async fn account_id(&self, token: &str) -> Result<Uuid, String> {
        let result = self
            .request(reqwest::Method::GET, "/api/account", None, Some(token))
            .await?;
        identifier(&result["user_id"])
    }
    pub async fn create_share(
        &self,
        token: &str,
        conversation_id: Uuid,
        revision: i64,
        leaf: Option<Uuid>,
        recipient: Option<Uuid>,
        lifetime_seconds: i64,
    ) -> Result<Share, String> {
        let result = self.request(reqwest::Method::POST, "/api/shares", Some(json!({"conversation_id":conversation_id,"revision":revision,"leaf":leaf,"recipient":recipient,"lifetime_seconds":lifetime_seconds})), Some(token)).await?;
        Ok(Share {
            id: identifier(&result["id"])?,
            token: Zeroizing::new(
                result["token"]
                    .as_str()
                    .ok_or("invalid server response")?
                    .to_owned(),
            ),
        })
    }
    pub async fn shares(&self, token: &str) -> Result<SharePage, String> {
        let result = self
            .request(reqwest::Method::GET, "/api/shares", None, Some(token))
            .await?;
        let truncated = result["truncated"]
            .as_bool()
            .ok_or("invalid server response")?;
        let items = result["shares"]
            .as_array()
            .ok_or("invalid server response")?
            .iter()
            .map(|item| {
                let recipient = if item["recipient"].is_null() {
                    None
                } else {
                    Some(identifier(&item["recipient"])?)
                };
                Ok(ShareInfo {
                    id: identifier(&item["id"])?,
                    conversation_id: identifier(&item["conversation_id"])?,
                    recipient,
                    expires_unix: integer(item, "expires_unix")?,
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        Ok(SharePage { items, truncated })
    }
    pub async fn open_share(
        &self,
        token: &str,
        session: Option<&str>,
    ) -> Result<Conversation, String> {
        let result = self
            .request(
                reqwest::Method::POST,
                "/api/shares/open",
                Some(json!({"token":token})),
                session,
            )
            .await?;
        let encoded = Zeroizing::new(
            serde_json::to_string(&result["conversation"])
                .map_err(|_| "invalid server response")?,
        );
        Conversation::from_json(&encoded)
    }
    pub async fn revoke_share(&self, token: &str, id: Uuid) -> Result<(), String> {
        self.request(
            reqwest::Method::DELETE,
            &format!("/api/shares/{id}"),
            None,
            Some(token),
        )
        .await?;
        Ok(())
    }
    pub async fn conversations(&self, token: &str) -> Result<Vec<ConversationInfo>, String> {
        let result = self
            .request(
                reqwest::Method::GET,
                "/api/conversations",
                None,
                Some(token),
            )
            .await?;
        result["conversations"]
            .as_array()
            .ok_or("invalid server response")?
            .iter()
            .map(|value| {
                let revision = integer(value, "revision")?;
                if revision < 0 {
                    return Err("invalid server response".into());
                }
                Ok(ConversationInfo {
                    id: identifier(&value["id"])?,
                    revision,
                    updated_unix: integer(value, "updated_unix")?,
                })
            })
            .collect()
    }
    pub async fn sessions(&self, token: &str) -> Result<Vec<SessionInfo>, String> {
        let result = self
            .request(reqwest::Method::GET, "/api/sessions", None, Some(token))
            .await?;
        result["sessions"]
            .as_array()
            .ok_or("invalid server response")?
            .iter()
            .map(|value| {
                Ok(SessionInfo {
                    id: identifier(&value["id"])?,
                    device_label: value["device_label"]
                        .as_str()
                        .ok_or("invalid server response")?
                        .to_owned(),
                    created_unix: integer(value, "created_unix")?,
                    last_seen_unix: integer(value, "last_seen_unix")?,
                    expires_unix: integer(value, "expires_unix")?,
                })
            })
            .collect()
    }
    pub async fn security_events(
        &self,
        token: &str,
        before: Option<i64>,
    ) -> Result<SecurityEventPage, String> {
        if before.is_some_and(|id| id <= 0) {
            return Err("invalid event cursor".into());
        }
        let path = before.map_or_else(
            || "/api/security-events".to_owned(),
            |id| format!("/api/security-events?before={id}"),
        );
        let result = self
            .request(reqwest::Method::GET, &path, None, Some(token))
            .await?;
        let rows = result["events"]
            .as_array()
            .filter(|rows| rows.len() <= 50)
            .ok_or("invalid server response")?;
        let mut last = before.unwrap_or(i64::MAX);
        let mut items = Vec::with_capacity(rows.len());
        for value in rows {
            let id = integer(value, "id")?;
            if id <= 0 || id >= last {
                return Err("invalid server response".into());
            }
            last = id;
            let kind = match value["kind"].as_str() {
                Some("passkey_added") => SecurityEventKind::PasskeyAdded,
                Some("passkey_revoked") => SecurityEventKind::PasskeyRevoked,
                Some("passkey_restored") => SecurityEventKind::PasskeyRestored,
                Some("piv_added") => SecurityEventKind::PivAdded,
                Some("piv_revoked") => SecurityEventKind::PivRevoked,
                Some("piv_restored") => SecurityEventKind::PivRestored,
                Some("session_started") => SecurityEventKind::SessionStarted,
                Some("session_revoked") => SecurityEventKind::SessionRevoked,
                Some("session_restored") => SecurityEventKind::SessionRestored,
                Some("totp_activated") => SecurityEventKind::TotpActivated,
                Some("account_disabled") => SecurityEventKind::AccountDisabled,
                Some("account_reenabled") => SecurityEventKind::AccountReenabled,
                _ => return Err("invalid server response".into()),
            };
            items.push(SecurityEvent {
                id,
                kind,
                created_unix: integer(value, "created_unix")?,
            });
        }
        let next_before = if result["next_before"].is_null() {
            None
        } else {
            let id = result["next_before"]
                .as_i64()
                .ok_or("invalid server response")?;
            if items.len() != 50 || items.last().is_none_or(|item| item.id != id) {
                return Err("invalid server response".into());
            }
            Some(id)
        };
        Ok(SecurityEventPage { items, next_before })
    }
    pub async fn revoke_session(&self, token: &str, id: Uuid) -> Result<(), String> {
        self.request(
            reqwest::Method::DELETE,
            &format!("/api/sessions/{id}"),
            None,
            Some(token),
        )
        .await?;
        Ok(())
    }
    pub async fn save(
        &self,
        token: &str,
        conversation: &Conversation,
        revision: Option<i64>,
    ) -> Result<i64, String> {
        let encoded = Zeroizing::new(conversation.to_json()?);
        let value: Value = serde_json::from_str(&encoded).map_err(|_| "invalid conversation")?;
        let path = format!("/api/conversations/{}", conversation.id);
        let result = self
            .request(
                reqwest::Method::PUT,
                &path,
                Some(json!({"expected_revision":revision,"conversation":value})),
                Some(token),
            )
            .await?;
        result["revision"]
            .as_i64()
            .filter(|n| *n >= 0)
            .ok_or_else(|| "invalid server response".into())
    }
    pub async fn load(&self, token: &str, id: Uuid) -> Result<(Conversation, i64), String> {
        let result = self
            .request(
                reqwest::Method::GET,
                &format!("/api/conversations/{id}"),
                None,
                Some(token),
            )
            .await?;
        let revision = result["revision"]
            .as_i64()
            .filter(|n| *n >= 0)
            .ok_or("invalid server response")?;
        let encoded = Zeroizing::new(
            serde_json::to_string(&result["conversation"])
                .map_err(|_| "invalid server response")?,
        );
        let conversation = Conversation::from_json(&encoded)?;
        if conversation.id != id {
            return Err("conversation ID mismatch".into());
        }
        Ok((conversation, revision))
    }
    pub async fn tool_usages(&self, token: &str) -> Result<Vec<Value>, String> {
        let result = self
            .request(reqwest::Method::GET, "/api/tools/models", None, Some(token))
            .await?;
        result["usages"]
            .as_array()
            .cloned()
            .ok_or_else(|| "invalid server response".into())
    }
    pub async fn tool_search(
        &self,
        token: &str,
        usage: &str,
        request_id: Uuid,
        quote: &GatewayModel,
        query: &str,
        count: u8,
        need_content: bool,
    ) -> Result<Value, String> {
        self.request(
            reqwest::Method::POST,
            "/api/tools/search",
            Some(json!({
                "usage": usage,
                "request_id": request_id,
                "expected_model_id": quote.model_id,
                "expected_quote_id": quote.quote_id,
                "expected_reservation_microusd": quote.reservation_microusd,
                "query": query,
                "count": count,
                "need_content": need_content,
            })),
            Some(token),
        )
        .await
    }
    pub async fn tool_fetch(
        &self,
        token: &str,
        usage: &str,
        request_id: Uuid,
        quote: &GatewayModel,
        url: &str,
    ) -> Result<Value, String> {
        self.request(
            reqwest::Method::POST,
            "/api/tools/fetch",
            Some(json!({
                "usage": usage,
                "request_id": request_id,
                "expected_model_id": quote.model_id,
                "expected_quote_id": quote.quote_id,
                "expected_reservation_microusd": quote.reservation_microusd,
                "url": url,
            })),
            Some(token),
        )
        .await
    }
    pub async fn tool_ocr(
        &self,
        token: &str,
        usage: &str,
        request_id: Uuid,
        quote: &GatewayModel,
        document_base64: &str,
        rich_layout: bool,
    ) -> Result<Value, String> {
        self.request(
            reqwest::Method::POST,
            "/api/tools/ocr",
            Some(json!({
                "usage": usage,
                "request_id": request_id,
                "expected_model_id": quote.model_id,
                "expected_quote_id": quote.quote_id,
                "expected_reservation_microusd": quote.reservation_microusd,
                "document_base64": document_base64,
                "rich_layout": rich_layout,
            })),
            Some(token),
        )
        .await
    }
    pub async fn tool_tts(
        &self,
        token: &str,
        usage: &str,
        request_id: Uuid,
        quote: &GatewayModel,
        text: &str,
        voice: Option<&str>,
        filter_markdown: bool,
    ) -> Result<Value, String> {
        self.request(
            reqwest::Method::POST,
            "/api/tools/tts",
            Some(json!({
                "usage": usage,
                "request_id": request_id,
                "expected_model_id": quote.model_id,
                "expected_quote_id": quote.quote_id,
                "expected_reservation_microusd": quote.reservation_microusd,
                "text": text,
                "voice": voice,
                "filter_markdown": filter_markdown,
            })),
            Some(token),
        )
        .await
    }
    pub async fn tool_image_gen(
        &self,
        token: &str,
        usage: &str,
        request_id: Uuid,
        quote: &GatewayModel,
        prompt: &str,
        size: Option<&str>,
        quality: Option<&str>,
    ) -> Result<Value, String> {
        self.request(
            reqwest::Method::POST,
            "/api/tools/image-gen",
            Some(json!({
                "usage": usage,
                "request_id": request_id,
                "expected_model_id": quote.model_id,
                "expected_quote_id": quote.quote_id,
                "expected_reservation_microusd": quote.reservation_microusd,
                "prompt": prompt,
                "size": size,
                "quality": quality,
            })),
            Some(token),
        )
        .await
    }
    pub async fn save_memory(
        &self,
        token: &str,
        memory: &chat_core::memory::MemoryStore,
        expected_revision: Option<i64>,
    ) -> Result<i64, String> {
        let memory_json = memory.to_json().map_err(|_| "invalid memory")?;
        let result = self
            .request(
                reqwest::Method::PUT,
                "/api/memory",
                Some(json!({ "memory_json": memory_json, "expected_revision": expected_revision })),
                Some(token),
            )
            .await?;
        result["revision"]
            .as_i64()
            .filter(|n| *n >= 0)
            .ok_or_else(|| "invalid server response".into())
    }
    pub async fn load_memory(
        &self,
        token: &str,
        expected_owner: Uuid,
    ) -> Result<(i64, chat_core::memory::MemoryStore), String> {
        let result = self
            .request(reqwest::Method::GET, "/api/memory", None, Some(token))
            .await?;
        let revision = result["revision"]
            .as_i64()
            .filter(|n| *n >= 0)
            .ok_or("invalid server response")?;
        let memory_json = result["memory_json"]
            .as_str()
            .ok_or("invalid server response")?;
        let memory = chat_core::memory::MemoryStore::from_json(expected_owner, memory_json)
            .map_err(|_| "invalid server response")?;
        Ok((revision, memory))
    }
    pub async fn save_skills(
        &self,
        token: &str,
        toml: &str,
        expected_revision: Option<i64>,
    ) -> Result<i64, String> {
        let result = self
            .request(
                reqwest::Method::PUT,
                "/api/skills",
                Some(json!({ "toml": toml, "expected_revision": expected_revision })),
                Some(token),
            )
            .await?;
        result["revision"]
            .as_i64()
            .filter(|n| *n >= 0)
            .ok_or_else(|| "invalid server response".into())
    }
    pub async fn load_skills(
        &self,
        token: &str,
    ) -> Result<(i64, chat_core::skills::SkillLibrary), String> {
        let result = self
            .request(reqwest::Method::GET, "/api/skills", None, Some(token))
            .await?;
        let revision = result["revision"]
            .as_i64()
            .filter(|n| *n >= 0)
            .ok_or("invalid server response")?;
        let toml = result["toml"].as_str().ok_or("invalid server response")?;
        let skills = chat_core::skills::SkillLibrary::from_toml(toml)?;
        Ok((revision, skills))
    }
    pub async fn list_piv(&self, token: &str) -> Result<Value, String> {
        self.request(reqwest::Method::GET, "/api/piv", None, Some(token))
            .await
    }
    pub async fn enroll_piv(
        &self,
        token: &str,
        label: &str,
        subject_cn: Option<&str>,
        cert_der: Option<&[u8]>,
        totp_code: Option<&str>,
    ) -> Result<Uuid, String> {
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        let cert_der_base64 = cert_der.map(|bytes| STANDARD.encode(bytes));
        let result = self
            .request(
                reqwest::Method::POST,
                "/api/piv",
                Some(json!({
                    "label": label,
                    "subject_cn": subject_cn,
                    "cert_der_base64": cert_der_base64,
                    "totp_code": totp_code,
                })),
                Some(token),
            )
            .await?;
        identifier(&result["id"])
    }
    pub async fn revoke_piv(&self, token: &str, id: Uuid) -> Result<(), String> {
        self.request(
            reqwest::Method::DELETE,
            &format!("/api/piv/{id}"),
            None,
            Some(token),
        )
        .await?;
        Ok(())
    }
    pub async fn login_piv(
        &self,
        username: Option<&str>,
        device_label: Option<&str>,
    ) -> Result<LoginSession, String> {
        let label = device_label
            .map(str::to_owned)
            .unwrap_or_else(Self::default_device_label);
        let result = self
            .request(
                reqwest::Method::POST,
                "/api/login/piv",
                Some(json!({ "username": username, "device_label": label })),
                None,
            )
            .await?;
        parse_session_response(&result)
    }
    pub async fn rotate_session(&self, token: &str) -> Result<LoginSession, String> {
        let result = self
            .request(
                reqwest::Method::POST,
                "/api/sessions/rotate",
                None,
                Some(token),
            )
            .await?;
        parse_session_response(&result)
    }
    pub async fn enroll_active_totp(&self, token: &str) -> Result<TotpEnrollment, String> {
        let result = self
            .request(
                reqwest::Method::POST,
                "/api/mfa/totp/enroll",
                None,
                Some(token),
            )
            .await?;
        let secret = result["secret_base32"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or("invalid server response")?;
        let algorithm = result["algorithm"]
            .as_str()
            .ok_or("invalid server response")?
            .to_owned();
        let digits = result["digits"]
            .as_u64()
            .and_then(|d| u8::try_from(d).ok())
            .ok_or("invalid server response")?;
        let period = result["period"]
            .as_u64()
            .and_then(|p| u32::try_from(p).ok())
            .ok_or("invalid server response")?;
        Ok(TotpEnrollment {
            secret_base32: Zeroizing::new(secret.to_owned()),
            algorithm,
            digits,
            period,
        })
    }
    pub async fn confirm_active_totp(&self, token: &str, code: &str) -> Result<(), String> {
        self.request(
            reqwest::Method::POST,
            "/api/mfa/totp/enroll/confirm",
            Some(json!({ "code": code })),
            Some(token),
        )
        .await?;
        Ok(())
    }
    pub async fn delete_conversation(
        &self,
        token: &str,
        id: Uuid,
        expected_revision: i64,
    ) -> Result<(), String> {
        self.request(
            reqwest::Method::DELETE,
            &format!("/api/conversations/{id}"),
            Some(json!({ "expected_revision": expected_revision })),
            Some(token),
        )
        .await?;
        Ok(())
    }
    pub async fn delete_memory(
        &self,
        token: &str,
        expected_revision: Option<i64>,
    ) -> Result<(), String> {
        let body = expected_revision.map(|rev| json!({ "expected_revision": rev }));
        self.request(reqwest::Method::DELETE, "/api/memory", body, Some(token))
            .await?;
        Ok(())
    }
    pub async fn delete_skills(
        &self,
        token: &str,
        expected_revision: Option<i64>,
    ) -> Result<(), String> {
        let body = expected_revision.map(|rev| json!({ "expected_revision": rev }));
        self.request(reqwest::Method::DELETE, "/api/skills", body, Some(token))
            .await?;
        Ok(())
    }
    pub async fn catalog(&self, token: &str) -> Result<Value, String> {
        self.request(reqwest::Method::GET, "/api/catalog", None, Some(token))
            .await
    }
    pub async fn dream_status(&self, token: &str) -> Result<DreamConfigStatus, String> {
        let result = self
            .request(
                reqwest::Method::GET,
                "/api/memory/dream/status",
                None,
                Some(token),
            )
            .await?;
        parse_dream_config(&result)
    }
    pub async fn update_dream_config(
        &self,
        token: &str,
        enabled: bool,
        interval_seconds: i64,
    ) -> Result<DreamConfigStatus, String> {
        let result = self
            .request(
                reqwest::Method::PUT,
                "/api/memory/dream/config",
                Some(json!({ "enabled": enabled, "interval_seconds": interval_seconds })),
                Some(token),
            )
            .await?;
        parse_dream_config(&result)
    }
    pub async fn trigger_dream(&self, token: &str) -> Result<DreamRunOutcome, String> {
        let result = self
            .request(reqwest::Method::POST, "/api/memory/dream", None, Some(token))
            .await?;
        let revision = result["revision"]
            .as_u64()
            .ok_or("invalid server response")?;
        let store_revision = integer(&result, "store_revision")?;
        let actual_microusd = integer(&result, "actual_microusd")?;
        let fact_count = result["fact_count"]
            .as_u64()
            .and_then(|c| usize::try_from(c).ok())
            .ok_or("invalid server response")?;
        Ok(DreamRunOutcome {
            revision,
            store_revision,
            actual_microusd,
            fact_count,
        })
    }
    pub async fn live_usages(&self, token: &str) -> Result<Vec<LiveUsageQuote>, String> {
        let result = self
            .request(reqwest::Method::GET, "/api/live/models", None, Some(token))
            .await?;
        let items = result["usages"]
            .as_array()
            .filter(|v| v.len() <= 64)
            .ok_or("invalid server response")?;
        let mut out = Vec::with_capacity(items.len());
        for value in items {
            parse_settlement(value)?;
            let reservation_microusd = integer(value, "reservation_microusd")?;
            if reservation_microusd <= 0 {
                return Err("invalid server response".into());
            }
            out.push(LiveUsageQuote {
                usage: value["usage"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or("invalid server response")?
                    .to_owned(),
                capability: value["capability"]
                    .as_str()
                    .ok_or("invalid server response")?
                    .to_owned(),
                name: value["name"]
                    .as_str()
                    .ok_or("invalid server response")?
                    .to_owned(),
                model_id: value["model_id"]
                    .as_str()
                    .ok_or("invalid server response")?
                    .to_owned(),
                protocol: value["protocol"]
                    .as_str()
                    .ok_or("invalid server response")?
                    .to_owned(),
                quote_id: identifier(&value["quote_id"])?,
                reservation_microusd,
            });
        }
        Ok(out)
    }
    pub async fn live_ephemeral(
        &self,
        token: &str,
        request_id: Uuid,
        quote: &LiveUsageQuote,
        target_language: Option<&str>,
        instructions: Option<&str>,
        voice: Option<&str>,
    ) -> Result<LiveEphemeralSession, String> {
        let result = self
            .request(
                reqwest::Method::POST,
                "/api/live/ephemeral",
                Some(json!({
                    "usage": quote.usage,
                    "request_id": request_id,
                    "expected_model_id": quote.model_id,
                    "expected_quote_id": quote.quote_id,
                    "expected_reservation_microusd": quote.reservation_microusd,
                    "target_language": target_language,
                    "instructions": instructions,
                    "voice": voice,
                })),
                Some(token),
            )
            .await?;
        let actual_microusd = parse_settlement(&result)?;
        let reserved_microusd = integer(&result, "reserved_microusd")?;
        if identifier(&result["request_id"])? != request_id
            || reserved_microusd != quote.reservation_microusd
        {
            return Err("invalid server response".into());
        }
        Ok(LiveEphemeralSession {
            request_id,
            endpoint: result["endpoint"]
                .as_str()
                .ok_or("invalid server response")?
                .to_owned(),
            model_id: result["model_id"]
                .as_str()
                .ok_or("invalid server response")?
                .to_owned(),
            protocol: result["protocol"]
                .as_str()
                .ok_or("invalid server response")?
                .to_owned(),
            ephemeral_secret: result["ephemeral_secret"].as_str().map(str::to_owned),
            expires_at: result["expires_at"].as_i64(),
            setup: (!result["setup"].is_null()).then(|| result["setup"].clone()),
            actual_microusd,
            reserved_microusd,
        })
    }
    pub async fn initial_passkey_start(
        &self,
        enrollment: &Enrollment,
    ) -> Result<(Value, Zeroizing<String>), String> {
        let result = self
            .request(
                reqwest::Method::POST,
                "/api/mfa/passkey/start",
                Some(json!({
                    "user_id": enrollment.user_id,
                    "enrollment_token": enrollment.token.as_str(),
                })),
                None,
            )
            .await?;
        parse_passkey_challenge(&result)
    }
    pub async fn initial_passkey_finish(
        &self,
        enrollment: &Enrollment,
        ceremony: &str,
        credential: Value,
        label: &str,
    ) -> Result<Uuid, String> {
        let result = self
            .request(
                reqwest::Method::POST,
                "/api/mfa/passkey/finish",
                Some(json!({
                    "user_id": enrollment.user_id,
                    "enrollment_token": enrollment.token.as_str(),
                    "ceremony": ceremony,
                    "credential": credential,
                    "label": label,
                })),
                None,
            )
            .await?;
        identifier(&result["id"])
    }
    pub async fn passkey_login_start(
        &self,
        challenge: &str,
    ) -> Result<(Value, Zeroizing<String>), String> {
        let result = self
            .request(
                reqwest::Method::POST,
                "/api/login/passkey/start",
                Some(json!({ "challenge": challenge })),
                None,
            )
            .await?;
        parse_passkey_challenge(&result)
    }
    pub async fn passkey_login_finish(
        &self,
        challenge: &str,
        ceremony: &str,
        credential: Value,
        device_label: Option<&str>,
    ) -> Result<LoginSession, String> {
        let label = device_label
            .map(str::to_owned)
            .unwrap_or_else(Self::default_device_label);
        let result = self
            .request(
                reqwest::Method::POST,
                "/api/login/passkey/finish",
                Some(json!({
                    "challenge": challenge,
                    "ceremony": ceremony,
                    "credential": credential,
                    "device_label": label,
                })),
                None,
            )
            .await?;
        parse_session_response(&result)
    }
    pub async fn passkey_list(&self, token: &str) -> Result<Vec<(Uuid, String, i64)>, String> {
        let result = self
            .request(reqwest::Method::GET, "/api/passkeys", None, Some(token))
            .await?;
        result["passkeys"]
            .as_array()
            .ok_or("invalid server response")?
            .iter()
            .map(|row| {
                Ok((
                    identifier(&row["id"])?,
                    row["label"]
                        .as_str()
                        .ok_or("invalid server response")?
                        .to_owned(),
                    integer(row, "created_unix")?,
                ))
            })
            .collect()
    }
    pub async fn passkey_registration_start(
        &self,
        token: &str,
        totp_code: &str,
    ) -> Result<(Value, Zeroizing<String>), String> {
        let result = self
            .request(
                reqwest::Method::POST,
                "/api/passkeys/register/start",
                Some(json!({ "code": totp_code })),
                Some(token),
            )
            .await?;
        parse_passkey_challenge(&result)
    }
    pub async fn passkey_registration_finish(
        &self,
        token: &str,
        ceremony: &str,
        credential: Value,
        label: &str,
    ) -> Result<Uuid, String> {
        let result = self
            .request(
                reqwest::Method::POST,
                "/api/passkeys/register/finish",
                Some(json!({ "ceremony": ceremony, "credential": credential, "label": label })),
                Some(token),
            )
            .await?;
        identifier(&result["id"])
    }
    pub async fn passkey_revoke(&self, token: &str, id: Uuid, totp_code: &str) -> Result<(), String> {
        self.request(
            reqwest::Method::DELETE,
            &format!("/api/passkeys/{id}"),
            Some(json!({ "code": totp_code })),
            Some(token),
        )
        .await?;
        Ok(())
    }
    pub async fn passkey_revoke_start(
        &self,
        token: &str,
        id: Uuid,
    ) -> Result<(Value, Zeroizing<String>), String> {
        let result = self
            .request(
                reqwest::Method::POST,
                &format!("/api/passkeys/{id}/revoke/passkey/start"),
                None,
                Some(token),
            )
            .await?;
        parse_passkey_challenge(&result)
    }
    pub async fn passkey_revoke_finish(
        &self,
        token: &str,
        id: Uuid,
        ceremony: &str,
        credential: Value,
    ) -> Result<(), String> {
        self.request(
            reqwest::Method::POST,
            &format!("/api/passkeys/{id}/revoke/passkey/finish"),
            Some(json!({ "ceremony": ceremony, "credential": credential })),
            Some(token),
        )
        .await?;
        Ok(())
    }
    pub async fn passkey_add_verify_start(
        &self,
        token: &str,
    ) -> Result<(Value, Zeroizing<String>), String> {
        let result = self
            .request(
                reqwest::Method::POST,
                "/api/passkeys/add/passkey/verify/start",
                None,
                Some(token),
            )
            .await?;
        parse_passkey_challenge(&result)
    }
    pub async fn passkey_add_verify_finish(
        &self,
        token: &str,
        ceremony: &str,
        credential: Value,
    ) -> Result<Zeroizing<String>, String> {
        let result = self
            .request(
                reqwest::Method::POST,
                "/api/passkeys/add/passkey/verify/finish",
                Some(json!({ "ceremony": ceremony, "credential": credential })),
                Some(token),
            )
            .await?;
        Ok(Zeroizing::new(
            result["grant"]
                .as_str()
                .ok_or("invalid server response")?
                .to_owned(),
        ))
    }
    pub async fn passkey_add_register_start(
        &self,
        token: &str,
        grant: &str,
    ) -> Result<(Value, Zeroizing<String>), String> {
        let result = self
            .request(
                reqwest::Method::POST,
                "/api/passkeys/add/passkey/register/start",
                Some(json!({ "grant": grant })),
                Some(token),
            )
            .await?;
        parse_passkey_challenge(&result)
    }
    pub async fn passkey_add_register_finish(
        &self,
        token: &str,
        grant: &str,
        ceremony: &str,
        credential: Value,
        label: &str,
    ) -> Result<Uuid, String> {
        let result = self
            .request(
                reqwest::Method::POST,
                "/api/passkeys/add/passkey/register/finish",
                Some(json!({ "grant": grant, "ceremony": ceremony, "credential": credential, "label": label })),
                Some(token),
            )
            .await?;
        identifier(&result["id"])
    }
}

fn parse_session_response(value: &Value) -> Result<LoginSession, String> {
    Ok(LoginSession {
        id: identifier(&value["session_id"])?,
        token: Zeroizing::new(
            value["session_token"]
                .as_str()
                .ok_or("invalid server response")?
                .to_owned(),
        ),
    })
}

fn parse_passkey_challenge(value: &Value) -> Result<(Value, Zeroizing<String>), String> {
    let options = value.get("options").cloned().ok_or("invalid server response")?;
    if options.is_null() {
        return Err("invalid server response".into());
    }
    let ceremony = Zeroizing::new(
        value["ceremony"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or("invalid server response")?
            .to_owned(),
    );
    Ok((options, ceremony))
}

fn parse_dream_config(value: &Value) -> Result<DreamConfigStatus, String> {
    Ok(DreamConfigStatus {
        owner_id: identifier(&value["owner_id"])?,
        enabled: value["enabled"]
            .as_bool()
            .ok_or("invalid server response")?,
        interval_seconds: integer(value, "interval_seconds")?,
        next_due_unix: value["next_due_unix"].as_i64(),
        last_run_unix: value["last_run_unix"].as_i64(),
    })
}
