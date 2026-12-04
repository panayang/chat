//! Multimodal tools studio: search, OCR, images, audio, live voice.
use super::pick_file;
use crate::{
    actions,
    i18n::t,
    state::{ActiveModal, AppState, AsrAudio, ToolTab},
    storage_idb as idb,
};
use chat_providers::openai_transcription::AudioFormat;
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

const TABS: [(ToolTab, &str, &str); 5] = [
    (ToolTab::Search, "搜索与抓取", "Search & fetch"),
    (ToolTab::Ocr, "文档 OCR", "OCR"),
    (ToolTab::ImageGen, "图像", "Images"),
    (ToolTab::AsrTts, "语音转写", "Transcribe"),
    (ToolTab::Live, "实时语音", "Live voice"),
];

fn audio_format(name: &str) -> Option<AudioFormat> {
    Some(match name.rsplit('.').next()?.to_ascii_lowercase().as_str() {
        "flac" => AudioFormat::Flac,
        "mp3" => AudioFormat::Mp3,
        "mp4" => AudioFormat::Mp4,
        "mpeg" => AudioFormat::Mpeg,
        "mpga" => AudioFormat::Mpga,
        "m4a" => AudioFormat::M4a,
        "ogg" | "oga" => AudioFormat::Ogg,
        "wav" => AudioFormat::Wav,
        "webm" => AudioFormat::Webm,
        _ => return None,
    })
}

#[component]
pub(crate) fn ToolsModal(state: AppState) -> impl IntoView {
    let zh = state.chinese;
    let current = move || match state.active_modal.get() {
        ActiveModal::Tools(t) => Some(t),
        _ => None,
    };
    view! {
        <div class="modal-backdrop" class:open=move || current().is_some() on:click=move |_| state.active_modal.set(ActiveModal::None)>
            <div class="modal glass" role="dialog" aria-label="Tools" on:click=|ev| ev.stop_propagation()>
                <div class="modal-head"><h2>{move || t(zh.get(), "多模态工具", "Multimodal tools")}</h2>
                    <button type="button" class="btn-ghost icon" aria-label="Close" on:click=move |_| state.active_modal.set(ActiveModal::None)>"×"</button></div>
                <div class="tabs" role="tablist">
                    {TABS.into_iter().map(|(tab, z, e)| view! {
                        <button type="button" role="tab" class="tab" class:active=move || current() == Some(tab) on:click=move |_| state.active_modal.set(ActiveModal::Tools(tab))>{move || t(zh.get(), z, e)}</button>
                    }).collect_view()}
                </div>
                <p class="subtle tool-note">{move || t(zh.get(), "使用「设置 → 模型与用途」中为各用途选定的模型与对应供应商密钥。", "Uses the models routed in Settings → Models and the provider keys you entered.")}</p>
                <div class="modal-body">
                    <div class="pane" class:hidden=move || current() != Some(ToolTab::Search)><SearchTab state=state/></div>
                    <div class="pane" class:hidden=move || current() != Some(ToolTab::Ocr)><OcrTab state=state/></div>
                    <div class="pane" class:hidden=move || current() != Some(ToolTab::ImageGen)><ImageTab state=state/></div>
                    <div class="pane" class:hidden=move || current() != Some(ToolTab::AsrTts)><AsrTab state=state/></div>
                    <div class="pane" class:hidden=move || current() != Some(ToolTab::Live)><LiveTab state=state/></div>
                </div>
            </div>
        </div>
    }
}

#[component]
fn SearchTab(state: AppState) -> impl IntoView {
    let zh = state.chinese;
    view! {
        <section class="panel-card">
            <div class="btn-row">
                <input class="grow" aria-label="Search query" maxlength="128" placeholder=move || t(zh.get(), "搜索关键词", "Search query") prop:value=move || state.search_input.get()
                    on:input=move |ev| state.search_input.set(event_target_value(&ev)) on:keydown=move |ev| if ev.key() == "Enter" { actions::run_search(state) }/>
                <button type="button" class="btn-primary" disabled=move || state.search_busy.get() on:click=move |_| actions::run_search(state)>{move || t(zh.get(), "搜索", "Search")}</button>
            </div>
            <div class="results">
                {move || state.search_results.get().into_iter().map(|r| { let u = r.url.clone(); let md = format!("[{}]({})", r.title, r.url); view! {
                    <div class="result"><a href=r.url.clone() target="_blank" rel="noopener noreferrer">{r.title.clone()}</a><p class="subtle">{r.snippet.clone()}</p>
                        <div class="btn-row"><button type="button" class="btn-ghost sm" on:click=move |_| actions::run_fetch(state, u.clone())>{t(zh.get_untracked(), "抓取全文", "Fetch page")}</button>
                        <button type="button" class="btn-ghost sm" on:click=move |_| actions::insert_into_draft(state, &md)>{t(zh.get_untracked(), "插入输入框", "Insert in draft")}</button></div></div> } }).collect_view()}
            </div>
            {move || state.fetched_page.get().map(|(title, content)| { let c = format!("{title}\n\n{content}"); view! {
                <div class="result"><h4>{title}</h4><pre class="fetched">{content}</pre>
                <button type="button" class="btn-secondary" on:click=move |_| actions::insert_into_draft(state, &c)>{t(zh.get_untracked(), "插入输入框", "Insert in draft")}</button></div> } })}
        </section>
    }
}

#[component]
fn OcrTab(state: AppState) -> impl IntoView {
    let zh = state.chinese;
    view! {
        <section class="panel-card">
            <label class="btn-secondary file-btn">{move || t(zh.get(), "选择文档（PDF / 图片）", "Choose document (PDF / image)")}
                <input type="file" hidden=true on:change=move |ev| if let Some(f) = pick_file(&ev) { state.ocr_file_name.set(f.name()); state.ocr_file.set_value(Some(f)); }/></label>
            <span class="subtle">{move || state.ocr_file_name.get()}</span>
            <select aria-label="OCR purpose" prop:value=move || state.ocr_purpose.get() on:change=move |ev| state.ocr_purpose.set(event_target_value(&ev))>
                <option value="rich_layout_recognition">{move || t(zh.get(), "富版式（表格/公式）", "Rich layout (tables / math)")}</option>
                <option value="text_recognition">{move || t(zh.get(), "纯文本", "Plain text")}</option></select>
            <button type="button" class="btn-primary" disabled=move || state.ocr_busy.get() on:click=move |_| actions::run_ocr(state)>{move || t(zh.get(), "识别", "Recognize")}</button>
            {move || state.ocr_pages.get().into_iter().map(|(i, text)| { let tx = text.clone(); view! {
                <div class="result"><h4>{format!("Page {}", i + 1)}</h4><div class="md" inner_html=chat_markdown::render_scoped_with_remote_image_limit(&text, 0, &format!("ocr{i}"))></div>
                <button type="button" class="btn-ghost sm" on:click=move |_| actions::insert_into_draft(state, &tx)>{t(zh.get_untracked(), "插入输入框", "Insert in draft")}</button></div> } }).collect_view()}
        </section>
    }
}

#[component]
fn ImageTab(state: AppState) -> impl IntoView {
    let zh = state.chinese;
    view! {
        <section class="panel-card">
            <textarea aria-label="Image prompt" rows="3" placeholder=move || t(zh.get(), "描述想生成的图片", "Describe the image") prop:value=move || state.img_prompt.get() on:input=move |ev| state.img_prompt.set(event_target_value(&ev))></textarea>
            <label class="check"><input type="checkbox" aria-label="Edit draft images" prop:checked=move || state.img_edit_draft.get() on:change=move |ev| state.img_edit_draft.set(event_target_checked(&ev))/>{move || t(zh.get(), "基于输入框待发送图片进行编辑", "Edit images currently attached to composer")}</label>
            <div class="btn-row">
                <select aria-label="Image size" prop:value=move || state.img_size.get() on:change=move |ev| state.img_size.set(event_target_value(&ev))>
                    <option value="1024x1024">"1024×1024"</option><option value="1536x1024">"1536×1024"</option><option value="1024x1536">"1024×1536"</option></select>
                <button type="button" class="btn-primary" disabled=move || state.img_busy.get() on:click=move |_| actions::run_image_gen(state)>{move || t(zh.get(), "生成图片", "Generate")}</button>
            </div>
            <div class="img-grid">
                {move || state.img_results.get().into_iter().map(|it| { let it2 = it.clone(); let (url, name) = (it.url.clone(), it.name.clone()); view! {
                    <figure class="gen-img"><img src=url.clone() alt=name.clone()/>
                        <figcaption><a class="btn-ghost sm" href=url download=name>{t(zh.get_untracked(), "下载", "Download")}</a>
                        <button type="button" class="btn-ghost sm" on:click=move |_| actions::attach_generated_image(state, it2.clone())>{t(zh.get_untracked(), "附加到对话", "Attach to chat")}</button></figcaption></figure> } }).collect_view()}
            </div>
        </section>
    }
}

#[component]
fn AsrTab(state: AppState) -> impl IntoView {
    let zh = state.chinese;
    view! {
        <section class="panel-card">
            <label class="btn-secondary file-btn">{move || t(zh.get(), "选择音频文件", "Choose audio file")}
                <input type="file" accept="audio/*,video/mp4,video/webm" hidden=true on:change=move |ev| if let Some(f) = pick_file(&ev) {
                    let name = f.name();
                    spawn_local(async move {
                        match idb::read_file_bytes(&f, 25 * 1024 * 1024).await {
                            Ok(bytes) => { state.asr_file_name.set(name.clone()); state.asr_audio.set_value(Some(AsrAudio { format: audio_format(&name), name, bytes: std::sync::Arc::new(zeroize::Zeroizing::new(bytes)) })); }
                            Err(e) => state.status.set(e.into()),
                        }
                    });
                }/></label>
            <span class="subtle">{move || state.asr_file_name.get()}</span>
            <button type="button" class="btn-primary" disabled=move || state.asr_busy.get() on:click=move |_| actions::run_asr(state)>{move || t(zh.get(), "转写", "Transcribe")}</button>
            {move || state.asr_result.get().map(|r| { let tx = r.text.clone(); view! {
                <div class="result"><p>{r.text.clone()}</p>
                <button type="button" class="btn-secondary" on:click=move |_| actions::insert_into_draft(state, &tx)>{t(zh.get_untracked(), "插入输入框", "Insert in draft")}</button></div> } })}
        </section>
        <section class="panel-card">
            <h3 class="panel-title">{move || t(zh.get(), "朗读设置", "Read-aloud")}</h3>
            <label class="field-item"><span>{move || t(zh.get(), "声音", "Voice")}</span>
                <input aria-label="TTS voice" placeholder="stella / tide / Puck" prop:value=move || state.tts_voice.get() on:input=move |ev| state.tts_voice.set(event_target_value(&ev))/></label>
            <p class="subtle">{move || t(zh.get(), "点击任意回答下的「朗读」即可播放。", "Use “Read aloud” under any answer to play it.")}</p>
        </section>
    }
}

#[component]
fn LiveTab(state: AppState) -> impl IntoView {
    let zh = state.chinese;
    view! {
        <section class="panel-card">
            <label class="check"><input type="checkbox" aria-label="Live translation mode" prop:checked=move || state.live_is_translation.get() on:change=move |ev| state.live_is_translation.set(event_target_checked(&ev))/>{move || t(zh.get(), "实时同传翻译模式（使用「实时语音同传」路由模型）", "Live translation mode (uses live_translation route)")}</label>
            <div class="form-grid">
                <label class="field-item"><span>{move || t(zh.get(), "声音", "Voice")}</span>
                    <input aria-label="Realtime voice" prop:value=move || state.realtime_voice.get() on:input=move |ev| state.realtime_voice.set(event_target_value(&ev))/></label>
                <label class="field-item"><span>{move || t(zh.get(), "目标语言（同传）", "Target language (translation)")}</span>
                    <input aria-label="Live target language" placeholder="zh-CN / en-US" prop:value=move || state.live_target_lang.get() on:input=move |ev| state.live_target_lang.set(event_target_value(&ev))/></label>
            </div>
            <div class="btn-row">
                <button type="button" class="btn-primary" disabled=move || state.realtime_request.get().is_some() on:click=move |_| actions::start_live_session(state)>{move || t(zh.get(), "开始实时会话", "Start live session")}</button>
                <button type="button" class="btn-secondary" disabled=move || state.realtime_request.get().is_none() on:click=move |_| if let Some(id) = state.realtime_request.get_untracked() { let m = !state.realtime_muted.get_untracked(); idb::realtime_mute(&id.to_string(), m); state.realtime_muted.set(m); }>{move || if state.realtime_muted.get() { t(zh.get(), "取消静音", "Unmute") } else { t(zh.get(), "静音", "Mute") }}</button>
                <button type="button" class="btn-secondary" disabled=move || state.realtime_request.get().is_none() on:click=move |_| if let Some(id) = state.realtime_request.get_untracked() { idb::realtime_interrupt(&id.to_string()) }>{move || t(zh.get(), "打断", "Interrupt")}</button>
                <button type="button" class="btn-ghost" disabled=move || state.realtime_request.get().is_none() on:click=move |_| actions::stop_live_session(state)>{move || t(zh.get(), "停止", "Stop")}</button>
            </div>
            <audio id="chat-realtime-audio" controls></audio>
            <pre class="fetched" aria-label="Realtime transcript">{move || state.realtime_transcript.get()}</pre>
            <button type="button" class="btn-ghost sm" disabled=move || state.realtime_transcript.get().is_empty() on:click=move |_| actions::insert_into_draft(state, &state.realtime_transcript.get_untracked())>{move || t(zh.get(), "插入字幕", "Insert transcript")}</button>
        </section>
    }
}
