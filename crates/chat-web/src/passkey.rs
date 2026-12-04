//! Experimental same-origin WebAuthn login; no credential is persisted.
use js_sys::{Function, JSON, Reflect, Uint8Array};
use leptos::{prelude::*, reactive::owner::LocalStorage};
use serde_json::{Value, json};
use wasm_bindgen::{JsCast, JsValue, closure::Closure};
use wasm_bindgen_futures::{JsFuture, spawn_local};
use web_sys::{
    ReadableStreamDefaultReader, Request, RequestCache, RequestCredentials, RequestInit,
    RequestMode, RequestRedirect, Response,
};
use zeroize::Zeroizing;

const ORIGIN: &str = "https://chat.apich.org";
const MAX_RESPONSE: usize = 64 * 1024;

pub(crate) fn is_allowed_origin(origin: &str) -> bool {
    if origin == ORIGIN {
        return true;
    }
    let Some(rest) = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
    else {
        return false;
    };
    let host = rest.split(':').next().unwrap_or("");
    matches!(host, "localhost" | "127.0.0.1")
        && rest
            .split_once(':')
            .is_none_or(|(_, port)| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()))
}

struct Timeout {
    window: web_sys::Window,
    id: i32,
    _callback: Closure<dyn FnMut()>,
}
impl Drop for Timeout {
    fn drop(&mut self) {
        self.window.clear_timeout_with_handle(self.id);
    }
}

pub(crate) fn browser() -> Result<web_sys::Window, ()> {
    let window = web_sys::window().ok_or(())?;
    let origin = window.location().origin().map_err(|_| ())?;
    if !window.is_secure_context() || !is_allowed_origin(&origin) {
        return Err(());
    }
    Ok(window)
}

pub(crate) async fn request(
    method: &str,
    path: &str,
    body: Option<&Value>,
    token: Option<&str>,
) -> Result<Option<Value>, ()> {
    let window = browser()?;
    let controller = web_sys::AbortController::new().map_err(|_| ())?;
    let abort = controller.clone();
    let callback = Closure::wrap(Box::new(move || abort.abort()) as Box<dyn FnMut()>);
    let id = window
        .set_timeout_with_callback_and_timeout_and_arguments_0(
            callback.as_ref().unchecked_ref(),
            if path == "/api/audio/transcriptions" {
                750_000
            } else if path == "/api/generate"
                || path == "/api/generate/images"
                || path == "/api/memory/dream"
                || path.starts_with("/api/tools/")
            {
                600_000
            } else {
                30_000
            },
        )
        .map_err(|_| ())?;
    let _timeout = Timeout {
        window: window.clone(),
        id,
        _callback: callback,
    };
    let init = RequestInit::new();
    init.set_signal(Some(&controller.signal()));
    init.set_method(method);
    init.set_mode(RequestMode::SameOrigin);
    init.set_credentials(RequestCredentials::Omit);
    init.set_cache(RequestCache::NoStore);
    init.set_redirect(RequestRedirect::Error);
    init.set_referrer_policy(web_sys::ReferrerPolicy::NoReferrer);
    let serialized = body.map(|v| Zeroizing::new(v.to_string()));
    if let Some(value) = &serialized {
        init.set_body(&JsValue::from_str(value));
    }
    let req = Request::new_with_str_and_init(path, &init).map_err(|_| ())?;
    if body.is_some() {
        req.headers()
            .set("Content-Type", "application/json")
            .map_err(|_| ())?;
    }
    if let Some(token) = token {
        req.headers()
            .set("Authorization", &format!("Bearer {token}"))
            .map_err(|_| ())?;
    }
    let response: Response = JsFuture::from(window.fetch_with_request(&req))
        .await
        .map_err(|_| ())?
        .dyn_into()
        .map_err(|_| ())?;
    if !response.ok() {
        return Err(());
    }
    if response.status() == 204 {
        return Ok(None);
    }
    let stream = response.body().ok_or(())?;
    let reader: ReadableStreamDefaultReader = stream.get_reader().dyn_into().map_err(|_| ())?;
    let max_response = if path == "/api/generate" || path == "/api/generate/images" {
        4 * 1024 * 1024
    } else if path.starts_with("/api/tools/") {
        16 * 1024 * 1024
    } else if path == "/api/memory" {
        8 * 1024 * 1024
    } else if matches!(path, "/api/catalog" | "/api/skills" | "/api/memory/dream")
        || path.starts_with("/api/memory/dream/")
    {
        1024 * 1024
    } else if path.starts_with("/api/live/") || path.starts_with("/api/piv") {
        256 * 1024
    } else if method == "POST" && path == "/api/shares/open" {
        chat_core::conversation::MAX_IMPORT_BYTES + 65_536
    } else if method == "GET" && path == "/api/shares" {
        128 * 1024
    } else if method == "GET" && path == "/api/conversations" {
        2 * 1024 * 1024
    } else if method == "GET"
        && path
            .strip_prefix("/api/conversations/")
            .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok())
    {
        chat_core::conversation::MAX_IMPORT_BYTES + 65_536
    } else {
        MAX_RESPONSE
    };
    let mut bytes = Zeroizing::new(Vec::new());
    loop {
        let chunk = JsFuture::from(reader.read()).await.map_err(|_| ())?;
        if Reflect::get(&chunk, &"done".into())
            .map_err(|_| ())?
            .as_bool()
            .ok_or(())?
        {
            break;
        }
        let part = Uint8Array::new(&Reflect::get(&chunk, &"value".into()).map_err(|_| ())?);
        if part.length() as usize > max_response.saturating_sub(bytes.len()) {
            let _ = reader.cancel();
            return Err(());
        }
        bytes.extend_from_slice(&part.to_vec());
    }
    serde_json::from_slice(&bytes).map(Some).map_err(|_| ())
}

pub(crate) fn field<'a>(value: &'a Value, name: &str) -> Result<&'a str, ()> {
    value
        .get(name)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.len() <= 4096)
        .ok_or(())
}

pub(crate) async fn assertion(options: &Value) -> Result<Value, ()> {
    let public = crate::passkey_options::public_key(options)?;
    credential_operation(public, "parseRequestOptionsFromJSON", "get").await
}

pub(crate) async fn create_credential(options: &Value) -> Result<Value, ()> {
    let public = crate::passkey_options::creation_public_key(options)?;
    credential_operation(public, "parseCreationOptionsFromJSON", "create").await
}

async fn credential_operation(public: &Value, parser: &str, operation: &str) -> Result<Value, ()> {
    let window = browser()?;
    let ctor = Reflect::get(&js_sys::global(), &"PublicKeyCredential".into()).map_err(|_| ())?;
    let parse: Function = Reflect::get(&ctor, &parser.into())
        .map_err(|_| ())?
        .dyn_into()
        .map_err(|_| ())?;
    let raw = JSON::parse(&public.to_string()).map_err(|_| ())?;
    let parsed = parse.call1(&ctor, &raw).map_err(|_| ())?;
    let args = js_sys::Object::new();
    Reflect::set(&args, &"publicKey".into(), &parsed).map_err(|_| ())?;
    let navigator = Reflect::get(window.as_ref(), &"navigator".into()).map_err(|_| ())?;
    let credentials = Reflect::get(&navigator, &"credentials".into()).map_err(|_| ())?;
    let get: Function = Reflect::get(&credentials, &operation.into())
        .map_err(|_| ())?
        .dyn_into()
        .map_err(|_| ())?;
    let promise: js_sys::Promise = get
        .call1(&credentials, &args)
        .map_err(|_| ())?
        .dyn_into()
        .map_err(|_| ())?;
    let credential = JsFuture::from(promise).await.map_err(|_| ())?;
    let to_json: Function = Reflect::get(&credential, &"toJSON".into())
        .map_err(|_| ())?
        .dyn_into()
        .map_err(|_| ())?;
    let serialized = JSON::stringify(&to_json.call0(&credential).map_err(|_| ())?)
        .map_err(|_| ())?
        .as_string()
        .ok_or(())?;
    if serialized.len() > MAX_RESPONSE {
        return Err(());
    }
    serde_json::from_str(&serialized).map_err(|_| ())
}

#[derive(Clone)]
struct Prepared {
    challenge: Zeroizing<String>,
    ceremony: Zeroizing<String>,
    options: Value,
}
#[derive(Clone)]
pub(crate) struct Session {
    pub(crate) id: uuid::Uuid,
    pub(crate) token: Zeroizing<String>,
}

pub(crate) fn parse_session(response: &Value) -> Result<Session, ()> {
    Ok(Session {
        id: uuid::Uuid::parse_str(field(response, "session_id")?).map_err(|_| ())?,
        token: Zeroizing::new(field(response, "session_token")?.to_owned()),
    })
}

#[component]
pub fn PasskeyPanel(
    chinese: RwSignal<bool>,
    signed_in: RwSignal<bool>,
    session: StoredValue<Option<Session>, LocalStorage>,
) -> impl IntoView {
    let username = RwSignal::new(String::new());
    let password = RwSignal::new(String::new());
    let pending = RwSignal::new(false);
    let ready = RwSignal::new(false);
    let challenge_ready = RwSignal::new(false);
    let code = RwSignal::new(String::new());
    let challenge: StoredValue<Option<Zeroizing<String>>, LocalStorage> =
        StoredValue::new_local(None);
    let message = RwSignal::new(String::new());
    let prepared: StoredValue<Option<Prepared>, LocalStorage> = StoredValue::new_local(None);
    view! {
      <section class="panel-card">
        <h3 class="panel-title">{move || if chinese.get() { "服务器登录" } else { "Server sign-in" }}</h3>
        <p class="subtle">{move || if chinese.get() { "仅支持 chat.apich.org 的 HTTPS 同源页面；当前服务器尚未部署。登录令牌只保留在内存，服务器文本聊天位于独立面板。" } else { "Requires the HTTPS page at chat.apich.org; the server is not deployed yet. The session stays in memory; server text chat uses a separate panel." }}</p>
        <input aria-label="Username" placeholder="Username" autocomplete="username" prop:value=move || username.get() on:input=move |ev| username.set(event_target_value(&ev)) disabled=move || pending.get() || signed_in.get()/>
        <input aria-label="Password" type="password" placeholder="Password" autocomplete="current-password" prop:value=move || password.get() on:input=move |ev| password.set(event_target_value(&ev)) disabled=move || pending.get() || signed_in.get()/>
        <button disabled=move || pending.get() || signed_in.get() on:click=move |_| {
            if browser().is_err() { password.set(String::new()); message.set("需要 https://chat.apich.org 安全上下文 / Requires the secure production origin".into()); return; }
            let user = username.get_untracked();
            let secret = Zeroizing::new(password.get_untracked());
            password.set(String::new()); prepared.set_value(None); ready.set(false); challenge.set_value(None); challenge_ready.set(false); code.set(String::new());
            if user.is_empty() || user.len() > 32 || secret.is_empty() || secret.len() > 1024 { message.set("请输入用户名和密码 / Enter username and password".into()); return; }
            pending.set(true); message.set(String::new());
            spawn_local(async move {
                let result = async {
                    let first = request("POST", "/api/login/password", Some(&json!({"username":user,"password":secret.as_str()})), None).await?.ok_or(())?;
                    let challenge = Zeroizing::new(field(&first,"challenge")?.to_owned());
                    Ok::<_, ()>(challenge)
                }.await;
                match result { Ok(value) => { challenge.set_value(Some(value)); challenge_ready.set(true); message.set("请选择第二验证方式 / Choose a second factor".into()); }, Err(()) => message.set("无法开始登录 / Unable to start sign-in".into()) }
                pending.set(false);
            });
        }>{move || if chinese.get() { "1. 验证密码" } else { "1. Verify password" }}</button>
        <input aria-label="TOTP code" placeholder="8-digit TOTP" inputmode="numeric" autocomplete="one-time-code" maxlength="8" prop:value=move || code.get() on:input=move |ev| code.set(event_target_value(&ev)) disabled=move || pending.get() || !challenge_ready.get()/>
        <button disabled=move || pending.get() || !challenge_ready.get() on:click=move |_| {
            let digits = Zeroizing::new(code.get_untracked());
            code.set(String::new());
            if !crate::passkey_options::valid_totp(&digits) { message.set("请输入 8 位数字验证码 / Enter an 8-digit code".into()); return; }
            let Some(challenge_value) = challenge.get_value() else { return; };
            challenge.set_value(None); challenge_ready.set(false); prepared.set_value(None); ready.set(false); pending.set(true); message.set(String::new());
            spawn_local(async move {
                let result = async {
                    let response = request("POST", "/api/login/totp", Some(&json!({"challenge":challenge_value.as_str(),"code":digits.as_str(),"device_label":"Web browser"})), None).await?.ok_or(())?;
                    parse_session(&response)
                }.await;
                match result { Ok(value) => { session.set_value(Some(value)); signed_in.set(true); message.set("已登录；服务器文本聊天位于独立面板 / Signed in; server text chat uses a separate panel".into()); }, Err(()) => message.set("认证失败或结果未知，请重新开始 / Sign-in failed or result is unknown; start again".into()) }
                pending.set(false);
            });
        }>{move || if chinese.get() { "2. 使用 TOTP 登录" } else { "2. Sign in with TOTP" }}</button>
        <button disabled=move || pending.get() || !challenge_ready.get() on:click=move |_| {
            let Some(challenge_value) = challenge.get_value() else { return; };
            pending.set(true); prepared.set_value(None); ready.set(false); message.set(String::new());
            spawn_local(async move {
                let result = async {
                    let response = request("POST", "/api/login/passkey/start", Some(&json!({"challenge":challenge_value.as_str()})), None).await?.ok_or(())?;
                    Ok::<_, ()>(Prepared { challenge: challenge_value, ceremony: Zeroizing::new(field(&response,"ceremony")?.to_owned()), options: response.get("options").cloned().ok_or(())? })
                }.await;
                match result { Ok(value) => { prepared.set_value(Some(value)); ready.set(true); message.set("请点击验证 Passkey / Continue with your passkey".into()); }, Err(()) => message.set("无法准备 Passkey / Unable to prepare passkey".into()) }
                pending.set(false);
            });
        }>{move || if chinese.get() { "2. 准备 Passkey" } else { "2. Prepare passkey" }}</button>
        <button disabled=move || pending.get() || !ready.get() on:click=move |_| {
            let Some(data) = prepared.get_value() else { return; };
            prepared.set_value(None); ready.set(false); challenge.set_value(None); challenge_ready.set(false); code.set(String::new()); pending.set(true); message.set(String::new());
            spawn_local(async move {
                let result = async {
                    let credential = assertion(&data.options).await?;
                    let response = request("POST", "/api/login/passkey/finish", Some(&json!({"challenge":data.challenge.as_str(),"ceremony":data.ceremony.as_str(),"credential":credential,"device_label":"Web browser"})), None).await?.ok_or(())?;
                    parse_session(&response)
                }.await;
                match result { Ok(value) => { session.set_value(Some(value)); signed_in.set(true); message.set("已登录；服务器文本聊天位于独立面板 / Signed in; server text chat uses a separate panel".into()); }, Err(()) => message.set("认证失败或结果未知，请重新开始 / Sign-in failed or result is unknown; start again".into()) }
                pending.set(false);
            });
        }>{move || if chinese.get() { "3. 验证 Passkey" } else { "3. Verify passkey" }}</button>
        <button disabled=move || pending.get() || !signed_in.get() on:click=move |_| {
            let Some(current) = session.get_value() else { return; };
            session.set_value(None); signed_in.set(false); pending.set(true);
            spawn_local(async move {
                let result = request("DELETE", &format!("/api/sessions/{}", current.id), None, Some(current.token.as_str())).await;
                message.set(if result.is_ok() { "已退出 / Signed out" } else { "本地令牌已清除；服务器会话可能仍有效 / Local token cleared; server session may remain active" }.into());
                pending.set(false);
            });
        }>{move || if chinese.get() { "退出登录" } else { "Sign out" }}</button>
        <p role="status">{move || message.get()}</p>
      </section>
    }
}
