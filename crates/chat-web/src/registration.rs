//! Invite registration and required second-factor enrollment for the experimental web client.
use crate::passkey::{browser, create_credential, field, request};
use leptos::{prelude::*, reactive::owner::LocalStorage};
use serde_json::{Value, json};
use wasm_bindgen_futures::spawn_local;
use zeroize::Zeroizing;

#[derive(Clone)]
struct Enrollment {
    id: uuid::Uuid,
    token: Zeroizing<String>,
}

#[derive(Clone)]
struct PasskeyPreparation {
    ceremony: Zeroizing<String>,
    options: Value,
}

#[component]
pub fn RegistrationPanel(chinese: RwSignal<bool>) -> impl IntoView {
    let username = RwSignal::new(String::new());
    let invite = RwSignal::new(String::new());
    let password = RwSignal::new(String::new());
    let confirm_password = RwSignal::new(String::new());
    let code = RwSignal::new(String::new());
    let secret = RwSignal::new(String::new());
    let pending = RwSignal::new(false);
    let enrolled = RwSignal::new(false);
    let has_account = RwSignal::new(false);
    let passkey_ready = RwSignal::new(false);
    let passkey: StoredValue<Option<PasskeyPreparation>, LocalStorage> =
        StoredValue::new_local(None);
    let message = RwSignal::new(String::new());
    let enrollment: StoredValue<Option<Enrollment>, LocalStorage> = StoredValue::new_local(None);
    view! {
      <details class="skills">
        <summary>{move || if chinese.get() { "邀请码注册（实验性）" } else { "Invite registration (experimental)" }}</summary>
        <p class="subtle">{move || if chinese.get() { "注册后必须在 10 分钟内完成二次验证。刷新或关闭页面会丢失绑定令牌，可能需要管理员重新发放邀请码。服务器尚未部署，不可用于真实账户。" } else { "Complete the second factor within 10 minutes. Refreshing or closing loses the enrollment token and may require a new invite from the operator. The server is not deployed; do not use real accounts." }}</p>
        <input aria-label="New username" placeholder="Username" autocomplete="username" prop:value=move || username.get() on:input=move |ev| username.set(event_target_value(&ev)) disabled=move || pending.get() || has_account.get()/>
        <input aria-label="Invite code" type="password" placeholder="Invite" autocomplete="off" prop:value=move || invite.get() on:input=move |ev| invite.set(event_target_value(&ev)) disabled=move || pending.get() || has_account.get()/>
        <input aria-label="New password" type="password" placeholder="New password" autocomplete="new-password" prop:value=move || password.get() on:input=move |ev| password.set(event_target_value(&ev)) disabled=move || pending.get() || has_account.get()/>
        <input aria-label="Confirm password" type="password" placeholder="Confirm password" autocomplete="new-password" prop:value=move || confirm_password.get() on:input=move |ev| confirm_password.set(event_target_value(&ev)) disabled=move || pending.get() || has_account.get()/>
        <button disabled=move || pending.get() || has_account.get() on:click=move |_| {
            if browser().is_err() { password.set(String::new()); confirm_password.set(String::new()); invite.set(String::new()); message.set("需要 https://chat.apich.org 安全上下文 / Requires the secure production origin".into()); return; }
            let user = username.get_untracked();
            let invitation = Zeroizing::new(invite.get_untracked());
            let secret_password = Zeroizing::new(password.get_untracked());
            let confirmation = Zeroizing::new(confirm_password.get_untracked());
            invite.set(String::new()); password.set(String::new()); confirm_password.set(String::new());
            if !(3..=32).contains(&user.len()) || !user.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-') || invitation.is_empty() || invitation.len() > 4096 || secret_password.len() > 1024 || secret_password.as_str() != confirmation.as_str() || !(15..=256).contains(&secret_password.chars().count()) {
                message.set("请检查邀请码、用户名及两次输入的强密码 / Check invite, username, and matching strong passwords".into()); return;
            }
            pending.set(true); message.set(String::new());
            spawn_local(async move {
                let result = async {
                    let response = request("POST", "/api/register", Some(&json!({"invite":invitation.as_str(),"username":user,"password":secret_password.as_str()})), None).await?.ok_or(())?;
                    Ok::<_, ()>(Enrollment { id: uuid::Uuid::parse_str(field(&response,"user_id")?).map_err(|_| ())?, token: Zeroizing::new(field(&response,"enrollment_token")?.to_owned()) })
                }.await;
                match result { Ok(value) => { enrollment.set_value(Some(value)); has_account.set(true); message.set("账户待激活，请立即绑定 TOTP 或 Passkey / Account pending; enroll TOTP or a passkey now".into()); }, Err(()) => message.set("注册失败或结果未知；邀请码可能已被使用 / Registration failed or result unknown; the invite may have been used".into()) }
                pending.set(false);
            });
        }>{move || if chinese.get() { "1. 使用邀请码注册" } else { "1. Register with invite" }}</button>
        <button disabled=move || pending.get() || !has_account.get() || enrolled.get() on:click=move |_| {
            let Some(current) = enrollment.get_value() else { return; };
            secret.set(String::new()); code.set(String::new()); pending.set(true); message.set(String::new());
            spawn_local(async move {
                let result = async {
                    let response = request("POST", "/api/mfa/totp/start", Some(&json!({"user_id":current.id,"enrollment_token":current.token.as_str()})), None).await?.ok_or(())?;
                    if field(&response,"algorithm")? != "SHA512" || response.get("digits").and_then(|v| v.as_u64()) != Some(8) || response.get("period").and_then(|v| v.as_u64()) != Some(30) { return Err(()); }
                    let value = field(&response,"secret_base32")?;
                    if value.len() > 256 || !value.bytes().all(|b| b.is_ascii_uppercase() || (b'2'..=b'7').contains(&b)) { return Err(()); }
                    Ok::<_, ()>(value.to_owned())
                }.await;
                match result { Ok(value) => { secret.set(value); message.set("将密钥输入认证器，设置 SHA-512、8 位、30 秒；重新生成会替换旧密钥 / Enter the secret in your authenticator: SHA-512, 8 digits, 30 seconds; regenerating replaces the previous secret".into()); }, Err(()) => message.set("绑定准备失败或结果未知；可重新生成密钥 / Enrollment preparation failed or result unknown; generate a new secret".into()) }
                pending.set(false);
            });
        }>{move || if chinese.get() { "2. 生成 TOTP 密钥" } else { "2. Generate TOTP secret" }}</button>
        <p class="subtle">{move || if secret.get().is_empty() { String::new() } else { format!("TOTP secret: {}", secret.get()) }}</p>
        <div aria-label="TOTP enrollment QR" inner_html=move || {
            let value = Zeroizing::new(secret.get());
            enrollment.get_value().and_then(|current| chat_core::enrollment_qr::EnrollmentQr::new(current.id, &value)).map(|qr| qr.svg()).unwrap_or_default()
        }></div>
        <p class="subtle">{move || if secret.get().is_empty() { "" } else if chinese.get() { "二维码包含密钥；认证器必须支持 SHA-512、8 位和 30 秒。" } else { "The QR code contains the secret; the authenticator must support SHA-512, 8 digits, and 30 seconds." }}</p>
        <input aria-label="Enrollment TOTP code" placeholder="8-digit TOTP" inputmode="numeric" autocomplete="one-time-code" maxlength="8" prop:value=move || code.get() on:input=move |ev| code.set(event_target_value(&ev)) disabled=move || pending.get() || secret.get().is_empty() || enrolled.get()/>
        <button disabled=move || pending.get() || secret.get().is_empty() || enrolled.get() on:click=move |_| {
            let digits = Zeroizing::new(code.get_untracked()); code.set(String::new());
            if !crate::passkey_options::valid_totp(&digits) { message.set("请输入 8 位数字验证码 / Enter an 8-digit code".into()); return; }
            let Some(current) = enrollment.get_value() else { return; };
            pending.set(true); message.set(String::new());
            spawn_local(async move {
                let result = request("POST", "/api/mfa/totp/confirm", Some(&json!({"user_id":current.id,"enrollment_token":current.token.as_str(),"code":digits.as_str()})), None).await;
                match result { Ok(None) => { enrollment.set_value(None); passkey.set_value(None); passkey_ready.set(false); secret.set(String::new()); enrolled.set(true); message.set("账户已激活。请等待下一组验证码再登录 / Account activated. Wait for the next code before signing in".into()); }, _ => message.set("验证失败或结果未知；账户可能已激活，可尝试登录 / Verification failed or result unknown; account may be active, try signing in".into()) }
                pending.set(false);
            });
        }>{move || if chinese.get() { "3. 验证并激活" } else { "3. Verify and activate" }}</button>
        <button disabled=move || pending.get() || !has_account.get() || enrolled.get() on:click=move |_| {
            let Some(current) = enrollment.get_value() else { return; };
            passkey.set_value(None); passkey_ready.set(false); pending.set(true); message.set(String::new());
            spawn_local(async move {
                let result = async {
                    let response = request("POST", "/api/mfa/passkey/start", Some(&json!({"user_id":current.id,"enrollment_token":current.token.as_str()})), None).await?.ok_or(())?;
                    let options = response.get("options").cloned().ok_or(())?;
                    crate::passkey_options::creation_public_key(&options)?;
                    Ok::<_, ()>(PasskeyPreparation { ceremony: Zeroizing::new(field(&response,"ceremony")?.to_owned()), options })
                }.await;
                match result { Ok(value) => { passkey.set_value(Some(value)); passkey_ready.set(true); message.set("请点击创建 Passkey / Continue to create your passkey".into()); }, Err(()) => message.set("无法准备 Passkey / Unable to prepare passkey".into()) }
                pending.set(false);
            });
        }>{move || if chinese.get() { "2. 准备 Passkey" } else { "2. Prepare passkey" }}</button>
        <button disabled=move || pending.get() || !passkey_ready.get() || enrolled.get() on:click=move |_| {
            let Some(current) = enrollment.get_value() else { return; };
            let Some(prepared) = passkey.get_value() else { return; };
            passkey.set_value(None); passkey_ready.set(false); pending.set(true); message.set(String::new());
            spawn_local(async move {
                let result = async {
                    let credential = create_credential(&prepared.options).await?;
                    let response = request("POST", "/api/mfa/passkey/finish", Some(&json!({"user_id":current.id,"enrollment_token":current.token.as_str(),"ceremony":prepared.ceremony.as_str(),"credential":credential,"label":"Web browser"})), None).await?.ok_or(())?;
                    uuid::Uuid::parse_str(field(&response,"id")?).map_err(|_| ())?;
                    Ok::<_, ()>(())
                }.await;
                match result { Ok(()) => { enrollment.set_value(None); secret.set(String::new()); code.set(String::new()); enrolled.set(true); message.set("Passkey 已绑定，账户已激活；此前生成但未验证的 TOTP 密钥已失效 / Passkey enrolled; account activated. Any unverified TOTP secret is invalid".into()); }, Err(()) => message.set("绑定失败或结果未知；Passkey 可能已在设备创建、账户可能已激活。请尝试登录或重新准备 / Enrollment failed or result unknown; the passkey may exist and the account may be active. Try signing in or prepare again".into()) }
                pending.set(false);
            });
        }>{move || if chinese.get() { "3. 创建并绑定 Passkey" } else { "3. Create and enroll passkey" }}</button>
        <p role="status">{move || message.get()}</p>
      </details>
    }
}
