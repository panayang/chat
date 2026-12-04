//! Checked response handling for the experimental server generation flow.
use serde_json::Value;
use uuid::Uuid;

pub(crate) fn parse_response(value: &Value, request: Uuid, reservation: i64) -> Result<String, ()> {
    if value
        .get("request_id")
        .and_then(Value::as_str)
        .and_then(|v| Uuid::parse_str(v).ok())
        != Some(request)
        || !matches!(
            value.get("settlement").and_then(Value::as_str),
            Some("auto" | "manual")
        )
        || value.get("reserved_microusd").and_then(Value::as_i64) != Some(reservation)
    {
        return Err(());
    }
    match value.get("actual_microusd") {
        None | Some(Value::Null) => {}
        Some(Value::Number(n)) if n.as_i64().is_some_and(|v| v >= 0) => {}
        _ => return Err(()),
    }
    let mut text = value
        .get("text")
        .and_then(Value::as_str)
        .ok_or(())?
        .to_owned();
    match value.get("refusal") {
        Some(Value::Null) => {}
        Some(Value::String(refusal)) => {
            if !text.is_empty() && !refusal.is_empty() {
                text.push_str("\n\n");
            }
            text.push_str(refusal);
        }
        _ => return Err(()),
    }
    if value.get("incomplete").and_then(Value::as_bool).ok_or(())? {
        text.push_str("\n\n[回复被截断 / Response incomplete]");
    }
    if text.trim().is_empty() || text.len() > 256 * 1024 {
        return Err(());
    }
    Ok(text)
}

#[cfg(target_arch = "wasm32")]
mod ui {
    use super::*;
    use crate::{
        images::Images,
        passkey::{Session, request},
        server_models::{Quote, parse_quotes},
    };
    use chat_core::{
        AnswerLanguage,
        conversation::{Content, Conversation, MemoryPolicy, Role, SkillSnapshot},
        cursor::ConversationCursor,
        skills::SkillLibrary,
    };
    use leptos::{prelude::*, reactive::owner::LocalStorage};
    use serde_json::json;
    use wasm_bindgen_futures::spawn_local;
    use zeroize::Zeroizing;

    #[wasm_bindgen::prelude::wasm_bindgen(inline_js = r#"
export async function uploadServerImages(token, meta, bundle) {
  if (!isSecureContext || (location.origin !== 'https://chat.apich.org' && !/^https?:\/\/(localhost|127\.0\.0\.1)(:\d+)?$/.test(location.origin)) || meta.length > 65536 || bundle.length > 16*1024*1024) throw Error('invalid');
  const metadata=new TextEncoder().encode(meta); if(metadata.length>65536) throw Error('metadata');
  const bytes=new Uint8Array(12+metadata.length+bundle.length); bytes.set(new TextEncoder().encode('CHATIMG1')); new DataView(bytes.buffer).setUint32(8,metadata.length,true); bytes.set(metadata,12); bytes.set(bundle,12+metadata.length);
  const controller=new AbortController(); const timer=setTimeout(()=>controller.abort(),600000);
  try { const response=await fetch('/api/generate/images',{method:'POST',headers:{Authorization:`Bearer ${token}`,'Content-Type':'application/octet-stream'},body:bytes,signal:controller.signal,mode:'same-origin',credentials:'omit',cache:'no-store',redirect:'error',referrerPolicy:'no-referrer'}); if(!response.ok || !response.body) throw Error('request'); const reader=response.body.getReader(), chunks=[]; let size=0; for(;;) { const {done,value}=await reader.read(); if(done) break; size+=value.byteLength; if(size>512*1024) { await reader.cancel(); throw Error('response'); } chunks.push(value); } const result=new Uint8Array(size);let offset=0;for(const chunk of chunks){result.set(chunk,offset);offset+=chunk.length;}return new TextDecoder('utf-8',{fatal:true}).decode(result); }
  finally { bytes.fill(0); clearTimeout(timer); }
}
"#)]
    extern "C" {
        #[wasm_bindgen::prelude::wasm_bindgen(catch, js_name = uploadServerImages)]
        async fn upload_server_images(
            token: &str,
            meta: &str,
            bundle: js_sys::Uint8Array,
        ) -> Result<String, wasm_bindgen::JsValue>;
    }
    #[derive(Clone)]
    struct Prepared {
        owner: Uuid,
        conversation: Uuid,
        leaf: Uuid,
        branch: String,
        quote: Quote,
        language: AnswerLanguage,
        skill: Option<String>,
        bundle: Option<std::sync::Arc<Zeroizing<Vec<u8>>>>,
    }

    fn current_branch_matches(
        tree: &Conversation,
        selected: Option<Uuid>,
        language: AnswerLanguage,
        data: &Prepared,
        images: &Images,
    ) -> bool {
        tree.id == data.conversation
            && selected == Some(data.leaf)
            && language == data.language
            && tree
                .branch_snapshot(data.leaf)
                .ok()
                .and_then(|b| {
                    b.without_skills()
                        .without_memory_permissions()
                        .to_json()
                        .ok()
                })
                .as_deref()
                == Some(data.branch.as_str())
            && data.bundle.as_ref().is_none_or(|expected| {
                tree.branch_snapshot(data.leaf)
                    .ok()
                    .map(|b| b.without_skills().without_memory_permissions())
                    .and_then(|b| images.bundle(&b).ok())
                    .and_then(|b| b.encode().ok())
                    .is_some_and(|bytes| bytes.as_slice() == expected.as_slice())
            })
            && tree
                .get(data.leaf)
                .and_then(|m| m.skill.as_ref())
                .map(|s| s.prompt.as_str())
                == data.skill.as_deref()
    }

    #[component]
    pub(crate) fn ServerGeneration(
        chinese: RwSignal<bool>,
        signed_in: RwSignal<bool>,
        session: StoredValue<Option<Session>, LocalStorage>,
        conversation: RwSignal<Conversation>,
        cursor: RwSignal<ConversationCursor>,
        pending: RwSignal<bool>,
        editing: RwSignal<Option<Uuid>>,
        image_job: RwSignal<Option<Uuid>>,
        answer_language: RwSignal<AnswerLanguage>,
        skills: RwSignal<SkillLibrary>,
        skill_selected: RwSignal<String>,
        images: RwSignal<Images>,
        on_image: Callback<web_sys::Event>,
    ) -> impl IntoView {
        let prompt = RwSignal::new(String::new());
        let busy = RwSignal::new(false);
        let status = RwSignal::new(String::new());
        let quotes = RwSignal::new(Vec::<Quote>::new());
        let quote_owner = RwSignal::new(None::<Uuid>);
        let usage = RwSignal::new(String::new());
        let prepared = RwSignal::new(None::<Prepared>);
        let streaming = RwSignal::new(true);
        let stream_active = RwSignal::new(false);
        let preview = RwSignal::new(None::<(String, String, bool)>);
        let stream_controller: StoredValue<Option<web_sys::AbortController>, LocalStorage> =
            StoredValue::new_local(None);
        Effect::new(move |_| {
            if !signed_in.get() {
                stream_controller.update_value(|c| {
                    if let Some(c) = c.take() {
                        c.abort();
                    }
                });
                preview.set(None);
                stream_active.set(false);
                prepared.set(None);
                quotes.set(Vec::new());
                quote_owner.set(None);
                usage.set(String::new());
                prompt.set(String::new());
                status.set(String::new());
            }
        });
        view! {
            <section class="panel-card">
                <h3 class="panel-title">{move || if chinese.get() { "服务器文本聊天" } else { "Server text chat" }}</h3>
                <p class="subtle">{move || if chinese.get() { "仅发送所选分支、其中的图片和所选 skill；图片使用非流式请求，不发送其他分支或记忆。发送可能计费，预留需人工结算，未知结果不得假定免费。空输入可准备重试当前用户消息。" } else { "Sends the selected branch, its images and skill, not other branches or memory. Images use a non-streaming request. Requests may incur charges and reservations require manual reconciliation. An unknown outcome is not free. Leave empty to retry the current user message." }}</p>
                <button disabled=move || !signed_in.get() || busy.get() || pending.get() || editing.get().is_some() || image_job.get().is_some() on:click=move |_| {
                    let Some(current) = session.get_value() else { return; };
                    busy.set(true); prepared.set(None); quotes.set(Vec::new()); quote_owner.set(None); usage.set(String::new()); status.set(String::new());
                    spawn_local(async move {
                        let result = async { let response = request("GET", "/api/models", None, Some(current.token.as_str())).await?.ok_or(())?; parse_quotes(&response) }.await;
                        if session.with_value(|s| s.as_ref().is_some_and(|s| s.id == current.id)) {
                            match result { Ok(value) => { if let Some(first) = value.first() { usage.set(first.usage.clone()); } quotes.set(value); quote_owner.set(Some(current.id)); }, Err(()) => status.set("无法获取报价 / Unable to load quotations".into()) }
                        }
                        busy.set(false);
                    });
                }>{move || if chinese.get() { "1. 获取用途和报价" } else { "1. Load usages and quotations" }}</button>
                <select aria-label="Server usage" disabled=move || busy.get() || pending.get() || editing.get().is_some() || image_job.get().is_some() prop:value=move || usage.get() on:change=move |ev| { usage.set(event_target_value(&ev)); prepared.set(None); }>
                    {move || quotes.get().into_iter().map(|q| view! { <option value=q.usage.clone()>{format!("{} · {} ({}) · {} µUSD", q.usage, q.name, q.model_id, q.reservation_microusd)}</option> }).collect_view()}
                </select>
                <label><input type="checkbox" prop:checked=move || streaming.get() on:change=move |ev| streaming.set(event_target_checked(&ev)) disabled=move || busy.get() || pending.get()/>{move || if chinese.get() { "流式预览" } else { "Streaming preview" }}</label>
                <label>{move || if chinese.get() { "添加图片" } else { "Add image" }}<input aria-label="Server image" type="file" accept="image/png,image/jpeg,image/webp,image/gif" disabled=move || busy.get() || pending.get() || image_job.get().is_some() on:change=move |ev| on_image.run(ev)/></label>
                {move || images.with(|v| v.pending()).into_iter().map(|(_,name)| view! { <p class="subtle">{name}</p> }).collect_view()}
                <textarea aria-label="Server message" prop:value=move || prompt.get() on:input=move |ev| { prompt.set(event_target_value(&ev)); prepared.set(None); } disabled=move || busy.get() || pending.get() || editing.get().is_some() || image_job.get().is_some()/>
                <button disabled=move || !signed_in.get() || busy.get() || pending.get() || editing.get().is_some() || image_job.get().is_some() on:click=move |_| {
                    let Some(current) = session.get_value() else { return; };
                    if quote_owner.get_untracked() != Some(current.id) { status.set("请先获取报价 / Load quotations first".into()); return; }
                    let Some(quote) = quotes.get_untracked().into_iter().find(|q| q.usage == usage.get_untracked()) else { status.set("请选择用途 / Select a usage".into()); return; };
                    let text = prompt.get_untracked();
                    let attachments = images.with_untracked(|v| v.content());
                    if !attachments.is_empty() && !quote.accepts_images { status.set("该用途不支持图片 / This usage does not support images".into()); return; }
                    let leaf = if text.trim().is_empty() && attachments.is_empty() {
                        cursor.with_untracked(|c| c.leaf()).filter(|id| conversation.with_untracked(|tree| tree.get(*id).is_some_and(|m| m.role == Role::User)))
                    } else {
                        let parent = cursor.with_untracked(|c| c.leaf());
                        let name = skill_selected.get_untracked();
                        let skill = if name.is_empty() { None } else { match skills.with_untracked(|s| s.skills.get(&name).cloned()) { Some(prompt) => Some(SkillSnapshot { name, prompt }), None => { status.set("所选 skill 无效 / Invalid skill".into()); return; } } };
                        let mut content = if text.trim().is_empty() { Vec::new() } else { vec![Content::Text { text: text.clone() }] }; content.extend(attachments);
                        let created = conversation.try_update(|tree| tree.append_with_skill(parent, Role::User, content, MemoryPolicy { read: false, write: false }, skill)).and_then(Result::ok);
                        if let Some(id) = created { conversation.with_untracked(|tree| { cursor.update(|c| { let _ = c.focus(tree, id); }); images.update(|v| v.finish_new(tree)); }); prompt.set(String::new()); }
                        created
                    };
                    let Some(leaf) = leaf else { status.set("请输入消息或选择待重试的用户消息 / Enter a message or select a user message to retry".into()); return; };
                    let tree = conversation.get_untracked();
                    let skill = tree.get(leaf).and_then(|m| m.skill.as_ref()).map(|s| s.prompt.clone());
                    let language = answer_language.get_untracked();
                    let branch = match tree.branch_snapshot(leaf) { Ok(v) => v, Err(_) => { status.set("无法读取对话分支 / Invalid conversation branch".into()); return; } };
                    let branch = branch.without_skills().without_memory_permissions();
                    let has_images = branch.attachments().next().is_some();
                    if has_images && !quote.accepts_images { status.set("该用途不支持图片 / This usage does not support images".into()); return; }
                    let bundle = if has_images { match images.with_untracked(|v| v.bundle(&branch)).and_then(|b| b.encode()) { Ok(bytes) => Some(std::sync::Arc::new(bytes)), Err(_) => { status.set("图片不可用 / Images unavailable".into()); return; } } } else { None };
                    let Ok(encoded) = branch.to_json() else { status.set("无法序列化对话 / Unable to serialize conversation".into()); return; };
                    if encoded.len() > 100 * 1024 || chat_core::skills::compose_instructions(language, skill.as_deref()).is_err() { status.set("分支或 skill 超过限制 / Branch or skill exceeds limits".into()); return; }
                    prepared.set(Some(Prepared { owner: current.id, conversation: tree.id, leaf, branch: encoded, quote, language, skill, bundle }));
                    status.set("请检查所选分支、用途和预留金额后确认发送 / Review the selected branch, usage and reservation before sending".into());
                }>{move || if chinese.get() { "2. 准备并检查分支" } else { "2. Prepare and review branch" }}</button>
                {move || prepared.get().filter(|p| signed_in.get() && session.with_value(|s| s.as_ref().is_some_and(|s| s.id == p.owner))).map(|p| view! { <p>{format!("{} · {} ({}) · {} µUSD · {}", p.quote.usage, p.quote.name, p.quote.model_id, p.quote.reservation_microusd, p.leaf)}</p> })}
                <button disabled=move || !signed_in.get() || busy.get() || pending.get() || editing.get().is_some() || image_job.get().is_some() || prepared.get().is_none() on:click=move |_| {
                    let Some(current) = session.get_value() else { return; };
                    let Some(data) = prepared.get_untracked() else { return; };
                    let tree = conversation.get_untracked();
                    let same_branch = images.with_untracked(|v| current_branch_matches(&tree, cursor.with_untracked(|c| c.leaf()), answer_language.get_untracked(), &data, v));
                    if current.id != data.owner || !same_branch { prepared.set(None); status.set("会话、分支或语言已改变，请重新准备 / Session, branch or language changed; prepare again".into()); return; }
                    let use_stream = streaming.get_untracked();
                    preview.set(None); prepared.set(None); busy.set(true); pending.set(true); status.set("正在检查并发送，可能产生费用 / Checking and sending; charges may apply".into());
                    let request_id = Uuid::new_v4();
                    spawn_local(async move {
                        let result = async {
                            let path = format!("/api/generation/pending/{}/{}", data.conversation, data.leaf);
                            let check = request("GET", &path, None, Some(current.token.as_str())).await?.ok_or(())?;
                            if !check.get("request_id").is_some_and(Value::is_null) { return Err(()); }
                            if !session.with_value(|s| s.as_ref().is_some_and(|s| s.id == data.owner)) || !conversation.with_untracked(|t| images.with_untracked(|v| current_branch_matches(t, cursor.with_untracked(|c| c.leaf()), answer_language.get_untracked(), &data, v))) { return Err(()); }
                            let branch: Value = serde_json::from_str(&data.branch).map_err(|_| ())?;
                            let body = json!({"usage":data.quote.usage,"request_id":request_id,"leaf":data.leaf,"conversation":branch,"answer_language":data.language,"skill_prompt":data.skill,"expected_model_id":data.quote.model_id,"expected_quote_id":data.quote.quote_id,"expected_reservation_microusd":data.quote.reservation_microusd});
                            if Zeroizing::new(body.to_string()).len() > 128 * 1024 { return Err(()); }
                            if let Some(bundle) = &data.bundle {
                                let meta = json!({"usage":data.quote.usage,"request_id":request_id,"leaf":data.leaf,"answer_language":data.language,"skill_prompt":data.skill,"expected_model_id":data.quote.model_id,"expected_quote_id":data.quote.quote_id,"expected_reservation_microusd":data.quote.reservation_microusd});
                                let meta=Zeroizing::new(meta.to_string());
                                let response=upload_server_images(current.token.as_str(), &meta, js_sys::Uint8Array::from(bundle.as_slice())).await.map_err(|_| ())?;
                                let response: Value=serde_json::from_str(&response).map_err(|_| ())?;
                                parse_response(&response, request_id, data.quote.reservation_microusd)
                            } else if use_stream {
                                let controller=web_sys::AbortController::new().map_err(|_| ())?;
                                stream_controller.set_value(Some(controller.clone())); stream_active.set(true);
                                preview.set(Some((String::new(),String::new(),false)));
                                crate::server_stream::generate(&body,current.token.as_str(),request_id,data.quote.reservation_microusd,controller,|kind,fragment| {
                                    if !session.with_value(|s| s.as_ref().is_some_and(|s| s.id==data.owner)) || conversation.with_untracked(|t| t.id)!=data.conversation || cursor.with_untracked(|c| c.leaf())!=Some(data.leaf) { return; }
                                    preview.update(|value| { if let Some((text,refusal,truncated))=value {
                                        if text.len().saturating_add(refusal.len()).saturating_add(fragment.len())>256*1024 { *truncated=true; }
                                        else { match kind { crate::server_stream::Delta::Text=>text.push_str(fragment), crate::server_stream::Delta::Refusal=>refusal.push_str(fragment) } }
                                    } });
                                }).await
                            } else {
                                let response = request("POST", "/api/generate", Some(&body), Some(current.token.as_str())).await?.ok_or(())?;
                                parse_response(&response, request_id, data.quote.reservation_microusd)
                            }
                        }.await;
                        stream_controller.set_value(None); stream_active.set(false); preview.set(None);
                        let same = session.with_value(|s| s.as_ref().is_some_and(|s| s.id == data.owner)) && conversation.with_untracked(|t| images.with_untracked(|v| current_branch_matches(t, cursor.with_untracked(|c| c.leaf()), answer_language.get_untracked(), &data, v)));
                        if session.with_value(|s| s.as_ref().is_some_and(|s| s.id == data.owner)) { match result {
                            Ok(text) if same => {
                                let created = conversation.try_update(|tree| tree.append(Some(data.leaf), Role::Assistant, vec![Content::Text { text }], MemoryPolicy { read: false, write: false })).and_then(Result::ok);
                                if let Some(id) = created { conversation.with_untracked(|tree| cursor.update(|c| { let _ = c.focus(tree, id); })); status.set("完成；预留需人工结算 / Complete; reservation requires manual reconciliation".into()); } else { status.set("回复未保存；预留仍需核账 / Reply not saved; reservation still requires reconciliation".into()); }
                            },
                            Ok(_) => status.set("会话或对话已改变，回复未保存；预留仍需核账 / Session or conversation changed; reply discarded and reservation requires reconciliation".into()),
                            Err(()) => status.set("未发送、失败或结果未知；请检查未结算请求后再试 / Not sent, failed or outcome unknown; inspect pending reservations before retrying".into()),
                        } }
                        pending.set(false); busy.set(false);
                    });
                }>{move || if chinese.get() { "3. 确认发送" } else { "3. Confirm and send" }}</button>
                <button disabled=move || !stream_active.get() on:click=move |_| { stream_controller.update_value(|c| { if let Some(c)=c.as_ref() { c.abort(); } }); status.set("已停止等待；供应商可能继续并计费 / Stopped waiting; the provider may continue and charge".into()); }>{move || if chinese.get() { "停止等待服务器流" } else { "Stop waiting for server stream" }}</button>
                {move || preview.get().map(|(text,refusal,truncated)| view! { <div aria-live="polite"><p>{move || if chinese.get() { "临时预览，等待完整终态 / Provisional preview" } else { "Provisional preview; waiting for a complete terminal response" }}</p><pre>{text}{refusal}</pre>{truncated.then(|| view! { <p>"Preview truncated"</p> })}</div> })}
                <p role="status">{move || status.get()}</p>
            </section>
        }
    }
}
#[cfg(target_arch = "wasm32")]
pub(crate) use ui::ServerGeneration;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn response_must_match_request_and_reservation() {
        let id = Uuid::new_v4();
        let valid = json!({"request_id":id,"settlement":"manual","reserved_microusd":42,"text":"answer","refusal":null,"incomplete":false});
        assert_eq!(parse_response(&valid, id, 42).unwrap(), "answer");
        let mut auto_valid = valid.clone();
        auto_valid["settlement"] = json!("auto");
        auto_valid["actual_microusd"] = json!(19);
        assert_eq!(parse_response(&auto_valid, id, 42).unwrap(), "answer");
        let mut bad_actual = auto_valid.clone();
        bad_actual["actual_microusd"] = json!(-1);
        assert!(parse_response(&bad_actual, id, 42).is_err());
        assert!(parse_response(&valid, Uuid::new_v4(), 42).is_err());
        assert!(parse_response(&valid, id, 43).is_err());
        for (key, value) in [
            ("text", json!(null)),
            ("refusal", json!(4)),
            ("incomplete", json!(null)),
            ("settlement", json!("automatic")),
        ] {
            let mut bad = valid.clone();
            bad[key] = value;
            assert!(parse_response(&bad, id, 42).is_err());
        }
    }
}
