//! OpenAI Images API request and non-streaming response handling.
//! Image bytes (especially SVG) remain untrusted; callers must safely decode or
//! sanitize them before display. This module does not enforce spending limits.
use crate::Error;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use chat_core::{Capability, Modality, Model};
use serde::{Deserialize, Serialize};
mod streaming;
pub use streaming::{ImageStreamDecoder, Operation, PartialImage, StreamResult};

const MAX_RESPONSE: usize = 96 * 1024 * 1024;
const MAX_IMAGE: usize = 32 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    Png,
    Jpeg,
    Webp,
    Gif,
    Svg,
}
#[derive(Clone, Debug, Serialize)]
pub struct SvgOptions {
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<SvgReasoning>,
}
#[derive(Clone, Debug, Serialize)]
pub struct SvgReasoning {
    pub effort: String,
}
#[derive(Clone, Debug, Serialize)]
pub struct CreateRequest {
    pub prompt: String,
    pub n: u8,
    pub output_format: Format,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quality: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub background: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub complexity: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub moderation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_compression: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame_count: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame_duration_ms: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub safety_identifier: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub svg: Option<SvgOptions>,
}
impl CreateRequest {
    pub fn body(&self, model: &Model) -> Result<serde_json::Value, Error> {
        if !supports_model(model) {
            return Err(Error::InvalidModel);
        }
        if self.prompt.trim().is_empty()
            || self.prompt.chars().count() > 32_000
            || !(1..=10).contains(&self.n)
            || self
                .quality
                .as_deref()
                .is_some_and(|v| !matches!(v, "auto" | "low" | "medium" | "high" | "xhigh" | "max"))
            || self
                .background
                .as_deref()
                .is_some_and(|v| !matches!(v, "auto" | "opaque" | "transparent"))
            || self
                .complexity
                .as_deref()
                .is_some_and(|v| !matches!(v, "low" | "medium" | "high"))
            || self
                .moderation
                .as_deref()
                .is_some_and(|v| !matches!(v, "auto" | "low"))
            || self.output_compression.is_some_and(|v| v > 100)
            || self
                .safety_identifier
                .as_ref()
                .is_some_and(|v| v.len() > 128 || v.chars().any(char::is_control))
        {
            return Err(Error::InvalidInput);
        }
        if let Some(size) = self.size.as_deref()
            && size != "auto"
        {
            let Some((w, h)) = size.split_once('x') else {
                return Err(Error::InvalidInput);
            };
            if w.is_empty()
                || h.is_empty()
                || !w.bytes().all(|b| b.is_ascii_digit())
                || !h.bytes().all(|b| b.is_ascii_digit())
                || w.parse::<u32>().ok().is_none_or(|v| v == 0 || v > 32768)
                || h.parse::<u32>().ok().is_none_or(|v| v == 0 || v > 32768)
            {
                return Err(Error::InvalidInput);
            }
        }
        if self.background.as_deref() == Some("transparent")
            && !matches!(self.output_format, Format::Png | Format::Webp)
        {
            return Err(Error::InvalidInput);
        }
        if self.output_compression.is_some()
            && !matches!(self.output_format, Format::Jpeg | Format::Webp)
        {
            return Err(Error::InvalidInput);
        }
        if self.output_format != Format::Gif
            && (self.frame_count.is_some() || self.frame_duration_ms.is_some())
        {
            return Err(Error::InvalidInput);
        }
        if self.frame_count.is_some_and(|v| !(2..=16).contains(&v))
            || self
                .frame_duration_ms
                .is_some_and(|v| !(20..=2000).contains(&v))
        {
            return Err(Error::InvalidInput);
        }
        if self.output_format != Format::Svg && self.svg.is_some()
            || self.output_format == Format::Svg && self.n != 1
        {
            return Err(Error::InvalidInput);
        }
        if self.svg.as_ref().is_some_and(|v| {
            v.model.trim().is_empty()
                || v.model.len() > 256
                || v.reasoning.as_ref().is_some_and(|r| {
                    !matches!(
                        r.effort.as_str(),
                        "none" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max"
                    )
                })
        }) {
            return Err(Error::InvalidInput);
        }
        let mut body = serde_json::to_value(self).map_err(|_| Error::InvalidInput)?;
        body["model"] = serde_json::Value::String(model.model_id.clone());
        Ok(body)
    }
}
/// Whether this adapter can submit a text-to-image request for this catalog entry.
pub fn supports_model(model: &Model) -> bool {
    model.provider == "openai"
        && model.protocol == "openai_images"
        && !model.model_id.trim().is_empty()
        && model.capabilities.contains(&Capability::ImageGeneration)
        && model.input.contains(&Modality::Text)
        && model.output.contains(&Modality::Image)
}

/// A source image for an edit. URLs are fetched by OpenAI and therefore reveal
/// the URL to the provider. Inline content is encoded only when building a request.
pub enum EditImage {
    Inline { media_type: String, bytes: Vec<u8> },
    HttpsUrl(String),
    FileId(String),
}
impl Drop for EditImage {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        match self {
            Self::Inline { media_type, bytes } => {
                media_type.zeroize();
                bytes.zeroize();
            }
            Self::HttpsUrl(value) | Self::FileId(value) => value.zeroize(),
        }
    }
}
pub struct EditRequest {
    pub options: CreateRequest,
    pub images: Vec<EditImage>,
    pub mask: Option<EditImage>,
    pub markup: Option<EditImage>,
    pub input_fidelity: Option<String>,
}
impl EditRequest {
    pub fn body(&self, model: &Model) -> Result<serde_json::Value, Error> {
        if !model.input.contains(&Modality::Image) {
            return Err(Error::InvalidModel);
        }
        if !(1..=16).contains(&self.images.len())
            || (self.mask.is_some() && self.markup.is_some())
            || (self.options.output_format == Format::Gif
                && (self.mask.is_some() || self.markup.is_some()))
            || self
                .input_fidelity
                .as_deref()
                .is_some_and(|s| !matches!(s, "low" | "high"))
        {
            return Err(Error::InvalidInput);
        }
        let mut body = self.options.body(model)?;
        let mut total = 0usize;
        let images = self
            .images
            .iter()
            .map(|image| image.body(false, &mut total))
            .collect::<Result<Vec<_>, _>>()?;
        body["images"] = serde_json::Value::Array(images);
        if let Some(mask) = &self.mask {
            body["mask"] = mask.body(true, &mut total)?;
        }
        if let Some(markup) = &self.markup {
            body["markup"] = markup.body(true, &mut total)?;
        }
        if let Some(fidelity) = &self.input_fidelity {
            body["input_fidelity"] = fidelity.clone().into();
        }
        Ok(body)
    }
}
impl EditImage {
    fn body(&self, png_only: bool, total: &mut usize) -> Result<serde_json::Value, Error> {
        match self {
            Self::Inline { media_type, bytes } => {
                *total = total
                    .checked_add(bytes.len())
                    .ok_or(Error::RequestTooLarge)?;
                if *total > 20 * 1024 * 1024 {
                    return Err(Error::RequestTooLarge);
                }
                if bytes
                    .len()
                    .div_ceil(3)
                    .saturating_mul(4)
                    .saturating_add(media_type.len() + 13)
                    > 20 * 1024 * 1024
                {
                    return Err(Error::RequestTooLarge);
                }
                let signature = match media_type.as_str() {
                    "image/png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
                    "image/jpeg" if !png_only => bytes.starts_with(b"\xff\xd8\xff"),
                    "image/webp" if !png_only => {
                        bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP"
                    }
                    _ => false,
                };
                if !signature {
                    return Err(Error::InvalidInput);
                }
                Ok(
                    serde_json::json!({"image_url": format!("data:{media_type};base64,{}", STANDARD.encode(bytes))}),
                )
            }
            Self::HttpsUrl(value) => {
                let url = url::Url::parse(value).map_err(|_| Error::InvalidInput)?;
                if value.len() > 8192
                    || url.scheme() != "https"
                    || url.host_str().is_none()
                    || !url.username().is_empty()
                    || url.password().is_some()
                    || url.fragment().is_some()
                {
                    return Err(Error::InvalidInput);
                }
                Ok(serde_json::json!({"image_url": value}))
            }
            Self::FileId(value) => {
                if value.is_empty()
                    || value.len() > 256
                    || !value
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
                {
                    return Err(Error::InvalidInput);
                }
                Ok(serde_json::json!({"file_id": value}))
            }
        }
    }
}
#[derive(Debug)]
pub struct GeneratedImage {
    pub bytes: Vec<u8>,
    pub format: Format,
}
#[derive(Debug)]
pub struct Generated {
    pub created: i64,
    pub images: Vec<GeneratedImage>,
    pub usage: Option<serde_json::Value>,
}
#[derive(Deserialize)]
struct Raw {
    created: i64,
    data: Vec<RawImage>,
    output_format: Option<Format>,
    usage: Option<serde_json::Value>,
}
#[derive(Deserialize)]
struct RawImage {
    b64_json: String,
}
pub fn parse(bytes: &[u8], request: &CreateRequest) -> Result<Generated, Error> {
    if bytes.len() > MAX_RESPONSE {
        return Err(Error::ResponseTooLarge);
    }
    let raw: Raw = serde_json::from_slice(bytes).map_err(|_| Error::InvalidResponse)?;
    if raw.data.len() != usize::from(request.n)
        || raw
            .output_format
            .is_some_and(|v| v != request.output_format)
    {
        return Err(Error::InvalidResponse);
    }
    let mut images = Vec::with_capacity(raw.data.len());
    for item in raw.data {
        let data = decode_image(&item.b64_json, request.output_format)?;
        images.push(GeneratedImage {
            bytes: data,
            format: request.output_format,
        });
    }
    Ok(Generated {
        created: raw.created,
        images,
        usage: raw.usage,
    })
}
fn decode_image(encoded: &str, format: Format) -> Result<Vec<u8>, Error> {
    if encoded.len() > MAX_IMAGE.div_ceil(3) * 4 {
        return Err(Error::ResponseTooLarge);
    }
    let data = STANDARD
        .decode(encoded)
        .map_err(|_| Error::InvalidResponse)?;
    if data.is_empty() || data.len() > MAX_IMAGE {
        return Err(Error::InvalidResponse);
    }
    let signature_valid = match format {
        Format::Png => data.starts_with(b"\x89PNG\r\n\x1a\n"),
        Format::Jpeg => data.starts_with(b"\xff\xd8\xff"),
        Format::Webp => data.len() >= 12 && data.starts_with(b"RIFF") && &data[8..12] == b"WEBP",
        Format::Gif => data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a"),
        // SVG is never safe to render without a separate sanitizer.
        Format::Svg => std::str::from_utf8(&data).is_ok(),
    };
    if !signature_valid {
        return Err(Error::InvalidResponse);
    }
    Ok(data)
}

#[cfg(not(target_arch = "wasm32"))]
pub struct ImageClient {
    client: reqwest::Client,
    key: zeroize::Zeroizing<String>,
    endpoint: url::Url,
    edit_endpoint: url::Url,
    client_request_id: Option<uuid::Uuid>,
}
#[cfg(not(target_arch = "wasm32"))]
impl ImageClient {
    pub fn new(key: String) -> Result<Self, Error> {
        let key = zeroize::Zeroizing::new(key);
        if key.trim().is_empty()
            || reqwest::header::HeaderValue::from_str(&format!("Bearer {}", *key)).is_err()
        {
            return Err(Error::InvalidKey);
        }
        let client = reqwest::Client::builder()
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(600))
            .build()
            .map_err(|_| Error::Transport)?;
        let endpoint = url::Url::parse("https://api.openai.com/v1/images/generations")
            .map_err(|_| Error::InvalidEndpoint)?;
        let edit_endpoint = url::Url::parse("https://api.openai.com/v1/images/edits")
            .map_err(|_| Error::InvalidEndpoint)?;
        Ok(Self {
            client,
            key,
            endpoint,
            edit_endpoint,
            client_request_id: None,
        })
    }
    /// Correlates a request with the caller's local reservation. The provider
    /// determines whether this header is logged for a given endpoint.
    pub fn with_client_request_id(mut self, id: uuid::Uuid) -> Self {
        self.client_request_id = Some(id);
        self
    }
    /// A caller must obtain consent and enforce any required budget before invoking.
    /// Network failure or cancellation can still correspond to a billable request.
    pub async fn generate(
        &self,
        model: &Model,
        request: &CreateRequest,
    ) -> Result<Generated, Error> {
        let body = request.body(model)?;
        self.post(&self.endpoint, body, request).await
    }
    /// Sends selected image content or references to OpenAI. Edits may be billed
    /// even when the network fails or the caller cancels; no budget is enforced.
    pub async fn edit(&self, model: &Model, request: &EditRequest) -> Result<Generated, Error> {
        let body = request.body(model)?;
        self.post(&self.edit_endpoint, body, &request.options).await
    }
    /// Partial images are provisional and must not be persisted as final results.
    /// Cancellation or transport failure may still incur charges.
    pub async fn generate_stream(
        &self,
        model: &Model,
        request: &CreateRequest,
        partial_images: u8,
        callback: &mut impl FnMut(PartialImage),
    ) -> Result<StreamResult, Error> {
        let decoder = stream_decoder(request, Operation::Generate, partial_images)?;
        let mut body = request.body(model)?;
        body["stream"] = true.into();
        body["partial_images"] = partial_images.into();
        self.post_stream(&self.endpoint, body, decoder, callback)
            .await
    }
    pub async fn edit_stream(
        &self,
        model: &Model,
        request: &EditRequest,
        partial_images: u8,
        callback: &mut impl FnMut(PartialImage),
    ) -> Result<StreamResult, Error> {
        let decoder = stream_decoder(&request.options, Operation::Edit, partial_images)?;
        let mut body = request.body(model)?;
        body["stream"] = true.into();
        body["partial_images"] = partial_images.into();
        self.post_stream(&self.edit_endpoint, body, decoder, callback)
            .await
    }
    async fn post_stream(
        &self,
        endpoint: &url::Url,
        body: serde_json::Value,
        mut decoder: ImageStreamDecoder,
        callback: &mut impl FnMut(PartialImage),
    ) -> Result<StreamResult, Error> {
        use futures_util::StreamExt;
        let mut auth = reqwest::header::HeaderValue::from_str(&format!("Bearer {}", *self.key))
            .map_err(|_| Error::InvalidKey)?;
        auth.set_sensitive(true);
        let mut builder = self
            .client
            .post(endpoint.clone())
            .header(reqwest::header::AUTHORIZATION, auth)
            .header(reqwest::header::ACCEPT, "text/event-stream")
            .json(&body);
        if let Some(id) = self.client_request_id {
            builder = builder.header("X-Client-Request-Id", id.to_string());
        }
        let response = builder.send().await.map_err(|_| Error::Transport)?;
        if !response.status().is_success() {
            return Err(Error::Http(response.status().as_u16()));
        }
        if !response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(';').next())
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("text/event-stream"))
        {
            return Err(Error::InvalidResponse);
        }
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            decoder.push(&chunk.map_err(|_| Error::Transport)?, callback)?;
        }
        decoder.finish()
    }
    async fn post(
        &self,
        endpoint: &url::Url,
        body: serde_json::Value,
        options: &CreateRequest,
    ) -> Result<Generated, Error> {
        use futures_util::StreamExt;
        let mut auth = reqwest::header::HeaderValue::from_str(&format!("Bearer {}", *self.key))
            .map_err(|_| Error::InvalidKey)?;
        auth.set_sensitive(true);
        let mut builder = self
            .client
            .post(endpoint.clone())
            .header(reqwest::header::AUTHORIZATION, auth)
            .json(&body);
        if let Some(id) = self.client_request_id {
            builder = builder.header("X-Client-Request-Id", id.to_string());
        }
        let response = builder.send().await.map_err(|_| Error::Transport)?;
        if !response.status().is_success() {
            return Err(Error::Http(response.status().as_u16()));
        }
        if response
            .content_length()
            .is_some_and(|n| n > MAX_RESPONSE as u64)
        {
            return Err(Error::ResponseTooLarge);
        }
        let mut data = zeroize::Zeroizing::new(Vec::new());
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|_| Error::Transport)?;
            if data.len().saturating_add(chunk.len()) > MAX_RESPONSE {
                return Err(Error::ResponseTooLarge);
            }
            data.extend_from_slice(&chunk);
        }
        parse(&data, options)
    }
}
#[cfg(not(target_arch = "wasm32"))]
fn stream_decoder(
    request: &CreateRequest,
    operation: Operation,
    partial_images: u8,
) -> Result<ImageStreamDecoder, Error> {
    if request.n != 1 {
        return Err(Error::InvalidInput);
    }
    ImageStreamDecoder::new(operation, request.output_format, partial_images)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn request() -> CreateRequest {
        CreateRequest {
            prompt: "A blue cube".into(),
            n: 1,
            output_format: Format::Png,
            size: Some("1024x1024".into()),
            quality: None,
            background: None,
            complexity: None,
            moderation: None,
            output_compression: None,
            frame_count: None,
            frame_duration_ms: None,
            safety_identifier: None,
            svg: None,
        }
    }
    fn model() -> Model {
        chat_core::Catalog::from_toml(include_str!("../../../config/models.example.toml"))
            .unwrap()
            .models
            .remove("image_26_sunburst")
            .unwrap()
    }
    #[test]
    fn validates_request_and_preserves_configured_model() {
        let mut r = request();
        let body = r.body(&model()).unwrap();
        assert_eq!(body["model"], "gpt-image-2.6-sunburst");
        assert_eq!(body["output_format"], "png");
        assert!(body.get("response_format").is_none());
        r.background = Some("transparent".into());
        r.output_format = Format::Jpeg;
        assert_eq!(r.body(&model()).unwrap_err(), Error::InvalidInput);
        r.background = None;
        r.output_format = Format::Gif;
        r.frame_count = Some(17);
        assert_eq!(r.body(&model()).unwrap_err(), Error::InvalidInput);
        r.frame_count = Some(8);
        assert!(r.body(&model()).is_ok());
        r.output_format = Format::Svg;
        r.frame_count = None;
        r.n = 2;
        assert_eq!(r.body(&model()).unwrap_err(), Error::InvalidInput);
    }
    #[test]
    fn validates_edit_sources_and_options() {
        let png = || EditImage::Inline {
            media_type: "image/png".into(),
            bytes: b"\x89PNG\r\n\x1a\nexample".to_vec(),
        };
        let mut edit = EditRequest {
            options: request(),
            images: vec![png(), EditImage::FileId("file-test".into())],
            mask: Some(png()),
            markup: None,
            input_fidelity: Some("high".into()),
        };
        let body = edit.body(&model()).unwrap();
        assert_eq!(
            body["images"][0]["image_url"],
            format!(
                "data:image/png;base64,{}",
                STANDARD.encode(b"\x89PNG\r\n\x1a\nexample")
            )
        );
        assert_eq!(body["images"][1]["file_id"], "file-test");
        assert!(
            body["mask"]["image_url"]
                .as_str()
                .unwrap()
                .starts_with("data:image/png;base64,")
        );
        assert_eq!(body["input_fidelity"], "high");
        edit.markup = Some(png());
        assert!(matches!(edit.body(&model()), Err(Error::InvalidInput)));
        edit.markup = None;
        edit.options.output_format = Format::Gif;
        assert!(matches!(edit.body(&model()), Err(Error::InvalidInput)));
        edit.mask = None;
        edit.images = vec![EditImage::HttpsUrl(
            "https://user:pass@example.com/x".into(),
        )];
        assert!(matches!(edit.body(&model()), Err(Error::InvalidInput)));
        edit.images = vec![EditImage::Inline {
            media_type: "image/png".into(),
            bytes: b"not png".to_vec(),
        }];
        assert!(matches!(edit.body(&model()), Err(Error::InvalidInput)));
        edit.images = vec![png()];
        let mut text_only = model();
        text_only.input.remove(&Modality::Image);
        assert!(matches!(edit.body(&text_only), Err(Error::InvalidModel)));
    }
    #[tokio::test]
    async fn native_edit_posts_to_edit_endpoint() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut data = Vec::new();
            let (end, length) = loop {
                let mut chunk = [0; 4096];
                let n = socket.read(&mut chunk).await.unwrap();
                assert!(n > 0);
                data.extend_from_slice(&chunk[..n]);
                if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                    let header = String::from_utf8_lossy(&data[..end]);
                    let len = header
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .and_then(|v| v.trim().parse::<usize>().ok())
                        })
                        .unwrap();
                    break (end + 4, len);
                }
            };
            while data.len() < end + length {
                let mut chunk = [0; 4096];
                let n = socket.read(&mut chunk).await.unwrap();
                assert!(n > 0);
                data.extend_from_slice(&chunk[..n]);
            }
            let reply = serde_json::json!({"created":1,"data":[{"b64_json":STANDARD.encode(b"\x89PNG\r\n\x1a\nexample")}],"output_format":"png"}).to_string();
            socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", reply.len(), reply).as_bytes()).await.unwrap();
            data
        });
        let client = ImageClient {
            client: reqwest::Client::new(),
            key: zeroize::Zeroizing::new("test-key".into()),
            endpoint: format!("http://{address}/v1/images/generations")
                .parse()
                .unwrap(),
            edit_endpoint: format!("http://{address}/v1/images/edits").parse().unwrap(),
            client_request_id: Some(uuid::Uuid::nil()),
        };
        let edit = EditRequest {
            options: request(),
            images: vec![EditImage::FileId("file-test".into())],
            mask: None,
            markup: None,
            input_fidelity: None,
        };
        assert_eq!(client.edit(&model(), &edit).await.unwrap().images.len(), 1);
        let data = server.await.unwrap();
        let request = String::from_utf8(data).unwrap();
        assert!(request.starts_with("POST /v1/images/edits "));
        assert!(
            request
                .to_ascii_lowercase()
                .contains("x-client-request-id: 00000000-0000-0000-0000-000000000000")
        );
        assert!(request.contains("file-test"));
        assert!(
            request
                .to_ascii_lowercase()
                .contains("authorization: bearer test-key")
        );
    }
    #[test]
    fn validates_nonstreaming_result_count_encoding_and_signature() {
        let r = request();
        let png = STANDARD.encode(b"\x89PNG\r\n\x1a\nexample");
        let body = serde_json::to_vec(
            &serde_json::json!({"created":1,"data":[{"b64_json":png}],"output_format":"png"}),
        )
        .unwrap();
        let result = parse(&body, &r).unwrap();
        assert_eq!(result.images.len(), 1);
        assert_eq!(result.images[0].format, Format::Png);
        assert!(parse(br#"{"created":1,"data":[]}"#, &r).is_err());
        assert!(parse(br#"{"created":1,"data":[{"b64_json":"!!!!"}]}"#, &r).is_err());
        assert!(parse(br#"{"created":1,"data":[{"b64_json":"aGVsbG8="}]}"#, &r).is_err());
    }

    #[tokio::test]
    async fn native_stream_sends_options_and_requires_terminal_event() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut data = Vec::new();
            let (end, length) = loop {
                let mut chunk = [0; 4096];
                let n = socket.read(&mut chunk).await.unwrap();
                assert!(n > 0);
                data.extend_from_slice(&chunk[..n]);
                if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                    let header = String::from_utf8_lossy(&data[..end]);
                    let len = header
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .and_then(|v| v.trim().parse::<usize>().ok())
                        })
                        .unwrap();
                    break (end + 4, len);
                }
            };
            while data.len() < end + length {
                let mut chunk = [0; 4096];
                let n = socket.read(&mut chunk).await.unwrap();
                assert!(n > 0);
                data.extend_from_slice(&chunk[..n]);
            }
            let encoded = STANDARD.encode(b"\x89PNG\r\n\x1a\nexample");
            let reply = format!(
                "event: image_generation.partial_image\ndata: {{\"type\":\"image_generation.partial_image\",\"partial_image_index\":0,\"b64_json\":\"{encoded}\"}}\n\nevent: image_generation.completed\ndata: {{\"type\":\"image_generation.completed\",\"b64_json\":\"{encoded}\"}}\n\n"
            );
            socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", reply.len(), reply).as_bytes()).await.unwrap();
            data
        });
        let client = ImageClient {
            client: reqwest::Client::new(),
            key: zeroize::Zeroizing::new("test-key".into()),
            endpoint: format!("http://{address}/v1/images/generations")
                .parse()
                .unwrap(),
            edit_endpoint: format!("http://{address}/v1/images/edits").parse().unwrap(),
            client_request_id: None,
        };
        let mut partials = 0;
        let result = client
            .generate_stream(&model(), &request(), 1, &mut |_| partials += 1)
            .await
            .unwrap();
        assert_eq!(partials, 1);
        assert_eq!(result.bytes, b"\x89PNG\r\n\x1a\nexample");
        let data = server.await.unwrap();
        let end = data.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        let body: serde_json::Value = serde_json::from_slice(&data[end..]).unwrap();
        assert_eq!(body["stream"], true);
        assert_eq!(body["partial_images"], 1);
    }
    #[tokio::test]
    async fn native_transport_posts_configured_request_and_parses_image() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let (header_end, length) = loop {
                let mut part = [0; 4096];
                let n = socket.read(&mut part).await.unwrap();
                assert!(n > 0);
                request.extend_from_slice(&part[..n]);
                if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                    let header = String::from_utf8_lossy(&request[..end]);
                    let length: usize = header
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(str::trim)
                                .and_then(|v| v.parse().ok())
                        })
                        .unwrap();
                    break (end + 4, length);
                }
            };
            while request.len() < header_end + length {
                let mut part = [0; 4096];
                let n = socket.read(&mut part).await.unwrap();
                assert!(n > 0);
                request.extend_from_slice(&part[..n]);
            }
            let body = serde_json::json!({"created":1,"data":[{"b64_json":STANDARD.encode(b"\x89PNG\r\n\x1a\nexample")}],"output_format":"png"}).to_string();
            socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",body.len(),body).as_bytes()).await.unwrap();
            request
        });
        // Local cleartext endpoints are test-only; production construction is fixed HTTPS.
        let client = ImageClient {
            client: reqwest::Client::new(),
            key: zeroize::Zeroizing::new("test-key".into()),
            endpoint: format!("http://{address}/v1/images/generations")
                .parse()
                .unwrap(),
            edit_endpoint: format!("http://{address}/v1/images/edits").parse().unwrap(),
            client_request_id: None,
        };
        assert_eq!(
            client
                .generate(&model(), &request())
                .await
                .unwrap()
                .images
                .len(),
            1
        );
        let request = server.await.unwrap();
        let text = String::from_utf8(request).unwrap();
        assert!(text.starts_with("POST /v1/images/generations "));
        assert!(
            text.to_ascii_lowercase()
                .contains("authorization: bearer test-key")
        );
        assert!(text.contains("gpt-image-2.6-sunburst"));
    }
}
