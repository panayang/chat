//! Browser Fetch transport for fixed official Responses endpoints.
//! Server CORS policies may reject BYOK requests; never proxy the key to an
//! untrusted server. No local/browser storage is used by this transport.
use crate::{
    Error, ImageResolver, MAX_REQUEST_BYTES, MAX_RESPONSE_BYTES, Protocol, Response, build_request,
    parse_response,
};
use chat_core::{Model, conversation::Conversation};
use js_sys::{Reflect, Uint8Array};
use uuid::Uuid;
use wasm_bindgen::{JsCast, JsValue, closure::Closure};
use wasm_bindgen_futures::JsFuture;
use web_sys::{
    ReadableStreamDefaultReader, Request, RequestCache, RequestCredentials, RequestInit,
    RequestMode, RequestRedirect, Response as WebResponse,
};
use zeroize::Zeroizing;
type DeltaCallback<'a> = dyn FnMut(crate::DeltaKind, &str) + 'a;

/// Synthesize a complete response over the browser WebSocket API. PCM is only
/// returned after an explicit success event. The API key is sent as a
/// WebSocket subprotocol because browsers cannot set Authorization headers.
pub async fn synthesize_speech(
    model: &Model,
    key: String,
    text: &str,
    voice: &str,
) -> Result<Vec<u8>, Error> {
    use futures_util::{
        SinkExt, StreamExt,
        future::{Either, select},
    };
    use gloo_net::websocket::{Message, futures::WebSocket};
    let key = Zeroizing::new(key);
    if !super::supports(model, chat_core::Capability::Tts) {
        return Err(Error::InvalidModel);
    }
    if key.is_empty()
        || !key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
    {
        return Err(Error::InvalidKey);
    }
    if text.trim().is_empty()
        || crate::deepseek_tts_character_estimate(text) > 10_000
        || text.len() > 64 * 1024
        || !["stella", "tide"].contains(&voice)
    {
        return Err(Error::InvalidInput);
    }
    let window = web_sys::window().ok_or(Error::Transport)?;
    if !window.is_secure_context() {
        return Err(Error::UnsupportedTransport);
    }
    let url = format!(
        "wss://api.deepseek.com/v1/tools/tts?voice_id={voice}&format=pcm&filter_markdown=true"
    );
    let bearer = Zeroizing::new(format!("bearer.{}", *key));
    let mut socket = WebSocket::open_with_protocols(&url, &["tts", bearer.as_str()])
        .map_err(|_| Error::Transport)?;
    let run = async {
        socket
            .send(Message::Text(
                serde_json::json!({"event": "text", "text": text}).to_string(),
            ))
            .await
            .map_err(|_| Error::Transport)?;
        socket
            .send(Message::Text(
                serde_json::json!({"event": "finish_text"}).to_string(),
            ))
            .await
            .map_err(|_| Error::Transport)?;
        let mut audio = Vec::new();
        while let Some(message) = socket.next().await {
            match message.map_err(|_| Error::StreamInterrupted)? {
                Message::Bytes(bytes) => {
                    if audio.len().saturating_add(bytes.len()) > 100 * 1024 * 1024 {
                        return Err(Error::ResponseTooLarge);
                    }
                    audio.extend_from_slice(&bytes);
                }
                Message::Text(text) => {
                    let event: serde_json::Value =
                        serde_json::from_str(&text).map_err(|_| Error::InvalidResponse)?;
                    if event.get("event").and_then(serde_json::Value::as_str) != Some("finish") {
                        return Err(Error::InvalidResponse);
                    }
                    if event.get("code").and_then(serde_json::Value::as_str) != Some("success") {
                        return Err(Error::ProviderFailed);
                    }
                    if audio.is_empty() || !audio.len().is_multiple_of(2) {
                        return Err(Error::InvalidResponse);
                    }
                    return Ok(audio);
                }
            }
        }
        Err(Error::StreamInterrupted)
    };
    let timeout = gloo_timers::future::TimeoutFuture::new(31 * 60 * 1000);
    futures_util::pin_mut!(run, timeout);
    match select(run, timeout).await {
        Either::Left((result, _)) => result,
        Either::Right(_) => Err(Error::StreamInterrupted),
    }
}

pub async fn generate(
    model: &Model,
    conversation: &Conversation,
    leaf: Uuid,
    images: &impl ImageResolver,
    key: String,
    instructions: Option<&str>,
    max_output_tokens: u32,
) -> Result<Response, Error> {
    if model.protocol == "agnes_chat_completions" {
        return generate_agnes(model, conversation, leaf, key, instructions, max_output_tokens, None).await;
    }
    if model.protocol == "gemini_interactions" {
        return generate_gemini(model, conversation, leaf, images, key, instructions, max_output_tokens, None, &[]).await.map(|result| result.response);
    }
    generate_impl(
        model,
        conversation,
        leaf,
        images,
        key,
        instructions,
        max_output_tokens,
        None,
        None,
    )
    .await
}

/// Agnes Chat Completions through browser Fetch; CORS depends on the provider.
#[allow(clippy::too_many_arguments)]
pub async fn generate_agnes(
    model: &Model, conversation: &Conversation, leaf: Uuid, key: String,
    instructions: Option<&str>, max_output_tokens: u32,
    memory: Option<&chat_core::memory::ModelContext>,
) -> Result<Response, Error> {
    let body = crate::agnes::build_request(model, conversation, leaf, instructions, max_output_tokens, memory)?;
    let key = Zeroizing::new(key);
    let bytes = post_json(&key, "https://apihub.agnes-ai.com/v1/chat/completions", &body, MAX_REQUEST_BYTES).await?;
    crate::agnes::parse_response(&bytes)
}

/// Gemini Interactions browser transport; CORS is controlled by Google.
#[allow(clippy::too_many_arguments)]
pub async fn generate_gemini(
    model: &Model, conversation: &Conversation, leaf: Uuid, images: &impl ImageResolver,
    key: String, instructions: Option<&str>, max_output_tokens: u32,
    memory: Option<&chat_core::memory::ModelContext>, model_steps: &[Vec<serde_json::Value>],
) -> Result<crate::gemini::GeminiResponse, Error> {
    if memory.is_some() { return Err(Error::UnsupportedInputHistory); }
    let body = crate::gemini::build_request_with_history(model, conversation, leaf, images,
        crate::GenerationOptions { instructions, max_output_tokens }, model_steps)?;
    let key = Zeroizing::new(key);
    let bytes = post_json(&key, "https://generativelanguage.googleapis.com/v1beta/interactions", &body, 20_000_000).await?;
    crate::gemini::parse_response_with_steps(&bytes)
}

/// Streams provisional deltas; only a terminal Responses event returns success.
#[allow(clippy::too_many_arguments)]
pub async fn generate_stream(
    model: &Model,
    conversation: &Conversation,
    leaf: Uuid,
    images: &impl ImageResolver,
    key: String,
    instructions: Option<&str>,
    max_output_tokens: u32,
    memory: Option<&chat_core::memory::ModelContext>,
    mut on_delta: impl FnMut(crate::DeltaKind, &str),
) -> Result<Response, Error> {
    generate_impl(
        model,
        conversation,
        leaf,
        images,
        key,
        instructions,
        max_output_tokens,
        memory,
        Some(&mut on_delta),
    )
    .await
}

/// Stage bounded memory tool calls locally. The caller must recheck the
/// conversation, owner, revision, and permissions before committing the result.
#[allow(clippy::too_many_arguments)]
pub async fn generate_with_memory_writes(
    model: &Model,
    conversation: &Conversation,
    leaf: Uuid,
    images: &impl ImageResolver,
    key: String,
    options: crate::GenerationOptions<'_>,
    context: Option<&chat_core::memory::ModelContext>,
    memory: &chat_core::memory::MemoryStore,
    access: chat_core::memory::MemoryAccess,
) -> Result<(Response, chat_core::memory::MemoryStore), Error> {
    let effective = chat_core::MemoryPermissions::effective(
        memory.enabled(),
        access.conversation,
        access.prompt,
    );
    if !effective.write
        || access.storage == chat_core::Storage::Temporary
        || (context.is_some() && !effective.read)
    {
        return Err(Error::InvalidInput);
    }
    let endpoint = match Protocol::from_model(model)? {
        Protocol::OpenAiResponses => "https://api.openai.com/v1/responses",
        Protocol::DeepSeekResponses => "https://api.deepseek.com/responses",
    };
    let key = Zeroizing::new(key);
    let mut body = build_request(
        model,
        conversation,
        leaf,
        images,
        options.instructions,
        options.max_output_tokens,
    )?;
    if let Some(context) = context {
        super::add_memory_context(&mut body, context)?;
    }
    body["tools"] = crate::memory_tools::definitions();
    let mut staged = memory.clone();
    let mut seen = std::collections::BTreeSet::new();
    for round in 0..=3 {
        let bytes = post_json(&key, endpoint, &body, MAX_REQUEST_BYTES).await?;
        let (output, calls) = match crate::memory_tools::parse_round(&bytes)? {
            crate::memory_tools::Round::Finished(response) => return Ok((response, staged)),
            crate::memory_tools::Round::Calls { output, calls } => (output, calls),
        };
        if round == 3 {
            return Err(Error::InvalidResponse);
        }
        let (candidate, results) = crate::memory_tools::stage(&staged, access, &calls, &mut seen)?;
        let input = body
            .get_mut("input")
            .and_then(serde_json::Value::as_array_mut)
            .ok_or(Error::InvalidInput)?;
        input.extend(output);
        input.extend(results);
        staged = candidate;
    }
    Err(Error::InvalidResponse)
}

#[allow(clippy::too_many_arguments)]
async fn generate_impl(
    model: &Model,
    conversation: &Conversation,
    leaf: Uuid,
    images: &impl ImageResolver,
    key: String,
    instructions: Option<&str>,
    max_output_tokens: u32,
    memory: Option<&chat_core::memory::ModelContext>,
    mut on_delta: Option<&mut DeltaCallback<'_>>,
) -> Result<Response, Error> {
    let key = Zeroizing::new(key);
    if key.trim().is_empty() || key.bytes().any(|b| b.is_ascii_control() || !b.is_ascii()) {
        return Err(Error::InvalidKey);
    }
    let endpoint = match Protocol::from_model(model)? {
        Protocol::OpenAiResponses => "https://api.openai.com/v1/responses",
        Protocol::DeepSeekResponses => "https://api.deepseek.com/responses",
    };
    let window = web_sys::window().ok_or(Error::Transport)?;
    if !window.is_secure_context() {
        return Err(Error::UnsupportedTransport);
    }
    let mut body = build_request(
        model,
        conversation,
        leaf,
        images,
        instructions,
        max_output_tokens,
    )?;
    if let Some(memory) = memory {
        super::add_memory_context(&mut body, memory)?;
    }
    if on_delta.is_some() {
        body["stream"] = serde_json::json!(true);
    }
    let data = serde_json::to_string(&body).map_err(|_| Error::InvalidInput)?;
    if data.len() > MAX_REQUEST_BYTES {
        return Err(Error::RequestTooLarge);
    }
    let controller = web_sys::AbortController::new().map_err(|_| Error::Transport)?;
    let aborter = controller.clone();
    let callback = Closure::<dyn FnMut()>::new(move || aborter.abort());
    let timeout_id = window
        .set_timeout_with_callback_and_timeout_and_arguments_0(
            callback.as_ref().unchecked_ref(),
            120_000,
        )
        .map_err(|_| Error::Transport)?;
    // Keep the callback alive and clear it on every return path.
    let _timeout = Timeout {
        window: window.clone(),
        id: timeout_id,
        controller: controller.clone(),
        _callback: callback,
    };
    let init = RequestInit::new();
    init.set_signal(Some(&controller.signal()));
    init.set_method("POST");
    init.set_mode(RequestMode::Cors);
    init.set_redirect(RequestRedirect::Error);
    init.set_credentials(RequestCredentials::Omit);
    init.set_cache(RequestCache::NoStore);
    init.set_referrer_policy(web_sys::ReferrerPolicy::NoReferrer);
    init.set_body(&JsValue::from_str(&data));
    let request = Request::new_with_str_and_init(endpoint, &init).map_err(|_| Error::Transport)?;
    request
        .headers()
        .set("Content-Type", "application/json")
        .map_err(|_| Error::Transport)?;
    request
        .headers()
        .set("Authorization", &format!("Bearer {}", *key))
        .map_err(|_| Error::InvalidKey)?;
    if on_delta.is_some() {
        request
            .headers()
            .set("Accept", "text/event-stream")
            .map_err(|_| Error::Transport)?;
    }
    let response: WebResponse = JsFuture::from(window.fetch_with_request(&request))
        .await
        .map_err(|_| Error::Transport)?
        .dyn_into()
        .map_err(|_| Error::InvalidResponse)?;
    if !response.ok() {
        return Err(Error::Http(response.status()));
    }
    if on_delta.is_some() {
        let content_type = response
            .headers()
            .get("content-type")
            .map_err(|_| Error::InvalidResponse)?
            .unwrap_or_default();
        if !content_type
            .split(';')
            .next()
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("text/event-stream"))
        {
            return Err(Error::InvalidResponse);
        }
    }
    let stream = response.body().ok_or(Error::InvalidResponse)?;
    let reader: ReadableStreamDefaultReader = stream
        .get_reader()
        .dyn_into()
        .map_err(|_| Error::InvalidResponse)?;
    let mut bytes = Vec::new();
    let mut decoder = crate::stream::Decoder::new();
    loop {
        let chunk = JsFuture::from(reader.read())
            .await
            .map_err(|_| Error::Transport)?;
        let done = Reflect::get(&chunk, &JsValue::from_str("done"))
            .map_err(|_| Error::InvalidResponse)?
            .as_bool()
            .ok_or(Error::InvalidResponse)?;
        if done {
            break;
        }
        let part = Uint8Array::new(
            &Reflect::get(&chunk, &JsValue::from_str("value"))
                .map_err(|_| Error::InvalidResponse)?,
        );
        if let Some(callback) = on_delta.as_mut() {
            if part.length() as usize > 32 * 1024 * 1024 {
                let _ = reader.cancel();
                return Err(Error::ResponseTooLarge);
            }
            if let Some(result) = decoder.push(&part.to_vec(), callback)? {
                let _ = reader.cancel();
                return Ok(result);
            }
            continue;
        }
        if bytes.len().saturating_add(part.length() as usize) > MAX_RESPONSE_BYTES {
            let _ = reader.cancel();
            return Err(Error::ResponseTooLarge);
        }
        bytes.extend_from_slice(&part.to_vec());
    }
    if on_delta.is_some() {
        decoder.finish()?;
        return Err(Error::StreamInterrupted);
    }
    parse_response(&bytes)
}

struct Timeout {
    window: web_sys::Window,
    id: i32,
    controller: web_sys::AbortController,
    _callback: Closure<dyn FnMut()>,
}
impl Drop for Timeout {
    fn drop(&mut self) {
        self.window.clear_timeout_with_handle(self.id);
        self.controller.abort();
    }
}

/// Search the fixed DeepSeek endpoint; browser CORS policy can reject this.
pub async fn search(
    model: &Model,
    key: String,
    query: &str,
    options: &crate::search::Options,
) -> Result<Vec<crate::search::Item>, Error> {
    let body = options.request_json(query)?;
    let bytes = search_post(model, key, "https://api.deepseek.com/v1/tools/search", body).await?;
    crate::search::parse_search(&bytes, options.count)
}
/// Fetch a user-selected HTTP(S) URL via DeepSeek; this may be separately billed.
pub async fn fetch_page(model: &Model, key: String, url: &str) -> Result<(String, String), Error> {
    if !crate::search::valid_url(url) {
        return Err(Error::InvalidInput);
    }
    let bytes = search_post(
        model,
        key,
        "https://api.deepseek.com/v1/tools/fetch",
        serde_json::json!({"url":url}),
    )
    .await?;
    crate::search::parse_page(&bytes)
}
async fn search_post(
    model: &Model,
    key: String,
    endpoint: &str,
    body: serde_json::Value,
) -> Result<Zeroizing<Vec<u8>>, Error> {
    if !super::supports(model, chat_core::Capability::Search) {
        return Err(Error::InvalidModel);
    }
    let key = Zeroizing::new(key);
    post_json(&key, endpoint, &body, 64 * 1024).await
}

async fn post_json(
    key: &str,
    endpoint: &str,
    body: &serde_json::Value,
    max_bytes: usize,
) -> Result<Zeroizing<Vec<u8>>, Error> {
    post_json_limits(key, endpoint, body, max_bytes, MAX_RESPONSE_BYTES, 120_000).await
}
async fn post_json_limits(
    key: &str,
    endpoint: &str,
    body: &serde_json::Value,
    max_bytes: usize,
    max_response: usize,
    timeout_ms: i32,
) -> Result<Zeroizing<Vec<u8>>, Error> {
    if key.trim().is_empty() || key.bytes().any(|b| b.is_ascii_control() || !b.is_ascii()) {
        return Err(Error::InvalidKey);
    }
    let window = web_sys::window().ok_or(Error::Transport)?;
    if !window.is_secure_context() {
        return Err(Error::UnsupportedTransport);
    }
    let data = Zeroizing::new(serde_json::to_string(body).map_err(|_| Error::InvalidInput)?);
    if data.len() > max_bytes {
        return Err(Error::RequestTooLarge);
    }
    let controller = web_sys::AbortController::new().map_err(|_| Error::Transport)?;
    let aborter = controller.clone();
    let callback = Closure::<dyn FnMut()>::new(move || aborter.abort());
    let timeout_id = window
        .set_timeout_with_callback_and_timeout_and_arguments_0(
            callback.as_ref().unchecked_ref(),
            timeout_ms,
        )
        .map_err(|_| Error::Transport)?;
    let _timeout = Timeout {
        window: window.clone(),
        id: timeout_id,
        controller: controller.clone(),
        _callback: callback,
    };
    let init = RequestInit::new();
    init.set_signal(Some(&controller.signal()));
    init.set_method("POST");
    init.set_mode(RequestMode::Cors);
    init.set_redirect(RequestRedirect::Error);
    init.set_credentials(RequestCredentials::Omit);
    init.set_cache(RequestCache::NoStore);
    init.set_referrer_policy(web_sys::ReferrerPolicy::NoReferrer);
    init.set_body(&JsValue::from_str(&data));
    let request = Request::new_with_str_and_init(endpoint, &init).map_err(|_| Error::Transport)?;
    request
        .headers()
        .set("Content-Type", "application/json")
        .map_err(|_| Error::Transport)?;
    if endpoint == "https://generativelanguage.googleapis.com/v1beta/interactions" {
        request.headers().set("x-goog-api-key", key).map_err(|_| Error::InvalidKey)?;
        request.headers().set("Api-Revision", "2026-05-20").map_err(|_| Error::Transport)?;
    } else {
        request.headers().set("Authorization", &format!("Bearer {key}")).map_err(|_| Error::InvalidKey)?;
    }
    let response: WebResponse = JsFuture::from(window.fetch_with_request(&request))
        .await
        .map_err(|_| Error::Transport)?
        .dyn_into()
        .map_err(|_| Error::InvalidResponse)?;
    if !response.ok() {
        return Err(Error::Http(response.status()));
    }
    let stream = response.body().ok_or(Error::InvalidResponse)?;
    let reader: ReadableStreamDefaultReader = stream
        .get_reader()
        .dyn_into()
        .map_err(|_| Error::InvalidResponse)?;
    let mut bytes = Zeroizing::new(Vec::new());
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
        if bytes.len().saturating_add(part.length() as usize) > max_response {
            let _ = reader.cancel();
            return Err(Error::ResponseTooLarge);
        }
        bytes.extend_from_slice(&part.to_vec());
    }
    Ok(bytes)
}

/// Generate one explicitly requested image. Callers must reserve costs before
/// invoking; cancellation or CORS failures do not prove zero billing.
pub async fn generate_image(
    model: &Model,
    key: String,
    request: &crate::openai_images::CreateRequest,
) -> Result<crate::openai_images::Generated, Error> {
    let key = Zeroizing::new(key);
    let body = request.body(model)?;
    let bytes = post_json_limits(
        &key,
        "https://api.openai.com/v1/images/generations",
        &body,
        28 * 1024 * 1024,
        48 * 1024 * 1024,
        600_000,
    )
    .await?;
    crate::openai_images::parse(&bytes, request)
}
/// Edit supplied image references or bytes using the fixed OpenAI endpoint.
pub async fn edit_image(
    model: &Model,
    key: String,
    request: &crate::openai_images::EditRequest,
) -> Result<crate::openai_images::Generated, Error> {
    let key = Zeroizing::new(key);
    let body = request.body(model)?;
    let bytes = post_json_limits(
        &key,
        "https://api.openai.com/v1/images/edits",
        &body,
        28 * 1024 * 1024,
        48 * 1024 * 1024,
        600_000,
    )
    .await?;
    crate::openai_images::parse(&bytes, &request.options)
}

pub use crate::audio::Transcript;
/// Upload one complete, explicitly selected audio file. No microphone access is requested.
pub async fn transcribe_audio(
    model: &Model,
    key: String,
    bytes: Zeroizing<Vec<u8>>,
) -> Result<Transcript, Error> {
    if !super::supports(model, chat_core::Capability::Asr) {
        return Err(Error::InvalidModel);
    }
    let key = Zeroizing::new(key);
    if key.trim().is_empty() || key.bytes().any(|b| b.is_ascii_control() || !b.is_ascii()) {
        return Err(Error::InvalidKey);
    }
    let kind = crate::audio::validate_asr(&bytes)?;
    let window = web_sys::window().ok_or(Error::Transport)?;
    if !window.is_secure_context() {
        return Err(Error::UnsupportedTransport);
    }
    let controller = web_sys::AbortController::new().map_err(|_| Error::Transport)?;
    let aborter = controller.clone();
    let callback = Closure::<dyn FnMut()>::new(move || aborter.abort());
    let timeout_id = window
        .set_timeout_with_callback_and_timeout_and_arguments_0(
            callback.as_ref().unchecked_ref(),
            720_000,
        )
        .map_err(|_| Error::Transport)?;
    let _timeout = Timeout {
        window: window.clone(),
        id: timeout_id,
        controller: controller.clone(),
        _callback: callback,
    };
    let content = Uint8Array::from(bytes.as_slice());
    let parts = js_sys::Array::new();
    parts.push(&content);
    let properties = web_sys::BlobPropertyBag::new();
    let (filename, mime) = match kind {
        crate::audio::Kind::Wav => ("audio.wav", "audio/wav"),
        crate::audio::Kind::OggOpus => ("audio.ogg", "audio/ogg"),
    };
    properties.set_type(mime);
    let blob = web_sys::Blob::new_with_u8_array_sequence_and_options(&parts, &properties);
    // Blob construction copies the bytes. Clear the temporary typed array on
    // both success and failure; the browser's Blob and network copies remain.
    content.fill(0, 0, content.length());
    let blob = blob.map_err(|_| Error::InvalidInput)?;
    let form = web_sys::FormData::new().map_err(|_| Error::Transport)?;
    form.append_with_blob_and_filename("file", &blob, filename)
        .map_err(|_| Error::Transport)?;
    let init = RequestInit::new();
    init.set_signal(Some(&controller.signal()));
    init.set_method("POST");
    init.set_mode(RequestMode::Cors);
    init.set_redirect(RequestRedirect::Error);
    init.set_credentials(RequestCredentials::Omit);
    init.set_cache(RequestCache::NoStore);
    init.set_referrer_policy(web_sys::ReferrerPolicy::NoReferrer);
    init.set_body(form.as_ref());
    let request = Request::new_with_str_and_init("https://api.deepseek.com/v1/tools/asr", &init)
        .map_err(|_| Error::Transport)?;
    request
        .headers()
        .set("Authorization", &format!("Bearer {}", *key))
        .map_err(|_| Error::InvalidKey)?;
    let response: WebResponse = JsFuture::from(window.fetch_with_request(&request))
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
        if result.len().saturating_add(part.length() as usize) > 1024 * 1024 {
            let _ = reader.cancel();
            return Err(Error::ResponseTooLarge);
        }
        result.extend_from_slice(&part.to_vec());
    }
    crate::audio::parse_transcript(&result)
}

/// Upload an explicitly chosen file; disconnecting may not cancel billable OCR.
pub async fn recognize_document(
    model: &Model,
    key: String,
    file: web_sys::File,
    purpose: &str,
) -> Result<crate::ocr::ResultPages, Error> {
    if !super::supports(model, chat_core::Capability::Ocr) {
        return Err(Error::InvalidModel);
    }
    let key = Zeroizing::new(key);
    if key.trim().is_empty() || key.bytes().any(|b| b.is_ascii_control() || !b.is_ascii()) {
        return Err(Error::InvalidKey);
    }
    if file.size() <= 0.0
        || file.size() > (100 * 1024 * 1024) as f64
        || !matches!(purpose, "text_recognition" | "rich_layout_recognition")
    {
        return Err(Error::InvalidInput);
    }
    let window = web_sys::window().ok_or(Error::Transport)?;
    if !window.is_secure_context() {
        return Err(Error::UnsupportedTransport);
    }
    let controller = web_sys::AbortController::new().map_err(|_| Error::Transport)?;
    let aborter = controller.clone();
    let callback = Closure::<dyn FnMut()>::new(move || aborter.abort());
    let id = window
        .set_timeout_with_callback_and_timeout_and_arguments_0(
            callback.as_ref().unchecked_ref(),
            180_000,
        )
        .map_err(|_| Error::Transport)?;
    let _timeout = Timeout {
        window: window.clone(),
        id,
        controller: controller.clone(),
        _callback: callback,
    };
    let form = web_sys::FormData::new().map_err(|_| Error::Transport)?;
    form.append_with_str("purpose", purpose)
        .map_err(|_| Error::Transport)?;
    // Provider detects actual file type; avoid exposing the local filename.
    form.append_with_blob_and_filename("file", file.unchecked_ref(), "document")
        .map_err(|_| Error::Transport)?;
    let init = RequestInit::new();
    init.set_signal(Some(&controller.signal()));
    init.set_method("POST");
    init.set_mode(RequestMode::Cors);
    init.set_redirect(RequestRedirect::Error);
    init.set_credentials(RequestCredentials::Omit);
    init.set_cache(RequestCache::NoStore);
    init.set_referrer_policy(web_sys::ReferrerPolicy::NoReferrer);
    init.set_body(form.as_ref());
    let request = Request::new_with_str_and_init("https://api.deepseek.com/v1/tools/ocr", &init)
        .map_err(|_| Error::Transport)?;
    request
        .headers()
        .set("Authorization", &format!("Bearer {}", *key))
        .map_err(|_| Error::InvalidKey)?;
    let response: WebResponse = JsFuture::from(window.fetch_with_request(&request))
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
    crate::ocr::parse(&result, purpose)
}
