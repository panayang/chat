//! OpenAI recorded-audio transcription, using a fixed official endpoint.
//! Callers must acquire consent and reserve a budget before invoking: an
//! interrupted or rejected response can still be billable. Content and output
//! are untrusted; no local storage or cost accounting is performed here.
//! <https://developers.openai.com/api/docs/guides/speech-to-text>
use crate::Error;
use chat_core::{Capability, Modality, Model};
use serde::Deserialize;
use zeroize::Zeroizing;

pub const MAX_FILE_BYTES: usize = 25_000_000;
pub const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

/// The selected format determines the uploaded MIME and generic filename.
/// The provider checks container and codec validity; bytes are not decoded here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioFormat {
    Flac,
    Mp3,
    Mp4,
    Mpeg,
    Mpga,
    M4a,
    Ogg,
    Wav,
    Webm,
}
impl AudioFormat {
    pub fn file_metadata(self) -> (&'static str, &'static str) {
        match self {
            Self::Flac => ("audio.flac", "audio/flac"),
            Self::Mp3 => ("audio.mp3", "audio/mpeg"),
            Self::Mp4 => ("audio.mp4", "audio/mp4"),
            Self::Mpeg => ("audio.mpeg", "audio/mpeg"),
            Self::Mpga => ("audio.mpga", "audio/mpeg"),
            Self::M4a => ("audio.m4a", "audio/mp4"),
            Self::Ogg => ("audio.ogg", "audio/ogg"),
            Self::Wav => ("audio.wav", "audio/wav"),
            Self::Webm => ("audio.webm", "audio/webm"),
        }
    }

    #[allow(dead_code)]
    pub(crate) fn from_mime(mime: &str) -> Option<Self> {
        match mime {
            "audio/flac" => Some(Self::Flac),
            "audio/mpeg" | "audio/mp3" => Some(Self::Mp3),
            "audio/mp4" => Some(Self::Mp4),
            "audio/ogg" => Some(Self::Ogg),
            "audio/wav" => Some(Self::Wav),
            "audio/webm" => Some(Self::Webm),
            _ => None,
        }
    }
}
#[derive(Clone, Debug, Default)]
pub struct Options {
    pub prompt: Option<String>,
    pub keywords: Vec<String>,
    pub languages: Vec<String>,
    pub temperature: Option<f32>,
}
impl Options {
    pub fn validate(&self) -> Result<(), Error> {
        if self
            .prompt
            .as_ref()
            .is_some_and(|p| p.len() > 16_384 || p.contains('\0'))
            || self.keywords.len() > 100
            || self.keywords.iter().any(|k| {
                k.trim().is_empty()
                    || k.len() > 512
                    || k.chars()
                        .any(|c| matches!(c, '<' | '>' | '\r' | '\n' | '\0'))
            })
            || self.languages.len() > 100
            || self.languages.iter().any(|l| {
                l.len() < 2
                    || l.len() > 16
                    || !l.bytes().all(|b| b.is_ascii_lowercase() || b == b'-')
            })
            || self
                .temperature
                .is_some_and(|v| !v.is_finite() || !(0.0..=1.0).contains(&v))
        {
            return Err(Error::InvalidInput);
        }
        Ok(())
    }
}
/// Supports any catalog model configured with the `openai_transcription` protocol
/// and a valid non-empty `model_id`, enabling TOML hot-plugging.
pub fn supports_model(model: &Model) -> bool {
    model.protocol == "openai_transcription"
        && crate::valid_model_id(&model.model_id)
        && model.capabilities.contains(&Capability::Asr)
        && model.input.contains(&Modality::Audio)
        && model.output.contains(&Modality::Text)
        && model
            .base_url
            .as_deref()
            .is_none_or(crate::valid_https_base_url)
}
fn validate(model: &Model, key: &str, bytes: &[u8], options: &Options) -> Result<(), Error> {
    if !supports_model(model) {
        return Err(Error::InvalidModel);
    }
    if key.trim().is_empty() || key.bytes().any(|b| b.is_ascii_control() || !b.is_ascii()) {
        return Err(Error::InvalidKey);
    }
    if bytes.is_empty() || bytes.len() > MAX_FILE_BYTES {
        return Err(Error::InvalidInput);
    }
    options.validate()
}
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct DetectedLanguage {
    pub code: String,
}
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Transcript {
    pub text: String,
    #[serde(default)]
    pub languages: Vec<DetectedLanguage>,
    /// Provider-reported usage, not a local invoice or spending limit.
    #[serde(default)]
    pub usage: Option<serde_json::Value>,
}
pub fn parse_transcript(bytes: &[u8]) -> Result<Transcript, Error> {
    if bytes.len() > MAX_RESPONSE_BYTES {
        return Err(Error::ResponseTooLarge);
    }
    let value: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|_| Error::InvalidResponse)?;
    if value.get("error").is_some_and(|error| !error.is_null()) {
        return Err(Error::ProviderFailed);
    }
    let result: Transcript = serde_json::from_value(value).map_err(|_| Error::InvalidResponse)?;
    if result.languages.len() > 100
        || result
            .languages
            .iter()
            .any(|l| l.code.is_empty() || l.code.len() > 32 || l.code.chars().any(char::is_control))
    {
        return Err(Error::InvalidResponse);
    }
    Ok(result)
}

pub(crate) fn transcription_endpoint(model: &Model) -> Result<url::Url, Error> {
    crate::resolve_endpoint_url(
        model.base_url.as_deref(),
        "https://api.openai.com",
        "/v1",
        "/audio/transcriptions",
    )
}

#[cfg(not(target_arch = "wasm32"))]
pub struct Client {
    client: reqwest::Client,
    key: Zeroizing<String>,
    endpoint: url::Url,
}
#[cfg(not(target_arch = "wasm32"))]
impl Client {
    pub fn new(key: String) -> Result<Self, Error> {
        let key = Zeroizing::new(key);
        if key.trim().is_empty()
            || reqwest::header::HeaderValue::from_str(&format!("Bearer {}", *key)).is_err()
        {
            return Err(Error::InvalidKey);
        }
        let client = reqwest::Client::builder()
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(720))
            .build()
            .map_err(|_| Error::Transport)?;
        Ok(Self {
            client,
            key,
            endpoint: url::Url::parse("https://api.openai.com/v1/audio/transcriptions")
                .map_err(|_| Error::InvalidEndpoint)?,
        })
    }
    /// Sends a complete selected recording; cancellation may still incur charges.
    pub async fn transcribe(
        &self,
        model: &Model,
        bytes: Zeroizing<Vec<u8>>,
        format: AudioFormat,
        options: &Options,
    ) -> Result<Transcript, Error> {
        use futures_util::StreamExt;
        validate(model, &self.key, &bytes, options)?;
        let (filename, mime) = format.file_metadata();
        let part = reqwest::multipart::Part::bytes(bytes.to_vec())
            .file_name(filename)
            .mime_str(mime)
            .map_err(|_| Error::InvalidInput)?;
        let mut form = reqwest::multipart::Form::new()
            .part("file", part)
            .text("model", model.model_id.clone());
        if let Some(prompt) = &options.prompt {
            form = form.text("prompt", prompt.clone());
        }
        for keyword in &options.keywords {
            form = form.text("keywords[]", keyword.clone());
        }
        for language in &options.languages {
            form = form.text("languages[]", language.clone());
        }
        if let Some(value) = options.temperature {
            form = form.text("temperature", value.to_string());
        }
        let mut auth = reqwest::header::HeaderValue::from_str(&format!("Bearer {}", *self.key))
            .map_err(|_| Error::InvalidKey)?;
        auth.set_sensitive(true);
        let endpoint = if model.base_url.is_some() {
            transcription_endpoint(model)?
        } else {
            self.endpoint.clone()
        };
        let response = self
            .client
            .post(endpoint)
            .header(reqwest::header::AUTHORIZATION, auth)
            .multipart(form)
            .send()
            .await
            .map_err(|_| Error::Transport)?;
        if !response.status().is_success() {
            return Err(Error::Http(response.status().as_u16()));
        }
        let mut result = Zeroizing::new(Vec::new());
        let mut chunks = response.bytes_stream();
        while let Some(chunk) = chunks.next().await {
            let chunk = chunk.map_err(|_| Error::Transport)?;
            if result.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
                return Err(Error::ResponseTooLarge);
            }
            result.extend_from_slice(&chunk);
        }
        parse_transcript(&result)
    }
}

/// Browser Fetch multipart upload. The provider's CORS policy may block it;
/// the browser, Blob and network stack can retain copies of audio and key.
#[cfg(target_arch = "wasm32")]
pub async fn transcribe_browser(
    model: &Model,
    key: String,
    bytes: Zeroizing<Vec<u8>>,
    format: AudioFormat,
    options: &Options,
) -> Result<Transcript, Error> {
    use js_sys::{Reflect, Uint8Array};
    use wasm_bindgen::{JsCast, JsValue, closure::Closure};
    use wasm_bindgen_futures::JsFuture;
    use web_sys::{
        ReadableStreamDefaultReader, Request, RequestCache, RequestCredentials, RequestInit,
        RequestMode, RequestRedirect, Response,
    };
    let key = Zeroizing::new(key);
    validate(model, &key, &bytes, options)?;
    let window = web_sys::window().ok_or(Error::Transport)?;
    if !window.is_secure_context() {
        return Err(Error::UnsupportedTransport);
    }
    let controller = web_sys::AbortController::new().map_err(|_| Error::Transport)?;
    struct Guard {
        window: web_sys::Window,
        id: i32,
        controller: web_sys::AbortController,
        _callback: Closure<dyn FnMut()>,
    }
    impl Drop for Guard {
        fn drop(&mut self) {
            self.window.clear_timeout_with_handle(self.id);
            self.controller.abort();
        }
    }
    let aborter = controller.clone();
    let callback = Closure::<dyn FnMut()>::new(move || aborter.abort());
    let id = window
        .set_timeout_with_callback_and_timeout_and_arguments_0(
            callback.as_ref().unchecked_ref(),
            720_000,
        )
        .map_err(|_| Error::Transport)?;
    let _guard = Guard {
        window: window.clone(),
        id,
        controller: controller.clone(),
        _callback: callback,
    };
    let data = Uint8Array::from(bytes.as_slice());
    let parts = js_sys::Array::new();
    parts.push(&data);
    let (filename, mime) = format.file_metadata();
    let properties = web_sys::BlobPropertyBag::new();
    properties.set_type(mime);
    let blob = web_sys::Blob::new_with_u8_array_sequence_and_options(&parts, &properties);
    data.fill(0, 0, data.length());
    let form = web_sys::FormData::new().map_err(|_| Error::Transport)?;
    form.append_with_blob_and_filename("file", &blob.map_err(|_| Error::InvalidInput)?, filename)
        .map_err(|_| Error::Transport)?;
    form.append_with_str("model", &model.model_id)
        .map_err(|_| Error::Transport)?;
    if let Some(prompt) = &options.prompt {
        form.append_with_str("prompt", prompt)
            .map_err(|_| Error::Transport)?;
    }
    for keyword in &options.keywords {
        form.append_with_str("keywords[]", keyword)
            .map_err(|_| Error::Transport)?;
    }
    for language in &options.languages {
        form.append_with_str("languages[]", language)
            .map_err(|_| Error::Transport)?;
    }
    if let Some(value) = options.temperature {
        form.append_with_str("temperature", &value.to_string())
            .map_err(|_| Error::Transport)?;
    }
    let init = RequestInit::new();
    init.set_signal(Some(&controller.signal()));
    init.set_method("POST");
    init.set_mode(RequestMode::Cors);
    init.set_redirect(RequestRedirect::Error);
    init.set_credentials(RequestCredentials::Omit);
    init.set_cache(RequestCache::NoStore);
    init.set_referrer_policy(web_sys::ReferrerPolicy::NoReferrer);
    init.set_body(form.as_ref());
    let endpoint = transcription_endpoint(model)?;
    let request =
        Request::new_with_str_and_init(endpoint.as_str(), &init)
            .map_err(|_| Error::Transport)?;
    request
        .headers()
        .set("Authorization", &format!("Bearer {}", *key))
        .map_err(|_| Error::InvalidKey)?;
    let response: Response = JsFuture::from(window.fetch_with_request(&request))
        .await
        .map_err(|_| Error::Transport)?
        .dyn_into()
        .map_err(|_| Error::InvalidResponse)?;
    if !response.ok() {
        return Err(Error::Http(response.status()));
    }
    let reader: ReadableStreamDefaultReader = response
        .body()
        .ok_or(Error::InvalidResponse)?
        .get_reader()
        .dyn_into()
        .map_err(|_| Error::InvalidResponse)?;
    let mut result = Zeroizing::new(Vec::new());
    loop {
        let chunk = JsFuture::from(reader.read())
            .await
            .map_err(|_| Error::Transport)?;
        if Reflect::get(&chunk, &JsValue::from_str("done"))
            .map_err(|_| Error::InvalidResponse)?
            .as_bool()
            .ok_or(Error::InvalidResponse)?
        {
            break;
        }
        let part = Uint8Array::new(
            &Reflect::get(&chunk, &JsValue::from_str("value"))
                .map_err(|_| Error::InvalidResponse)?,
        );
        if result.len().saturating_add(part.length() as usize) > MAX_RESPONSE_BYTES {
            let _ = reader.cancel();
            return Err(Error::ResponseTooLarge);
        }
        result.extend_from_slice(&part.to_vec());
    }
    parse_transcript(&result)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn model() -> Model {
        chat_core::Catalog::from_toml(include_str!("../../../config/models.example.toml"))
            .unwrap()
            .models
            .remove("openai_transcribe")
            .unwrap()
    }
    #[test]
    fn validates_options_model_and_responses() {
        let model = model();
        assert!(supports_model(&model));
        let options = Options {
            prompt: Some("domain".into()),
            keywords: vec!["AC-42".into()],
            languages: vec!["en".into(), "zh-cn".into()],
            temperature: Some(0.0),
        };
        assert!(validate(&model, "test-key", b"audio", &options).is_ok());
        let mut bad = options.clone();
        bad.keywords.push("malicious\nline".into());
        assert_eq!(bad.validate(), Err(Error::InvalidInput));
        bad = options.clone();
        bad.languages.push("zh_CN".into());
        assert_eq!(bad.validate(), Err(Error::InvalidInput));
        bad = options.clone();
        bad.temperature = Some(f32::NAN);
        assert_eq!(bad.validate(), Err(Error::InvalidInput));
        assert_eq!(
            validate(&model, "test-key", b"", &options),
            Err(Error::InvalidInput)
        );
        let out = parse_transcript(br#"{"text":"bonjour","languages":[{"code":"fr"}],"usage":{"type":"duration","seconds":3}}"#).unwrap();
        assert_eq!(out.languages[0].code, "fr");
        assert_eq!(out.usage.unwrap()["seconds"], 3);
        assert_eq!(
            parse_transcript(br#"{"languages":[]}"#).unwrap_err(),
            Error::InvalidResponse
        );
        assert_eq!(
            parse_transcript(br#"{"text":"x","languages":[{"code":""}]}"#).unwrap_err(),
            Error::InvalidResponse
        );
        assert_eq!(
            parse_transcript(&vec![0; MAX_RESPONSE_BYTES + 1]).unwrap_err(),
            Error::ResponseTooLarge
        );
        let mut custom = self::model();
        custom.model_id = "gpt-transcribe-custom-2027".into();
        custom.base_url = Some("https://eu.openai.example/v1".into());
        assert!(supports_model(&custom));
        assert_eq!(
            transcription_endpoint(&custom).unwrap().as_str(),
            "https://eu.openai.example/v1/audio/transcriptions"
        );
    }
    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test]
    async fn native_multipart_upload_has_safe_filename_and_hints() {
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut data = Vec::new();
            let mut buf = [0; 4096];
            let mut expected = None;
            loop {
                let n = socket.read(&mut buf).await.unwrap();
                if n == 0 {
                    break;
                }
                data.extend_from_slice(&buf[..n]);
                if expected.is_none()
                    && let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    let header = String::from_utf8_lossy(&data[..end]);
                    let len = header
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length: ")
                                .and_then(|v| v.parse::<usize>().ok())
                        })
                        .unwrap();
                    expected = Some(end + 4 + len);
                }
                if expected.is_some_and(|end| data.len() >= end) {
                    break;
                }
            }
            let body=br#"{"text":"hello","languages":[{"code":"en"}],"usage":{"type":"duration","seconds":1}}"#;
            socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",body.len()).as_bytes()).await.unwrap();
            socket.write_all(body).await.unwrap();
            data
        });
        let client = Client {
            client: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap(),
            key: Zeroizing::new("test-key".into()),
            endpoint: url::Url::parse(&format!("http://{address}/v1/audio/transcriptions"))
                .unwrap(),
        };
        let options = Options {
            prompt: Some("context".into()),
            keywords: vec!["AC-42".into()],
            languages: vec!["en".into()],
            temperature: Some(0.2),
        };
        let result = client
            .transcribe(
                &model(),
                Zeroizing::new(b"mock-audio".to_vec()),
                AudioFormat::Wav,
                &options,
            )
            .await
            .unwrap();
        assert_eq!(result.text, "hello");
        let request = String::from_utf8(task.await.unwrap()).unwrap();
        for expected in [
            "POST /v1/audio/transcriptions",
            "filename=\"audio.wav\"",
            "audio/wav",
            "mock-audio",
            "gpt-transcribe",
            "context",
            "keywords[]",
            "AC-42",
            "languages[]",
            "en",
            "temperature",
        ] {
            assert!(request.contains(expected), "missing {expected}");
        }
    }
}
