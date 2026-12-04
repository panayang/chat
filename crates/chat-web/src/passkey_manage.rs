//! Session-bound, freshly verified passkey management.
use serde_json::Value;
use std::collections::BTreeSet;
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq)]
struct KeyInfo {
    id: Uuid,
    label: String,
    created: i64,
}
fn parse_keys(value: &Value) -> Result<Vec<KeyInfo>, ()> {
    let rows = value
        .get("passkeys")
        .and_then(Value::as_array)
        .filter(|v| v.len() <= 32)
        .ok_or(())?;
    let mut ids = BTreeSet::new();
    rows.iter()
        .map(|row| {
            let id = Uuid::parse_str(row.get("id").and_then(Value::as_str).ok_or(())?)
                .map_err(|_| ())?;
            if !ids.insert(id) {
                return Err(());
            }
            let label = row
                .get("label")
                .and_then(Value::as_str)
                .filter(|s| {
                    !s.trim().is_empty() && s.len() <= 100 && !s.chars().any(char::is_control)
                })
                .ok_or(())?
                .to_owned();
            let created = row
                .get("created_unix")
                .and_then(Value::as_i64)
                .filter(|v| *v >= 0)
                .ok_or(())?;
            Ok(KeyInfo { id, label, created })
        })
        .collect()
}

#[cfg(target_arch = "wasm32")]
mod ui {
    use super::*;
    use crate::{
        passkey::{Session, assertion, create_credential, field, request},
        passkey_options,
    };
    use leptos::{prelude::*, reactive::owner::LocalStorage};
    use serde_json::json;
    use wasm_bindgen_futures::spawn_local;
    use zeroize::Zeroizing;

    #[derive(Clone)]
    struct Ceremony {
        owner: Uuid,
        handle: Zeroizing<String>,
        options: Value,
    }
    #[derive(Clone)]
    struct Registration {
        owner: Uuid,
        handle: Zeroizing<String>,
        options: Value,
        grant: Option<Zeroizing<String>>,
        label: String,
    }
    #[derive(Clone)]
    struct Revocation {
        owner: Uuid,
        target: Uuid,
        handle: Zeroizing<String>,
        options: Value,
    }
    fn challenge(value: &Value, owner: Uuid) -> Result<Ceremony, ()> {
        let options = value.get("options").cloned().ok_or(())?;
        passkey_options::public_key(&options)?;
        Ok(Ceremony {
            owner,
            handle: Zeroizing::new(field(value, "ceremony")?.to_owned()),
            options,
        })
    }

    #[component]
    pub(crate) fn PasskeyManage(
        chinese: RwSignal<bool>,
        signed_in: RwSignal<bool>,
        session: StoredValue<Option<Session>, LocalStorage>,
    ) -> impl IntoView {
        let busy = RwSignal::new(false);
        let owner = RwSignal::new(None::<Uuid>);
        let keys = RwSignal::new(Vec::<KeyInfo>::new());
        let selected = RwSignal::new(None::<Uuid>);
        let label = RwSignal::new(String::new());
        let totp = RwSignal::new(String::new());
        let verify = RwSignal::new(None::<Ceremony>);
        let registration = RwSignal::new(None::<Registration>);
        let revoke = RwSignal::new(None::<Revocation>);
        let status = RwSignal::new(String::new());
        Effect::new(move |_| {
            if !signed_in.get() {
                verify.set(None);
                registration.set(None);
                revoke.set(None);
                selected.set(None);
                owner.set(None);
                keys.set(Vec::new());
                label.set(String::new());
                status.set(String::new());
                totp.set(String::new());
            }
        });
        view! { <details class="skills">
            <summary>{move || if chinese.get() { "Passkey 管理（实验性）" } else { "Manage passkeys (experimental)" }}</summary>
            <p class="subtle">{move || if chinese.get() { "添加或撤销需再次验证已有 Passkey 或使用新的 TOTP 验证码；验证码不能重复使用。没有其他二次验证方式时服务器会拒绝删除最后一个。撤销不会删除认证器上的凭据。" } else { "Adding or revoking requires a fresh passkey assertion or a new TOTP code; codes cannot be reused. The server rejects removal of the last factor. Revocation does not erase the credential from the authenticator." }}</p>
            <button disabled=move || !signed_in.get() || busy.get() on:click=move |_| {
                let Some(current)=session.get_value() else { return; }; busy.set(true); owner.set(None); keys.set(Vec::new()); selected.set(None); status.set(String::new());
                spawn_local(async move { let result=async { let v=request("GET","/api/passkeys",None,Some(current.token.as_str())).await?.ok_or(())?; parse_keys(&v) }.await;
                    if session.with_value(|s| s.as_ref().is_some_and(|s| s.id==current.id)) { match result { Ok(v)=>{ keys.set(v); owner.set(Some(current.id)); }, Err(())=>status.set("无法获取 Passkey 列表 / Unable to load passkeys".into()) } } busy.set(false); });
            }>{move || if chinese.get() { "刷新 Passkey" } else { "Refresh passkeys" }}</button>
            {move || { let active=signed_in.get() && session.with_value(|s| s.as_ref().is_some_and(|s| Some(s.id)==owner.get())); if active { keys.get().into_iter().map(|key| { let id=key.id; view! { <div><span>{format!("{} · {} · {}",key.label,id,key.created)}</span><button disabled=move || busy.get() on:click=move |_| { selected.set(Some(id)); revoke.set(None); status.set("已选择待撤销 Passkey / Passkey selected for revocation".into()); }>{move || if chinese.get() { "选择撤销" } else { "Select for revocation" }}</button></div> } }).collect_view().into_any() } else { ().into_any() } }}
            {move || selected.get().filter(|_| signed_in.get() && session.with_value(|s| s.as_ref().is_some_and(|s| Some(s.id)==owner.get()))).map(|id| view! { <p>{format!("{} {id}",if chinese.get(){"待撤销："}else{"To revoke:"})}</p> })}
            <button disabled=move || !signed_in.get() || busy.get() || selected.get().is_none() on:click=move |_| {
                let Some(current)=session.get_value() else { return; }; let Some(target)=selected.get_untracked() else { return; };
                if owner.get_untracked()!=Some(current.id) || !keys.with_untracked(|v| v.iter().any(|k| k.id==target)) { return; }
                busy.set(true); revoke.set(None); verify.set(None); registration.set(None); status.set(String::new());
                spawn_local(async move { let result=async { let path=format!("/api/passkeys/{target}/revoke/passkey/start"); let v=request("POST",&path,None,Some(current.token.as_str())).await?.ok_or(())?; challenge(&v,current.id) }.await;
                    if session.with_value(|s| s.as_ref().is_some_and(|s| s.id==current.id)) { match result { Ok(c)=> { revoke.set(Some(Revocation { owner:c.owner,target,handle:c.handle,options:c.options })); status.set("请确认并验证 Passkey 以撤销所选凭据 / Confirm and verify a passkey to revoke the selected credential".into()); }, Err(())=>status.set("无法准备撤销 / Unable to prepare revocation".into()) } } busy.set(false); });
            }>{move || if chinese.get() { "准备撤销 Passkey" } else { "Prepare passkey revocation" }}</button>
            <button disabled=move || !signed_in.get() || busy.get() || revoke.get().is_none() on:click=move |_| {
                let Some(current)=session.get_value() else { return; }; let Some(c)=revoke.get_untracked() else { return; }; if current.id!=c.owner { revoke.set(None); return; }
                revoke.set(None); busy.set(true); status.set(String::new());
                spawn_local(async move { let result=async { let credential=assertion(&c.options).await?; if !session.with_value(|s| s.as_ref().is_some_and(|s| s.id==c.owner)) { return Err(()); } let path=format!("/api/passkeys/{}/revoke/passkey/finish",c.target); match request("POST",&path,Some(&json!({"ceremony":c.handle.as_str(),"credential":credential})),Some(current.token.as_str())).await? { None=>Ok(()),Some(_)=>Err(()) } }.await;
                    if session.with_value(|s| s.as_ref().is_some_and(|s| s.id==current.id)) { selected.set(None); owner.set(None); keys.set(Vec::new()); status.set(if result.is_ok() { "Passkey 已撤销，请刷新列表 / Passkey revoked; refresh the list" } else { "撤销失败或结果未知，请刷新；最后一个验证方式不可撤销 / Revocation failed or result unknown; refresh. The last factor cannot be removed" }.into()); } busy.set(false); });
            }>{move || if chinese.get() { "确认验证并撤销" } else { "Confirm and revoke" }}</button>
            <input aria-label="Passkey management TOTP" type="password" inputmode="numeric" autocomplete="one-time-code" maxlength="8" placeholder="Fresh 8-digit TOTP" prop:value=move || totp.get() on:input=move |ev| totp.set(event_target_value(&ev)) disabled=move || busy.get() || !signed_in.get()/>
            <button disabled=move || !signed_in.get() || busy.get() || selected.get().is_none() on:click=move |_| {
                let code=Zeroizing::new(totp.get_untracked()); totp.set(String::new());
                if !passkey_options::valid_totp(&code) { status.set("请输入新的 8 位验证码 / Enter a fresh 8-digit code".into()); return; }
                let Some(current)=session.get_value() else { return; }; let Some(target)=selected.get_untracked() else { return; };
                if owner.get_untracked()!=Some(current.id) || !keys.with_untracked(|v| v.iter().any(|k| k.id==target)) { return; }
                selected.set(None); revoke.set(None); verify.set(None); registration.set(None); busy.set(true); status.set(String::new());
                spawn_local(async move { let path=format!("/api/passkeys/{target}"); let result=request("DELETE",&path,Some(&json!({"code":code.as_str()})),Some(current.token.as_str())).await;
                    if session.with_value(|s| s.as_ref().is_some_and(|s| s.id==current.id)) { owner.set(None); keys.set(Vec::new()); status.set(if matches!(result, Ok(None)) { "Passkey 已撤销，请刷新列表 / Passkey revoked; refresh the list" } else { "撤销失败或结果未知，请刷新；验证码可能已使用 / Revocation failed or result unknown; refresh. The code may have been used" }.into()); } busy.set(false); });
            }>{move || if chinese.get() { "使用 TOTP 确认撤销" } else { "Confirm revocation with TOTP" }}</button>
            <input aria-label="New passkey label" placeholder="Passkey label" maxlength="100" prop:value=move || label.get() on:input=move |ev| { label.set(event_target_value(&ev)); verify.set(None); registration.set(None); } disabled=move || busy.get() || !signed_in.get()/>
            <button disabled=move || !signed_in.get() || busy.get() on:click=move |_| {
                let code=Zeroizing::new(totp.get_untracked()); totp.set(String::new());
                let name=label.get_untracked();
                if !passkey_options::valid_totp(&code) || name.trim().is_empty() || name.len()>100 || name.chars().any(char::is_control) { status.set("请输入有效名称和新的 8 位验证码 / Enter a valid label and fresh 8-digit code".into()); return; }
                let Some(current)=session.get_value() else { return; };
                verify.set(None); registration.set(None); revoke.set(None); busy.set(true); status.set(String::new());
                spawn_local(async move { let result=async { let v=request("POST","/api/passkeys/register/start",Some(&json!({"code":code.as_str()})),Some(current.token.as_str())).await?.ok_or(())?;
                    let options=v.get("options").cloned().ok_or(())?; passkey_options::creation_public_key(&options)?;
                    Ok::<_, ()>(Registration { owner:current.id,handle:Zeroizing::new(field(&v,"ceremony")?.to_owned()),options,grant:None,label:name }) }.await;
                    if session.with_value(|s| s.as_ref().is_some_and(|s| s.id==current.id)) { match result { Ok(c)=>{ registration.set(Some(c)); status.set("请创建新 Passkey / Create the new passkey".into()); }, Err(())=>status.set("准备失败或结果未知；验证码可能已使用 / Preparation failed or result unknown; the code may have been used".into()) } } busy.set(false); });
            }>{move || if chinese.get() { "使用 TOTP 准备添加" } else { "Prepare addition with TOTP" }}</button>
            <button disabled=move || !signed_in.get() || busy.get() on:click=move |_| {
                let Some(current)=session.get_value() else { return; }; let name=label.get_untracked(); if name.trim().is_empty() || name.len()>100 || name.chars().any(char::is_control) { status.set("请输入有效名称 / Enter a valid label".into()); return; }
                verify.set(None); registration.set(None); revoke.set(None); busy.set(true); status.set(String::new());
                spawn_local(async move { let result=async { let v=request("POST","/api/passkeys/add/passkey/verify/start",None,Some(current.token.as_str())).await?.ok_or(())?; challenge(&v,current.id) }.await;
                    if session.with_value(|s| s.as_ref().is_some_and(|s| s.id==current.id)) { match result { Ok(c)=>{ verify.set(Some(c)); status.set("请验证已有 Passkey / Verify an existing passkey".into()); }, Err(())=>status.set("无法准备验证 / Unable to prepare verification".into()) } } busy.set(false); });
            }>{move || if chinese.get() { "1. 准备添加 Passkey" } else { "1. Prepare passkey addition" }}</button>
            <button disabled=move || !signed_in.get() || busy.get() || verify.get().is_none() on:click=move |_| {
                let Some(current)=session.get_value() else { return; }; let Some(c)=verify.get_untracked() else { return; }; if current.id!=c.owner { verify.set(None); return; } let name=label.get_untracked();
                verify.set(None); busy.set(true); status.set(String::new());
                spawn_local(async move { let result=async { let credential=assertion(&c.options).await?; if !session.with_value(|s| s.as_ref().is_some_and(|s| s.id==c.owner)) { return Err(()); }
                    let v=request("POST","/api/passkeys/add/passkey/verify/finish",Some(&json!({"ceremony":c.handle.as_str(),"credential":credential})),Some(current.token.as_str())).await?.ok_or(())?;
                    let grant=Zeroizing::new(field(&v,"grant")?.to_owned()); let v=request("POST","/api/passkeys/add/passkey/register/start",Some(&json!({"grant":grant.as_str()})),Some(current.token.as_str())).await?.ok_or(())?;
                    let options=v.get("options").cloned().ok_or(())?; passkey_options::creation_public_key(&options)?;
                    Ok::<_, ()>(Registration { owner:current.id,handle:Zeroizing::new(field(&v,"ceremony")?.to_owned()),options,grant:Some(grant),label:name }) }.await;
                    if session.with_value(|s| s.as_ref().is_some_and(|s| s.id==current.id)) { match result { Ok(c)=>{ registration.set(Some(c)); status.set("请创建新 Passkey / Create the new passkey".into()); }, Err(())=>status.set("验证失败或结果未知，请重新开始 / Verification failed or result unknown; start again".into()) } } busy.set(false); });
            }>{move || if chinese.get() { "2. 验证已有 Passkey" } else { "2. Verify existing passkey" }}</button>
            <button disabled=move || !signed_in.get() || busy.get() || registration.get().is_none() on:click=move |_| {
                let Some(current)=session.get_value() else { return; }; let Some(c)=registration.get_untracked() else { return; }; if current.id!=c.owner || label.get_untracked()!=c.label { registration.set(None); return; }
                registration.set(None); busy.set(true); status.set(String::new());
                spawn_local(async move { let result=async { let credential=create_credential(&c.options).await?; if !session.with_value(|s| s.as_ref().is_some_and(|s| s.id==c.owner)) { return Err(()); }
                    let (path,body)=if let Some(grant)=c.grant.as_ref() { ("/api/passkeys/add/passkey/register/finish",json!({"grant":grant.as_str(),"ceremony":c.handle.as_str(),"credential":credential,"label":c.label})) } else { ("/api/passkeys/register/finish",json!({"ceremony":c.handle.as_str(),"credential":credential,"label":c.label})) };
                    let v=request("POST",path,Some(&body),Some(current.token.as_str())).await?.ok_or(())?; Uuid::parse_str(field(&v,"id")?).map_err(|_| ())?; Ok::<_, ()>(()) }.await;
                    if session.with_value(|s| s.as_ref().is_some_and(|s| s.id==current.id)) { owner.set(None); keys.set(Vec::new()); status.set(if result.is_ok() { "Passkey 已添加，请刷新列表 / Passkey added; refresh the list" } else { "添加失败或结果未知；设备可能已创建凭据，请刷新 / Addition failed or result unknown; device may have created a credential, refresh" }.into()); } busy.set(false); });
            }>{move || if chinese.get() { "3. 创建新 Passkey" } else { "3. Create new passkey" }}</button>
            <p role="status">{move || if signed_in.get() { status.get() } else { String::new() }}</p>
        </details> }
    }
}
#[cfg(target_arch = "wasm32")]
pub(crate) use ui::PasskeyManage;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn validates_key_list() {
        let id = Uuid::new_v4();
        let item = json!({"id":id,"label":"Device","created_unix":10});
        assert_eq!(parse_keys(&json!({"passkeys":[item]})).unwrap()[0].id, id);
        assert!(parse_keys(&json!({"passkeys":[item,item]})).is_err());
        let mut bad = item.clone();
        bad["label"] = json!("bad\nname");
        assert!(parse_keys(&json!({"passkeys":[bad]})).is_err());
        assert!(parse_keys(&json!({"passkeys":vec![item;33]})).is_err());
    }
}
