//! Async application actions: chat generation (BYOK + server), conversation
//! tree operations, persistence, memory dreaming and multimodal tools.
#![cfg(target_arch = "wasm32")]
use crate::{
    i18n::t,
    passkey::request,
    server_models::{parse_budget, parse_quotes},
    state::{AppState, AsrResult, GeneratedImageItem, SearchResultItem, StreamPreview},
    storage_idb as idb,
};
use chat_core::{
    ConnectionMode, MemoryPermissions, Pricing, Storage, UsageMetrics,
    conversation::{Content, Conversation, MemoryPolicy, Message, Role},
    cursor::ConversationCursor,
    memory::{MemoryAccess, MemoryStore},
};
use chat_providers::DeltaKind;
use futures_util::future::abortable;
use leptos::prelude::*;
use serde_json::{Value, json};
use uuid::Uuid;
use wasm_bindgen_futures::spawn_local;
use zeroize::Zeroizing;

const MAX_OUTPUT_TOKENS: u32 = 4096;

pub(crate) fn message_text(m: &Message) -> String {
    m.content
        .iter()
        .filter_map(|c| match c {
            Content::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn say(state: AppState, zh: &'static str, en: &'static str) {
    state.status.set(t(state.chinese.get_untracked(), zh, en).to_owned());
}

// ---------------------------------------------------------------- persistence

pub(crate) fn persist(state: AppState) {
    let storage = state.storage.get_untracked();
    if !storage.persists() {
        return;
    }
    let conv = state.conversation.get_untracked();
    if conv.message_count() == 0 {
        return;
    }
    let Ok(json) = conv.to_json() else { return };
    let leaf = state.cursor.with_untracked(|c| c.leaf()).map(|l| l.to_string());
    spawn_local(async move {
        let _ = idb::conv_save(
            &conv.id.to_string(),
            &conv.title,
            idb::storage_str(storage),
            leaf.as_deref(),
            &json,
            idb::now_unix() as f64,
        )
        .await;
        refresh_list(state).await;
    });
}

pub(crate) async fn refresh_list(state: AppState) {
    if let Ok(raw) = idb::conv_list().await {
        let mut list = idb::parse_meta_list(&raw);
        list.sort_by(|a, b| b.updated_unix.cmp(&a.updated_unix));
        state.conversations.set(list);
    }
}

pub(crate) fn save_prefs(state: AppState) {
    idb::storage_set("chat.ui.lang.v1", if state.chinese.get_untracked() { "zh" } else { "en" });
    idb::storage_set("chat.ui.theme.v1", state.theme.get_untracked().slug());
    idb::storage_set("chat.ui.font_size.v1", &state.font_size.get_untracked().to_string());
    idb::storage_set("chat.answer_lang.v1", state.answer_language.get_untracked().key());
    idb::storage_set("chat.tts_lang.v1", state.tts_language.get_untracked().key());
    idb::storage_set(
        "chat.connection_mode.v1",
        if state.mode.get_untracked() == ConnectionMode::Server { "server" } else { "byok" },
    );
    idb::storage_set("chat.storage_mode.v1", idb::storage_str(state.storage.get_untracked()));
}

pub(crate) fn init(state: AppState) {
    spawn_local(async move {
        refresh_list(state).await;
        if let Ok(raw) = idb::budget_inspect().await {
            let snap = idb::parse_ledger_snapshot(&raw);
            state.spent_microusd.set(snap.spent);
            state.limit_microusd.set(snap.limit);
            if let Some(l) = snap.limit {
                state.limit_input_usd.set(format!("{:.2}", l as f64 / 1_000_000.0));
            }
        }
    });
}

pub(crate) fn new_chat(state: AppState, temporary: bool) {
    stop_generation(state);
    let zh = state.chinese.get_untracked();
    let title = if temporary { t(zh, "临时对话", "Temporary Chat") } else { t(zh, "新对话", "New Chat") };
    let conv = Conversation::new(title);
    state.cursor.set(ConversationCursor::new(&conv));
    state.conversation.set(conv);
    if temporary {
        state.storage.set(Storage::Temporary);
    } else if state.storage.get_untracked() == Storage::Temporary {
        state.storage.set(Storage::Synced);
    }
    state.draft.set(String::new());
    state.editing.set(None);
    state.images.set(Default::default());
    state.sidebar_open.set(false);
    save_prefs(state);
}

pub(crate) fn open_conversation(state: AppState, id: String) {
    spawn_local(async move {
        let Ok(raw) = idb::conv_load(&id).await else {
            return say(state, "无法读取对话", "Could not load conversation");
        };
        match Conversation::from_json(&raw) {
            Ok(conv) => {
                let cursor = ConversationCursor::latest(&conv);
                let mode = state
                    .conversations
                    .with_untracked(|l| l.iter().find(|m| m.id == id).map(|m| m.storage_enum()));
                state.cursor.set(cursor);
                state.conversation.set(conv);
                if let Some(m) = mode {
                    state.storage.set(m);
                }
                state.editing.set(None);
                state.sidebar_open.set(false);
            }
            Err(_) => say(state, "对话数据已损坏", "Conversation data is invalid"),
        }
    });
}

pub(crate) fn delete_conversation(state: AppState, id: String) {
    spawn_local(async move {
        let _ = idb::conv_delete(&id).await;
        if state.conversation.with_untracked(|c| c.id.to_string()) == id {
            new_chat(state, false);
        }
        refresh_list(state).await;
    });
}

pub(crate) fn rename_conversation(state: AppState, title: String) {
    let title = title.trim().to_owned();
    if title.is_empty() {
        return;
    }
    let mut ok = false;
    state.conversation.update(|c| ok = c.set_title(title).is_ok());
    if ok {
        persist(state);
    }
}

// ----------------------------------------------------------------- tree ops

pub(crate) fn select_branch(state: AppState, id: Uuid) {
    let tree = state.conversation.get_untracked();
    state.cursor.update(|c| {
        let _ = c.focus(&tree, id);
        c.normalize(&tree);
    });
    persist(state);
}

pub(crate) fn begin_edit(state: AppState, id: Uuid) {
    let tree = state.conversation.get_untracked();
    let Some(m) = tree.get(id) else { return };
    state.draft.set(message_text(m));
    state.editing.set(Some(id));
}

pub(crate) fn cancel_edit(state: AppState) {
    state.editing.set(None);
    state.draft.set(String::new());
}

pub(crate) fn regenerate(state: AppState, assistant: Uuid) {
    let tree = state.conversation.get_untracked();
    let parent = state.cursor.with_untracked(|c| c.regeneration_prompt(&tree, assistant));
    if let Ok(parent) = parent {
        run_generation(state, parent);
    }
}

pub(crate) fn stop_generation(state: AppState) {
    state.stream_abort.update_value(|h| {
        if let Some(h) = h.take() {
            h.abort();
        }
    });
    state.server_stream_abort.update_value(|c| {
        if let Some(c) = c.take() {
            c.abort();
        }
    });
    state.stream_preview.set(None);
    state.pending.set(false);
}

// -------------------------------------------------------------------- send

pub(crate) fn send(state: AppState) {
    if state.pending.get_untracked() {
        return;
    }
    let text = state.draft.get_untracked();
    let images = state.images.get_untracked();
    let mut content = Vec::new();
    if !text.trim().is_empty() {
        content.push(Content::Text { text: text.clone() });
    }
    content.extend(images.content());
    if content.is_empty() {
        return;
    }
    let policy = MemoryPolicy {
        read: state.prompt_mem_read.get_untracked(),
        write: state.prompt_mem_write.get_untracked(),
    };
    let snapshot = state.active_skill_snapshot();
    let editing = state.editing.get_untracked();
    let mut result: Result<Uuid, String> = Err("unavailable".into());
    state.conversation.update(|tree| {
        result = match editing {
            Some(id) => tree.edit_prompt_with_skill(id, content, policy, snapshot),
            None => {
                let leaf = state.cursor.with_untracked(|c| c.leaf());
                tree.append_with_skill(leaf, Role::User, content, policy, snapshot)
            }
        };
    });
    let Ok(user_id) = result else {
        return say(state, "无法添加消息", "Cannot add this message");
    };
    let tree = state.conversation.get_untracked();
    state.cursor.update(|c| {
        let _ = c.focus(&tree, user_id);
    });
    state.images.update(|i| if editing.is_some() { i.finish_edit(&tree) } else { i.finish_new(&tree) });
    state.conversation.update(AppState::derive_title_if_default);
    state.draft.set(String::new());
    state.editing.set(None);
    run_generation(state, user_id);
}

pub(crate) fn run_generation(state: AppState, leaf: Uuid) {
    if state.pending.get_untracked() {
        return;
    }
    if let Some(limit) = state.limit_microusd.get_untracked()
        && state.mode.get_untracked() == ConnectionMode::Byok
        && state.spent_microusd.get_untracked() >= limit
    {
        return say(state, "已达到费用上限，请在设置中调整", "Spend limit reached; adjust it in Settings");
    }
    state.pending.set(true);
    state.status.set(String::new());
    if state.mode.get_untracked() == ConnectionMode::Server {
        server_generation(state, leaf);
    } else {
        byok_generation(state, leaf);
    }
}

fn finish_reply(state: AppState, conv_id: Uuid, leaf: Uuid, text: String) {
    state.stream_preview.set(None);
    state.pending.set(false);
    if state.conversation.with_untracked(|c| c.id) != conv_id {
        return;
    }
    let model_id = state.selected_model.get_untracked();
    let mut created = None;
    state.conversation.update(|tree| {
        created = tree
            .append_detailed(
                Some(leaf),
                Role::Assistant,
                vec![Content::Text { text }],
                MemoryPolicy { read: false, write: false },
                None,
                Some(model_id),
                (js_sys::Date::now() / 1000.0) as i64,
            )
            .ok();
    });
    if let Some(id) = created {
        let tree = state.conversation.get_untracked();
        state.cursor.update(|c| {
            let _ = c.focus(&tree, id);
        });
        persist(state);
    }
}

fn byok_generation(state: AppState, leaf: Uuid) {
    let Some((model_id, model)) = state.active_chat_model() else {
        state.pending.set(false);
        return say(state, "请先在设置中选择对话模型", "Select a chat model in Settings first");
    };
    let key = state.key_for_provider(&model.provider);
    if key.is_empty() {
        state.pending.set(false);
        state.active_modal.set(crate::state::ActiveModal::Settings(crate::state::SettingsTab::KeysBudget));
        return say(state, "请先填写该供应商的 API 密钥", "Enter this provider's API key first");
    }
    let tree = state.conversation.get_untracked();
    let conv_id = tree.id;
    let instructions = match state.composed_instructions() {
        Ok(v) => v,
        Err(_) => {
            state.pending.set(false);
            return say(state, "Skill 无效", "Invalid skill");
        }
    };
    let storage = state.storage.get_untracked();
    let memory = state.memory.get_untracked();
    let access = MemoryAccess {
        storage,
        conversation: MemoryPermissions {
            read: state.conv_mem_read.get_untracked(),
            write: state.conv_mem_write.get_untracked(),
        },
        prompt: MemoryPermissions {
            read: tree.get(leaf).is_some_and(|m| m.memory.read),
            write: tree.get(leaf).is_some_and(|m| m.memory.write),
        },
    };
    let ctx = crate::memory_web::request_context(&memory, &tree, leaf, storage, access.conversation.read)
        .ok()
        .flatten();
    let can_write = MemoryPermissions::effective(memory.enabled(), access.conversation, access.prompt).write
        && storage != Storage::Temporary;
    let images = state.images.get_untracked();
    let pricing = model.pricing.clone();
    let streaming = state.streaming.get_untracked() && !can_write;

    let (fut, handle) = abortable(async move {
        if can_write {
            let opts = chat_providers::GenerationOptions {
                instructions: instructions.as_deref(),
                max_output_tokens: MAX_OUTPUT_TOKENS,
            };
            chat_providers::browser::generate_with_memory_writes(
                &model, &tree, leaf, &images, key, opts, ctx.as_ref(), &memory, access,
            )
            .await
            .map(|(r, m)| (r, Some(m)))
        } else if streaming {
            let mut acc = (String::new(), String::new());
            chat_providers::browser::generate_stream(
                &model, &tree, leaf, &images, key, instructions.as_deref(), MAX_OUTPUT_TOKENS, ctx.as_ref(),
                |kind, frag| {
                    match kind {
                        DeltaKind::Text => acc.0.push_str(frag),
                        DeltaKind::Refusal => acc.1.push_str(frag),
                    }
                    if state.conversation.with_untracked(|c| c.id) == conv_id {
                        state.stream_preview.set(Some(StreamPreview {
                            conversation: conv_id,
                            leaf,
                            text: acc.0.clone(),
                            refusal: acc.1.clone(),
                        }));
                    }
                },
            )
            .await
            .map(|r| (r, None))
        } else {
            chat_providers::browser::generate(&model, &tree, leaf, &images, key, instructions.as_deref(), MAX_OUTPUT_TOKENS)
                .await
                .map(|r| (r, None))
        }
    });
    state.stream_abort.set_value(Some(handle));
    spawn_local(async move {
        let Ok(result) = fut.await else { return };
        state.stream_abort.set_value(None);
        match result {
            Ok((resp, new_memory)) => {
                if let Some(m) = new_memory {
                    state.memory.set(m);
                }
                let mut text = resp.text.clone();
                if let Some(r) = resp.refusal.as_deref().filter(|r| !r.is_empty()) {
                    if !text.is_empty() {
                        text.push_str("\n\n");
                    }
                    text.push_str(r);
                }
                if resp.incomplete {
                    text.push_str("\n\n[回复被截断 / Response incomplete]");
                }
                if let Some(u) = &resp.usage {
                    record_spend(state, "chat", &pricing, UsageMetrics {
                        input_tokens: u.input_tokens,
                        output_tokens: u.output_tokens,
                        requests: 1,
                        ..Default::default()
                    });
                }
                if text.trim().is_empty() {
                    state.pending.set(false);
                    state.stream_preview.set(None);
                    say(state, "模型返回为空", "The model returned an empty reply");
                } else {
                    finish_reply(state, conv_id, leaf, text);
                    let _ = model_id;
                }
            }
            Err(e) => {
                state.pending.set(false);
                state.stream_preview.set(None);
                state.status.set(format!("{} ({e:?})", t(state.chinese.get_untracked(), "请求失败", "Request failed")));
            }
        }
    });
}

/// Convert metrics to $ using the catalog pricing and record to the BYOK ledger.
pub(crate) fn record_spend(state: AppState, task: &'static str, pricing: &Pricing, metrics: UsageMetrics) {
    let cost = pricing.estimate_microusd(metrics);
    if cost <= 0 {
        return;
    }
    state.spent_microusd.update(|s| *s = s.saturating_add(cost));
    let id = Uuid::new_v4().to_string();
    spawn_local(async move {
        let _ = idb::budget_record_spend(&id, task, cost as f64).await;
    });
}

pub(crate) fn set_limit_from_input(state: AppState) {
    let raw = state.limit_input_usd.get_untracked();
    let limit = raw.trim().trim_start_matches('$').parse::<f64>().ok().filter(|v| *v >= 0.0 && v.is_finite()).map(|v| (v * 1_000_000.0) as i64);
    let limit = if raw.trim().is_empty() { None } else { limit };
    state.limit_microusd.set(limit);
    spawn_local(async move {
        let _ = idb::budget_set_limit(limit.map_or(-1.0, |l| l as f64)).await;
    });
}

// ------------------------------------------------------------------ server

async fn session_token(state: AppState) -> Option<String> {
    state.session.with_value(|s| s.as_ref().map(|s| s.token.to_string()))
}

pub(crate) async fn refresh_server_budget(state: AppState) {
    let Some(tok) = session_token(state).await else { return };
    if let Ok(Some(v)) = request("GET", "/api/budget", None, Some(&tok)).await
        && let Ok(b) = parse_budget(&v)
    {
        state.server_budget.set(Some(b));
    }
}

pub(crate) fn refresh_server(state: AppState) {
    spawn_local(async move {
        let Some(tok) = session_token(state).await else { return };
        if let Ok(Some(v)) = request("GET", "/api/models", None, Some(&tok)).await
            && let Ok(q) = parse_quotes(&v)
        {
            state.server_quotes.set(q);
        }
        refresh_server_budget(state).await;
    });
}

fn server_generation(state: AppState, leaf: Uuid) {
    if !state.signed_in.get_untracked() {
        state.pending.set(false);
        state.active_modal.set(crate::state::ActiveModal::Settings(crate::state::SettingsTab::AccountSecurity));
        return say(state, "请先登录服务器", "Sign in to the server first");
    }
    let tree = state.conversation.get_untracked();
    let conv_id = tree.id;
    let use_stream = state.streaming.get_untracked();
    let usage = state.server_usage.get_untracked();
    let language = state.answer_language.get_untracked();
    let skill = tree.get(leaf).and_then(|m| m.skill.as_ref()).map(|s| s.prompt.clone());
    spawn_local(async move {
        let Some(tok) = session_token(state).await else {
            state.pending.set(false);
            return;
        };
        let res: Result<String, &'static str> = async {
            let quotes = request("GET", "/api/models", None, Some(&tok))
                .await
                .ok()
                .flatten()
                .and_then(|v| parse_quotes(&v).ok())
                .ok_or("models")?;
            let quote = quotes.iter().find(|q| q.usage == usage).or(quotes.first()).ok_or("no usage")?.clone();
            if tree.attachments().next().is_some() {
                return Err("images");
            }
            let branch = tree
                .branch_snapshot(leaf)
                .map_err(|_| "branch")?
                .without_skills()
                .without_memory_permissions()
                .to_json()
                .map_err(|_| "branch")?;
            let branch: Value = serde_json::from_str(&branch).map_err(|_| "branch")?;
            let request_id = Uuid::new_v4();
            let body = json!({"usage":quote.usage,"request_id":request_id,"leaf":leaf,"conversation":branch,
                "answer_language":language,"skill_prompt":skill,"expected_model_id":quote.model_id,
                "expected_quote_id":quote.quote_id,"expected_reservation_microusd":quote.reservation_microusd});
            if use_stream {
                let controller = web_sys::AbortController::new().map_err(|_| "abort")?;
                state.server_stream_abort.set_value(Some(controller.clone()));
                let r = crate::server_stream::generate(&body, &tok, request_id, quote.reservation_microusd, controller, |kind, frag| {
                    state.stream_preview.update(|p| {
                        let p = p.get_or_insert(StreamPreview { conversation: conv_id, leaf, text: String::new(), refusal: String::new() });
                        match kind {
                            crate::server_stream::Delta::Text => p.text.push_str(frag),
                            crate::server_stream::Delta::Refusal => p.refusal.push_str(frag),
                        }
                    });
                })
                .await
                .map_err(|_| "stream");
                state.server_stream_abort.set_value(None);
                r
            } else {
                let v = request("POST", "/api/generate", Some(&body), Some(&tok)).await.ok().flatten().ok_or("request")?;
                crate::server_generation::parse_response(&v, request_id, quote.reservation_microusd).map_err(|_| "response")
            }
        }
        .await;
        match res {
            Ok(text) => finish_reply(state, conv_id, leaf, text),
            Err(why) => {
                state.pending.set(false);
                state.stream_preview.set(None);
                if why == "images" {
                    say(state, "服务器模式暂不支持带图片的对话，请使用 BYOK", "Image prompts are not supported in server mode here; use BYOK");
                } else {
                    say(state, "服务器请求失败或已取消", "Server request failed or was cancelled");
                }
            }
        }
        refresh_server_budget(state).await;
    });
}

// ------------------------------------------------------------------- tools

fn tool_model(state: AppState, usage: &'static str) -> Result<(String, chat_core::Model, String), ()> {
    let (id, model) = state.model_for_usage(usage).ok_or(())?;
    let key = state.key_for_provider(&model.provider);
    if key.is_empty() {
        say(state, "请先填写该供应商的 API 密钥", "Enter this provider's API key first");
        return Err(());
    }
    Ok((id, model, key))
}

async fn server_tool(state: AppState, usage: &str, path: &str, extra: Value) -> Result<Value, ()> {
    let tok = session_token(state).await.ok_or(())?;
    let v = request("GET", "/api/tools/models", None, Some(&tok)).await?.ok_or(())?;
    let q = v
        .get("usages")
        .and_then(Value::as_array)
        .and_then(|a| a.iter().find(|u| u.get("usage").and_then(Value::as_str) == Some(usage)))
        .ok_or(())?;
    let mut body = json!({
        "usage": usage, "request_id": Uuid::new_v4(),
        "expected_model_id": q.get("model_id").ok_or(())?,
        "expected_quote_id": q.get("quote_id").ok_or(())?,
        "expected_reservation_microusd": q.get("reservation_microusd").ok_or(())?,
    });
    if let (Some(b), Some(e)) = (body.as_object_mut(), extra.as_object()) {
        b.extend(e.clone());
    }
    let out = request("POST", path, Some(&body), Some(&tok)).await?.ok_or(());
    refresh_server_budget(state).await;
    out
}

pub(crate) fn run_search(state: AppState) {
    let query = state.search_input.get_untracked();
    if query.trim().is_empty() || state.search_busy.get_untracked() {
        return;
    }
    state.search_busy.set(true);
    let server = state.mode.get_untracked() == ConnectionMode::Server;
    spawn_local(async move {
        let items: Result<Vec<SearchResultItem>, ()> = async {
            if server {
                let v = server_tool(state, "search", "/api/tools/search", json!({"query":query,"count":5,"need_content":false})).await?;
                Ok(v.get("results").and_then(Value::as_array).ok_or(())?.iter().map(|r| SearchResultItem {
                    title: r["title"].as_str().unwrap_or("").into(),
                    url: r["url"].as_str().unwrap_or("").into(),
                    snippet: r["snippet"].as_str().unwrap_or("").into(),
                }).collect())
            } else {
                let (_, model, key) = tool_model(state, "search")?;
                let opts = chat_providers::search::Options { count: 5, original_question: None, localization: None, include_content: false };
                let items = chat_providers::browser::search(&model, key, &query, &opts).await.map_err(|_| ())?;
                record_spend(state, "search", &model.pricing, UsageMetrics { requests: 1, ..Default::default() });
                Ok(items.into_iter().map(|i| SearchResultItem { title: i.title, url: i.url, snippet: i.snippet }).collect())
            }
        }
        .await;
        match items {
            Ok(v) => state.search_results.set(v),
            Err(()) => say(state, "搜索失败", "Search failed"),
        }
        state.search_busy.set(false);
    });
}

pub(crate) fn run_fetch(state: AppState, url: String) {
    if state.search_busy.get_untracked() {
        return;
    }
    state.search_busy.set(true);
    let server = state.mode.get_untracked() == ConnectionMode::Server;
    spawn_local(async move {
        let out: Result<(String, String), ()> = async {
            if server {
                let v = server_tool(state, "search", "/api/tools/fetch", json!({"url":url})).await?;
                Ok((v["title"].as_str().unwrap_or("").into(), v["content"].as_str().unwrap_or("").into()))
            } else {
                let (_, model, key) = tool_model(state, "search")?;
                let r = chat_providers::browser::fetch_page(&model, key, &url).await.map_err(|_| ())?;
                record_spend(state, "fetch", &model.pricing, UsageMetrics { requests: 1, ..Default::default() });
                Ok(r)
            }
        }
        .await;
        match out {
            Ok(p) => state.fetched_page.set(Some(p)),
            Err(()) => say(state, "抓取失败", "Fetch failed"),
        }
        state.search_busy.set(false);
    });
}

pub(crate) fn insert_into_draft(state: AppState, text: &str) {
    state.draft.update(|d| {
        if !d.is_empty() {
            d.push('\n');
        }
        d.push_str(text);
    });
    state.active_modal.set(crate::state::ActiveModal::None);
}

pub(crate) fn run_ocr(state: AppState) {
    let Some(file) = state.ocr_file.get_value() else {
        return say(state, "请先选择文件", "Choose a file first");
    };
    if state.ocr_busy.get_untracked() {
        return;
    }
    let purpose = state.ocr_purpose.get_untracked();
    let server = state.mode.get_untracked() == ConnectionMode::Server;
    if server {
        state.ocr_busy.set(true);
        spawn_local(async move {
            let res: Result<Vec<(u32, String)>, ()> = async {
                let bytes = idb::read_file_bytes(&file, 12 * 1024 * 1024).await.map_err(|_| ())?;
                let b64 = idb::encode_base64(&bytes);
                let v = server_tool(state, "ocr", "/api/tools/ocr", json!({"document_base64": b64, "rich_layout": purpose == "rich_layout_recognition"})).await?;
                let pages = v.get("pages").and_then(Value::as_array).ok_or(())?;
                Ok(pages.iter().enumerate().map(|(i, p)| {
                    (p["index"].as_u64().unwrap_or(i as u64) as u32, p["text"].as_str().unwrap_or("").to_owned())
                }).collect())
            }.await;
            match res {
                Ok(p) => state.ocr_pages.set(p),
                Err(()) => say(state, "服务器 OCR 失败", "Server OCR failed"),
            }
            state.ocr_busy.set(false);
        });
        return;
    }
    let Ok((_, model, key)) = tool_model(state, "ocr") else { return };
    state.ocr_busy.set(true);
    spawn_local(async move {
        match chat_providers::browser::recognize_document(&model, key, file, &purpose).await {
            Ok(r) => {
                record_spend(state, "ocr", &model.pricing, UsageMetrics { pages: r.page_count as u32, requests: 1, ..Default::default() });
                state.ocr_pages.set(r.pages.into_iter().map(|p| (p.index as u32, p.text)).collect());
            }
            Err(_) => say(state, "OCR 失败（可能被 CORS 阻止）", "OCR failed (possibly blocked by CORS)"),
        }
        state.ocr_busy.set(false);
    });
}

pub(crate) fn run_image_gen(state: AppState) {
    let prompt = state.img_prompt.get_untracked();
    if prompt.trim().is_empty() || state.img_busy.get_untracked() {
        return;
    }
    let size = state.img_size.get_untracked();
    if state.mode.get_untracked() == ConnectionMode::Server {
        state.img_busy.set(true);
        spawn_local(async move {
            let res: Result<Vec<GeneratedImageItem>, ()> = async {
                let v = server_tool(state, "image_generation", "/api/tools/image-gen", json!({"prompt": prompt, "size": size})).await?;
                let arr = v.get("images").and_then(Value::as_array).ok_or(())?;
                let cost = v.get("actual_microusd").and_then(Value::as_i64).unwrap_or(0);
                let mut out = Vec::new();
                for (i, item) in arr.iter().enumerate() {
                    if let Some(b64) = item.as_str().or_else(|| item["b64_json"].as_str())
                        && let Ok(bytes) = idb::decode_base64(b64)
                        && let Ok(url) = idb::bytes_to_blob_url(&bytes, "image/png")
                    {
                        out.push(GeneratedImageItem { url, mime_type: "image/png".into(), bytes, name: format!("image-{i}.png"), cost_microusd: cost });
                    }
                }
                Ok(out)
            }.await;
            match res {
                Ok(out) if !out.is_empty() => state.img_results.update(|r| r.splice(0..0, out).for_each(drop)),
                _ => say(state, "服务器图片生成失败", "Server image generation failed"),
            }
            state.img_busy.set(false);
        });
        return;
    }
    let Ok((_, model, key)) = tool_model(state, "image_generation") else { return };
    let req = chat_providers::openai_images::CreateRequest {
        prompt,
        n: 1,
        output_format: chat_providers::openai_images::Format::Png,
        size: Some(size),
        quality: None,
        background: None,
        complexity: None,
        moderation: None,
        output_compression: None,
        frame_count: None,
        frame_duration_ms: None,
        safety_identifier: None,
        svg: None,
    };
    let edit_sources: Vec<chat_providers::openai_images::EditImage> = if state.img_edit_draft.get_untracked() {
        use chat_providers::ImageResolver;
        state.images.with_untracked(|imgs| {
            imgs.pending()
                .into_iter()
                .filter_map(|(id, _)| {
                    imgs.resolve(id).ok().map(|img| chat_providers::openai_images::EditImage::Inline {
                        media_type: img.media_type,
                        bytes: img.bytes,
                    })
                })
                .collect()
        })
    } else {
        Vec::new()
    };
    state.img_busy.set(true);
    spawn_local(async move {
        let gen_res = if !edit_sources.is_empty() {
            let edit_req = chat_providers::openai_images::EditRequest {
                options: req,
                images: edit_sources,
                mask: None,
                markup: None,
                input_fidelity: None,
            };
            chat_providers::browser::edit_image(&model, key, &edit_req).await
        } else {
            chat_providers::browser::generate_image(&model, key, &req).await
        };
        match gen_res {
            Ok(g) => {
                let cost = model.pricing.estimate_microusd(UsageMetrics { images: g.images.len() as u32, requests: 1, ..Default::default() });
                record_spend(state, "image", &model.pricing, UsageMetrics { images: g.images.len() as u32, requests: 1, ..Default::default() });
                let mut out = Vec::new();
                for (i, img) in g.images.into_iter().enumerate() {
                    let mime = "image/png".to_owned();
                    if let Ok(url) = idb::bytes_to_blob_url(&img.bytes, &mime) {
                        out.push(GeneratedImageItem { url, mime_type: mime, bytes: img.bytes, name: format!("image-{i}.png"), cost_microusd: cost });
                    }
                }
                state.img_results.update(|r| r.splice(0..0, out).for_each(drop));
            }
            Err(_) => say(state, "图片生成失败", "Image generation failed"),
        }
        state.img_busy.set(false);
    });
}

pub(crate) fn attach_generated_image(state: AppState, item: GeneratedImageItem) {
    let tree = state.conversation.get_untracked();
    let mut res = Err("x");
    state.images.update(|i| res = i.add(&tree, item.name.clone(), item.bytes.clone()));
    match res {
        Ok(()) => {
            state.active_modal.set(crate::state::ActiveModal::None);
            say(state, "图片已附加到输入框", "Image attached to the composer");
        }
        Err(_) => say(state, "无法附加图片", "Could not attach image"),
    }
}

pub(crate) fn run_asr(state: AppState) {
    let Some(audio) = state.asr_audio.get_value() else {
        return say(state, "请先选择音频文件", "Choose an audio file first");
    };
    if state.asr_busy.get_untracked() {
        return;
    }
    if state.mode.get_untracked() == ConnectionMode::Server {
        state.asr_busy.set(true);
        spawn_local(async move {
            let res: Result<AsrResult, ()> = async {
                let tok = session_token(state).await.ok_or(())?;
                let v = request("GET", "/api/audio/models", None, Some(&tok)).await?.ok_or(())?;
                let q = v.get("usages").and_then(Value::as_array)
                    .and_then(|a| a.iter().find(|u| u.get("usage").and_then(Value::as_str) == Some("transcription")).or_else(|| a.first()))
                    .ok_or(())?;
                let meta = json!({
                    "usage": q["usage"].as_str().unwrap_or("transcription"),
                    "request_id": Uuid::new_v4(),
                    "expected_model_id": q["model_id"],
                    "expected_quote_id": q["quote_id"],
                    "expected_reservation_microusd": q["reservation_microusd"],
                    "options": {}
                }).to_string();
                let raw = idb::upload_server_asr(&tok, &meta, js_sys::Uint8Array::from(audio.bytes.as_slice()))
                    .await
                    .map_err(|_| ())?;
                let parsed: Value = serde_json::from_str(&raw).map_err(|_| ())?;
                refresh_server_budget(state).await;
                Ok(AsrResult {
                    text: parsed["text"].as_str().ok_or(())?.to_owned(),
                    duration_ms: parsed["duration_ms"].as_u64(),
                    languages: vec![],
                })
            }.await;
            match res {
                Ok(r) => state.asr_result.set(Some(r)),
                Err(()) => say(state, "服务器转写失败", "Server transcription failed"),
            }
            state.asr_busy.set(false);
        });
        return;
    }
    let Ok((_, model, key)) = tool_model(state, "transcription") else { return };
    state.asr_busy.set(true);
    spawn_local(async move {
        let bytes = Zeroizing::new(audio.bytes.to_vec());
        let secs = (bytes.len() / 16_000) as u64;
        let res = if let (true, Some(fmt)) = (chat_providers::openai_transcription::supports_model(&model), audio.format) {
            let opts = chat_providers::openai_transcription::Options { prompt: None, keywords: vec![], languages: vec![], temperature: None };
            chat_providers::openai_transcription::transcribe_browser(&model, key, bytes, fmt, &opts)
                .await
                .map(|r| AsrResult { text: r.text, duration_ms: None, languages: r.languages.into_iter().map(|l| l.code).collect() })
        } else {
            chat_providers::browser::transcribe_audio(&model, key, bytes)
                .await
                .map(|r| AsrResult { text: r.text, duration_ms: Some(r.duration_ms), languages: vec![] })
        };
        match res {
            Ok(r) => {
                let s = r.duration_ms.map_or(secs, |d| d / 1000);
                record_spend(state, "asr", &model.pricing, UsageMetrics { seconds: s, requests: 1, ..Default::default() });
                state.asr_result.set(Some(r));
            }
            Err(_) => say(state, "转写失败（可能被 CORS 阻止）", "Transcription failed (possibly blocked by CORS)"),
        }
        state.asr_busy.set(false);
    });
}

pub(crate) fn read_aloud(state: AppState, id: Uuid) {
    if state.tts_playing_id.get_untracked() == Some(id) {
        state.tts_abort.update_value(|h| { if let Some(h) = h.take() { h.abort(); } });
        state.tts_playing_id.set(None);
        state.tts_url.set(String::new());
        return;
    }
    let text = state.conversation.with_untracked(|c| c.get(id).map(message_text)).unwrap_or_default();
    // Strip markdown noise cheaply for speech.
    let text: String = text.chars().filter(|c| !matches!(c, '*' | '#' | '`' | '|')).collect();
    if text.trim().is_empty() {
        return;
    }
    let server = state.mode.get_untracked() == ConnectionMode::Server;
    let voice = state.tts_voice.get_untracked();
    let lang = state.tts_language.get_untracked();
    state.tts_playing_id.set(Some(id));
    let model = if server { None } else {
        match tool_model(state, "read_aloud") { Ok(m) => Some(m), Err(()) => { state.tts_playing_id.set(None); return; } }
    };
    let (fut, handle) = abortable(async move {
        if let Some((_, model, key)) = model {
            let audio = chat_providers::browser::synthesize_speech_any(&model, key, &text, &voice).await.map_err(|_| ())?;
            let chars = chat_providers::deepseek_tts_character_estimate(&text);
            record_spend(state, "tts", &model.pricing, UsageMetrics { chars, requests: 1, ..Default::default() });
            idb::synthesized_audio_url(audio).map_err(|_| ())
        } else {
            let lc = match lang { chat_core::AnswerLanguage::Chinese => Some("zh"), chat_core::AnswerLanguage::English => Some("en"), _ => None };
            let v = server_tool(state, "read_aloud", "/api/tools/tts", json!({"text":text,"voice":voice,"language_code":lc,"filter_markdown":true})).await?;
            let bytes = idb::decode_base64(v["audio_base64"].as_str().ok_or(())?)?;
            idb::bytes_to_blob_url(&bytes, v["mime"].as_str().unwrap_or("audio/wav")).map_err(|_| ())
        }
    });
    state.tts_abort.set_value(Some(handle));
    spawn_local(async move {
        match fut.await {
            Ok(Ok(url)) => state.tts_url.set(url),
            Ok(Err(())) => { state.tts_playing_id.set(None); say(state, "朗读失败", "Read aloud failed"); }
            Err(_) => {}
        }
    });
}

// ------------------------------------------------------------------ memory

pub(crate) fn dream_now(state: AppState) {
    if state.dream_busy.get_untracked() {
        return;
    }
    let zh = state.chinese.get_untracked();
    state.dream_busy.set(true);
    if state.mode.get_untracked() == ConnectionMode::Server {
        spawn_local(async move {
            let ok = match session_token(state).await {
                Some(tok) => request("POST", "/api/memory/dream", None, Some(&tok)).await.is_ok(),
                None => false,
            };
            state.dream_status.set(t(zh, if ok { "服务器已更新 L1 总结" } else { "服务器总结失败" }, if ok { "Server updated the L1 summary" } else { "Server dreaming failed" }).into());
            state.dream_busy.set(false);
        });
        return;
    }
    let memory = state.memory.get_untracked();
    let Ok(job) = memory.begin_summary() else {
        state.dream_busy.set(false);
        return say(state, "请先启用记忆并添加内容", "Enable memory and add some facts first");
    };
    let Ok(prompt) = MemoryStore::build_dream_prompt(&job, 100_000) else {
        state.dream_busy.set(false);
        return say(state, "L2 中没有可总结的内容", "Nothing to summarize in L2");
    };
    let Ok((_, model, key)) = tool_model(state, "memory_summary") else {
        state.dream_busy.set(false);
        return;
    };
    let mut tree = Conversation::new("dream");
    let Ok(leaf) = tree.append(None, Role::User, vec![Content::Text { text: prompt }], MemoryPolicy { read: false, write: false }) else {
        state.dream_busy.set(false);
        return;
    };
    spawn_local(async move {
        let res = chat_providers::browser::generate(&model, &tree, leaf, &state.images.get_untracked(), key, None, 2048).await;
        match res {
            Ok(r) if !r.text.trim().is_empty() => {
                if let Some(u) = &r.usage {
                    record_spend(state, "memory", &model.pricing, UsageMetrics { input_tokens: u.input_tokens, output_tokens: u.output_tokens, requests: 1, ..Default::default() });
                }
                let mut committed = false;
                state.memory.update(|m| committed = m.commit_summary_tolerant(job, r.text.clone()).is_ok());
                state.dream_status.set(t(zh, if committed { "L1 总结已更新" } else { "记忆在此期间已更改，请重试" }, if committed { "L1 summary updated" } else { "Memory changed meanwhile; try again" }).into());
            }
            _ => state.dream_status.set(t(zh, "总结失败", "Dreaming failed").into()),
        }
        state.dream_busy.set(false);
    });
}

pub(crate) fn upsert_fact(state: AppState) {
    use chat_core::memory::FactInput;
    let input = FactInput {
        category: state.fact_category.get_untracked().trim().to_owned(),
        text: state.fact_text.get_untracked().trim().to_owned(),
        tags: state.fact_tags.get_untracked().split(',').map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()).collect(),
    };
    let id = state.fact_edit_id.get_untracked();
    let mut res = Ok(Uuid::nil());
    state.memory.update(|m| res = m.user_upsert(id, input));
    match res {
        Ok(_) => {
            state.fact_edit_id.set(None);
            state.fact_text.set(String::new());
            state.fact_tags.set(String::new());
        }
        Err(_) => say(state, "记忆条目无效或已满", "Invalid or full memory entry"),
    }
}

// ----------------------------------------------------------- export / import

pub(crate) fn export_json(state: AppState) {
    let conv = state.conversation.get_untracked();
    match conv.to_json() {
        Ok(json) => match idb::bytes_to_blob_url(json.as_bytes(), "application/json") {
            Ok(url) => idb::trigger_download(&format!("{}.chat.json", conv.title.replace(['/', '\\'], "_")), &url),
            Err(_) => say(state, "导出失败", "Export failed"),
        },
        Err(_) => say(state, "导出失败", "Export failed"),
    }
}

pub(crate) fn export_markdown(state: AppState) {
    let conv = state.conversation.get_untracked();
    let Some(leaf) = state.cursor.with_untracked(|c| c.leaf()) else { return };
    let Ok(branch) = conv.branch(leaf) else { return };
    let mut md = format!("# {}\n\n", conv.title);
    for m in branch {
        md.push_str(if m.role == Role::User { "## You\n\n" } else { "## Assistant\n\n" });
        md.push_str(&message_text(m));
        md.push_str("\n\n");
    }
    if let Ok(url) = idb::bytes_to_blob_url(md.as_bytes(), "text/markdown") {
        idb::trigger_download(&format!("{}.md", conv.title.replace(['/', '\\'], "_")), &url);
    }
}

pub(crate) fn import_json(state: AppState, file: web_sys::File) {
    spawn_local(async move {
        let Ok(bytes) = idb::read_file_bytes(&file, chat_core::conversation::MAX_IMPORT_BYTES).await else {
            return say(state, "文件无法读取或过大", "File unreadable or too large");
        };
        let Ok(text) = std::str::from_utf8(&bytes) else { return say(state, "不是有效的 JSON", "Not valid JSON") };
        match Conversation::from_json(text) {
            Ok(mut conv) => {
                conv = conv.without_skills().without_memory_permissions();
                conv.id = Uuid::new_v4();
                state.cursor.set(ConversationCursor::latest(&conv));
                state.conversation.set(conv);
                state.storage.set(Storage::Local);
                persist(state);
                say(state, "已导入为本机对话", "Imported as a local conversation");
            }
            Err(_) => say(state, "对话文件无效", "Invalid conversation file"),
        }
    });
}

pub(crate) fn save_skills_local(state: AppState) {
    let ok = state
        .skills
        .with_untracked(|s| s.to_toml().ok())
        .is_some_and(|toml| idb::storage_set("chat.skills.toml.v1", &toml));
    say(state, if ok { "Skills 已保存到本机" } else { "Skills 保存失败" }, if ok { "Skills saved locally" } else { "Could not save skills" });
}

pub(crate) fn apply_catalog(state: AppState) {
    let src = state.catalog_source.get_untracked();
    match chat_core::Catalog::from_toml(&src) {
        Ok(cat) => {
            idb::storage_set("chat.catalog.toml.v1", &src);
            state.catalog.set_value(cat);
            state.catalog_revision.update(|r| *r += 1);
            say(state, "模型目录已应用并保存", "Catalog applied and saved");
        }
        Err(e) => state.status.set(format!("{}: {e}", t(state.chinese.get_untracked(), "目录无效", "Invalid catalog"))),
    }
}

pub(crate) fn start_live_session(state: AppState) {
    if state.realtime_request.get_untracked().is_some() {
        return;
    }
    let zh = state.chinese.get_untracked();
    let translate = state.live_is_translation.get_untracked();
    let usage = if translate { "live_translation" } else { "live_conversation" };
    let voice = state.realtime_voice.get_untracked();
    let target_lang = state.live_target_lang.get_untracked();
    let id = Uuid::new_v4();

    if state.mode.get_untracked() == ConnectionMode::Server {
        state.realtime_request.set(Some(id));
        state.realtime_transcript.set(String::new());
        spawn_local(async move {
            let res: Result<(), ()> = async {
                let tok = session_token(state).await.ok_or(())?;
                let v = request("GET", "/api/live/models", None, Some(&tok)).await?.ok_or(())?;
                let q = v.get("usages").and_then(Value::as_array)
                    .and_then(|a| a.iter().find(|u| u.get("usage").and_then(Value::as_str) == Some(usage)).or_else(|| a.first()))
                    .ok_or(())?;
                let eph = request("POST", "/api/live/ephemeral", Some(&json!({
                    "usage": q["usage"].as_str().unwrap_or(usage),
                    "request_id": Uuid::new_v4(),
                    "expected_model_id": q["model_id"],
                    "expected_quote_id": q["quote_id"],
                    "expected_reservation_microusd": q["reservation_microusd"],
                    "target_language": translate.then_some(target_lang),
                    "voice": voice
                })), Some(&tok)).await?.ok_or(())?;
                let token = eph["ephemeral_token"].as_str().ok_or(())?.to_owned();
                let msg = format!("[Server ephemeral session granted · token {}…]\n", &token[..token.len().min(10)]);
                state.realtime_transcript.update(|t| t.push_str(&msg));
                refresh_server_budget(state).await;
                Ok(())
            }.await;
            if res.is_err() {
                say(state, "无法获取服务器实时会话", "Could not start server live session");
            }
            state.realtime_request.set(None);
        });
        return;
    }

    let Some((_, model)) = state.model_for_usage(usage) else {
        return say(state, "请在设置中选择实时/同传模型", "Select a live or translation model in Settings");
    };
    let key = state.key_for_provider(&model.provider);
    if key.is_empty() {
        return say(state, "请先填写对应供应商密钥", "Enter this provider's API key first");
    }

    if chat_providers::gemini_live::supports_any_live(&model) {
        state.realtime_request.set(Some(id));
        state.realtime_transcript.set(String::new());
        let setup = if translate && chat_providers::gemini_live::supports_translation_model(&model) {
            chat_providers::gemini_live::BidiGenerateContentSetup::translation(&target_lang, true)
        } else {
            chat_providers::gemini_live::BidiGenerateContentSetup {
                system_instruction: state.composed_instructions().ok().flatten(),
                response_modalities: vec!["TEXT".into()],
                voice_name: Some(voice),
                thinking_level: Some("low".into()),
                target_language_code: None,
                echo_target_language: None,
            }
        };
        let prompt = state.draft.get_untracked();
        let (fut, handle) = abortable(async move {
            let mut sock = chat_providers::gemini_live::BrowserSocket::connect(&model, key, &setup).await.map_err(|_| ())?;
            let greeting = if prompt.trim().is_empty() { "Hello" } else { prompt.trim() };
            let _ = sock.send(chat_providers::gemini_live::Command::SendText(greeting)).await;
            while let Ok(ev) = sock.next_event().await {
                match ev {
                    chat_providers::gemini_live::Event::TextDelta(t)
                    | chat_providers::gemini_live::Event::OutputTranscription(t) => {
                        state.realtime_transcript.update(|s| s.push_str(&t));
                    }
                    chat_providers::gemini_live::Event::TurnComplete => break,
                    _ => {}
                }
            }
            let _ = sock.close().await;
            Ok::<_, ()>(())
        });
        state.live_abort.set_value(Some(handle));
        spawn_local(async move {
            if let Ok(Err(())) = fut.await {
                say(state, "Gemini Live 连接失败", "Gemini Live connection failed");
            }
            state.live_abort.set_value(None);
            state.realtime_request.set(None);
        });
        return;
    }

    state.realtime_request.set(Some(id));
    state.realtime_transcript.set(String::new());
    let (direct_multipart, secret_url, calls_url, session_json) = if chat_providers::openai_live::supports_model(&model) {
        let cfg = chat_providers::openai_live::SessionStartConfig {
            instructions: state.composed_instructions().ok().flatten(),
            audio: chat_providers::openai_live::LiveAudioConfig { voice, ..Default::default() },
            delegation: None,
            standby: None,
        };
        let (Ok(calls), Ok(payload)) = (chat_providers::openai_live::http_endpoint(&model), cfg.session_payload(&model)) else {
            state.realtime_request.set(None);
            return say(state, "Live 模型配置无效", "Invalid live model configuration");
        };
        (true, String::new(), calls.to_string(), payload.to_string())
    } else if chat_providers::openai_realtime::supports_translation_model(&model) {
        let mut tr = chat_providers::openai_realtime::TranslationSession::new(&target_lang);
        tr.voice = Some(voice);
        let (Ok(sec), Ok(calls), Ok(payload)) = (
            chat_providers::openai_realtime::translation_client_secret_endpoint(&model),
            chat_providers::openai_realtime::calls_endpoint(&model),
            tr.client_secret_request(&model),
        ) else {
            state.realtime_request.set(None);
            return say(state, "同传模型配置无效", "Invalid translation model configuration");
        };
        (false, sec.to_string(), calls.to_string(), payload.to_string())
    } else if chat_providers::openai_realtime::supports_live_model(&model) {
        let (Ok(sec), Ok(calls)) = (
            chat_providers::openai_realtime::realtime_client_secret_endpoint(&model),
            chat_providers::openai_realtime::calls_endpoint(&model),
        ) else {
            state.realtime_request.set(None);
            return say(state, "Realtime 模型配置无效", "Invalid realtime model configuration");
        };
        let s = json!({"expires_after":{"anchor":"created_at","seconds":60},"session":{"type":"realtime","model":model.model_id,"audio":{"output":{"voice":voice}},"max_output_tokens":1024}}).to_string();
        (false, sec.to_string(), calls.to_string(), s)
    } else {
        state.realtime_request.set(None);
        return say(state, "该模型不支持浏览器实时会话", "Model does not support browser live sessions");
    };

    let cb = wasm_bindgen::closure::Closure::wrap(Box::new(move |d: String| state.realtime_transcript.update(|t| t.push_str(&d))) as Box<dyn FnMut(String)>);
    let pricing = model.pricing.clone();
    spawn_local(async move {
        let started = js_sys::Date::now();
        let r = idb::realtime_start_webrtc(&id.to_string(), &secret_url, &calls_url, &key, &session_json, direct_multipart, &cb).await;
        let secs = ((js_sys::Date::now() - started) / 1000.0) as u64;
        record_spend(state, "live", &pricing, UsageMetrics { seconds: secs, requests: 1, ..Default::default() });
        if r.is_err() {
            state.status.set(t(zh, "实时会话失败", "Live session failed").into());
        }
        state.realtime_request.set(None);
        drop(cb);
    });
}

pub(crate) fn stop_live_session(state: AppState) {
    state.live_abort.update_value(|h| { if let Some(h) = h.take() { h.abort(); } });
    if let Some(id) = state.realtime_request.get_untracked() {
        idb::realtime_stop(&id.to_string());
    }
    state.realtime_request.set(None);
}

// ------------------------------------------------------------------ PIV / Memory & Skills server sync

pub(crate) fn load_piv(state: AppState) {
    if state.piv_busy.get_untracked() {
        return;
    }
    state.piv_busy.set(true);
    spawn_local(async move {
        if let Some(tok) = session_token(state).await
            && let Ok(Some(v)) = request("GET", "/api/piv", None, Some(&tok)).await
            && let Some(arr) = v.get("credentials").and_then(Value::as_array)
        {
            state.piv_items.set(arr.iter().map(|c| crate::state::PivCredentialItem {
                id: c["id"].as_str().unwrap_or("").into(),
                label: c["label"].as_str().unwrap_or("").into(),
                subject_cn: c["subject_cn"].as_str().unwrap_or("—").into(),
                active: c["active"].as_bool().unwrap_or(false),
            }).collect());
        } else {
            say(state, "无法加载 PIV 证书", "Could not load PIV credentials");
        }
        state.piv_busy.set(false);
    });
}

pub(crate) fn enroll_piv(state: AppState) {
    if state.piv_busy.get_untracked() {
        return;
    }
    let label = state.piv_label.get_untracked();
    let pem = state.piv_cert_pem.get_untracked();
    let totp = state.piv_totp.get_untracked();
    let clean_b64: String = pem.lines().filter(|l| !l.trim_start().starts_with("-----")).collect::<Vec<_>>().join("");
    state.piv_busy.set(true);
    spawn_local(async move {
        let ok = if let Some(tok) = session_token(state).await {
            let mut body = json!({ "label": label.trim() });
            if !clean_b64.trim().is_empty() { body["cert_der_base64"] = json!(clean_b64); }
            if !totp.trim().is_empty() { body["totp_code"] = json!(totp.trim()); }
            request("POST", "/api/piv", Some(&body), Some(&tok)).await.is_ok()
        } else { false };
        state.piv_busy.set(false);
        if ok {
            state.piv_cert_pem.set(String::new());
            state.piv_totp.set(String::new());
            load_piv(state);
        } else {
            say(state, "PIV 注册失败", "PIV enrollment failed");
        }
    });
}

pub(crate) fn revoke_piv(state: AppState, id: String) {
    state.piv_busy.set(true);
    spawn_local(async move {
        let ok = if let Some(tok) = session_token(state).await {
            request("DELETE", &format!("/api/piv/{id}"), None, Some(&tok)).await.is_ok()
        } else { false };
        state.piv_busy.set(false);
        if ok { load_piv(state); } else { say(state, "撤销 PIV 失败", "Could not revoke PIV credential"); }
    });
}

pub(crate) fn sync_memory_server(state: AppState, push: bool) {
    let zh = state.chinese.get_untracked();
    spawn_local(async move {
        let Some(tok) = session_token(state).await else { return say(state, "请先登录", "Sign in first") };
        if push {
            let Ok(mem_json) = state.memory.with_untracked(|m| m.to_json()) else { return };
            let rev = state.memory_revision.get_untracked();
            match request("PUT", "/api/memory", Some(&json!({"memory_json": mem_json, "expected_revision": rev})), Some(&tok)).await {
                Ok(Some(v)) => {
                    state.memory_revision.set(v["revision"].as_i64());
                    state.dream_status.set(t(zh, "已上传记忆到服务器", "Uploaded memory to server").into());
                }
                _ => state.dream_status.set(t(zh, "上传记忆失败", "Memory upload failed").into()),
            }
        } else if let Ok(Some(v)) = request("GET", "/api/memory", None, Some(&tok)).await
            && let Some(json) = v["memory_json"].as_str()
            && let Some(owner) = request("GET", "/api/account", None, Some(&tok)).await.ok().flatten().and_then(|a| a["user_id"].as_str().and_then(|s| Uuid::parse_str(s).ok()))
            && let Ok(store) = MemoryStore::from_json(owner, json)
        {
            state.memory_revision.set(v["revision"].as_i64());
            state.memory.set(store);
            state.dream_status.set(t(zh, "已从服务器拉取记忆", "Downloaded memory from server").into());
        } else {
            state.dream_status.set(t(zh, "拉取记忆失败", "Could not fetch memory").into());
        }
    });
}

pub(crate) fn sync_skills_server(state: AppState, push: bool) {
    spawn_local(async move {
        let Some(tok) = session_token(state).await else { return say(state, "请先登录", "Sign in first") };
        if push {
            let Ok(toml) = state.skills.with_untracked(|s| s.to_toml()) else { return };
            let rev = state.skills_revision.get_untracked();
            match request("PUT", "/api/skills", Some(&json!({"toml": toml, "expected_revision": rev})), Some(&tok)).await {
                Ok(Some(v)) => {
                    state.skills_revision.set(v["revision"].as_i64());
                    say(state, "已同步 Skills 到服务器", "Synced skills to server");
                }
                _ => say(state, "同步 Skills 失败", "Could not sync skills"),
            }
        } else if let Ok(Some(v)) = request("GET", "/api/skills", None, Some(&tok)).await
            && let Some(toml) = v["toml"].as_str()
            && let Ok(lib) = chat_core::skills::SkillLibrary::from_toml(toml)
        {
            state.skills_revision.set(v["revision"].as_i64());
            state.skills.set(lib);
            say(state, "已从服务器加载 Skills", "Loaded skills from server");
        } else {
            say(state, "加载服务器 Skills 失败", "Could not load server skills");
        }
    });
}

pub(crate) fn export_encrypted_memory(state: AppState) {
    let pass = Zeroizing::new(state.mem_passphrase.get_untracked());
    let conf = Zeroizing::new(state.mem_passphrase_confirm.get_untracked());
    if pass.len() < 12 || pass.as_str() != conf.as_str() {
        return say(state, "请填写至少 12 位一致的加密口令", "Enter matching passphrases of at least 12 characters");
    }
    let mem = state.memory.get_untracked();
    let Ok(json) = mem.to_json() else { return };
    let mut payload = Vec::with_capacity(16 + json.len());
    payload.extend_from_slice(mem.owner().as_bytes());
    payload.extend_from_slice(json.as_bytes());
    spawn_local(async move {
        let ok = if let Ok(val) = idb::run_archive_worker("encrypt-memory", js_sys::Uint8Array::from(payload.as_slice()), &pass, "").await {
            let arr = js_sys::Uint8Array::new(&val);
            let bytes = arr.to_vec();
            if bytes.len() > 16
                && let Ok(url) = idb::bytes_to_blob_url(&bytes[16..], "application/octet-stream")
                && let Ok(id) = Uuid::from_slice(&bytes[..16])
            {
                let _ = idb::memory_save(&format!("memory-{}.chatmem", id), &url).await;
                idb::trigger_download(&format!("memory-{}.chatmem", id), &url);
                true
            } else { false }
        } else { false };
        state.mem_passphrase.set(String::new());
        state.mem_passphrase_confirm.set(String::new());
        say(state, if ok { "加密记忆已备份" } else { "记忆加密备份失败" }, if ok { "Encrypted memory backed up" } else { "Encrypted memory backup failed" });
    });
}

pub(crate) fn bind_usage(state: AppState, usage: &str, model: &str) {
    let src = state.catalog_source.get_untracked();
    let Some(cap) = chat_core::standard_usage_roles().iter().find(|(u, _)| *u == usage).map(|(_, c)| *c) else { return };
    match chat_core::catalog_edit::update_route(&src, usage, cap, model) {
        Ok(next) => {
            state.catalog_source.set(next);
            apply_catalog(state);
            if usage == "conversation" {
                state.selected_model.set(model.to_owned());
            }
        }
        Err(_) => say(state, "该模型不支持此用途", "That model does not support this usage"),
    }
}
