//! OpenAI Realtime speech-to-speech over a native WebSocket.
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
use serde_json::{Value, json};

pub const MAX_AUDIO_CHUNK_BYTES: usize = 1024 * 1024;
pub const MAX_EVENT_BYTES: usize = 2 * 1024 * 1024;

pub fn supports_model(model: &Model) -> bool {
    model.provider == "openai"
        && model.protocol == "openai_realtime"
        && matches!(
            model.model_id.as_str(),
            "gpt-realtime-2.1" | "gpt-realtime-2.1-mini"
        )
        && model.capabilities.contains(&Capability::Live)
        && model.input.contains(&Modality::Audio)
        && model.output.contains(&Modality::Audio)
}

pub fn supports_live_model(model: &Model) -> bool {
    supports_model(model)
        || (model.provider == "openai"
            && model.protocol == "openai_live"
            && model.model_id == "gpt-live-1.1"
            && model.capabilities.contains(&Capability::Live)
            && model.input.contains(&Modality::Audio)
            && model.output.contains(&Modality::Audio))
}

pub fn supports_translation_model(model: &Model) -> bool {
    model.provider == "openai"
        && model.protocol == "openai_realtime_translation"
        && model.model_id == "gpt-realtime-translate"
        && model.capabilities.contains(&Capability::Translation)
        && model.input.contains(&Modality::Audio)
        && (model.output.contains(&Modality::Audio) || model.output.contains(&Modality::Text))
}

pub fn supports_transcription_model(model: &Model) -> bool {
    model.provider == "openai"
        && model.protocol == "openai_realtime_transcription"
        && matches!(
            model.model_id.as_str(),
            "gpt-live-transcribe" | "gpt-realtime-whisper"
        )
        && model.capabilities.contains(&Capability::Asr)
        && model.input.contains(&Modality::Audio)
        && model.output.contains(&Modality::Text)
}

pub fn supports_any_realtime(model: &Model) -> bool {
    supports_live_model(model)
        || supports_translation_model(model)
        || supports_transcription_model(model)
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
    pub fn update_event(&self) -> Result<Value, Error> {
        if self.instructions.len() > 64 * 1024
            || self.instructions.contains('\0')
            || self.voice.is_empty()
            || self.voice.len() > 64
            || !self
                .voice
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            || !(1..=4096).contains(&self.max_output_tokens)
        {
            return Err(Error::InvalidInput);
        }
        Ok(json!({"type":"session.update", "session":{
            "type":"realtime", "instructions":self.instructions, "output_modalities":["audio"],
            "max_output_tokens":self.max_output_tokens,
            "audio": {"input":{"format":{"type":"audio/pcm","rate":24000},"turn_detection":null},
                      "output":{"format":{"type":"audio/pcm","rate":24000},"voice":self.voice}}
        }}))
    }
}
#[derive(Clone, Debug)]
pub struct TranscriptionSession {
    pub model_id: String,
    pub language: Option<String>,
    pub prompt: Option<String>,
}
impl TranscriptionSession {
    pub fn update_event(&self) -> Result<Value, Error> {
        if self.model_id.trim().is_empty()
            || self.model_id.len() > 128
            || self.model_id.chars().any(char::is_control)
            || self
                .language
                .as_ref()
                .is_some_and(|l| l.len() > 32 || l.chars().any(char::is_control))
            || self
                .prompt
                .as_ref()
                .is_some_and(|p| p.len() > 16 * 1024 || p.contains('\0'))
        {
            return Err(Error::InvalidInput);
        }
        let mut transcription = json!({"model": self.model_id});
        if let Some(language) = self.language.as_deref().filter(|s| !s.trim().is_empty()) {
            transcription["language"] = json!(language.trim());
        }
        if let Some(prompt) = self.prompt.as_deref().filter(|s| !s.trim().is_empty()) {
            transcription["prompt"] = json!(prompt.trim());
        }
        Ok(json!({
            "type": "session.update",
            "session": {
                "type": "transcription",
                "audio": {
                    "input": {
                        "format": { "type": "audio/pcm", "rate": 24000 },
                        "transcription": transcription,
                        "turn_detection": null
                    }
                }
            }
        }))
    }
}

/// Explicit Realtime commands; a single sender can be used concurrently with
/// a separate receiver after splitting the WebSocket.
pub enum Command<'a> {
    Configure(&'a AudioSession),
    ConfigureTranscription(&'a TranscriptionSession),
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
            Self::ConfigureTranscription(config) => config.update_event()?,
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
    use zeroize::Zeroizing;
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
        /// Connects only to the OpenAI Realtime endpoint. No session or request
        /// budget is enforced; authorization is sent in a sensitive header.
        pub async fn connect(model: &Model, key: String) -> Result<Self, Error> {
            if !supports_any_realtime(model) {
                return Err(Error::InvalidModel);
            }
            let key = Zeroizing::new(key);
            let mut auth = reqwest::header::HeaderValue::from_str(&format!("Bearer {}", *key))
                .map_err(|_| Error::InvalidKey)?;
            if key.trim().is_empty() {
                return Err(Error::InvalidKey);
            }
            auth.set_sensitive(true);
            let mut url = url::Url::parse("wss://api.openai.com/v1/realtime")
                .map_err(|_| Error::InvalidEndpoint)?;
            url.query_pairs_mut().append_pair("model", &model.model_id);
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
        /// Split the socket so microphone upload and playback reception can run
        /// concurrently. Explicitly close the sender and release both halves
        /// when the session is no longer needed.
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
        pub async fn configure(&mut self, config: &AudioSession) -> Result<(), Error> {
            self.send(config.update_event()?).await
        }
        pub async fn configure_transcription(
            &mut self,
            config: &TranscriptionSession,
        ) -> Result<(), Error> {
            self.send(config.update_event()?).await
        }
        pub async fn append_pcm(&mut self, pcm: &[u8]) -> Result<(), Error> {
            if pcm.is_empty() || pcm.len() > MAX_AUDIO_CHUNK_BYTES || !pcm.len().is_multiple_of(2) {
                return Err(Error::InvalidInput);
            }
            self.send(json!({"type":"input_audio_buffer.append","audio":STANDARD.encode(pcm)}))
                .await
        }
        pub async fn commit_audio(&mut self) -> Result<(), Error> {
            self.send(json!({"type":"input_audio_buffer.commit"})).await
        }
        pub async fn clear_audio(&mut self) -> Result<(), Error> {
            self.send(json!({"type":"input_audio_buffer.clear"})).await
        }
        pub async fn create_response(&mut self) -> Result<(), Error> {
            self.send(json!({"type":"response.create"})).await
        }
        pub async fn cancel_response(&mut self) -> Result<(), Error> {
            self.send(json!({"type":"response.cancel"})).await
        }
        /// Truncate an interrupted assistant item after the audio actually heard
        /// by the user. Local playback must be stopped/discarded separately.
        pub async fn truncate_audio(&mut self, item_id: &str, played_ms: u64) -> Result<(), Error> {
            if item_id.is_empty() || item_id.len() > 512 || item_id.chars().any(char::is_control) {
                return Err(Error::InvalidInput);
            }
            self.send(json!({"type":"conversation.item.truncate","item_id":item_id,"content_index":0,"audio_end_ms":played_ms})).await
        }
        /// Receives one event. Consumers should apply their own idle/deadline
        /// timeouts; a disconnect means response completion is unknown.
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
        let catalog =
            chat_core::Catalog::from_toml(include_str!("../../../config/models.example.toml"))
                .unwrap();
        assert!(supports_model(&catalog.models["openai_realtime"]));
        assert!(supports_model(&catalog.models["openai_realtime_mini"]));
        assert!(!supports_model(&catalog.models["openai_live"]));
        assert!(supports_live_model(&catalog.models["openai_live"]));
        assert!(supports_translation_model(&catalog.models["openai_translate"]));
        assert!(supports_transcription_model(&catalog.models["openai_live_transcribe"]));
        assert!(supports_transcription_model(&catalog.models["openai_whisper"]));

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
