//! Tabbed settings modal.
use super::pick_file;
use crate::{
    actions,
    catalog_form::CatalogForm,
    i18n::{answer_language_label, capability_label, format_usd, mode_label, speech_language_label, storage_label, t, usage_role_label},
    state::{ActiveModal, AppState, SettingsTab},
    themes::Theme,
};
use chat_core::{AnswerLanguage, Capability, ConnectionMode, Storage};
use leptos::prelude::*;

const TABS: [(SettingsTab, &str, &str); 6] = [
    (SettingsTab::General, "常规与外观", "General"),
    (SettingsTab::Models, "模型与用途", "Models & routing"),
    (SettingsTab::KeysBudget, "密钥与费用", "Keys & budget"),
    (SettingsTab::Memory, "记忆", "Memory"),
    (SettingsTab::Skills, "Skills", "Skills"),
    (SettingsTab::AccountSecurity, "账户与安全", "Account & security"),
];

#[component]
pub(crate) fn SettingsModal(state: AppState) -> impl IntoView {
    let zh = state.chinese;
    let current = move || match state.active_modal.get() {
        ActiveModal::Settings(t) => Some(t),
        _ => None,
    };
    view! {
        <div class="modal-backdrop" class:open=move || current().is_some() on:click=move |_| state.active_modal.set(ActiveModal::None)>
            <div class="modal glass" role="dialog" aria-label="Settings" on:click=|ev| ev.stop_propagation()>
                <div class="modal-head">
                    <h2>{move || t(zh.get(), "设置", "Settings")}</h2>
                    <button type="button" class="btn-ghost icon" aria-label="Close" on:click=move |_| state.active_modal.set(ActiveModal::None)>"×"</button>
                </div>
                <div class="tabs" role="tablist">
                    {TABS.into_iter().map(|(tab, z, e)| view! {
                        <button type="button" role="tab" class="tab" class:active=move || current() == Some(tab)
                            on:click=move |_| state.active_modal.set(ActiveModal::Settings(tab))>{move || t(zh.get(), z, e)}</button>
                    }).collect_view()}
                </div>
                <div class="modal-body">
                    <div class="pane" class:hidden=move || current() != Some(SettingsTab::General)><General state=state/></div>
                    <div class="pane" class:hidden=move || current() != Some(SettingsTab::Models)><Models state=state/></div>
                    <div class="pane" class:hidden=move || current() != Some(SettingsTab::KeysBudget)><KeysBudget state=state/></div>
                    <div class="pane" class:hidden=move || current() != Some(SettingsTab::Memory)><Memory state=state/></div>
                    <div class="pane" class:hidden=move || current() != Some(SettingsTab::Skills)><Skills state=state/></div>
                    <div class="pane" class:hidden=move || current() != Some(SettingsTab::AccountSecurity)><Account state=state/></div>
                </div>
            </div>
        </div>
    }
}

#[component]
fn General(state: AppState) -> impl IntoView {
    let zh = state.chinese;
    view! {
        <section class="panel-card">
            <h3 class="panel-title">{move || t(zh.get(), "主题", "Theme")}</h3>
            <div class="theme-grid">
                {Theme::ALL.into_iter().map(|th| {
                    let (bg, surface, accent) = th.swatches();
                    view! {
                        <button type="button" class="theme-card" class:active=move || state.theme.get() == th
                            on:click=move |_| { state.theme.set(th); crate::themes::apply_theme(th); actions::save_prefs(state); }>
                            <span class="swatch" style=format!("background:{bg}")><i style=format!("background:{surface}")></i><i style=format!("background:{accent}")></i></span>
                            <span>{move || th.label(zh.get())}</span>
                        </button>
                    }
                }).collect_view()}
            </div>
        </section>
        <section class="panel-card form-grid">
            <label class="field-item"><span>{move || t(zh.get(), "界面语言", "Interface language")}</span>
                <select aria-label="Interface language" prop:value=move || if zh.get() { "zh" } else { "en" } on:change=move |ev| { zh.set(event_target_value(&ev) == "zh"); actions::save_prefs(state); }>
                    <option value="zh">"中文"</option><option value="en">"English"</option></select></label>
            <label class="field-item"><span>{move || t(zh.get(), "字体大小", "Font size")}: {move || format!("{}px", state.font_size.get())}</span>
                <input type="range" min="12" max="24" aria-label="Font size" prop:value=move || state.font_size.get().to_string()
                    on:input=move |ev| { if let Ok(v) = event_target_value(&ev).parse::<u16>() { state.font_size.set(v); crate::themes::apply_font_size(v); actions::save_prefs(state); } }/></label>
            <label class="field-item"><span>{move || t(zh.get(), "默认回答语言", "Default answer language")}</span>
                <select aria-label="Answer language" prop:value=move || state.answer_language.get().key() on:change=move |ev| { if let Some(l) = AnswerLanguage::from_key(&event_target_value(&ev)) { state.answer_language.set(l); actions::save_prefs(state); } }>
                    {AnswerLanguage::ALL.into_iter().map(|l| view! { <option value=l.key()>{move || answer_language_label(l, zh.get())}</option> }).collect_view()}</select></label>
            <label class="field-item"><span>{move || t(zh.get(), "默认朗读语言", "Default read-aloud language")}</span>
                <select aria-label="Read aloud language" prop:value=move || state.tts_language.get().key() on:change=move |ev| { if let Some(l) = AnswerLanguage::from_key(&event_target_value(&ev)) { state.tts_language.set(l); actions::save_prefs(state); } }>
                    {AnswerLanguage::ALL.into_iter().map(|l| view! { <option value=l.key()>{move || speech_language_label(l, zh.get())}</option> }).collect_view()}</select></label>
            <label class="field-item"><span>{move || t(zh.get(), "新对话存储", "Chat storage")}</span>
                <select aria-label="Chat storage mode" prop:value=move || match state.storage.get() { Storage::Synced => "synced", Storage::Local => "local", Storage::Temporary => "temporary" }
                    on:change=move |ev| { state.storage.set(match event_target_value(&ev).as_str() { "local" => Storage::Local, "temporary" => Storage::Temporary, _ => Storage::Synced }); actions::save_prefs(state); }>
                    {[Storage::Synced, Storage::Local, Storage::Temporary].into_iter().map(|s| view! { <option value=match s { Storage::Synced => "synced", Storage::Local => "local", Storage::Temporary => "temporary" }>{move || storage_label(s, zh.get())}</option> }).collect_view()}</select></label>
            <label class="check"><input type="checkbox" prop:checked=move || state.streaming.get() on:change=move |ev| state.streaming.set(event_target_checked(&ev))/>{move || t(zh.get(), "流式输出", "Stream replies")}</label>
        </section>
    }
}

#[component]
fn Models(state: AppState) -> impl IntoView {
    let zh = state.chinese;
    let pending = RwSignal::new(false);
    let options_for = move |cap: Capability| {
        let _ = state.catalog_revision.get();
        state.catalog.with_value(|c| c.by_capability(cap).map(|(id, m)| (id.to_owned(), m.name.clone())).collect::<Vec<_>>())
    };
    view! {
        <section class="panel-card">
            <h3 class="panel-title">{move || t(zh.get(), "用途 → 模型", "Usage → model")}</h3>
            <p class="subtle">{move || t(zh.get(), "每个应用场景独立选择模型；列表按功能分类，而非厂商。", "Pick a model per task. Models are grouped by capability, not vendor.")}</p>
            <div class="usage-grid">
                {chat_core::standard_usage_roles().iter().map(|&(usage, cap)| view! {
                    <label class="field-item"><span>{move || usage_role_label(usage, zh.get())}<em>{move || format!(" · {}", capability_label(cap, zh.get()))}</em></span>
                        <select aria-label=format!("Usage {usage}")
                            prop:value=move || { let _ = state.catalog_revision.get(); state.catalog.with_value(|c| c.routes.get(usage).map(|r| r.model.clone()).unwrap_or_default()) }
                            on:change=move |ev| actions::bind_usage(state, usage, &event_target_value(&ev))>
                            <option value="">"—"</option>
                            {move || options_for(cap).into_iter().map(|(id, name)| { let v = id.clone(); view! { <option value=v selected=move || state.catalog.with_value(|c| c.routes.get(usage).is_some_and(|r| r.model == id))>{name}</option> } }).collect_view()}
                        </select></label>
                }).collect_view()}
            </div>
        </section>
        <section class="panel-card">
            <h3 class="panel-title">{move || t(zh.get(), "模型目录（按功能）", "Model catalog (by capability)")}</h3>
            <select aria-label="Capability filter" prop:value=move || state.catalog_capability_filter.get() on:change=move |ev| state.catalog_capability_filter.set(event_target_value(&ev))>
                <option value="all">{move || t(zh.get(), "全部功能", "All capabilities")}</option>
                {[Capability::Chat, Capability::ImageGeneration, Capability::Ocr, Capability::Search, Capability::Tts, Capability::Asr, Capability::Live, Capability::Translation].into_iter().map(|c| view! { <option value=chat_core::catalog_edit::capability_name(c)>{move || capability_label(c, zh.get())}</option> }).collect_view()}
            </select>
            <div class="catalog-list">
                {move || {
                    let _ = state.catalog_revision.get();
                    let filter = state.catalog_capability_filter.get();
                    state.catalog.with_value(|c| c.models.iter()
                        .filter(|(_, m)| filter == "all" || m.capabilities.iter().any(|cap| chat_core::catalog_edit::capability_name(*cap) == filter))
                        .map(|(id, m)| (id.clone(), m.name.clone(), m.provider.clone(), m.capabilities.iter().map(|c| capability_label(*c, false)).collect::<Vec<_>>().join(" · ")))
                        .collect::<Vec<_>>()).into_iter().map(|(id, name, provider, caps)| view! {
                        <div class="catalog-row"><strong>{name}</strong><span class="badge">{provider}</span><span class="subtle">{caps}</span><code>{id}</code></div>
                    }).collect_view()
                }}
            </div>
        </section>
        <CatalogForm chinese=zh source=state.catalog_source pending=pending/>
        <section class="panel-card">
            <h3 class="panel-title">"TOML"</h3>
            <p class="subtle">{move || t(zh.get(), "热插拔：编辑后点击应用即可生效，无需重启。不要在此存放密钥。", "Hot-pluggable: edit and apply with no restart. Never store keys here.")}</p>
            <textarea class="toml" aria-label="Model catalog TOML" rows="12" prop:value=move || state.catalog_source.get() on:input=move |ev| state.catalog_source.set(event_target_value(&ev))></textarea>
            <div class="btn-row">
                <button type="button" class="btn-primary" on:click=move |_| actions::apply_catalog(state)>{move || t(zh.get(), "验证、应用并保存", "Validate, apply & save")}</button>
                <button type="button" class="btn-secondary" on:click=move |_| { state.catalog_source.set(crate::state::DEFAULT_CATALOG_TOML.to_owned()); actions::apply_catalog(state); }>{move || t(zh.get(), "恢复默认", "Reset to default")}</button>
            </div>
        </section>
    }
}

#[component]
fn KeysBudget(state: AppState) -> impl IntoView {
    let zh = state.chinese;
    let key_field = move |label: &'static str, sig: RwSignal<String>| view! {
        <label class="field-item"><span>{label}</span>
            <input type="password" autocomplete="off" aria-label=format!("{label} API key") placeholder="sk-…" prop:value=move || sig.get() on:input=move |ev| sig.set(event_target_value(&ev))/></label>
    };
    view! {
        <section class="panel-card">
            <h3 class="panel-title">{move || t(zh.get(), "连接模式", "Connection mode")}</h3>
            <div class="seg">
                {[ConnectionMode::Byok, ConnectionMode::Server].into_iter().map(|m| view! {
                    <button type="button" class="seg-btn" class:active=move || state.mode.get() == m on:click=move |_| { state.mode.set(m); actions::save_prefs(state); }>{move || mode_label(m, zh.get())}</button>
                }).collect_view()}
            </div>
            <p class="subtle">{move || t(zh.get(), "BYOK：浏览器直连供应商，密钥仅保存在内存中，刷新后需重新输入。服务器模式使用服务器配置的密钥与模型。", "BYOK talks to providers directly; keys stay in memory only and are cleared on refresh. Server mode uses the server's keys and models.")}</p>
        </section>
        <section class="panel-card form-grid">
            <h3 class="panel-title">{move || t(zh.get(), "供应商密钥（每家一个）", "Provider keys (one per provider)")}</h3>
            {key_field("OpenAI", state.openai_key)}
            {key_field("DeepSeek", state.deepseek_key)}
            {key_field("Google Gemini", state.gemini_key)}
            {key_field("Agnes AI", state.agnes_key)}
            {key_field("Custom", state.custom_key)}
        </section>
        <section class="panel-card">
            <h3 class="panel-title">{move || t(zh.get(), "费用（美元，自动结算）", "Spend (USD, auto-settled)")}</h3>
            <p class="big">{move || state.budget_pill_text()}</p>
            <label class="field-item"><span>{move || t(zh.get(), "费用上限（留空 = 不限）", "Spend limit (blank = unlimited)")}</span>
                <input inputmode="decimal" aria-label="Spend limit USD" placeholder="e.g. 20.00" prop:value=move || state.limit_input_usd.get()
                    on:input=move |ev| state.limit_input_usd.set(event_target_value(&ev)) on:change=move |_| actions::set_limit_from_input(state)/></label>
            <p class="subtle">{move || format!("{}: {}", t(zh.get(), "已花费", "Spent"), format_usd(state.spent_microusd.get()))}</p>
        </section>
        <crate::server_models::ServerModels chinese=zh signed_in=state.signed_in session=state.session/>
    }
}

#[component]
fn Memory(state: AppState) -> impl IntoView {
    let zh = state.chinese;
    let dis = Signal::derive(|| false);
    view! {
        <section class="panel-card">
            <h3 class="panel-title">{move || t(zh.get(), "记忆（L1 / L2）", "Memory (L1 / L2)")}</h3>
            <label class="check"><input type="checkbox" aria-label="Enable memory" prop:checked=move || state.memory.with(|m| m.enabled())
                on:change=move |ev| { let on = event_target_checked(&ev); state.memory.update(|m| { let _ = m.set_enabled(on); }); }/>{move || t(zh.get(), "启用记忆", "Enable memory")}</label>
            <label class="check"><input type="checkbox" aria-label="Conversation memory read" prop:checked=move || state.conv_mem_read.get() on:change=move |ev| state.conv_mem_read.set(event_target_checked(&ev))/>{move || t(zh.get(), "本对话允许读取记忆", "Allow reading memory in this chat")}</label>
            <label class="check"><input type="checkbox" aria-label="Conversation memory write" prop:checked=move || state.conv_mem_write.get() on:change=move |ev| state.conv_mem_write.set(event_target_checked(&ev))/>{move || t(zh.get(), "本对话允许写入记忆", "Allow writing memory in this chat")}</label>
            <p class="subtle">{move || t(zh.get(), "L1 由 L2 定期离线总结生成，不可直接编辑；推荐通过对话让模型修改 L2，再手动触发总结。", "L1 is generated offline from L2 and is read-only. Prefer asking the model to change L2 in chat, then trigger a summary.")}</p>
            <h4>"L1"</h4>
            <pre class="l1">{move || state.memory.with(|m| m.user_summary().map(str::to_owned)).unwrap_or_else(|| t(zh.get(), "（尚无总结）", "(no summary yet)").to_owned())}</pre>
            <div class="btn-row">
                <button type="button" class="btn-primary" disabled=move || state.dream_busy.get() on:click=move |_| actions::dream_now(state)>{move || t(zh.get(), "立即总结更新 L1", "Update L1 now")}</button>
                <button type="button" class="btn-secondary" disabled=move || !state.signed_in.get() on:click=move |_| actions::sync_memory_server(state, true)>{move || t(zh.get(), "上传至服务器", "Sync up")}</button>
                <button type="button" class="btn-secondary" disabled=move || !state.signed_in.get() on:click=move |_| actions::sync_memory_server(state, false)>{move || t(zh.get(), "从服务器拉取", "Sync down")}</button>
                <label class="field-item inline"><span>{move || t(zh.get(), "间隔(秒)", "Interval (s)")}</span>
                    <input type="number" min="60" aria-label="Dream interval" prop:value=move || state.dream_interval_secs.get().to_string()
                        on:change=move |ev| { if let Ok(v) = event_target_value(&ev).parse::<i64>() { state.dream_interval_secs.set(v.max(60)); state.memory.update(|m| { let _ = m.set_summary_interval_seconds(v.max(60) as u64); }); } }/></label>
            </div>
            <p class="subtle" role="status">{move || state.dream_status.get()}</p>
        </section>
        <section class="panel-card">
            <h4>"L2"</h4>
            <div class="fact-list">
                {move || state.memory.with(|m| m.user_facts().cloned().collect::<Vec<_>>()).into_iter().map(|f| {
                    let id = f.id; let (c, tx, tg) = (f.category.clone(), f.text.clone(), f.tags.iter().cloned().collect::<Vec<_>>().join(", "));
                    view! { <div class="fact"><span class="badge">{f.category.clone()}</span><span class="fact-text">{f.text.clone()}</span>
                        <button type="button" class="btn-ghost sm" on:click=move |_| { state.fact_edit_id.set(Some(id)); state.fact_category.set(c.clone()); state.fact_text.set(tx.clone()); state.fact_tags.set(tg.clone()); }>{t(zh.get_untracked(), "编辑", "Edit")}</button>
                        <button type="button" class="btn-ghost sm" on:click=move |_| state.memory.update(|m| { let _ = m.user_delete(id); })>{t(zh.get_untracked(), "删除", "Delete")}</button></div> }
                }).collect_view()}
            </div>
            <div class="form-grid">
                <input aria-label="Fact category" placeholder="category" prop:value=move || state.fact_category.get() on:input=move |ev| state.fact_category.set(event_target_value(&ev))/>
                <input aria-label="Fact tags" placeholder="tags, comma separated" prop:value=move || state.fact_tags.get() on:input=move |ev| state.fact_tags.set(event_target_value(&ev))/>
            </div>
            <textarea aria-label="Fact text" rows="3" prop:value=move || state.fact_text.get() on:input=move |ev| state.fact_text.set(event_target_value(&ev))></textarea>
            <button type="button" class="btn-secondary" on:click=move |_| actions::upsert_fact(state)>{move || if state.fact_edit_id.get().is_some() { t(zh.get(), "更新条目", "Update fact") } else { t(zh.get(), "添加条目", "Add fact") }}</button>
        </section>
        <crate::transcript_memory::TranscriptMemory memory=state.memory chinese=zh status=state.dream_status disabled=dis/>
        <section class="panel-card">
            <h3 class="panel-title">{move || t(zh.get(), "加密记忆备份", "Encrypted memory backup")}</h3>
            <div class="form-grid">
                <input type="password" autocomplete="off" aria-label="Memory passphrase" placeholder=move || t(zh.get(), "备份加密口令（≥12位）", "Passphrase (>=12 chars)") prop:value=move || state.mem_passphrase.get() on:input=move |ev| state.mem_passphrase.set(event_target_value(&ev))/>
                <input type="password" autocomplete="off" aria-label="Confirm memory passphrase" placeholder=move || t(zh.get(), "确认口令", "Confirm passphrase") prop:value=move || state.mem_passphrase_confirm.get() on:input=move |ev| state.mem_passphrase_confirm.set(event_target_value(&ev))/>
            </div>
            <button type="button" class="btn-secondary" on:click=move |_| actions::export_encrypted_memory(state)>{move || t(zh.get(), "导出加密记忆", "Export encrypted memory")}</button>
        </section>
    }
}

#[component]
fn Skills(state: AppState) -> impl IntoView {
    let zh = state.chinese;
    view! {
        <section class="panel-card">
            <h3 class="panel-title">"Skills"</h3>
            <p class="subtle">{move || t(zh.get(), "Skill 是针对特定功能的定制注入提示词。可勾选多个同时启用。", "A skill is a custom prompt injected for a specific job. Enable several at once.")}</p>
            <div class="skill-list">
                {move || state.skills.with(|s| s.skills.keys().cloned().collect::<Vec<_>>()).into_iter().map(|name| {
                    let n1 = name.clone(); let n1b = name.clone(); let n2 = name.clone(); let n3 = name.clone();
                    view! { <div class="skill-row">
                        <label class="check"><input type="checkbox" prop:checked=move || state.active_skills.with(|a| a.contains(&n1))
                            on:change={let n = n1b.clone(); move |ev| { let on = event_target_checked(&ev); state.active_skills.update(|a| { a.retain(|x| x != &n); if on { a.push(n.clone()); } }); }}/>{name.clone()}</label>
                        <button type="button" class="btn-ghost sm" on:click=move |_| { state.skill_name.set(n2.clone()); state.skill_prompt.set(state.skills.with_untracked(|s| s.skills.get(&n2).cloned().unwrap_or_default())); }>{t(zh.get_untracked(), "编辑", "Edit")}</button>
                        <button type="button" class="btn-ghost sm" on:click=move |_| { state.skills.update(|s| { s.remove(&n3); }); state.active_skills.update(|a| a.retain(|x| x != &n3)); }>{t(zh.get_untracked(), "删除", "Delete")}</button></div> }
                }).collect_view()}
            </div>
            <input aria-label="Skill name" placeholder=move || t(zh.get(), "Skill 名称", "Skill name") prop:value=move || state.skill_name.get() on:input=move |ev| state.skill_name.set(event_target_value(&ev))/>
            <textarea aria-label="Skill prompt" rows="6" placeholder=move || t(zh.get(), "提示词内容", "Prompt instructions") prop:value=move || state.skill_prompt.get() on:input=move |ev| state.skill_prompt.set(event_target_value(&ev))></textarea>
            <div class="btn-row">
                <button type="button" class="btn-primary" on:click=move |_| {
                    let (n, p) = (state.skill_name.get_untracked().trim().to_owned(), state.skill_prompt.get_untracked());
                    let mut r = Ok(()); state.skills.update(|s| r = s.upsert(n, p));
                    if r.is_ok() { actions::save_skills_local(state); } else { state.status.set(t(zh.get_untracked(), "Skill 名称或内容无效", "Invalid skill name or content").into()); }
                }>{move || t(zh.get(), "保存 Skill", "Save skill")}</button>
                <button type="button" class="btn-secondary" on:click=move |_| {
                    state.draft.set(t(zh.get_untracked(), "请和我一起设计一个 Skill（定制注入提示词）。先问我它要完成什么任务，然后给出名称和完整提示词。", "Help me design a skill (a custom injected prompt). First ask what job it should do, then give me a name and the full prompt.").to_owned());
                    state.active_modal.set(ActiveModal::None);
                }>{move || t(zh.get(), "与 AI 协作编写", "Write with AI")}</button>
                <button type="button" class="btn-secondary" disabled=move || !state.signed_in.get() on:click=move |_| actions::sync_skills_server(state, true)>{move || t(zh.get(), "同步到服务器", "Push to server")}</button>
                <button type="button" class="btn-secondary" disabled=move || !state.signed_in.get() on:click=move |_| actions::sync_skills_server(state, false)>{move || t(zh.get(), "从服务器加载", "Pull from server")}</button>
            </div>
        </section>
    }
}

#[component]
fn Account(state: AppState) -> impl IntoView {
    let zh = state.chinese;
    view! {
        <crate::passkey::PasskeyPanel chinese=zh signed_in=state.signed_in session=state.session/>
        <crate::registration::RegistrationPanel chinese=zh/>
        <crate::passkey_manage::PasskeyManage chinese=zh signed_in=state.signed_in session=state.session/>
        <crate::server_sessions::ServerSessions chinese=zh signed_in=state.signed_in session=state.session/>
        <crate::security_events::SecurityEvents chinese=zh signed_in=state.signed_in session=state.session/>
        <section class="panel-card">
            <h3 class="panel-title">{move || t(zh.get(), "PIV / 智能卡证书", "PIV / smart-card certificates")}</h3>
            <div class="btn-row">
                <button type="button" class="btn-secondary" disabled=move || !state.signed_in.get() || state.piv_busy.get() on:click=move |_| actions::load_piv(state)>{move || t(zh.get(), "刷新 PIV 证书", "Refresh PIV")}</button>
            </div>
            {move || state.piv_items.get().into_iter().map(|it| { let id = it.id.clone(); view! {
                <div class="catalog-row"><strong>{it.label}</strong><span class="subtle">{it.subject_cn}</span>
                    <span class="badge">{if it.active { "active" } else { "revoked" }}</span>
                    <button type="button" class="btn-ghost sm" disabled=move || !state.signed_in.get() || state.piv_busy.get() on:click=move |_| actions::revoke_piv(state, id.clone())>{t(zh.get_untracked(), "撤销", "Revoke")}</button></div>
            }}).collect_view()}
            <div class="form-grid">
                <input aria-label="PIV label" placeholder=move || t(zh.get(), "证书标签", "Certificate label") prop:value=move || state.piv_label.get() on:input=move |ev| state.piv_label.set(event_target_value(&ev))/>
                <input aria-label="PIV TOTP" type="password" inputmode="numeric" maxlength="8" placeholder="TOTP (8 digits)" prop:value=move || state.piv_totp.get() on:input=move |ev| state.piv_totp.set(event_target_value(&ev))/>
            </div>
            <textarea aria-label="PIV PEM certificate" rows="3" placeholder="-----BEGIN CERTIFICATE----- ..." prop:value=move || state.piv_cert_pem.get() on:input=move |ev| state.piv_cert_pem.set(event_target_value(&ev))></textarea>
            <button type="button" class="btn-secondary" disabled=move || !state.signed_in.get() || state.piv_busy.get() on:click=move |_| actions::enroll_piv(state)>{move || t(zh.get(), "绑定 PIV 证书", "Enroll PIV certificate")}</button>
        </section>
        <section class="panel-card">
            <h3 class="panel-title">{move || t(zh.get(), "导入对话", "Import")}</h3>
            <label class="btn-secondary file-btn">{move || t(zh.get(), "导入对话 JSON", "Import conversation JSON")}
                <input type="file" accept="application/json,.json" hidden=true on:change=move |ev| { if let Some(f) = pick_file(&ev) { actions::import_json(state, f); } }/></label>
        </section>
    }
}
