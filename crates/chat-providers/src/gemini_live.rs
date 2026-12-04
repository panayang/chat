//! Google Gemini Live & Live Translate WebSocket client (`gemini_live`, `gemini_live_translate`).
//!
//! Connects to `BidiGenerateContent`, sends `BidiGenerateContentSetup`, waits for
//! `setupComplete`, and exchanges `realtimeInput` / `clientContent` / `serverContent`
//! messages on both native (`tokio-tungstenite`) and browser (`gloo-net` WebSocket).
use crate::Error;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use chat_core::{Capability, Modality, Model};
use serde_json::{Value, json};
use zeroize::Zeroizing;

pub const MAX_AUDIO_CHUNK_BYTES: usize = 1024 * 1024;
pub const MAX_IMAGE_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_EVENT_BYTES: usize = 4 * 1024 * 1024;
const BIDI_PATH: &str =
    "/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent";

pub fn supports_live_model(model: &Model) -> bool {
    model.protocol == "gemini_live"
        && crate::valid_model_id(&model.model_id)
        && model.capabilities.contains(&Capability::Live)
        && (model.input.contains(&Modality::Audio) || model.input.contains(&Modality::Text))
        && (model.output.contains(&Modality::Audio) || model.output.contains(&Modality::Text))
        && model
            .base_url
            .as_deref()
            .is_none_or(crate::valid_https_base_url)
}

pub fn supports_translation_model(model: &Model) -> bool {
    model.protocol == "gemini_live_translate"
        && crate::valid_model_id(&model.model_id)
        && model.capabilities.contains(&Capability::Translation)
        && model.input.contains(&Modality::Audio)
        && (model.output.contains(&Modality::Audio) || model.output.contains(&Modality::Text))
        && model
            .base_url
            .as_deref()
            .is_none_or(crate::valid_https_base_url)
}

pub fn supports_any_live(model: &Model) -> bool {
    supports_live_model(model) || supports_translation_model(model)
}

pub fn ws_endpoint(model: &Model) -> Result<url::Url, Error> {
    if !supports_any_live(model) {
        return Err(Error::InvalidModel);
    }
    crate::resolve_ws_url(
        model.base_url.as_deref(),
        "https://generativelanguage.googleapis.com",
        "",
        BIDI_PATH,
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BidiGenerateContentSetup {
    pub system_instruction: Option<String>,
    pub response_modalities: Vec<String>,
    pub voice_name: Option<String>,
    pub thinking_level: Option<String>,
    pub target_language_code: Option<String>,
    pub echo_target_language: Option<bool>,
}

impl Default for BidiGenerateContentSetup {
    fn default() -> Self {
        Self {
            system_instruction: None,
            response_modalities: vec!["AUDIO".into()],
            voice_name: Some("Kore".into()),
            thinking_level: None,
            target_language_code: None,
            echo_target_language: None,
        }
    }
}

impl BidiGenerateContentSetup {
    pub fn translation(target_language_code: impl Into<String>, echo_target_language: bool) -> Self {
        Self {
            system_instruction: None,
            response_modalities: vec!["AUDIO".into()],
            voice_name: Some("Kore".into()),
            thinking_level: None,
            target_language_code: Some(target_language_code.into()),
            echo_target_language: Some(echo_target_language),
        }
    }

    pub fn setup_event(&self, model: &Model) -> Result<Value, Error> {
        if !supports_any_live(model) {
            return Err(Error::InvalidModel);
        }
        if self.response_modalities.is_empty()
            || self.response_modalities.len() > 2
            || self
                .response_modalities
                .iter()
                .any(|m| !matches!(m.as_str(), "AUDIO" | "TEXT" | "audio" | "text"))
        {
            return Err(Error::InvalidInput);
        }
        let modalities: Vec<String> = self
            .response_modalities
            .iter()
            .map(|m| m.to_ascii_uppercase())
            .collect();
        if modalities.len() == 2 && modalities[0] == modalities[1] {
            return Err(Error::InvalidInput);
        }
        if let Some(instr) = &self.system_instruction
            && (instr.len() > 64 * 1024 || instr.contains('\0'))
        {
            return Err(Error::InvalidInput);
        }
        let mut generation_config = json!({
            "responseModalities": modalities,
        });
        if let Some(voice) = &self.voice_name {
            if voice.is_empty()
                || voice.len() > 64
                || !voice
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            {
                return Err(Error::InvalidInput);
            }
            generation_config["speechConfig"] = json!({
                "voiceConfig": {
                    "prebuiltVoiceConfig": {
                        "voiceName": voice,
                    }
                }
            });
        }
        if let Some(level) = &self.thinking_level {
            let normalized = level.to_ascii_lowercase();
            if !matches!(normalized.as_str(), "minimal" | "low" | "medium" | "high") {
                return Err(Error::InvalidInput);
            }
            generation_config["thinkingConfig"] = json!({
                "thinking_level": normalized,
            });
        }
        if model.protocol == "gemini_live_translate" {
            let Some(lang) = self.target_language_code.as_deref() else {
                return Err(Error::InvalidInput);
            };
            if !crate::openai_realtime::valid_bcp47(lang) {
                return Err(Error::InvalidInput);
            }
            generation_config["target_language_code"] = json!(lang);
            if let Some(echo) = self.echo_target_language {
                generation_config["echo_target_language"] = json!(echo);
            }
        } else if let Some(lang) = &self.target_language_code {
            if !crate::openai_realtime::valid_bcp47(lang) {
                return Err(Error::InvalidInput);
            }
            generation_config["target_language_code"] = json!(lang);
            if let Some(echo) = self.echo_target_language {
                generation_config["echo_target_language"] = json!(echo);
            }
        }
        let full_model = if model.model_id.starts_with("models/") {
            model.model_id.clone()
        } else {
            format!("models/{}", model.model_id)
        };
        let mut setup = json!({
            "model": full_model,
            "generationConfig": generation_config,
        });
        if let Some(instr) = &self.system_instruction {
            setup["systemInstruction"] = json!({
                "parts": [{"text": instr}]
            });
        }
        Ok(json!({ "setup": setup }))
    }
}

pub enum Command<'a> {
    SendPcm16(&'a [u8]),
    SendImage { media_type: &'a str, bytes: &'a [u8] },
    SendText(&'a str),
    AudioStreamEnd,
}

impl Command<'_> {
    pub fn event(&self) -> Result<Value, Error> {
        Ok(match self {
            Self::SendPcm16(pcm) => {
                if pcm.is_empty()
                    || pcm.len() > MAX_AUDIO_CHUNK_BYTES
                    || !pcm.len().is_multiple_of(2)
                {
                    return Err(Error::InvalidInput);
                }
                json!({
                    "realtimeInput": {
                        "audio": {
                            "mimeType": "audio/pcm;rate=16000",
                            "data": STANDARD.encode(pcm),
                        }
                    }
                })
            }
            Self::SendImage { media_type, bytes } => {
                if !matches!(
                    *media_type,
                    "image/jpeg" | "image/png" | "image/webp"
                ) || bytes.is_empty()
                    || bytes.len() > MAX_IMAGE_BYTES
                {
                    return Err(Error::InvalidInput);
                }
                json!({
                    "realtimeInput": {
                        "video": {
                            "mimeType": media_type,
                            "data": STANDARD.encode(bytes),
                        }
                    }
                })
            }
            Self::SendText(text) => {
                if text.trim().is_empty() || text.len() > 128 * 1024 || text.contains('\0') {
                    return Err(Error::InvalidInput);
                }
                json!({
                    "clientContent": {
                        "turns": [{
                            "role": "user",
                            "parts": [{"text": text}]
                        }],
                        "turnComplete": true,
                    }
                })
            }
            Self::AudioStreamEnd => json!({
                "realtimeInput": {
                    "audioStreamEnd": true,
                }
            }),
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    SetupComplete(Value),
    TextDelta(String),
    AudioChunk { mime_type: String, pcm: Vec<u8> },
    InputTranscription(String),
    OutputTranscription(String),
    Interrupted,
    TurnComplete,
    GenerationComplete,
    Usage(Value),
    GoAway(Value),
    ProviderError(Value),
    Other(Value),
}

pub fn parse_event_bytes(bytes: &[u8]) -> Result<Vec<Event>, Error> {
    if bytes.len() > MAX_EVENT_BYTES {
        return Err(Error::ResponseTooLarge);
    }
    let raw = std::str::from_utf8(bytes).map_err(|_| Error::InvalidResponse)?;
    parse_event(raw)
}

pub fn parse_event(raw: &str) -> Result<Vec<Event>, Error> {
    if raw.len() > MAX_EVENT_BYTES {
        return Err(Error::ResponseTooLarge);
    }
    let value: Value = serde_json::from_str(raw).map_err(|_| Error::InvalidResponse)?;
    let obj = value.as_object().ok_or(Error::InvalidResponse)?;
    if obj.contains_key("error") {
        return Ok(vec![Event::ProviderError(value)]);
    }
    let mut events = Vec::new();
    if obj.contains_key("setupComplete") {
        events.push(Event::SetupComplete(value.clone()));
    }
    if let Some(go_away) = obj.get("goAway") {
        events.push(Event::GoAway(go_away.clone()));
    }
    if let Some(usage) = obj.get("usageMetadata") {
        events.push(Event::Usage(usage.clone()));
    }
    if let Some(sc) = obj.get("serverContent").and_then(Value::as_object) {
        if let Some(parts) = sc
            .get("modelTurn")
            .and_then(|m| m.get("parts"))
            .and_then(Value::as_array)
        {
            for part in parts {
                if part.get("thought").and_then(Value::as_bool) == Some(true) {
                    continue;
                }
                if let Some(text) = part.get("text").and_then(Value::as_str) {
                    events.push(Event::TextDelta(text.to_owned()));
                } else if let Some(inline) = part.get("inlineData").and_then(Value::as_object) {
                    let mime = inline
                        .get("mimeType")
                        .and_then(Value::as_str)
                        .ok_or(Error::InvalidResponse)?;
                    let data = inline
                        .get("data")
                        .and_then(Value::as_str)
                        .ok_or(Error::InvalidResponse)?;
                    if !mime.starts_with("audio/") {
                        return Err(Error::UnsupportedOutput);
                    }
                    let pcm = STANDARD
                        .decode(data)
                        .map_err(|_| Error::InvalidResponse)?;
                    if pcm.len() > MAX_AUDIO_CHUNK_BYTES {
                        return Err(Error::ResponseTooLarge);
                    }
                    if !pcm.is_empty() {
                        events.push(Event::AudioChunk {
                            mime_type: mime.to_owned(),
                            pcm,
                        });
                    }
                }
            }
        }
        if let Some(text) = sc
            .get("inputTranscription")
            .and_then(|v| v.get("text"))
            .and_then(Value::as_str)
        {
            events.push(Event::InputTranscription(text.to_owned()));
        }
        if let Some(text) = sc
            .get("outputTranscription")
            .and_then(|v| v.get("text"))
            .and_then(Value::as_str)
        {
            events.push(Event::OutputTranscription(text.to_owned()));
        }
        if sc.get("interrupted").and_then(Value::as_bool) == Some(true) {
            events.push(Event::Interrupted);
        }
        if sc.get("generationComplete").and_then(Value::as_bool) == Some(true) {
            events.push(Event::GenerationComplete);
        }
        if sc.get("turnComplete").and_then(Value::as_bool) == Some(true) {
            events.push(Event::TurnComplete);
        }
    }
    if events.is_empty() {
        events.push(Event::Other(value));
    }
    Ok(events)
}

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use std::collections::VecDeque;
    use tokio::io::{AsyncRead, AsyncWrite};
    use tokio_tungstenite::{
        WebSocketStream,
        tungstenite::{Message, client::IntoClientRequest, protocol::WebSocketConfig},
    };

    pub type Connection = Socket<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

    pub struct Socket<T> {
        socket: WebSocketStream<T>,
        pending: VecDeque<Event>,
        pub setup_complete: Value,
    }

    pub struct Sender<T> {
        sink: futures_util::stream::SplitSink<WebSocketStream<T>, Message>,
    }

    pub struct Receiver<T> {
        stream: futures_util::stream::SplitStream<WebSocketStream<T>>,
        pending: VecDeque<Event>,
    }

    impl<T: AsyncRead + AsyncWrite + Unpin> Sender<T> {
        pub async fn send(&mut self, command: Command<'_>) -> Result<(), Error> {
            let encoded =
                serde_json::to_string(&command.event()?).map_err(|_| Error::InvalidInput)?;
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
                if let Some(ev) = self.pending.pop_front() {
                    return Ok(ev);
                }
                match self.stream.next().await {
                    Some(Ok(Message::Text(text))) => {
                        self.pending.extend(parse_event(&text)?);
                    }
                    Some(Ok(Message::Binary(bytes))) => {
                        self.pending.extend(parse_event_bytes(&bytes)?);
                    }
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                    Some(Ok(Message::Close(_))) | None => return Err(Error::StreamInterrupted),
                    Some(Ok(_)) => return Err(Error::InvalidResponse),
                    Some(Err(_)) => return Err(Error::StreamInterrupted),
                }
            }
        }
    }

    impl Connection {
        pub async fn connect(
            model: &Model,
            key: String,
            setup: &BidiGenerateContentSetup,
        ) -> Result<Self, Error> {
            let setup_event = setup.setup_event(model)?;
            let url = ws_endpoint(model)?;
            let key = Zeroizing::new(key);
            if key.trim().is_empty() {
                return Err(Error::InvalidKey);
            }
            let mut key_header = reqwest::header::HeaderValue::from_str(&key)
                .map_err(|_| Error::InvalidKey)?;
            key_header.set_sensitive(true);
            let mut request = url
                .as_str()
                .into_client_request()
                .map_err(|_| Error::InvalidEndpoint)?;
            request.headers_mut().insert("x-goog-api-key", key_header);
            let ws_config = WebSocketConfig::default()
                .max_message_size(Some(MAX_EVENT_BYTES))
                .max_frame_size(Some(MAX_EVENT_BYTES));
            let (socket, _) = tokio::time::timeout(
                std::time::Duration::from_secs(30),
                tokio_tungstenite::connect_async_with_config(request, Some(ws_config), false),
            )
            .await
            .map_err(|_| Error::Transport)?
            .map_err(|_| Error::Transport)?;
            Socket::handshake(socket, setup_event).await
        }
    }

    impl<T: AsyncRead + AsyncWrite + Unpin> Socket<T> {
        pub(super) async fn handshake(
            mut socket: WebSocketStream<T>,
            setup_event: Value,
        ) -> Result<Self, Error> {
            let encoded = serde_json::to_string(&setup_event).map_err(|_| Error::InvalidInput)?;
            if encoded.len() > MAX_EVENT_BYTES {
                return Err(Error::RequestTooLarge);
            }
            socket
                .send(Message::Text(encoded.into()))
                .await
                .map_err(|_| Error::Transport)?;
            let mut pending = VecDeque::new();
            let setup_complete = tokio::time::timeout(std::time::Duration::from_secs(30), async {
                loop {
                    let parsed = match socket.next().await {
                        Some(Ok(Message::Text(text))) => parse_event(&text)?,
                        Some(Ok(Message::Binary(bytes))) => parse_event_bytes(&bytes)?,
                        Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                        Some(Ok(Message::Close(_))) | None => return Err(Error::StreamInterrupted),
                        Some(Ok(_)) => return Err(Error::InvalidResponse),
                        Some(Err(_)) => return Err(Error::StreamInterrupted),
                    };
                    for ev in parsed {
                        match ev {
                            Event::SetupComplete(v) => return Ok(v),
                            Event::ProviderError(_) => return Err(Error::ProviderFailed),
                            other => pending.push_back(other),
                        }
                    }
                }
            })
            .await
            .map_err(|_| Error::StreamInterrupted)??;
            Ok(Self {
                socket,
                pending,
                setup_complete,
            })
        }

        pub fn split(self) -> (Sender<T>, Receiver<T>) {
            let (sink, stream) = self.socket.split();
            (
                Sender { sink },
                Receiver {
                    stream,
                    pending: self.pending,
                },
            )
        }

        pub async fn send(&mut self, command: Command<'_>) -> Result<(), Error> {
            let encoded =
                serde_json::to_string(&command.event()?).map_err(|_| Error::InvalidInput)?;
            if encoded.len() > MAX_EVENT_BYTES {
                return Err(Error::RequestTooLarge);
            }
            self.socket
                .send(Message::Text(encoded.into()))
                .await
                .map_err(|_| Error::Transport)
        }

        pub async fn next_event(&mut self) -> Result<Event, Error> {
            loop {
                if let Some(ev) = self.pending.pop_front() {
                    return Ok(ev);
                }
                match self.socket.next().await {
                    Some(Ok(Message::Text(text))) => {
                        self.pending.extend(parse_event(&text)?);
                    }
                    Some(Ok(Message::Binary(bytes))) => {
                        self.pending.extend(parse_event_bytes(&bytes)?);
                    }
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
}
#[cfg(not(target_arch = "wasm32"))]
pub use native::{Connection, Receiver, Sender, Socket};

#[cfg(target_arch = "wasm32")]
mod wasm {
    use super::*;
    use futures_util::{
        SinkExt, StreamExt,
        future::{Either, select},
    };
    use gloo_net::websocket::{Message, futures::WebSocket};
    use std::collections::VecDeque;

    pub struct BrowserSocket {
        socket: WebSocket,
        pending: VecDeque<Event>,
        pub setup_complete: Value,
    }
    pub struct BrowserSender {
        sink: futures_util::stream::SplitSink<WebSocket, Message>,
    }
    pub struct BrowserReceiver {
        stream: futures_util::stream::SplitStream<WebSocket>,
        pending: VecDeque<Event>,
    }

    impl BrowserSocket {
        /// Connects to Gemini `BidiGenerateContent` from the browser. Because the
        /// browser WebSocket API cannot set custom `x-goog-api-key` headers, the
        /// key or ephemeral token is passed in the query string over WSS only.
        pub async fn connect(
            model: &Model,
            key: String,
            setup: &BidiGenerateContentSetup,
        ) -> Result<Self, Error> {
            let setup_event = setup.setup_event(model)?;
            let key = Zeroizing::new(key);
            if key.trim().is_empty()
                || key
                    .bytes()
                    .any(|b| b.is_ascii_control() || b.is_ascii_whitespace() || matches!(b, b'&' | b'#'))
            {
                return Err(Error::InvalidKey);
            }
            let window = web_sys::window().ok_or(Error::Transport)?;
            if !window.is_secure_context() {
                return Err(Error::UnsupportedTransport);
            }
            let mut url = ws_endpoint(model)?;
            url.query_pairs_mut().append_pair("key", &key);
            let mut socket = WebSocket::open(url.as_str()).map_err(|_| Error::Transport)?;
            let encoded = serde_json::to_string(&setup_event).map_err(|_| Error::InvalidInput)?;
            if encoded.len() > MAX_EVENT_BYTES {
                return Err(Error::RequestTooLarge);
            }
            socket
                .send(Message::Text(encoded))
                .await
                .map_err(|_| Error::Transport)?;
            let mut pending = VecDeque::new();
            let handshake = async {
                loop {
                    let parsed = match socket.next().await {
                        Some(Ok(Message::Text(text))) => parse_event(&text)?,
                        Some(Ok(Message::Bytes(bytes))) => parse_event_bytes(&bytes)?,
                        Some(Err(_)) | None => return Err(Error::StreamInterrupted),
                    };
                    for ev in parsed {
                        match ev {
                            Event::SetupComplete(v) => return Ok(v),
                            Event::ProviderError(_) => return Err(Error::ProviderFailed),
                            other => pending.push_back(other),
                        }
                    }
                }
            };
            let timeout = gloo_timers::future::TimeoutFuture::new(30_000);
            futures_util::pin_mut!(handshake, timeout);
            let setup_complete = match select(handshake, timeout).await {
                Either::Left((res, _)) => res?,
                Either::Right(_) => return Err(Error::StreamInterrupted),
            };
            Ok(Self {
                socket,
                pending,
                setup_complete,
            })
        }

        pub fn split(self) -> (BrowserSender, BrowserReceiver) {
            let (sink, stream) = self.socket.split();
            (
                BrowserSender { sink },
                BrowserReceiver {
                    stream,
                    pending: self.pending,
                },
            )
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
            loop {
                if let Some(ev) = self.pending.pop_front() {
                    return Ok(ev);
                }
                match self.socket.next().await {
                    Some(Ok(Message::Text(text))) => {
                        self.pending.extend(parse_event(&text)?);
                    }
                    Some(Ok(Message::Bytes(bytes))) => {
                        self.pending.extend(parse_event_bytes(&bytes)?);
                    }
                    Some(Err(_)) | None => return Err(Error::StreamInterrupted),
                }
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
            loop {
                if let Some(ev) = self.pending.pop_front() {
                    return Ok(ev);
                }
                match self.stream.next().await {
                    Some(Ok(Message::Text(text))) => {
                        self.pending.extend(parse_event(&text)?);
                    }
                    Some(Ok(Message::Bytes(bytes))) => {
                        self.pending.extend(parse_event_bytes(&bytes)?);
                    }
                    Some(Err(_)) | None => return Err(Error::StreamInterrupted),
                }
            }
        }
    }
}
#[cfg(target_arch = "wasm32")]
pub use wasm::{BrowserReceiver, BrowserSender, BrowserSocket};

#[cfg(test)]
mod tests {
    use super::*;
    use chat_core::Catalog;

    #[test]
    fn builds_bidi_setup_for_live_and_translate_and_parses_events() {
        let catalog =
            Catalog::from_toml(include_str!("../../../config/models.example.toml")).unwrap();
        let live = &catalog.models["gemini_4_live"];
        let translate = &catalog.models["gemini_4_live_translate"];
        assert!(supports_live_model(live));
        assert!(supports_translation_model(translate));
        assert_eq!(
            ws_endpoint(live).unwrap().as_str(),
            "wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent"
        );
        let mut custom = live.clone();
        custom.base_url = Some("https://gemini.relay.example".into());
        assert_eq!(
            ws_endpoint(&custom).unwrap().as_str(),
            "wss://gemini.relay.example/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent"
        );

        let setup = BidiGenerateContentSetup {
            system_instruction: Some("Helpful".into()),
            response_modalities: vec!["AUDIO".into(), "TEXT".into()],
            voice_name: Some("Puck".into()),
            thinking_level: Some("low".into()),
            target_language_code: None,
            echo_target_language: None,
        };
        let ev = setup.setup_event(live).unwrap();
        assert_eq!(ev["setup"]["model"], "models/gemini-4-live");
        assert_eq!(
            ev["setup"]["generationConfig"]["responseModalities"],
            json!(["AUDIO", "TEXT"])
        );
        assert_eq!(
            ev["setup"]["generationConfig"]["speechConfig"]["voiceConfig"]["prebuiltVoiceConfig"]
                ["voiceName"],
            "Puck"
        );
        assert_eq!(
            ev["setup"]["generationConfig"]["thinkingConfig"]["thinking_level"],
            "low"
        );

        // Translation model requires target_language_code
        assert!(setup.setup_event(translate).is_err());
        let tr_setup = BidiGenerateContentSetup::translation("zh-CN", true);
        let tr_ev = tr_setup.setup_event(translate).unwrap();
        assert_eq!(tr_ev["setup"]["model"], "models/gemini-4-live-translate");
        assert_eq!(
            tr_ev["setup"]["generationConfig"]["target_language_code"],
            "zh-CN"
        );
        assert_eq!(
            tr_ev["setup"]["generationConfig"]["echo_target_language"],
            true
        );

        let audio_cmd = Command::SendPcm16(&[1, 2, 3, 4]).event().unwrap();
        assert_eq!(
            audio_cmd["realtimeInput"]["audio"]["mimeType"],
            "audio/pcm;rate=16000"
        );
        assert_eq!(audio_cmd["realtimeInput"]["audio"]["data"], "AQIDBA==");

        let parsed = parse_event_bytes(
            br#"{"serverContent":{"modelTurn":{"parts":[{"thought":true,"text":"hidden"},{"text":"visible"},{"inlineData":{"mimeType":"audio/pcm;rate=24000","data":"AQIDBA=="}}]},"outputTranscription":{"text":"visible"},"turnComplete":true}}"#,
        )
        .unwrap();
        assert!(matches!(&parsed[0], Event::TextDelta(t) if t == "visible"));
        assert!(matches!(
            &parsed[1],
            Event::AudioChunk { pcm, .. } if pcm == &[1, 2, 3, 4]
        ));
        assert!(matches!(&parsed[2], Event::OutputTranscription(t) if t == "visible"));
        assert!(matches!(&parsed[3], Event::TurnComplete));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test]
    async fn duplex_handshake_handles_binary_and_text_frames() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::{
            WebSocketStream,
            tungstenite::{Message, protocol::Role},
        };
        let catalog =
            Catalog::from_toml(include_str!("../../../config/models.example.toml")).unwrap();
        let live = &catalog.models["gemini_4_live"];
        let setup_event = BidiGenerateContentSetup::default()
            .setup_event(live)
            .unwrap();
        let (client_io, server_io) = tokio::io::duplex(16 * 1024);
        let client_ws = WebSocketStream::from_raw_socket(client_io, Role::Client, None).await;
        let mut server_ws = WebSocketStream::from_raw_socket(server_io, Role::Server, None).await;
        let server_task = tokio::spawn(async move {
            let msg = server_ws.next().await.unwrap().unwrap();
            let val: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
            assert_eq!(val["setup"]["model"], "models/gemini-4-live");
            server_ws
                .send(Message::Binary(br#"{"setupComplete":{}}"#.to_vec().into()))
                .await
                .unwrap();
            let pcm_msg = server_ws.next().await.unwrap().unwrap();
            let pcm_val: Value = serde_json::from_str(pcm_msg.to_text().unwrap()).unwrap();
            assert_eq!(pcm_val["realtimeInput"]["audio"]["data"], "AQIDBA==");
            server_ws
                .send(Message::Binary(
                    br#"{"serverContent":{"modelTurn":{"parts":[{"text":"hi"}]},"turnComplete":true}}"#
                        .to_vec()
                        .into(),
                ))
                .await
                .unwrap();
        });
        let socket = Socket::handshake(client_ws, setup_event).await.unwrap();
        let (mut tx, mut rx) = socket.split();
        tx.send(Command::SendPcm16(&[1, 2, 3, 4])).await.unwrap();
        assert!(matches!(rx.next_event().await.unwrap(), Event::TextDelta(t) if t == "hi"));
        assert!(matches!(rx.next_event().await.unwrap(), Event::TurnComplete));
        server_task.await.unwrap();
    }
}
