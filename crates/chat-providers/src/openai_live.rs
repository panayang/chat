//! OpenAI Live Sessions (`gpt-live-1.1`, `openai_live` protocol).
//!
//! Native transport connects over WebSocket to `/v1/live/sessions`, sends
//! `session.start`, waits for `session.started`, and streams PCM16 audio and
//! live session updates (`session.instructions.append`, `session.update`,
//! `session.commentary.append`). Browser transport provides a WebRTC SDP
//! exchange helper via `POST /v1/live/sessions` as well as browser WebSocket.
use crate::Error;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use chat_core::{Capability, Modality, Model};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use zeroize::Zeroizing;

pub const MAX_AUDIO_CHUNK_BYTES: usize = 1024 * 1024;
pub const MAX_EVENT_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_SDP_BYTES: usize = 256 * 1024;

pub fn supports_model(model: &Model) -> bool {
    model.protocol == "openai_live"
        && crate::valid_model_id(&model.model_id)
        && model.capabilities.contains(&Capability::Live)
        && (model.input.contains(&Modality::Audio) || model.input.contains(&Modality::Text))
        && (model.output.contains(&Modality::Audio) || model.output.contains(&Modality::Text))
        && model
            .base_url
            .as_deref()
            .is_none_or(crate::valid_https_base_url)
}

pub fn ws_endpoint(model: &Model) -> Result<url::Url, Error> {
    crate::resolve_ws_url(
        model.base_url.as_deref(),
        "https://api.openai.com",
        "/v1",
        "/live/sessions",
    )
}

pub fn http_endpoint(model: &Model) -> Result<url::Url, Error> {
    crate::resolve_endpoint_url(
        model.base_url.as_deref(),
        "https://api.openai.com",
        "/v1",
        "/live/sessions",
    )
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WakePolicy {
    AlwaysOn,
    WakeWord,
    Semantic,
    Manual,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StandbyConfig {
    pub wake_policy: WakePolicy,
    pub idle_timeout_s: Option<u32>,
}

impl StandbyConfig {
    pub fn to_json(&self) -> Result<Value, Error> {
        if self
            .idle_timeout_s
            .is_some_and(|secs| !(1..=86_400).contains(&secs))
        {
            return Err(Error::InvalidInput);
        }
        let mut obj = json!({
            "wake_policy": self.wake_policy,
        });
        if let Some(secs) = self.idle_timeout_s {
            obj["idle_timeout_s"] = json!(secs);
        }
        Ok(obj)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct DelegationConfig {
    pub model: Option<String>,
    pub instructions: Option<String>,
    pub extra: Option<Value>,
}

impl DelegationConfig {
    pub fn to_json(&self) -> Result<Value, Error> {
        let mut obj = match &self.extra {
            Some(Value::Object(map)) => Value::Object(map.clone()),
            Some(_) => return Err(Error::InvalidInput),
            None => json!({}),
        };
        if let Some(model) = &self.model {
            if !crate::valid_model_id(model) {
                return Err(Error::InvalidInput);
            }
            obj["model"] = json!(model);
        }
        if let Some(instructions) = &self.instructions {
            if instructions.len() > 64 * 1024 || instructions.contains('\0') {
                return Err(Error::InvalidInput);
            }
            obj["instructions"] = json!(instructions);
        }
        Ok(obj)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct LiveAudioConfig {
    pub voice: String,
    pub input_sample_rate: u32,
    pub output_sample_rate: u32,
    pub output_modalities: Vec<String>,
}

impl Default for LiveAudioConfig {
    fn default() -> Self {
        Self {
            voice: "marin".into(),
            input_sample_rate: 24_000,
            output_sample_rate: 24_000,
            output_modalities: vec!["audio".into(), "text".into()],
        }
    }
}

impl LiveAudioConfig {
    pub fn to_json(&self) -> Result<Value, Error> {
        if self.voice.is_empty()
            || self.voice.len() > 64
            || !self
                .voice
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            || !matches!(self.input_sample_rate, 8000 | 16000 | 24000 | 48000)
            || !matches!(self.output_sample_rate, 8000 | 16000 | 24000 | 48000)
        {
            return Err(Error::InvalidInput);
        }
        Ok(json!({
            "input": {
                "format": {"type": "audio/pcm", "rate": self.input_sample_rate}
            },
            "output": {
                "format": {"type": "audio/pcm", "rate": self.output_sample_rate},
                "voice": self.voice
            }
        }))
    }

    fn validate_modalities(&self) -> Result<(), Error> {
        if self.output_modalities.is_empty()
            || self.output_modalities.len() > 2
            || self
                .output_modalities
                .iter()
                .any(|m| !matches!(m.as_str(), "audio" | "text"))
        {
            return Err(Error::InvalidInput);
        }
        if self.output_modalities.len() == 2
            && self.output_modalities[0] == self.output_modalities[1]
        {
            return Err(Error::InvalidInput);
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct SessionStartConfig {
    pub instructions: Option<String>,
    pub audio: LiveAudioConfig,
    pub delegation: Option<DelegationConfig>,
    pub standby: Option<StandbyConfig>,
}

impl SessionStartConfig {
    pub fn session_payload(&self, model: &Model) -> Result<Value, Error> {
        if !supports_model(model) {
            return Err(Error::InvalidModel);
        }
        self.audio.validate_modalities()?;
        let mut payload = json!({
            "model": model.model_id,
            "audio": self.audio.to_json()?,
            "output_modalities": self.audio.output_modalities,
        });
        if let Some(instructions) = &self.instructions {
            if instructions.len() > 64 * 1024 || instructions.contains('\0') {
                return Err(Error::InvalidInput);
            }
            payload["instructions"] = json!(instructions);
        }
        if let Some(delegation) = &self.delegation {
            payload["delegation"] = delegation.to_json()?;
        }
        if let Some(standby) = &self.standby {
            payload["standby"] = standby.to_json()?;
        }
        Ok(payload)
    }

    pub fn start_event(&self, model: &Model) -> Result<Value, Error> {
        let mut event = self.session_payload(model)?;
        event["type"] = json!("session.start");
        Ok(event)
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SessionUpdateConfig {
    pub instructions: Option<String>,
    pub audio: Option<LiveAudioConfig>,
    pub delegation: Option<DelegationConfig>,
    pub standby: Option<StandbyConfig>,
}

impl SessionUpdateConfig {
    pub fn update_event(&self) -> Result<Value, Error> {
        let mut session = json!({});
        if let Some(instructions) = &self.instructions {
            if instructions.len() > 64 * 1024 || instructions.contains('\0') {
                return Err(Error::InvalidInput);
            }
            session["instructions"] = json!(instructions);
        }
        if let Some(audio) = &self.audio {
            audio.validate_modalities()?;
            session["audio"] = audio.to_json()?;
            session["output_modalities"] = json!(audio.output_modalities);
        }
        if let Some(delegation) = &self.delegation {
            session["delegation"] = delegation.to_json()?;
        }
        if let Some(standby) = &self.standby {
            session["standby"] = standby.to_json()?;
        }
        if session
            .as_object()
            .is_none_or(serde_json::Map::is_empty)
        {
            return Err(Error::InvalidInput);
        }
        Ok(json!({
            "type": "session.update",
            "session": session,
        }))
    }
}

pub enum Command<'a> {
    Update(&'a SessionUpdateConfig),
    AppendInstructions(&'a str),
    AppendCommentary(&'a str),
    AppendPcm(&'a [u8]),
    CommitAudio,
    ClearAudio,
    CreateResponse,
    CancelResponse,
    SendText(&'a str),
}

impl Command<'_> {
    pub fn event(&self) -> Result<Value, Error> {
        Ok(match self {
            Self::Update(update) => update.update_event()?,
            Self::AppendInstructions(text) => {
                if text.trim().is_empty() || text.len() > 64 * 1024 || text.contains('\0') {
                    return Err(Error::InvalidInput);
                }
                json!({
                    "type": "session.instructions.append",
                    "instructions": text,
                })
            }
            Self::AppendCommentary(text) => {
                if text.trim().is_empty() || text.len() > 64 * 1024 || text.contains('\0') {
                    return Err(Error::InvalidInput);
                }
                json!({
                    "type": "session.commentary.append",
                    "commentary": text,
                })
            }
            Self::AppendPcm(pcm) => {
                if pcm.is_empty()
                    || pcm.len() > MAX_AUDIO_CHUNK_BYTES
                    || !pcm.len().is_multiple_of(2)
                {
                    return Err(Error::InvalidInput);
                }
                json!({
                    "type": "input_audio_buffer.append",
                    "audio": STANDARD.encode(pcm),
                })
            }
            Self::CommitAudio => json!({"type": "input_audio_buffer.commit"}),
            Self::ClearAudio => json!({"type": "input_audio_buffer.clear"}),
            Self::CreateResponse => json!({"type": "response.create"}),
            Self::CancelResponse => json!({"type": "response.cancel"}),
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
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    SessionStarted(Value),
    SessionUpdated(Value),
    AudioDelta {
        pcm: Vec<u8>,
        raw: Value,
    },
    AudioDone(Value),
    TranscriptDelta {
        text: String,
        raw: Value,
    },
    TranscriptDone {
        text: String,
        raw: Value,
    },
    TextDelta {
        text: String,
        raw: Value,
    },
    TextDone {
        text: String,
        raw: Value,
    },
    ResponseDone {
        status: String,
        usage: Option<Value>,
        response: Value,
    },
    ProviderError(Value),
    Other(Value),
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
    Ok(match kind {
        "session.started" => Event::SessionStarted(value),
        "session.updated" => Event::SessionUpdated(value),
        "response.output_audio.delta" | "audio.delta" => {
            let encoded = value
                .get("delta")
                .or_else(|| value.get("audio"))
                .and_then(Value::as_str)
                .ok_or(Error::InvalidResponse)?;
            let pcm = STANDARD
                .decode(encoded)
                .map_err(|_| Error::InvalidResponse)?;
            if pcm.is_empty() || pcm.len() > MAX_AUDIO_CHUNK_BYTES {
                return Err(Error::InvalidResponse);
            }
            Event::AudioDelta { pcm, raw: value }
        }
        "response.output_audio.done" | "audio.done" => Event::AudioDone(value),
        "response.output_audio_transcript.delta" => Event::TranscriptDelta {
            text: value
                .get("delta")
                .and_then(Value::as_str)
                .ok_or(Error::InvalidResponse)?
                .to_owned(),
            raw: value,
        },
        "response.output_audio_transcript.done" => Event::TranscriptDone {
            text: value
                .get("transcript")
                .and_then(Value::as_str)
                .ok_or(Error::InvalidResponse)?
                .to_owned(),
            raw: value,
        },
        "response.output_text.delta" => Event::TextDelta {
            text: value
                .get("delta")
                .and_then(Value::as_str)
                .ok_or(Error::InvalidResponse)?
                .to_owned(),
            raw: value,
        },
        "response.output_text.done" => Event::TextDone {
            text: value
                .get("text")
                .and_then(Value::as_str)
                .ok_or(Error::InvalidResponse)?
                .to_owned(),
            raw: value,
        },
        "response.done" => {
            let response = value
                .get("response")
                .filter(|v| v.is_object())
                .ok_or(Error::InvalidResponse)?;
            let status = response
                .get("status")
                .and_then(Value::as_str)
                .filter(|s| matches!(*s, "completed" | "cancelled" | "failed" | "incomplete"))
                .ok_or(Error::InvalidResponse)?
                .to_owned();
            Event::ResponseDone {
                status,
                usage: response.get("usage").filter(|v| !v.is_null()).cloned(),
                response: response.clone(),
            }
        }
        "error" => Event::ProviderError(value),
        _ => Event::Other(value),
    })
}

pub fn validate_sdp_offer(offer_sdp: &str) -> Result<(), Error> {
    if offer_sdp.trim().is_empty()
        || offer_sdp.len() > MAX_SDP_BYTES
        || offer_sdp.contains('\0')
        || !offer_sdp.contains("v=0")
    {
        return Err(Error::InvalidInput);
    }
    Ok(())
}

pub fn parse_sdp_answer(bytes: &[u8]) -> Result<String, Error> {
    if bytes.is_empty() || bytes.len() > MAX_SDP_BYTES {
        return Err(if bytes.len() > MAX_SDP_BYTES {
            Error::ResponseTooLarge
        } else {
            Error::InvalidResponse
        });
    }
    let text = std::str::from_utf8(bytes).map_err(|_| Error::InvalidResponse)?;
    let trimmed = text.trim();
    if trimmed.starts_with('{') {
        let value: Value = serde_json::from_str(trimmed).map_err(|_| Error::InvalidResponse)?;
        if value.get("error").is_some_and(|e| !e.is_null()) {
            return Err(Error::ProviderFailed);
        }
        let sdp = value
            .get("sdp")
            .and_then(Value::as_str)
            .ok_or(Error::InvalidResponse)?;
        if sdp.is_empty() || sdp.contains('\0') || !sdp.contains("v=0") {
            return Err(Error::InvalidResponse);
        }
        return Ok(sdp.to_owned());
    }
    if trimmed.contains('\0') || !trimmed.contains("v=0") {
        return Err(Error::InvalidResponse);
    }
    Ok(text.to_owned())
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
        pub session_started: Value,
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

    impl Connection {
        /// Connect to OpenAI Live Sessions (`wss://api.openai.com/v1/live/sessions`),
        /// send `session.start`, and wait for `session.started`.
        pub async fn connect(
            model: &Model,
            key: String,
            config: &SessionStartConfig,
        ) -> Result<Self, Error> {
            let start = config.start_event(model)?;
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
            Socket::handshake(socket, start).await
        }
    }

    impl<T: AsyncRead + AsyncWrite + Unpin> Socket<T> {
        pub(super) async fn handshake(
            mut socket: WebSocketStream<T>,
            start_event: Value,
        ) -> Result<Self, Error> {
            let encoded = serde_json::to_string(&start_event).map_err(|_| Error::InvalidInput)?;
            if encoded.len() > MAX_EVENT_BYTES {
                return Err(Error::RequestTooLarge);
            }
            socket
                .send(Message::Text(encoded.into()))
                .await
                .map_err(|_| Error::Transport)?;
            let started = tokio::time::timeout(std::time::Duration::from_secs(30), async {
                loop {
                    match socket.next().await {
                        Some(Ok(Message::Text(text))) => match parse_event(&text)? {
                            Event::SessionStarted(v) => return Ok(v),
                            Event::ProviderError(_) => return Err(Error::ProviderFailed),
                            _ => continue,
                        },
                        Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                        Some(Ok(Message::Close(_))) | None => return Err(Error::StreamInterrupted),
                        Some(Ok(_)) => return Err(Error::InvalidResponse),
                        Some(Err(_)) => return Err(Error::StreamInterrupted),
                    }
                }
            })
            .await
            .map_err(|_| Error::StreamInterrupted)??;
            Ok(Self {
                socket,
                session_started: started,
            })
        }

        pub fn split(self) -> (Sender<T>, Receiver<T>) {
            let (sink, stream) = self.socket.split();
            (Sender { sink }, Receiver { stream })
        }

        pub async fn send(&mut self, command: Command<'_>) -> Result<(), Error> {
            let value = command.event()?;
            let encoded = serde_json::to_string(&value).map_err(|_| Error::InvalidInput)?;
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
}

#[cfg(not(target_arch = "wasm32"))]
pub use native::{Connection, Receiver, Sender, Socket};

/// Browser WebRTC SDP exchange (`POST /v1/live/sessions`) using multipart `sdp` + `session`.
#[cfg(target_arch = "wasm32")]
pub async fn create_webrtc_session_browser(
    model: &Model,
    key: String,
    config: &SessionStartConfig,
    offer_sdp: &str,
) -> Result<String, Error> {
    let key = Zeroizing::new(key);
    validate_sdp_offer(offer_sdp)?;
    let session_json = serde_json::to_string(&config.session_payload(model)?)
        .map_err(|_| Error::InvalidInput)?;
    let endpoint = http_endpoint(model)?;
    crate::browser::post_webrtc_sdp_multipart(
        &key,
        endpoint.as_str(),
        offer_sdp,
        Some(&session_json),
        MAX_SDP_BYTES,
    )
    .await
    .and_then(|bytes| parse_sdp_answer(&bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chat_core::Catalog;

    fn live_model() -> Model {
        Catalog::from_toml(include_str!("../../../config/models.example.toml"))
            .unwrap()
            .models
            .remove("openai_live")
            .unwrap()
    }

    fn start_config() -> SessionStartConfig {
        SessionStartConfig {
            instructions: Some("Stay concise.".into()),
            audio: LiveAudioConfig::default(),
            delegation: Some(DelegationConfig {
                model: Some("gpt-6.2-sol".into()),
                instructions: Some("Handle complex reasoning.".into()),
                extra: None,
            }),
            standby: Some(StandbyConfig {
                wake_policy: WakePolicy::WakeWord,
                idle_timeout_s: Some(120),
            }),
        }
    }

    #[test]
    fn builds_session_start_commands_and_parses_events() {
        let model = live_model();
        assert!(supports_model(&model));
        assert_eq!(
            ws_endpoint(&model).unwrap().as_str(),
            "wss://api.openai.com/v1/live/sessions"
        );
        let mut regional = model.clone();
        regional.base_url = Some("https://eu.openai.example/v1".into());
        assert_eq!(
            ws_endpoint(&regional).unwrap().as_str(),
            "wss://eu.openai.example/v1/live/sessions"
        );
        assert_eq!(
            http_endpoint(&regional).unwrap().as_str(),
            "https://eu.openai.example/v1/live/sessions"
        );

        let start = start_config().start_event(&model).unwrap();
        assert_eq!(start["type"], "session.start");
        assert_eq!(start["model"], "gpt-live-1.1");
        assert_eq!(start["instructions"], "Stay concise.");
        assert_eq!(start["delegation"]["model"], "gpt-6.2-sol");
        assert_eq!(start["standby"]["wake_policy"], "wake_word");
        assert_eq!(start["standby"]["idle_timeout_s"], 120);

        let append_instr = Command::AppendInstructions("Speak Spanish")
            .event()
            .unwrap();
        assert_eq!(append_instr["type"], "session.instructions.append");
        assert_eq!(append_instr["instructions"], "Speak Spanish");

        let append_comm = Command::AppendCommentary("User smiled.")
            .event()
            .unwrap();
        assert_eq!(append_comm["type"], "session.commentary.append");
        assert_eq!(append_comm["commentary"], "User smiled.");

        let update = SessionUpdateConfig {
            instructions: Some("Updated".into()),
            ..Default::default()
        };
        let update_event = Command::Update(&update).event().unwrap();
        assert_eq!(update_event["type"], "session.update");
        assert_eq!(update_event["session"]["instructions"], "Updated");

        assert!(matches!(
            parse_event(r#"{"type":"session.started","session":{"id":"live_1"}}"#).unwrap(),
            Event::SessionStarted(_)
        ));
        assert!(matches!(
            parse_event(r#"{"type":"response.output_text.done","text":"done"}"#).unwrap(),
            Event::TextDone { text, .. } if text == "done"
        ));
        assert_eq!(
            parse_sdp_answer(b"v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\n").unwrap(),
            "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\n"
        );
        assert_eq!(
            parse_sdp_answer(br#"{"sdp":"v=0\r\n"}"#).unwrap(),
            "v=0\r\n"
        );
        assert!(validate_sdp_offer("invalid").is_err());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test]
    async fn live_handshake_waits_for_session_started_and_streams_commands() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::{
            WebSocketStream,
            tungstenite::{Message, protocol::Role},
        };
        let (client_io, server_io) = tokio::io::duplex(16 * 1024);
        let client_ws = WebSocketStream::from_raw_socket(client_io, Role::Client, None).await;
        let mut server_ws = WebSocketStream::from_raw_socket(server_io, Role::Server, None).await;
        let server_task = tokio::spawn(async move {
            let first = server_ws.next().await.unwrap().unwrap();
            let val: Value = serde_json::from_str(first.to_text().unwrap()).unwrap();
            assert_eq!(val["type"], "session.start");
            assert_eq!(val["model"], "gpt-live-1.1");
            server_ws
                .send(Message::Text(
                    r#"{"type":"session.started","session":{"id":"sess_1"}}"#.into(),
                ))
                .await
                .unwrap();
            for expected in [
                "input_audio_buffer.append",
                "session.instructions.append",
                "session.commentary.append",
                "session.update",
            ] {
                let msg = server_ws.next().await.unwrap().unwrap();
                let v: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
                assert_eq!(v["type"], expected);
            }
            server_ws
                .send(Message::Text(
                    r#"{"type":"response.output_audio.delta","delta":"AQIDBA=="}"#.into(),
                ))
                .await
                .unwrap();
            server_ws
                .send(Message::Text(
                    r#"{"type":"response.done","response":{"id":"r1","status":"completed"}}"#.into(),
                ))
                .await
                .unwrap();
        });
        let model = live_model();
        let start = start_config().start_event(&model).unwrap();
        let socket = Socket::handshake(client_ws, start).await.unwrap();
        assert_eq!(socket.session_started["session"]["id"], "sess_1");
        let (mut tx, mut rx) = socket.split();
        tx.send(Command::AppendPcm(&[1, 2, 3, 4])).await.unwrap();
        tx.send(Command::AppendInstructions("Be brief"))
            .await
            .unwrap();
        tx.send(Command::AppendCommentary("Scene change"))
            .await
            .unwrap();
        let upd = SessionUpdateConfig {
            standby: Some(StandbyConfig {
                wake_policy: WakePolicy::AlwaysOn,
                idle_timeout_s: Some(60),
            }),
            ..Default::default()
        };
        tx.send(Command::Update(&upd)).await.unwrap();
        assert!(matches!(
            rx.next_event().await.unwrap(),
            Event::AudioDelta { pcm, .. } if pcm == [1, 2, 3, 4]
        ));
        assert!(matches!(
            rx.next_event().await.unwrap(),
            Event::ResponseDone { status, .. } if status == "completed"
        ));
        server_task.await.unwrap();
    }
}
