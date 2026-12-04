//! Application shell: sidebar, chat stream and composer.
use crate::{
    actions,
    i18n::{storage_label, t},
    state::{ActiveModal, AppState, SettingsTab, ToolTab},
    themes::Theme,
};
use chat_core::{
    ConnectionMode, Storage,
    conversation::{Content, Role},
};
use leptos::prelude::*;
use uuid::Uuid;
use wasm_bindgen::JsCast;

pub(crate) mod settings;
pub(crate) mod share;
pub(crate) mod tools;

fn file_from_event(ev: &web_sys::Event) -> Option<web_sys::File> {
    let input = ev.target()?.dyn_into::<web_sys::HtmlInputElement>().ok()?;
    let f = input.files()?.get(0);
    input.set_value("");
    f
}

pub(crate) fn pick_file(ev: &web_sys::Event) -> Option<web_sys::File> {
    file_from_event(ev)
}

#[component]
pub(crate) fn App(state: AppState) -> impl IntoView {
    let on_key = move |ev: web_sys::KeyboardEvent| {
        if ev.key() == "Escape" {
            state.active_modal.set(ActiveModal::None);
        }
    };
    view! {
        <div class="app" class:sidebar-open=move || state.sidebar_open.get() on:keydown=on_key>
            <Sidebar state=state/>
            <div class="scrim" on:click=move |_| state.sidebar_open.set(false)></div>
            <main class="main">
                <Header state=state/>
                <ChatStream state=state/>
                <Composer state=state/>
            </main>
            <settings::SettingsModal state=state/>
            <tools::ToolsModal state=state/>
            <share::ShareModal state=state/>
        </div>
    }
}

#[component]
fn Sidebar(state: AppState) -> impl IntoView {
    let zh = state.chinese;
    view! {
        <aside class="sidebar glass">
            <div class="brand"><span class="brand-dot"></span>"Apichat"</div>
            <div class="sidebar-actions">
                <button type="button" class="btn-primary grow" on:click=move |_| actions::new_chat(state, false)>{move || t(zh.get(), "+ 新对话", "+ New chat")}</button>
                <button type="button" class="btn-ghost icon" title="Temporary chat" aria-label="Temporary chat" on:click=move |_| actions::new_chat(state, true)>"◌"</button>
            </div>
            <input class="search" type="search" aria-label="Search chats" placeholder=move || t(zh.get(), "搜索对话", "Search chats")
                prop:value=move || state.search_query.get() on:input=move |ev| state.search_query.set(event_target_value(&ev))/>
            <nav class="conv-list" aria-label="Conversations">
                {move || {
                    let q = state.search_query.get().to_lowercase();
                    let current = state.conversation.with(|c| c.id.to_string());
                    state.conversations.get().into_iter().filter(|m| q.is_empty() || m.title.to_lowercase().contains(&q)).map(|m| {
                        let id = m.id.clone();
                        let id_del = m.id.clone();
                        let active = m.id == current;
                        let badge = storage_label(m.storage_enum(), zh.get_untracked());
                        view! {
                            <div class="conv-item" class:active=active>
                                <button type="button" class="conv-open" on:click=move |_| actions::open_conversation(state, id.clone())>
                                    <span class="conv-title">{m.title.clone()}</span>
                                    <span class="badge">{badge}</span>
                                </button>
                                <button type="button" class="btn-ghost icon sm" aria-label="Delete chat" on:click=move |_| actions::delete_conversation(state, id_del.clone())>"×"</button>
                            </div>
                        }
                    }).collect_view()
                }}
            </nav>
            <div class="sidebar-foot">
                <span class="pill" title="Spend">{move || state.budget_pill_text()}</span>
                <button type="button" class="btn-ghost sm" on:click=move |_| { zh.update(|z| *z = !*z); actions::save_prefs(state); }>{move || if zh.get() { "EN" } else { "中文" }}</button>
                <button type="button" class="btn-ghost sm" on:click=move |_| state.active_modal.set(ActiveModal::Tools(ToolTab::Search))>{move || t(zh.get(), "工具", "Tools")}</button>
                <button type="button" class="btn-ghost sm" on:click=move |_| state.active_modal.set(ActiveModal::Settings(SettingsTab::General))>{move || t(zh.get(), "设置", "Settings")}</button>
            </div>
        </aside>
    }
}

#[component]
fn Header(state: AppState) -> impl IntoView {
    let zh = state.chinese;
    view! {
        <header class="topbar glass">
            <button type="button" class="btn-ghost icon menu-btn" aria-label="Menu" on:click=move |_| state.sidebar_open.update(|o| *o = !*o)>"☰"</button>
            <input class="title-input" aria-label="Chat title" prop:value=move || state.conversation.with(|c| c.title.clone())
                on:change=move |ev| actions::rename_conversation(state, event_target_value(&ev))/>
            <span class="badge mode">{move || storage_label(state.storage.get(), zh.get())}</span>
            <select class="theme-quick" aria-label="Theme" prop:value=move || state.theme.get().slug()
                on:change=move |ev| {
                    if let Some(th) = Theme::from_slug(&event_target_value(&ev)) {
                        state.theme.set(th); crate::themes::apply_theme(th); actions::save_prefs(state);
                    }
                }>
                {Theme::ALL.into_iter().map(|th| view! { <option value=th.slug()>{move || th.label(zh.get())}</option> }).collect_view()}
            </select>
            <button type="button" class="btn-ghost sm" on:click=move |_| state.active_modal.set(ActiveModal::Share)>{move || t(zh.get(), "分享 / 导出", "Share / Export")}</button>
        </header>
    }
}

#[component]
fn AttachmentImg(state: AppState, id: Uuid, name: String) -> impl IntoView {
    use chat_providers::ImageResolver;
    let url = state.images.with_untracked(|i| i.resolve(id).ok()).and_then(|img| {
        crate::storage_idb::bytes_to_blob_url(&img.bytes, &img.media_type).ok()
    });
    let cleanup = url.clone();
    on_cleanup(move || {
        if let Some(u) = cleanup {
            let _ = web_sys::Url::revoke_object_url(&u);
        }
    });
    match url {
        Some(u) => view! { <img class="msg-img" src=u alt=name.clone()/> }.into_any(),
        None => view! { <span class="chip">{format!("📎 {name}")}</span> }.into_any(),
    }
}

fn on_message_click(ev: web_sys::MouseEvent) {
    let Some(target) = ev.target().and_then(|t| t.dyn_into::<web_sys::Element>().ok()) else { return };
    if let Ok(Some(btn)) = target.closest(".copy-code-btn") {
        if let Ok(Some(code)) = btn.closest(".code-block").and_then(|b| b.map_or(Ok(None), |b| b.query_selector("code"))) {
            let text = code.text_content().unwrap_or_default();
            wasm_bindgen_futures::spawn_local(async move {
                let _ = crate::storage_idb::copy_clipboard(&text).await;
            });
            btn.set_text_content(Some("✓"));
        }
    } else if let Ok(Some(btn)) = target.closest(".mdx-media-load") {
        let (Some(kind), Some(src)) = (btn.get_attribute("data-media-kind"), btn.get_attribute("data-media-src")) else { return };
        if !src.starts_with("https://") || !matches!(kind.as_str(), "audio" | "video") {
            return;
        }
        if let Some(doc) = web_sys::window().and_then(|w| w.document())
            && let Ok(media) = doc.create_element(&kind)
        {
            let _ = media.set_attribute("src", &src);
            let _ = media.set_attribute("controls", "");
            let _ = media.set_attribute("preload", "none");
            let _ = media.set_attribute("referrerpolicy", "no-referrer");
            let _ = media.set_attribute("class", "mdx-loaded-media");
            if let Some(parent) = btn.parent_element() {
                let _ = parent.replace_child(&media, &btn);
            }
        }
    }
}

#[component]
fn ChatStream(state: AppState) -> impl IntoView {
    let zh = state.chinese;
    let rendered = move || {
        let tree = state.conversation.get();
        let leaf = state.cursor.with(|c| c.leaf());
        let Some(leaf) = leaf else { return ().into_any() };
        let Ok(branch) = tree.branch(leaf) else { return ().into_any() };
        let pending = state.pending.get();
        let last_assistant = branch.iter().rev().find(|m| m.role == Role::Assistant).map(|m| m.id);
        let edit_target = state.editing.get();
        branch.into_iter().map(|m| {
            let id = m.id;
            let is_user = m.role == Role::User;
            let text = crate::actions::message_text(m);
            let html = chat_markdown::render_scoped_with_remote_image_limit(&text, 8, &id.to_string());
            let sib = state.cursor.with_untracked(|c| c.siblings(&tree, id).ok());
            let attachments = m.content.iter().filter_map(|c| match c {
                Content::Attachment { id, name, .. } => Some((*id, name.clone())),
                _ => None,
            }).collect::<Vec<_>>();
            let model_tag = m.model_id.clone();
            let is_last_assistant = Some(id) == last_assistant;
            let editing_this = edit_target == Some(id);
            view! {
                <article class="msg" class:user=is_user class:editing=editing_this>
                    <div class="msg-role">{if is_user { t(zh.get_untracked(), "你", "You") } else { "Assistant" }}
                        {model_tag.map(|m| view! { <span class="msg-model">{m}</span> })}</div>
                    {(!attachments.is_empty()).then(|| view! { <div class="msg-attachments">{attachments.into_iter().map(|(aid, name)| view! { <AttachmentImg state=state id=aid name=name/> }).collect_view()}</div> })}
                    <div class="md" inner_html=html on:click=on_message_click></div>
                    <div class="msg-actions">
                        {sib.filter(|s| s.ids.len() > 1).map(|s| {
                            let prev = s.index.checked_sub(1).map(|i| s.ids[i]);
                            let next = s.ids.get(s.index + 1).copied();
                            view! {
                                <span class="branch-nav">
                                    <button type="button" class="btn-ghost icon sm" aria-label="Previous branch" disabled=prev.is_none() on:click=move |_| if let Some(p) = prev { actions::select_branch(state, p) }>"‹"</button>
                                    <span>{format!("{}/{}", s.index + 1, s.ids.len())}</span>
                                    <button type="button" class="btn-ghost icon sm" aria-label="Next branch" disabled=next.is_none() on:click=move |_| if let Some(n) = next { actions::select_branch(state, n) }>"›"</button>
                                </span>
                            }
                        })}
                        <button type="button" class="btn-ghost sm" on:click={let text = text.clone(); move |_| { let text = text.clone(); wasm_bindgen_futures::spawn_local(async move { let _ = crate::storage_idb::copy_clipboard(&text).await; }); }}>{t(zh.get_untracked(), "复制", "Copy")}</button>
                        {is_user.then(|| view! { <button type="button" class="btn-ghost sm" disabled=pending on:click=move |_| actions::begin_edit(state, id)>{t(zh.get_untracked(), "编辑", "Edit")}</button> })}
                        {(!is_user).then(|| view! {
                            <button type="button" class="btn-ghost sm" on:click=move |_| actions::read_aloud(state, id)>{move || if state.tts_playing_id.get() == Some(id) { t(zh.get(), "停止朗读", "Stop") } else { t(zh.get(), "朗读", "Read aloud") }}</button>
                            <button type="button" class="btn-ghost sm" disabled=pending on:click=move |_| actions::regenerate(state, id)>{t(zh.get_untracked(), "重新生成", "Regenerate")}</button>
                        })}
                        {(!is_user && is_last_assistant).then(|| view! { <span></span> })}
                    </div>
                </article>
            }
        }).collect_view().into_any()
    };
    view! {
        <section class="stream" aria-label="Conversation">
            <div class="stream-inner">
                {move || state.conversation.with(|c| c.message_count() == 0).then(|| view! {
                    <div class="welcome">
                        <h1>{move || t(zh.get(), "有什么可以帮你？", "How can I help?")}</h1>
                        <p class="subtle">{move || t(zh.get(), "在设置中填入 API 密钥即可开始，或登录 chat.apich.org。", "Add an API key in Settings, or sign in to chat.apich.org.")}</p>
                        <div class="starters">
                            {[("用表格对比 Rust 与 Go", "Compare Rust and Go in a table"), ("写一个带公式的数学解释", "Explain the quadratic formula with math"), ("总结一段文字并给出要点", "Summarize text with key points")].into_iter().map(|(z, e)| view! {
                                <button type="button" class="card-btn" on:click=move |_| state.draft.set(t(zh.get_untracked(), z, e).to_owned())>{move || t(zh.get(), z, e)}</button>
                            }).collect_view()}
                        </div>
                    </div>
                })}
                {rendered}
                {move || state.stream_preview.get().map(|p| {
                    let html = chat_markdown::render_scoped_with_remote_image_limit(&format!("{}{}", p.text, p.refusal), 0, "stream");
                    view! { <article class="msg streaming"><div class="msg-role">"Assistant"</div><div class="md" inner_html=html></div>
                        <div class="msg-actions"><button type="button" class="btn-ghost sm" on:click=move |_| actions::stop_generation(state)>{t(zh.get_untracked(), "停止", "Stop")}</button></div></article> }
                })}
                {move || (state.pending.get() && state.stream_preview.get().is_none()).then(|| view! {
                    <div class="thinking"><span class="dot"></span><span class="dot"></span><span class="dot"></span>
                        <button type="button" class="btn-ghost sm" on:click=move |_| actions::stop_generation(state)>{t(zh.get_untracked(), "停止", "Stop")}</button></div>
                })}
                {move || { let u = state.tts_url.get(); (!u.is_empty()).then(|| view! { <audio class="tts-audio" controls autoplay src=u></audio> }) }}
            </div>
        </section>
    }
}

#[component]
fn Composer(state: AppState) -> impl IntoView {
    let zh = state.chinese;
    let submit = move || actions::send(state);
    let chat_models = move || {
        let _ = state.catalog_revision.get();
        state.catalog.with_value(|c| {
            c.by_capability(chat_core::Capability::Chat).map(|(id, m)| (id.to_owned(), m.name.clone())).collect::<Vec<_>>()
        })
    };
    view! {
        <footer class="composer-wrap">
            <div class="status" role="status">{move || state.status.get()}</div>
            <div class="composer glass">
                {move || state.editing.get().map(|_| view! {
                    <div class="edit-banner">{t(zh.get(), "正在编辑提示词（将创建新分支）", "Editing prompt (creates a new branch)")}
                        <button type="button" class="btn-ghost sm" on:click=move |_| actions::cancel_edit(state)>{t(zh.get(), "取消", "Cancel")}</button></div>
                })}
                <div class="chips">
                    {move || state.images.with(|i| i.pending()).into_iter().map(|(id, name)| view! {
                        <span class="chip">{format!("🖼 {name}")}<button type="button" class="chip-x" aria-label="Remove image" on:click=move |_| { let tree = state.conversation.get_untracked(); state.images.update(|i| i.remove(&tree, id)); }>"×"</button></span>
                    }).collect_view()}
                </div>
                <textarea aria-label="Message" rows="1" placeholder=move || t(zh.get(), "输入消息，Enter 发送，Shift+Enter 换行", "Message — Enter to send, Shift+Enter for newline")
                    prop:value=move || state.draft.get()
                    on:input=move |ev| state.draft.set(event_target_value(&ev))
                    on:keydown=move |ev| { if ev.key() == "Enter" && !ev.shift_key() && !ev.is_composing() { ev.prevent_default(); submit(); } }></textarea>
                <div class="composer-row">
                    <label class="btn-ghost sm file-btn" aria-label="Attach image">"📎"
                        <input type="file" accept="image/png,image/jpeg,image/webp,image/gif" hidden=true on:change=move |ev| {
                            if let Some(f) = pick_file(&ev) {
                                wasm_bindgen_futures::spawn_local(async move {
                                    match crate::storage_idb::read_file_bytes(&f, crate::images::MAX_BYTES).await {
                                        Ok(bytes) => { let tree = state.conversation.get_untracked(); let mut r = Ok(()); state.images.update(|i| r = i.add(&tree, f.name(), bytes)); if let Err(e) = r { state.status.set(e.into()); } }
                                        Err(e) => state.status.set(e.into()),
                                    }
                                });
                            }
                        }/>
                    </label>
                    <select class="model-pick" aria-label="Chat model" prop:value=move || state.selected_model.get()
                        on:change=move |ev| state.selected_model.set(event_target_value(&ev))>
                        {move || chat_models().into_iter().map(|(id, name)| { let v = id.clone(); view! { <option value=v selected=move || state.selected_model.get() == id>{name.clone()}</option> } }).collect_view()}
                    </select>
                    <label class="toggle" title="Allow the model to read memory for this prompt"><input type="checkbox" aria-label="Prompt memory read" prop:checked=move || state.prompt_mem_read.get() on:change=move |ev| { let on = event_target_checked(&ev); state.prompt_mem_read.set(on); if on { state.conv_mem_read.set(true); } }/>{move || t(zh.get(), "读记忆", "Read mem")}</label>
                    <label class="toggle" title="Allow the model to write memory for this prompt"><input type="checkbox" aria-label="Prompt memory write" prop:checked=move || state.prompt_mem_write.get() on:change=move |ev| { let on = event_target_checked(&ev); state.prompt_mem_write.set(on); if on { state.conv_mem_write.set(true); } }/>{move || t(zh.get(), "写记忆", "Write mem")}</label>
                    <select class="skill-pick" aria-label="Active skill" prop:value=move || state.skill_selected.get()
                        on:change=move |ev| { let v = event_target_value(&ev); state.active_skills.set(if v.is_empty() { vec![] } else { vec![v.clone()] }); state.skill_selected.set(v); }>
                        <option value="">{move || t(zh.get(), "无 Skill", "No skill")}</option>
                        {move || state.skills.with(|s| s.skills.keys().cloned().collect::<Vec<_>>()).into_iter().map(|n| { let v = n.clone(); view! { <option value=v>{n}</option> } }).collect_view()}
                    </select>
                    <span class="grow"></span>
                    <button type="button" class="btn-primary send" aria-label="Send" disabled=move || state.pending.get() on:click=move |_| submit()>
                        {move || if state.editing.get().is_some() { t(zh.get(), "保存为新分支", "Save branch") } else { t(zh.get(), "发送", "Send") }}
                    </button>
                </div>
            </div>
        </footer>
    }
}

#[allow(dead_code)]
fn _unused(_: Storage, _: ConnectionMode) {}
