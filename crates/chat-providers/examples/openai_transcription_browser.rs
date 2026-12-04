//! Minimal browser fixture for tests/openai_transcription_browser.py.
#[cfg(target_arch = "wasm32")]
#[wasm_bindgen::prelude::wasm_bindgen]
pub async fn run_transcription() -> Result<String, wasm_bindgen::JsValue> {
    use chat_providers::openai_transcription::{AudioFormat, Options, transcribe_browser};
    let mut catalog =
        chat_core::Catalog::from_toml(include_str!("../../../config/models.example.toml"))
            .map_err(|_| wasm_bindgen::JsValue::from_str("catalog"))?;
    let model = catalog
        .models
        .remove("openai_transcribe")
        .ok_or_else(|| wasm_bindgen::JsValue::from_str("model"))?;
    let options = Options {
        prompt: Some("domain".into()),
        keywords: vec!["AC-42".into()],
        languages: vec!["en".into(), "fr".into()],
        temperature: Some(0.2),
    };
    let transcript = transcribe_browser(
        &model,
        "test-key".into(),
        zeroize::Zeroizing::new(b"mock-audio".to_vec()),
        AudioFormat::Wav,
        &options,
    )
    .await
    .map_err(|_| wasm_bindgen::JsValue::from_str("transcription"))?;
    Ok(transcript.text)
}
fn main() {}
