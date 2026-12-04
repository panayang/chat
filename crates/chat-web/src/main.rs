#[cfg(target_arch = "wasm32")]
mod actions;
#[cfg(any(target_arch = "wasm32", test))]
mod catalog_form;
#[cfg(target_arch = "wasm32")]
mod components;
#[allow(dead_code)]
mod i18n;
#[cfg(any(target_arch = "wasm32", test))]
mod images;
#[cfg(any(target_arch = "wasm32", test))]
mod memory_web;
#[cfg(any(target_arch = "wasm32", test))]
mod open_share;
#[cfg(target_arch = "wasm32")]
mod passkey;
#[cfg(any(target_arch = "wasm32", test))]
mod passkey_manage;
#[cfg(any(target_arch = "wasm32", test))]
mod passkey_options;
#[cfg(target_arch = "wasm32")]
mod registration;
#[cfg(any(target_arch = "wasm32", test))]
mod security_events;
#[cfg(any(target_arch = "wasm32", test))]
mod server_generation;
#[cfg(any(target_arch = "wasm32", test))]
mod server_models;
#[cfg(any(target_arch = "wasm32", test))]
mod server_sessions;
#[cfg(any(target_arch = "wasm32", test))]
mod server_shares;
#[cfg(any(target_arch = "wasm32", test))]
mod server_storage;
#[cfg(any(target_arch = "wasm32", test))]
mod server_stream;
#[cfg(target_arch = "wasm32")]
mod state;
#[allow(dead_code)]
mod storage_idb;
#[allow(dead_code)]
mod themes;
#[cfg(any(target_arch = "wasm32", test))]
mod transcript_memory;

#[cfg(not(target_arch = "wasm32"))]
fn main() {
    eprintln!("Build chat-web for wasm32 using Trunk; see README.");
}

#[cfg(target_arch = "wasm32")]
mod web {
    use crate::{actions, components::App, state::AppState};
    use chat_core::ConnectionMode;
    use leptos::prelude::*;

    pub fn run() {
        leptos::mount::mount_to_body(|| {
            let state = AppState::new();
            actions::init(state);
            Effect::new(move |_| {
                if state.signed_in.get() {
                    state.mode.set(ConnectionMode::Server);
                    actions::refresh_server(state);
                }
            });
            view! { <App state=state/> }
        });
    }
}

#[cfg(target_arch = "wasm32")]
fn main() {
    // The same Wasm module is initialized inside the archive worker.
    if web_sys::window().is_some() {
        web::run();
    }
}


#[cfg(target_arch = "wasm32")]
#[wasm_bindgen::prelude::wasm_bindgen]
pub fn worker_encrypt(bytes: &[u8], passphrase: String) -> Result<Vec<u8>, wasm_bindgen::JsValue> {
    let passphrase = zeroize::Zeroizing::new(passphrase);
    let bundle =
        chat_local::bundle::Bundle::decode(bytes).map_err(|_| wasm_bindgen::JsValue::NULL)?;
    let (id, encrypted) = chat_local::archive::encrypt_bundle(&bundle, &passphrase)
        .map_err(|_| wasm_bindgen::JsValue::NULL)?;
    let mut result = Vec::with_capacity(16 + encrypted.len());
    result.extend_from_slice(id.as_bytes());
    result.extend_from_slice(&encrypted);
    Ok(result)
}

#[cfg(target_arch = "wasm32")]
#[wasm_bindgen::prelude::wasm_bindgen]
pub fn worker_decrypt(
    bytes: &[u8],
    passphrase: String,
    id: &str,
) -> Result<Vec<u8>, wasm_bindgen::JsValue> {
    let passphrase = zeroize::Zeroizing::new(passphrase);
    let id = uuid::Uuid::parse_str(id).map_err(|_| wasm_bindgen::JsValue::NULL)?;
    let bundle = chat_local::archive::decrypt_conversation_bundle(id, bytes, &passphrase)
        .map_err(|_| wasm_bindgen::JsValue::NULL)?;
    Ok(bundle
        .encode()
        .map_err(|_| wasm_bindgen::JsValue::NULL)?
        .to_vec())
}

#[cfg(target_arch = "wasm32")]
#[wasm_bindgen::prelude::wasm_bindgen]
pub fn worker_encrypt_memory(
    bytes: &[u8],
    passphrase: String,
) -> Result<Vec<u8>, wasm_bindgen::JsValue> {
    let passphrase = zeroize::Zeroizing::new(passphrase);
    if bytes.len() < 16 {
        return Err(wasm_bindgen::JsValue::NULL);
    }
    let owner = uuid::Uuid::from_slice(&bytes[..16]).map_err(|_| wasm_bindgen::JsValue::NULL)?;
    let text = std::str::from_utf8(&bytes[16..]).map_err(|_| wasm_bindgen::JsValue::NULL)?;
    let memory = chat_core::memory::MemoryStore::from_json(owner, text)
        .map_err(|_| wasm_bindgen::JsValue::NULL)?;
    let (id, encrypted) = chat_local::archive::encrypt_memory(&memory, &passphrase)
        .map_err(|_| wasm_bindgen::JsValue::NULL)?;
    let mut result = Vec::with_capacity(16 + encrypted.len());
    result.extend_from_slice(id.as_bytes());
    result.extend_from_slice(&encrypted);
    Ok(result)
}

#[cfg(target_arch = "wasm32")]
#[wasm_bindgen::prelude::wasm_bindgen]
pub fn worker_decrypt_memory(
    bytes: &[u8],
    passphrase: String,
    id: &str,
) -> Result<Vec<u8>, wasm_bindgen::JsValue> {
    let passphrase = zeroize::Zeroizing::new(passphrase);
    let id = uuid::Uuid::parse_str(id).map_err(|_| wasm_bindgen::JsValue::NULL)?;
    let memory = chat_local::archive::decrypt_memory(id, bytes, &passphrase)
        .map_err(|_| wasm_bindgen::JsValue::NULL)?;
    let json = zeroize::Zeroizing::new(memory.to_json().map_err(|_| wasm_bindgen::JsValue::NULL)?);
    let mut data = Vec::with_capacity(16 + json.len());
    data.extend_from_slice(memory.owner().as_bytes());
    data.extend_from_slice(json.as_bytes());
    Ok(data)
}
