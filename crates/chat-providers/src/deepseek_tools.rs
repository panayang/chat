//! Standalone DeepSeek HTTP tools. The caller must enforce budgets and consent.
//! Audio playback and media capture are separate and not implemented.
use crate::{Error, parse_endpoint};
use chat_core::{Capability, Model, ModelKind};
use futures_util::{SinkExt, Stream, StreamExt};
use reqwest::{
    Client, Url,
    header::{AUTHORIZATION, HeaderValue},
    multipart::{Form, Part},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{net::IpAddr, time::Duration};
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};
use zeroize::Zeroizing;

const MIB: usize = 1024 * 1024;
const MAX_JSON: usize = 16 * MIB;
const MAX_AUDIO: usize = 100 * MIB;

#[derive(Debug, Serialize)]
pub struct SearchRequest<'a> {
    pub query: &'a str,
    pub count: u8,
    pub need_content: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ori_question: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub localization: Option<IpAddr>,
}
#[derive(Debug, Deserialize)]
pub struct SearchResult {
    pub rerank_score: f64,
    pub title: String,
    pub url: String,
    pub snippet: String,
    pub summary: String,
    pub content: String,
    pub site_name: Option<String>,
    pub site_icon: Option<String>,
    pub date: Option<String>,
    pub authority: i8,
}
#[derive(Debug, Deserialize)]
pub struct SearchResponse {
    pub results: Vec<SearchResult>,
}
#[derive(Debug, Deserialize)]
pub struct FetchResponse {
    pub title: String,
    pub content: String,
}
pub use crate::ocr::{Page as OcrPage, ResultPages as OcrResponse, Usage as OcrUsage};
#[derive(Debug, Deserialize)]
pub struct Transcription {
    pub request_id: String,
    pub text: String,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, Copy)]
pub enum OcrPurpose {
    Text,
    RichLayout,
}
impl OcrPurpose {
    fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text_recognition",
            Self::RichLayout => "rich_layout_recognition",
        }
    }
}
#[derive(Debug, Clone, Copy)]
pub enum Voice {
    Stella,
    Tide,
}
#[derive(Debug, Clone, Copy)]
pub enum AudioFormat {
    Wav,
    Pcm,
}
/// HTTP TTS has no documented final success event; clean EOF alone cannot prove
/// complete synthesis. Treat audio as provisional until independently validated.
pub struct Speech {
    pub bytes: Vec<u8>,
    pub format: AudioFormat,
}

pub struct DeepSeekTools {
    client: Client,
    base: Url,
    key: Zeroizing<String>,
}
impl DeepSeekTools {
    /// `base` must be a trusted HTTPS origin. It must not be user-controlled in
    /// a shared server: the bearer key would be sent to that origin.
    pub fn new(base: &str, key: String) -> Result<Self, Error> {
        let base = parse_endpoint(base, false)?;
        if base.path() != "/" {
            return Err(Error::InvalidEndpoint);
        }
        let key = Zeroizing::new(key);
        if key.trim().is_empty() || HeaderValue::from_str(&format!("Bearer {}", *key)).is_err() {
            return Err(Error::InvalidKey);
        }
        let client = Client::builder()
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(210))
            .build()
            .map_err(|_| Error::Transport)?;
        Ok(Self { client, base, key })
    }

    fn endpoint(
        &self,
        model: &Model,
        capability: Capability,
        protocol: &str,
    ) -> Result<Url, Error> {
        let modalities_ok = match capability {
            Capability::Search => {
                model.input.contains(&chat_core::Modality::Text)
                    && model.output.contains(&chat_core::Modality::Text)
            }
            Capability::Ocr => {
                (model.input.contains(&chat_core::Modality::Image)
                    || model.input.contains(&chat_core::Modality::Document))
                    && model.output.contains(&chat_core::Modality::Text)
            }
            Capability::Tts => {
                model.input.contains(&chat_core::Modality::Text)
                    && model.output.contains(&chat_core::Modality::Audio)
            }
            Capability::Asr => {
                model.input.contains(&chat_core::Modality::Audio)
                    && model.output.contains(&chat_core::Modality::Text)
            }
            _ => false,
        };
        if model.kind != ModelKind::Tool
            || model.protocol != protocol
            || !model.capabilities.contains(&capability)
            || !modalities_ok
        {
            return Err(Error::InvalidModel);
        }
        let path = model.endpoint.as_deref().ok_or(Error::InvalidEndpoint)?;
        if !crate::valid_endpoint_path(path) {
            return Err(Error::InvalidEndpoint);
        }
        if let Some(base_url) = model.base_url.as_deref() {
            return crate::resolve_endpoint_url(
                Some(base_url),
                "https://api.deepseek.com",
                "/v1",
                path,
            );
        }
        let mut endpoint = self.base.clone();
        endpoint.set_path(path);
        Ok(endpoint)
    }

    fn post(&self, endpoint: Url) -> Result<reqwest::RequestBuilder, Error> {
        let mut auth = HeaderValue::from_str(&format!("Bearer {}", *self.key))
            .map_err(|_| Error::InvalidKey)?;
        auth.set_sensitive(true);
        Ok(self.client.post(endpoint).header(AUTHORIZATION, auth))
    }

    async fn read(response: reqwest::Response, limit: usize) -> Result<Vec<u8>, Error> {
        if !response.status().is_success() {
            return Err(Error::Http(response.status().as_u16()));
        }
        if response.content_length().is_some_and(|n| n > limit as u64) {
            return Err(Error::ResponseTooLarge);
        }
        let mut output = Vec::new();
        let mut stream = response.bytes_stream();
        while let Some(part) = stream.next().await {
            let part = part.map_err(|_| Error::Transport)?;
            if output.len().saturating_add(part.len()) > limit {
                return Err(Error::ResponseTooLarge);
            }
            output.extend_from_slice(&part);
        }
        Ok(output)
    }

    pub async fn search(
        &self,
        model: &Model,
        request: &SearchRequest<'_>,
    ) -> Result<SearchResponse, Error> {
        if request.query.trim().is_empty()
            || request.query.chars().count() > 128
            || !(1..=50).contains(&request.count)
            || request
                .ori_question
                .is_some_and(|q| q.is_empty() || q.chars().count() > 128)
        {
            return Err(Error::InvalidInput);
        }
        let endpoint = self.endpoint(model, Capability::Search, "deepseek_search")?;
        let response = self
            .post(endpoint)?
            .json(request)
            .send()
            .await
            .map_err(|_| Error::Transport)?;
        let bytes = Self::read(response, MAX_JSON).await?;
        let value = crate::search::parse_json_no_error(&bytes)?;
        let mut parsed: SearchResponse =
            serde_json::from_value(value).map_err(|_| Error::InvalidResponse)?;
        if parsed.results.len() > usize::from(request.count) {
            return Err(Error::InvalidResponse);
        }
        for item in &mut parsed.results {
            item.title = crate::search::bounded(&item.title, 300);
            item.url = crate::search::result_url(&item.url);
            item.snippet = crate::search::bounded(&item.snippet, 1500);
            item.summary = crate::search::bounded(&item.summary, 4000);
            item.content = crate::search::bounded(&item.content, 32000);
            item.site_name = item
                .site_name
                .as_deref()
                .map(|s| crate::search::bounded(s, 200));
            item.site_icon = item
                .site_icon
                .as_deref()
                .map(crate::search::result_url);
            item.date = item
                .date
                .as_deref()
                .map(|s| crate::search::bounded(s, 128));
        }
        Ok(parsed)
    }

    /// Fetch is a distinct, billable DeepSeek endpoint; URL contents are untrusted.
    pub async fn fetch(&self, search_model: &Model, url: &str) -> Result<FetchResponse, Error> {
        if !crate::search::valid_url(url) {
            return Err(Error::InvalidInput);
        }
        // Validate the configured search entry, then use the provider's separate fetch path.
        self.endpoint(search_model, Capability::Search, "deepseek_search")?;
        let endpoint = if let Some(base_url) = search_model.base_url.as_deref() {
            crate::resolve_endpoint_url(
                Some(base_url),
                "https://api.deepseek.com",
                "/v1",
                "/v1/tools/fetch",
            )?
        } else {
            let mut endpoint = self.base.clone();
            endpoint.set_path("/v1/tools/fetch");
            endpoint
        };
        let response = self
            .post(endpoint)?
            .json(&json!({"url": url}))
            .send()
            .await
            .map_err(|_| Error::Transport)?;
        let bytes = Self::read(response, MAX_JSON).await?;
        let (title, content) = crate::search::parse_page(&bytes)?;
        Ok(FetchResponse { title, content })
    }

    pub async fn ocr(
        &self,
        model: &Model,
        filename: &str,
        bytes: Vec<u8>,
        purpose: OcrPurpose,
    ) -> Result<OcrResponse, Error> {
        validate_file(filename, &bytes, 100 * MIB)?;
        let endpoint = self.endpoint(model, Capability::Ocr, "deepseek_ocr")?;
        let form = Form::new()
            .text("purpose", purpose.as_str())
            .part("file", Part::bytes(bytes).file_name("document"));
        let response = self
            .post(endpoint)?
            .timeout(Duration::from_secs(180))
            .multipart(form)
            .send()
            .await
            .map_err(|_| Error::Transport)?;
        let bytes = Zeroizing::new(Self::read(response, MAX_JSON).await?);
        crate::ocr::parse(&bytes, purpose.as_str())
    }

    pub async fn transcribe(
        &self,
        model: &Model,
        filename: &str,
        bytes: Vec<u8>,
    ) -> Result<Transcription, Error> {
        validate_file(filename, &bytes, 8 * MIB)?;
        let kind = crate::audio::validate_asr(&bytes)?;
        let endpoint = self.endpoint(model, Capability::Asr, "deepseek_asr")?;
        // The original local filename can contain private information. The API
        // only needs an extension identifying the validated media format.
        let safe_name = match kind {
            crate::audio::Kind::Wav => "audio.wav",
            crate::audio::Kind::OggOpus => "audio.ogg",
        };
        let form = Form::new().part("file", Part::bytes(bytes).file_name(safe_name));
        let response = self
            .post(endpoint)?
            .timeout(Duration::from_secs(720))
            .multipart(form)
            .send()
            .await
            .map_err(|_| Error::Transport)?;
        let bytes = Zeroizing::new(Self::read(response, MAX_JSON).await?);
        let transcript = crate::audio::parse_transcript(&bytes)?;
        let raw: Value = serde_json::from_slice(&bytes).map_err(|_| Error::InvalidResponse)?;
        let request_id = raw
            .get("request_id")
            .and_then(Value::as_str)
            .ok_or(Error::InvalidResponse)?
            .to_owned();
        Ok(Transcription {
            request_id,
            text: transcript.text,
            duration_ms: transcript.duration_ms,
        })
    }

    pub async fn synthesize(
        &self,
        model: &Model,
        text: &str,
        voice: Voice,
        format: AudioFormat,
        filter_markdown: bool,
    ) -> Result<Speech, Error> {
        if text.trim().is_empty() || crate::deepseek_tts_character_estimate(text) > 10_000 {
            return Err(Error::InvalidInput);
        }
        let endpoint = self.endpoint(model, Capability::Tts, "deepseek_tts")?;
        let body = json!({"text": text, "voice_id": match voice { Voice::Stella => "stella", Voice::Tide => "tide" }, "format": match format { AudioFormat::Wav => "wav", AudioFormat::Pcm => "pcm" }, "filter_markdown": filter_markdown});
        if serde_json::to_vec(&body)
            .map_err(|_| Error::InvalidInput)?
            .len()
            > 64 * 1024
        {
            return Err(Error::RequestTooLarge);
        }
        let response = self
            .post(endpoint)?
            .timeout(Duration::from_secs(31 * 60))
            .json(&body)
            .send()
            .await
            .map_err(|_| Error::Transport)?;
        if !response.status().is_success() {
            return Err(Error::Http(response.status().as_u16()));
        }
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if content_type
            .to_ascii_lowercase()
            .starts_with("application/json")
        {
            return Err(Error::ProviderFailed);
        }
        let bytes = Self::read(response, MAX_AUDIO).await?;
        if bytes.is_empty() {
            return Err(Error::InvalidResponse);
        }
        Ok(Speech { bytes, format })
    }

    /// Stream text chunks to DeepSeek and deliver raw 24 kHz mono 16-bit PCM
    /// frames as they arrive. Frames are provisional until this returns `Ok`:
    /// a disconnect, timeout, malformed finish event, or provider error fails
    /// the entire synthesis. The caller must enforce consent and budgets.
    pub async fn synthesize_websocket<S, F>(
        &self,
        model: &Model,
        chunks: S,
        voice: Voice,
        filter_markdown: bool,
        on_audio: F,
    ) -> Result<(), Error>
    where
        S: Stream<Item = String> + Unpin,
        F: FnMut(&[u8]) -> Result<(), Error>,
    {
        let mut endpoint = self.endpoint(model, Capability::Tts, "deepseek_tts")?;
        endpoint
            .set_scheme("wss")
            .map_err(|_| Error::InvalidEndpoint)?;
        endpoint
            .query_pairs_mut()
            .append_pair(
                "voice_id",
                match voice {
                    Voice::Stella => "stella",
                    Voice::Tide => "tide",
                },
            )
            .append_pair("format", "pcm")
            .append_pair(
                "filter_markdown",
                if filter_markdown { "true" } else { "false" },
            );
        let mut request = endpoint
            .as_str()
            .into_client_request()
            .map_err(|_| Error::InvalidEndpoint)?;
        let mut auth = HeaderValue::from_str(&format!("Bearer {}", *self.key))
            .map_err(|_| Error::InvalidKey)?;
        auth.set_sensitive(true);
        request.headers_mut().insert(AUTHORIZATION, auth);
        tokio::time::timeout(Duration::from_secs(31 * 60), async {
            let (socket, _) = tokio_tungstenite::connect_async(request)
                .await
                .map_err(|_| Error::Transport)?;
            run_tts_socket(socket, chunks, on_audio).await
        })
        .await
        .map_err(|_| Error::StreamInterrupted)?
    }
}

async fn run_tts_socket<T, S, F>(
    socket: tokio_tungstenite::WebSocketStream<T>,
    mut chunks: S,
    mut on_audio: F,
) -> Result<(), Error>
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    S: Stream<Item = String> + Unpin,
    F: FnMut(&[u8]) -> Result<(), Error>,
{
    let (mut sender, mut receiver) = socket.split();
    let mut finished_text = false;
    let mut has_text = false;
    let mut input_bytes = 0usize;
    let mut input_chars = 0usize;
    let mut audio_bytes = 0usize;
    loop {
        tokio::select! {
            chunk = chunks.next(), if !finished_text => {
                match chunk {
                    Some(chunk) => {
                        input_bytes = input_bytes.checked_add(chunk.len()).ok_or(Error::RequestTooLarge)?;
                        input_chars = input_chars.checked_add(crate::deepseek_tts_character_estimate(&chunk)).ok_or(Error::RequestTooLarge)?;
                        if input_bytes > 64 * 1024 || input_chars > 10_000 { return Err(Error::RequestTooLarge); }
                        has_text |= !chunk.trim().is_empty();
                        if !chunk.is_empty() {
                            sender.send(Message::Text(json!({"event": "text", "text": chunk}).to_string().into())).await.map_err(|_| Error::Transport)?;
                        }
                    }
                    None => {
                        if !has_text { return Err(Error::InvalidInput); }
                        sender.send(Message::Text(json!({"event": "finish_text"}).to_string().into())).await.map_err(|_| Error::Transport)?;
                        finished_text = true;
                    }
                }
            }
            message = receiver.next() => {
                match message {
                    Some(Ok(Message::Binary(bytes))) => {
                        audio_bytes = audio_bytes.checked_add(bytes.len()).ok_or(Error::ResponseTooLarge)?;
                        if audio_bytes > MAX_AUDIO { return Err(Error::ResponseTooLarge); }
                        on_audio(&bytes)?;
                    }
                    Some(Ok(Message::Text(text))) => {
                        let event: Value = serde_json::from_str(&text).map_err(|_| Error::InvalidResponse)?;
                        if event.get("event").and_then(Value::as_str) != Some("finish") { return Err(Error::InvalidResponse); }
                        if event.get("code").and_then(Value::as_str) != Some("success") { return Err(Error::ProviderFailed); }
                        if !finished_text || audio_bytes == 0 || !audio_bytes.is_multiple_of(2) { return Err(Error::InvalidResponse); }
                        return Ok(());
                    }
                    Some(Ok(Message::Ping(_))) => sender.flush().await.map_err(|_| Error::Transport)?,
                    Some(Ok(Message::Pong(_))) => {},
                    Some(Ok(Message::Close(_))) | None => return Err(Error::StreamInterrupted),
                    Some(Ok(_)) => return Err(Error::InvalidResponse),
                    Some(Err(_)) => return Err(Error::StreamInterrupted),
                }
            }
        }
    }
}

fn validate_file(filename: &str, bytes: &[u8], limit: usize) -> Result<(), Error> {
    if filename.trim().is_empty()
        || filename.len() > 255
        || filename
            .chars()
            .any(|c| c.is_control() || c == '/' || c == '\\')
        || bytes.is_empty()
    {
        return Err(Error::InvalidInput);
    }
    if bytes.len() > limit {
        return Err(Error::RequestTooLarge);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn websocket_tts_requires_successful_finish_and_delivers_frames() {
        use tokio_tungstenite::{WebSocketStream, tungstenite::protocol::Role};
        for (finish, expected) in [
            (Some(r#"{"event":"finish","code":"success"}"#), Ok(())),
            (
                Some(r#"{"event":"finish","code":"content_filter"}"#),
                Err(Error::ProviderFailed),
            ),
            (None, Err(Error::StreamInterrupted)),
        ] {
            let (client_io, server_io) = tokio::io::duplex(16 * 1024);
            let client = WebSocketStream::from_raw_socket(client_io, Role::Client, None).await;
            let mut server = WebSocketStream::from_raw_socket(server_io, Role::Server, None).await;
            let server_task = tokio::spawn(async move {
                let mut texts = Vec::new();
                loop {
                    let Message::Text(message) = server.next().await.unwrap().unwrap() else {
                        panic!("expected text")
                    };
                    let value: Value = serde_json::from_str(&message).unwrap();
                    if value["event"] == "finish_text" {
                        break;
                    }
                    texts.push(value["text"].as_str().unwrap().to_owned());
                }
                assert_eq!(texts, ["Hello ", "world"]);
                server
                    .send(Message::Binary(vec![1, 2, 3, 4].into()))
                    .await
                    .unwrap();
                if let Some(finish) = finish {
                    server.send(Message::Text(finish.into())).await.unwrap();
                } else {
                    server.close(None).await.unwrap();
                }
            });
            let mut audio = Vec::new();
            let chunks = futures_util::stream::iter(vec!["Hello ".to_owned(), "world".to_owned()]);
            let result = run_tts_socket(client, chunks, |bytes| {
                audio.extend_from_slice(bytes);
                Ok(())
            })
            .await;
            assert_eq!(result, expected);
            assert_eq!(audio, [1, 2, 3, 4]);
            server_task.await.unwrap();
        }
    }

    #[tokio::test]
    async fn websocket_tts_rejects_empty_and_oversized_input() {
        use tokio_tungstenite::{WebSocketStream, tungstenite::protocol::Role};
        for (text, expected) in [
            ("  ".to_owned(), Error::InvalidInput),
            ("a".repeat(10_001), Error::RequestTooLarge),
            ("字".repeat(5_001), Error::RequestTooLarge),
        ] {
            let (client_io, _server_io) = tokio::io::duplex(16 * 1024);
            let client = WebSocketStream::from_raw_socket(client_io, Role::Client, None).await;
            let chunks = futures_util::stream::iter(vec![text]);
            assert_eq!(
                run_tts_socket(client, chunks, |_| Ok(())).await,
                Err(expected)
            );
        }
    }
    use chat_core::Catalog;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn catalog() -> Catalog {
        Catalog::from_toml(include_str!("../../../config/models.example.toml")).unwrap()
    }

    async fn mock(
        response: &'static [u8],
        content_type: &'static str,
    ) -> (DeepSeekTools, tokio::task::JoinHandle<Vec<u8>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let (start, length) = loop {
                let mut chunk = [0; 4096];
                let n = socket.read(&mut chunk).await.unwrap();
                assert!(n > 0);
                request.extend_from_slice(&chunk[..n]);
                if let Some(i) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&request[..i]).to_lowercase();
                    assert!(headers.contains("authorization: bearer test-secret"));
                    let length = headers
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length: "))
                        .unwrap()
                        .parse::<usize>()
                        .unwrap();
                    break (i + 4, length);
                }
            };
            while request.len() - start < length {
                let mut chunk = [0; 4096];
                let n = socket.read(&mut chunk).await.unwrap();
                assert!(n > 0);
                request.extend_from_slice(&chunk[..n]);
            }
            socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", response.len()).as_bytes()).await.unwrap();
            socket.write_all(response).await.unwrap();
            request
        });
        let client = DeepSeekTools {
            client: Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap(),
            base: parse_endpoint(&format!("http://{address}/"), true).unwrap(),
            key: Zeroizing::new("test-secret".into()),
        };
        (client, handle)
    }

    #[tokio::test]
    async fn search_and_fetch_use_separate_endpoints() {
        let catalog = catalog();
        let model = catalog.resolve("search").unwrap();
        let (client, task) = mock(br#"{"results":[]}"#, "application/json").await;
        let result = client
            .search(
                model,
                &SearchRequest {
                    query: "搜索",
                    count: 50,
                    need_content: true,
                    ori_question: Some("原始问题"),
                    localization: Some("2001:db8::1".parse().unwrap()),
                },
            )
            .await
            .unwrap();
        assert!(result.results.is_empty());
        let request = task.await.unwrap();
        let text = String::from_utf8(request).unwrap();
        assert!(text.starts_with("POST /v1/tools/search "));
        assert!(text.contains("\"need_content\":true"));
        assert!(text.contains("\"count\":50"));
        assert!(text.contains("\"ori_question\":\"原始问题\""));
        assert!(text.contains("\"localization\":\"2001:db8::1\""));
        let (client, task) = mock(br##"{"title":"A","content":"# A"}"##, "application/json").await;
        assert_eq!(
            client
                .fetch(model, "https://example.com/")
                .await
                .unwrap()
                .content,
            "# A"
        );
        assert!(
            String::from_utf8(task.await.unwrap())
                .unwrap()
                .starts_with("POST /v1/tools/fetch ")
        );
        assert!(
            client
                .fetch(model, "https://name:password@example.com")
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn ocr_checks_result_and_http_200_errors() {
        let catalog = catalog();
        let model = catalog.resolve("ocr").unwrap();
        let (client, task) = mock(b"\n\n{\"id\":\"ocr-1\",\"object\":\"ocr.result\",\"created\":1,\"purpose\":\"text_recognition\",\"page_count\":1,\"pages\":[{\"index\":0,\"text\":\"partial\",\"finish_reason\":\"length\"}],\"usage\":{\"input_tokens\":1,\"output_tokens\":2,\"total_tokens\":3}}", "application/json").await;
        let output = client
            .ocr(model, "test.pdf", b"pdf".to_vec(), OcrPurpose::Text)
            .await
            .unwrap();
        assert_eq!(output.pages[0].finish_reason, "length");
        let request = String::from_utf8_lossy(&task.await.unwrap()).to_string();
        assert!(request.starts_with("POST /v1/tools/ocr "));
        assert!(request.contains("name=\"purpose\""));
        assert!(request.contains("text_recognition"));
        assert!(request.contains("filename=\"document\""));
        assert!(!request.contains("test.pdf"));
        let (client, task) = mock(br#"{"error":{"message":"failed"}}"#, "application/json").await;
        assert_eq!(
            client
                .ocr(model, "a.pdf", vec![1], OcrPurpose::Text)
                .await
                .err(),
            Some(Error::ProviderFailed)
        );
        task.await.unwrap();
    }

    #[tokio::test]
    async fn asr_rejects_invalid_audio_before_network() {
        let client = DeepSeekTools::new("https://api.deepseek.com", "test-key".into()).unwrap();
        let catalog = catalog();
        assert_eq!(
            client
                .transcribe(
                    catalog.models.get("deepseek_asr").unwrap(),
                    "voice.wav",
                    b"not audio".to_vec()
                )
                .await
                .err(),
            Some(Error::InvalidInput)
        );
    }

    #[tokio::test]
    async fn asr_and_tts_send_expected_payloads() {
        let catalog = catalog();
        // One 16-bit mono sample at 8 kHz, with a complete PCM WAV header.
        let wav = [
            &b"RIFF"[..],
            &38u32.to_le_bytes(),
            &b"WAVEfmt "[..],
            &16u32.to_le_bytes(),
            &1u16.to_le_bytes(),
            &1u16.to_le_bytes(),
            &8000u32.to_le_bytes(),
            &16000u32.to_le_bytes(),
            &2u16.to_le_bytes(),
            &16u16.to_le_bytes(),
            &b"data"[..],
            &2u32.to_le_bytes(),
            &[0u8, 0],
        ]
        .concat();
        let (client, task) = mock(
            br#"{"request_id":"r","text":"hello","duration_ms":3200}"#,
            "application/json",
        )
        .await;
        let output = client
            .transcribe(
                catalog.models.get("deepseek_asr").unwrap(),
                "private-voice.wav",
                wav.clone(),
            )
            .await
            .unwrap();
        assert_eq!(output.duration_ms, 3200);
        let request = task.await.unwrap();
        let request = String::from_utf8_lossy(&request);
        assert!(request.contains("filename=\"audio.wav\""));
        assert!(!request.contains("private-voice.wav"));
        for body in [
            br#"{"request_id":"","text":"hello","duration_ms":3200}"#.as_slice(),
            br#"{"request_id":"r","text":"hello","duration_ms":120001}"#.as_slice(),
        ] {
            let (client, task) = mock(body, "application/json").await;
            assert_eq!(
                client
                    .transcribe(
                        catalog.models.get("deepseek_asr").unwrap(),
                        "voice.wav",
                        wav.clone()
                    )
                    .await
                    .err(),
                Some(Error::InvalidResponse)
            );
            task.await.unwrap();
        }
        let (client, task) = mock(b"\x01\x02\x03\x04", "audio/pcm").await;
        let speech = client
            .synthesize(
                catalog.resolve("read_aloud").unwrap(),
                "hello",
                Voice::Tide,
                AudioFormat::Pcm,
                true,
            )
            .await
            .unwrap();
        assert_eq!(speech.bytes, [1, 2, 3, 4]);
        let request = String::from_utf8(task.await.unwrap()).unwrap();
        assert!(request.starts_with("POST /v1/tools/tts "));
        assert!(request.contains("\"voice_id\":\"tide\""));
        assert!(request.contains("\"format\":\"pcm\""));
    }

    #[test]
    fn rejects_bad_files_and_untrusted_base() {
        assert_eq!(
            validate_file("../secret", b"x", 100),
            Err(Error::InvalidInput)
        );
        assert_eq!(
            validate_file("a.wav", &[0; 9], 8),
            Err(Error::RequestTooLarge)
        );
        assert!(DeepSeekTools::new("https://example.com/path", "key".into()).is_err());
        assert!(DeepSeekTools::new("http://example.com/", "key".into()).is_err());
    }
}
