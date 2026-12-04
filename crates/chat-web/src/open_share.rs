//! Read shared snapshots without carrying over the original owner's permissions.
use chat_core::conversation::Conversation;
#[cfg(test)]
use serde_json::Value;
use uuid::Uuid;
use zeroize::Zeroizing;

pub(crate) fn valid_token(token: &str) -> bool {
    token.len() == 43
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}
pub(crate) fn parse_fragment(hash: &str) -> Option<(&str, bool)> {
    let value = hash.strip_prefix("#share=")?;
    let (token, private) = match value.strip_suffix("&private=1") {
        Some(token) => (token, true),
        None => (value, false),
    };
    valid_token(token).then_some((token, private))
}
#[cfg(test)]
fn parse_shared(value: &Value, fresh_id: Uuid) -> Result<Conversation, ()> {
    let encoded = Zeroizing::new(
        serde_json::to_string(value.get("conversation").ok_or(())?).map_err(|_| ())?,
    );
    let tree = Conversation::from_json(&encoded).map_err(|_| ())?;
    if tree.attachments().next().is_some() {
        return Err(());
    }
    let mut tree = tree.without_skills().without_memory_permissions();
    tree.id = fresh_id;
    Ok(tree)
}

fn parse_shared_bundle(
    bytes: &[u8],
    fresh_id: Uuid,
) -> Result<(Conversation, crate::images::Images), ()> {
    let bundle = chat_local::bundle::Bundle::decode(bytes).map_err(|_| ())?;
    let (tree, images) = crate::images::Images::from_bundle(bundle).map_err(|_| ())?;
    let mut tree = tree.without_skills().without_memory_permissions();
    tree.id = fresh_id;
    Ok((tree, images))
}

#[cfg(target_arch = "wasm32")]
mod ui {
    use super::*;
    use crate::{images::Images, passkey::Session};
    use chat_core::{Storage, cursor::ConversationCursor};
    use leptos::{prelude::*, reactive::owner::LocalStorage};
    use wasm_bindgen::{JsCast, JsValue};
    use wasm_bindgen_futures::spawn_local;
    #[wasm_bindgen::prelude::wasm_bindgen(inline_js = r#"
export async function fetchShareBundle(token, session) {
  if (!isSecureContext || (location.origin !== 'https://chat.apich.org' && !/^https?:\/\/(localhost|127\.0\.0\.1)(:\d+)?$/.test(location.origin))) throw Error('origin');
  const controller = new AbortController(), timer = setTimeout(() => controller.abort(), 30000);
  try {
    const headers = {'Content-Type':'application/json'}; if (session) headers.Authorization = `Bearer ${session}`;
    const response = await fetch('/api/shares/open-bundle', {method:'POST', headers, body:JSON.stringify({token}), signal:controller.signal, mode:'same-origin', credentials:'omit', cache:'no-store', redirect:'error', referrerPolicy:'no-referrer'});
    if (!response.ok || !response.body || response.headers.get('content-type') !== 'application/octet-stream') throw Error('request');
    const reader=response.body.getReader(), chunks=[]; let size=0;
    for (;;) { const {done,value}=await reader.read(); if(done) break; size+=value.byteLength; if(size>16*1024*1024) { await reader.cancel(); throw Error('size'); } chunks.push(value); }
    const bytes=new Uint8Array(size); let offset=0; for(const chunk of chunks) { bytes.set(chunk,offset); offset+=chunk.byteLength; } return bytes;
  } finally { clearTimeout(timer); }
}
"#)]
    extern "C" {
        #[wasm_bindgen::prelude::wasm_bindgen(catch, js_name = fetchShareBundle)]
        async fn fetch_share_bundle(token: &str, session: &str) -> Result<JsValue, JsValue>;
    }

    pub(crate) fn take_share_fragment() -> Result<Option<(String, bool)>, ()> {
        let window = crate::passkey::browser()?;
        let location = window.location();
        let hash = location.hash().map_err(|_| ())?;
        if !hash.starts_with("#share=") {
            return Ok(None);
        }
        let parsed = parse_fragment(&hash).map(|(value, private)| (value.to_owned(), private));
        let clean = format!(
            "{}{}{}",
            location.origin().map_err(|_| ())?,
            location.pathname().map_err(|_| ())?,
            location.search().map_err(|_| ())?
        );
        let history = window.history().map_err(|_| ())?;
        let state = history.state().map_err(|_| ())?;
        history
            .replace_state_with_url(&state, "", Some(&clean))
            .map_err(|_| ())?;
        Ok(parsed)
    }

    #[derive(Clone)]
    struct Preview {
        owner: Option<Uuid>,
        source: Conversation,
        source_leaf: Option<Uuid>,
        source_draft: String,
        source_images: Vec<(Uuid, String)>,
        source_storage: Storage,
        tree: Conversation,
        loaded_images: Images,
    }
    #[component]
    pub(crate) fn OpenShare(
        chinese: RwSignal<bool>,
        signed_in: RwSignal<bool>,
        session: StoredValue<Option<Session>, LocalStorage>,
        conversation: RwSignal<Conversation>,
        cursor: RwSignal<ConversationCursor>,
        draft: RwSignal<String>,
        images: RwSignal<Images>,
        storage: RwSignal<Storage>,
        pending: RwSignal<bool>,
        editing: RwSignal<Option<Uuid>>,
        image_job: RwSignal<Option<Uuid>>,
        on_load: Callback<Conversation>,
        #[prop(optional)] on_hash: Option<Callback<()>>,
    ) -> impl IntoView {
        let initial = take_share_fragment().ok().flatten();
        if initial.is_some() {
            if let Some(cb) = on_hash {
                cb.run(());
            }
        }
        let token = RwSignal::new(initial.as_ref().map_or_else(String::new, |v| v.0.clone()));
        let private = RwSignal::new(initial.as_ref().is_some_and(|v| v.1));
        let preview = RwSignal::new(None::<Preview>);
        let busy = RwSignal::new(false);
        let status = RwSignal::new(String::new());
        let link_revision = RwSignal::new(0_u64);
        let listener = leptos::leptos_dom::helpers::window_event_listener_untyped(
            "hashchange",
            move |_| {
                match take_share_fragment() {
                Ok(Some((value, is_private))) => {
                    link_revision.update(|v| *v = v.wrapping_add(1));
                    token.set(value); private.set(is_private); preview.set(None);
                    status.set("分享链接已载入，请确认读取 / Share link loaded; confirm retrieval".into());
                    if let Some(cb) = on_hash {
                        cb.run(());
                    }
                },
                Err(()) => status.set("无法清除地址栏中的分享令牌 / Unable to remove the share token from the address bar".into()),
                Ok(None) => {},
            }
            },
        );
        on_cleanup(move || listener.remove());
        view! { <section id="open-share" class="panel-card">
            <h3 class="panel-title">{move || if chinese.get() { "打开分享" } else { "Open share" }}</h3>
            <p class="subtle">{move || if chinese.get() { "公开分享无需登录；私密分享需要指定账户登录。链接中的令牌位于地址片段，会尝试在页面加载后从地址栏移除；浏览器或扩展仍可能保留副本。确认导入会替换当前对话、草稿和待发送图片，并创建新的临时对话。" } else { "Public shares do not require sign-in; private shares require the specified account. A link carries the token in its fragment; the app attempts to remove it from the address bar after loading, but browsers or extensions may retain copies. Confirming replaces the current chat, draft and pending images with a new temporary chat." }}</p>
            <input aria-label="Share token" type="password" autocomplete="off" placeholder="Share token" prop:value=move || token.get() on:input=move |ev| { token.set(event_target_value(&ev)); preview.set(None); } disabled=move || busy.get() || pending.get()/>
            <label><input type="checkbox" prop:checked=move || private.get() on:change=move |ev| { private.set(event_target_checked(&ev)); preview.set(None); } disabled=move || busy.get() || pending.get()/>{move || if chinese.get() { "使用当前账户打开私密分享" } else { "Use current account for a private share" }}</label>
            <button disabled=move || busy.get() || pending.get() || editing.get().is_some() || image_job.get().is_some() || (private.get() && !signed_in.get()) on:click=move |_| {
                let share_token = Zeroizing::new(token.get_untracked()); token.set(String::new()); preview.set(None);
                if !valid_token(&share_token) { status.set("分享令牌格式无效 / Invalid share token".into()); return; }
                let current = if private.get_untracked() { match session.get_value() { Some(v) => Some(v), None => { status.set("请先登录指定账户 / Sign in to the recipient account".into()); return; } } } else { None };
                let request_link_revision = link_revision.get_untracked();
                let source = conversation.get_untracked(); let source_leaf = cursor.with_untracked(|c| c.leaf());
                let source_draft = draft.get_untracked(); let source_images = images.with_untracked(|i| i.pending()); let source_storage = storage.get_untracked();
                busy.set(true); pending.set(true); status.set(String::new());
                spawn_local(async move {
                    let result = async { let value = fetch_share_bundle(share_token.as_str(), current.as_ref().map_or("", |s| s.token.as_str())).await.map_err(|_| ())?; let array = value.dyn_into::<js_sys::Uint8Array>().map_err(|_| ())?; let bytes = Zeroizing::new(array.to_vec()); array.fill(0, 0, array.length()); parse_shared_bundle(&bytes, Uuid::new_v4()) }.await;
                    let owner = current.as_ref().map(|s| s.id);
                    let same = link_revision.get_untracked() == request_link_revision && owner.is_none_or(|id| session.with_value(|s| s.as_ref().is_some_and(|s| s.id == id))) && conversation.get_untracked() == source && cursor.with_untracked(|c| c.leaf()) == source_leaf && draft.get_untracked() == source_draft && images.with_untracked(|i| i.pending()) == source_images && storage.get_untracked() == source_storage && editing.get_untracked().is_none() && image_job.get_untracked().is_none();
                    if same { match result { Ok((tree, loaded_images)) => { preview.set(Some(Preview { owner, source, source_leaf, source_draft, source_images, source_storage, tree, loaded_images })); status.set("分享已读取；确认后替换当前对话 / Share retrieved; confirm to replace the current chat".into()); }, Err(()) => status.set("无法打开分享 / Unable to open share".into()) } } else { status.set("会话或对话已改变，未导入 / Session or chat changed; share not imported".into()); }
                    pending.set(false); busy.set(false);
                });
            }>{move || if chinese.get() { "1. 读取分享" } else { "1. Retrieve share" }}</button>
            {move || preview.get().filter(|p| p.owner.is_none_or(|id| signed_in.get() && session.with_value(|s| s.as_ref().is_some_and(|s| s.id == id)))).map(|p| view! { <p>{format!("{} · {}", p.tree.title, p.tree.id)}</p> })}
            <button disabled=move || busy.get() || pending.get() || preview.get().is_none() on:click=move |_| {
                let Some(data) = preview.get_untracked() else { return; };
                let same = data.owner.is_none_or(|id| session.with_value(|s| s.as_ref().is_some_and(|s| s.id == id))) && conversation.get_untracked() == data.source && cursor.with_untracked(|c| c.leaf()) == data.source_leaf && draft.get_untracked() == data.source_draft && images.with_untracked(|i| i.pending()) == data.source_images && storage.get_untracked() == data.source_storage && editing.get_untracked().is_none() && image_job.get_untracked().is_none();
                if !same { preview.set(None); status.set("会话、对话或草稿已改变，请重新读取 / Session, chat or draft changed; retrieve again".into()); return; }
                preview.set(None); on_load.run(data.tree); images.set(data.loaded_images); status.set("分享已作为新临时对话导入 / Share imported as a new temporary chat".into());
            }>{move || if chinese.get() { "2. 确认替换并导入" } else { "2. Confirm replacement and import" }}</button>
            <p role="status">{move || status.get()}</p>
        </section> }
    }
}
#[cfg(target_arch = "wasm32")]
pub(crate) use ui::OpenShare;

#[cfg(test)]
mod tests {
    use super::*;
    use chat_core::conversation::{Content, MemoryPolicy, Role, SkillSnapshot};
    use serde_json::json;
    #[test]
    fn accepts_only_exact_share_fragment_formats() {
        let token = "a".repeat(43);
        assert_eq!(
            parse_fragment(&format!("#share={token}")),
            Some((token.as_str(), false))
        );
        assert_eq!(
            parse_fragment(&format!("#share={token}&private=1")),
            Some((token.as_str(), true))
        );
        for value in [
            format!("#share={token}&private=0"),
            format!("#share={token}&extra=1"),
            format!("#other={token}"),
            "#share=short".into(),
        ] {
            assert!(parse_fragment(&value).is_none());
        }
    }
    #[test]
    fn binary_import_keeps_image_and_removes_permissions() {
        let mut tree = Conversation::new("Shared image");
        let id = Uuid::new_v4();
        let message = tree
            .append(
                None,
                Role::User,
                vec![Content::Attachment {
                    id,
                    media_type: "image/png".into(),
                    name: "x.png".into(),
                }],
                MemoryPolicy {
                    read: true,
                    write: true,
                },
            )
            .unwrap();
        let png = b"\x89PNG\r\n\x1a\nfixture".to_vec();
        let bytes =
            chat_local::bundle::Bundle::new(tree, [(id, png.clone())].into_iter().collect())
                .unwrap()
                .encode()
                .unwrap();
        let fresh = Uuid::new_v4();
        let (imported, images) = parse_shared_bundle(&bytes, fresh).unwrap();
        assert_eq!(imported.id, fresh);
        assert!(!imported.get(message).unwrap().memory.read);
        assert!(!imported.get(message).unwrap().memory.write);
        use chat_providers::ImageResolver;
        assert_eq!(images.resolve(id).unwrap().bytes, png);
        assert!(parse_shared_bundle(&bytes[..bytes.len() - 1], fresh).is_err());
    }
    #[test]
    fn rejects_bad_tokens_and_imports_without_authority() {
        assert!(valid_token(&"a".repeat(43)));
        assert!(!valid_token("invalid"));
        assert!(!valid_token(&format!("{}+", "a".repeat(42))));
        let mut tree = Conversation::new("Shared");
        let id = tree
            .append_with_skill(
                None,
                Role::User,
                vec![Content::Text {
                    text: "hello".into(),
                }],
                MemoryPolicy {
                    read: true,
                    write: true,
                },
                Some(SkillSnapshot {
                    name: "s".into(),
                    prompt: "prompt".into(),
                }),
            )
            .unwrap();
        let value: Value = serde_json::from_str(&tree.to_json().unwrap()).unwrap();
        let fresh = Uuid::new_v4();
        let imported = parse_shared(&json!({"conversation":value}), fresh).unwrap();
        assert_eq!(imported.id, fresh);
        let message = imported.get(id).unwrap();
        assert!(message.skill.is_none());
        assert!(!message.memory.read && !message.memory.write);
    }
}
