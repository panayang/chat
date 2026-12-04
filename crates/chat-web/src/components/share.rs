//! Share / export modal. Stays mounted so `#share=` links are always handled.
use crate::{
    actions,
    i18n::t,
    open_share::OpenShare,
    server_storage::ServerStorage,
    state::{ActiveModal, AppState},
};
use chat_core::{Storage, cursor::ConversationCursor};
use leptos::prelude::*;

#[component]
pub(crate) fn ShareModal(state: AppState) -> impl IntoView {
    let zh = state.chinese;
    let open = move || state.active_modal.get() == ActiveModal::Share;
    let on_load_snapshot = Callback::new(move |(conv, images): (chat_core::conversation::Conversation, crate::images::Images)| {
        state.cursor.set(ConversationCursor::latest(&conv));
        state.conversation.set(conv);
        state.images.set(images);
        state.storage.set(Storage::Synced);
    });
    let on_load_share = Callback::new(move |conv: chat_core::conversation::Conversation| {
        state.cursor.set(ConversationCursor::latest(&conv));
        state.conversation.set(conv);
        state.storage.set(Storage::Temporary);
        state.active_modal.set(ActiveModal::None);
    });
    let on_hash = Callback::new(move |()| state.active_modal.set(ActiveModal::Share));
    view! {
        <div class="modal-backdrop" class:open=open on:click=move |_| state.active_modal.set(ActiveModal::None)>
            <div class="modal glass" role="dialog" aria-label="Share" on:click=|ev| ev.stop_propagation()>
                <div class="modal-head"><h2>{move || t(zh.get(), "分享与导出", "Share & export")}</h2>
                    <button type="button" class="btn-ghost icon" aria-label="Close" on:click=move |_| state.active_modal.set(ActiveModal::None)>"×"</button></div>
                <div class="modal-body">
                    <section class="panel-card">
                        <h3 class="panel-title">{move || t(zh.get(), "导出当前对话", "Export this chat")}</h3>
                        <div class="btn-row">
                            <button type="button" class="btn-secondary" on:click=move |_| actions::export_json(state)>{move || t(zh.get(), "导出 JSON（完整对话树）", "Export JSON (full tree)")}</button>
                            <button type="button" class="btn-secondary" on:click=move |_| actions::export_markdown(state)>{move || t(zh.get(), "导出 Markdown（当前分支）", "Export Markdown (current branch)")}</button>
                        </div>
                    </section>
                    <ServerStorage chinese=zh signed_in=state.signed_in session=state.session conversation=state.conversation storage=state.storage
                        pending=state.pending editing=state.editing image_job=state.image_job cursor=state.cursor draft=state.draft images=state.images on_load=on_load_snapshot/>
                    <OpenShare chinese=zh signed_in=state.signed_in session=state.session conversation=state.conversation cursor=state.cursor draft=state.draft
                        images=state.images storage=state.storage pending=state.pending editing=state.editing image_job=state.image_job on_load=on_load_share on_hash=on_hash/>
                </div>
            </div>
        </div>
    }
}
