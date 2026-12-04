//! OpenAI Realtime speech-to-speech, translation, and realtime transcription.
//!
//! This is an event transport, not a microphone, playback engine or budget
//! manager. Callers must reserve funds, enforce consent and stop sending audio
//! when limits are reached. Network failures, interruption, cancellation and
//! merely receiving audio do not establish that the response completed or was
//! free. Audio/text deltas are provisional until `response.done` says completed.
//! See <https://developers.openai.com/api/docs/guides/realtime-conversations>
//! and <https://developers.openai.com/api/reference/resources/realtime/server-events>.
use crate::Error;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use chat_core::{Capability, Modality, Model};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use zeroize::Zeroizing;

pub const MAX_AUDIO_CHUNK_BYTES: usize = 1024 * 1024;
pub const MAX_IMAGE_BASE64_BYTES: usize = 14 * 1024 * 1024;
pub const MAX_EVENT_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_SECRET_RESPONSE_BYTES: usize = 64 * 1024;
pub const MAX_SDP_BYTES: usize = 256 * 1024;

pub fn supports_model(model: &Model) -> bool {
    model.protocol == "openai_realtime"
        && crate::valid_model_id(&model.model_id)
        && model.capabilities.contains(&Capability::Live)
        && (model.input.contains(&Modality::Audio) || model.input.contains(&Modality::Text))
        && (model.output.contains(&Modality::Audio) || model.output.contains(&Modality::Text))
        && model
            .base_url
            .as_deref()
            .is_none_or(crate::valid_https_base_url)
}

pub fn supports_live_model(model: &Model) -> bool {
    supports_model(model) || crate::openai_live::supports_model(model)
}

pub fn supports_translation_model(model: &Model) -> bool {
    model.protocol == "openai_realtime_translation"
        && crate::valid_model_id(&model.model_id)
        && model.capabilities.contains(&Capability::Translation)
        && model.input.contains(&Modality::Audio)
        && (model.output.contains(&Modality::Audio) || model.output.contains(&Modality::Text))
        && model
            .base_url
            .as_deref()
            .is_none_or(crate::valid_https_base_url)
}

pub fn supports_transcription_model(model: &Model) -> bool {
    model.protocol == "openai_realtime_transcription"
        && crate::valid_model_id(&model.model_id)
        && model.capabilities.contains(&Capability::Asr)
        && model.input.contains(&Modality::Audio)
        && model.output.contains(&Modality::Text)
        && model
            .base_url
            .as_deref()
            .is_none_or(crate::valid_https_base_url)
}

pub fn supports_any_realtime(model: &Model) -> bool {
    supports_live_model(model)
        || supports_translation_model(model)
        || supports_transcription_model(model)
}

pub fn ws_endpoint(model: &Model) -> Result<url::Url, Error> {
    if model.protocol == "openai_live" {
        return Err(Error::UnsupportedProtocol);
    }
    if !(supports_model(model)
        || supports_translation_model(model)
        || supports_transcription_model(model))
    {
        return Err(Error::InvalidModel);
    }
    let mut url = crate::resolve_ws_url(
        model.base_url.as_deref(),
        "https://api.openai.com",
        "/v1",
        "/realtime",
    )?;
    if model.protocol == "openai_realtime_transcription" {
        url.query_pairs_mut()
            .append_pair("intent", "transcription");
    } else {
        url.query_pairs_mut().append_pair("model", &model.model_id);
    }
    Ok(url)
}

pub fn translation_client_secret_endpoint(model: &Model) -> Result<url::Url, Error> {
    if !supports_translation_model(model) {
        return Err(Error::InvalidModel);
    }
    crate::resolve_endpoint_url(
        model.base_url.as_deref(),
        "https://api.openai.com",
        "/v1",
        "/realtime/translations/client_secrets",
    )
}

pub fn realtime_client_secret_endpoint(model: &Model) -> Result<url::Url, Error> {
    if !(supports_model(model) || supports_transcription_model(model)) {
        return Err(Error::InvalidModel);
    }
    crate::resolve_endpoint_url(
        model.base_url.as_deref(),
        "https://api.openai.com",
        "/v1",
        "/realtime/client_secrets",
    )
}

pub fn calls_endpoint(model: &Model) -> Result<url::Url, Error> {
    crate::resolve_endpoint_url(
        model.base_url.as_deref(),
        "https://api.openai.com",
        "/v1",
        "/realtime/calls",
    )
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub enum TurnDetection {
    #[default]
    None,
    ServerVad {
        threshold: Option<f32>,
        prefix_padding_ms: Option<u32>,
        silence_duration_ms: Option<u32>,
        create_response: Option<bool>,
        interrupt_response: Option<bool>,
    },
    SemanticVad {
        eagerness: Option<String>,
        create_response: Option<bool>,
        interrupt_response: Option<bool>,
    },
}

impl TurnDetection {
    pub fn server_vad() -> Self {
        Self::ServerVad {
            threshold: None,
            prefix_padding_ms: None,
            silence_duration_ms: None,
            create_response: None,
            interrupt_response: None,
        }
    }

    pub fn semantic_vad() -> Self {
        Self::SemanticVad {
            eagerness: Some("auto".into()),
            create_response: None,
            interrupt_response: None,
        }
    }

    pub fn to_json(&self) -> Result<Value, Error> {
        match self {
            Self::None => Ok(Value::Null),
            Self::ServerVad {
                threshold,
                prefix_padding_ms,
                silence_duration_ms,
                create_response,
                interrupt_response,
            } => {
                if threshold.is_some_and(|v| !v.is_finite() || !(0.0..=1.0).contains(&v))
                    || prefix_padding_ms.is_some_and(|v| v > 10_000)
                    || silence_duration_ms.is_some_and(|v| v > 30_000)
                {
                    return Err(Error::InvalidInput);
                }
                let mut obj = json!({"type": "server_vad"});
                if let Some(v) = threshold {
                    obj["threshold"] = json!(v);
                }
                if let Some(v) = prefix_padding_ms {
                    obj["prefix_padding_ms"] = json!(v);
                }
                if let Some(v) = silence_duration_ms {
                    obj["silence_duration_ms"] = json!(v);
                }
                if let Some(v) = create_response {
                    obj["create_response"] = json!(v);
                }
                if let Some(v) = interrupt_response {
                    obj["interrupt_response"] = json!(v);
                }
                Ok(obj)
            }
            Self::SemanticVad {
                eagerness,
                create_response,
                interrupt_response,
            } => {
                if eagerness
                    .as_deref()
                    .is_some_and(|e| !matches!(e, "low" | "medium" | "high" | "auto"))
                {
                    return Err(Error::InvalidInput);
                }
                let mut obj = json!({"type": "semantic_vad"});
                if let Some(v) = eagerness {
                    obj["eagerness"] = json!(v);
                }
                if let Some(v) = create_response {
                    obj["create_response"] = json!(v);
                }
                if let Some(v) = interrupt_response {
                    obj["interrupt_response"] = json!(v);
                }
                Ok(obj)
            }
        }
    }
}

fn validate_voice(voice: &str) -> Result<(), Error> {
    if voice.is_empty()
        || voice.len() > 64
        || !voice
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err(Error::InvalidInput);
    }
    Ok(())
}

fn validate_modalities(modalities: &[String]) -> Result<(), Error> {
    if modalities.is_empty()
        || modalities.len() > 2
        || modalities
            .iter()
            .any(|m| !matches!(m.as_str(), "audio" | "text"))
    {
        return Err(Error::InvalidInput);
    }
    if modalities.len() == 2 && modalities[0] == modalities[1] {
        return Err(Error::InvalidInput);
    }
    Ok(())
}

pub(crate) fn valid_bcp47(tag: &str) -> bool {
    let len = tag.len();
    if !(2..=35).contains(&len) || tag.starts_with('-') || tag.ends_with('-') {
        return false;
    }
    let mut parts = tag.split('-');
    let Some(first) = parts.next() else {
        return false;
    };
    if !(2..=8).contains(&first.len()) || !first.bytes().all(|b| b.is_ascii_alphabetic()) {
        return false;
    }
    parts.all(|sub| (1..=8).contains(&sub.len()) && sub.bytes().all(|b| b.is_ascii_alphanumeric()))
}

/// The session uses mono signed 16-bit little-endian PCM at 24 kHz. Turn
/// detection is explicitly disabled, so the caller commits audio and requests
/// a response. Listen for `session.updated` before treating configuration as
/// accepted. There is no automatic microphone capture or playback.
#[derive(Clone, Debug)]
pub struct AudioSession {
    pub instructions: String,
    pub voice: String,
    pub max_output_tokens: u16,
}

impl AudioSession {
    pub fn with_options(
        self,
        output_modalities: Vec<String>,
        turn_detection: TurnDetection,
    ) -> AudioSessionConfig {
        AudioSessionConfig {
            instructions: self.instructions,
            voice: self.voice,
            max_output_tokens: self.max_output_tokens,
            output_modalities,
            turn_detection,
        }
    }

    pub fn update_event(&self) -> Result<Value, Error> {
        AudioSessionConfig {
            instructions: self.instructions.clone(),
            voice: self.voice.clone(),
            max_output_tokens: self.max_output_tokens,
            output_modalities: vec!["audio".into()],
            turn_detection: TurnDetection::None,
        }
        .update_event()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct AudioSessionConfig {
    pub instructions: String,
    pub voice: String,
    pub max_output_tokens: u16,
    pub output_modalities: Vec<String>,
    pub turn_detection: TurnDetection,
}

impl From<AudioSession> for AudioSessionConfig {
    fn from(value: AudioSession) -> Self {
        value.with_options(vec!["audio".into()], TurnDetection::None)
    }
}

impl AudioSessionConfig {
    pub fn update_event(&self) -> Result<Value, Error> {
        if self.instructions.len() > 64 * 1024
            || self.instructions.contains('\0')
            || !(1..=4096).contains(&self.max_output_tokens)
        {
            return Err(Error::InvalidInput);
        }
        validate_voice(&self.voice)?;
        validate_modalities(&self.output_modalities)?;
        let turn_detection = self.turn_detection.to_json()?;
        Ok(json!({
            "type": "session.update",
            "session": {
                "type": "realtime",
                "instructions": self.instructions,
                "output_modalities": self.output_modalities,
                "max_output_tokens": self.max_output_tokens,
                "audio": {
                    "input": {
                        "format": {"type": "audio/pcm", "rate": 24000},
                        "turn_detection": turn_detection
                    },
                    "output": {
                        "format": {"type": "audio/pcm", "rate": 24000},
                        "voice": self.voice
                    }
                }
            }
        }))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct TranslationSession {
    pub target_language: String,
    /// `None` enables automatic source language detection.
    pub source_language: Option<String>,
    pub voice: Option<String>,
    pub instructions: Option<String>,
    pub output_modalities: Vec<String>,
    pub turn_detection: TurnDetection,
    pub max_output_tokens: Option<u16>,
}

impl TranslationSession {
    pub fn new(target_language: impl Into<String>) -> Self {
        Self {
            target_language: target_language.into(),
            source_language: None,
            voice: None,
            instructions: None,
            output_modalities: vec!["audio".into(), "text".into()],
            turn_detection: TurnDetection::None,
            max_output_tokens: None,
        }
    }

    fn session_object(&self, model: Option<&Model>) -> Result<Value, Error> {
        if !valid_bcp47(&self.target_language) {
            return Err(Error::InvalidInput);
        }
        if let Some(src) = &self.source_language
            && !valid_bcp47(src)
        {
            return Err(Error::InvalidInput);
        }
        if let Some(voice) = &self.voice {
            validate_voice(voice)?;
        }
        if let Some(instructions) = &self.instructions
            && (instructions.len() > 64 * 1024 || instructions.contains('\0'))
        {
            return Err(Error::InvalidInput);
        }
        if self
            .max_output_tokens
            .is_some_and(|tokens| !(1..=4096).contains(&tokens))
        {
            return Err(Error::InvalidInput);
        }
        validate_modalities(&self.output_modalities)?;
        let turn_detection = self.turn_detection.to_json()?;
        let mut input = json!({
            "format": {"type": "audio/pcm", "rate": 24000},
            "turn_detection": turn_detection,
        });
        if let Some(src) = &self.source_language {
            input["language"] = json!(src);
        }
        let mut output = json!({
            "format": {"type": "audio/pcm", "rate": 24000},
            "language": self.target_language,
        });
        if let Some(voice) = &self.voice {
            output["voice"] = json!(voice);
        }
        let mut session = json!({
            "type": "translation",
            "output_modalities": self.output_modalities,
            "audio": {
                "input": input,
                "output": output,
            }
        });
        if let Some(model) = model {
            if !supports_translation_model(model) {
                return Err(Error::InvalidModel);
            }
            session["model"] = json!(model.model_id);
        }
        if let Some(instructions) = &self.instructions {
            session["instructions"] = json!(instructions);
        }
        if let Some(max_output_tokens) = self.max_output_tokens {
            session["max_output_tokens"] = json!(max_output_tokens);
        }
        Ok(session)
    }

    pub fn update_event(&self) -> Result<Value, Error> {
        Ok(json!({
            "type": "session.update",
            "session": self.session_object(None)?,
        }))
    }

    pub fn client_secret_request(&self, model: &Model) -> Result<Value, Error> {
        Ok(json!({
            "expires_after": {"anchor": "created_at", "seconds": 60},
            "session": self.session_object(Some(model))?,
        }))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TranscriptionDelay {
    Mode(String),
    Millis(u32),
}

impl TranscriptionDelay {
    pub fn to_json(&self) -> Result<Value, Error> {
        match self {
            Self::Mode(mode) => {
                if !matches!(
                    mode.as_str(),
                    "low" | "balanced" | "medium" | "high" | "auto"
                ) {
                    return Err(Error::InvalidInput);
                }
                Ok(json!(mode))
            }
            Self::Millis(ms) => {
                if *ms > 30_000 {
                    return Err(Error::InvalidInput);
                }
                Ok(json!(ms))
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct TranscriptionSession {
    pub model_id: String,
    pub language: Option<String>,
    pub prompt: Option<String>,
}

impl TranscriptionSession {
    pub fn into_config(self) -> TranscriptionSessionConfig {
        TranscriptionSessionConfig::from(self)
    }

    pub fn update_event(&self) -> Result<Value, Error> {
        TranscriptionSessionConfig::from(self.clone()).update_event()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct TranscriptionSessionConfig {
    pub model_id: String,
    pub language: Option<String>,
    pub languages: Vec<String>,
    pub prompt: Option<String>,
    pub keywords: Vec<String>,
    pub delay: Option<TranscriptionDelay>,
    pub turn_detection: TurnDetection,
}

impl From<TranscriptionSession> for TranscriptionSessionConfig {
    fn from(value: TranscriptionSession) -> Self {
        Self {
            model_id: value.model_id,
            language: value.language,
            languages: Vec::new(),
            prompt: value.prompt,
            keywords: Vec::new(),
            delay: None,
            turn_detection: TurnDetection::None,
        }
    }
}

impl TranscriptionSessionConfig {
    pub fn session_object(&self) -> Result<Value, Error> {
        if self.model_id.trim().is_empty()
            || self.model_id.len() > 256
            || self.model_id.chars().any(char::is_control)
            || self
                .language
                .as_ref()
                .is_some_and(|l| l.len() > 32 || l.chars().any(char::is_control))
            || self.languages.len() > 100
            || self.languages.iter().any(|l| {
                l.len() < 2
                    || l.len() > 16
                    || !l.bytes().all(|b| b.is_ascii_lowercase() || b == b'-')
            })
            || self
                .prompt
                .as_ref()
                .is_some_and(|p| p.len() > 16 * 1024 || p.contains('\0'))
            || self.keywords.len() > 100
            || self.keywords.iter().any(|k| {
                k.trim().is_empty()
                    || k.len() > 512
                    || k.chars()
                        .any(|c| matches!(c, '<' | '>' | '\r' | '\n' | '\0'))
            })
        {
            return Err(Error::InvalidInput);
        }
        let mut transcription = json!({"model": self.model_id});
        if let Some(language) = self.language.as_deref().filter(|s| !s.trim().is_empty()) {
            transcription["language"] = json!(language.trim());
        }
        if !self.languages.is_empty() {
            transcription["languages"] = json!(self.languages);
        }
        if let Some(prompt) = self.prompt.as_deref().filter(|s| !s.trim().is_empty()) {
            transcription["prompt"] = json!(prompt.trim());
        }
        if !self.keywords.is_empty() {
            transcription["keywords"] = json!(self.keywords);
        }
        if let Some(delay) = &self.delay {
            transcription["delay"] = delay.to_json()?;
        }
        let turn_detection = self.turn_detection.to_json()?;
        Ok(json!({
            "type": "transcription",
            "audio": {
                "input": {
                    "format": { "type": "audio/pcm", "rate": 24000 },
                    "transcription": transcription,
                    "turn_detection": turn_detection
                }
            }
        }))
    }

    pub fn update_event(&self) -> Result<Value, Error> {
        Ok(json!({
            "type": "session.update",
            "session": self.session_object()?,
        }))
    }

    pub fn client_secret_request(&self) -> Result<Value, Error> {
        Ok(json!({
            "expires_after": {"anchor": "created_at", "seconds": 60},
            "session": self.session_object()?,
        }))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ClientSecret {
    pub value: String,
    pub expires_at: Option<i64>,
    pub raw: Value,
}

pub fn parse_client_secret(bytes: &[u8]) -> Result<ClientSecret, Error> {
    if bytes.len() > MAX_SECRET_RESPONSE_BYTES {
        return Err(Error::ResponseTooLarge);
    }
    let raw: Value = serde_json::from_slice(bytes).map_err(|_| Error::InvalidResponse)?;
    if raw.get("error").is_some_and(|e| !e.is_null()) {
        return Err(Error::ProviderFailed);
    }
    let value = raw
        .get("value")
        .or_else(|| raw.get("client_secret").and_then(|v| v.get("value")))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.len() <= 2048 && !s.chars().any(char::is_control))
        .ok_or(Error::InvalidResponse)?
        .to_owned();
    let expires_at = raw
        .get("expires_at")
        .or_else(|| raw.get("client_secret").and_then(|v| v.get("expires_at")))
        .and_then(Value::as_i64);
    Ok(ClientSecret {
        value,
        expires_at,
        raw,
    })
}

/// Explicit Realtime commands; a single sender can be used concurrently with
/// a separate receiver after splitting the WebSocket.
pub enum Command<'a> {
    Configure(&'a AudioSession),
    ConfigureExt(&'a AudioSessionConfig),
    ConfigureTranslation(&'a TranslationSession),
    ConfigureTranscription(&'a TranscriptionSession),
    ConfigureTranscriptionExt(&'a TranscriptionSessionConfig),
    SendText(String),
    SendImage { media_type: String, base64: String },
    AppendPcm(&'a [u8]),
    CommitAudio,
    ClearAudio,
    CreateResponse,
    CancelResponse,
    TruncateAudio { item_id: &'a str, played_ms: u64 },
}

impl Command<'_> {
    pub fn event(&self) -> Result<Value, Error> {
        Ok(match self {
            Self::Configure(config) => config.update_event()?,
            Self::ConfigureExt(config) => config.update_event()?,
            Self::ConfigureTranslation(config) => config.update_event()?,
            Self::ConfigureTranscription(config) => config.update_event()?,
            Self::ConfigureTranscriptionExt(config) => config.update_event()?,
            Self::SendText(text) => {
                if text.trim().is_empty() || text.len() > 128 * 1024 || text.contains('\0') {
                    return Err(Error::InvalidInput);
                }
                json!({
                    "type": "conversation.item.create",
                    "item": {
                        "type": "message",
                        "role": "user",
                        "content": [{"type": "input_text", "text": text}],
                    }
                })
            }
            Self::SendImage { media_type, base64 } => {
                if !matches!(
                    media_type.as_str(),
                    "image/jpeg" | "image/png" | "image/webp" | "image/gif"
                ) || base64.is_empty()
                    || base64.len() > MAX_IMAGE_BASE64_BYTES
                {
                    return Err(Error::InvalidInput);
                }
                let decoded = STANDARD.decode(base64).map_err(|_| Error::InvalidInput)?;
                if decoded.is_empty() {
                    return Err(Error::InvalidInput);
                }
                json!({
                    "type": "conversation.item.create",
                    "item": {
                        "type": "message",
                        "role": "user",
                        "content": [{
                            "type": "input_image",
                            "image_url": format!("data:{media_type};base64,{base64}"),
                        }],
                    }
                })
            }
            Self::AppendPcm(pcm) => {
                if pcm.is_empty()
                    || pcm.len() > MAX_AUDIO_CHUNK_BYTES
                    || !pcm.len().is_multiple_of(2)
                {
                    return Err(Error::InvalidInput);
                }
                json!({"type":"input_audio_buffer.append","audio":STANDARD.encode(pcm)})
            }
            Self::CommitAudio => json!({"type":"input_audio_buffer.commit"}),
            Self::ClearAudio => json!({"type":"input_audio_buffer.clear"}),
            Self::CreateResponse => json!({"type":"response.create"}),
            Self::CancelResponse => json!({"type":"response.cancel"}),
            Self::TruncateAudio { item_id, played_ms } => {
                if item_id.is_empty()
                    || item_id.len() > 512
                    || item_id.chars().any(char::is_control)
                {
                    return Err(Error::InvalidInput);
                }
                json!({"type":"conversation.item.truncate","item_id":item_id,"content_index":0,"audio_end_ms":played_ms})
            }
        })
    }
}

/// A response can contain multiple audio content parts. Retain the identity
/// with every chunk; played duration and truncation are the caller's duty.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputPart {
    pub response_id: String,
    pub item_id: String,
    pub output_index: u64,
    pub content_index: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    SessionCreated(Value),
    SessionUpdated(Value),
    InputCommitted {
        item_id: String,
    },
    AudioDelta {
        part: OutputPart,
        pcm: Vec<u8>,
    },
    AudioDone {
        part: OutputPart,
    },
    TranscriptDelta {
        part: OutputPart,
        text: String,
    },
    TranscriptDone {
        part: OutputPart,
        text: String,
    },
    TextDelta {
        part: OutputPart,
        text: String,
    },
    TextDone {
        part: OutputPart,
        text: String,
    },
    InputTranscriptDelta {
        item_id: String,
        text: String,
    },
    InputTranscriptDone {
        item_id: String,
        text: String,
    },
    ResponseDone {
        id: String,
        status: ResponseStatus,
        usage: Option<Value>,
        response: Value,
    },
    ProviderError(Value),
    /// Retains other lifecycle, input transcription, tool, and rate events.
    Other(Value),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResponseStatus {
    Completed,
    Cancelled,
    Failed,
    Incomplete,
}

fn field_id(value: &Value, name: &str) -> Result<String, Error> {
    value
        .get(name)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.len() <= 512 && !s.chars().any(char::is_control))
        .map(str::to_owned)
        .ok_or(Error::InvalidResponse)
}

fn output_part(value: &Value) -> Result<OutputPart, Error> {
    Ok(OutputPart {
        response_id: field_id(value, "response_id")?,
        item_id: field_id(value, "item_id")?,
        output_index: value
            .get("output_index")
            .and_then(Value::as_u64)
            .ok_or(Error::InvalidResponse)?,
        content_index: value
            .get("content_index")
            .and_then(Value::as_u64)
            .ok_or(Error::InvalidResponse)?,
    })
}

pub fn parse_event(raw: &str) -> Result<Event, Error> {
    if raw.len() > MAX_EVENT_BYTES {
        return Err(Error::ResponseTooLarge);
    }
    let value: Value = serde_json::from_str(raw).map_err(|_| Error::InvalidResponse)?;
    let kind = value
        .get("type")
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty() && v.len() <= 256)
        .ok_or(Error::InvalidResponse)?;
    let text = |name| {
        value
            .get(name)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or(Error::InvalidResponse)
    };
    Ok(match kind {
        "session.created" => Event::SessionCreated(value),
        "session.updated" => Event::SessionUpdated(value),
        "input_audio_buffer.committed" => Event::InputCommitted {
            item_id: field_id(&value, "item_id")?,
        },
        "response.output_audio.delta" => {
            let encoded = value
                .get("delta")
                .and_then(Value::as_str)
                .ok_or(Error::InvalidResponse)?;
            let pcm = STANDARD
                .decode(encoded)
                .map_err(|_| Error::InvalidResponse)?;
            if pcm.is_empty() || pcm.len() > MAX_AUDIO_CHUNK_BYTES {
                return Err(Error::InvalidResponse);
            }
            Event::AudioDelta {
                part: output_part(&value)?,
                pcm,
            }
        }
        "response.output_audio.done" => Event::AudioDone {
            part: output_part(&value)?,
        },
        "response.output_audio_transcript.delta" => Event::TranscriptDelta {
            part: output_part(&value)?,
            text: text("delta")?,
        },
        "response.output_audio_transcript.done" => Event::TranscriptDone {
            part: output_part(&value)?,
            text: text("transcript")?,
        },
        "response.output_text.delta" => Event::TextDelta {
            part: output_part(&value)?,
            text: text("delta")?,
        },
        "response.output_text.done" => Event::TextDone {
            part: output_part(&value)?,
            text: text("text")?,
        },
        "conversation.item.input_audio_transcription.delta" => Event::InputTranscriptDelta {
            item_id: field_id(&value, "item_id")?,
            text: text("delta")?,
        },
        "conversation.item.input_audio_transcription.completed" => Event::InputTranscriptDone {
            item_id: field_id(&value, "item_id")?,
            text: text("transcript")?,
        },
        "response.done" => {
            let response = value
                .get("response")
                .filter(|v| v.is_object())
                .ok_or(Error::InvalidResponse)?;
            let status = match response.get("status").and_then(Value::as_str) {
                Some("completed") => ResponseStatus::Completed,
                Some("cancelled") => ResponseStatus::Cancelled,
                Some("failed") => ResponseStatus::Failed,
                Some("incomplete") => ResponseStatus::Incomplete,
                _ => return Err(Error::InvalidResponse),
            };
            Event::ResponseDone {
                id: field_id(response, "id")?,
                status,
                usage: response.get("usage").filter(|v| !v.is_null()).cloned(),
                response: response.clone(),
            }
        }
        "error" => Event::ProviderError(value),
        _ => Event::Other(value),
    })
}

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use tokio::io::{AsyncRead, AsyncWrite};
    use tokio_tungstenite::{
        WebSocketStream,
        tungstenite::{Message, client::IntoClientRequest, protocol::WebSocketConfig},
    };
    pub type Connection = Socket<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;
    pub struct Socket<T> {
        socket: WebSocketStream<T>,
    }
    pub struct Sender<T> {
        sink: futures_util::stream::SplitSink<WebSocketStream<T>, Message>,
    }
    pub struct Receiver<T> {
        stream: futures_util::stream::SplitStream<WebSocketStream<T>>,
    }
    impl<T: AsyncRead + AsyncWrite + Unpin> Sender<T> {
        pub async fn send(&mut self, command: Command<'_>) -> Result<(), Error> {
            let value = command.event()?;
            let encoded = serde_json::to_string(&value).map_err(|_| Error::InvalidInput)?;
            if encoded.len() > MAX_EVENT_BYTES {
                return Err(Error::RequestTooLarge);
            }
            self.sink
                .send(Message::Text(encoded.into()))
                .await
                .map_err(|_| Error::Transport)
        }
        pub async fn close(mut self) -> Result<(), Error> {
            self.sink.close().await.map_err(|_| Error::Transport)
        }
    }
    impl<T: AsyncRead + AsyncWrite + Unpin> Receiver<T> {
        pub async fn next_event(&mut self) -> Result<Event, Error> {
            loop {
                match self.stream.next().await {
                    Some(Ok(Message::Text(text))) => return parse_event(&text),
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                    Some(Ok(Message::Close(_))) | None => return Err(Error::StreamInterrupted),
                    Some(Ok(_)) => return Err(Error::InvalidResponse),
                    Some(Err(_)) => return Err(Error::StreamInterrupted),
                }
            }
        }
    }
    #[cfg(test)]
    impl<T: AsyncRead + AsyncWrite + Unpin> Socket<T> {
        pub(super) fn from_test_socket(socket: WebSocketStream<T>) -> Self {
            Self { socket }
        }
    }
    impl Connection {
        /// Connects to OpenAI Realtime (honoring `model.base_url`), routing
        /// `openai_realtime_transcription` to `?intent=transcription` and
        /// `openai_realtime` / `openai_realtime_translation` to `?model=...`.
        pub async fn connect(model: &Model, key: String) -> Result<Self, Error> {
            let url = ws_endpoint(model)?;
            let key = Zeroizing::new(key);
            if key.trim().is_empty() {
                return Err(Error::InvalidKey);
            }
            let mut auth = reqwest::header::HeaderValue::from_str(&format!("Bearer {}", *key))
                .map_err(|_| Error::InvalidKey)?;
            auth.set_sensitive(true);
            let mut request = url
                .as_str()
                .into_client_request()
                .map_err(|_| Error::InvalidEndpoint)?;
            request
                .headers_mut()
                .insert(reqwest::header::AUTHORIZATION, auth);
            let config = WebSocketConfig::default()
                .max_message_size(Some(MAX_EVENT_BYTES))
                .max_frame_size(Some(MAX_EVENT_BYTES));
            let (socket, _) = tokio::time::timeout(
                std::time::Duration::from_secs(30),
                tokio_tungstenite::connect_async_with_config(request, Some(config), false),
            )
            .await
            .map_err(|_| Error::Transport)?
            .map_err(|_| Error::Transport)?;
            Ok(Self { socket })
        }
    }
    impl<T: AsyncRead + AsyncWrite + Unpin> Socket<T> {
        pub fn split(self) -> (Sender<T>, Receiver<T>) {
            let (sink, stream) = self.socket.split();
            (Sender { sink }, Receiver { stream })
        }
        async fn send(&mut self, value: Value) -> Result<(), Error> {
            let encoded = serde_json::to_string(&value).map_err(|_| Error::InvalidInput)?;
            if encoded.len() > MAX_EVENT_BYTES {
                return Err(Error::RequestTooLarge);
            }
            self.socket
                .send(Message::Text(encoded.into()))
                .await
                .map_err(|_| Error::Transport)
        }
        pub async fn send_command(&mut self, command: Command<'_>) -> Result<(), Error> {
            self.send(command.event()?).await
        }
        pub async fn configure(&mut self, config: &AudioSession) -> Result<(), Error> {
            self.send(config.update_event()?).await
        }
        pub async fn configure_ext(&mut self, config: &AudioSessionConfig) -> Result<(), Error> {
            self.send(config.update_event()?).await
        }
        pub async fn configure_translation(
            &mut self,
            config: &TranslationSession,
        ) -> Result<(), Error> {
            self.send(config.update_event()?).await
        }
        pub async fn configure_transcription(
            &mut self,
            config: &TranscriptionSession,
        ) -> Result<(), Error> {
            self.send(config.update_event()?).await
        }
        pub async fn configure_transcription_ext(
            &mut self,
            config: &TranscriptionSessionConfig,
        ) -> Result<(), Error> {
            self.send(config.update_event()?).await
        }
        pub async fn send_text(&mut self, text: String) -> Result<(), Error> {
            self.send(Command::SendText(text).event()?).await
        }
        pub async fn send_image(&mut self, media_type: String, base64: String) -> Result<(), Error> {
            self.send(Command::SendImage { media_type, base64 }.event()?)
                .await
        }
        pub async fn append_pcm(&mut self, pcm: &[u8]) -> Result<(), Error> {
            self.send(Command::AppendPcm(pcm).event()?).await
        }
        pub async fn commit_audio(&mut self) -> Result<(), Error> {
            self.send(Command::CommitAudio.event()?).await
        }
        pub async fn clear_audio(&mut self) -> Result<(), Error> {
            self.send(Command::ClearAudio.event()?).await
        }
        pub async fn create_response(&mut self) -> Result<(), Error> {
            self.send(Command::CreateResponse.event()?).await
        }
        pub async fn cancel_response(&mut self) -> Result<(), Error> {
            self.send(Command::CancelResponse.event()?).await
        }
        pub async fn truncate_audio(&mut self, item_id: &str, played_ms: u64) -> Result<(), Error> {
            self.send(Command::TruncateAudio { item_id, played_ms }.event()?)
                .await
        }
        pub async fn next_event(&mut self) -> Result<Event, Error> {
            loop {
                match self.socket.next().await {
                    Some(Ok(Message::Text(text))) => return parse_event(&text),
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                    Some(Ok(Message::Close(_))) | None => return Err(Error::StreamInterrupted),
                    Some(Ok(_)) => return Err(Error::InvalidResponse),
                    Some(Err(_)) => return Err(Error::StreamInterrupted),
                }
            }
        }
        pub async fn close(mut self) -> Result<(), Error> {
            self.socket.close(None).await.map_err(|_| Error::Transport)
        }
    }

    pub async fn create_realtime_client_secret(
        model: &Model,
        key: String,
        config: &AudioSessionConfig,
    ) -> Result<ClientSecret, Error> {
        if !supports_model(model) {
            return Err(Error::InvalidModel);
        }
        let url = realtime_client_secret_endpoint(model)?;
        let update = config.update_event()?;
        let mut session = update["session"].clone();
        session["model"] = json!(model.model_id);
        let body = json!({
            "expires_after": { "anchor": "created_at", "seconds": 60 },
            "session": session,
        });
        post_client_secret(url, key, &body).await
    }

    pub async fn create_translation_client_secret(
        model: &Model,
        key: String,
        session: &TranslationSession,
    ) -> Result<ClientSecret, Error> {
        let url = translation_client_secret_endpoint(model)?;
        let body = session.client_secret_request(model)?;
        post_client_secret(url, key, &body).await
    }

    pub async fn create_transcription_client_secret(
        model: &Model,
        key: String,
        session: &TranscriptionSessionConfig,
    ) -> Result<ClientSecret, Error> {
        if !supports_transcription_model(model) {
            return Err(Error::InvalidModel);
        }
        let url = realtime_client_secret_endpoint(model)?;
        let body = session.client_secret_request()?;
        post_client_secret(url, key, &body).await
    }

    async fn post_client_secret(
        url: url::Url,
        key: String,
        body: &Value,
    ) -> Result<ClientSecret, Error> {
        use futures_util::StreamExt;
        let key = Zeroizing::new(key);
        if key.trim().is_empty() {
            return Err(Error::InvalidKey);
        }
        let mut auth = reqwest::header::HeaderValue::from_str(&format!("Bearer {}", *key))
            .map_err(|_| Error::InvalidKey)?;
        auth.set_sensitive(true);
        let client = reqwest::Client::builder()
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .map_err(|_| Error::Transport)?;
        let response = client
            .post(url)
            .header(reqwest::header::AUTHORIZATION, auth)
            .json(body)
            .send()
            .await
            .map_err(|_| Error::Transport)?;
        if !response.status().is_success() {
            return Err(Error::Http(response.status().as_u16()));
        }
        let mut bytes = Zeroizing::new(Vec::new());
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|_| Error::Transport)?;
            if bytes.len().saturating_add(chunk.len()) > MAX_SECRET_RESPONSE_BYTES {
                return Err(Error::ResponseTooLarge);
            }
            bytes.extend_from_slice(&chunk);
        }
        parse_client_secret(&bytes)
    }
}
#[cfg(not(target_arch = "wasm32"))]
pub use native::{
    Connection, Receiver, Sender, Socket, create_realtime_client_secret,
    create_transcription_client_secret, create_translation_client_secret,
};

#[cfg(target_arch = "wasm32")]
mod wasm {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use gloo_net::websocket::{Message, futures::WebSocket};

    pub struct BrowserSocket {
        socket: WebSocket,
    }
    pub struct BrowserSender {
        sink: futures_util::stream::SplitSink<WebSocket, Message>,
    }
    pub struct BrowserReceiver {
        stream: futures_util::stream::SplitStream<WebSocket>,
    }

    impl BrowserSocket {
        /// Connects over browser WebSocket using OpenAI's documented subprotocol token mechanism
        /// (or an ephemeral `ek_...` secret).
        pub async fn connect(model: &Model, key_or_secret: String) -> Result<Self, Error> {
            let key = Zeroizing::new(key_or_secret);
            if key.trim().is_empty()
                || !key
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
            {
                return Err(Error::InvalidKey);
            }
            let window = web_sys::window().ok_or(Error::Transport)?;
            if !window.is_secure_context() {
                return Err(Error::UnsupportedTransport);
            }
            let url = ws_endpoint(model)?;
            let proto_key = Zeroizing::new(format!("openai-insecure-api-key.{}", *key));
            let socket = WebSocket::open_with_protocols(
                url.as_str(),
                &["realtime", proto_key.as_str()],
            )
            .map_err(|_| Error::Transport)?;
            Ok(Self { socket })
        }

        pub fn split(self) -> (BrowserSender, BrowserReceiver) {
            let (sink, stream) = self.socket.split();
            (BrowserSender { sink }, BrowserReceiver { stream })
        }

        pub async fn send(&mut self, command: Command<'_>) -> Result<(), Error> {
            let encoded =
                serde_json::to_string(&command.event()?).map_err(|_| Error::InvalidInput)?;
            if encoded.len() > MAX_EVENT_BYTES {
                return Err(Error::RequestTooLarge);
            }
            self.socket
                .send(Message::Text(encoded))
                .await
                .map_err(|_| Error::Transport)
        }

        pub async fn next_event(&mut self) -> Result<Event, Error> {
            match self.socket.next().await {
                Some(Ok(Message::Text(text))) => parse_event(&text),
                Some(Ok(Message::Bytes(_))) => Err(Error::InvalidResponse),
                Some(Err(_)) | None => Err(Error::StreamInterrupted),
            }
        }

        pub async fn close(self) -> Result<(), Error> {
            self.socket.close(None, None).map_err(|_| Error::Transport)
        }
    }

    impl BrowserSender {
        pub async fn send(&mut self, command: Command<'_>) -> Result<(), Error> {
            let encoded =
                serde_json::to_string(&command.event()?).map_err(|_| Error::InvalidInput)?;
            if encoded.len() > MAX_EVENT_BYTES {
                return Err(Error::RequestTooLarge);
            }
            self.sink
                .send(Message::Text(encoded))
                .await
                .map_err(|_| Error::Transport)
        }

        pub async fn close(mut self) -> Result<(), Error> {
            self.sink.close().await.map_err(|_| Error::Transport)
        }
    }

    impl BrowserReceiver {
        pub async fn next_event(&mut self) -> Result<Event, Error> {
            match self.stream.next().await {
                Some(Ok(Message::Text(text))) => parse_event(&text),
                Some(Ok(Message::Bytes(_))) => Err(Error::InvalidResponse),
                Some(Err(_)) | None => Err(Error::StreamInterrupted),
            }
        }
    }

    pub async fn create_translation_client_secret_browser(
        model: &Model,
        key: String,
        session: &TranslationSession,
    ) -> Result<ClientSecret, Error> {
        let endpoint = translation_client_secret_endpoint(model)?;
        let body = session.client_secret_request(model)?;
        let key = Zeroizing::new(key);
        let bytes = crate::browser::post_json_limits(
            &key,
            endpoint.as_str(),
            &body,
            MAX_EVENT_BYTES,
            MAX_SECRET_RESPONSE_BYTES,
            30_000,
        )
        .await?;
        parse_client_secret(&bytes)
    }

    pub async fn create_transcription_client_secret_browser(
        model: &Model,
        key: String,
        session: &TranscriptionSessionConfig,
    ) -> Result<ClientSecret, Error> {
        if !supports_transcription_model(model) {
            return Err(Error::InvalidModel);
        }
        let endpoint = realtime_client_secret_endpoint(model)?;
        let body = session.client_secret_request()?;
        let key = Zeroizing::new(key);
        let bytes = crate::browser::post_json_limits(
            &key,
            endpoint.as_str(),
            &body,
            MAX_EVENT_BYTES,
            MAX_SECRET_RESPONSE_BYTES,
            30_000,
        )
        .await?;
        parse_client_secret(&bytes)
    }

    pub async fn exchange_webrtc_sdp_browser(
        model: &Model,
        secret_or_key: String,
        offer_sdp: &str,
    ) -> Result<String, Error> {
        crate::openai_live::validate_sdp_offer(offer_sdp)?;
        let endpoint = calls_endpoint(model)?;
        let secret = Zeroizing::new(secret_or_key);
        let bytes = crate::browser::post_sdp(&secret, endpoint.as_str(), offer_sdp, MAX_SDP_BYTES)
            .await?;
        crate::openai_live::parse_sdp_answer(&bytes)
    }
}
#[cfg(target_arch = "wasm32")]
pub use wasm::{
    BrowserReceiver, BrowserSender, BrowserSocket, create_transcription_client_secret_browser,
    create_translation_client_secret_browser, exchange_webrtc_sdp_browser,
};

#[cfg(test)]
mod tests {
    use super::*;
    fn config() -> AudioSession {
        AudioSession {
            instructions: "Speak clearly".into(),
            voice: "marin".into(),
            max_output_tokens: 512,
        }
    }
    #[test]
    fn commands_configure_manual_pcm_and_validate_untrusted_events() {
        let event = config().update_event().unwrap();
        assert_eq!(
            event["session"]["audio"]["input"]["turn_detection"],
            Value::Null
        );
        assert_eq!(event["session"]["audio"]["input"]["format"]["rate"], 24000);
        assert_eq!(event["session"]["audio"]["output"]["voice"], "marin");
        let ext = config().with_options(
            vec!["audio".into(), "text".into()],
            TurnDetection::SemanticVad {
                eagerness: Some("medium".into()),
                create_response: Some(true),
                interrupt_response: Some(true),
            },
        );
        let ext_event = Command::ConfigureExt(&ext).event().unwrap();
        assert_eq!(
            ext_event["session"]["output_modalities"],
            json!(["audio", "text"])
        );
        assert_eq!(
            ext_event["session"]["audio"]["input"]["turn_detection"]["type"],
            "semantic_vad"
        );
        let text_item = Command::SendText("hello".into()).event().unwrap();
        assert_eq!(text_item["type"], "conversation.item.create");
        assert_eq!(text_item["item"]["content"][0]["text"], "hello");
        let img_item = Command::SendImage {
            media_type: "image/png".into(),
            base64: STANDARD.encode(b"\x89PNG"),
        }
        .event()
        .unwrap();
        assert_eq!(img_item["item"]["content"][0]["type"], "input_image");
        assert!(
            img_item["item"]["content"][0]["image_url"]
                .as_str()
                .unwrap()
                .starts_with("data:image/png;base64,")
        );
        assert_eq!(
            Command::AppendPcm(&[1, 2]).event().unwrap()["audio"],
            "AQI="
        );
        assert_eq!(
            Command::AppendPcm(&[1]).event().unwrap_err(),
            Error::InvalidInput
        );
        assert_eq!(
            Command::TruncateAudio {
                item_id: "item_1",
                played_ms: 500
            }
            .event()
            .unwrap()["audio_end_ms"],
            500
        );
        let mut bad = config();
        bad.max_output_tokens = 0;
        assert_eq!(bad.update_event().unwrap_err(), Error::InvalidInput);
        assert_eq!(parse_event(r#"{"type":"response.output_audio.delta","response_id":"r","item_id":"i","output_index":0,"content_index":0,"delta":"!"}"#).unwrap_err(),Error::InvalidResponse);
        assert!(matches!(
            parse_event(r#"{"type":"response.output_text.done","response_id":"r","item_id":"i","output_index":0,"content_index":0,"text":"finished"}"#).unwrap(),
            Event::TextDone { text, .. } if text == "finished"
        ));
        assert_eq!(
            parse_event(r#"{"type":"response.done","response":{"id":"r","status":"in_progress"}}"#)
                .unwrap_err(),
            Error::InvalidResponse
        );
        assert!(matches!(
            parse_event(r#"{"type":"response.done","response":{"id":"r","status":"cancelled"}}"#)
                .unwrap(),
            Event::ResponseDone {
                status: ResponseStatus::Cancelled,
                ..
            }
        ));
        let mut catalog =
            chat_core::Catalog::from_toml(include_str!("../../../config/models.example.toml"))
                .unwrap();
        assert!(supports_model(&catalog.models["openai_realtime"]));
        assert!(supports_model(&catalog.models["openai_realtime_mini"]));
        assert!(!supports_model(&catalog.models["openai_live"]));
        assert!(supports_live_model(&catalog.models["openai_live"]));
        assert!(supports_translation_model(&catalog.models["openai_translate"]));
        assert!(supports_transcription_model(
            &catalog.models["openai_live_transcribe"]
        ));
        assert!(supports_transcription_model(&catalog.models["openai_whisper"]));

        // Hot-plug custom model_id and base_url
        let custom_tx = catalog
            .models
            .get_mut("openai_live_transcribe")
            .unwrap();
        custom_tx.model_id = "gpt-transcribe-custom".into();
        custom_tx.base_url = Some("https://eu.openai.example/v1".into());
        assert!(supports_transcription_model(custom_tx));
        assert_eq!(
            ws_endpoint(custom_tx).unwrap().as_str(),
            "wss://eu.openai.example/v1/realtime?intent=transcription"
        );
        assert_eq!(
            ws_endpoint(&catalog.models["openai_realtime"])
                .unwrap()
                .as_str(),
            "wss://api.openai.com/v1/realtime?model=gpt-realtime-2.1"
        );
        assert_eq!(
            ws_endpoint(&catalog.models["openai_live"]).unwrap_err(),
            Error::UnsupportedProtocol
        );

        let tx_session = TranscriptionSession {
            model_id: "gpt-live-transcribe".into(),
            language: Some("zh".into()),
            prompt: Some("Technical terms".into()),
        };
        let tx_event = Command::ConfigureTranscription(&tx_session).event().unwrap();
        assert_eq!(tx_event["type"], "session.update");
        assert_eq!(tx_event["session"]["type"], "transcription");
        assert_eq!(
            tx_event["session"]["audio"]["input"]["transcription"]["model"],
            "gpt-live-transcribe"
        );

        let tx_ext = TranscriptionSessionConfig {
            model_id: "gpt-live-transcribe".into(),
            language: None,
            languages: vec!["en".into(), "zh-cn".into()],
            prompt: Some("Medical".into()),
            keywords: vec!["ICD-10".into()],
            delay: Some(TranscriptionDelay::Mode("low".into())),
            turn_detection: TurnDetection::server_vad(),
        };
        let tx_ext_event = Command::ConfigureTranscriptionExt(&tx_ext).event().unwrap();
        assert_eq!(
            tx_ext_event["session"]["audio"]["input"]["transcription"]["languages"],
            json!(["en", "zh-cn"])
        );
        assert_eq!(
            tx_ext_event["session"]["audio"]["input"]["transcription"]["keywords"],
            json!(["ICD-10"])
        );
        assert_eq!(
            tx_ext_event["session"]["audio"]["input"]["transcription"]["delay"],
            "low"
        );
        assert_eq!(
            tx_ext_event["session"]["audio"]["input"]["turn_detection"]["type"],
            "server_vad"
        );

        let tr = TranslationSession::new("zh-CN");
        let tr_event = Command::ConfigureTranslation(&tr).event().unwrap();
        assert_eq!(tr_event["session"]["type"], "translation");
        assert_eq!(
            tr_event["session"]["audio"]["output"]["language"],
            "zh-CN"
        );
        assert!(tr_event["session"]["audio"]["input"].get("language").is_none());
        assert_eq!(
            translation_client_secret_endpoint(&catalog.models["openai_translate"])
                .unwrap()
                .as_str(),
            "https://api.openai.com/v1/realtime/translations/client_secrets"
        );

        assert!(matches!(
            parse_event(r#"{"type":"conversation.item.input_audio_transcription.delta","item_id":"item_1","delta":"你好"}"#).unwrap(),
            Event::InputTranscriptDelta { item_id, text } if item_id == "item_1" && text == "你好"
        ));
        assert!(matches!(
            parse_event(r#"{"type":"conversation.item.input_audio_transcription.completed","item_id":"item_1","transcript":"你好世界"}"#).unwrap(),
            Event::InputTranscriptDone { item_id, text } if item_id == "item_1" && text == "你好世界"
        ));
    }
    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test]
    async fn duplex_stream_uploads_and_receives_audio_and_cancelled_completion() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::{
            WebSocketStream,
            tungstenite::{Message, protocol::Role},
        };
        let (client, server) = tokio::io::duplex(8192);
        let socket = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
        let mut server = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
        let task = tokio::spawn(async move {
            for expected in [
                "session.update",
                "input_audio_buffer.append",
                "input_audio_buffer.commit",
                "response.create",
                "response.cancel",
                "conversation.item.truncate",
            ] {
                let message = server.next().await.unwrap().unwrap();
                let value: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
                assert_eq!(value["type"], expected);
                if expected == "input_audio_buffer.append" {
                    assert_eq!(value["audio"], "AQIDBA==");
                }
                if expected == "conversation.item.truncate" {
                    assert_eq!(value["audio_end_ms"], 120);
                }
                if expected == "response.create" {
                    server.send(Message::Text(r#"{"type":"response.output_audio.delta","response_id":"r","item_id":"i","output_index":0,"content_index":0,"delta":"AQIDBA=="}"#.into())).await.unwrap();
                    server.send(Message::Text(r#"{"type":"response.output_audio.done","response_id":"r","item_id":"i","output_index":0,"content_index":0}"#.into())).await.unwrap();
                    server.send(Message::Text(r#"{"type":"response.done","response":{"id":"r","status":"cancelled","usage":{"total_tokens":3}}}"#.into())).await.unwrap();
                }
            }
        });
        let (mut sender, mut receiver) = native::Socket::from_test_socket(socket).split();
        let send = async {
            sender.send(Command::Configure(&config())).await.unwrap();
            sender
                .send(Command::AppendPcm(&[1, 2, 3, 4]))
                .await
                .unwrap();
            sender.send(Command::CommitAudio).await.unwrap();
            sender.send(Command::CreateResponse).await.unwrap();
            sender.send(Command::CancelResponse).await.unwrap();
            sender
                .send(Command::TruncateAudio {
                    item_id: "i",
                    played_ms: 120,
                })
                .await
                .unwrap();
        };
        let recv = async {
            assert!(
                matches!(receiver.next_event().await.unwrap(),Event::AudioDelta { pcm,.. } if pcm==[1,2,3,4])
            );
            assert!(matches!(
                receiver.next_event().await.unwrap(),
                Event::AudioDone { .. }
            ));
            assert!(matches!(
                receiver.next_event().await.unwrap(),
                Event::ResponseDone {
                    status: ResponseStatus::Cancelled,
                    usage: Some(_),
                    ..
                }
            ));
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(send, recv);
            task.await.unwrap();
        })
        .await
        .unwrap();
    }
}
