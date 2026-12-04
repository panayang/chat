//! Gemini Interactions API: bounded single-turn text and inline-image input.
//!
//! Stateless multi-turn requests must replay every model-generated step,
//! including thought signatures. Our shared conversation format does not yet
//! preserve these steps, so this adapter refuses multi-turn history rather than
//! silently dropping it. No provider-side interaction is stored.
use crate::{Error, GenerationOptions, ImageResolver, Response, Usage};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use chat_core::{
    Capability, Modality, Model,
    conversation::{Content, Conversation, Role},
};
use serde_json::{Value, json};

const MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024;
const MAX_REQUEST_BYTES: usize = 20_000_000;
const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

/// Construct an Interactions API request, rejecting multi-turn conversations.
pub fn build_request(
    model: &Model,
    conversation: &Conversation,
    leaf: uuid::Uuid,
    images: &impl ImageResolver,
    options: GenerationOptions<'_>,
) -> Result<Value, Error> {
    if model.protocol != "gemini_interactions"
        || !model.capabilities.contains(&Capability::Chat)
        || !model.input.contains(&Modality::Text)
        || !model.output.contains(&Modality::Text)
        || model.model_id.trim().is_empty()
        || model.model_id.len() > 256
        || model.model_id.chars().any(char::is_control)
        || options.max_output_tokens == 0
    {
        return Err(Error::InvalidModel);
    }
    let branch = conversation.branch(leaf).map_err(|_| Error::InvalidInput)?;
    if branch.len() != 1 || branch[0].role != Role::User {
        return Err(Error::UnsupportedInputHistory);
    }
    let parts = user_parts(model, branch[0], images)?;
    let mut body = json!({"model":model.model_id,"input":[{"type":"user_input","content":parts}],"store":false,"stream":false,"generation_config":{"max_output_tokens":options.max_output_tokens}});
    if let Some(instructions) = options.instructions {
        body["system_instruction"] = json!(instructions);
    }
    if serde_json::to_vec(&body)
        .map_err(|_| Error::InvalidInput)?
        .len()
        > MAX_REQUEST_BYTES
    {
        return Err(Error::RequestTooLarge);
    }
    Ok(body)
}

/// Reconstruct a selected branch while preserving original Gemini model steps.
/// `model_steps` must contain one complete provider step array for every
/// assistant node in branch order, and its visible text must match that node.
pub fn build_request_with_history(
    model: &Model,
    conversation: &Conversation,
    leaf: uuid::Uuid,
    images: &impl ImageResolver,
    options: GenerationOptions<'_>,
    model_steps: &[Vec<Value>],
) -> Result<Value, Error> {
    let branch = conversation.branch(leaf).map_err(|_| Error::InvalidInput)?;
    if branch.is_empty() || branch.last().is_none_or(|m| m.role != Role::User) {
        return Err(Error::InvalidInput);
    }
    // Validate model/settings and initialize the common envelope against the
    // first user node without making any network request.
    let mut body = build_request(model, conversation, branch[0].id, images, options)?;
    let mut input = Vec::new();
    let mut index = 0usize;
    for message in branch {
        match message.role {
            Role::User => {
                input.push(json!({"type":"user_input","content":user_parts(model,message,images)?}))
            }
            Role::Assistant => {
                let steps = model_steps
                    .get(index)
                    .ok_or(Error::UnsupportedInputHistory)?;
                index += 1;
                let response = json!({"status":"completed","steps":steps});
                let parsed = parse_response(
                    &serde_json::to_vec(&response).map_err(|_| Error::InvalidInput)?,
                )?;
                let mut expected = String::new();
                for part in &message.content {
                    match part {
                        Content::Text { text } => expected.push_str(text),
                        _ => return Err(Error::UnsupportedInputHistory),
                    }
                }
                if parsed.text != expected {
                    return Err(Error::UnsupportedInputHistory);
                }
                input.extend(steps.iter().cloned());
            }
        }
    }
    if index != model_steps.len() {
        return Err(Error::UnsupportedInputHistory);
    }
    body["input"] = json!(input);
    if serde_json::to_vec(&body)
        .map_err(|_| Error::InvalidInput)?
        .len()
        > MAX_REQUEST_BYTES
    {
        return Err(Error::RequestTooLarge);
    }
    Ok(body)
}

fn user_parts(
    model: &Model,
    message: &chat_core::conversation::Message,
    images: &impl ImageResolver,
) -> Result<Vec<Value>, Error> {
    let mut parts = Vec::new();
    let mut image_bytes = 0usize;
    for content in &message.content {
        match content {
            Content::Text { text } => parts.push(json!({"type":"text","text":text})),
            Content::Attachment { id, media_type, .. } => {
                if !model.input.contains(&Modality::Image)
                    || !matches!(
                        media_type.as_str(),
                        "image/jpeg" | "image/png" | "image/webp" | "image/gif"
                    )
                {
                    return Err(Error::UnsupportedAttachment);
                }
                let image = images.resolve(*id)?;
                if image.media_type != *media_type
                    || image.bytes.is_empty()
                    || image.bytes.len() > MAX_IMAGE_BYTES
                {
                    return Err(Error::UnsupportedAttachment);
                }
                image_bytes = image_bytes.saturating_add(image.bytes.len());
                if image_bytes > MAX_IMAGE_BYTES {
                    return Err(Error::RequestTooLarge);
                }
                parts.push(json!({"type":"image","mime_type":image.media_type,"data":STANDARD.encode(image.bytes)}));
            }
        }
    }
    if parts.is_empty() {
        return Err(Error::InvalidInput);
    }
    Ok(parts)
}

/// The exact raw model steps are returned to enable faithful stateless replay.
pub struct GeminiResponse {
    pub response: Response,
    pub steps: Vec<Value>,
}
pub fn parse_response_with_steps(bytes: &[u8]) -> Result<GeminiResponse, Error> {
    let response = parse_response(bytes)?;
    let body: Value = serde_json::from_slice(bytes).map_err(|_| Error::InvalidResponse)?;
    let steps = body
        .get("steps")
        .and_then(Value::as_array)
        .ok_or(Error::InvalidResponse)?
        .clone();
    Ok(GeminiResponse { response, steps })
}

/// Parse a complete interaction; unexpected output is never silently discarded.
pub fn parse_response(bytes: &[u8]) -> Result<Response, Error> {
    if bytes.len() > MAX_RESPONSE_BYTES {
        return Err(Error::ResponseTooLarge);
    }
    let body: Value = serde_json::from_slice(bytes).map_err(|_| Error::InvalidResponse)?;
    let status = body
        .get("status")
        .and_then(Value::as_str)
        .ok_or(Error::InvalidResponse)?;
    if matches!(status, "failed" | "cancelled") {
        return Err(Error::ProviderFailed);
    }
    if !matches!(status, "completed" | "incomplete") {
        return Err(Error::InvalidResponse);
    }
    let steps = body
        .get("steps")
        .and_then(Value::as_array)
        .ok_or(Error::InvalidResponse)?;
    let mut text = String::new();
    for step in steps {
        match step.get("type").and_then(Value::as_str) {
            Some("thought") => {}
            Some("model_output") => {
                for part in step
                    .get("content")
                    .and_then(Value::as_array)
                    .ok_or(Error::InvalidResponse)?
                {
                    if part.get("type").and_then(Value::as_str) != Some("text") {
                        return Err(Error::UnsupportedOutput);
                    }
                    text.push_str(
                        part.get("text")
                            .and_then(Value::as_str)
                            .ok_or(Error::InvalidResponse)?,
                    );
                    if text.len() > MAX_RESPONSE_BYTES {
                        return Err(Error::ResponseTooLarge);
                    }
                }
            }
            _ => return Err(Error::UnsupportedOutput),
        }
    }
    if text.is_empty() && status == "completed" {
        return Err(Error::InvalidResponse);
    }
    let usage = match body.get("usage") {
        None | Some(Value::Null) => None,
        Some(value) => {
            let output = value
                .get("total_output_tokens")
                .and_then(Value::as_u64)
                .ok_or(Error::InvalidResponse)?;
            let thoughts = match value.get("total_thought_tokens") {
                None | Some(Value::Null) => 0,
                Some(v) => v.as_u64().ok_or(Error::InvalidResponse)?,
            };
            Some(Usage {
                input_tokens: value
                    .get("total_input_tokens")
                    .and_then(Value::as_u64)
                    .ok_or(Error::InvalidResponse)?,
                output_tokens: output.checked_add(thoughts).ok_or(Error::InvalidResponse)?,
            })
        }
    };
    Ok(Response {
        text,
        refusal: None,
        incomplete: status == "incomplete",
        usage,
    })
}

#[cfg(not(target_arch = "wasm32"))]
pub struct GeminiClient {
    client: reqwest::Client,
    endpoint: reqwest::Url,
    key: zeroize::Zeroizing<String>,
}
#[cfg(not(target_arch = "wasm32"))]
impl GeminiClient {
    pub fn new(key: String) -> Result<Self, Error> {
        let key = zeroize::Zeroizing::new(key);
        if key.trim().is_empty() || reqwest::header::HeaderValue::from_str(&key).is_err() {
            return Err(Error::InvalidKey);
        }
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .https_only(true)
            .timeout(std::time::Duration::from_secs(120))
            .build()
            .map_err(|_| Error::Transport)?;
        Ok(Self {
            client,
            endpoint: reqwest::Url::parse(
                "https://generativelanguage.googleapis.com/v1beta/interactions",
            )
            .map_err(|_| Error::InvalidEndpoint)?,
            key,
        })
    }
    pub async fn generate(
        &self,
        model: &Model,
        conversation: &Conversation,
        leaf: uuid::Uuid,
        images: &impl ImageResolver,
        instructions: Option<&str>,
        max_output_tokens: u32,
    ) -> Result<Response, Error> {
        let result = self
            .generate_with_history(
                model,
                conversation,
                leaf,
                images,
                instructions,
                max_output_tokens,
                &[],
            )
            .await?;
        Ok(result.response)
    }
    #[allow(clippy::too_many_arguments)]
    pub async fn generate_with_history(
        &self,
        model: &Model,
        conversation: &Conversation,
        leaf: uuid::Uuid,
        images: &impl ImageResolver,
        instructions: Option<&str>,
        max_output_tokens: u32,
        model_steps: &[Vec<Value>],
    ) -> Result<GeminiResponse, Error> {
        use futures_util::StreamExt;
        let body = build_request_with_history(
            model,
            conversation,
            leaf,
            images,
            GenerationOptions {
                instructions,
                max_output_tokens,
            },
            model_steps,
        )?;
        let response = self
            .client
            .post(self.endpoint.clone())
            .header("x-goog-api-key", &**self.key)
            .header("Api-Revision", "2026-05-20")
            .json(&body)
            .send()
            .await
            .map_err(|_| Error::Transport)?;
        if !response.status().is_success() {
            return Err(Error::Http(response.status().as_u16()));
        }
        if response
            .content_length()
            .is_some_and(|len| len > MAX_RESPONSE_BYTES as u64)
        {
            return Err(Error::ResponseTooLarge);
        }
        let mut bytes = zeroize::Zeroizing::new(Vec::new());
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|_| Error::Transport)?;
            if bytes.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
                return Err(Error::ResponseTooLarge);
            }
            bytes.extend_from_slice(&chunk);
        }
        parse_response_with_steps(&bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Image;
    use chat_core::{Catalog, conversation::MemoryPolicy};

    struct Resolver;
    impl ImageResolver for Resolver {
        fn resolve(&self, _: uuid::Uuid) -> Result<Image, Error> {
            Ok(Image {
                media_type: "image/png".into(),
                bytes: vec![1, 2, 3],
            })
        }
    }
    fn model() -> Model {
        let mut model = Catalog::from_toml(include_str!("../../../config/models.example.toml"))
            .unwrap()
            .models
            .remove("openai_astra")
            .unwrap();
        model.protocol = "gemini_interactions".into();
        model.model_id = "gemini-4-hydrogen".into();
        model.input.insert(Modality::Image);
        model
    }
    fn policy() -> MemoryPolicy {
        MemoryPolicy {
            read: false,
            write: false,
        }
    }
    #[test]
    fn request_uses_stateless_steps_and_inline_images() {
        let mut c = Conversation::new("chat");
        let id = uuid::Uuid::new_v4();
        let leaf = c
            .append(
                None,
                Role::User,
                vec![
                    Content::Text {
                        text: "What is this?".into(),
                    },
                    Content::Attachment {
                        id,
                        media_type: "image/png".into(),
                        name: "x.png".into(),
                    },
                ],
                policy(),
            )
            .unwrap();
        let body = build_request(
            &model(),
            &c,
            leaf,
            &Resolver,
            GenerationOptions {
                instructions: Some("Reply in Chinese"),
                max_output_tokens: 123,
            },
        )
        .unwrap();
        assert_eq!(body["store"], false);
        assert_eq!(body["generation_config"]["max_output_tokens"], 123);
        assert_eq!(body["input"][0]["type"], "user_input");
        assert_eq!(
            body["input"][0]["content"][1],
            json!({"type":"image","mime_type":"image/png","data":"AQID"})
        );
        assert_eq!(body["system_instruction"], "Reply in Chinese");
        let reply = c
            .append(
                Some(leaf),
                Role::Assistant,
                vec![Content::Text {
                    text: "answer".into(),
                }],
                policy(),
            )
            .unwrap();
        let followup = c
            .append(
                Some(reply),
                Role::User,
                vec![Content::Text {
                    text: "follow up".into(),
                }],
                policy(),
            )
            .unwrap();
        assert_eq!(
            build_request(
                &model(),
                &c,
                followup,
                &Resolver,
                GenerationOptions {
                    instructions: None,
                    max_output_tokens: 123
                }
            )
            .unwrap_err(),
            Error::UnsupportedInputHistory
        );
    }
    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test]
    async fn posts_interactions_with_header_and_returns_raw_steps() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let (start, length) = loop {
                let mut chunk = [0; 4096];
                let n = socket.read(&mut chunk).await.unwrap();
                assert!(n > 0);
                request.extend_from_slice(&chunk[..n]);
                if let Some(i) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&request[..i]).to_lowercase();
                    assert!(headers.starts_with("post /v1beta/interactions "));
                    assert!(headers.contains("x-goog-api-key: fake-key"));
                    assert!(headers.contains("api-revision: 2026-05-20"));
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
            let body: Value = serde_json::from_slice(&request[start..start + length]).unwrap();
            assert_eq!(body["store"], false);
            assert_eq!(body["input"][0]["content"][0]["text"], "hello");
            let response=json!({"status":"completed","steps":[{"type":"thought","signature":"sig"},{"type":"model_output","content":[{"type":"text","text":"hi"}]}]}).to_string();
            socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",response.len(),response).as_bytes()).await.unwrap();
        });
        let client = GeminiClient {
            client: reqwest::Client::new(),
            endpoint: reqwest::Url::parse(&format!("http://{address}/v1beta/interactions"))
                .unwrap(),
            key: zeroize::Zeroizing::new("fake-key".into()),
        };
        let mut c = Conversation::new("chat");
        let leaf = c
            .append(
                None,
                Role::User,
                vec![Content::Text {
                    text: "hello".into(),
                }],
                policy(),
            )
            .unwrap();
        let result = client
            .generate_with_history(&model(), &c, leaf, &Resolver, None, 100, &[])
            .await
            .unwrap();
        assert_eq!(result.response.text, "hi");
        assert_eq!(result.steps[0]["signature"], "sig");
        server.await.unwrap();
    }
    #[test]
    fn branch_replay_preserves_thought_and_rejects_mismatched_history() {
        let mut c = Conversation::new("chat");
        let first = c
            .append(
                None,
                Role::User,
                vec![Content::Text {
                    text: "first".into(),
                }],
                policy(),
            )
            .unwrap();
        let answer = c
            .append(
                Some(first),
                Role::Assistant,
                vec![Content::Text {
                    text: "answer".into(),
                }],
                policy(),
            )
            .unwrap();
        let second = c
            .append(
                Some(answer),
                Role::User,
                vec![Content::Text {
                    text: "second".into(),
                }],
                policy(),
            )
            .unwrap();
        let steps = vec![
            json!({"type":"thought","signature":"opaque"}),
            json!({"type":"model_output","content":[{"type":"text","text":"answer"}]}),
        ];
        let request = build_request_with_history(
            &model(),
            &c,
            second,
            &Resolver,
            GenerationOptions {
                instructions: None,
                max_output_tokens: 100,
            },
            std::slice::from_ref(&steps),
        )
        .unwrap();
        assert_eq!(request["input"][1], steps[0]);
        assert_eq!(request["input"][2], steps[1]);
        assert_eq!(request["input"][3]["type"], "user_input");
        assert_eq!(
            build_request_with_history(
                &model(),
                &c,
                second,
                &Resolver,
                GenerationOptions {
                    instructions: None,
                    max_output_tokens: 100
                },
                &[]
            )
            .unwrap_err(),
            Error::UnsupportedInputHistory
        );
        let changed =
            vec![json!({"type":"model_output","content":[{"type":"text","text":"different"}]})];
        assert_eq!(
            build_request_with_history(
                &model(),
                &c,
                second,
                &Resolver,
                GenerationOptions {
                    instructions: None,
                    max_output_tokens: 100
                },
                &[changed]
            )
            .unwrap_err(),
            Error::UnsupportedInputHistory
        );
        let raw = json!({"status":"completed","steps":steps});
        assert_eq!(
            parse_response_with_steps(&serde_json::to_vec(&raw).unwrap())
                .unwrap()
                .steps,
            raw["steps"].as_array().unwrap().clone()
        );
    }
    #[test]
    fn parses_terminal_text_and_accounts_for_thinking_tokens() {
        let data = json!({"status":"completed","steps":[{"type":"thought","signature":"opaque"},{"type":"model_output","content":[{"type":"text","text":"hello"},{"type":"text","text":" world"}]}],"usage":{"total_input_tokens":5,"total_output_tokens":7,"total_thought_tokens":3}});
        let r = parse_response(&serde_json::to_vec(&data).unwrap()).unwrap();
        assert_eq!(r.text, "hello world");
        assert_eq!(
            r.usage,
            Some(Usage {
                input_tokens: 5,
                output_tokens: 10
            })
        );
        assert!(!r.incomplete);
        let mut incomplete = data.clone();
        incomplete["status"] = json!("incomplete");
        assert!(
            parse_response(&serde_json::to_vec(&incomplete).unwrap())
                .unwrap()
                .incomplete
        );
        let mut unsupported = data.clone();
        unsupported["steps"][1]["content"][0]["type"] = json!("image");
        assert_eq!(
            parse_response(&serde_json::to_vec(&unsupported).unwrap()).err(),
            Some(Error::UnsupportedOutput)
        );
        let mut pending = data;
        pending["status"] = json!("requires_action");
        assert_eq!(
            parse_response(&serde_json::to_vec(&pending).unwrap()).err(),
            Some(Error::InvalidResponse)
        );
    }
}
