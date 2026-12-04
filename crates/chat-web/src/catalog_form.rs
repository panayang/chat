//! Web controls for structured model and usage configuration.
#[cfg(target_arch = "wasm32")]
use chat_core::catalog_edit::capability_name;
use chat_core::catalog_edit::{remove_entry, update_model, update_route};
use chat_core::{Capability, Catalog};
#[cfg(target_arch = "wasm32")]
use chat_core::{Modality, Model, ModelKind};

#[cfg(target_arch = "wasm32")]
mod ui {
    use super::*;
    use leptos::prelude::*;
    use std::collections::BTreeSet;
    const CAPS: &[(Capability, &str, &str)] = &[
        (Capability::Chat, "聊天", "Chat"),
        (Capability::ImageGeneration, "图片生成", "Image generation"),
        (Capability::Ocr, "文档识别", "OCR"),
        (Capability::Search, "搜索", "Search"),
        (Capability::Tts, "语音合成", "TTS"),
        (Capability::Asr, "语音识别", "ASR"),
        (Capability::Live, "实时", "Live"),
        (Capability::Translation, "翻译", "Translation"),
    ];
    const MODS: &[(Modality, &str, &str)] = &[
        (Modality::Text, "文本", "Text"),
        (Modality::Image, "图片", "Image"),
        (Modality::Audio, "音频", "Audio"),
        (Modality::Document, "文档", "Document"),
    ];
    fn blank() -> Model {
        Model {
            name: String::new(),
            provider: String::new(),
            model_id: String::new(),
            kind: ModelKind::Model,
            endpoint: None,
            base_url: None,
            documentation: None,
            protocol: String::new(),
            capabilities: BTreeSet::new(),
            input: BTreeSet::new(),
            output: BTreeSet::new(),
            pricing: chat_core::Pricing::default(),
        }
    }
    type PriceGet = fn(&chat_core::Pricing) -> f64;
    type PriceSet = fn(&mut chat_core::Pricing, f64);
    const PRICE_FIELDS: &[(&str, &str, &str, PriceGet, PriceSet)] = &[
        ("输入 ($/1M)", "Input $/1M", "Price input per 1M", |p| p.input_usd_per_1m, |p, v| p.input_usd_per_1m = v),
        ("缓存输入 ($/1M)", "Cached $/1M", "Price cached input per 1M", |p| p.cached_input_usd_per_1m, |p, v| p.cached_input_usd_per_1m = v),
        ("输出 ($/1M)", "Output $/1M", "Price output per 1M", |p| p.output_usd_per_1m, |p, v| p.output_usd_per_1m = v),
        ("每张图 ($)", "Per image $", "Price per image", |p| p.per_image_usd, |p, v| p.per_image_usd = v),
        ("每次请求 ($)", "Per req $", "Price per request", |p| p.per_request_usd, |p, v| p.per_request_usd = v),
        ("每页 ($)", "Per page $", "Price per page", |p| p.per_page_usd, |p, v| p.per_page_usd = v),
        ("每万字符 ($)", "Per 10k chars $", "Price per 10k chars", |p| p.per_10k_chars_usd, |p, v| p.per_10k_chars_usd = v),
        ("每分钟 ($)", "Per min $", "Price per minute", |p| p.per_minute_usd, |p, v| p.per_minute_usd = v),
        ("待机每分钟 ($)", "Standby $/min", "Price standby per minute", |p| p.standby_per_minute_usd, |p, v| p.standby_per_minute_usd = v),
    ];
    #[component]
    pub(crate) fn CatalogForm(
        chinese: RwSignal<bool>,
        source: RwSignal<String>,
        pending: RwSignal<bool>,
    ) -> impl IntoView {
        let pick = RwSignal::new(String::new());
        let model_id = RwSignal::new(String::new());
        let model = RwSignal::new(blank());
        let model_source = RwSignal::new(None::<String>);
        let model_existing = RwSignal::new(false);
        let route_pick = RwSignal::new(String::new());
        let route_id = RwSignal::new(String::new());
        let route_model = RwSignal::new(String::new());
        let route_cap = RwSignal::new(Capability::Chat);
        let route_source = RwSignal::new(None::<String>);
        let route_existing = RwSignal::new(false);
        let status = RwSignal::new(String::new());
        view! { <section class="panel-card catalog"><h3 class="panel-title">{move || if chinese.get() { "图形模型与用途配置" } else { "Visual model and usage configuration" }}</h3>
            <p class="subtle">{move || if chinese.get() { "表单只修改 TOML 草稿；请审阅后在 TOML 面板验证、应用并保存。协议必须已有适配器，配置不会自动添加协议支持。不要填写密钥。" } else { "Forms update the TOML draft only; review, validate and apply it in the TOML panel. A configured protocol needs an existing adapter. Never enter keys." }}</p>
            <select aria-label="Model entry" prop:value=move || pick.get() on:change=move |ev| pick.set(event_target_value(&ev))>
                <option value="">"—"</option>{move || Catalog::from_toml(&source.get()).ok().map(|c| c.models.into_keys().map(|id| view! { <option value=id.clone()>{id.clone()}</option> }).collect_view())}
            </select>
            <button disabled=move || pending.get() on:click=move |_| { let text=source.get_untracked(); let id=pick.get_untracked(); match Catalog::from_toml(&text).ok().and_then(|c| c.models.get(&id).cloned()) { Some(v)=>{ model.set(v); model_id.set(id); model_existing.set(true); model_source.set(Some(text)); status.set(String::new()); },None=>status.set("请选择有效模型 / Select a valid model".into()) } }>{move || if chinese.get() { "加载模型表单" } else { "Load model" }}</button>
            <button disabled=move || pending.get() on:click=move |_| { let text=source.get_untracked(); if Catalog::from_toml(&text).is_err() { status.set("先修复 TOML 草稿 / Fix the TOML draft first".into()); return; } model.set(blank()); model_id.set(String::new()); model_existing.set(false); model_source.set(Some(text)); status.set(String::new()); }>{move || if chinese.get() { "新建模型" } else { "New model" }}</button>
            <input aria-label="Model catalog ID" placeholder="Catalog ID" prop:value=move || model_id.get() on:input=move |ev| model_id.set(event_target_value(&ev)) disabled=move || model_existing.get() || model_source.get().is_none() || pending.get()/>
            <input aria-label="Model display name" placeholder="Display name" prop:value=move || model.get().name on:input=move |ev| model.update(|m| m.name=event_target_value(&ev)) disabled=move || model_source.get().is_none() || pending.get()/>
            <input aria-label="Model provider" placeholder="Provider" prop:value=move || model.get().provider on:input=move |ev| model.update(|m| m.provider=event_target_value(&ev)) disabled=move || model_source.get().is_none() || pending.get()/>
            <input aria-label="Upstream model ID" placeholder="Upstream model ID" prop:value=move || model.get().model_id on:input=move |ev| model.update(|m| m.model_id=event_target_value(&ev)) disabled=move || model_source.get().is_none() || pending.get()/>
            <input aria-label="Model protocol" placeholder="Adapter protocol" prop:value=move || model.get().protocol on:input=move |ev| model.update(|m| m.protocol=event_target_value(&ev)) disabled=move || model_source.get().is_none() || pending.get()/>
            <select aria-label="Model kind" prop:value=move || if model.get().kind==ModelKind::Tool { "tool" } else { "model" } on:change=move |ev| model.update(|m| m.kind=if event_target_value(&ev)=="tool" { ModelKind::Tool } else { ModelKind::Model }) disabled=move || model_source.get().is_none() || pending.get()><option value="model">"Model"</option><option value="tool">"Tool"</option></select>
            <input aria-label="Model endpoint" placeholder="Tool endpoint (optional)" prop:value=move || model.get().endpoint.unwrap_or_default() on:input=move |ev| model.update(|m| { let v=event_target_value(&ev); m.endpoint=(!v.is_empty()).then_some(v); }) disabled=move || model_source.get().is_none() || pending.get()/>
            <input aria-label="Model documentation" placeholder="Documentation URL (optional)" prop:value=move || model.get().documentation.unwrap_or_default() on:input=move |ev| model.update(|m| { let v=event_target_value(&ev); m.documentation=(!v.is_empty()).then_some(v); }) disabled=move || model_source.get().is_none() || pending.get()/>
            <fieldset disabled=move || model_source.get().is_none() || pending.get()><legend>{move || if chinese.get() { "能力" } else { "Capabilities" }}</legend>{CAPS.iter().map(|&(cap,zh,en)| view! { <label><input type="checkbox" prop:checked=move || model.get().capabilities.contains(&cap) on:change=move |ev| model.update(|m| { if event_target_checked(&ev) { m.capabilities.insert(cap); } else { m.capabilities.remove(&cap); } })/>{move || if chinese.get() { zh } else { en }}</label> }).collect_view()}</fieldset>
            <fieldset disabled=move || model_source.get().is_none() || pending.get()><legend>{move || if chinese.get() { "输入" } else { "Input" }}</legend>{MODS.iter().map(|&(mode,zh,en)| view! { <label><input type="checkbox" prop:checked=move || model.get().input.contains(&mode) on:change=move |ev| model.update(|m| { if event_target_checked(&ev) { m.input.insert(mode); } else { m.input.remove(&mode); } })/>{move || if chinese.get() { zh } else { en }}</label> }).collect_view()}</fieldset>
            <fieldset disabled=move || model_source.get().is_none() || pending.get()><legend>{move || if chinese.get() { "输出" } else { "Output" }}</legend>{MODS.iter().map(|&(mode,zh,en)| view! { <label><input type="checkbox" prop:checked=move || model.get().output.contains(&mode) on:change=move |ev| model.update(|m| { if event_target_checked(&ev) { m.output.insert(mode); } else { m.output.remove(&mode); } })/>{move || if chinese.get() { zh } else { en }}</label> }).collect_view()}</fieldset>
            <fieldset disabled=move || model_source.get().is_none() || pending.get()><legend>{move || if chinese.get() { "费率定价 ($ USD)" } else { "Pricing ($ USD)" }}</legend><div class="form-grid">{PRICE_FIELDS.iter().map(|&(zh,en,aria,get,set)| view! { <label class="field-item"><span>{move || if chinese.get() { zh } else { en }}</span><input type="number" step="0.0001" min="0" aria-label=aria prop:value=move || { let v = get(&model.get().pricing); if v == 0.0 { String::new() } else { format!("{v}") } } on:input=move |ev| { let raw = event_target_value(&ev); let val = raw.trim().parse::<f64>().ok().filter(|n| n.is_finite() && *n >= 0.0).unwrap_or(0.0); model.update(|m| set(&mut m.pricing, val)); } /></label> }).collect_view()}</div></fieldset>
            <button disabled=move || model_source.get().is_none() || pending.get() on:click=move |_| { let text=source.get_untracked(); if model_source.get_untracked().as_deref()!=Some(text.as_str()) { status.set("草稿已变化，请重新加载表单 / Draft changed; reload the form".into()); return; } let id=model_id.get_untracked(); let exists=Catalog::from_toml(&text).ok().is_some_and(|c| c.models.contains_key(&id)); if exists != model_existing.get_untracked() { status.set("模型 ID 已存在或已删除 / Model ID already exists or was deleted".into()); return; } match update_model(&text,&id,&model.get_untracked()) { Ok(next)=>{ source.set(next.clone()); model_source.set(Some(next)); model_existing.set(true); pick.set(id); status.set("已更新 TOML 草稿，尚未应用 / TOML draft updated, not applied".into()); },Err(_)=>status.set("模型无效或与用途不兼容 / Invalid model or incompatible usage".into()) } }>{move || if chinese.get() { "写入模型草稿" } else { "Write model draft" }}</button>
            <button disabled=move || !model_existing.get() || model_source.get().is_none() || pending.get() on:click=move |_| { let text=source.get_untracked(); if model_source.get_untracked().as_deref()!=Some(text.as_str()) { status.set("草稿已变化，请重新加载表单 / Draft changed; reload the form".into()); return; } match remove_entry(&text,"models",&model_id.get_untracked()) { Ok(next)=>{ source.set(next); model_source.set(None); status.set("模型已从草稿删除 / Model removed from draft".into()); },Err(_)=>status.set("无法删除：请先移除或修改引用此模型的用途 / Cannot delete; update usages referencing this model first".into()) } }>{move || if chinese.get() { "删除模型" } else { "Delete model" }}</button>
            <hr/>
            <select aria-label="Usage entry" prop:value=move || route_pick.get() on:change=move |ev| route_pick.set(event_target_value(&ev))><option value="">"—"</option>{move || Catalog::from_toml(&source.get()).ok().map(|c| c.routes.into_keys().map(|id| view! { <option value=id.clone()>{id.clone()}</option> }).collect_view())}</select>
            <button disabled=move || pending.get() on:click=move |_| { let text=source.get_untracked(); let id=route_pick.get_untracked(); match Catalog::from_toml(&text).ok().and_then(|c| c.routes.get(&id).cloned()) { Some(v)=>{ route_id.set(id); route_cap.set(v.capability); route_model.set(v.model); route_source.set(Some(text)); route_existing.set(true); status.set(String::new()); },None=>status.set("请选择有效用途 / Select a valid usage".into()) } }>{move || if chinese.get() { "加载用途表单" } else { "Load usage" }}</button>
            <button disabled=move || pending.get() on:click=move |_| { let text=source.get_untracked(); if Catalog::from_toml(&text).is_err() { status.set("先修复 TOML 草稿 / Fix the TOML draft first".into()); return; } route_id.set(String::new()); route_model.set(String::new()); route_cap.set(Capability::Chat); route_source.set(Some(text)); route_existing.set(false); status.set(String::new()); }>{move || if chinese.get() { "新建用途" } else { "New usage" }}</button>
            <input aria-label="Usage ID" placeholder="Usage ID" prop:value=move || route_id.get() on:input=move |ev| route_id.set(event_target_value(&ev)) disabled=move || route_existing.get() || route_source.get().is_none() || pending.get()/>
            <select aria-label="Usage capability" disabled=move || route_source.get().is_none() || pending.get() on:change=move |ev| { let v=event_target_value(&ev); if let Some((c,_,_))=CAPS.iter().find(|(c,_,_)| capability_name(*c)==v) { route_cap.set(*c); } }>{CAPS.iter().map(|&(c,zh,en)| view! { <option value=capability_name(c) selected=move || route_cap.get()==c>{move || if chinese.get() { zh } else { en }}</option> }).collect_view()}</select>
            <select aria-label="Usage model" prop:value=move || route_model.get() on:change=move |ev| route_model.set(event_target_value(&ev)) disabled=move || route_source.get().is_none() || pending.get()><option value="">"—"</option>{move || { let cap=route_cap.get(); Catalog::from_toml(&source.get()).ok().map(|c| c.by_capability(cap).map(|(id,_)| id.to_owned()).collect::<Vec<_>>().into_iter().map(|id| view! { <option value=id.clone()>{id.clone()}</option> }).collect_view()) }}</select>
            <button disabled=move || route_source.get().is_none() || pending.get() on:click=move |_| { let text=source.get_untracked(); if route_source.get_untracked().as_deref()!=Some(text.as_str()) { status.set("草稿已变化，请重新加载表单 / Draft changed; reload the form".into()); return; } let id=route_id.get_untracked(); let exists=Catalog::from_toml(&text).ok().is_some_and(|c| c.routes.contains_key(&id)); if exists!=route_existing.get_untracked() { status.set("用途 ID 已存在或已删除 / Usage ID already exists or was deleted".into()); return; } match update_route(&text,&id,route_cap.get_untracked(),&route_model.get_untracked()) { Ok(next)=>{ source.set(next.clone()); route_source.set(Some(next)); route_existing.set(true); route_pick.set(id); status.set("已更新 TOML 草稿，尚未应用 / TOML draft updated, not applied".into()); },Err(_)=>status.set("用途与模型能力不兼容 / Invalid usage or incompatible model capability".into()) } }>{move || if chinese.get() { "写入用途草稿" } else { "Write usage draft" }}</button>
            <button disabled=move || !route_existing.get() || route_source.get().is_none() || pending.get() on:click=move |_| { let text=source.get_untracked(); if route_source.get_untracked().as_deref()!=Some(text.as_str()) { status.set("草稿已变化，请重新加载表单 / Draft changed; reload the form".into()); return; } match remove_entry(&text,"routes",&route_id.get_untracked()) { Ok(next)=>{ source.set(next); route_source.set(None); status.set("用途已从草稿删除 / Usage removed from draft".into()); },Err(_)=>status.set("无法删除用途 / Cannot delete usage".into()) } }>{move || if chinese.get() { "删除用途" } else { "Delete usage" }}</button>
            <p role="status">{move || status.get()}</p>
        </section> }
    }
}
#[cfg(target_arch = "wasm32")]
pub(crate) use ui::CatalogForm;

#[cfg(test)]
mod tests {
    use super::*;
    const SOURCE: &str = include_str!("../../../config/models.example.toml");
    #[test]
    fn preserves_comments_and_rejects_broken_routes() {
        let source = SOURCE.replacen(
            "name = \"GPT-6.2 Astra\"",
            "name = \"GPT-6.2 Astra\" # keep name comment",
            1,
        );
        let mut model = Catalog::from_toml(&source)
            .unwrap()
            .models
            .remove("openai_astra")
            .unwrap();
        model.name = "Changed".into();
        let edited = update_model(&source, "openai_astra", &model).unwrap();
        assert!(edited.contains("# keep name comment"));
        assert!(edited.contains("# Hot-pluggable capability catalog"));
        assert_eq!(
            Catalog::from_toml(&edited).unwrap().models["openai_astra"].name,
            "Changed"
        );
        let added = update_model(&edited, "my_custom_model", &model).unwrap();
        assert_eq!(
            Catalog::from_toml(&added).unwrap().models["my_custom_model"].name,
            "Changed"
        );
        assert!(remove_entry(&added, "models", "my_custom_model").is_ok());
        model.capabilities.clear();
        assert!(update_model(&edited, "openai_astra", &model).is_err());
        assert!(remove_entry(&edited, "models", "openai_astra").is_err());
        assert!(update_route(&edited, "conversation", Capability::Ocr, "openai_astra").is_err());
        let edited =
            update_route(&edited, "custom_usage", Capability::Chat, "openai_astra").unwrap();
        assert!(
            Catalog::from_toml(&edited)
                .unwrap()
                .routes
                .contains_key("custom_usage")
        );
        assert!(remove_entry(&edited, "routes", "custom_usage").is_ok());
    }
}
