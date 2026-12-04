//! Explicit, version-checked server snapshots. Never accepts temporary chats.
use chat_core::{Storage, conversation::Conversation};
use serde_json::Value;
use uuid::Uuid;

fn can_save(storage: Storage, _tree: &Conversation) -> bool {
    storage == Storage::Synced
}
fn can_share(storage: Storage, tree: &Conversation) -> bool {
    can_save(storage, tree)
}

fn confirmed_revision(value: &Value, expected: Option<i64>) -> Result<i64, ()> {
    let actual = value
        .get("revision")
        .and_then(Value::as_i64)
        .filter(|v| *v >= 0)
        .ok_or(())?;
    let next = match expected {
        None => 0,
        Some(old) => old.checked_add(1).ok_or(())?,
    };
    if actual != next {
        return Err(());
    }
    Ok(actual)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SnapshotInfo {
    id: Uuid,
    revision: i64,
    updated_unix: i64,
}

fn parse_listing(value: &Value) -> Result<Vec<SnapshotInfo>, ()> {
    let rows = value
        .get("conversations")
        .and_then(Value::as_array)
        .filter(|v| v.len() <= 10_000)
        .ok_or(())?;
    let mut ids = std::collections::BTreeSet::new();
    rows.iter()
        .map(|row| {
            let id = Uuid::parse_str(row.get("id").and_then(Value::as_str).ok_or(())?)
                .map_err(|_| ())?;
            if !ids.insert(id) {
                return Err(());
            }
            let revision = row
                .get("revision")
                .and_then(Value::as_i64)
                .filter(|v| *v >= 0)
                .ok_or(())?;
            let updated_unix = row
                .get("updated_unix")
                .and_then(Value::as_i64)
                .filter(|v| *v >= 0)
                .ok_or(())?;
            Ok(SnapshotInfo {
                id,
                revision,
                updated_unix,
            })
        })
        .collect()
}

fn parse_bundle(bytes: &[u8], id: Uuid) -> Result<(Conversation, crate::images::Images), ()> {
    let bundle = chat_local::bundle::Bundle::decode(bytes).map_err(|_| ())?;
    if bundle.conversation().id != id {
        return Err(());
    }
    let (tree, images) = crate::images::Images::from_bundle(bundle).map_err(|_| ())?;
    Ok((tree.without_memory_permissions(), images))
}

#[cfg(target_arch = "wasm32")]
mod ui {
    use super::*;
    use crate::{
        images::Images,
        passkey::{Session, request},
    };
    use chat_core::Storage;
    use leptos::{prelude::*, reactive::owner::LocalStorage};
    use serde_json::json;
    use std::collections::BTreeMap;
    use wasm_bindgen::{JsCast, JsValue};
    use wasm_bindgen_futures::spawn_local;
    use zeroize::Zeroizing;

    #[wasm_bindgen::prelude::wasm_bindgen(inline_js = r#"
async function snapshotRequest(id, token, revision, body) {
  if (!isSecureContext || (location.origin !== 'https://chat.apich.org' && !/^https?:\/\/(localhost|127\.0\.0\.1)(:\d+)?$/.test(location.origin)) || !/^[0-9a-f-]{36}$/.test(id)) throw Error('origin');
  const controller = new AbortController(); const timer = setTimeout(() => controller.abort(), 30000);
  try {
    const headers = {Authorization: `Bearer ${token}`};
    const method = body === null ? 'GET' : 'PUT';
    if (method === 'PUT') { headers['Content-Type'] = 'application/octet-stream'; headers['X-Chat-Expected-Revision'] = revision; }
    const response = await fetch(`/api/conversations/${id}/bundle`, {method, headers, body: body === null ? undefined : body, signal:controller.signal, mode:'same-origin', credentials:'omit', cache:'no-store', redirect:'error', referrerPolicy:'no-referrer'});
    if (!response.ok || !response.body) throw Error('request');
    if (method === 'GET' && response.headers.get('content-type') !== 'application/octet-stream') throw Error('type');
    const reader = response.body.getReader(), chunks=[]; let size=0;
    const max = method === 'GET' ? 16*1024*1024 : 65536;
    for (;;) { const {done,value}=await reader.read(); if (done) break; size+=value.byteLength; if (size>max) { await reader.cancel(); throw Error('size'); } chunks.push(value); }
    const bytes=new Uint8Array(size); let offset=0; for (const chunk of chunks) { bytes.set(chunk,offset); offset+=chunk.byteLength; }
    if (method === 'PUT') return {data:bytes, revision:''};
    const r=response.headers.get('x-chat-revision'); if (!r || !/^(0|[1-9][0-9]*)$/.test(r)) throw Error('revision');
    return {data:bytes, revision:r};
  } finally { clearTimeout(timer); }
}
export function putSnapshot(id, token, revision, bytes) { return snapshotRequest(id, token, revision, bytes); }
export function getSnapshot(id, token) { return snapshotRequest(id, token, '', null); }
"#)]
    extern "C" {
        #[wasm_bindgen::prelude::wasm_bindgen(catch, js_name = putSnapshot)]
        async fn put_snapshot(
            id: &str,
            token: &str,
            revision: &str,
            bytes: js_sys::Uint8Array,
        ) -> Result<JsValue, JsValue>;
        #[wasm_bindgen::prelude::wasm_bindgen(catch, js_name = getSnapshot)]
        async fn get_snapshot(id: &str, token: &str) -> Result<JsValue, JsValue>;
    }
    fn response_bytes(value: &JsValue) -> Result<Zeroizing<Vec<u8>>, ()> {
        let data = js_sys::Reflect::get(value, &"data".into()).map_err(|_| ())?;
        if !data.is_instance_of::<js_sys::Uint8Array>() {
            return Err(());
        }
        let array = js_sys::Uint8Array::new(&data);
        let bytes = Zeroizing::new(array.to_vec());
        array.fill(0, 0, array.length());
        Ok(bytes)
    }
    fn encode_bundle(images: &Images, tree: &Conversation) -> Result<Zeroizing<Vec<u8>>, ()> {
        images.bundle(tree).and_then(|b| b.encode()).map_err(|_| ())
    }
    #[derive(Clone)]
    struct SavedRevision {
        revision: i64,
        tree: Conversation,
    }
    #[derive(Clone)]
    struct PreparedShare {
        session: Uuid,
        tree: Conversation,
        leaf: Option<Uuid>,
        recipient: Option<Uuid>,
        lifetime: i64,
        revision: i64,
    }
    #[derive(Clone)]
    struct Prepared {
        session: Uuid,
        tree: Conversation,
        revision: Option<i64>,
        bytes: std::sync::Arc<Zeroizing<Vec<u8>>>,
    }

    #[derive(Clone)]
    struct LoadPreview {
        session: Uuid,
        source: Conversation,
        source_leaf: Option<Uuid>,
        source_draft: String,
        source_images: Vec<(Uuid, String)>,
        source_bundle: std::sync::Arc<Zeroizing<Vec<u8>>>,
        source_storage: Storage,
        tree: Conversation,
        loaded_images: Images,
        revision: i64,
    }

    #[component]
    pub(crate) fn ServerStorage(
        chinese: RwSignal<bool>,
        signed_in: RwSignal<bool>,
        session: StoredValue<Option<Session>, LocalStorage>,
        conversation: RwSignal<Conversation>,
        storage: RwSignal<Storage>,
        pending: RwSignal<bool>,
        editing: RwSignal<Option<Uuid>>,
        image_job: RwSignal<Option<Uuid>>,
        cursor: RwSignal<chat_core::cursor::ConversationCursor>,
        draft: RwSignal<String>,
        images: RwSignal<Images>,
        on_load: Callback<(Conversation, Images)>,
    ) -> impl IntoView {
        let prepared = RwSignal::new(None::<Prepared>);
        let load_preview = RwSignal::new(None::<LoadPreview>);
        let listing = RwSignal::new(Vec::<SnapshotInfo>::new());
        let listing_owner = RwSignal::new(None::<Uuid>);
        let busy = RwSignal::new(false);
        let status = RwSignal::new(String::new());
        let revisions = StoredValue::new_local(BTreeMap::<(Uuid, Uuid), SavedRevision>::new());
        let share_recipient = RwSignal::new(String::new());
        let share_lifetime = RwSignal::new("86400".to_owned());
        let share_branch = RwSignal::new(false);
        let prepared_share = RwSignal::new(None::<PreparedShare>);
        let share_result = RwSignal::new(None::<(Uuid, Uuid, Zeroizing<String>, bool)>);
        Effect::new(move |_| {
            if !signed_in.get() {
                share_result.set(None);
                prepared_share.set(None);
            }
        });
        view! {
            <section class="panel-card">
                <h3 class="panel-title">{move || if chinese.get() { "服务器快照与分享" } else { "Server snapshots and shares" }}</h3>
                <p class="subtle">{move || if chinese.get() { "仅同步模式可手动保存完整对话树、图片与 skill；服务器持有加密密钥。分享包含所选范围内的图片。切换模式不会删除已有副本；结果未知或版本冲突时不可盲目覆盖。" } else { "Only sync mode can manually save a complete conversation tree, images and skills. The server holds the encryption key. Shares include images in the selected scope. Changing mode does not delete existing copies; do not overwrite blindly after an unknown result or revision conflict." }}</p>
                <button disabled=move || !signed_in.get() || busy.get() || pending.get() || editing.get().is_some() || image_job.get().is_some() || storage.get() != Storage::Synced on:click=move |_| {
                    let Some(current) = session.get_value() else { return; };
                    if storage.get_untracked() != Storage::Synced { return; }
                    let tree = conversation.get_untracked();
                    if !can_save(storage.get_untracked(), &tree) { prepared.set(None); status.set("当前模式或附件不支持服务器保存 / Storage mode or attachments prevent server saving".into()); return; }
                    let Ok(bytes) = images.with_untracked(|v| encode_bundle(v, &tree)) else { prepared.set(None); status.set("对话或附件无效 / Invalid conversation or attachments".into()); return; };
                    let bytes = std::sync::Arc::new(bytes);
                    let revision = revisions.with_value(|r| r.get(&(current.id, tree.id)).map(|v| v.revision));
                    prepared.set(Some(Prepared { session: current.id, tree, revision, bytes }));
                    status.set("检查整个对话树及 skill 后确认保存 / Review the full conversation tree and skills, then confirm".into());
                }>{move || if chinese.get() { "1. 准备服务器快照" } else { "1. Prepare server snapshot" }}</button>
                {move || prepared.get().filter(|p| signed_in.get() && session.with_value(|s| s.as_ref().is_some_and(|s| s.id == p.session))).map(|p| view! { <p>{format!("{} · revision {:?}", p.tree.id, p.revision)}</p> })}
                <button disabled=move || !signed_in.get() || busy.get() || pending.get() || storage.get() != Storage::Synced || prepared.get().is_none() on:click=move |_| {
                    let Some(current) = session.get_value() else { return; };
                    let Some(data) = prepared.get_untracked() else { return; };
                    if current.id != data.session || !can_save(storage.get_untracked(), &data.tree) || conversation.get_untracked() != data.tree || !images.with_untracked(|v| encode_bundle(v, &data.tree).is_ok_and(|bytes| bytes.as_slice() == data.bytes.as_slice())) || editing.get_untracked().is_some() || image_job.get_untracked().is_some() { prepared.set(None); status.set("会话、对话或模式已改变，请重新准备 / Session, chat or mode changed; prepare again".into()); return; }
                    prepared.set(None); pending.set(true); busy.set(true); status.set(String::new());
                    revisions.update_value(|r| { r.remove(&(current.id, data.tree.id)); });
                    spawn_local(async move {
                        let result = async { let expected=data.revision.map_or_else(|| "new".into(), |r| r.to_string()); let value=put_snapshot(&data.tree.id.to_string(), current.token.as_str(), &expected, js_sys::Uint8Array::from(data.bytes.as_slice())).await.map_err(|_| ())?; let bytes=response_bytes(&value)?; let response: Value=serde_json::from_slice(&bytes).map_err(|_| ())?; confirmed_revision(&response,data.revision) }.await;
                        if session.with_value(|s| s.as_ref().is_some_and(|s| s.id == current.id)) {
                            match result { Ok(revision) => { revisions.update_value(|r| { r.insert((current.id, data.tree.id), SavedRevision { revision, tree: data.tree.clone() }); }); status.set("快照已保存 / Snapshot saved".into()); }, Err(()) => status.set("保存失败、冲突或结果未知；请勿重复覆盖，需先核对服务器副本 / Save failed, conflicted or result unknown; inspect the server copy before retrying".into()) }
                        }
                        pending.set(false); busy.set(false);
                    });
                }>{move || if chinese.get() { "2. 确认保存" } else { "2. Confirm save" }}</button>
                <p class="subtle">{move || if chinese.get() { "分享是已保存版本的静态快照，去除 skill 和记忆授权；公开令牌持有者可访问，私密分享还要求指定账户登录。链接含有访问令牌，请仅发给预期接收者。" } else { "Shares are static snapshots of the saved version, without skills or memory permissions. Anyone holding a public token can access it; private shares also require the specified account. The link contains an access token; share it only with the intended recipient." }}</p>
                <input aria-label="Private recipient account ID" placeholder="Recipient UUID (empty = public)" prop:value=move || share_recipient.get() on:input=move |ev| { share_recipient.set(event_target_value(&ev)); prepared_share.set(None); } disabled=move || busy.get() || pending.get()/>
                <input aria-label="Share lifetime seconds" type="number" min="60" max="2592000" prop:value=move || share_lifetime.get() on:input=move |ev| { share_lifetime.set(event_target_value(&ev)); prepared_share.set(None); } disabled=move || busy.get() || pending.get()/>
                <label><input type="checkbox" prop:checked=move || share_branch.get() on:change=move |ev| { share_branch.set(event_target_checked(&ev)); prepared_share.set(None); } disabled=move || busy.get() || pending.get()/>{move || if chinese.get() { "仅分享当前分支" } else { "Share current branch only" }}</label>
                <button disabled=move || !signed_in.get() || busy.get() || pending.get() || storage.get() != Storage::Synced || editing.get().is_some() || image_job.get().is_some() on:click=move |_| {
                    let Some(current) = session.get_value() else { return; }; let tree = conversation.get_untracked();
                    if !can_share(storage.get_untracked(), &tree) { status.set("只有同步模式可创建分享 / Only synced chats can be shared".into()); return; }
                    let Some(saved) = revisions.with_value(|r| r.get(&(current.id, tree.id)).cloned()) else { status.set("请先在当前会话保存或加载快照 / Save or load the snapshot in this session first".into()); return; };
                    if saved.tree != tree { status.set("对话已改变，请先保存 / Chat changed; save it first".into()); return; }
                    let recipient_text = share_recipient.get_untracked();
                    let recipient = if recipient_text.trim().is_empty() { None } else { match Uuid::parse_str(recipient_text.trim()) { Ok(id) => Some(id), Err(_) => { status.set("接收账户 ID 无效 / Invalid recipient ID".into()); return; } } };
                    let lifetime = match share_lifetime.get_untracked().parse::<i64>() { Ok(v) if (60..=2_592_000).contains(&v) => v, _ => { status.set("有效期须为 60 到 2592000 秒 / Lifetime must be 60–2592000 seconds".into()); return; } };
                    let leaf = if share_branch.get_untracked() { match cursor.with_untracked(|c| c.leaf()) { Some(id) => Some(id), None => { status.set("请先选择分支 / Select a branch first".into()); return; } } } else { None };
                    share_result.set(None); prepared_share.set(Some(PreparedShare { session: current.id, tree, leaf, recipient, lifetime, revision: saved.revision })); status.set("请确认分享范围和接收人 / Confirm the share scope and recipient".into());
                }>{move || if chinese.get() { "1. 准备分享" } else { "1. Prepare share" }}</button>
                {move || prepared_share.get().filter(|p| signed_in.get() && session.with_value(|s| s.as_ref().is_some_and(|s| s.id == p.session))).map(|p| view! { <p>{format!("{} · revision {} · branch {:?} · recipient {:?} · {} s", p.tree.id, p.revision, p.leaf, p.recipient, p.lifetime)}</p> })}
                <button disabled=move || !signed_in.get() || busy.get() || pending.get() || storage.get() != Storage::Synced || prepared_share.get().is_none() on:click=move |_| {
                    let Some(current) = session.get_value() else { return; }; let Some(data) = prepared_share.get_untracked() else { return; };
                    let valid = current.id == data.session && can_share(storage.get_untracked(), &data.tree) && conversation.get_untracked() == data.tree && data.leaf.is_none_or(|id| cursor.with_untracked(|c| c.leaf()) == Some(id)) && editing.get_untracked().is_none() && image_job.get_untracked().is_none() && revisions.with_value(|r| r.get(&(current.id,data.tree.id)).is_some_and(|v| v.revision == data.revision && v.tree == data.tree));
                    if !valid { prepared_share.set(None); status.set("对话、会话或分支已改变，请重新准备 / Chat, session or branch changed; prepare again".into()); return; }
                    prepared_share.set(None); busy.set(true); pending.set(true); status.set(String::new());
                    spawn_local(async move {
                        let result = async { let response = request("POST", "/api/shares", Some(&json!({"conversation_id":data.tree.id,"revision":data.revision,"leaf":data.leaf,"recipient":data.recipient,"lifetime_seconds":data.lifetime})), Some(current.token.as_str())).await?.ok_or(())?;
                            let id = Uuid::parse_str(response.get("id").and_then(Value::as_str).ok_or(())?).map_err(|_| ())?;
                            let token = response.get("token").and_then(Value::as_str).filter(|s| s.len() == 43 && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))).ok_or(())?;
                            Ok::<_, ()>((id,Zeroizing::new(token.to_owned()))) }.await;
                        if session.with_value(|s| s.as_ref().is_some_and(|s| s.id == current.id)) {
                            match result { Ok((id,token)) => { share_result.set(Some((current.id,id,token,data.recipient.is_some()))); status.set("已创建；请复制并妥善保管分享链接 / Created; copy and protect the share link".into()); }, Err(()) => status.set("创建失败或结果未知；可能已有分享，请检查并撤销 / Creation failed or result unknown; a share may exist, inspect and revoke it".into()) }
                        }
                        pending.set(false); busy.set(false);
                    });
                }>{move || if chinese.get() { "2. 确认创建分享" } else { "2. Confirm share" }}</button>
                {move || share_result.get().filter(|(owner,_,_,_)| signed_in.get() && session.with_value(|s| s.as_ref().is_some_and(|s| s.id == *owner))).map(|(_,id,token,private)| view! { <div><p>{format!("Share ID: {id}")}</p><input aria-label="Share link" readonly value=format!("https://chat.apich.org/#share={}{}", token.as_str(), if private { "&private=1" } else { "" }) /></div> })}
                <button disabled=move || share_result.get().is_none() on:click=move |_| share_result.set(None)>{move || if chinese.get() { "清除显示的令牌" } else { "Clear displayed token" }}</button>
                <crate::server_shares::ServerShares chinese=chinese signed_in=signed_in session=session on_revoke=Callback::new(move |id| {
                    if share_result.get_untracked().is_some_and(|(owner, share, _, _)| share == id && session.with_value(|s| s.as_ref().is_some_and(|s| s.id == owner))) { share_result.set(None); }
                }) />
                <p class="subtle">{move || if chinese.get() { "加载会替换当前对话、草稿和待发送图片；请先导出需要保留的内容。" } else { "Loading replaces the current conversation, draft and pending images. Export anything you need first." }}</p>
                <button disabled=move || !signed_in.get() || busy.get() || pending.get() || editing.get().is_some() || image_job.get().is_some() on:click=move |_| {
                    let Some(current) = session.get_value() else { return; };
                    busy.set(true); listing_owner.set(None); listing.set(Vec::new()); load_preview.set(None); status.set(String::new());
                    spawn_local(async move {
                        let result = async { let response = request("GET", "/api/conversations", None, Some(current.token.as_str())).await?.ok_or(())?; parse_listing(&response) }.await;
                        if session.with_value(|s| s.as_ref().is_some_and(|s| s.id == current.id)) {
                            match result { Ok(value) => { listing.set(value); listing_owner.set(Some(current.id)); }, Err(()) => status.set("无法获取快照列表 / Unable to load snapshot list".into()) }
                        }
                        busy.set(false);
                    });
                }>{move || if chinese.get() { "刷新服务器快照列表" } else { "Refresh server snapshots" }}</button>
                {move || {
                    let active = signed_in.get() && session.with_value(|s| s.as_ref().is_some_and(|s| Some(s.id) == listing_owner.get()));
                    if active { listing.get().into_iter().map(|entry| {
                        let id = entry.id;
                        view! { <div><span>{format!("{} · revision {} · updated {}", id, entry.revision, entry.updated_unix)}</span>
                        <button disabled=move || busy.get() || pending.get() || editing.get().is_some() || image_job.get().is_some() on:click=move |_| {
                            let Some(current) = session.get_value() else { return; };
                            if listing_owner.get_untracked() != Some(current.id) { return; }
                            let source = conversation.get_untracked(); let source_leaf = cursor.with_untracked(|c| c.leaf());
                            let source_draft = draft.get_untracked(); let source_images = images.with_untracked(|v| v.pending()); let source_storage = storage.get_untracked();
                            let Ok(source_bundle) = images.with_untracked(|v| encode_bundle(v, &source)) else { status.set("当前附件无效 / Current attachments invalid".into()); return; }; let source_bundle = std::sync::Arc::new(source_bundle);
                            load_preview.set(None); prepared.set(None); busy.set(true); pending.set(true); status.set(String::new());
                            spawn_local(async move {
                                let result = async { let value=get_snapshot(&id.to_string(), current.token.as_str()).await.map_err(|_| ())?; let revision=js_sys::Reflect::get(&value,&"revision".into()).map_err(|_| ())?.as_string().ok_or(())?.parse::<i64>().map_err(|_| ())?; if revision<0 { return Err(()); } let bytes=response_bytes(&value)?; let (tree,loaded_images)=parse_bundle(&bytes,id)?; Ok::<_,()>((tree,loaded_images,revision)) }.await;
                                let same = session.with_value(|s| s.as_ref().is_some_and(|s| s.id == current.id)) && conversation.get_untracked() == source && cursor.with_untracked(|c| c.leaf()) == source_leaf && draft.get_untracked() == source_draft && images.with_untracked(|v| v.pending()) == source_images && images.with_untracked(|v| encode_bundle(v,&source).is_ok_and(|b| b.as_slice()==source_bundle.as_slice())) && storage.get_untracked() == source_storage && editing.get_untracked().is_none() && image_job.get_untracked().is_none();
                                if same { match result { Ok((tree, loaded_images, revision)) => { load_preview.set(Some(LoadPreview { session: current.id, source, source_leaf, source_draft, source_images, source_bundle, source_storage, tree, loaded_images, revision })); status.set("已读取，确认后替换当前对话和草稿 / Retrieved; confirm to replace the current chat and draft".into()); }, Err(()) => status.set("无法读取服务器快照 / Unable to read server snapshot".into()) } } else { status.set("当前会话或对话已改变，未加载 / Session or chat changed; snapshot not loaded".into()); }
                                pending.set(false); busy.set(false);
                            });
                        }>{move || if chinese.get() { "读取" } else { "Retrieve" }}</button></div> }
                    }).collect_view().into_any() } else { ().into_any() }
                }}
                {move || load_preview.get().filter(|p| signed_in.get() && session.with_value(|s| s.as_ref().is_some_and(|s| s.id == p.session))).map(|p| view! { <p>{format!("{} · revision {}", p.tree.id, p.revision)}</p> })}
                <button disabled=move || !signed_in.get() || busy.get() || pending.get() || load_preview.get().is_none() on:click=move |_| {
                    let Some(current) = session.get_value() else { return; };
                    let Some(data) = load_preview.get_untracked() else { return; };
                    let same = current.id == data.session && conversation.get_untracked() == data.source && cursor.with_untracked(|c| c.leaf()) == data.source_leaf && draft.get_untracked() == data.source_draft && images.with_untracked(|v| v.pending()) == data.source_images && images.with_untracked(|v| encode_bundle(v,&data.source).is_ok_and(|b| b.as_slice()==data.source_bundle.as_slice())) && storage.get_untracked() == data.source_storage && editing.get_untracked().is_none() && image_job.get_untracked().is_none();
                    if !same { load_preview.set(None); status.set("会话、对话或草稿已改变，请重新读取 / Session, chat or draft changed; retrieve again".into()); return; }
                    load_preview.set(None); prepared.set(None);
                    revisions.update_value(|r| { r.insert((current.id, data.tree.id), SavedRevision { revision: data.revision, tree: data.tree.clone() }); });
                    on_load.run((data.tree, data.loaded_images)); status.set("服务器快照已加载，当前模式为同步 / Server snapshot loaded in sync mode".into());
                }>{move || if chinese.get() { "确认替换并加载" } else { "Confirm replacement and load" }}</button>
                <p role="status">{move || if signed_in.get() { status.get() } else { String::new() }}</p>
            </section>
        }
    }
}
#[cfg(target_arch = "wasm32")]
pub(crate) use ui::ServerStorage;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn validates_listing_and_snapshot_identity() {
        let tree = Conversation::new("Test");
        let encoded: Value = serde_json::from_str(&tree.to_json().unwrap()).unwrap();
        let listed = json!({"id":tree.id,"revision":1,"updated_unix":10});
        assert_eq!(
            parse_listing(&json!({"conversations":[listed]})).unwrap()[0].id,
            tree.id
        );
        assert!(parse_listing(&json!({"conversations":[listed,listed]})).is_err());
        let _ = encoded;
        let bundle = chat_local::bundle::Bundle::new(tree.clone(), Default::default())
            .unwrap()
            .encode()
            .unwrap();
        assert_eq!(parse_bundle(&bundle, tree.id).unwrap().0, tree);
        assert!(parse_bundle(&bundle, Uuid::new_v4()).is_err());
    }
    #[test]
    fn blocks_local_temporary_and_attachment_shares() {
        use chat_core::conversation::{Content, MemoryPolicy, Role};
        let mut tree = Conversation::new("Test");
        assert!(can_save(Storage::Synced, &tree));
        assert!(!can_save(Storage::Temporary, &tree));
        assert!(!can_save(Storage::Local, &tree));
        tree.append(
            None,
            Role::User,
            vec![Content::Attachment {
                id: uuid::Uuid::new_v4(),
                media_type: "image/png".into(),
                name: "image.png".into(),
            }],
            MemoryPolicy {
                read: false,
                write: false,
            },
        )
        .unwrap();
        assert!(can_save(Storage::Synced, &tree));
        assert!(can_share(Storage::Synced, &tree));
    }
    #[test]
    fn accepts_only_the_expected_next_revision() {
        assert_eq!(confirmed_revision(&json!({"revision":0}), None), Ok(0));
        assert_eq!(confirmed_revision(&json!({"revision":8}), Some(7)), Ok(8));
        assert!(confirmed_revision(&json!({"revision":7}), Some(7)).is_err());
        assert!(confirmed_revision(&json!({"revision":-1}), None).is_err());
        assert!(confirmed_revision(&json!({"revision":0}), Some(i64::MAX)).is_err());
    }
}
