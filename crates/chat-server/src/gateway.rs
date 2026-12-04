//! Model gateway supporting OpenAI, DeepSeek, Google Gemini, and Agnes AI.
//! All inputs are validated before budget reservation; successful calls auto-settle
//! against configured TOML model pricing while pre-dispatch rejections release funds.
use chat_auth::Registration;
use chat_budget::{DispatchError, Ledger};
use chat_core::{
    AnswerLanguage, Capability, Catalog, Modality, Model, UsageMetrics,
    conversation::{Content, Conversation, MemoryPolicy, Role},
};
use chat_providers::{
    DeltaKind, Error as ProviderError, GenerationOptions, Image, ImageResolver, Response,
    ResponsesClient, Usage, agnes::AgnesClient, gemini::GeminiClient,
};
use serde_json::{Value, json};
use std::{
    future::Future,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use uuid::Uuid;

/// A prevalidated, immutable mapping from application use to a gateway.
#[derive(Clone)]
pub struct GatewaySet {
    usages: std::collections::BTreeMap<String, Gateway>,
    audio: std::collections::BTreeMap<String, AsrGateway>,
    tools: std::collections::BTreeMap<String, ToolGateway>,
    live: std::collections::BTreeMap<String, LiveGateway>,
    catalog: Option<Catalog>,
}

/// Shared immutable snapshots; replacement never mutates an in-flight request.
#[derive(Clone)]
pub struct GatewayRegistry(Arc<std::sync::RwLock<GatewaySet>>);
impl GatewayRegistry {
    pub fn new(initial: GatewaySet) -> Self {
        Self(Arc::new(std::sync::RwLock::new(initial)))
    }
    pub fn snapshot(&self) -> Result<GatewaySet, &'static str> {
        self.0
            .read()
            .map(|value| value.clone())
            .map_err(|_| "gateway lock poisoned")
    }
    pub fn replace(&self, candidate: GatewaySet) -> Result<(), &'static str> {
        *self.0.write().map_err(|_| "gateway lock poisoned")? = candidate;
        Ok(())
    }
}
impl GatewaySet {
    pub fn new(usages: std::collections::BTreeMap<String, Gateway>) -> Result<Self, &'static str> {
        if usages.len() > 64
            || !usages.contains_key("conversation")
            || usages.keys().any(|key| !valid_usage(key))
        {
            return Err("invalid gateway usages");
        }
        Ok(Self {
            usages,
            audio: Default::default(),
            tools: Default::default(),
            live: Default::default(),
            catalog: None,
        })
    }
    pub fn get(&self, usage: &str) -> Option<&Gateway> {
        self.usages.get(usage)
    }
    pub fn asr(&self, usage: &str) -> Option<&AsrGateway> {
        self.audio.get(usage)
    }
    pub fn asr_iter(&self) -> impl Iterator<Item = (&str, &AsrGateway)> {
        self.audio
            .iter()
            .map(|(key, gateway)| (key.as_str(), gateway))
    }
    pub fn tool(&self, usage: &str) -> Option<&ToolGateway> {
        self.tools.get(usage)
    }
    pub fn tool_iter(&self) -> impl Iterator<Item = (&str, &ToolGateway)> {
        self.tools
            .iter()
            .map(|(key, gateway)| (key.as_str(), gateway))
    }
    pub fn live(&self, usage: &str) -> Option<&LiveGateway> {
        self.live.get(usage)
    }
    pub fn live_iter(&self) -> impl Iterator<Item = (&str, &LiveGateway)> {
        self.live
            .iter()
            .map(|(key, gateway)| (key.as_str(), gateway))
    }
    pub fn catalog(&self) -> Option<&Catalog> {
        self.catalog.as_ref()
    }
    pub fn with_catalog(mut self, catalog: Catalog) -> Self {
        self.catalog = Some(catalog);
        self
    }
    pub fn iter(&self) -> impl Iterator<Item = (&str, &Gateway)> {
        self.usages
            .iter()
            .map(|(key, gateway)| (key.as_str(), gateway))
    }
}
fn valid_usage(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RoutePolicyFile {
    usages: std::collections::BTreeMap<String, RoutePolicy>,
}
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RoutePolicy {
    key_env: Option<String>,
    key_file: Option<String>,
    max_microusd: i64,
    #[serde(default)]
    max_output_tokens: u32,
}

/// Resolve chat, ASR, tool, and live usages from the validated model catalog.
pub enum KeySource<'a> {
    Environment(&'a str),
    File(&'a std::path::Path),
}
pub fn from_policy_toml(
    source: &str,
    catalog: &Catalog,
    ledger: Ledger,
    mut key: impl FnMut(KeySource<'_>) -> Option<zeroize::Zeroizing<String>>,
) -> Result<GatewaySet, &'static str> {
    if source.len() > 128 * 1024 || catalog.validate().is_err() {
        return Err("invalid gateway policy");
    }
    let policy: RoutePolicyFile = toml::from_str(source).map_err(|_| "invalid gateway policy")?;
    if policy.usages.len() > 64 || !policy.usages.contains_key("conversation") {
        return Err("invalid gateway usages");
    }
    let mut gateways = std::collections::BTreeMap::new();
    let mut audio = std::collections::BTreeMap::new();
    let mut tools = std::collections::BTreeMap::new();
    let mut live = std::collections::BTreeMap::new();
    for (usage, entry) in policy.usages {
        if !valid_usage(&usage) {
            return Err("invalid gateway policy");
        }
        let source = match (&entry.key_env, &entry.key_file) {
            (Some(name), None)
                if !name.is_empty()
                    && name.len() <= 128
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_') =>
            {
                KeySource::Environment(name)
            }
            (None, Some(path))
                if !path.is_empty()
                    && path.len() <= 4096
                    && !path.contains('\0')
                    && std::path::Path::new(path).is_absolute() =>
            {
                KeySource::File(std::path::Path::new(path))
            }
            _ => return Err("invalid gateway key source"),
        };
        let route = catalog
            .routes
            .get(&usage)
            .ok_or("gateway usage missing from catalog")?;
        let model = catalog
            .models
            .get(&route.model)
            .ok_or("gateway model missing")?
            .clone();
        let secret = key(source).ok_or("gateway key unavailable")?;
        match route.capability {
            Capability::Chat => {
                gateways.insert(
                    usage,
                    Gateway::fixed(
                        ledger.clone(),
                        model,
                        secret.to_string(),
                        entry.max_microusd,
                        entry.max_output_tokens,
                    )?,
                );
            }
            Capability::Asr => {
                audio.insert(
                    usage,
                    AsrGateway::fixed(
                        ledger.clone(),
                        model,
                        secret.to_string(),
                        entry.max_microusd,
                    )?,
                );
            }
            Capability::Search | Capability::Ocr | Capability::Tts | Capability::ImageGeneration => {
                tools.insert(
                    usage,
                    ToolGateway::fixed(
                        ledger.clone(),
                        route.capability,
                        model,
                        secret.to_string(),
                        entry.max_microusd,
                    )?,
                );
            }
            Capability::Live | Capability::Translation => {
                live.insert(
                    usage,
                    LiveGateway::fixed(
                        ledger.clone(),
                        route.capability,
                        model,
                        secret.to_string(),
                        entry.max_microusd,
                    )?,
                );
            }
        }
    }
    let mut set = GatewaySet::new(gateways)?;
    set.audio = audio;
    set.tools = tools;
    set.live = live;
    set.catalog = Some(catalog.clone());
    Ok(set)
}

async fn ensure_default_user_account(ledger: &Ledger, user: Uuid) -> Result<(), GatewayError> {
    if let Some(default_limit) = ledger
        .default_user_limit()
        .await
        .map_err(|e| GatewayError::Budget(DispatchError::Reservation(e)))?
    {
        ledger
            .ensure_user_account(user, default_limit)
            .await
            .map_err(|e| GatewayError::Budget(DispatchError::Reservation(e)))?;
    }
    Ok(())
}

async fn reserve_session_prompt(
    ledger: &Ledger,
    session: (&Registration, &str),
    request_id: Uuid,
    max_cost: i64,
    conversation_id: Uuid,
    leaf: Uuid,
) -> Result<Uuid, GatewayError> {
    let (_, user) = session
        .0
        .authenticate_session(session.1)
        .await
        .map_err(GatewayError::Auth)?;
    ensure_default_user_account(ledger, user).await?;
    let mut tx = ledger
        .begin_transaction()
        .await
        .map_err(|e| GatewayError::Budget(DispatchError::Reservation(e)))?;
    let (_, locked_user) = session
        .0
        .lock_session(&mut tx, session.1)
        .await
        .map_err(GatewayError::Auth)?;
    Ledger::reserve_and_mark_prompt(&mut tx, request_id, locked_user, max_cost, conversation_id, leaf)
        .await
        .map_err(|e| GatewayError::Budget(DispatchError::Reservation(e)))?;
    tx.commit()
        .await
        .map_err(|_| GatewayError::Budget(DispatchError::DispatchMark(chat_budget::Error::Database)))?;
    Ok(locked_user)
}

async fn reserve_session_tool(
    ledger: &Ledger,
    session: (&Registration, &str),
    request_id: Uuid,
    max_cost: i64,
) -> Result<Uuid, GatewayError> {
    let (_, user) = session
        .0
        .authenticate_session(session.1)
        .await
        .map_err(GatewayError::Auth)?;
    ensure_default_user_account(ledger, user).await?;
    let mut tx = ledger
        .begin_transaction()
        .await
        .map_err(|e| GatewayError::Budget(DispatchError::Reservation(e)))?;
    let (_, locked_user) = session
        .0
        .lock_session(&mut tx, session.1)
        .await
        .map_err(GatewayError::Auth)?;
    Ledger::reserve_and_mark_tool(&mut tx, request_id, locked_user, max_cost)
        .await
        .map_err(|e| GatewayError::Budget(DispatchError::Reservation(e)))?;
    tx.commit()
        .await
        .map_err(|_| GatewayError::Budget(DispatchError::DispatchMark(chat_budget::Error::Database)))?;
    Ok(locked_user)
}

fn is_deterministic_pre_dispatch_error(err: &ProviderError) -> bool {
    matches!(
        err,
        ProviderError::InvalidEndpoint
            | ProviderError::InvalidKey
            | ProviderError::InvalidModel
            | ProviderError::InvalidInput
            | ProviderError::UnsupportedProtocol
            | ProviderError::UnsupportedAttachment
            | ProviderError::AttachmentUnavailable
            | ProviderError::UnsupportedInputHistory
            | ProviderError::RequestTooLarge
            | ProviderError::Http(400..=429)
    )
}

fn metrics_from_usage(usage: Option<&Usage>) -> UsageMetrics {
    let u = usage.cloned().unwrap_or(Usage {
        input_tokens: 0,
        output_tokens: 0,
    });
    UsageMetrics {
        input_tokens: u.input_tokens,
        output_tokens: u.output_tokens,
        ..Default::default()
    }
}

async fn settle_or_release<T>(
    ledger: &Ledger,
    model: &Model,
    request_id: Uuid,
    user: Uuid,
    _max_cost: i64,
    result: Result<(T, UsageMetrics), ProviderError>,
) -> Result<(T, i64), GatewayError> {
    match result {
        Ok((value, metrics)) => {
            let cost = model.pricing.estimate_microusd(metrics).max(0);
            ledger
                .settle_auto(request_id, user, cost)
                .await
                .map_err(|_| GatewayError::Budget(DispatchError::UnknownOutcome))?;
            Ok((value, cost))
        }
        Err(err) => {
            if is_deterministic_pre_dispatch_error(&err) {
                let _ = ledger.release_on_failure(request_id, user).await;
            }
            Err(GatewayError::Budget(DispatchError::UnknownOutcome))
        }
    }
}

/// A configured ASR route. Credentials and upstream endpoint remain server-side.
#[derive(Clone)]
pub struct AsrGateway {
    ledger: Ledger,
    model: Model,
    key: Arc<zeroize::Zeroizing<String>>,
    max_cost: i64,
    quote_id: Uuid,
}
pub struct AsrResult {
    pub text: String,
    pub duration_ms: Option<u64>,
    pub languages: Vec<String>,
    pub usage: Option<serde_json::Value>,
    pub provider_request_id: Option<String>,
    pub actual_microusd: i64,
}
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AsrOptions {
    pub format: String,
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub keywords: Vec<String>,
    #[serde(default)]
    pub languages: Vec<String>,
    #[serde(default)]
    pub temperature: Option<f32>,
}
impl AsrGateway {
    fn fixed(
        ledger: Ledger,
        model: Model,
        key: String,
        max_cost: i64,
    ) -> Result<Self, &'static str> {
        if max_cost <= 0
            || key.trim().is_empty()
            || !chat_providers::supports(&model, Capability::Asr)
        {
            return Err("invalid ASR policy");
        }
        match model.protocol.as_str() {
            "openai_transcription" => {
                chat_providers::openai_transcription::Client::new(key.clone())
                    .map_err(|_| "invalid ASR key")?;
            }
            "deepseek_asr" => {
                chat_providers::deepseek_tools::DeepSeekTools::new(
                    "https://api.deepseek.com/",
                    key.clone(),
                )
                .map_err(|_| "invalid ASR key")?;
            }
            "gemini_asr" => {
                GeminiClient::new(key.clone()).map_err(|_| "invalid ASR key")?;
            }
            _ => return Err("unsupported ASR protocol"),
        }
        Ok(Self {
            ledger,
            model,
            key: Arc::new(zeroize::Zeroizing::new(key)),
            max_cost,
            quote_id: Uuid::new_v4(),
        })
    }
    pub fn model_name(&self) -> &str {
        &self.model.name
    }
    pub fn model_id(&self) -> &str {
        &self.model.model_id
    }
    pub fn protocol(&self) -> &str {
        &self.model.protocol
    }
    pub fn quote_id(&self) -> Uuid {
        self.quote_id
    }
    pub fn max_cost(&self) -> i64 {
        self.max_cost
    }
    pub async fn run(
        &self,
        session: (&Registration, &str),
        request: Uuid,
        audio: zeroize::Zeroizing<Vec<u8>>,
        options: AsrOptions,
    ) -> Result<AsrResult, GatewayError> {
        use chat_providers::openai_transcription::AudioFormat;
        let format = match options.format.as_str() {
            "flac" => AudioFormat::Flac,
            "mp3" => AudioFormat::Mp3,
            "mp4" => AudioFormat::Mp4,
            "mpeg" => AudioFormat::Mpeg,
            "mpga" => AudioFormat::Mpga,
            "m4a" => AudioFormat::M4a,
            "ogg" => AudioFormat::Ogg,
            "wav" => AudioFormat::Wav,
            "webm" => AudioFormat::Webm,
            _ => return Err(GatewayError::Invalid),
        };
        if audio.is_empty()
            || audio.len() > chat_providers::openai_transcription::MAX_FILE_BYTES
        {
            return Err(GatewayError::Invalid);
        }
        let opts = chat_providers::openai_transcription::Options {
            prompt: options.prompt.clone(),
            keywords: options.keywords.clone(),
            languages: options.languages.clone(),
            temperature: options.temperature,
        };
        if self.model.protocol == "openai_transcription" {
            if opts.validate().is_err() {
                return Err(GatewayError::Invalid);
            }
        } else if self.model.protocol == "deepseek_asr" {
            if options.prompt.is_some()
                || !options.keywords.is_empty()
                || !options.languages.is_empty()
                || options.temperature.is_some()
                || chat_providers::audio::validate_asr(&audio).is_err()
            {
                return Err(GatewayError::Invalid);
            }
        } else if self.model.protocol == "gemini_asr" && audio.len() > 14 * 1024 * 1024 {
            return Err(GatewayError::Invalid);
        }

        let user = reserve_session_tool(&self.ledger, session, request, self.max_cost).await?;
        let upstream: Result<(AsrResult, UsageMetrics), ProviderError> = match self.model.protocol.as_str() {
            "openai_transcription" => {
                let client =
                    chat_providers::openai_transcription::Client::new(self.key.to_string());
                match client {
                    Err(e) => Err(e),
                    Ok(c) => c.transcribe(&self.model, audio, format, &opts).await.map(|r| {
                        let m = UsageMetrics {
                            seconds: 1,
                            requests: 1,
                            ..Default::default()
                        };
                        (
                            AsrResult {
                                text: r.text,
                                duration_ms: None,
                                languages: r.languages.into_iter().map(|l| l.code).collect(),
                                usage: r.usage,
                                provider_request_id: None,
                                actual_microusd: 0,
                            },
                            m,
                        )
                    }),
                }
            }
            "gemini_asr" => match GeminiClient::new(self.key.to_string()) {
                Err(e) => Err(e),
                Ok(c) => {
                    let (_, mime) = format.file_metadata();
                    let gopts = chat_providers::gemini::TranscribeOptions {
                        mime_type: mime.into(),
                        smart_transcription: true,
                        custom_vocabulary: options.keywords,
                        diarization: false,
                        prompt: options.prompt,
                    };
                    c.transcribe(&self.model, &audio, &gopts).await.map(|r| {
                        let m = metrics_from_usage(r.usage.as_ref());
                        (
                            AsrResult {
                                text: r.text,
                                duration_ms: None,
                                languages: Vec::new(),
                                usage: r.usage.map(|u| {
                                    json!({"input_tokens": u.input_tokens, "output_tokens": u.output_tokens})
                                }),
                                provider_request_id: None,
                                actual_microusd: 0,
                            },
                            m,
                        )
                    })
                }
            },
            _ => match chat_providers::deepseek_tools::DeepSeekTools::new(
                "https://api.deepseek.com/",
                self.key.to_string(),
            ) {
                Err(e) => Err(e),
                Ok(c) => c.transcribe(&self.model, "audio", audio.to_vec()).await.map(|r| {
                    let m = UsageMetrics {
                        seconds: r.duration_ms.div_ceil(1000).max(1),
                        requests: 1,
                        ..Default::default()
                    };
                    (
                        AsrResult {
                            text: r.text,
                            duration_ms: Some(r.duration_ms),
                            languages: Vec::new(),
                            usage: None,
                            provider_request_id: Some(r.request_id),
                            actual_microusd: 0,
                        },
                        m,
                    )
                }),
            },
        };
        let (mut res, cost) =
            settle_or_release(&self.ledger, &self.model, request, user, self.max_cost, upstream)
                .await?;
        res.actual_microusd = cost;
        Ok(res)
    }
}

/// Configured non-chat tool route (Search/Fetch, OCR, TTS, or Image Generation).
#[derive(Clone)]
pub struct ToolGateway {
    ledger: Ledger,
    capability: Capability,
    model: Model,
    key: Arc<zeroize::Zeroizing<String>>,
    max_cost: i64,
    quote_id: Uuid,
}

pub struct ToolOutput<T> {
    pub value: T,
    pub actual_microusd: i64,
}

impl ToolGateway {
    fn fixed(
        ledger: Ledger,
        capability: Capability,
        model: Model,
        key: String,
        max_cost: i64,
    ) -> Result<Self, &'static str> {
        if max_cost <= 0 || key.trim().is_empty() || !chat_providers::supports(&model, capability) {
            return Err("invalid tool policy");
        }
        match (capability, model.protocol.as_str()) {
            (Capability::Search, "deepseek_search")
            | (Capability::Ocr, "deepseek_ocr")
            | (Capability::Tts, "deepseek_tts") => {
                chat_providers::deepseek_tools::DeepSeekTools::new(
                    "https://api.deepseek.com/",
                    key.clone(),
                )
                .map_err(|_| "invalid tool key")?;
            }
            (Capability::Tts, "gemini_tts") | (Capability::ImageGeneration, "gemini_images") => {
                GeminiClient::new(key.clone()).map_err(|_| "invalid tool key")?;
            }
            (Capability::ImageGeneration, "openai_images") => {
                chat_providers::openai_images::ImageClient::new(key.clone())
                    .map_err(|_| "invalid tool key")?;
            }
            (Capability::ImageGeneration, "agnes_images") => {
                AgnesClient::new(key.clone()).map_err(|_| "invalid tool key")?;
            }
            _ => return Err("unsupported tool capability"),
        }
        Ok(Self {
            ledger,
            capability,
            model,
            key: Arc::new(zeroize::Zeroizing::new(key)),
            max_cost,
            quote_id: Uuid::new_v4(),
        })
    }
    pub fn capability(&self) -> Capability {
        self.capability
    }
    pub fn model_name(&self) -> &str {
        &self.model.name
    }
    pub fn model_id(&self) -> &str {
        &self.model.model_id
    }
    pub fn protocol(&self) -> &str {
        &self.model.protocol
    }
    pub fn quote_id(&self) -> Uuid {
        self.quote_id
    }
    pub fn max_cost(&self) -> i64 {
        self.max_cost
    }
    pub async fn run_search(
        &self,
        session: (&Registration, &str),
        request: Uuid,
        query: &str,
        count: u8,
        need_content: bool,
    ) -> Result<ToolOutput<chat_providers::deepseek_tools::SearchResponse>, GatewayError> {
        if self.capability != Capability::Search
            || query.trim().is_empty()
            || query.len() > 4096
            || !(1..=20).contains(&count)
        {
            return Err(GatewayError::Invalid);
        }
        let req = chat_providers::deepseek_tools::SearchRequest {
            query,
            count,
            ori_question: None,
            localization: None,
            need_content,
        };
        let client = chat_providers::deepseek_tools::DeepSeekTools::new(
            "https://api.deepseek.com/",
            self.key.to_string(),
        )
        .map_err(|_| GatewayError::Invalid)?;
        let user = reserve_session_tool(&self.ledger, session, request, self.max_cost).await?;
        let res = client.search(&self.model, &req).await.map(|r| {
            (
                r,
                UsageMetrics {
                    requests: 1,
                    ..Default::default()
                },
            )
        });
        let (value, actual_microusd) =
            settle_or_release(&self.ledger, &self.model, request, user, self.max_cost, res).await?;
        Ok(ToolOutput {
            value,
            actual_microusd,
        })
    }
    pub async fn run_fetch(
        &self,
        session: (&Registration, &str),
        request: Uuid,
        url: &str,
    ) -> Result<ToolOutput<chat_providers::deepseek_tools::FetchResponse>, GatewayError> {
        if self.capability != Capability::Search || !chat_providers::search::valid_url(url) {
            return Err(GatewayError::Invalid);
        }
        let client = chat_providers::deepseek_tools::DeepSeekTools::new(
            "https://api.deepseek.com/",
            self.key.to_string(),
        )
        .map_err(|_| GatewayError::Invalid)?;
        let user = reserve_session_tool(&self.ledger, session, request, self.max_cost).await?;
        let res = client.fetch(&self.model, url).await.map(|r| {
            (
                r,
                UsageMetrics {
                    requests: 1,
                    ..Default::default()
                },
            )
        });
        let (value, actual_microusd) =
            settle_or_release(&self.ledger, &self.model, request, user, self.max_cost, res).await?;
        Ok(ToolOutput {
            value,
            actual_microusd,
        })
    }
    pub async fn run_ocr(
        &self,
        session: (&Registration, &str),
        request: Uuid,
        bytes: Vec<u8>,
        purpose: chat_providers::deepseek_tools::OcrPurpose,
    ) -> Result<ToolOutput<chat_providers::deepseek_tools::OcrResponse>, GatewayError> {
        if self.capability != Capability::Ocr || bytes.is_empty() || bytes.len() > 40 * 1024 * 1024
        {
            return Err(GatewayError::Invalid);
        }
        let client = chat_providers::deepseek_tools::DeepSeekTools::new(
            "https://api.deepseek.com/",
            self.key.to_string(),
        )
        .map_err(|_| GatewayError::Invalid)?;
        let user = reserve_session_tool(&self.ledger, session, request, self.max_cost).await?;
        let res = client.ocr(&self.model, "document", bytes, purpose).await.map(|r| {
            let pages = r.pages.len().max(1) as u32;
            (
                r,
                UsageMetrics {
                    pages,
                    requests: 1,
                    ..Default::default()
                },
            )
        });
        let (value, actual_microusd) =
            settle_or_release(&self.ledger, &self.model, request, user, self.max_cost, res).await?;
        Ok(ToolOutput {
            value,
            actual_microusd,
        })
    }
    pub async fn run_tts(
        &self,
        session: (&Registration, &str),
        request: Uuid,
        text: &str,
        voice_name: Option<&str>,
        language_code: Option<&str>,
        format: chat_providers::deepseek_tools::AudioFormat,
        filter_markdown: bool,
    ) -> Result<ToolOutput<(String, Vec<u8>)>, GatewayError> {
        let chars = chat_providers::deepseek_tts_character_estimate(text);
        if self.capability != Capability::Tts || text.trim().is_empty() || chars > 10_000 {
            return Err(GatewayError::Invalid);
        }
        let user = reserve_session_tool(&self.ledger, session, request, self.max_cost).await?;
        let res: Result<((String, Vec<u8>), UsageMetrics), ProviderError> =
            if self.model.protocol == "gemini_tts" {
                match GeminiClient::new(self.key.to_string()) {
                    Err(e) => Err(e),
                    Ok(client) => {
                        let req = chat_providers::gemini::TtsRequest {
                            text: text.to_owned(),
                            voice_name: voice_name.map(str::to_owned),
                            language_code: language_code.map(str::to_owned),
                            style_prompt: None,
                        };
                        client.synthesize(&self.model, &req).await.map(|speech| {
                            let m = UsageMetrics {
                                chars,
                                requests: 1,
                                ..Default::default()
                            };
                            ((speech.mime_type, speech.bytes.to_vec()), m)
                        })
                    }
                }
            } else {
                let voice = match voice_name {
                    Some("tide") => chat_providers::deepseek_tools::Voice::Tide,
                    _ => chat_providers::deepseek_tools::Voice::Stella,
                };
                match chat_providers::deepseek_tools::DeepSeekTools::new(
                    "https://api.deepseek.com/",
                    self.key.to_string(),
                ) {
                    Err(e) => Err(e),
                    Ok(client) => client
                        .synthesize(&self.model, text, voice, format, filter_markdown)
                        .await
                        .map(|s| {
                            (
                                ("audio/wav".to_owned(), s.bytes),
                                UsageMetrics {
                                    chars,
                                    requests: 1,
                                    ..Default::default()
                                },
                            )
                        }),
                }
            };
        let (value, actual_microusd) =
            settle_or_release(&self.ledger, &self.model, request, user, self.max_cost, res).await?;
        Ok(ToolOutput {
            value,
            actual_microusd,
        })
    }
    pub async fn run_image_gen(
        &self,
        session: (&Registration, &str),
        request: Uuid,
        options: chat_providers::openai_images::CreateRequest,
    ) -> Result<ToolOutput<chat_providers::openai_images::Generated>, GatewayError> {
        if self.capability != Capability::ImageGeneration
            || options.prompt.trim().is_empty()
            || !(1..=4).contains(&options.n)
        {
            return Err(GatewayError::Invalid);
        }
        let user = reserve_session_tool(&self.ledger, session, request, self.max_cost).await?;
        let res: Result<(chat_providers::openai_images::Generated, UsageMetrics), ProviderError> =
            match self.model.protocol.as_str() {
                "gemini_images" => match GeminiClient::new(self.key.to_string()) {
                    Err(e) => Err(e),
                    Ok(client) => {
                        let req = chat_providers::gemini::ImageRequest {
                            prompt: options.prompt,
                            input_images: Vec::new(),
                            aspect_ratio: None,
                            image_size: options.size,
                        };
                        client.generate_image(&self.model, &req).await.map(|g| {
                            let count = g.images.len().max(1) as u32;
                            (
                                g,
                                UsageMetrics {
                                    images: count,
                                    requests: 1,
                                    ..Default::default()
                                },
                            )
                        })
                    }
                },
                "agnes_images" => match AgnesClient::new(self.key.to_string()) {
                    Err(e) => Err(e),
                    Ok(client) => {
                        let req = chat_providers::agnes::ImageRequest {
                            prompt: options.prompt,
                            resolution: options.size,
                            ratio: None,
                            n: options.n,
                        };
                        client.generate_image(&self.model, &req).await.map(|g| {
                            let count = g.images.len().max(1) as u32;
                            (
                                g,
                                UsageMetrics {
                                    images: count,
                                    requests: 1,
                                    ..Default::default()
                                },
                            )
                        })
                    }
                },
                _ => {
                    if options.body(&self.model).is_err() {
                        let _ = self.ledger.release_on_failure(request, user).await;
                        return Err(GatewayError::Invalid);
                    }
                    match chat_providers::openai_images::ImageClient::new(self.key.to_string()) {
                        Err(e) => Err(e),
                        Ok(client) => client
                            .with_client_request_id(request)
                            .generate(&self.model, &options)
                            .await
                            .map(|g| {
                                let count = g.images.len().max(1) as u32;
                                (
                                    g,
                                    UsageMetrics {
                                        images: count,
                                        requests: 1,
                                        ..Default::default()
                                    },
                                )
                            }),
                    }
                }
            };
        let (value, actual_microusd) =
            settle_or_release(&self.ledger, &self.model, request, user, self.max_cost, res).await?;
        Ok(ToolOutput {
            value,
            actual_microusd,
        })
    }
}

/// Configured Live/Translation/Realtime gateway for minting bounded ephemeral sessions.
#[derive(Clone)]
pub struct LiveGateway {
    ledger: Ledger,
    capability: Capability,
    model: Model,
    key: Arc<zeroize::Zeroizing<String>>,
    max_cost: i64,
    quote_id: Uuid,
}

pub struct LiveEphemeralSession {
    pub endpoint: String,
    pub model_id: String,
    pub protocol: String,
    pub ephemeral_secret: Option<String>,
    pub expires_at: Option<i64>,
    pub setup: Option<Value>,
    pub actual_microusd: i64,
}

impl LiveGateway {
    fn fixed(
        ledger: Ledger,
        capability: Capability,
        model: Model,
        key: String,
        max_cost: i64,
    ) -> Result<Self, &'static str> {
        if max_cost <= 0 || key.trim().is_empty() || !chat_providers::supports(&model, capability) {
            return Err("invalid live policy");
        }
        Ok(Self {
            ledger,
            capability,
            model,
            key: Arc::new(zeroize::Zeroizing::new(key)),
            max_cost,
            quote_id: Uuid::new_v4(),
        })
    }
    pub fn capability(&self) -> Capability {
        self.capability
    }
    pub fn model_name(&self) -> &str {
        &self.model.name
    }
    pub fn model_id(&self) -> &str {
        &self.model.model_id
    }
    pub fn protocol(&self) -> &str {
        &self.model.protocol
    }
    pub fn quote_id(&self) -> Uuid {
        self.quote_id
    }
    pub fn max_cost(&self) -> i64 {
        self.max_cost
    }
    pub async fn create_ephemeral(
        &self,
        session: (&Registration, &str),
        request: Uuid,
        target_language: Option<&str>,
        instructions: Option<&str>,
        voice: Option<&str>,
    ) -> Result<LiveEphemeralSession, GatewayError> {
        let user = reserve_session_tool(&self.ledger, session, request, self.max_cost).await?;
        let upstream: Result<(LiveEphemeralSession, UsageMetrics), ProviderError> = async {
            match self.model.protocol.as_str() {
                "openai_realtime" => {
                    let cfg = chat_providers::openai_realtime::AudioSessionConfig {
                        instructions: instructions.unwrap_or("Be concise.").into(),
                        voice: voice.unwrap_or("alloy").into(),
                        max_output_tokens: 1024,
                        output_modalities: vec!["audio".into(), "text".into()],
                        turn_detection: chat_providers::openai_realtime::TurnDetection::server_vad(),
                    };
                    let endpoint = chat_providers::openai_realtime::ws_endpoint(&self.model)?;
                    let secret = chat_providers::openai_realtime::create_realtime_client_secret(
                        &self.model,
                        self.key.to_string(),
                        &cfg,
                    )
                    .await?;
                    Ok((
                        LiveEphemeralSession {
                            endpoint: endpoint.to_string(),
                            model_id: self.model.model_id.clone(),
                            protocol: self.model.protocol.clone(),
                            ephemeral_secret: Some(secret.value),
                            expires_at: secret.expires_at,
                            setup: cfg.update_event().ok(),
                            actual_microusd: 0,
                        },
                        UsageMetrics {
                            requests: 1,
                            ..Default::default()
                        },
                    ))
                }
                "openai_realtime_translation" => {
                    let mut sess = chat_providers::openai_realtime::TranslationSession::new(
                        target_language.unwrap_or("en"),
                    );
                    sess.voice = voice.map(str::to_owned);
                    sess.instructions = instructions.map(str::to_owned);
                    let endpoint = chat_providers::openai_realtime::ws_endpoint(&self.model)?;
                    let secret = chat_providers::openai_realtime::create_translation_client_secret(
                        &self.model,
                        self.key.to_string(),
                        &sess,
                    )
                    .await?;
                    Ok((
                        LiveEphemeralSession {
                            endpoint: endpoint.to_string(),
                            model_id: self.model.model_id.clone(),
                            protocol: self.model.protocol.clone(),
                            ephemeral_secret: Some(secret.value),
                            expires_at: secret.expires_at,
                            setup: Some(sess.client_secret_request(&self.model)?),
                            actual_microusd: 0,
                        },
                        UsageMetrics {
                            requests: 1,
                            ..Default::default()
                        },
                    ))
                }
                "openai_realtime_transcription" => {
                    let cfg = chat_providers::openai_realtime::TranscriptionSessionConfig {
                        model_id: self.model.model_id.clone(),
                        language: target_language.map(str::to_owned),
                        languages: target_language.into_iter().map(str::to_owned).collect(),
                        prompt: instructions.map(str::to_owned),
                        keywords: Vec::new(),
                        delay: None,
                        turn_detection: chat_providers::openai_realtime::TurnDetection::None,
                    };
                    let endpoint = chat_providers::openai_realtime::ws_endpoint(&self.model)?;
                    let secret = chat_providers::openai_realtime::create_transcription_client_secret(
                        &self.model,
                        self.key.to_string(),
                        &cfg,
                    )
                    .await?;
                    Ok((
                        LiveEphemeralSession {
                            endpoint: endpoint.to_string(),
                            model_id: self.model.model_id.clone(),
                            protocol: self.model.protocol.clone(),
                            ephemeral_secret: Some(secret.value),
                            expires_at: secret.expires_at,
                            setup: cfg.update_event().ok(),
                            actual_microusd: 0,
                        },
                        UsageMetrics {
                            requests: 1,
                            ..Default::default()
                        },
                    ))
                }
                "openai_live" => {
                    let endpoint = chat_providers::openai_live::http_endpoint(&self.model)?;
                    Ok((
                        LiveEphemeralSession {
                            endpoint: endpoint.to_string(),
                            model_id: self.model.model_id.clone(),
                            protocol: self.model.protocol.clone(),
                            ephemeral_secret: None,
                            expires_at: None,
                            setup: Some(json!({
                                "model": self.model.model_id,
                                "instructions": instructions.unwrap_or(""),
                            })),
                            actual_microusd: 0,
                        },
                        UsageMetrics {
                            requests: 1,
                            ..Default::default()
                        },
                    ))
                }
                "gemini_live" | "gemini_live_translate" => {
                    let mut setup = if self.model.protocol == "gemini_live_translate" {
                        chat_providers::gemini_live::BidiGenerateContentSetup::translation(
                            target_language.unwrap_or("en"),
                            false,
                        )
                    } else {
                        chat_providers::gemini_live::BidiGenerateContentSetup::default()
                    };
                    setup.system_instruction = instructions.map(str::to_owned);
                    if let Some(v) = voice {
                        setup.voice_name = Some(v.to_owned());
                    }
                    let endpoint = chat_providers::gemini_live::ws_endpoint(&self.model)?;
                    let event = setup.setup_event(&self.model)?;
                    Ok((
                        LiveEphemeralSession {
                            endpoint: endpoint.to_string(),
                            model_id: self.model.model_id.clone(),
                            protocol: self.model.protocol.clone(),
                            ephemeral_secret: None,
                            expires_at: None,
                            setup: Some(event),
                            actual_microusd: 0,
                        },
                        UsageMetrics {
                            requests: 1,
                            ..Default::default()
                        },
                    ))
                }
                _ => Err(ProviderError::UnsupportedProtocol),
            }
        }
        .await;
        let (mut res, cost) =
            settle_or_release(&self.ledger, &self.model, request, user, self.max_cost, upstream)
                .await?;
        res.actual_microusd = cost;
        Ok(res)
    }
}

pub type ProviderFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Response, ProviderError>> + Send + 'a>>;
/// Implementations must not accept client-controlled endpoints or credentials.
pub trait Provider: Send + Sync {
    fn generate<'a>(
        &'a self,
        model: &'a Model,
        conversation: &'a Conversation,
        leaf: Uuid,
        output_limit: u32,
        instructions: Option<&'a str>,
    ) -> ProviderFuture<'a>;
    fn generate_with_images<'a>(
        &'a self,
        model: &'a Model,
        conversation: &'a Conversation,
        leaf: Uuid,
        output_limit: u32,
        instructions: Option<&'a str>,
        images: &'a ImageSet,
    ) -> ProviderFuture<'a> {
        if images.is_empty() {
            self.generate(model, conversation, leaf, output_limit, instructions)
        } else {
            Box::pin(async { Err(ProviderError::UnsupportedAttachment) })
        }
    }
    fn generate_stream<'a>(
        &'a self,
        _model: &'a Model,
        _conversation: &'a Conversation,
        _leaf: Uuid,
        _output_limit: u32,
        _instructions: Option<&'a str>,
        _on_delta: &'a mut (dyn FnMut(DeltaKind, &str) + Send),
    ) -> ProviderFuture<'a> {
        Box::pin(async { Err(ProviderError::UnsupportedOutput) })
    }
}
struct FixedProvider {
    client: ResponsesClient,
}
struct GeminiProvider {
    client: GeminiClient,
}
struct AgnesProvider {
    client: AgnesClient,
}

/// Validated image, audio, and document bytes belonging to the selected conversation branch only.
#[derive(Default)]
pub struct ImageSet(std::collections::BTreeMap<Uuid, (String, zeroize::Zeroizing<Vec<u8>>)>);
impl ImageSet {
    pub fn from_bundle(
        bundle: chat_local::bundle::Bundle,
        leaf: Uuid,
    ) -> Result<(Conversation, Self), GatewayError> {
        let (tree, mut bytes) = bundle.into_parts();
        let branch = tree
            .branch_snapshot(leaf)
            .map_err(|_| GatewayError::Invalid)?
            .without_skills();
        let mut attachments = std::collections::BTreeMap::new();
        for (id, mime, _) in branch.attachments() {
            if attachments.contains_key(&id) {
                continue;
            }
            let data = bytes.remove(&id).ok_or(GatewayError::Invalid)?;
            let valid = match mime {
                "image/png" => data.starts_with(b"\x89PNG\r\n\x1a\n"),
                "image/jpeg" => data.starts_with(b"\xff\xd8\xff"),
                "image/gif" => data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a"),
                "image/webp" => {
                    data.len() >= 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WEBP"
                }
                "application/pdf" => data.starts_with(b"%PDF-"),
                "text/plain" | "text/markdown" | "text/csv" => {
                    !data.is_empty() && std::str::from_utf8(&data).is_ok()
                }
                "audio/wav" | "audio/x-wav" => {
                    data.len() >= 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WAVE"
                }
                "audio/ogg" => data.starts_with(b"OggS"),
                "audio/mpeg" | "audio/mp3" => {
                    data.starts_with(b"ID3")
                        || (data.len() >= 2 && data[0] == 0xFF && (data[1] & 0xE0) == 0xE0)
                }
                "audio/flac" => data.starts_with(b"fLaC"),
                "audio/webm" => data.starts_with(b"\x1A\x45\xDF\xA3"),
                "audio/aac" => {
                    data.len() >= 2 && data[0] == 0xFF && (data[1] & 0xF0) == 0xF0
                }
                _ => false,
            };
            if !valid || attachments.len() >= 64 {
                return Err(GatewayError::Invalid);
            }
            attachments.insert(id, (mime.to_owned(), data));
        }
        Ok((branch, Self(attachments)))
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}
impl ImageResolver for ImageSet {
    fn resolve(&self, id: Uuid) -> Result<Image, ProviderError> {
        let (media_type, bytes) = self
            .0
            .get(&id)
            .ok_or(ProviderError::AttachmentUnavailable)?;
        Ok(Image {
            media_type: media_type.clone(),
            bytes: bytes.to_vec(),
        })
    }
}
struct NoImages;
impl ImageResolver for NoImages {
    fn resolve(&self, _: Uuid) -> Result<Image, ProviderError> {
        Err(ProviderError::UnsupportedAttachment)
    }
}
impl Provider for FixedProvider {
    fn generate<'a>(
        &'a self,
        model: &'a Model,
        conversation: &'a Conversation,
        leaf: Uuid,
        output_limit: u32,
        instructions: Option<&'a str>,
    ) -> ProviderFuture<'a> {
        Box::pin(async move {
            self.client
                .generate(
                    model,
                    conversation,
                    leaf,
                    &NoImages,
                    instructions,
                    output_limit,
                )
                .await
        })
    }
    fn generate_with_images<'a>(
        &'a self,
        model: &'a Model,
        conversation: &'a Conversation,
        leaf: Uuid,
        output_limit: u32,
        instructions: Option<&'a str>,
        images: &'a ImageSet,
    ) -> ProviderFuture<'a> {
        Box::pin(async move {
            self.client
                .generate(
                    model,
                    conversation,
                    leaf,
                    images,
                    instructions,
                    output_limit,
                )
                .await
        })
    }
    fn generate_stream<'a>(
        &'a self,
        model: &'a Model,
        conversation: &'a Conversation,
        leaf: Uuid,
        output_limit: u32,
        instructions: Option<&'a str>,
        on_delta: &'a mut (dyn FnMut(DeltaKind, &str) + Send),
    ) -> ProviderFuture<'a> {
        Box::pin(async move {
            self.client
                .generate_stream(
                    model,
                    conversation,
                    leaf,
                    &NoImages,
                    GenerationOptions {
                        instructions,
                        max_output_tokens: output_limit,
                    },
                    on_delta,
                )
                .await
        })
    }
}
impl Provider for GeminiProvider {
    fn generate<'a>(
        &'a self,
        model: &'a Model,
        conversation: &'a Conversation,
        leaf: Uuid,
        output_limit: u32,
        instructions: Option<&'a str>,
    ) -> ProviderFuture<'a> {
        Box::pin(async move {
            self.client
                .generate(
                    model,
                    conversation,
                    leaf,
                    &NoImages,
                    instructions,
                    output_limit,
                )
                .await
        })
    }
    fn generate_with_images<'a>(
        &'a self,
        model: &'a Model,
        conversation: &'a Conversation,
        leaf: Uuid,
        output_limit: u32,
        instructions: Option<&'a str>,
        images: &'a ImageSet,
    ) -> ProviderFuture<'a> {
        Box::pin(async move {
            self.client
                .generate(
                    model,
                    conversation,
                    leaf,
                    images,
                    instructions,
                    output_limit,
                )
                .await
        })
    }
    fn generate_stream<'a>(
        &'a self,
        model: &'a Model,
        conversation: &'a Conversation,
        leaf: Uuid,
        output_limit: u32,
        instructions: Option<&'a str>,
        on_delta: &'a mut (dyn FnMut(DeltaKind, &str) + Send),
    ) -> ProviderFuture<'a> {
        Box::pin(async move {
            self.client
                .generate_stream_with_memory(
                    model,
                    conversation,
                    leaf,
                    &NoImages,
                    GenerationOptions {
                        instructions,
                        max_output_tokens: output_limit,
                    },
                    None,
                    on_delta,
                )
                .await
        })
    }
}
impl Provider for AgnesProvider {
    fn generate<'a>(
        &'a self,
        model: &'a Model,
        conversation: &'a Conversation,
        leaf: Uuid,
        output_limit: u32,
        instructions: Option<&'a str>,
    ) -> ProviderFuture<'a> {
        Box::pin(async move {
            self.client
                .generate_with_memory(
                    model,
                    conversation,
                    leaf,
                    instructions,
                    output_limit,
                    None,
                )
                .await
        })
    }
    fn generate_with_images<'a>(
        &'a self,
        model: &'a Model,
        conversation: &'a Conversation,
        leaf: Uuid,
        output_limit: u32,
        instructions: Option<&'a str>,
        images: &'a ImageSet,
    ) -> ProviderFuture<'a> {
        Box::pin(async move {
            self.client
                .generate_with_images_and_memory(
                    model,
                    conversation,
                    leaf,
                    images,
                    instructions,
                    output_limit,
                    None,
                )
                .await
        })
    }
    fn generate_stream<'a>(
        &'a self,
        model: &'a Model,
        conversation: &'a Conversation,
        leaf: Uuid,
        output_limit: u32,
        instructions: Option<&'a str>,
        on_delta: &'a mut (dyn FnMut(DeltaKind, &str) + Send),
    ) -> ProviderFuture<'a> {
        Box::pin(async move {
            self.client
                .generate_stream_with_memory(
                    model,
                    conversation,
                    leaf,
                    &NoImages,
                    GenerationOptions {
                        instructions,
                        max_output_tokens: output_limit,
                    },
                    None,
                    on_delta,
                )
                .await
        })
    }
}

pub struct GatewayResponse {
    pub text: String,
    pub refusal: Option<String>,
    pub incomplete: bool,
    pub actual_microusd: i64,
}

#[derive(Clone)]
pub struct Gateway {
    ledger: Ledger,
    model: Model,
    provider: Arc<dyn Provider>,
    max_cost: i64,
    output_limit: u32,
    quote_id: Uuid,
}
impl Gateway {
    pub fn fixed(
        ledger: Ledger,
        model: Model,
        key: String,
        max_cost: i64,
        output_limit: u32,
    ) -> Result<Self, &'static str> {
        let provider: Arc<dyn Provider> = match model.protocol.as_str() {
            "openai_responses" | "deepseek_responses" => {
                let client = ResponsesClient::for_model(&model, key)
                    .map_err(|_| "invalid provider configuration")?;
                Arc::new(FixedProvider { client })
            }
            "gemini_interactions" => {
                let client =
                    GeminiClient::new(key).map_err(|_| "invalid provider configuration")?;
                Arc::new(GeminiProvider { client })
            }
            "agnes_chat_completions" => {
                let client =
                    AgnesClient::new(key).map_err(|_| "invalid provider configuration")?;
                Arc::new(AgnesProvider { client })
            }
            _ => return Err("unsupported model"),
        };
        Self::new(ledger, model, provider, max_cost, output_limit)
    }
    pub fn new(
        ledger: Ledger,
        model: Model,
        provider: Arc<dyn Provider>,
        max_cost: i64,
        output_limit: u32,
    ) -> Result<Self, &'static str> {
        if max_cost <= 0
            || !(1..=16_384).contains(&output_limit)
            || !chat_providers::supports(&model, Capability::Chat)
        {
            return Err("invalid gateway policy");
        }
        Ok(Self {
            ledger,
            model,
            provider,
            max_cost,
            output_limit,
            quote_id: Uuid::new_v4(),
        })
    }
    pub fn model_name(&self) -> &str {
        &self.model.name
    }
    pub fn quote_id(&self) -> Uuid {
        self.quote_id
    }
    pub fn model_id(&self) -> &str {
        &self.model.model_id
    }
    pub fn accepts_images(&self) -> bool {
        self.model.input.contains(&Modality::Image)
    }
    pub fn accepts_modalities(&self) -> Vec<&'static str> {
        self.model
            .input
            .iter()
            .map(|m| match m {
                Modality::Text => "text",
                Modality::Image => "image",
                Modality::Audio => "audio",
                Modality::Document => "document",
            })
            .collect()
    }
    pub fn max_cost(&self) -> i64 {
        self.max_cost
    }
    pub async fn run(
        &self,
        session: (&Registration, &str),
        request_id: Uuid,
        tree: &Conversation,
        leaf: Uuid,
        language: AnswerLanguage,
        skill: Option<&str>,
    ) -> Result<GatewayResponse, GatewayError> {
        let (user, instructions) = self
            .prepare(session, request_id, tree, leaf, language, skill)
            .await?;
        let upstream = self
            .provider
            .generate(
                &self.model,
                tree,
                leaf,
                self.output_limit,
                instructions.as_deref(),
            )
            .await
            .map(|r| {
                let metrics = metrics_from_usage(r.usage.as_ref());
                (r, metrics)
            });
        let (resp, actual_microusd) =
            settle_or_release(&self.ledger, &self.model, request_id, user, self.max_cost, upstream)
                .await?;
        Ok(GatewayResponse {
            text: resp.text,
            refusal: resp.refusal,
            incomplete: resp.incomplete,
            actual_microusd,
        })
    }

    /// Server-side internal call used by background & manual Dreaming summarization.
    pub async fn run_internal_dream(
        &self,
        user: Uuid,
        request_id: Uuid,
        prompt: &str,
    ) -> Result<(String, i64), GatewayError> {
        if prompt.trim().is_empty() || prompt.len() > 256 * 1024 {
            return Err(GatewayError::Invalid);
        }
        let mut tree = Conversation::new("Dreaming Summary");
        let leaf = tree
            .append(
                None,
                Role::User,
                vec![Content::Text {
                    text: prompt.to_owned(),
                }],
                MemoryPolicy {
                    read: false,
                    write: false,
                },
            )
            .map_err(|_| GatewayError::Invalid)?;
        ensure_default_user_account(&self.ledger, user).await?;
        let mut tx = self
            .ledger
            .begin_transaction()
            .await
            .map_err(|e| GatewayError::Budget(DispatchError::Reservation(e)))?;
        Ledger::reserve_and_mark_prompt(&mut tx, request_id, user, self.max_cost, tree.id, leaf)
            .await
            .map_err(|e| GatewayError::Budget(DispatchError::Reservation(e)))?;
        tx.commit().await.map_err(|_| {
            GatewayError::Budget(DispatchError::DispatchMark(chat_budget::Error::Database))
        })?;
        let upstream = self
            .provider
            .generate(&self.model, &tree, leaf, self.output_limit, None)
            .await
            .map(|r| {
                let metrics = metrics_from_usage(r.usage.as_ref());
                (r, metrics)
            });
        let (resp, actual_microusd) =
            settle_or_release(&self.ledger, &self.model, request_id, user, self.max_cost, upstream)
                .await?;
        Ok((resp.text, actual_microusd))
    }

    /// Multimodal response using the same account and auto-settling budget reservation.
    #[allow(clippy::too_many_arguments)]
    pub async fn run_with_images(
        &self,
        session: (&Registration, &str),
        request_id: Uuid,
        tree: &Conversation,
        leaf: Uuid,
        language: AnswerLanguage,
        skill: Option<&str>,
        images: &ImageSet,
    ) -> Result<GatewayResponse, GatewayError> {
        let (user, instructions) = self
            .prepare_images(session, request_id, tree, leaf, language, skill, images)
            .await?;
        let upstream = self
            .provider
            .generate_with_images(
                &self.model,
                tree,
                leaf,
                self.output_limit,
                instructions.as_deref(),
                images,
            )
            .await
            .map(|r| {
                let metrics = metrics_from_usage(r.usage.as_ref());
                (r, metrics)
            });
        let (resp, actual_microusd) =
            settle_or_release(&self.ledger, &self.model, request_id, user, self.max_cost, upstream)
                .await?;
        Ok(GatewayResponse {
            text: resp.text,
            refusal: resp.refusal,
            incomplete: resp.incomplete,
            actual_microusd,
        })
    }

    /// Reserve before starting the provider; completed streams auto-settle while
    /// interrupted or dropped streams keep the reservation pending.
    pub async fn start_stream(
        &self,
        session: (&Registration, &str),
        request_id: Uuid,
        tree: Conversation,
        leaf: Uuid,
        language: AnswerLanguage,
        skill: Option<&str>,
    ) -> Result<tokio::sync::mpsc::Receiver<Value>, GatewayError> {
        let (user, instructions) = self
            .prepare(session, request_id, &tree, leaf, language, skill)
            .await?;
        let gateway = self.clone();
        let (sender, receiver) = tokio::sync::mpsc::channel(64);
        tokio::spawn(async move {
            let overflow = Arc::new(AtomicBool::new(false));
            let wake = Arc::new(tokio::sync::Notify::new());
            let mut callback = {
                let sender = sender.clone();
                let overflow = overflow.clone();
                let wake = wake.clone();
                move |kind, text: &str| {
                    if text.len() > 65_536 {
                        overflow.store(true, Ordering::SeqCst);
                        wake.notify_one();
                        return;
                    }
                    let event = json!({"type":"delta", "kind": match kind { DeltaKind::Text => "text", DeltaKind::Refusal => "refusal" }, "text": text});
                    if sender.try_send(event).is_err() {
                        overflow.store(true, Ordering::SeqCst);
                        wake.notify_one();
                    }
                }
            };
            let result = tokio::select! {
                result = gateway.provider.generate_stream(&gateway.model, &tree, leaf, gateway.output_limit, instructions.as_deref(), &mut callback) => Some(result),
                _ = wake.notified() => None,
                _ = sender.closed() => return,
            };
            drop(callback);
            let event = match result {
                Some(Ok(response)) if !overflow.load(Ordering::SeqCst) => {
                    let metrics = metrics_from_usage(response.usage.as_ref());
                    let actual_microusd = gateway
                        .model
                        .pricing
                        .estimate_microusd(metrics)
                        .max(0);
                    let _ = gateway
                        .ledger
                        .settle_auto(request_id, user, actual_microusd)
                        .await;
                    json!({
                        "type": "completed",
                        "request_id": request_id,
                        "text": response.text,
                        "refusal": response.refusal,
                        "incomplete": response.incomplete,
                        "settlement": "auto",
                        "actual_microusd": actual_microusd,
                        "reserved_microusd": gateway.max_cost
                    })
                }
                Some(Err(err)) if is_deterministic_pre_dispatch_error(&err) => {
                    let _ = gateway.ledger.release_on_failure(request_id, user).await;
                    json!({
                        "type": "error",
                        "request_id": request_id,
                        "error": "outcome_unknown",
                        "settlement": "auto",
                        "reserved_microusd": gateway.max_cost
                    })
                }
                _ => {
                    json!({
                        "type": "error",
                        "request_id": request_id,
                        "error": "outcome_unknown",
                        "settlement": "auto",
                        "reserved_microusd": gateway.max_cost
                    })
                }
            };
            let _ = sender.send(event).await;
        });
        Ok(receiver)
    }

    async fn prepare(
        &self,
        session: (&Registration, &str),
        request_id: Uuid,
        tree: &Conversation,
        leaf: Uuid,
        language: AnswerLanguage,
        skill: Option<&str>,
    ) -> Result<(Uuid, Option<String>), GatewayError> {
        self.prepare_images(
            session,
            request_id,
            tree,
            leaf,
            language,
            skill,
            &ImageSet::default(),
        )
        .await
    }
    #[allow(clippy::too_many_arguments)]
    async fn prepare_images(
        &self,
        session: (&Registration, &str),
        request_id: Uuid,
        tree: &Conversation,
        leaf: Uuid,
        language: AnswerLanguage,
        skill: Option<&str>,
        images: &ImageSet,
    ) -> Result<(Uuid, Option<String>), GatewayError> {
        let instructions = chat_core::skills::compose_instructions(language, skill)
            .map_err(|_| GatewayError::Invalid)?;
        let branch = tree.branch(leaf).map_err(|_| GatewayError::Invalid)?;
        if branch
            .last()
            .is_none_or(|message| message.role != Role::User)
        {
            return Err(GatewayError::Invalid);
        }
        let mut bytes = 0usize;
        for message in branch {
            for part in &message.content {
                match part {
                    Content::Text { text } => bytes = bytes.saturating_add(text.len()),
                    Content::Attachment { id, media_type, .. } => {
                        let modality = chat_core::conversation::media_modality(media_type);
                        let allowed = modality.is_some_and(|m| self.model.input.contains(&m));
                        if !allowed
                            || images.0.get(id).is_none_or(|(mime, _)| mime != media_type)
                        {
                            return Err(GatewayError::Invalid);
                        }
                    }
                }
            }
        }
        if (bytes == 0 && images.is_empty())
            || bytes.saturating_add(instructions.as_ref().map_or(0, String::len)) > 64 * 1024
        {
            return Err(GatewayError::Invalid);
        }
        let user =
            reserve_session_prompt(&self.ledger, session, request_id, self.max_cost, tree.id, leaf)
                .await?;
        Ok((user, instructions))
    }
}
#[derive(Debug)]
pub enum GatewayError {
    Invalid,
    Auth(chat_auth::Error),
    Budget(DispatchError),
}

#[cfg(test)]
mod policy_tests {
    use super::*;
    #[test]
    fn image_bundle_selects_branch_and_rejects_invalid_signatures() {
        use chat_core::conversation::MemoryPolicy;
        let mut tree = Conversation::new("images");
        let selected = Uuid::new_v4();
        let other = Uuid::new_v4();
        let policy = MemoryPolicy {
            read: false,
            write: false,
        };
        let leaf = tree
            .append(
                None,
                Role::User,
                vec![Content::Attachment {
                    id: selected,
                    media_type: "image/png".into(),
                    name: "a.png".into(),
                }],
                policy,
            )
            .unwrap();
        tree.append(
            None,
            Role::User,
            vec![Content::Attachment {
                id: other,
                media_type: "image/png".into(),
                name: "b.png".into(),
            }],
            policy,
        )
        .unwrap();
        let data = [
            (selected, b"\x89PNG\r\n\x1a\nselected".to_vec()),
            (other, b"\x89PNG\r\n\x1a\nprivate".to_vec()),
        ]
        .into_iter()
        .collect();
        let bundle = chat_local::bundle::Bundle::new(tree.clone(), data).unwrap();
        let (branch, images) = ImageSet::from_bundle(bundle, leaf).unwrap();
        assert_eq!(branch.attachments().count(), 1);
        assert!(images.resolve(selected).is_ok());
        assert!(images.resolve(other).is_err());
        let bad = [
            (selected, b"not a PNG".to_vec()),
            (other, b"\x89PNG\r\n\x1a\nprivate".to_vec()),
        ]
        .into_iter()
        .collect();
        assert!(
            ImageSet::from_bundle(chat_local::bundle::Bundle::new(tree, bad).unwrap(), leaf)
                .is_err()
        );
    }
    #[tokio::test]
    async fn configures_both_asr_protocols_without_changing_chat_routes() {
        let source = format!(
            "{}\n[usages.transcription]\nkey_env = \"CHAT_ASR_KEY\"\nmax_microusd = 15000\n",
            include_str!("../../../config/gateway-routes.example.toml")
        );
        let original = include_str!("../../../config/models.example.toml");
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://test@localhost/test")
            .unwrap();
        for (model, expected) in [
            ("openai_transcribe", "gpt-transcribe"),
            ("deepseek_asr", ""),
        ] {
            let catalog = chat_core::Catalog::from_toml(&original.replace(
                "model = \"openai_transcribe\"",
                &format!("model = \"{model}\""),
            ))
            .unwrap();
            let set = from_policy_toml(&source, &catalog, Ledger::new(pool.clone()), |_| {
                Some(zeroize::Zeroizing::new("test-key".into()))
            })
            .unwrap();
            assert_eq!(set.asr("transcription").unwrap().model_id(), expected);
            assert_eq!(set.asr("transcription").unwrap().max_cost(), 15000);
            assert!(set.get("conversation").is_some());
        }
    }
    #[tokio::test]
    async fn resolves_only_configured_chat_routes_and_rejects_invalid_policy() {
        let catalog =
            chat_core::Catalog::from_toml(include_str!("../../../config/models.example.toml"))
                .unwrap();
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://test@localhost/test")
            .unwrap();
        let ledger = Ledger::new(pool);
        let source = include_str!("../../../config/gateway-routes.example.toml");
        let gateways = from_policy_toml(source, &catalog, ledger.clone(), |_| {
            Some(zeroize::Zeroizing::new("test-key".into()))
        })
        .unwrap();
        assert_eq!(
            gateways.get("conversation").unwrap().model_id(),
            "gpt-6.2-astra"
        );
        assert_eq!(
            gateways.get("memory_summary").unwrap().model_id(),
            "deepseek-flash"
        );
        assert!(gateways.get("search").is_none());
        assert!(from_policy_toml(source, &catalog, ledger.clone(), |_| None).is_err());
        let with_search = source.replace("[usages.memory_summary]", "[usages.search]");
        let with_search_gateways = from_policy_toml(&with_search, &catalog, ledger.clone(), |_| {
            Some(zeroize::Zeroizing::new("key".into()))
        })
        .unwrap();
        assert!(with_search_gateways.get("search").is_none());
        assert!(with_search_gateways.tool("search").is_some());
        let with_live = source.replace("[usages.memory_summary]", "[usages.live_conversation]");
        let with_live_gateways = from_policy_toml(&with_live, &catalog, ledger.clone(), |_| {
            Some(zeroize::Zeroizing::new("key".into()))
        })
        .unwrap();
        assert!(with_live_gateways.get("live_conversation").is_none());
        assert!(with_live_gateways.live("live_conversation").is_some());
        let invalid = source.replace("[usages.memory_summary]", "[usages.nonexistent_usage]");
        assert!(
            from_policy_toml(&invalid, &catalog, ledger.clone(), |_| Some(
                zeroize::Zeroizing::new("key".into())
            ))
            .is_err()
        );
        let invalid = source.replace("CHAT_OPENAI_KEY", "BAD-NAME");
        assert!(
            from_policy_toml(&invalid, &catalog, ledger.clone(), |_| Some(
                zeroize::Zeroizing::new("key".into())
            ))
            .is_err()
        );
        let both = source.replace(
            "key_env = \"CHAT_OPENAI_KEY\"",
            "key_env = \"CHAT_OPENAI_KEY\"\nkey_file = \"/tmp/key\"",
        );
        assert!(
            from_policy_toml(&both, &catalog, ledger.clone(), |_| Some(
                zeroize::Zeroizing::new("key".into())
            ))
            .is_err()
        );
        let relative = source.replace(
            "key_env = \"CHAT_OPENAI_KEY\"",
            "key_file = \"relative/key\"",
        );
        assert!(
            from_policy_toml(&relative, &catalog, ledger.clone(), |_| Some(
                zeroize::Zeroizing::new("key".into())
            ))
            .is_err()
        );
        let file = source.replace(
            "key_env = \"CHAT_OPENAI_KEY\"",
            "key_file = \"/tmp/test-key\"",
        );
        let mut saw_file = false;
        let parsed = from_policy_toml(&file, &catalog, ledger, |source| {
            if let KeySource::File(path) = source {
                saw_file = path == std::path::Path::new("/tmp/test-key");
            }
            Some(zeroize::Zeroizing::new("key".into()))
        });
        assert!(parsed.is_ok());
        assert!(saw_file);
    }
}
