//! Loopback-development model gateway. Costs remain reserved pending manual reconciliation.
use chat_auth::Registration;
use chat_budget::{DispatchError, Ledger};
use chat_core::{
    AnswerLanguage, Capability, Modality, Model,
    conversation::{Content, Conversation, Role},
};
use chat_providers::{
    DeltaKind, Error as ProviderError, GenerationOptions, Image, ImageResolver, Protocol, Response,
    ResponsesClient,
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

/// Resolve chat and ASR usages from the validated model catalog. Secrets are obtained
/// from operator-selected environment variables or protected files, never from the API.
pub enum KeySource<'a> {
    Environment(&'a str),
    File(&'a std::path::Path),
}
pub fn from_policy_toml(
    source: &str,
    catalog: &chat_core::Catalog,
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
            _ => return Err("gateway usage is not a supported route"),
        }
    }
    let mut set = GatewaySet::new(gateways)?;
    set.audio = audio;
    set.tools = tools;
    Ok(set)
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
            || !model.input.contains(&Modality::Audio)
            || !model.output.contains(&Modality::Text)
            || (model.protocol == "deepseek_asr"
                && model.endpoint.as_deref() != Some("/v1/tools/asr"))
            || !(chat_providers::supports(&model, Capability::Asr)
                || chat_providers::openai_transcription::supports_model(&model))
        {
            return Err("invalid ASR policy");
        }
        if chat_providers::openai_transcription::supports_model(&model) {
            chat_providers::openai_transcription::Client::new(key.clone())
                .map_err(|_| "invalid ASR key")?;
        } else {
            chat_providers::deepseek_tools::DeepSeekTools::new(
                "https://api.deepseek.com/",
                key.clone(),
            )
            .map_err(|_| "invalid ASR key")?;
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
        let openai = chat_providers::openai_transcription::supports_model(&self.model);
        let format = match options.format.as_str() {
            "flac" => chat_providers::openai_transcription::AudioFormat::Flac,
            "mp3" => chat_providers::openai_transcription::AudioFormat::Mp3,
            "mp4" => chat_providers::openai_transcription::AudioFormat::Mp4,
            "mpeg" => chat_providers::openai_transcription::AudioFormat::Mpeg,
            "mpga" => chat_providers::openai_transcription::AudioFormat::Mpga,
            "m4a" => chat_providers::openai_transcription::AudioFormat::M4a,
            "ogg" => chat_providers::openai_transcription::AudioFormat::Ogg,
            "wav" => chat_providers::openai_transcription::AudioFormat::Wav,
            "webm" => chat_providers::openai_transcription::AudioFormat::Webm,
            _ => return Err(GatewayError::Invalid),
        };
        let opts = chat_providers::openai_transcription::Options {
            prompt: options.prompt,
            keywords: options.keywords,
            languages: options.languages,
            temperature: options.temperature,
        };
        if audio.is_empty()
            || audio.len() > chat_providers::openai_transcription::MAX_FILE_BYTES
            || opts.validate().is_err()
        {
            return Err(GatewayError::Invalid);
        }
        if !openai
            && (opts.prompt.is_some()
                || !opts.keywords.is_empty()
                || !opts.languages.is_empty()
                || opts.temperature.is_some()
                || chat_providers::audio::validate_asr(&audio).is_err())
        {
            return Err(GatewayError::Invalid);
        }
        let mut tx = self
            .ledger
            .begin_transaction()
            .await
            .map_err(|e| GatewayError::Budget(DispatchError::Reservation(e)))?;
        let (_, user) = session
            .0
            .lock_session(&mut tx, session.1)
            .await
            .map_err(GatewayError::Auth)?;
        Ledger::reserve_and_mark_tool(&mut tx, request, user, self.max_cost)
            .await
            .map_err(|e| GatewayError::Budget(DispatchError::Reservation(e)))?;
        tx.commit().await.map_err(|_| {
            GatewayError::Budget(DispatchError::DispatchMark(chat_budget::Error::Database))
        })?;
        let result = if openai {
            let client = chat_providers::openai_transcription::Client::new(self.key.to_string())
                .map_err(|_| GatewayError::Budget(DispatchError::UnknownOutcome))?;
            client
                .transcribe(&self.model, audio, format, &opts)
                .await
                .map(|r| AsrResult {
                    text: r.text,
                    duration_ms: None,
                    languages: r.languages.into_iter().map(|l| l.code).collect(),
                    usage: r.usage,
                    provider_request_id: None,
                })
        } else {
            let client = chat_providers::deepseek_tools::DeepSeekTools::new(
                "https://api.deepseek.com/",
                self.key.to_string(),
            )
            .map_err(|_| GatewayError::Budget(DispatchError::UnknownOutcome))?;
            client
                .transcribe(&self.model, "audio", audio.to_vec())
                .await
                .map(|r| AsrResult {
                    text: r.text,
                    duration_ms: Some(r.duration_ms),
                    languages: Vec::new(),
                    usage: None,
                    provider_request_id: Some(r.request_id),
                })
        };
        result.map_err(|_| GatewayError::Budget(DispatchError::UnknownOutcome))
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
        match capability {
            Capability::Search | Capability::Ocr | Capability::Tts => {
                chat_providers::deepseek_tools::DeepSeekTools::new(
                    "https://api.deepseek.com/",
                    key.clone(),
                )
                .map_err(|_| "invalid tool key")?;
            }
            Capability::ImageGeneration => {
                chat_providers::openai_images::ImageClient::new(key.clone())
                    .map_err(|_| "invalid tool key")?;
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
    async fn reserve(
        &self,
        session: (&Registration, &str),
        request: Uuid,
    ) -> Result<(), GatewayError> {
        let mut tx = self
            .ledger
            .begin_transaction()
            .await
            .map_err(|e| GatewayError::Budget(DispatchError::Reservation(e)))?;
        let (_, user) = session
            .0
            .lock_session(&mut tx, session.1)
            .await
            .map_err(GatewayError::Auth)?;
        Ledger::reserve_and_mark_tool(&mut tx, request, user, self.max_cost)
            .await
            .map_err(|e| GatewayError::Budget(DispatchError::Reservation(e)))?;
        tx.commit().await.map_err(|_| {
            GatewayError::Budget(DispatchError::DispatchMark(chat_budget::Error::Database))
        })
    }
    pub async fn run_search(
        &self,
        session: (&Registration, &str),
        request: Uuid,
        query: &str,
        count: u8,
        need_content: bool,
    ) -> Result<chat_providers::deepseek_tools::SearchResponse, GatewayError> {
        if self.capability != Capability::Search {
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
        self.reserve(session, request).await?;
        client
            .search(&self.model, &req)
            .await
            .map_err(|_| GatewayError::Budget(DispatchError::UnknownOutcome))
    }
    pub async fn run_fetch(
        &self,
        session: (&Registration, &str),
        request: Uuid,
        url: &str,
    ) -> Result<chat_providers::deepseek_tools::FetchResponse, GatewayError> {
        if self.capability != Capability::Search || !chat_providers::search::valid_url(url) {
            return Err(GatewayError::Invalid);
        }
        let client = chat_providers::deepseek_tools::DeepSeekTools::new(
            "https://api.deepseek.com/",
            self.key.to_string(),
        )
        .map_err(|_| GatewayError::Invalid)?;
        self.reserve(session, request).await?;
        client
            .fetch(&self.model, url)
            .await
            .map_err(|_| GatewayError::Budget(DispatchError::UnknownOutcome))
    }
    pub async fn run_ocr(
        &self,
        session: (&Registration, &str),
        request: Uuid,
        bytes: Vec<u8>,
        purpose: chat_providers::deepseek_tools::OcrPurpose,
    ) -> Result<chat_providers::deepseek_tools::OcrResponse, GatewayError> {
        if self.capability != Capability::Ocr || bytes.is_empty() {
            return Err(GatewayError::Invalid);
        }
        let client = chat_providers::deepseek_tools::DeepSeekTools::new(
            "https://api.deepseek.com/",
            self.key.to_string(),
        )
        .map_err(|_| GatewayError::Invalid)?;
        self.reserve(session, request).await?;
        client
            .ocr(&self.model, "document", bytes, purpose)
            .await
            .map_err(|_| GatewayError::Budget(DispatchError::UnknownOutcome))
    }
    pub async fn run_tts(
        &self,
        session: (&Registration, &str),
        request: Uuid,
        text: &str,
        voice: chat_providers::deepseek_tools::Voice,
        format: chat_providers::deepseek_tools::AudioFormat,
        filter_markdown: bool,
    ) -> Result<chat_providers::deepseek_tools::Speech, GatewayError> {
        if self.capability != Capability::Tts
            || text.trim().is_empty()
            || chat_providers::deepseek_tts_character_estimate(text) > 10_000
        {
            return Err(GatewayError::Invalid);
        }
        let client = chat_providers::deepseek_tools::DeepSeekTools::new(
            "https://api.deepseek.com/",
            self.key.to_string(),
        )
        .map_err(|_| GatewayError::Invalid)?;
        self.reserve(session, request).await?;
        client
            .synthesize(&self.model, text, voice, format, filter_markdown)
            .await
            .map_err(|_| GatewayError::Budget(DispatchError::UnknownOutcome))
    }
    pub async fn run_image_gen(
        &self,
        session: (&Registration, &str),
        request: Uuid,
        options: chat_providers::openai_images::CreateRequest,
    ) -> Result<chat_providers::openai_images::Generated, GatewayError> {
        if self.capability != Capability::ImageGeneration {
            return Err(GatewayError::Invalid);
        }
        let client = chat_providers::openai_images::ImageClient::new(self.key.to_string())
            .map_err(|_| GatewayError::Invalid)?
            .with_client_request_id(request);
        self.reserve(session, request).await?;
        client
            .generate(&self.model, &options)
            .await
            .map_err(|_| GatewayError::Budget(DispatchError::UnknownOutcome))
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
/// Validated image bytes belonging to the selected conversation branch only.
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
        let mut images = std::collections::BTreeMap::new();
        for (id, mime, _) in branch.attachments() {
            if images.contains_key(&id) {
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
                _ => false,
            };
            if !valid || images.len() >= 64 {
                return Err(GatewayError::Invalid);
            }
            images.insert(id, (mime.to_owned(), data));
        }
        Ok((branch, Self(images)))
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
    /// The local operator must verify the upper bound against provider billing,
    /// including all possible charges. This prototype does not verify it.
    pub fn fixed(
        ledger: Ledger,
        model: Model,
        key: String,
        max_cost: i64,
        output_limit: u32,
    ) -> Result<Self, &'static str> {
        let protocol = Protocol::from_model(&model).map_err(|_| "unsupported model")?;
        let endpoint = match protocol {
            Protocol::OpenAiResponses => "https://api.openai.com/v1/responses",
            Protocol::DeepSeekResponses => "https://api.deepseek.com/responses",
        };
        let client = ResponsesClient::new(endpoint, key, protocol)
            .map_err(|_| "invalid provider configuration")?;
        Self::new(
            ledger,
            model,
            Arc::new(FixedProvider { client }),
            max_cost,
            output_limit,
        )
    }
    pub fn new(
        ledger: Ledger,
        model: Model,
        provider: Arc<dyn Provider>,
        max_cost: i64,
        output_limit: u32,
    ) -> Result<Self, &'static str> {
        if max_cost <= 0
            || !(1..=4096).contains(&output_limit)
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
    ) -> Result<Response, GatewayError> {
        let instructions = self
            .prepare(session, request_id, tree, leaf, language, skill)
            .await?;
        self.provider
            .generate(
                &self.model,
                tree,
                leaf,
                self.output_limit,
                instructions.as_deref(),
            )
            .await
            .map_err(|_| GatewayError::Budget(DispatchError::UnknownOutcome))
    }

    /// One image-capable response using the same account and budget reservation.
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
    ) -> Result<Response, GatewayError> {
        let instructions = self
            .prepare_images(session, request_id, tree, leaf, language, skill, images)
            .await?;
        self.provider
            .generate_with_images(
                &self.model,
                tree,
                leaf,
                self.output_limit,
                instructions.as_deref(),
                images,
            )
            .await
            .map_err(|_| GatewayError::Budget(DispatchError::UnknownOutcome))
    }
    /// Reserve before starting the provider; all outcomes remain pending manual settlement.
    pub async fn start_stream(
        &self,
        session: (&Registration, &str),
        request_id: Uuid,
        tree: Conversation,
        leaf: Uuid,
        language: AnswerLanguage,
        skill: Option<&str>,
    ) -> Result<tokio::sync::mpsc::Receiver<Value>, GatewayError> {
        let instructions = self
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
                    json!({"type":"completed","request_id":request_id,"text":response.text,"refusal":response.refusal,"incomplete":response.incomplete,"settlement":"manual","reserved_microusd":gateway.max_cost})
                }
                _ => {
                    json!({"type":"error","request_id":request_id,"error":"outcome_unknown","settlement":"manual","reserved_microusd":gateway.max_cost})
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
    ) -> Result<Option<String>, GatewayError> {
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
    ) -> Result<Option<String>, GatewayError> {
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
                        if !self.model.input.contains(&Modality::Image)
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
        let mut tx = self
            .ledger
            .begin_transaction()
            .await
            .map_err(|error| GatewayError::Budget(DispatchError::Reservation(error)))?;
        let (_, user) = session
            .0
            .lock_session(&mut tx, session.1)
            .await
            .map_err(GatewayError::Auth)?;
        Ledger::reserve_and_mark_prompt(&mut tx, request_id, user, self.max_cost, tree.id, leaf)
            .await
            .map_err(|error| GatewayError::Budget(DispatchError::Reservation(error)))?;
        tx.commit().await.map_err(|_| {
            GatewayError::Budget(DispatchError::DispatchMark(chat_budget::Error::Database))
        })?;
        Ok(instructions)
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
        let invalid = source.replace("[usages.memory_summary]", "[usages.live_conversation]");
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
