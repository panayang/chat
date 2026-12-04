#[cfg(any(target_arch = "wasm32", test))]
mod catalog_form;
#[cfg(any(target_arch = "wasm32", test))]
mod images;
#[cfg(any(target_arch = "wasm32", test))]
mod memory_web;
#[cfg(any(target_arch = "wasm32", test))]
mod transcript_memory;

#[cfg(any(target_arch = "wasm32", test))]
mod open_share;
#[cfg(target_arch = "wasm32")]
mod passkey;
#[cfg(any(target_arch = "wasm32", test))]
mod passkey_manage;
#[cfg(any(target_arch = "wasm32", test))]
mod passkey_options;
#[cfg(target_arch = "wasm32")]
mod registration;
#[cfg(any(target_arch = "wasm32", test))]
mod security_events;
#[cfg(any(target_arch = "wasm32", test))]
mod server_generation;
#[cfg(any(target_arch = "wasm32", test))]
mod server_models;
#[cfg(any(target_arch = "wasm32", test))]
mod server_sessions;
#[cfg(any(target_arch = "wasm32", test))]
mod server_shares;
#[cfg(any(target_arch = "wasm32", test))]
mod server_storage;
#[cfg(any(target_arch = "wasm32", test))]
mod server_stream;

#[cfg(not(target_arch = "wasm32"))]
fn main() {
    eprintln!("Build chat-web for wasm32 using Trunk; see README.");
}

#[cfg(target_arch = "wasm32")]
mod web {
    use crate::catalog_form::CatalogForm;
    use crate::images::{Images, MAX_BYTES};
    use crate::open_share::OpenShare;
    use crate::passkey::PasskeyPanel;
    use crate::passkey_manage::PasskeyManage;
    use crate::registration::RegistrationPanel;
    use crate::security_events::SecurityEvents;
    use crate::server_generation::ServerGeneration;
    use crate::server_models::ServerModels;
    use crate::server_sessions::ServerSessions;
    use crate::server_storage::ServerStorage;
    use crate::transcript_memory::TranscriptMemory;
    use chat_core::{
        AnswerLanguage, Capability, Catalog, Modality, Storage,
        conversation::{Content, Conversation, MemoryPolicy, Role, SkillSnapshot},
        cursor::ConversationCursor,
        skills::SkillLibrary,
    };
    use chat_providers::Error;
    use leptos::{mount::mount_to_body, prelude::*, reactive::owner::LocalStorage};
    use uuid::Uuid;
    use wasm_bindgen::JsCast;
    use wasm_bindgen_futures::{JsFuture, spawn_local};

    #[wasm_bindgen::prelude::wasm_bindgen(inline_js = r#"
let activeArchiveJob = null;
export function cancelArchiveWorker() { if (activeArchiveJob) activeArchiveJob(); }
export function runArchiveWorker(operation, bytes, passphrase, id) {
    if (activeArchiveJob) return Promise.reject(new Error('busy'));
    const moduleLink = document.querySelector('link[rel="modulepreload"][href$=".js"]');
    const wasmLink = document.querySelector('link[rel="preload"][type="application/wasm"]');
    if (!moduleLink || !wasmLink) return Promise.reject(new Error('module unavailable'));
    const moduleUrl = new URL(moduleLink.href, document.baseURI);
    const wasmUrl = new URL(wasmLink.href, document.baseURI);
    if (moduleUrl.origin !== location.origin || wasmUrl.origin !== location.origin) return Promise.reject(new Error('origin'));
    const worker = new Worker(new URL('crypto-worker.js', document.baseURI), { type: 'module' });
    return new Promise((resolve, reject) => {
        let done = false;
        let timeout;
        const finish = (ok, value) => {
            if (done) return;
            done = true; clearTimeout(timeout); worker.terminate(); activeArchiveJob = null;
            if (ok) resolve(value); else reject(new Error('archive operation failed'));
        };
        activeArchiveJob = () => finish(false);
        timeout = setTimeout(() => finish(false), 120000);
        worker.onmessage = event => event.data && event.data.ok ? finish(true, event.data.bytes) : finish(false);
        worker.onerror = () => finish(false);
        try { worker.postMessage({operation, moduleUrl: moduleUrl.href, wasmUrl: wasmUrl.href, bytes: bytes.buffer, passphrase, id}, [bytes.buffer]); }
        catch (_) { finish(false); }
    });
}
let ledgerModule;
const cancelledBudgetJobs = new Set();
async function ledger() {
    const url = new URL('byok-ledger.js', document.baseURI);
    if (url.origin !== location.origin) throw new Error('origin');
    ledgerModule ||= import(url.href);
    return ledgerModule;
}
async function localSnapshots() {
    const url = new URL('local-snapshots.js', document.baseURI);
    if (url.origin !== location.origin) throw new Error('origin');
    return import(url.href);
}
export async function localSave(name, url) { await (await localSnapshots()).save(name, url); }
export async function localList() { return await (await localSnapshots()).list(); }
export async function localLoad(id) { return await (await localSnapshots()).load(id); }
export async function localRemove(id) { await (await localSnapshots()).remove(id); }
async function localMemory() {
    const url = new URL('local-memory.js', document.baseURI);
    if (url.origin !== location.origin) throw new Error('origin');
    return import(url.href);
}
export async function memorySave(name, url) { await (await localMemory()).save(name, url); }
export async function memoryList() { return await (await localMemory()).list(); }
export async function memoryLoad(id) { return await (await localMemory()).load(id); }
export async function memoryRemove(id) { await (await localMemory()).remove(id); }
// WebRTC keeps raw audio in the browser media stack. The session is bounded;
// stopping releases every track and aborts outstanding HTTP requests.
let realtimeJob = null;
export function realtimeStop(id) { if (realtimeJob?.id === id) realtimeJob.stop(); }
export function realtimeMute(id, muted) { if (realtimeJob?.id === id && realtimeJob.stream) for (const track of realtimeJob.stream.getAudioTracks()) track.enabled = !muted; }
export function realtimeInterrupt(id) { const j=realtimeJob; if (j?.id === id && j.channel?.readyState === 'open') { j.channel.send(JSON.stringify({type:'response.cancel'})); j.channel.send(JSON.stringify({type:'output_audio_buffer.clear'})); } }
export async function realtimeStart(id, model, key, voice, callback) {
  if (realtimeJob || !globalThis.isSecureContext || !navigator.mediaDevices?.getUserMedia) throw Error('unavailable');
  const controller = new AbortController(); let resolveStop;
  const stopped = new Promise(resolve => resolveStop = resolve);
  const job = {id, controller, stream:null, pc:null, channel:null, done:false, timer:null,
    stop() { if (this.done) return; this.done=true; clearTimeout(this.timer); controller.abort(); this.stream?.getTracks().forEach(t=>t.stop()); this.channel?.close(); this.pc?.close(); const audio=document.getElementById('chat-realtime-audio'); if(audio) { audio.pause(); audio.srcObject=null; } if(realtimeJob===this) realtimeJob=null; resolveStop(); }};
  realtimeJob=job;
  const ensure = () => { if(job.done) throw Error('stopped'); };
  const fetchText = async (url, init, max) => {
    const response=await fetch(url, {...init, signal:controller.signal, mode:'cors', credentials:'omit', cache:'no-store', redirect:'error', referrerPolicy:'no-referrer'});
    if(!response.ok || !response.body) throw Error('request failed'); const reader=response.body.getReader(); let chunks=[], total=0;
    for(;;) { const {done,value}=await reader.read(); if(done) break; total+=value.byteLength; if(total>max) { await reader.cancel(); throw Error('response too large'); } chunks.push(value); }
    const bytes=new Uint8Array(total); let offset=0; for(const c of chunks) { bytes.set(c,offset); offset+=c.byteLength; } return new TextDecoder('utf-8',{fatal:true}).decode(bytes);
  };
  try {
    job.timer=setTimeout(()=>job.stop(),60000);
    const stream=await navigator.mediaDevices.getUserMedia({audio:true}); if(job.done) { stream.getTracks().forEach(t=>t.stop()); throw Error('stopped'); } job.stream=stream;
    const secret=JSON.parse(await fetchText('https://api.openai.com/v1/realtime/client_secrets', {method:'POST',headers:{Authorization:`Bearer ${key}`,'Content-Type':'application/json'},body:JSON.stringify({expires_after:{anchor:'created_at',seconds:60},session:{type:'realtime',model,audio:{output:{voice}},max_output_tokens:1024}})},32768));
    ensure(); if(typeof secret.value!=='string' || !secret.value.startsWith('ek_') || secret.value.length>1024) throw Error('invalid secret');
    const pc=new RTCPeerConnection(); job.pc=pc; pc.ontrack=event=>{ const audio=document.getElementById('chat-realtime-audio'); if(audio && event.streams[0] && !job.done) { audio.srcObject=event.streams[0]; audio.play().catch(()=>{}); } };
    pc.onconnectionstatechange=()=>{ if(['failed','closed','disconnected'].includes(pc.connectionState)) job.stop(); };
    for(const track of stream.getAudioTracks()) pc.addTrack(track,stream);
    const channel=pc.createDataChannel('oai-events'); job.channel=channel;
    channel.onmessage=event=>{ if(job.done || typeof event.data!=='string' || event.data.length>262144) return; try { const message=JSON.parse(event.data); if(message.type==='response.output_audio_transcript.delta' && typeof message.delta==='string') callback(message.delta.slice(0,4096)); if(message.type==='error') job.stop(); } catch (_) { job.stop(); } };
    const offer=await pc.createOffer(); ensure(); await pc.setLocalDescription(offer); ensure();
    const answer=await fetchText('https://api.openai.com/v1/realtime/calls',{method:'POST',headers:{Authorization:`Bearer ${secret.value}`,'Content-Type':'application/sdp'},body:offer.sdp},1024*1024); ensure();
    await pc.setRemoteDescription({type:'answer',sdp:answer}); ensure(); callback(''); await stopped;
  } finally { job.stop(); }
}
async function dreamModule() { return import(new URL('dreaming.js', document.baseURI).href); }
export async function dreamConfigure(owner, interval) { return (await dreamModule()).configure(owner, interval); }
export async function dreamClaim(owner) { return (await dreamModule()).claim(owner); }
export async function dreamComplete(owner, run, snapshot, bytes) { return (await dreamModule()).complete(owner, run, snapshot, bytes); }
export async function dreamNotSent(owner, run) { return (await dreamModule()).notSent(owner, run); }
export async function dreamRelease(owner) { (await dreamModule()).release(owner); }
export async function dreamInspect(owner) { return (await dreamModule()).inspect(owner); }
export async function dreamReconcile(owner) { return (await dreamModule()).reconcile(owner); }
export async function dreamLatest(owner) { return (await dreamModule()).latest(owner); }
export async function dreamDisable(owner) { return (await dreamModule()).disable(owner); }
export async function dreamList() { return (await dreamModule()).list(); }
export async function budgetInspect() { return JSON.stringify(await (await ledger()).inspect()); }
export async function budgetConfigure(limit, text, summary) { await (await ledger()).configure(limit, text, summary); }
export async function budgetConfigureTool(task, maximum) { await (await ledger()).configureTool(task, maximum); }
export async function budgetBegin(id, task, limit, maximum) {
    try {
        if (cancelledBudgetJobs.has(id) || cancelledBudgetJobs.size >= 5000) throw new Error('cancelled');
        const module = await ledger();
        if (cancelledBudgetJobs.has(id)) throw new Error('cancelled');
        await module.begin(id, task, limit, maximum);
        if (cancelledBudgetJobs.has(id)) { await module.end(id); throw new Error('cancelled'); }
    } finally { cancelledBudgetJobs.delete(id); }
}
export async function budgetEnd(id, cancelled) {
    if (cancelled) cancelledBudgetJobs.add(id);
    await (await ledger()).end(id);
}
export async function budgetSettle(id, actual) { await (await ledger()).settle(id, actual); }
"#)]
    extern "C" {
        #[wasm_bindgen::prelude::wasm_bindgen(catch, js_name = runArchiveWorker)]
        async fn run_archive_worker(
            operation: &str,
            bytes: js_sys::Uint8Array,
            passphrase: &str,
            id: &str,
        ) -> Result<wasm_bindgen::JsValue, wasm_bindgen::JsValue>;
        #[wasm_bindgen::prelude::wasm_bindgen(js_name = cancelArchiveWorker)]
        fn cancel_archive_worker();
        #[wasm_bindgen::prelude::wasm_bindgen(catch, js_name = localSave)]
        async fn local_save(name: &str, url: &str) -> Result<(), wasm_bindgen::JsValue>;
        #[wasm_bindgen::prelude::wasm_bindgen(catch, js_name = localList)]
        async fn local_list() -> Result<String, wasm_bindgen::JsValue>;
        #[wasm_bindgen::prelude::wasm_bindgen(catch, js_name = localLoad)]
        async fn local_load(id: &str) -> Result<web_sys::File, wasm_bindgen::JsValue>;
        #[wasm_bindgen::prelude::wasm_bindgen(catch, js_name = localRemove)]
        async fn local_remove(id: &str) -> Result<(), wasm_bindgen::JsValue>;
        #[wasm_bindgen::prelude::wasm_bindgen(catch, js_name = memorySave)]
        async fn memory_save(name: &str, url: &str) -> Result<(), wasm_bindgen::JsValue>;
        #[wasm_bindgen::prelude::wasm_bindgen(catch, js_name = memoryList)]
        async fn memory_list() -> Result<String, wasm_bindgen::JsValue>;
        #[wasm_bindgen::prelude::wasm_bindgen(catch, js_name = memoryLoad)]
        async fn memory_load(id: &str) -> Result<web_sys::File, wasm_bindgen::JsValue>;
        #[wasm_bindgen::prelude::wasm_bindgen(catch, js_name = memoryRemove)]
        async fn memory_remove(id: &str) -> Result<(), wasm_bindgen::JsValue>;
        #[wasm_bindgen::prelude::wasm_bindgen(catch, js_name = realtimeStart)]
        async fn realtime_start(
            id: &str,
            model: &str,
            key: &str,
            voice: &str,
            callback: &wasm_bindgen::closure::Closure<dyn FnMut(String)>,
        ) -> Result<(), wasm_bindgen::JsValue>;
        #[wasm_bindgen::prelude::wasm_bindgen(js_name = realtimeStop)]
        fn realtime_stop(id: &str);
        #[wasm_bindgen::prelude::wasm_bindgen(js_name = realtimeMute)]
        fn realtime_mute(id: &str, muted: bool);
        #[wasm_bindgen::prelude::wasm_bindgen(js_name = realtimeInterrupt)]
        fn realtime_interrupt(id: &str);
        #[wasm_bindgen::prelude::wasm_bindgen(catch, js_name = dreamConfigure)]
        async fn dream_configure(
            owner: &str,
            interval: f64,
        ) -> Result<String, wasm_bindgen::JsValue>;
        #[wasm_bindgen::prelude::wasm_bindgen(catch, js_name = dreamClaim)]
        async fn dream_claim(owner: &str) -> Result<String, wasm_bindgen::JsValue>;
        #[wasm_bindgen::prelude::wasm_bindgen(catch, js_name = dreamComplete)]
        async fn dream_complete(
            owner: &str,
            run: &str,
            snapshot: &str,
            bytes: js_sys::Uint8Array,
        ) -> Result<(), wasm_bindgen::JsValue>;
        #[wasm_bindgen::prelude::wasm_bindgen(catch, js_name = dreamNotSent)]
        async fn dream_not_sent(owner: &str, run: &str) -> Result<(), wasm_bindgen::JsValue>;
        #[wasm_bindgen::prelude::wasm_bindgen(catch, js_name = dreamRelease)]
        async fn dream_release(owner: &str) -> Result<(), wasm_bindgen::JsValue>;
        #[wasm_bindgen::prelude::wasm_bindgen(catch, js_name = dreamInspect)]
        async fn dream_inspect(owner: &str) -> Result<String, wasm_bindgen::JsValue>;
        #[wasm_bindgen::prelude::wasm_bindgen(catch, js_name = dreamReconcile)]
        async fn dream_reconcile(owner: &str) -> Result<(), wasm_bindgen::JsValue>;
        #[wasm_bindgen::prelude::wasm_bindgen(catch, js_name = dreamLatest)]
        async fn dream_latest(owner: &str) -> Result<web_sys::File, wasm_bindgen::JsValue>;
        #[wasm_bindgen::prelude::wasm_bindgen(catch, js_name = dreamDisable)]
        async fn dream_disable(owner: &str) -> Result<(), wasm_bindgen::JsValue>;
        #[wasm_bindgen::prelude::wasm_bindgen(catch, js_name = dreamList)]
        async fn dream_list() -> Result<String, wasm_bindgen::JsValue>;
        #[wasm_bindgen::prelude::wasm_bindgen(catch, js_name = budgetInspect)]
        async fn budget_inspect() -> Result<String, wasm_bindgen::JsValue>;
        #[wasm_bindgen::prelude::wasm_bindgen(catch, js_name = budgetConfigure)]
        async fn budget_configure(
            limit: f64,
            text: f64,
            summary: f64,
        ) -> Result<(), wasm_bindgen::JsValue>;
        #[wasm_bindgen::prelude::wasm_bindgen(catch, js_name = budgetConfigureTool)]
        async fn budget_configure_tool(
            task: &str,
            maximum: f64,
        ) -> Result<(), wasm_bindgen::JsValue>;
        #[wasm_bindgen::prelude::wasm_bindgen(catch, js_name = budgetBegin)]
        async fn budget_begin(
            id: &str,
            task: &str,
            limit: f64,
            maximum: f64,
        ) -> Result<(), wasm_bindgen::JsValue>;
        #[wasm_bindgen::prelude::wasm_bindgen(catch, js_name = budgetEnd)]
        async fn budget_end(id: &str, cancelled: bool) -> Result<(), wasm_bindgen::JsValue>;
        #[wasm_bindgen::prelude::wasm_bindgen(catch, js_name = budgetSettle)]
        async fn budget_settle(id: &str, actual: f64) -> Result<(), wasm_bindgen::JsValue>;
    }

    #[derive(Clone)]
    struct StreamPreview {
        request: Uuid,
        conversation: Uuid,
        leaf: Uuid,
        text: String,
        refusal: String,
        truncated: bool,
    }
    #[derive(Clone)]
    struct AsrAudio {
        id: Uuid,
        name: String,
        format: Option<chat_providers::openai_transcription::AudioFormat>,
        bytes: std::sync::Arc<zeroize::Zeroizing<Vec<u8>>>,
    }
    #[derive(Clone)]
    struct AsrResult {
        text: String,
        duration_ms: Option<u64>,
        languages: Vec<String>,
        usage: Option<serde_json::Value>,
    }
    #[derive(Clone, Copy, PartialEq, Eq)]
    struct BudgetPolicy {
        limit: u64,
        text: u64,
        summary: u64,
    }
    #[derive(Clone)]
    struct BudgetApproval {
        policy: BudgetPolicy,
        signature: [u8; 32],
    }
    #[derive(Clone)]
    struct DreamAuthorization {
        owner: Uuid,
        signature: [u8; 32],
        policy: BudgetPolicy,
        password: zeroize::Zeroizing<String>,
    }
    #[derive(Clone)]
    struct ToolApproval {
        task: &'static str,
        limit: u64,
        maximum: u64,
        signature: [u8; 32],
    }
    #[derive(Clone, Copy)]
    struct State {
        catalog: StoredValue<Catalog>,
        catalog_revision: RwSignal<u32>,
        catalog_editor: RwSignal<String>,
        conversation: RwSignal<Conversation>,
        storage: RwSignal<Storage>,
        cursor: RwSignal<ConversationCursor>,
        editing: RwSignal<Option<Uuid>>,
        saved_draft: RwSignal<String>,
        transfer: RwSignal<String>,
        model: RwSignal<String>,
        key: RwSignal<String>,
        provider_keys: RwSignal<std::collections::HashMap<String, String>>,
        draft: RwSignal<String>,
        pending: RwSignal<bool>,
        preview: RwSignal<Option<StreamPreview>>,
        generation_abort: StoredValue<Option<futures_util::future::AbortHandle>>,
        images: RwSignal<Images>,
        image_job: RwSignal<Option<Uuid>>,
        picture_model: RwSignal<String>,
        picture_key: RwSignal<String>,
        picture_prompt: RwSignal<String>,
        picture_size: RwSignal<String>,
        picture_quality: RwSignal<String>,
        picture_format: RwSignal<String>,
        picture_edit: RwSignal<bool>,
        picture_request: RwSignal<Option<Uuid>>,
        picture_abort: StoredValue<Option<futures_util::future::AbortHandle>>,
        picture_result_url: RwSignal<String>,
        picture_result_name: RwSignal<String>,
        bundle_url: RwSignal<Option<String>>,
        bundle_name: RwSignal<String>,
        archive_passphrase: RwSignal<String>,
        archive_confirm: RwSignal<String>,
        local_snapshots: RwSignal<Vec<String>>,
        local_selected: RwSignal<String>,
        local_delete: RwSignal<Option<String>>,
        status: RwSignal<String>,
        chinese: RwSignal<bool>,
        theme: RwSignal<String>,
        font_size: RwSignal<u16>,
        answer_language: RwSignal<AnswerLanguage>,
        tts_language: RwSignal<AnswerLanguage>,
        sidebar_open: RwSignal<bool>,
        settings_tab: RwSignal<String>,
        recent_chats: RwSignal<Vec<(Uuid, String)>>,
        realtime_model: RwSignal<String>,
        realtime_key: RwSignal<String>,
        realtime_voice: RwSignal<String>,
        realtime_request: RwSignal<Option<Uuid>>,
        realtime_muted: RwSignal<bool>,
        realtime_transcript: RwSignal<String>,
        speech_model: RwSignal<String>,
        speech_key: RwSignal<String>,
        speech_voice: RwSignal<String>,
        speech_selected: RwSignal<Option<Uuid>>,
        speech_request: RwSignal<Option<Uuid>>,
        speech_abort: StoredValue<Option<futures_util::future::AbortHandle>>,
        speech_url: RwSignal<String>,
        search_model: RwSignal<String>,
        search_key: RwSignal<String>,
        search_query: RwSignal<String>,
        search_url: RwSignal<String>,
        search_count: RwSignal<String>,
        search_original: RwSignal<String>,
        search_localization: RwSignal<String>,
        search_content: RwSignal<bool>,
        search_results: RwSignal<Vec<chat_providers::search::Item>>,
        search_selected: RwSignal<usize>,
        search_request: RwSignal<Option<Uuid>>,
        search_abort: StoredValue<Option<futures_util::future::AbortHandle>>,
        ocr_model: RwSignal<String>,
        ocr_key: RwSignal<String>,
        ocr_file: RwSignal<Option<web_sys::File>, LocalStorage>,
        ocr_file_id: RwSignal<Option<Uuid>>,
        ocr_load: RwSignal<Option<Uuid>>,
        ocr_purpose: RwSignal<String>,
        ocr_request: RwSignal<Option<Uuid>>,
        ocr_abort: StoredValue<Option<futures_util::future::AbortHandle>>,
        ocr_result: RwSignal<Option<chat_providers::ocr::ResultPages>>,
        ocr_page: RwSignal<usize>,
        asr_model: RwSignal<String>,
        asr_key: RwSignal<String>,
        asr_audio: RwSignal<Option<AsrAudio>>,
        asr_load: RwSignal<Option<Uuid>>,
        asr_request: RwSignal<Option<Uuid>>,
        asr_abort: StoredValue<Option<futures_util::future::AbortHandle>>,
        asr_result: RwSignal<Option<AsrResult>>,
        asr_prompt: RwSignal<String>,
        asr_keywords: RwSignal<String>,
        asr_languages: RwSignal<String>,
        asr_temperature: RwSignal<String>,
        skills: RwSignal<SkillLibrary>,
        skill_selected: RwSignal<String>,
        skill_name: RwSignal<String>,
        skill_prompt: RwSignal<String>,
        skill_proposal: RwSignal<Option<String>>,
        memory: RwSignal<chat_core::memory::MemoryStore>,
        memory_conversation_read: RwSignal<bool>,
        memory_prompt_read: RwSignal<bool>,
        memory_conversation_write: RwSignal<bool>,
        memory_prompt_write: RwSignal<bool>,
        memory_fact: RwSignal<String>,
        memory_selected: RwSignal<String>,
        dream_interval: RwSignal<String>,
        dream_auth: RwSignal<Option<DreamAuthorization>>,
        dream_busy: RwSignal<bool>,
        dream_info: RwSignal<String>,
        dream_owners: RwSignal<Vec<String>>,
        dream_selected: RwSignal<String>,
        memory_summary_model: RwSignal<String>,
        memory_summary_key: RwSignal<String>,
        memory_summary_id: RwSignal<Option<Uuid>>,
        memory_summary_abort: StoredValue<Option<futures_util::future::AbortHandle>>,
        memory_archive_passphrase: RwSignal<String>,
        memory_archive_confirm: RwSignal<String>,
        memory_archive_url: RwSignal<Option<String>>,
        memory_archive_name: RwSignal<String>,
        memory_local_snapshots: RwSignal<Vec<String>>,
        memory_local_selected: RwSignal<String>,
        memory_local_delete: RwSignal<Option<String>>,
        memory_import: RwSignal<Option<(chat_core::memory::MemoryStore, Uuid, u64)>>,
        budget_policy: RwSignal<Option<BudgetPolicy>>,
        budget_limit_input: RwSignal<String>,
        budget_text_input: RwSignal<String>,
        budget_summary_input: RwSignal<String>,
        budget_info: RwSignal<String>,
        budget_pending: RwSignal<Vec<String>>,
        budget_settle_id: RwSignal<String>,
        budget_actual: RwSignal<String>,
        budget_busy: RwSignal<bool>,
        budget_text_approval: RwSignal<Option<BudgetApproval>>,
        budget_summary_approval: RwSignal<Option<BudgetApproval>>,
        budget_tool_maxima: RwSignal<std::collections::BTreeMap<String, u64>>,
        budget_tool_task: RwSignal<String>,
        budget_tool_input: RwSignal<String>,
        budget_tool_approval: RwSignal<Option<ToolApproval>>,
    }
    const THEMES: &[&str] = &[
        "system", "light", "dark", "macaron", "morandi", "monet", "earth", "candy", "retro",
    ];
    fn budget_amount(value: &str, positive: bool) -> Option<u64> {
        if value.is_empty() || value.len() > 13 || !value.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let value = value.parse::<u64>().ok()?;
        (value <= 1_000_000_000_000 && (!positive || value > 0)).then_some(value)
    }
    fn refresh_budget(state: State) {
        if state.budget_busy.get_untracked() {
            return;
        }
        state.budget_busy.set(true);
        spawn_local(async move {
            let parsed = budget_inspect()
                .await
                .ok()
                .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok());
            if let Some(data) = parsed {
                let policy = data
                    .get("limit")
                    .and_then(|v| v.as_u64())
                    .zip(data.get("text").and_then(|v| v.as_u64()))
                    .zip(data.get("summary").and_then(|v| v.as_u64()))
                    .and_then(|((limit, text), summary)| {
                        (limit <= 1_000_000_000_000
                            && (1..=1_000_000_000_000).contains(&text)
                            && (1..=1_000_000_000_000).contains(&summary))
                        .then_some(BudgetPolicy {
                            limit,
                            text,
                            summary,
                        })
                    });
                let spent = data.get("spent").and_then(|v| v.as_u64());
                let reserved = data.get("reserved").and_then(|v| v.as_u64());
                let pending = data
                    .get("pending")
                    .and_then(|v| v.as_array())
                    .filter(|v| v.len() <= 5000);
                if let (Some(spent), Some(reserved), Some(pending)) = (spent, reserved, pending) {
                    let entries = pending
                        .iter()
                        .filter_map(|item| {
                            Some(format!(
                                "{} | {} | {} µUSD",
                                item.get("id")?.as_str()?,
                                item.get("task")?.as_str()?,
                                item.get("maximum")?.as_u64()?
                            ))
                        })
                        .collect::<Vec<_>>();
                    if entries.len() == pending.len() {
                        let tools = data
                            .get("tools")
                            .and_then(|v| v.as_object())
                            .map(|tools| {
                                tools
                                    .iter()
                                    .filter_map(|(name, value)| {
                                        value.as_u64().map(|maximum| (name.clone(), maximum))
                                    })
                                    .collect()
                            })
                            .unwrap_or_default();
                        state.budget_info.set(format!(
                            "limit: {} µUSD; spent: {spent}; reserved: {reserved}; pending: {}",
                            policy.map_or_else(|| "unset".into(), |p| p.limit.to_string()),
                            entries.len()
                        ));
                        state.budget_pending.set(entries);
                        state.budget_tool_maxima.set(tools);
                        state.budget_policy.set(policy);
                        state.budget_busy.set(false);
                        return;
                    }
                }
            }
            state.budget_policy.set(None);
            state.budget_pending.set(Vec::new());
            state.budget_tool_maxima.set(Default::default());
            state
                .budget_info
                .set("账本不可用，调用将被阻止 / Ledger unavailable; requests are blocked".into());
            state.budget_busy.set(false);
        });
    }
    fn configure_budget(state: State) {
        if state.budget_busy.get_untracked() || state.pending.get_untracked() {
            return;
        }
        let values = budget_amount(&state.budget_limit_input.get_untracked(), false)
            .zip(budget_amount(
                &state.budget_text_input.get_untracked(),
                true,
            ))
            .zip(budget_amount(
                &state.budget_summary_input.get_untracked(),
                true,
            ));
        let Some(((limit, text), summary)) = values else {
            state
                .budget_info
                .set("请输入有效的整数微美元金额 / Enter valid integer micro-USD amounts".into());
            return;
        };
        state.budget_text_approval.set(None);
        state.budget_summary_approval.set(None);
        state.budget_tool_approval.set(None);
        state.budget_policy.set(None);
        state.budget_busy.set(true);
        spawn_local(async move {
            let result = budget_configure(limit as f64, text as f64, summary as f64).await;
            state.budget_busy.set(false);
            if result.is_ok() {
                refresh_budget(state);
            } else {
                state
                    .budget_info
                    .set("账本配置失败 / Could not configure ledger".into());
            }
        });
    }
    fn configure_tool_budget(state: State) {
        if state.budget_busy.get_untracked() {
            return;
        }
        let task = state.budget_tool_task.get_untracked();
        let Some(maximum) = budget_amount(&state.budget_tool_input.get_untracked(), true) else {
            state
                .budget_info
                .set("工具上界无效 / Invalid tool maximum".into());
            return;
        };
        if !["search", "fetch", "ocr", "asr", "tts", "image", "realtime"].contains(&task.as_str()) {
            return;
        }
        state.budget_tool_approval.set(None);
        state.budget_busy.set(true);
        spawn_local(async move {
            let result = budget_configure_tool(&task, maximum as f64).await;
            state.budget_busy.set(false);
            if result.is_ok() {
                refresh_budget(state);
            } else {
                state
                    .budget_info
                    .set("无法保存工具预算 / Could not save tool budget".into());
            }
        });
    }
    fn file_budget_signature(state: State, task: &str) -> Option<([u8; 32], String)> {
        let revision = state.catalog_revision.get_untracked().to_string();
        match task {
            "ocr" => {
                let id = state.ocr_file_id.get_untracked()?.to_string();
                let file = state.ocr_file.get_untracked()?;
                let description = format!(
                    "{} ({} bytes), model {}, purpose {}",
                    chat_providers::search::bounded(&file.name(), 100),
                    file.size(),
                    state.ocr_model.get_untracked(),
                    state.ocr_purpose.get_untracked()
                );
                let key = zeroize::Zeroizing::new(state.ocr_key.get_untracked());
                Some((
                    digest_fields(&[
                        task,
                        &id,
                        &revision,
                        &key,
                        &state.ocr_model.get_untracked(),
                        &state.ocr_purpose.get_untracked(),
                    ]),
                    description,
                ))
            }
            "asr" => {
                let audio = state.asr_audio.get_untracked()?;
                let id = audio.id.to_string();
                let description = format!(
                    "{} ({} bytes), model {}",
                    chat_providers::search::bounded(&audio.name, 100),
                    audio.bytes.len(),
                    state.asr_model.get_untracked()
                );
                let key = zeroize::Zeroizing::new(state.asr_key.get_untracked());
                let prompt = zeroize::Zeroizing::new(state.asr_prompt.get_untracked());
                let keywords = zeroize::Zeroizing::new(state.asr_keywords.get_untracked());
                let languages = state.asr_languages.get_untracked();
                let temperature = state.asr_temperature.get_untracked();
                let model = state.catalog.with_value(|catalog| {
                    catalog
                        .models
                        .get(&state.asr_model.get_untracked())
                        .cloned()
                })?;
                if chat_providers::openai_transcription::supports_model(&model)
                    && (audio.format.is_none() || asr_options(state).is_err())
                {
                    return None;
                }
                Some((
                    digest_fields(&[
                        task,
                        &id,
                        &revision,
                        &key,
                        &state.asr_model.get_untracked(),
                        &prompt,
                        &keywords,
                        &languages,
                        &temperature,
                    ]),
                    format!(
                        "{}; prompt {} chars, keywords {}, languages {}, temperature {}",
                        description,
                        prompt.chars().count(),
                        keywords.lines().count(),
                        languages,
                        temperature
                    ),
                ))
            }
            _ => None,
        }
    }
    fn approve_file_budget(state: State, task: &'static str) {
        if state.budget_busy.get_untracked()
            || state.ocr_request.get_untracked().is_some()
            || state.asr_request.get_untracked().is_some()
            || state.asr_load.get_untracked().is_some()
        {
            return;
        }
        let (Some(policy), Some(maximum), Some((signature, description))) = (
            state.budget_policy.get_untracked(),
            state
                .budget_tool_maxima
                .with_untracked(|m| m.get(task).copied()),
            file_budget_signature(state, task),
        ) else {
            state.budget_info.set("请先选择文件并配置该工具的费用上界 / Select a file and configure this tool's cost bound first".into());
            return;
        };
        state.budget_tool_approval.set(Some(ToolApproval {
            task,
            limit: policy.limit,
            maximum,
            signature,
        }));
        state.budget_info.set(format!("已核实 {task}：{description}；总限额 {}、单次上界 {} 微美元。更换文件或参数需重新核实 / Approved {task}: {description}; limit {}, maximum {} µUSD. Reapprove after changes.",policy.limit,maximum,policy.limit,maximum));
    }
    fn consume_file_budget(state: State, task: &'static str) -> Option<ToolApproval> {
        let approval = state.budget_tool_approval.get_untracked();
        state.budget_tool_approval.set(None);
        approval.filter(|a| {
            !state.budget_busy.get_untracked()
                && a.task == task
                && state
                    .budget_policy
                    .get_untracked()
                    .is_some_and(|p| p.limit == a.limit)
                && state
                    .budget_tool_maxima
                    .with_untracked(|m| m.get(task).copied())
                    == Some(a.maximum)
                && file_budget_signature(state, task)
                    .is_some_and(|(signature, _)| signature == a.signature)
        })
    }
    fn digest_fields(fields: &[&str]) -> [u8; 32] {
        use sha2::{Digest, Sha256};
        let mut hash = Sha256::new();
        for field in fields {
            hash.update((field.len() as u64).to_be_bytes());
            hash.update(field.as_bytes());
        }
        hash.finalize().into()
    }
    // Bind approval to the model configuration and key, not individual messages.
    // Each operation is still independently reserved in IndexedDB before sending.
    fn text_budget_signature(state: State) -> [u8; 32] {
        let key = zeroize::Zeroizing::new(state.key.get_untracked());
        let revision = state.catalog_revision.get_untracked().to_string();
        digest_fields(&[&key, &state.model.get_untracked(), &revision])
    }
    fn summary_budget_signature(state: State) -> [u8; 32] {
        let memory = state
            .memory
            .with_untracked(|m| format!("{}:{}:{}", m.owner(), m.revision(), m.enabled()));
        let flags = format!(
            "{:?}:{}",
            state.storage.get_untracked(),
            state.catalog_revision.get_untracked()
        );
        let key = zeroize::Zeroizing::new(state.memory_summary_key.get_untracked());
        digest_fields(&[
            &memory,
            &flags,
            &key,
            &state.memory_summary_model.get_untracked(),
        ])
    }
    fn approve_text_budget(state: State) {
        let Some(policy) = state.budget_policy.get_untracked() else {
            state.status.set("请先配置并刷新账本 / Configure and refresh the ledger first".into());
            return;
        };
        if state.key.get_untracked().trim().is_empty()
            || !state.catalog.with_value(|catalog| catalog.models.contains_key(&state.model.get_untracked()))
        {
            state.status.set("请选择模型并输入 API 密钥 / Select a model and enter an API key".into());
            return;
        }
        state.budget_text_approval.set(Some(BudgetApproval {
            policy,
            signature: text_budget_signature(state),
        }));
        state.status.set(format!("已确认文本模型和费用上界（每次 {} 微美元）；每次发送单独预留 / Text model and bound confirmed ({} µUSD per request); each request reserves separately", policy.text, policy.text));
    }
    fn text_budget_ready(state: State) -> bool {
        // Subscribe to the inputs even though the digest itself reads untracked values.
        let _ = (state.model.get(), state.key.get(), state.catalog_revision.get());
        let policy = state.budget_policy.get();
        let approval = state.budget_text_approval.get();
        !state.budget_busy.get() && approval.is_some_and(|approved| {
            policy == Some(approved.policy) && text_budget_signature(state) == approved.signature
        })
    }
    fn initial_theme() -> String {
        read_setting("chat.ui.theme.v2")
            .filter(|value| THEMES.contains(&value.as_str()))
            .or_else(|| {
                read_setting("chat.ui.dark.v1").map(|value| {
                    if value == "false" {
                        "light".to_owned()
                    } else {
                        "dark".to_owned()
                    }
                })
            })
            .unwrap_or_else(|| "system".to_owned())
    }
    fn change_theme(state: State, value: String) {
        if THEMES.contains(&value.as_str()) {
            state.theme.set(value.clone());
            save_setting(state, "chat.ui.theme.v2", &value);
        }
    }
    fn default_search_model(catalog: &Catalog) -> String {
        if let Some(route) = catalog.routes.get("search") {
            return catalog
                .models
                .get(&route.model)
                .filter(|model| chat_providers::supports(model, Capability::Search))
                .map(|_| route.model.clone())
                .unwrap_or_default();
        }
        catalog
            .by_capability(Capability::Search)
            .find(|(_, model)| chat_providers::supports(model, Capability::Search))
            .map(|(id, _)| id.to_owned())
            .unwrap_or_default()
    }
    fn default_picture_model(catalog: &Catalog) -> String {
        catalog
            .routes
            .get("image_generation")
            .map(|r| r.model.clone())
            .filter(|id| {
                catalog
                    .models
                    .get(id)
                    .is_some_and(chat_providers::openai_images::supports_model)
            })
            .or_else(|| {
                catalog
                    .by_capability(Capability::ImageGeneration)
                    .find(|(_, model)| chat_providers::openai_images::supports_model(model))
                    .map(|(id, _)| id.to_owned())
            })
            .unwrap_or_default()
    }
    fn default_ocr_model(catalog: &Catalog) -> String {
        if let Some(route) = catalog.routes.get("ocr") {
            return catalog
                .models
                .get(&route.model)
                .filter(|model| chat_providers::supports(model, Capability::Ocr))
                .map(|_| route.model.clone())
                .unwrap_or_default();
        }
        catalog
            .by_capability(Capability::Ocr)
            .find(|(_, model)| chat_providers::supports(model, Capability::Ocr))
            .map(|(id, _)| id.to_owned())
            .unwrap_or_default()
    }
    fn supports_asr(model: &chat_core::Model) -> bool {
        chat_providers::supports(model, Capability::Asr)
            || chat_providers::openai_transcription::supports_model(model)
    }
    fn asr_options(state: State) -> Result<chat_providers::openai_transcription::Options, ()> {
        let prompt = state.asr_prompt.get_untracked();
        let keywords = state.asr_keywords.get_untracked();
        let languages = state.asr_languages.get_untracked();
        let temperature = state.asr_temperature.get_untracked();
        let options = chat_providers::openai_transcription::Options {
            prompt: (!prompt.trim().is_empty()).then_some(prompt),
            keywords: keywords
                .lines()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
                .collect(),
            languages: languages
                .split(',')
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
                .collect(),
            temperature: if temperature.trim().is_empty() {
                None
            } else {
                Some(temperature.trim().parse().map_err(|_| ())?)
            },
        };
        options.validate().map_err(|_| ())?;
        Ok(options)
    }
    fn asr_format(name: &str) -> Option<chat_providers::openai_transcription::AudioFormat> {
        use chat_providers::openai_transcription::AudioFormat as F;
        match name.rsplit_once('.')?.1.to_ascii_lowercase().as_str() {
            "flac" => Some(F::Flac),
            "mp3" => Some(F::Mp3),
            "mp4" => Some(F::Mp4),
            "mpeg" => Some(F::Mpeg),
            "mpga" => Some(F::Mpga),
            "m4a" => Some(F::M4a),
            "ogg" | "opus" => Some(F::Ogg),
            "wav" => Some(F::Wav),
            "webm" => Some(F::Webm),
            _ => None,
        }
    }
    fn default_asr_model(catalog: &Catalog) -> String {
        if let Some(route) = catalog.routes.get("transcription") {
            return catalog
                .models
                .get(&route.model)
                .filter(|model| supports_asr(model))
                .map(|_| route.model.clone())
                .unwrap_or_default();
        }
        catalog
            .by_capability(Capability::Asr)
            .find(|(_, model)| supports_asr(model))
            .map(|(id, _)| id.to_owned())
            .unwrap_or_default()
    }
    fn read_setting(key: &str) -> Option<String> {
        web_sys::window()?
            .local_storage()
            .ok()??
            .get_item(key)
            .ok()?
    }
    fn save_setting(state: State, key: &str, value: &str) {
        let saved = web_sys::window()
            .and_then(|window| window.local_storage().ok().flatten())
            .is_some_and(|storage| storage.set_item(key, value).is_ok());
        if !saved {
            state
                .status
                .set("界面设置无法保存 / Could not save display settings".into());
        }
    }
    fn change_font(state: State, delta: i16) {
        let current = state.font_size.get_untracked();
        let next = (i32::from(current) + i32::from(delta)).clamp(12, 24) as u16;
        state.font_size.set(next);
        save_setting(state, "chat.ui.font_size.v1", &next.to_string());
    }
    fn change_interface_language(state: State) {
        let chinese = !state.chinese.get_untracked();
        state.chinese.set(chinese);
        save_setting(
            state,
            "chat.ui.language.v1",
            if chinese { "zh" } else { "en" },
        );
    }
    fn choose_image(state: State, event: web_sys::Event) {
        if state.pending.get_untracked() || state.image_job.get_untracked().is_some() {
            return;
        }
        let Some(input) = event
            .target()
            .and_then(|target| target.dyn_into::<web_sys::HtmlInputElement>().ok())
        else {
            return;
        };
        let file = input.files().and_then(|files| files.get(0));
        input.set_value("");
        let Some(file) = file else {
            return;
        };
        if file.size() <= 0.0 || file.size() > MAX_BYTES as f64 {
            state
                .status
                .set("图片大小超出限制 / Image exceeds size limit".into());
            return;
        }
        let job = Uuid::new_v4();
        state.image_job.set(Some(job));
        spawn_local(async move {
            let result = wasm_bindgen_futures::JsFuture::from(file.array_buffer()).await;
            if state.image_job.get_untracked() != Some(job) {
                return;
            }
            state.image_job.set(None);
            let Ok(buffer) = result else {
                state
                    .status
                    .set("无法读取图片 / Could not read image".into());
                return;
            };
            let bytes = js_sys::Uint8Array::new(&buffer);
            if bytes.length() as usize > MAX_BYTES {
                state
                    .status
                    .set("图片大小超出限制 / Image exceeds size limit".into());
                return;
            }
            let tree = state.conversation.get_untracked();
            let mut result = Ok(());
            state
                .images
                .update(|images| result = images.add(&tree, file.name(), bytes.to_vec()));
            state.status.set(result.err().unwrap_or("").into());
        });
    }

    fn apply_catalog(state: State) {
        if state.pending.get_untracked() {
            return;
        }
        let source = state.catalog_editor.get_untracked();
        if source.len() > 512 * 1024 {
            state.status.set("模型配置过大 / Catalog too large".into());
            return;
        }
        let catalog = match Catalog::from_toml(&source) {
            Ok(catalog) => catalog,
            Err(_) => {
                state
                    .status
                    .set("模型配置无效，未应用 / Invalid catalog; unchanged".into());
                return;
            }
        };
        let models = catalog
            .by_capability(Capability::Chat)
            .filter(|(_, model)| chat_providers::supports(model, Capability::Chat))
            .map(|(id, _)| id.to_owned())
            .collect::<Vec<_>>();
        let selected = catalog
            .routes
            .get("conversation")
            .map(|route| route.model.clone())
            .filter(|id| models.contains(id))
            .or_else(|| models.first().cloned())
            .unwrap_or_default();
        let realtime_model = catalog
            .by_capability(Capability::Live)
            .find(|(_, model)| chat_providers::openai_realtime::supports_model(model))
            .map(|(id, _)| id.to_owned())
            .unwrap_or_default();
        let speech_model = catalog
            .routes
            .get("read_aloud")
            .map(|route| route.model.clone())
            .unwrap_or_default();
        let memory_summary_model = catalog
            .routes
            .get("memory_summary")
            .map(|route| route.model.clone())
            .unwrap_or_default();
        let search_model = default_search_model(&catalog);
        let asr_model = default_asr_model(&catalog);
        let ocr_model = default_ocr_model(&catalog);
        let picture_model = default_picture_model(&catalog);
        clear_search(state);
        clear_asr(state);
        clear_ocr(state);
        stop_speech(state);
        stop_realtime(state);
        state.realtime_model.set(realtime_model);
        state.realtime_key.set(String::new());
        state.catalog.update_value(|current| *current = catalog);
        state.model.set(selected);
        state.key.set(String::new());
        state.memory_summary_model.set(memory_summary_model);
        state.memory_summary_key.set(String::new());
        state.speech_model.set(speech_model);
        state.speech_key.set(String::new());
        state.search_model.set(search_model);
        state.search_key.set(String::new());
        state.picture_model.set(picture_model);
        state.picture_key.set(String::new());
        state.ocr_model.set(ocr_model);
        state.ocr_key.set(String::new());
        state.asr_model.set(asr_model);
        state.asr_key.set(String::new());
        state
            .catalog_revision
            .update(|revision| *revision = revision.wrapping_add(1));
        let saved = web_sys::window()
            .and_then(|window| window.local_storage().ok().flatten())
            .is_some_and(|storage| storage.set_item("chat.catalog.toml.v1", &source).is_ok());
        state.status.set(
            if saved {
                "配置已应用并保存，密钥已清除 / Catalog applied and saved; key cleared"
            } else {
                "配置已应用，无法保存；密钥已清除 / Catalog applied but not saved; key cleared"
            }
            .into(),
        );
    }

    fn stop_realtime(state: State) {
        if let Some(id) = state.realtime_request.get_untracked() {
            state.realtime_request.set(None);
            realtime_stop(&id.to_string());
            spawn_local(async move {
                let _ = budget_end(&id.to_string(), true).await;
                refresh_budget(state);
            });
        }
        state.realtime_muted.set(false);
    }
    fn start_realtime(state: State) {
        if state.realtime_request.get_untracked().is_some() || state.budget_busy.get_untracked() {
            return;
        }
        let selected = state.realtime_model.get_untracked();
        let Some(model) = state.catalog.with_value(|catalog| {
            catalog
                .models
                .get(&selected)
                .filter(|m| chat_providers::openai_realtime::supports_model(m))
                .cloned()
        }) else {
            state
                .status
                .set("请选择实时语音模型 / Select a realtime model".into());
            return;
        };
        let key = zeroize::Zeroizing::new(state.realtime_key.get_untracked());
        let voice = state.realtime_voice.get_untracked();
        if key.is_empty()
            || key.len() > 1024
            || key.bytes().any(|b| b.is_ascii_control() || !b.is_ascii())
            || voice.is_empty()
            || voice.len() > 64
            || !voice
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        {
            state
                .status
                .set("实时语音密钥或音色无效 / Invalid realtime key or voice".into());
            return;
        }
        let (Some(policy), Some(maximum)) = (
            state.budget_policy.get_untracked(),
            state
                .budget_tool_maxima
                .with_untracked(|m| m.get("realtime").copied()),
        ) else {
            state
                .status
                .set("请先配置实时语音费用上界 / Configure the realtime cost bound first".into());
            return;
        };
        let id = Uuid::new_v4();
        state.realtime_request.set(Some(id));
        state.realtime_transcript.set(String::new());
        state
            .status
            .set("正在连接实时语音 / Connecting realtime voice".into());
        spawn_local(async move {
            if budget_begin(
                &id.to_string(),
                "realtime",
                policy.limit as f64,
                maximum as f64,
            )
            .await
            .is_err()
            {
                if state.realtime_request.try_get_untracked() == Some(Some(id)) {
                    state.realtime_request.set(None);
                    state
                        .status
                        .set("预算预留失败，未连接 / Reservation failed; not connected".into());
                    refresh_budget(state);
                }
                return;
            }
            if state.realtime_request.try_get_untracked() != Some(Some(id)) {
                let _ = budget_end(&id.to_string(), true).await;
                return;
            }
            let callback = wasm_bindgen::closure::Closure::wrap(Box::new(move |delta: String| {
                if state.realtime_request.try_get_untracked() != Some(Some(id)) {
                    return;
                }
                if delta.is_empty() {
                    state.status.set(
                        "实时语音已连接，最长 60 秒 / Realtime voice connected, maximum 60 seconds"
                            .into(),
                    );
                } else {
                    state.realtime_transcript.update(|text| {
                        if text.len().saturating_add(delta.len()) <= 65536 {
                            text.push_str(&delta);
                        }
                    });
                }
            })
                as Box<dyn FnMut(String)>);
            let result =
                realtime_start(&id.to_string(), &model.model_id, &key, &voice, &callback).await;
            let _ = budget_end(&id.to_string(), false).await;
            if state.realtime_request.try_get_untracked() == Some(Some(id)) {
                state.realtime_request.set(None);
                state.realtime_muted.set(false);
                state.status.set(if result.is_ok() { "实时语音已结束，请核账 / Realtime session ended; reconcile the charge" } else { "实时语音失败或被浏览器阻止，可能产生费用 / Realtime failed or blocked; charges may apply" }.into());
                refresh_budget(state);
            }
        });
    }
    fn stop_speech(state: State) {
        if let Some(id) = state.speech_request.get_untracked() {
            spawn_local(async move {
                let _ = budget_end(&id.to_string(), true).await;
                refresh_budget(state);
            });
        }
        state.speech_selected.set(None);
        if state
            .budget_tool_approval
            .get_untracked()
            .is_some_and(|a| a.task == "tts")
        {
            state.budget_tool_approval.set(None);
        }
        if let Some(audio) = web_sys::window()
            .and_then(|window| window.document())
            .and_then(|document| document.get_element_by_id("chat-speech-audio"))
            .and_then(|element| element.dyn_into::<web_sys::HtmlMediaElement>().ok())
        {
            let _ = audio.pause();
            audio.set_src("");
            audio.load();
        }
        state.speech_request.set(None);
        state.speech_abort.update_value(|current| {
            if let Some(handle) = current.take() {
                handle.abort();
            }
        });
        let url = state.speech_url.get_untracked();
        state.speech_url.set(String::new());
        if !url.is_empty() {
            let _ = web_sys::Url::revoke_object_url(&url);
        }
    }

    fn stop_picture(state: State) {
        if let Some(id) = state.picture_request.get_untracked() {
            spawn_local(async move {
                let _ = budget_end(&id.to_string(), true).await;
                refresh_budget(state);
            });
            state.pending.set(false);
        }
        state.picture_request.set(None);
        state.picture_abort.update_value(|v| {
            if let Some(handle) = v.take() {
                handle.abort();
            }
        });
    }
    fn clear_picture_result(state: State) {
        let url = state.picture_result_url.get_untracked();
        state.picture_result_url.set(String::new());
        state.picture_result_name.set(String::new());
        if !url.is_empty() {
            let _ = web_sys::Url::revoke_object_url(&url);
        }
    }
    fn picture_request(state: State) -> Option<chat_providers::openai_images::CreateRequest> {
        use chat_providers::openai_images::{CreateRequest, Format};
        let format = match state.picture_format.get_untracked().as_str() {
            "png" => Format::Png,
            "jpeg" => Format::Jpeg,
            "webp" => Format::Webp,
            "gif" => Format::Gif,
            _ => return None,
        };
        Some(CreateRequest {
            prompt: state.picture_prompt.get_untracked(),
            n: 1,
            output_format: format,
            size: Some(state.picture_size.get_untracked()),
            quality: Some(state.picture_quality.get_untracked()),
            background: None,
            complexity: None,
            moderation: None,
            output_compression: None,
            frame_count: None,
            frame_duration_ms: None,
            safety_identifier: None,
            svg: None,
        })
    }
    fn picture_signature(state: State) -> Option<[u8; 32]> {
        let model = state.catalog.with_value(|catalog| {
            catalog
                .models
                .get(&state.picture_model.get_untracked())
                .cloned()
        })?;
        let options = picture_request(state)?;
        options.body(&model).ok()?;
        if state.picture_edit.get_untracked()
            && (!model.input.contains(&Modality::Image)
                || state.images.with_untracked(|v| v.pending().is_empty()))
        {
            return None;
        }
        let key = zeroize::Zeroizing::new(state.picture_key.get_untracked());
        let pending = state
            .images
            .with_untracked(|v| format!("{:?}", v.pending()));
        let tree =
            zeroize::Zeroizing::new(state.conversation.with_untracked(|t| t.to_json()).ok()?);
        let cursor = state.cursor.with_untracked(|v| format!("{:?}", v.leaf()));
        Some(digest_fields(&[
            &key,
            &tree,
            &pending,
            &cursor,
            &state.catalog_revision.get_untracked().to_string(),
            &state.picture_model.get_untracked(),
            &state.picture_prompt.get_untracked(),
            &state.picture_size.get_untracked(),
            &state.picture_quality.get_untracked(),
            &state.picture_format.get_untracked(),
            &state.picture_edit.get_untracked().to_string(),
        ]))
    }
    fn approve_picture(state: State) {
        if state.pending.get_untracked()
            || state.budget_busy.get_untracked()
            || state.image_job.get_untracked().is_some()
        {
            return;
        }
        let (Some(policy), Some(maximum), Some(signature)) = (
            state.budget_policy.get_untracked(),
            state
                .budget_tool_maxima
                .with_untracked(|m| m.get("image").copied()),
            picture_signature(state),
        ) else {
            state.budget_info.set(
                "请先配置图片费用上界并检查输入 / Configure the image cost bound and check input"
                    .into(),
            );
            return;
        };
        state.budget_tool_approval.set(Some(ToolApproval {
            task: "image",
            limit: policy.limit,
            maximum,
            signature,
        }));
        state.budget_info.set(format!("已核实图片：模型 {}，{}，{}，输入图片 {}，总限额 {}、单次上界 {} 微美元 / Approved image; edits require reapproval",state.picture_model.get_untracked(),state.picture_size.get_untracked(),state.picture_quality.get_untracked(),if state.picture_edit.get_untracked() { state.images.with_untracked(|v| v.pending().len()) } else {0},policy.limit,maximum));
    }
    fn generate_picture(state: State) {
        use chat_providers::ImageResolver;
        if state.pending.get_untracked()
            || state.image_job.get_untracked().is_some()
            || state.editing.get_untracked().is_some()
        {
            return;
        }
        let approval = state.budget_tool_approval.get_untracked();
        state.budget_tool_approval.set(None);
        let Some(approval) = approval.filter(|a| {
            !state.budget_busy.get_untracked()
                && a.task == "image"
                && state
                    .budget_policy
                    .get_untracked()
                    .is_some_and(|p| p.limit == a.limit)
                && state
                    .budget_tool_maxima
                    .with_untracked(|m| m.get("image").copied())
                    == Some(a.maximum)
                && picture_signature(state) == Some(a.signature)
        }) else {
            state.status.set(
                "请先核实图片输入和费用上界 / Approve image input and cost bound first".into(),
            );
            return;
        };
        let Some(model) = state
            .catalog
            .with_value(|c| c.models.get(&state.picture_model.get_untracked()).cloned())
            .filter(chat_providers::openai_images::supports_model)
        else {
            return;
        };
        let key = state.picture_key.get_untracked();
        if key.trim().is_empty() {
            state
                .status
                .set("请输入图片模型密钥 / Enter an image API key".into());
            return;
        }
        let Some(options) = picture_request(state) else {
            return;
        };
        let mut tree = state.conversation.get_untracked();
        let mut images = state.images.get_untracked();
        let leaf = state.cursor.with_untracked(|v| v.leaf());
        if leaf.is_some_and(|id| tree.get(id).is_none_or(|m| m.role != Role::Assistant)) {
            state
                .status
                .set("请先完成或切换当前分支 / Complete or switch the current branch first".into());
            return;
        }
        let selected = if state.picture_edit.get_untracked() {
            images.content()
        } else {
            Vec::new()
        };
        let edits = selected
            .iter()
            .filter_map(|part| match part {
                Content::Attachment { id, .. } => Some(*id),
                _ => None,
            })
            .map(|id| {
                images
                    .resolve(id)
                    .map(|image| chat_providers::openai_images::EditImage::Inline {
                        media_type: image.media_type,
                        bytes: image.bytes,
                    })
            })
            .collect::<Result<Vec<_>, _>>();
        let Ok(edits) = edits else {
            state
                .status
                .set("无法读取选中图片 / Cannot read selected images".into());
            return;
        };
        let mut prompt_content = vec![Content::Text {
            text: options.prompt.clone(),
        }];
        prompt_content.extend(selected);
        let policy = MemoryPolicy {
            read: false,
            write: false,
        };
        let Ok(prompt_id) = tree.append(leaf, Role::User, prompt_content, policy) else {
            state
                .status
                .set("无法创建图片提示词 / Cannot create image prompt".into());
            return;
        };
        let edit = state.picture_edit.get_untracked();
        let id = Uuid::new_v4();
        let tree_id = tree.id;
        clear_picture_result(state);
        state.picture_request.set(Some(id));
        state.pending.set(true);
        state
            .status
            .set("正在生成图片；请求可能产生费用 / Generating image; charges may apply".into());
        let (future, handle) = futures_util::future::abortable(async move {
            if budget_begin(
                &id.to_string(),
                "image",
                approval.limit as f64,
                approval.maximum as f64,
            )
            .await
            .is_err()
            {
                return Err(None);
            }
            if state.picture_request.get_untracked() != Some(id) {
                let _ = budget_end(&id.to_string(), true).await;
                return Err(None);
            }
            let result = if edit {
                let request = chat_providers::openai_images::EditRequest {
                    options,
                    images: edits,
                    mask: None,
                    markup: None,
                    input_fidelity: None,
                };
                chat_providers::browser::edit_image(&model, key, &request).await
            } else {
                chat_providers::browser::generate_image(&model, key, &options).await
            };
            let _ = budget_end(&id.to_string(), false).await;
            result.map_err(Some)
        });
        state.picture_abort.set_value(Some(handle));
        spawn_local(async move {
            let result = future.await;
            if state.picture_request.try_get_untracked() != Some(Some(id)) {
                return;
            }
            state.picture_request.set(None);
            state.picture_abort.set_value(None);
            state.pending.set(false);
            refresh_budget(state);
            let generated = match result {
                Ok(Ok(value)) => value,
                Ok(Err(None)) => {
                    state
                        .status
                        .set("预算预留失败，未发送 / Budget reservation failed; not sent".into());
                    return;
                }
                Ok(Err(Some(_))) => {
                    state.status.set("生成失败或被 CORS 阻止；请求可能产生费用 / Generation failed or blocked by CORS; request may be billed".into());
                    return;
                }
                Err(_) => return,
            };
            let Some(image) = generated.images.into_iter().next() else {
                return;
            };
            let extension = match image.format {
                chat_providers::openai_images::Format::Png => "png",
                chat_providers::openai_images::Format::Jpeg => "jpg",
                chat_providers::openai_images::Format::Webp => "webp",
                chat_providers::openai_images::Format::Gif => "gif",
                _ => return,
            };
            let filename = format!("generated-{id}.{extension}");
            let parts = js_sys::Array::new();
            parts.push(&js_sys::Uint8Array::from(image.bytes.as_slice()));
            if let Ok(blob) = web_sys::Blob::new_with_u8_array_sequence(&parts)
                && let Ok(url) = web_sys::Url::create_object_url_with_blob(&blob)
            {
                state.picture_result_name.set(filename.clone());
                state.picture_result_url.set(url);
            }
            if state.conversation.with_untracked(|t| t.id) != tree_id
                || state.cursor.with_untracked(|v| v.leaf()) != leaf
            {
                state
                    .status
                    .set("对话已改变；请下载生成结果 / Chat changed; download the result".into());
                return;
            }
            let result = images
                .add_output(&tree, filename, image.bytes)
                .and_then(|attachment| {
                    tree.append(Some(prompt_id), Role::Assistant, vec![attachment], policy)
                        .map_err(|_| "Cannot append image")
                });
            match result {
                Ok(reply_id) => {
                    state.conversation.set(tree);
                    state.images.set(images);
                    state.conversation.with_untracked(|tree| {
                        state.cursor.update(|cursor| {
                            let _ = cursor.focus(tree, reply_id);
                        })
                    });
                    state.status.set(
                        "图片已加入对话；可另行下载 / Image added to chat; download also available"
                            .into(),
                    );
                }
                Err(_) => state.status.set(
                    "无法加入对话；请下载生成结果 / Could not add to chat; download result".into(),
                ),
            }
        });
    }

    fn stop_search(state: State) {
        if let Some(id) = state.search_request.get_untracked() {
            spawn_local(async move {
                let _ = budget_end(&id.to_string(), true).await;
                refresh_budget(state);
            });
        }
        state.search_request.set(None);
        state.search_abort.update_value(|current| {
            if let Some(handle) = current.take() {
                handle.abort();
            }
        });
    }
    fn clear_ocr(state: State) {
        if let Some(id) = state.ocr_request.get_untracked() {
            spawn_local(async move {
                let _ = budget_end(&id.to_string(), true).await;
                refresh_budget(state);
            });
        }
        state.ocr_request.set(None);
        state.ocr_load.set(None);
        state.ocr_abort.update_value(|current| {
            if let Some(handle) = current.take() {
                handle.abort();
            }
        });
        state.ocr_file.set(None);
        state.ocr_file_id.set(None);
        state.ocr_result.set(None);
        state.ocr_page.set(0);
    }
    fn choose_ocr_file(state: State, event: web_sys::Event) {
        if state.ocr_request.get_untracked().is_some() || state.ocr_load.get_untracked().is_some() {
            return;
        }
        let Some(input) = event
            .target()
            .and_then(|target| target.dyn_into::<web_sys::HtmlInputElement>().ok())
        else {
            return;
        };
        let file = input.files().and_then(|files| files.get(0));
        input.set_value("");
        let Some(file) = file else { return };
        clear_ocr(state);
        if file.size() <= 0.0 || file.size() > (100 * 1024 * 1024) as f64 {
            state
                .status
                .set("文件为空或超过 100 MiB / File is empty or exceeds 100 MiB".into());
            return;
        }
        let id = Uuid::new_v4();
        state.ocr_load.set(Some(id));
        state
            .status
            .set("正在读取文档快照 / Reading document snapshot".into());
        spawn_local(async move {
            let result = JsFuture::from(file.array_buffer()).await;
            if state.ocr_load.try_get_untracked() != Some(Some(id)) {
                if let Ok(value) = result {
                    let bytes = js_sys::Uint8Array::new(&value);
                    bytes.fill(0, 0, bytes.length());
                }
                return;
            }
            state.ocr_load.set(None);
            let Ok(value) = result else {
                state
                    .status
                    .set("无法读取文档 / Could not read document".into());
                return;
            };
            let bytes = js_sys::Uint8Array::new(&value);
            if bytes.length() == 0 || bytes.length() as usize > 100 * 1024 * 1024 {
                bytes.fill(0, 0, bytes.length());
                state
                    .status
                    .set("文件为空或超过 100 MiB / File is empty or exceeds 100 MiB".into());
                return;
            }
            let parts = js_sys::Array::new();
            parts.push(&bytes);
            let snapshot = web_sys::File::new_with_u8_array_sequence(&parts, &file.name());
            bytes.fill(0, 0, bytes.length());
            let Ok(snapshot) = snapshot else {
                state
                    .status
                    .set("无法创建文档快照 / Could not snapshot document".into());
                return;
            };
            state.ocr_file.set(Some(snapshot));
            state.ocr_file_id.set(Some(id));
            state.status.set("文档快照已准备；识别时才会上传 / Document snapshot ready; uploaded only when recognition starts".into());
        });
    }
    fn start_ocr(state: State) {
        if state.ocr_request.get_untracked().is_some() || state.ocr_load.get_untracked().is_some() {
            return;
        }
        let Some(file) = state.ocr_file.get_untracked() else {
            return;
        };
        let Some(model) = state
            .catalog
            .with_value(|catalog| {
                catalog
                    .models
                    .get(&state.ocr_model.get_untracked())
                    .cloned()
            })
            .filter(|model| chat_providers::supports(model, Capability::Ocr))
        else {
            state
                .status
                .set("OCR 模型不可用 / OCR model unavailable".into());
            return;
        };
        let key = state.ocr_key.get_untracked();
        if key.trim().is_empty() {
            state
                .status
                .set("请输入 OCR 密钥 / Enter an OCR API key".into());
            return;
        }
        let Some(approval) = consume_file_budget(state, "ocr") else {
            state.status.set(
                "请先核实 OCR 文件和费用上界 / Approve the OCR file and cost bound first".into(),
            );
            return;
        };
        let purpose = state.ocr_purpose.get_untracked();
        let id = Uuid::new_v4();
        state.ocr_request.set(Some(id));
        state
            .status
            .set("正在上传文件并识别，可能产生费用 / Uploading for OCR; charges may apply".into());
        let (future, handle) = futures_util::future::abortable(async move {
            if budget_begin(
                &id.to_string(),
                "ocr",
                approval.limit as f64,
                approval.maximum as f64,
            )
            .await
            .is_err()
            {
                return Err(None);
            }
            if state.ocr_request.get_untracked() != Some(id) {
                let _ = budget_end(&id.to_string(), true).await;
                return Err(None);
            }
            state.ocr_result.set(None);
            state.ocr_page.set(0);
            let result = chat_providers::browser::recognize_document(&model, key, file, &purpose)
                .await
                .map_err(Some);
            let _ = budget_end(&id.to_string(), false).await;
            result
        });
        state.ocr_abort.set_value(Some(handle));
        spawn_local(async move {
            let result = future.await;
            if state.ocr_request.try_get_untracked() != Some(Some(id)) {
                return;
            }
            state.ocr_request.set(None);
            state.ocr_abort.set_value(None);
            refresh_budget(state);
            match result {
                Ok(Ok(pages)) => { state.ocr_result.set(Some(pages)); state.status.set("OCR 已完成；请审阅结果 / OCR complete; review the result".into()); }
                Ok(Err(None)) => state.status.set("预算预留失败，未发送 / Budget reservation failed; not sent".into()),
                Ok(Err(Some(_))) => state.status.set("OCR 失败或被 CORS 阻止；请求可能产生费用 / OCR failed or blocked by CORS; request may be billed".into()),
                Err(_) => {}
            }
        });
    }
    fn insert_ocr_page(state: State) {
        if state.pending.get_untracked() || state.editing.get_untracked().is_some() {
            return;
        }
        let current = state.draft.get_untracked();
        let updated = state.ocr_result.with_untracked(|result| {
            result
                .as_ref()
                .and_then(|r| r.pages.get(state.ocr_page.get_untracked()))
                .map(|page| chat_providers::ocr::append_page(&current, page, 1024 * 1024))
        });
        let Some(updated) = updated else { return };
        let Ok(updated) = updated else {
            state
                .status
                .set("识别结果过大 / OCR page too large for draft".into());
            return;
        };
        state.draft.set(updated);
        state
            .status
            .set("已插入草稿；请审阅后发送 / Inserted into draft; review before sending".into());
    }

    fn stop_asr(state: State) {
        if let Some(id) = state.asr_request.get_untracked() {
            spawn_local(async move {
                let _ = budget_end(&id.to_string(), true).await;
                refresh_budget(state);
            });
        }
        state.asr_load.set(None);
        state.asr_request.set(None);
        state.asr_abort.update_value(|current| {
            if let Some(handle) = current.take() {
                handle.abort();
            }
        });
    }
    fn clear_asr(state: State) {
        stop_asr(state);
        state.asr_audio.set(None);
        state.asr_result.set(None);
    }
    fn choose_asr_audio(state: State, event: web_sys::Event) {
        if state.asr_load.get_untracked().is_some() || state.asr_request.get_untracked().is_some() {
            return;
        }
        let Some(input) = event
            .target()
            .and_then(|target| target.dyn_into::<web_sys::HtmlInputElement>().ok())
        else {
            return;
        };
        let file = input.files().and_then(|files| files.get(0));
        input.set_value("");
        let Some(file) = file else { return };
        clear_asr(state);
        let openai = state.catalog.with_value(|catalog| {
            catalog
                .models
                .get(&state.asr_model.get_untracked())
                .is_some_and(chat_providers::openai_transcription::supports_model)
        });
        let max_bytes = if openai {
            chat_providers::openai_transcription::MAX_FILE_BYTES
        } else {
            8 * 1024 * 1024
        };
        let format = asr_format(&file.name());
        if openai && format.is_none() {
            state
                .status
                .set("文件扩展名不受支持 / Unsupported audio filename extension".into());
            return;
        }
        if file.size() <= 0.0 || file.size() > max_bytes as f64 {
            state.status.set(
                "音频为空或超过模型文件上限 / Audio is empty or exceeds the model file limit"
                    .into(),
            );
            return;
        }
        let id = Uuid::new_v4();
        state.asr_load.set(Some(id));
        let name = file.name();
        spawn_local(async move {
            let result = JsFuture::from(file.array_buffer()).await;
            if state.asr_load.try_get_untracked() != Some(Some(id)) {
                // The read cannot be aborted, but a completed stale read must
                // not leave its temporary ArrayBuffer populated.
                if let Ok(value) = result {
                    let buffer = js_sys::Uint8Array::new(&value);
                    buffer.fill(0, 0, buffer.length());
                }
                return;
            }
            state.asr_load.set(None);
            let Ok(value) = result else {
                state
                    .status
                    .set("无法读取音频 / Could not read audio".into());
                return;
            };
            let buffer = js_sys::Uint8Array::new(&value);
            if buffer.length() as usize > max_bytes {
                buffer.fill(0, 0, buffer.length());
                state
                    .status
                    .set("音频超过模型文件上限 / Audio exceeds the model file limit".into());
                return;
            }
            let bytes = zeroize::Zeroizing::new(buffer.to_vec());
            buffer.fill(0, 0, buffer.length());
            if !openai && chat_providers::audio::validate_asr(&bytes).is_err() {
                state
                    .status
                    .set("音频格式或 WAV 时长无效 / Invalid audio format or WAV duration".into());
                return;
            }
            state.asr_audio.set(Some(AsrAudio {
                id,
                name: name
                    .chars()
                    .filter(|ch| !ch.is_control())
                    .take(255)
                    .collect(),
                format,
                bytes: std::sync::Arc::new(bytes),
            }));
            state.status.set(
                "音频已准备；点击转写后上传 / Audio ready; upload by starting transcription".into(),
            );
        });
    }
    fn start_asr(state: State) {
        if state.asr_request.get_untracked().is_some() || state.asr_load.get_untracked().is_some() {
            return;
        }
        let Some(audio) = state.asr_audio.get_untracked() else {
            state
                .status
                .set("请先选择音频 / Select an audio file first".into());
            return;
        };
        let Some(model) = state
            .catalog
            .with_value(|catalog| {
                catalog
                    .models
                    .get(&state.asr_model.get_untracked())
                    .cloned()
            })
            .filter(supports_asr)
        else {
            state
                .status
                .set("转写模型不可用 / Transcription model unavailable".into());
            return;
        };
        let key = state.asr_key.get_untracked();
        if key.trim().is_empty() {
            state
                .status
                .set("请输入转写 API 密钥 / Enter a transcription API key".into());
            return;
        }
        let openai = chat_providers::openai_transcription::supports_model(&model);
        let options = if openai {
            match asr_options(state) {
                Ok(options) => Some(options),
                Err(()) => {
                    state
                        .status
                        .set("转写选项无效 / Invalid transcription options".into());
                    return;
                }
            }
        } else {
            None
        };
        let Some(approval) = consume_file_budget(state, "asr") else {
            state
                .status
                .set("请先核实音频和费用上界 / Approve the audio and cost bound first".into());
            return;
        };
        let bytes = zeroize::Zeroizing::new(audio.bytes.to_vec());
        let id = Uuid::new_v4();
        state.asr_request.set(Some(id));
        state.status.set("正在向所选供应商上传音频，可能产生费用 / Uploading audio to the selected provider; charges may apply".into());
        let (future, handle) = futures_util::future::abortable(async move {
            if budget_begin(
                &id.to_string(),
                "asr",
                approval.limit as f64,
                approval.maximum as f64,
            )
            .await
            .is_err()
            {
                return Err(None);
            }
            if state.asr_request.get_untracked() != Some(id) {
                let _ = budget_end(&id.to_string(), true).await;
                return Err(None);
            }
            state.asr_result.set(None);
            let result = if let (Some(options), Some(format)) = (options, audio.format) {
                chat_providers::openai_transcription::transcribe_browser(
                    &model, key, bytes, format, &options,
                )
                .await
                .map(|result| AsrResult {
                    text: result.text,
                    duration_ms: None,
                    languages: result
                        .languages
                        .into_iter()
                        .map(|language| language.code)
                        .collect(),
                    usage: result.usage,
                })
            } else {
                chat_providers::browser::transcribe_audio(&model, key, bytes)
                    .await
                    .map(|result| AsrResult {
                        text: result.text,
                        duration_ms: Some(result.duration_ms),
                        languages: Vec::new(),
                        usage: None,
                    })
            }
            .map_err(Some);
            let _ = budget_end(&id.to_string(), false).await;
            result
        });
        state.asr_abort.set_value(Some(handle));
        spawn_local(async move {
            let result = future.await;
            if state.asr_request.try_get_untracked() != Some(Some(id)) {
                return;
            }
            state.asr_request.set(None);
            state.asr_abort.set_value(None);
            refresh_budget(state);
            match result {
                Ok(Ok(transcript)) => { state.asr_result.set(Some(transcript)); state.status.set("转写完成；审阅后可插入草稿 / Transcription complete; review before inserting".into()); }
                Ok(Err(None)) => state.status.set("预算预留失败，未发送 / Budget reservation failed; not sent".into()),
                Ok(Err(Some(_))) => state.status.set("转写失败或被 CORS 阻止；请求可能产生费用 / Transcription failed or blocked by CORS; request may be billed".into()),
                Err(_) => {}
            }
        });
    }
    fn insert_asr(state: State) {
        if state.pending.get_untracked() || state.editing.get_untracked().is_some() {
            return;
        }
        let Some(result) = state.asr_result.get_untracked() else {
            return;
        };
        let current = state.draft.get_untracked();
        if current
            .len()
            .saturating_add(result.text.len())
            .saturating_add(1)
            > 1024 * 1024
        {
            state
                .status
                .set("转写过大，无法插入草稿 / Transcript too large for draft".into());
            return;
        }
        state.draft.set(format!("{current}\n{}", result.text));
        state
            .status
            .set("已插入草稿；请审阅后再发送 / Inserted into draft; review before sending".into());
    }
    fn clear_search(state: State) {
        stop_search(state);
        state.search_query.set(String::new());
        state.search_url.set(String::new());
        state.search_original.set(String::new());
        state.search_localization.set(String::new());
        state.search_results.set(Vec::new());
        state.search_selected.set(0);
    }
    #[derive(Clone, Copy, Debug)]
    enum SearchAction {
        Search,
        FetchSelected,
        FetchManual,
    }
    fn search_budget_signature(state: State, action: SearchAction) -> [u8; 32] {
        let key = zeroize::Zeroizing::new(state.search_key.get_untracked());
        let selected = state.search_results.with_untracked(|items| {
            items
                .get(state.search_selected.get_untracked())
                .map(|item| item.url.clone())
                .unwrap_or_default()
        });
        let flags = format!(
            "{:?}:{}:{}:{}",
            action,
            state.catalog_revision.get_untracked(),
            state.search_selected.get_untracked(),
            state.search_content.get_untracked()
        );
        digest_fields(&[
            &key,
            &flags,
            &selected,
            &state.search_model.get_untracked(),
            &state.search_query.get_untracked(),
            &state.search_url.get_untracked(),
            &state.search_count.get_untracked(),
            &state.search_original.get_untracked(),
            &state.search_localization.get_untracked(),
        ])
    }
    fn approve_search_budget(state: State, action: SearchAction) {
        if state.search_request.get_untracked().is_some() || state.budget_busy.get_untracked() {
            return;
        }
        let task = if matches!(action, SearchAction::Search) {
            "search"
        } else {
            "fetch"
        };
        let (Some(policy), Some(maximum)) = (
            state.budget_policy.get_untracked(),
            state
                .budget_tool_maxima
                .with_untracked(|m| m.get(task).copied()),
        ) else {
            state
                .budget_info
                .set("请先配置该工具的费用上界 / Configure this tool's cost bound first".into());
            return;
        };
        state.budget_tool_approval.set(Some(ToolApproval {
            task,
            limit: policy.limit,
            maximum,
            signature: search_budget_signature(state, action),
        }));
        state.budget_info.set(format!("已核实 {task}：总限额 {}、单次上界 {} 微美元；修改输入后需重新核实 / Approved {task}: limit {}, maximum {} µUSD; changes require reapproval",policy.limit,maximum,policy.limit,maximum));
    }
    fn search_request(state: State, action: SearchAction) {
        if state.search_request.get_untracked().is_some() {
            return;
        }
        let approval = state.budget_tool_approval.get_untracked();
        state.budget_tool_approval.set(None);
        let task = if matches!(action, SearchAction::Search) {
            "search"
        } else {
            "fetch"
        };
        let Some(approval) = approval.filter(|a| {
            !state.budget_busy.get_untracked()
                && a.task == task
                && state
                    .budget_policy
                    .get_untracked()
                    .is_some_and(|p| p.limit == a.limit)
                && state
                    .budget_tool_maxima
                    .with_untracked(|m| m.get(task).copied())
                    == Some(a.maximum)
                && a.signature == search_budget_signature(state, action)
        }) else {
            state.status.set(
                "请先核实该工具的输入和费用上界 / Approve this tool's input and cost bound first"
                    .into(),
            );
            return;
        };
        let Some(model) = state
            .catalog
            .with_value(|catalog| {
                catalog
                    .models
                    .get(&state.search_model.get_untracked())
                    .cloned()
            })
            .filter(|model| chat_providers::supports(model, Capability::Search))
        else {
            state
                .status
                .set("搜索模型不可用 / Search model unavailable".into());
            return;
        };
        let key = state.search_key.get_untracked();
        if key.trim().is_empty() {
            state
                .status
                .set("请输入搜索 API 密钥 / Enter a search API key".into());
            return;
        }
        let index = state.search_selected.get_untracked();
        let fetch = !matches!(action, SearchAction::Search);
        let manual = matches!(action, SearchAction::FetchManual);
        let input = if fetch {
            let url = if manual {
                state.search_url.get_untracked()
            } else {
                let Some(item) = state.search_results.get_untracked().get(index).cloned() else {
                    return;
                };
                item.url
            };
            if !chat_providers::search::valid_url(&url) {
                state.status.set("网址无效 / Invalid URL".into());
                return;
            }
            url
        } else {
            let query = state.search_query.get_untracked();
            if query.trim().is_empty() || query.chars().count() > 128 {
                state
                    .status
                    .set("查询须为 1–128 字符 / Query must contain 1–128 characters".into());
                return;
            }
            query
        };
        let options = if fetch {
            None
        } else {
            match chat_providers::search::Options::from_inputs(
                &state.search_count.get_untracked(),
                &state.search_original.get_untracked(),
                &state.search_localization.get_untracked(),
                state.search_content.get_untracked(),
            ) {
                Ok(options) => Some(options),
                Err(_) => {
                    state.status.set("搜索参数无效：检查数量、原始问题及 IP / Invalid search count, original question or IP".into());
                    return;
                }
            }
        };
        let id = Uuid::new_v4();
        state.search_request.set(Some(id));
        state.status.set(if fetch { "正在向 DeepSeek 发送选中网址，可能产生费用 / Sending selected URL to DeepSeek; charges may apply" } else { "正在向 DeepSeek 发送查询，可能产生费用 / Sending query to DeepSeek; charges may apply" }.into());
        enum Outcome {
            Search(Vec<chat_providers::search::Item>),
            Page(String, String, String),
        }
        let (future, handle) = futures_util::future::abortable(async move {
            if budget_begin(
                &id.to_string(),
                task,
                approval.limit as f64,
                approval.maximum as f64,
            )
            .await
            .is_err()
            {
                return Err(None);
            }
            if state.search_request.get_untracked() != Some(id) {
                let _ = budget_end(&id.to_string(), true).await;
                return Err(None);
            }
            let result = if fetch {
                chat_providers::browser::fetch_page(&model, key, &input)
                    .await
                    .map(|(title, content)| Outcome::Page(input, title, content))
                    .map_err(Some)
            } else {
                match options {
                    Some(options) => chat_providers::browser::search(&model, key, &input, &options)
                        .await
                        .map(Outcome::Search)
                        .map_err(Some),
                    None => Err(Some(Error::InvalidInput)),
                }
            };
            let _ = budget_end(&id.to_string(), false).await;
            result
        });
        state.search_abort.set_value(Some(handle));
        spawn_local(async move {
            let result = future.await;
            if state.search_request.try_get_untracked() != Some(Some(id)) {
                return;
            }
            state.search_request.set(None);
            state.search_abort.set_value(None);
            refresh_budget(state);
            match result {
                Ok(Ok(Outcome::Search(items))) => { state.status.set(format!("{} 条结果；内容未经验证 / {} results; content is untrusted", items.len(), items.len())); state.search_selected.set(0); state.search_results.set(items); }
                Ok(Ok(Outcome::Page(url, title, content))) => {
                    if manual { state.search_results.set(vec![chat_providers::search::Item { title, url, snippet: String::new(), summary: String::new(), content }]); state.search_selected.set(0); }
                    else { state.search_results.update(|items| { if let Some(item) = items.get_mut(index) { if !title.is_empty() { item.title = title; } item.content = content; } }); }
                    state.status.set("页面已获取；内容未经验证 / Page fetched; content is untrusted".into());
                }
                Ok(Err(None)) => state.status.set("预算预留失败，未发送 / Budget reservation failed; not sent".into()),
                Ok(Err(Some(_))) => state.status.set("搜索失败或被 CORS 阻止；请求可能产生费用 / Search failed or blocked by CORS; request may be billed".into()),
                Err(_) => {}
            }
        });
    }
    fn insert_search_result(state: State) {
        if state.pending.get_untracked() || state.editing.get_untracked().is_some() {
            return;
        }
        let Some(item) = state
            .search_results
            .get_untracked()
            .get(state.search_selected.get_untracked())
            .cloned()
        else {
            return;
        };
        let addition = format!(
            "\n[Untrusted search result / 未经验证的搜索结果]\n{}\n{}\n{}\n{}\n{}\n",
            item.title, item.url, item.snippet, item.summary, item.content
        );
        let current = state.draft.get_untracked();
        if current.len().saturating_add(addition.len()) > 1024 * 1024 {
            state
                .status
                .set("结果过大，无法插入草稿 / Result too large for draft".into());
            return;
        }
        state.draft.set(format!("{current}{addition}"));
        state
            .status
            .set("已插入草稿；请审阅后再发送 / Inserted into draft; review before sending".into());
    }

    fn propose_skill(state: State, id: Uuid) {
        if state.pending.get_untracked() {
            return;
        }
        if state.skill_proposal.get_untracked().is_some() {
            state
                .status
                .set("请先处理现有 skill 草案 / Review the existing skill proposal first".into());
            return;
        }
        let candidate = state.conversation.with_untracked(|tree| {
            tree.get(id)
                .filter(|message| {
                    message.role == Role::Assistant
                        && message
                            .content
                            .iter()
                            .all(|part| matches!(part, Content::Text { .. }))
                })
                .map(|message| {
                    message
                        .content
                        .iter()
                        .filter_map(|part| match part {
                            Content::Text { text } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                })
        });
        match candidate {
            Some(candidate) if !candidate.trim().is_empty() && candidate.len() <= chat_core::skills::MAX_PROMPT_BYTES => {
                state.skill_proposal.set(Some(candidate));
                state.status.set("请审阅草案，再选择是否替换编辑器 / Review the proposal before replacing the editor".into());
            }
            _ => state.status.set("回复为空、含附件或超过 skill 大小限制 / Response is empty, contains attachments, or exceeds the skill size limit".into()),
        }
    }

    fn speech_wav(pcm: &[u8]) -> Result<String, Error> {
        let len = u32::try_from(pcm.len()).map_err(|_| Error::ResponseTooLarge)?;
        if len == 0 || !len.is_multiple_of(2) {
            return Err(Error::InvalidResponse);
        }
        let mut wav = Vec::with_capacity(pcm.len() + 44);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(
            &len.checked_add(36)
                .ok_or(Error::ResponseTooLarge)?
                .to_le_bytes(),
        );
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&24_000u32.to_le_bytes());
        wav.extend_from_slice(&48_000u32.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&len.to_le_bytes());
        wav.extend_from_slice(pcm);
        let bytes = js_sys::Uint8Array::from(wav.as_slice());
        let parts = js_sys::Array::new();
        parts.push(&bytes);
        let options = web_sys::BlobPropertyBag::new();
        options.set_type("audio/wav");
        let blob = web_sys::Blob::new_with_u8_array_sequence_and_options(&parts, &options)
            .map_err(|_| Error::InvalidResponse)?;
        web_sys::Url::create_object_url_with_blob(&blob).map_err(|_| Error::InvalidResponse)
    }

    fn attachment_preview(state: State, id: Uuid, name: String) -> impl IntoView {
        use std::sync::{Arc, Mutex};
        let visible_url = RwSignal::new(None::<String>);
        let owned_url = Arc::new(Mutex::new(None::<String>));
        let cleanup_url = owned_url.clone();
        on_cleanup(move || {
            if let Ok(mut guard) = cleanup_url.lock()
                && let Some(url) = guard.take()
            {
                let _ = web_sys::Url::revoke_object_url(&url);
            }
        });
        let alt = name.clone();
        view! {
            <div class="attachment-preview">
                <span class="subtle">{format!("📎 {name}")}</span>
                <button type="button" on:click=move |_| {
                    if let Some(url) = owned_url.lock().ok().and_then(|mut guard| guard.take()) {
                        let _ = web_sys::Url::revoke_object_url(&url);
                        visible_url.set(None);
                        return;
                    }
                    let result = state.images.with_untracked(|images| images.preview(id)).and_then(|image| {
                        let bytes = js_sys::Uint8Array::from(image.bytes.as_slice());
                        let parts = js_sys::Array::new();
                        parts.push(&bytes);
                        let options = web_sys::BlobPropertyBag::new();
                        options.set_type(&image.media_type);
                        let blob = web_sys::Blob::new_with_u8_array_sequence_and_options(&parts, &options).map_err(|_| Error::InvalidInput)?;
                        web_sys::Url::create_object_url_with_blob(&blob).map_err(|_| Error::InvalidInput)
                    });
                    match result {
                        Ok(url) => {
                            if let Ok(mut guard) = owned_url.lock() { *guard = Some(url.clone()); visible_url.set(Some(url)); }
                            else { let _ = web_sys::Url::revoke_object_url(&url); }
                        }
                        Err(_) => state.status.set("无法预览图片：格式无效或尺寸过大 / Cannot preview image: invalid format or dimensions".into()),
                    }
                }>{move || if visible_url.get().is_some() { if state.chinese.get() { "关闭预览" } else { "Close preview" } } else if state.chinese.get() { "预览" } else { "Preview" }}</button>
                {move || visible_url.get().map(|src| view! { <img class="local-image-preview" src=src alt=alt.clone() /> })}
            </div>
        }
    }

    fn speech_signature(state: State, id: Uuid) -> Option<([u8; 32], usize)> {
        let text = zeroize::Zeroizing::new(state.conversation.with_untracked(|tree| {
            tree.get(id).filter(|m| m.role == Role::Assistant).map(|m| {
                m.content
                    .iter()
                    .filter_map(|part| match part {
                        Content::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            })
        })?);
        let count = chat_providers::deepseek_tts_character_estimate(&text);
        if text.trim().is_empty() || count > 10_000 || text.len() > 64 * 1024 {
            return None;
        }
        let key = zeroize::Zeroizing::new(state.speech_key.get_untracked());
        Some((
            digest_fields(&[
                &id.to_string(),
                &text,
                &key,
                &state.speech_model.get_untracked(),
                &state.speech_voice.get_untracked(),
                &state.catalog_revision.get_untracked().to_string(),
            ]),
            count,
        ))
    }
    fn select_speech(state: State, id: Uuid) {
        stop_speech(state);
        state.speech_selected.set(Some(id));
        state.status.set("已选择回复；请在朗读设置中核实费用后开始 / Response selected; approve the cost in speech settings".into());
    }
    fn approve_speech_budget(state: State) {
        if state.speech_request.get_untracked().is_some() || state.budget_busy.get_untracked() {
            return;
        }
        let (Some(id), Some(policy), Some(maximum)) = (
            state.speech_selected.get_untracked(),
            state.budget_policy.get_untracked(),
            state
                .budget_tool_maxima
                .with_untracked(|m| m.get("tts").copied()),
        ) else {
            state.budget_info.set(
                "请先选择回复并配置 TTS 上界 / Select a response and configure the TTS bound first"
                    .into(),
            );
            return;
        };
        let Some((signature, count)) = speech_signature(state, id) else {
            state
                .budget_info
                .set("回复为空或超过朗读限制 / Response is empty or exceeds speech limits".into());
            return;
        };
        state.budget_tool_approval.set(Some(ToolApproval {
            task: "tts",
            limit: policy.limit,
            maximum,
            signature,
        }));
        state.budget_info.set(format!("已核实 TTS：模型 {}，音色 {}，估计字符 {}，总限额 {}、单次上界 {} 微美元；修改后需重新核实 / Approved TTS; changes require reapproval", state.speech_model.get_untracked(), state.speech_voice.get_untracked(), count, policy.limit, maximum));
    }
    fn media_preview(state: State, media: chat_markdown::RemoteMedia) -> impl IntoView {
        let visible = RwSignal::new(false);
        let audio = media.kind == chat_markdown::MediaKind::Audio;
        let url = media.url;
        let address = url.clone();
        view! { <div class="remote-media-control">
            <span class="media-address">{address}</span>
            <button type="button" on:click=move |_| visible.update(|v| *v = !*v)>{move || if visible.get() { if state.chinese.get() { "关闭媒体" } else { "Close media" } } else if audio { if state.chinese.get() { "加载音频" } else { "Load audio" } } else if state.chinese.get() { "加载视频" } else { "Load video" }}</button>
            {move || visible.get().then(|| { let src = url.clone(); if audio { view! { <audio controls preload="none" src=src></audio> }.into_any() } else { view! { <video controls preload="none" src=src></video> }.into_any() } })}
        </div> }
    }

    fn speak(state: State, id: Uuid) {
        if state.speech_request.get_untracked().is_some() {
            return;
        }
        let approval = state.budget_tool_approval.get_untracked();
        state.budget_tool_approval.set(None);
        let Some(approval) = approval.filter(|a| {
            !state.budget_busy.get_untracked()
                && a.task == "tts"
                && state.speech_selected.get_untracked() == Some(id)
                && state
                    .budget_policy
                    .get_untracked()
                    .is_some_and(|p| p.limit == a.limit)
                && state
                    .budget_tool_maxima
                    .with_untracked(|m| m.get("tts").copied())
                    == Some(a.maximum)
                && speech_signature(state, id)
                    .is_some_and(|(signature, _)| signature == a.signature)
        }) else {
            state
                .status
                .set("请先核实朗读内容和费用上界 / Approve the speech and cost bound first".into());
            return;
        };
        let text = state.conversation.with_untracked(|tree| {
            tree.get(id).filter(|m| m.role == Role::Assistant).map(|m| {
                m.content
                    .iter()
                    .filter_map(|part| match part {
                        Content::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            })
        });
        let Some(text) = text else {
            return;
        };
        if text.trim().is_empty()
            || chat_providers::deepseek_tts_character_estimate(&text) > 10_000
            || text.len() > 64 * 1024
        {
            state
                .status
                .set("回复为空或超过朗读限制 / Response is empty or exceeds speech limits".into());
            return;
        }
        let model = state.catalog.with_value(|catalog| {
            catalog
                .models
                .get(&state.speech_model.get_untracked())
                .cloned()
        });
        let Some(model) = model.filter(|model| chat_providers::supports(model, Capability::Tts))
        else {
            state
                .status
                .set("请选择朗读模型 / Select a speech model".into());
            return;
        };
        let key = state.speech_key.get_untracked();
        if key.trim().is_empty() {
            state
                .status
                .set("请输入朗读 API 密钥 / Enter a speech API key".into());
            return;
        }
        stop_speech(state);
        let request_id = Uuid::new_v4();
        state.speech_request.set(Some(request_id));
        state.status.set("正在发送回复并合成朗读，可能产生费用… / Sending response for speech synthesis; charges may apply…".into());
        let voice = state.speech_voice.get_untracked();
        let (future, handle) = futures_util::future::abortable(async move {
            if budget_begin(
                &request_id.to_string(),
                "tts",
                approval.limit as f64,
                approval.maximum as f64,
            )
            .await
            .is_err()
            {
                return Err(None);
            }
            if state.speech_request.try_get_untracked() != Some(Some(request_id)) {
                let _ = budget_end(&request_id.to_string(), true).await;
                return Err(None);
            }
            let result = chat_providers::browser::synthesize_speech(&model, key, &text, &voice)
                .await
                .map_err(Some);
            let _ = budget_end(&request_id.to_string(), false).await;
            result
        });
        state.speech_abort.set_value(Some(handle));
        spawn_local(async move {
            let result = future.await;
            if state.speech_request.try_get_untracked() != Some(Some(request_id)) {
                return;
            }
            state.speech_request.set(None);
            state.speech_abort.set_value(None);
            refresh_budget(state);
            match result {
                Ok(Ok(pcm)) => match speech_wav(&pcm) {
                    Ok(url) => {
                        state.speech_url.set(url);
                        state.status.set("朗读已生成，请在朗读设置中播放 / Speech ready; play it in speech settings".into());
                    }
                    Err(_) => state
                        .status
                        .set("无法创建音频 / Could not create audio".into()),
                },
                Ok(Err(None)) => state.status.set(
                    "预算预留失败，未发送朗读请求 / Budget reservation failed; speech was not sent"
                        .into(),
                ),
                Ok(Err(Some(_))) => state.status.set(
                    "朗读失败；请求可能产生费用 / Speech failed; request may be billed".into(),
                ),
                Err(_) => {}
            }
        });
    }

    fn send(state: State, retry: bool) {
        if state.pending.get_untracked() || state.image_job.get_untracked().is_some() {
            return;
        }
        let approval = state.budget_text_approval.get_untracked();
        let Some(approval) = approval.filter(|approved| {
            !state.budget_busy.get_untracked()
                && state.budget_policy.get_untracked() == Some(approved.policy)
                && text_budget_signature(state) == approved.signature
        }) else {
            state.status.set("请先确认文本模型和费用上界 / Confirm the text model and cost bound first".into());
            return;
        };
        let key = state.key.get_untracked();
        let selected = state.model.get_untracked();
        let model = state
            .catalog
            .with_value(|catalog| catalog.models.get(&selected).cloned());
        let Some(model) = model else {
            state.status.set("未选择模型 / No model selected".into());
            return;
        };
        if key.trim().is_empty() {
            state
                .status
                .set("请输入 API 密钥 / Enter an API key".into());
            return;
        }
        let current = state.cursor.with_untracked(|cursor| cursor.leaf());
        if model.protocol == "agnes_chat_completions" {
            let branch_has_image = current.is_some_and(|id| {
                state.conversation.with_untracked(|tree| {
                    tree.branch(id).ok().is_some_and(|branch| branch.iter().any(|message| {
                        message.content.iter().any(|part| matches!(part, Content::Attachment { .. }))
                    }))
                })
            });
            if branch_has_image || (!retry && !state.images.with_untracked(|images| images.pending().is_empty())) {
                state.status.set("Agnes 暂不支持本地图片；请移除图片或新建对话 / Agnes local images are not yet supported; remove the image or start a new chat".into());
                return;
            }
            let prompt_write = if retry { current.and_then(|id| state.conversation.with_untracked(|tree| tree.get(id).map(|message| message.memory.write))).unwrap_or(false) } else { state.memory_prompt_write.get_untracked() };
            if state.memory.with_untracked(|memory| memory.enabled()) && state.memory_conversation_write.get_untracked() && prompt_write {
                state.status.set("Agnes 暂不支持模型写入记忆；请关闭写入授权 / Agnes memory writes are not yet supported; disable write permission".into());
                return;
            }
        }
        if model.protocol == "gemini_interactions" {
            let (prompt_read, prompt_write) = if retry {
                current.and_then(|id| state.conversation.with_untracked(|tree| tree.get(id).map(|m| (m.memory.read, m.memory.write)))).unwrap_or((false, false))
            } else { (state.memory_prompt_read.get_untracked(), state.memory_prompt_write.get_untracked()) };
            if state.memory.with_untracked(|memory| memory.enabled()) &&
                ((state.memory_conversation_read.get_untracked() && prompt_read) || (state.memory_conversation_write.get_untracked() && prompt_write)) {
                state.status.set("Gemini 暂不支持读取或写入记忆；请关闭相应授权 / Gemini memory reads and writes are not yet supported; disable the corresponding permissions".into());
                return;
            }
            let selected = match state.editing.get_untracked() {
                Some(id) => state.conversation.with_untracked(|tree| tree.get(id).and_then(|m| m.parent)),
                None => current,
            };
            let available = selected.is_none_or(|id| state.conversation.with_untracked(|tree| {
                tree.branch(id).ok().is_some_and(|branch| branch.iter().filter(|m| m.role == Role::Assistant).all(|m| {
                    tree.gemini_steps(m.id).is_some_and(|steps| {
                        if steps.model_id != model.model_id { return false; }
                        let raw = serde_json::json!({"status":"completed", "steps":steps.steps});
                        let parsed = serde_json::to_vec(&raw).ok().and_then(|bytes| chat_providers::gemini::parse_response(&bytes).ok());
                        let expected = m.content.iter().try_fold(String::new(), |mut text, part| match part {
                            Content::Text { text: part } => { text.push_str(part); Some(text) },
                            _ => None,
                        });
                        parsed.zip(expected).is_some_and(|(parsed, expected)| parsed.text == expected)
                    })
                }))
            }));
            if !available {
                state.status.set("Gemini 的原始历史不可用或模型不匹配；请新建对话 / Gemini history is unavailable or model changed; start a new chat".into());
                return;
            }
        }
        let pending_prompt = current.is_some_and(|id| {
            state
                .conversation
                .with_untracked(|c| c.get(id).is_some_and(|m| m.role == Role::User))
        });
        if retry && !pending_prompt {
            return;
        }
        if !retry {
            let draft = state.draft.get_untracked();
            let images = state.images.get_untracked();
            if draft.trim().is_empty() && images.pending().is_empty() {
                return;
            }
            if !images.pending().is_empty() && !model.input.contains(&Modality::Image) {
                state
                    .status
                    .set("当前模型不支持图片输入 / Model does not support image input".into());
                return;
            }
            let mut content = Vec::new();
            if !draft.trim().is_empty() {
                content.push(Content::Text { text: draft });
            }
            content.extend(images.content());
            if pending_prompt && state.editing.get_untracked().is_none() {
                state.status.set(
                    "请重试上一条消息或新建对话 / Retry the previous message or start a new chat"
                        .into(),
                );
                return;
            }
            let edit_id = state.editing.get_untracked();
            let selected = state.skill_selected.get_untracked();
            let skill = if selected.is_empty() {
                None
            } else {
                match state
                    .skills
                    .with_untracked(|skills| skills.skills.get(&selected).cloned())
                {
                    Some(prompt) => Some(SkillSnapshot {
                        name: selected,
                        prompt,
                    }),
                    None => {
                        state
                            .status
                            .set("所选 skill 无效 / Selected skill is invalid".into());
                        return;
                    }
                }
            };
            let created = state
                .conversation
                .try_update(|c| {
                    if let Some(id) = edit_id {
                        let policy = MemoryPolicy {
                            read: state.memory_prompt_read.get_untracked(),
                            write: state.memory_prompt_write.get_untracked(),
                        };
                        c.edit_prompt_with_skill(id, content.clone(), policy, skill)
                    } else {
                        let policy = MemoryPolicy {
                            read: state.memory_prompt_read.get_untracked(),
                            write: state.memory_prompt_write.get_untracked(),
                        };
                        c.append_with_skill(current, Role::User, content, policy, skill)
                    }
                })
                .and_then(Result::ok);
            let Some(id) = created else {
                state
                    .status
                    .set("无法创建消息 / Could not create message".into());
                return;
            };
            state.memory_prompt_read.set(false);
            state.memory_prompt_write.set(false);
            state.conversation.with_untracked(|tree| {
                state.cursor.update(|cursor| {
                    let _ = cursor.focus(tree, id);
                })
            });
            state.conversation.with_untracked(|tree| {
                state.images.update(|images| {
                    if edit_id.is_some() {
                        images.finish_edit(tree);
                    } else {
                        images.finish_new(tree);
                    }
                })
            });
            if edit_id.is_some() {
                state.editing.set(None);
                state.draft.set(state.saved_draft.get_untracked());
                state.saved_draft.set(String::new());
            } else {
                state.draft.set(String::new());
            }
        }
        let Some(leaf) = state.cursor.with_untracked(|cursor| cursor.leaf()) else {
            return;
        };
        let conversation = state.conversation.get_untracked();
        let write_access = conversation
            .get(leaf)
            .filter(|m| m.role == Role::User)
            .map(|message| chat_core::memory::MemoryAccess {
                storage: state.storage.get_untracked(),
                conversation: chat_core::MemoryPermissions {
                    read: state.memory_conversation_read.get_untracked(),
                    write: state.memory_conversation_write.get_untracked(),
                },
                prompt: chat_core::MemoryPermissions {
                    read: message.memory.read,
                    write: message.memory.write,
                },
            });
        let should_write = state.memory.with_untracked(|memory| {
            write_access.is_some_and(|access| {
                chat_core::MemoryPermissions::effective(
                    memory.enabled(),
                    access.conversation,
                    access.prompt,
                )
                .write
            })
        });
        if model.protocol == "gemini_interactions" && should_write {
            state.status.set("Gemini 暂不支持模型写入记忆；请关闭写入授权 / Gemini memory writes are not yet supported; disable write permission".into());
            return;
        }
        if should_write && state.storage.get_untracked() == Storage::Temporary {
            state.status.set("临时对话不能写入记忆；请关闭写入授权或编辑消息 / Temporary chats cannot write memory; disable write permission or edit the message".into());
            return;
        }
        let memory_before = should_write.then(|| state.memory.get_untracked());
        let memory = match state.memory.with_untracked(|memory| {
            crate::memory_web::request_context(
                memory,
                &conversation,
                leaf,
                state.storage.get_untracked(),
                state.memory_conversation_read.get_untracked(),
            )
        }) {
            Ok(memory) => memory,
            Err(_) => {
                state.status.set(
                    "无法读取记忆，未发送 / Could not retrieve memory; request not sent".into(),
                );
                return;
            }
        };
        if model.protocol == "gemini_interactions" && memory.is_some() {
            state.status.set("Gemini 暂不支持读取记忆；请关闭读取授权 / Gemini memory reads are not yet supported; disable read permission".into());
            return;
        }
        let gemini_history = if model.protocol == "gemini_interactions" {
            let branch = match conversation.branch(leaf) {
                Ok(branch) => branch,
                Err(_) => { state.status.set("无法读取对话分支 / Could not read conversation branch".into()); return; }
            };
            let history = branch.iter().filter(|message| message.role == Role::Assistant).map(|message| {
                conversation.gemini_steps(message.id).filter(|entry| entry.model_id == model.model_id).map(|entry| entry.steps.clone())
            }).collect::<Option<Vec<_>>>();
            let Some(history) = history else {
                state.status.set("Gemini 的原始历史不可用或模型不匹配；请新建对话 / Gemini history is unavailable or model changed; start a new chat".into());
                return;
            };
            history
        } else { Vec::new() };
        let skill = conversation
            .get(leaf)
            .and_then(|message| message.skill.as_ref())
            .map(|skill| skill.prompt.as_str());
        let instructions = match chat_core::skills::compose_instructions(
            state.answer_language.get_untracked(),
            skill,
        ) {
            Ok(value) => value,
            Err(_) => {
                state
                    .status
                    .set("所选 skill 无效 / Selected skill is invalid".into());
                return;
            }
        };
        let images = state.images.get_untracked();
        let conversation_id = conversation.id;
        let request_id = Uuid::new_v4();
        state.preview.set(Some(StreamPreview {
            request: request_id,
            conversation: conversation_id,
            leaf,
            text: String::new(),
            refusal: String::new(),
            truncated: false,
        }));
        state.pending.set(true);
        state.status.set(if should_write { "正在生成；允许模型更改记忆，可能进行多次付费请求 / Generating; memory writes are enabled and multiple billable requests may occur" } else { "正在生成… / Generating…" }.into());
        let (future, handle) = futures_util::future::abortable(async move {
            if budget_begin(
                &request_id.to_string(),
                "text",
                approval.policy.limit as f64,
                approval.policy.text as f64,
            )
            .await
            .is_err()
            {
                if state
                    .preview
                    .with_untracked(|p| p.as_ref().is_some_and(|p| p.request == request_id))
                {
                    state.preview.set(None);
                    state.generation_abort.set_value(None);
                    state.pending.set(false);
                    state
                        .status
                        .set("预算预留失败，未发送 / Budget reservation failed; not sent".into());
                    refresh_budget(state);
                }
                return;
            }
            if !state
                .preview
                .with_untracked(|p| p.as_ref().is_some_and(|p| p.request == request_id))
            {
                let _ = budget_end(&request_id.to_string(), true).await;
                return;
            }
            let result = if model.protocol == "gemini_interactions" {
                chat_providers::browser::generate_gemini(&model, &conversation, leaf, &images, key, instructions.as_deref(), 4096, None, &gemini_history)
                    .await.map(|result| (result.response, None, Some(result.steps)))
            } else if model.protocol == "agnes_chat_completions" {
                chat_providers::browser::generate_agnes(&model, &conversation, leaf, key, instructions.as_deref(), 4096, memory.as_ref())
                    .await.map(|response| (response, None, None))
            } else if let (Some(before), Some(access)) = (&memory_before, write_access) {
                chat_providers::browser::generate_with_memory_writes(
                    &model,
                    &conversation,
                    leaf,
                    &images,
                    key,
                    chat_providers::GenerationOptions {
                        instructions: instructions.as_deref(),
                        max_output_tokens: 4096,
                    },
                    memory.as_ref(),
                    before,
                    access,
                )
                .await
                .map(|(response, staged)| (response, Some(staged), None))
            } else {
                chat_providers::browser::generate_stream(
                    &model,
                    &conversation,
                    leaf,
                    &images,
                    key,
                    instructions.as_deref(),
                    4096,
                    memory.as_ref(),
                    move |kind, fragment| {
                        if state.conversation.with_untracked(|tree| tree.id) != conversation_id
                            || state.cursor.with_untracked(|cursor| cursor.leaf()) != Some(leaf)
                        {
                            return;
                        }
                        state.preview.update(|preview| {
                            if let Some(preview) = preview.as_mut().filter(|preview| {
                                preview.request == request_id
                                    && preview.conversation == conversation_id
                                    && preview.leaf == leaf
                            }) {
                                if preview
                                    .text
                                    .len()
                                    .saturating_add(preview.refusal.len())
                                    .saturating_add(fragment.len())
                                    <= 256 * 1024
                                {
                                    match kind {
                                        chat_providers::DeltaKind::Text => {
                                            preview.text.push_str(fragment)
                                        }
                                        chat_providers::DeltaKind::Refusal => {
                                            preview.refusal.push_str(fragment)
                                        }
                                    }
                                } else {
                                    preview.truncated = true;
                                }
                            }
                        });
                    },
                )
                .await
                .map(|response| (response, None, None))
            };
            let _ = budget_end(&request_id.to_string(), false).await;
            refresh_budget(state);
            if !state.preview.with_untracked(|preview| {
                preview.as_ref().is_some_and(|preview| {
                    preview.request == request_id
                        && preview.conversation == conversation_id
                        && preview.leaf == leaf
                })
            }) {
                return;
            }
            state.preview.set(None);
            state.generation_abort.set_value(None);
            state.pending.set(false);
            if state.conversation.with_untracked(|tree| tree.id) != conversation_id
                || state.cursor.with_untracked(|cursor| cursor.leaf()) != Some(leaf)
            {
                state.status.set(
                    "对话已改变，回复未保存 / Conversation changed; response discarded".into(),
                );
                return;
            }
            match result {
                Ok((response, staged, gemini_steps)) => {
                    if let (Some(before), Some(candidate), Some(access)) =
                        (&memory_before, &staged, write_access)
                    {
                        let still_allowed = state.storage.get_untracked() != Storage::Temporary
                            && state.memory_conversation_write.get_untracked()
                            && state.memory.with_untracked(|current| {
                                current.enabled()
                                    && current.owner() == before.owner()
                                    && current.revision() == before.revision()
                            })
                            && candidate.owner() == before.owner()
                            && conversation.get(leaf).is_some_and(|m| m.memory.write)
                            && access.prompt.write;
                        if !still_allowed {
                            state.status.set("记忆权限或状态已变化；结果未提交 / Memory state or permissions changed; result discarded".into());
                            return;
                        }
                    }
                    let completed = !response.incomplete;
                    let mut text = response.text;
                    if let Some(refusal) = response.refusal {
                        if !text.is_empty() {
                            text.push_str("\n\n");
                        }
                        text.push_str(&refusal);
                    }
                    if response.incomplete {
                        text.push_str("\n\n[回复被截断 / Response incomplete]");
                    }
                    if text.is_empty() {
                        state.status.set("空回复 / Empty response".into());
                        return;
                    }
                    let policy = MemoryPolicy {
                        read: false,
                        write: false,
                    };
                    let result = state
                        .conversation
                        .try_update(|c| {
                            let mut next = c.clone();
                            let id = next.append(
                                Some(leaf),
                                Role::Assistant,
                                vec![Content::Text { text }],
                                policy,
                            )?;
                            if completed && let Some(steps) = gemini_steps {
                                next.set_gemini_steps(id, chat_core::conversation::GeminiSteps {
                                    model_id: model.model_id.clone(), steps,
                                })?;
                            }
                            *c = next;
                            Ok::<_, String>(id)
                        })
                        .and_then(Result::ok);
                    if let Some(id) = result {
                        let changed = staged
                            .as_ref()
                            .zip(memory_before.as_ref())
                            .is_some_and(|(after, before)| after.revision() != before.revision());
                        let indexed = if let (Some(staged), Some(access)) = (staged, write_access) {
                            state.memory.set(staged);
                            if completed {
                                let mut result = Ok(0);
                                state.conversation.with_untracked(|tree| {
                                    state.memory.update(|memory| {
                                        result = memory.index_transcript_turn(tree, id, access);
                                    })
                                });
                                result
                            } else {
                                Ok(0)
                            }
                        } else {
                            Ok(0)
                        };
                        state.conversation.with_untracked(|tree| {
                            state.cursor.update(|cursor| {
                                let _ = cursor.focus(tree, id);
                            })
                        });
                        state.status.set(if indexed.is_err() { "回复已保存，但对话索引失败；请检查记忆容量 / Reply saved, but transcript indexing failed; check memory capacity" } else if changed || indexed.is_ok_and(|count| count > 0) { "模型已更新 L2；请检查并手动保存 / Model updated L2; review and save it manually" } else { "" }.into());
                    } else {
                        state
                            .status
                            .set("无法保存回复 / Could not save response".into());
                    }
                }
                Err(error) => state
                    .status
                    .set(format!("请求失败 / Request failed: {error}")),
            }
        });
        state.generation_abort.set_value(Some(handle));
        spawn_local(async move {
            let _ = future.await;
        });
    }

    fn stop_generation(state: State) {
        let Some(request) = state
            .preview
            .with_untracked(|preview| preview.as_ref().map(|preview| preview.request))
        else {
            return;
        };
        state.preview.set(None);
        state.generation_abort.update_value(|handle| {
            if let Some(handle) = handle.take() {
                handle.abort();
            }
        });
        state.pending.set(false);
        spawn_local(async move {
            let _ = budget_end(&request.to_string(), true).await;
            refresh_budget(state);
        });
        state.status.set("已停止等待；供应商可能仍处理请求并收费 / Stopped waiting; provider may still process and charge".into());
    }

    fn dream_signature(state: State, policy: BudgetPolicy) -> [u8; 32] {
        let key = zeroize::Zeroizing::new(state.memory_summary_key.get_untracked());
        digest_fields(&[
            &state.memory.with_untracked(|m| m.owner().to_string()),
            &state.memory_summary_model.get_untracked(),
            &key,
            &state.catalog_revision.get_untracked().to_string(),
            &policy.limit.to_string(),
            &policy.summary.to_string(),
        ])
    }
    fn refresh_dream_snapshots(state: State) {
        spawn_local(async move {
            match dream_list()
                .await
                .ok()
                .and_then(|v| serde_json::from_str::<Vec<String>>(&v).ok())
            {
                Some(items)
                    if items.len() <= 100 && items.iter().all(|id| Uuid::parse_str(id).is_ok()) =>
                {
                    state.dream_owners.set(items);
                }
                _ => state.dream_info.set(
                    "无法读取自动总结快照列表 / Cannot list automatic summary snapshots".into(),
                ),
            }
        });
    }
    fn enable_dream(state: State) {
        if state.dream_busy.get_untracked() || state.pending.get_untracked() {
            return;
        }
        if state.storage.get_untracked() != Storage::Local
            || !state.memory.with_untracked(|m| m.enabled())
        {
            state
                .dream_info
                .set("请先启用记忆并选择本地模式 / Enable memory and select local mode".into());
            return;
        }
        let interval = state
            .dream_interval
            .get_untracked()
            .parse::<u64>()
            .ok()
            .filter(|v| (60..=31_536_000).contains(v));
        let password = zeroize::Zeroizing::new(state.memory_archive_passphrase.get_untracked());
        let policy = state.budget_policy.get_untracked();
        let supported = state.catalog.with_value(|catalog| {
            catalog
                .models
                .get(&state.memory_summary_model.get_untracked())
                .is_some_and(|model| chat_providers::supports(model, Capability::Chat))
        });
        let (Some(interval), Some(policy)) = (interval, policy) else {
            state.dream_info.set("请输入 60–31536000 秒间隔并配置预算 / Enter an interval of 60–31536000 seconds and configure budget".into());
            return;
        };
        if password.chars().count() < 15
            || password.len() > 1024
            || password.as_str() != state.memory_archive_confirm.get_untracked()
            || state.memory_summary_key.get_untracked().trim().is_empty()
            || !supported
        {
            state.dream_info.set("请填写总结模型、密钥及一致的记忆口令（至少 15 字符） / Enter a summary model, key, and matching memory passphrase (15+ characters)".into());
            return;
        }
        let owner = state.memory.with_untracked(|m| m.owner());
        let signature = dream_signature(state, policy);
        state.dream_busy.set(true);
        spawn_local(async move {
            let configured = dream_configure(&owner.to_string(), interval as f64).await;
            state.dream_busy.set(false);
            if configured.is_err() {
                state.dream_info.set(
                    "无法启用：请核查是否有未决任务 / Cannot enable; check for an unresolved run"
                        .into(),
                );
                return;
            }
            if state.storage.get_untracked() != Storage::Local
                || !state.memory.with_untracked(|m| m.enabled())
                || state.budget_policy.get_untracked() != Some(policy)
                || dream_signature(state, policy) != signature
            {
                state
                    .dream_info
                    .set("设置已改变，请重新启用 / Settings changed; enable again".into());
                return;
            }
            state.memory_archive_passphrase.set(String::new());
            state.memory_archive_confirm.set(String::new());
            state.dream_auth.set(Some(DreamAuthorization {
                owner,
                signature,
                policy,
                password,
            }));
            state.dream_info.set("定期总结已启用；口令和密钥仅保留在当前页面 / Periodic summary enabled; passphrase and key remain in this page".into());
        });
    }
    fn dream_tick(state: State) {
        let Some(auth) = state.dream_auth.get_untracked() else {
            return;
        };
        if state.dream_busy.get_untracked()
            || state.pending.get_untracked()
            || state.image_job.get_untracked().is_some()
            || state.budget_busy.get_untracked()
        {
            return;
        }
        if state.storage.get_untracked() != Storage::Local
            || !state.memory.with_untracked(|m| m.enabled())
            || state.budget_policy.get_untracked() != Some(auth.policy)
            || dream_signature(state, auth.policy) != auth.signature
        {
            state.dream_auth.set(None);
            state.dream_info.set(
                "模式、模型或预算已改变，请重新启用 / Mode, model or budget changed; enable again"
                    .into(),
            );
            return;
        }
        let before = state.memory.get_untracked();
        let Ok(job) = before.begin_summary() else {
            return;
        };
        let Ok((tree, leaf)) = crate::memory_web::summary_conversation(&job) else {
            return;
        };
        let Some(model) = state
            .catalog
            .with_value(|catalog| {
                catalog
                    .models
                    .get(&state.memory_summary_model.get_untracked())
                    .cloned()
            })
            .filter(|m| chat_providers::supports(m, Capability::Chat))
        else {
            return;
        };
        let key = state.memory_summary_key.get_untracked();
        let owner = auth.owner.to_string();
        state.dream_busy.set(true);
        spawn_local(async move {
            let run = match dream_claim(&owner).await {
                Ok(id) if !id.is_empty() => id,
                Ok(_) => {
                    state.dream_busy.set(false);
                    return;
                }
                Err(_) => {
                    state.dream_busy.set(false);
                    state.dream_info.set(
                        "无法访问定期总结计划 / Cannot access periodic summary schedule".into(),
                    );
                    return;
                }
            };
            let valid = state
                .dream_auth
                .get_untracked()
                .is_some_and(|v| v.signature == auth.signature)
                && state.storage.get_untracked() == Storage::Local
                && state.memory.with_untracked(|m| {
                    m.owner() == auth.owner && m.revision() == before.revision() && m.enabled()
                })
                && !state.pending.get_untracked()
                && !state.image_job.get_untracked().is_some();
            if !valid {
                let _ = dream_not_sent(&owner, &run).await;
                let _ = dream_release(&owner).await;
                state.dream_busy.set(false);
                return;
            }
            state.pending.set(true);
            state
                .dream_info
                .set("正在定期总结记忆 / Running periodic memory summary".into());
            if budget_begin(
                &run,
                "summary",
                auth.policy.limit as f64,
                auth.policy.summary as f64,
            )
            .await
            .is_err()
            {
                let _ = dream_not_sent(&owner, &run).await;
                let _ = dream_release(&owner).await;
                state.pending.set(false);
                state.dream_busy.set(false);
                refresh_budget(state);
                state
                    .dream_info
                    .set("预算预留失败，未发送 / Budget reservation failed; not sent".into());
                return;
            }
            let response = chat_providers::browser::generate(
                &model,
                &tree,
                leaf,
                &Images::default(),
                key,
                None,
                2048,
            )
            .await;
            let _ = budget_end(&run, false).await;
            refresh_budget(state);
            let mut candidate = before.clone();
            let committed = match response {
                Ok(response)
                    if !response.incomplete
                        && response.refusal.is_none()
                        && !response.text.trim().is_empty() =>
                {
                    candidate.commit_summary(job, response.text).is_ok()
                }
                _ => false,
            };
            if !committed {
                let _ = dream_release(&owner).await;
                state.pending.set(false);
                state.dream_busy.set(false);
                state.dream_auth.set(None);
                state.dream_info.set(format!("总结失败或结果未知，核对后恢复：{run} / Summary failed or outcome unknown; reconcile"));
                return;
            }
            if !state
                .dream_auth
                .get_untracked()
                .is_some_and(|v| v.signature == auth.signature)
                || state.storage.get_untracked() != Storage::Local
                || !state.memory.with_untracked(|m| {
                    m.owner() == auth.owner && m.revision() == before.revision() && m.enabled()
                })
            {
                let _ = dream_release(&owner).await;
                state.pending.set(false);
                state.dream_busy.set(false);
                state.dream_auth.set(None);
                state.dream_info.set(format!("记忆或设置已变，结果未提交：{run} / Memory or settings changed; result discarded"));
                return;
            }
            let json = match candidate.to_json() {
                Ok(v) => zeroize::Zeroizing::new(v),
                Err(_) => {
                    let _ = dream_release(&owner).await;
                    state.pending.set(false);
                    state.dream_busy.set(false);
                    state.dream_auth.set(None);
                    return;
                }
            };
            let mut data = zeroize::Zeroizing::new(Vec::with_capacity(16 + json.len()));
            data.extend_from_slice(auth.owner.as_bytes());
            data.extend_from_slice(json.as_bytes());
            let encrypted = run_archive_worker(
                "encrypt-memory",
                js_sys::Uint8Array::from(data.as_slice()),
                &auth.password,
                "",
            )
            .await;
            let saved = if let Ok(value) = encrypted {
                let bytes = js_sys::Uint8Array::new(&value);
                let mut prefix = [0u8; 16];
                if bytes.length() >= 16 {
                    bytes.subarray(0, 16).copy_to(&mut prefix);
                    if let Ok(snapshot) = Uuid::from_slice(&prefix) {
                        dream_complete(
                            &owner,
                            &run,
                            &snapshot.to_string(),
                            bytes.subarray(16, bytes.length()),
                        )
                        .await
                        .is_ok()
                    } else {
                        false
                    }
                } else {
                    false
                }
            } else {
                false
            };
            let still_valid = state
                .dream_auth
                .get_untracked()
                .is_some_and(|v| v.signature == auth.signature)
                && state.storage.get_untracked() == Storage::Local
                && state.memory.with_untracked(|m| {
                    m.owner() == auth.owner && m.revision() == before.revision() && m.enabled()
                });
            let _ = dream_release(&owner).await;
            state.pending.set(false);
            state.dream_busy.set(false);
            if saved && still_valid {
                state.memory.set(candidate);
                refresh_dream_snapshots(state);
                state
                    .dream_info
                    .set("L1 已更新并加密保存 / L1 updated and encrypted locally".into());
            } else {
                state.dream_auth.set(None);
                state.dream_info.set(format!(
                    "结果未应用或保存失败：{run} / Result not applied or saving failed"
                ));
            }
        });
    }
    fn summarize_memory(state: State) {
        if state.pending.get_untracked() || state.image_job.get_untracked().is_some() {
            return;
        }
        let approval = state.budget_summary_approval.get_untracked();
        state.budget_summary_approval.set(None);
        let Some(approval) = approval.filter(|approved| {
            !state.budget_busy.get_untracked()
                && state.budget_policy.get_untracked() == Some(approved.policy)
                && summary_budget_signature(state) == approved.signature
        }) else {
            state.status.set(
                "请先核实总结模型和费用上界 / Approve the summary model and cost bound first"
                    .into(),
            );
            return;
        };
        if state.storage.get_untracked() == Storage::Temporary {
            state
                .status
                .set("临时对话不能更新记忆摘要 / Temporary chats cannot update memory".into());
            return;
        }
        let job = match state.memory.with_untracked(|memory| memory.begin_summary()) {
            Ok(job) => job,
            Err(_) => {
                state
                    .status
                    .set("请先启用记忆 / Enable memory first".into());
                return;
            }
        };
        let (tree, leaf) = match crate::memory_web::summary_conversation(&job) {
            Ok(value) => value,
            Err(error) => {
                state
                    .status
                    .set(format!("无法准备摘要 / Cannot prepare summary: {error}"));
                return;
            }
        };
        let selected = state.memory_summary_model.get_untracked();
        let model = state.catalog.with_value(|catalog| {
            catalog
                .models
                .get(&selected)
                .filter(|m| chat_providers::supports(m, Capability::Chat))
                .cloned()
        });
        let Some(model) = model else {
            state
                .status
                .set("请选择总结模型 / Select a summary model".into());
            return;
        };
        let key = state.memory_summary_key.get_untracked();
        if key.trim().is_empty() {
            state
                .status
                .set("请输入总结模型密钥 / Enter the summary model key".into());
            return;
        }
        let request_id = Uuid::new_v4();
        let conversation_id = state.conversation.with_untracked(|c| c.id);
        state.memory_summary_id.set(Some(request_id));
        state.pending.set(true);
        state.status.set("正在向供应商发送全部记忆；可能产生费用 / Sending all memory to the provider; charges may apply".into());
        let (future, handle) = futures_util::future::abortable(async move {
            if budget_begin(
                &request_id.to_string(),
                "summary",
                approval.policy.limit as f64,
                approval.policy.summary as f64,
            )
            .await
            .is_err()
            {
                if state.memory_summary_id.get_untracked() == Some(request_id) {
                    state.memory_summary_id.set(None);
                    state.memory_summary_abort.set_value(None);
                    state.pending.set(false);
                    state
                        .status
                        .set("预算预留失败，未发送 / Budget reservation failed; not sent".into());
                    refresh_budget(state);
                }
                return;
            }
            if state.memory_summary_id.get_untracked() != Some(request_id) {
                let _ = budget_end(&request_id.to_string(), true).await;
                return;
            }
            let response = chat_providers::browser::generate(
                &model,
                &tree,
                leaf,
                &Images::default(),
                key,
                None,
                2048,
            )
            .await;
            let _ = budget_end(&request_id.to_string(), false).await;
            refresh_budget(state);
            if state.memory_summary_id.get_untracked() != Some(request_id) {
                return;
            }
            state.memory_summary_id.set(None);
            state.memory_summary_abort.set_value(None);
            state.pending.set(false);
            if state.storage.get_untracked() == Storage::Temporary
                || state.conversation.with_untracked(|c| c.id) != conversation_id
            {
                state
                    .status
                    .set("对话已改变，摘要未保存 / Conversation changed; summary discarded".into());
                return;
            }
            match response {
                Ok(response) if !response.incomplete && response.refusal.is_none() && !response.text.trim().is_empty() => {
                    let mut committed = false;
                    state.memory.update(|memory| committed = memory.commit_summary(job, response.text).is_ok());
                    state.status.set(if committed { "L1 摘要已更新 / L1 summary updated" } else { "记忆已变更或摘要无效，未保存 / Memory changed or summary invalid; not saved" }.into());
                }
                _ => state.status.set("总结失败、被拒绝或不完整；请求可能产生费用 / Summary failed, refused, or incomplete; charges may apply".into()),
            }
        });
        state.memory_summary_abort.set_value(Some(handle));
        spawn_local(async move {
            let _ = future.await;
        });
    }

    fn cancel_memory_summary(state: State) {
        let Some(request) = state.memory_summary_id.get_untracked() else {
            return;
        };
        state.memory_summary_id.set(None);
        state.memory_summary_abort.update_value(|handle| {
            if let Some(handle) = handle.take() {
                handle.abort();
            }
        });
        state.pending.set(false);
        spawn_local(async move {
            let _ = budget_end(&request.to_string(), true).await;
            refresh_budget(state);
        });
        state.status.set("已停止等待；供应商可能继续处理并收费 / Stopped waiting; the provider may continue and charge".into());
    }

    fn clear_bundle_url(state: State) {
        if let Some(url) = state.bundle_url.get_untracked() {
            let _ = web_sys::Url::revoke_object_url(&url);
        }
        state.bundle_url.set(None);
        state.bundle_name.set(String::new());
    }

    fn clear_memory_archive_url(state: State) {
        if let Some(url) = state.memory_archive_url.get_untracked() {
            let _ = web_sys::Url::revoke_object_url(&url);
        }
        state.memory_archive_url.set(None);
        state.memory_archive_name.set(String::new());
    }

    fn export_memory_archive(state: State, save_local: bool) {
        if state.pending.get_untracked() || state.image_job.get_untracked().is_some() {
            return;
        }
        if state.storage.get_untracked() == Storage::Temporary {
            state
                .status
                .set("临时对话不能导出记忆 / Temporary chats cannot export memory".into());
            return;
        }
        if save_local && state.storage.get_untracked() != Storage::Local {
            state
                .status
                .set("本地记忆保存需要本地模式 / Local memory saving requires local mode".into());
            return;
        }
        let password = zeroize::Zeroizing::new(state.memory_archive_passphrase.get_untracked());
        if password.as_str() != state.memory_archive_confirm.get_untracked()
            || password.chars().count() < 15
            || password.len() > 1024
        {
            state
                .status
                .set("口令不一致或长度不足 / Passphrases differ or are too short".into());
            return;
        }
        let data = state.memory.with_untracked(|memory| {
            let json = zeroize::Zeroizing::new(memory.to_json().map_err(|_| ())?);
            let mut data = zeroize::Zeroizing::new(Vec::with_capacity(16 + json.len()));
            data.extend_from_slice(memory.owner().as_bytes());
            data.extend_from_slice(json.as_bytes());
            Ok::<_, ()>(data)
        });
        let Ok(data) = data else {
            state
                .status
                .set("无法准备记忆 / Cannot prepare memory".into());
            return;
        };
        state.memory_archive_passphrase.set(String::new());
        state.memory_archive_confirm.set(String::new());
        clear_memory_archive_url(state);
        let job = Uuid::new_v4();
        state.image_job.set(Some(job));
        state.status.set("正在加密记忆 / Encrypting memory".into());
        spawn_local(async move {
            let result = run_archive_worker(
                "encrypt-memory",
                js_sys::Uint8Array::from(data.as_slice()),
                &password,
                "",
            )
            .await;
            if state.image_job.get_untracked() != Some(job) {
                return;
            }
            let Ok(value) = result else {
                state.image_job.set(None);
                state
                    .status
                    .set("记忆加密失败 / Memory encryption failed".into());
                return;
            };
            let bytes = js_sys::Uint8Array::new(&value).to_vec();
            if bytes.len() < 16
                || bytes.len() > 16 + chat_local::archive::MAX_ENCRYPTED_SNAPSHOT_BYTES
            {
                state.image_job.set(None);
                state
                    .status
                    .set("记忆加密失败 / Memory encryption failed".into());
                return;
            }
            let Ok(id) = Uuid::from_slice(&bytes[..16]) else {
                state.image_job.set(None);
                state
                    .status
                    .set("记忆加密失败 / Memory encryption failed".into());
                return;
            };
            let parts = js_sys::Array::new();
            parts.push(&js_sys::Uint8Array::from(&bytes[16..]));
            let blob = web_sys::Blob::new_with_u8_array_sequence(&parts).ok();
            let url = blob.and_then(|blob| web_sys::Url::create_object_url_with_blob(&blob).ok());
            if let Some(url) = url {
                let name = format!("{id}.memory");
                state.memory_archive_name.set(name.clone());
                state.memory_archive_url.set(Some(url.clone()));
                if save_local {
                    if state.storage.get_untracked() != Storage::Local {
                        state.image_job.set(None);
                        return;
                    }
                    let saved = memory_save(&name, &url).await.is_ok();
                    if state.image_job.get_untracked() != Some(job) {
                        return;
                    }
                    state.image_job.set(None);
                    state.status.set(if saved { "加密记忆已保存到本地 / Encrypted memory saved locally" } else { "本地记忆保存失败，请下载备份 / Local memory save failed; download a backup" }.into());
                    if saved {
                        refresh_local_memories(state);
                    }
                } else {
                    state.image_job.set(None);
                    state
                        .status
                        .set("加密记忆已准备，请下载 / Encrypted memory ready for download".into());
                }
            } else {
                state.image_job.set(None);
                state
                    .status
                    .set("无法创建下载文件 / Could not create download".into());
            }
        });
    }

    fn import_memory_archive(state: State, event: web_sys::Event) {
        let Some(input) = event
            .target()
            .and_then(|target| target.dyn_into::<web_sys::HtmlInputElement>().ok())
        else {
            return;
        };
        let file = input.files().and_then(|files| files.get(0));
        input.set_value("");
        if state.pending.get_untracked() || state.image_job.get_untracked().is_some() {
            return;
        }
        if state.storage.get_untracked() == Storage::Temporary {
            state
                .status
                .set("临时对话不能导入记忆 / Temporary chats cannot import memory".into());
            return;
        }
        let Some(file) = file else {
            return;
        };
        import_memory_file(state, file);
    }
    fn import_memory_file(state: State, file: web_sys::File) {
        if state.pending.get_untracked()
            || state.image_job.get_untracked().is_some()
            || state.storage.get_untracked() == Storage::Temporary
        {
            return;
        }
        let name = file.name();
        let Some(id) = name
            .strip_suffix(".memory")
            .and_then(|name| Uuid::parse_str(name).ok())
        else {
            state
                .status
                .set("文件名须为 UUID.memory / Filename must be UUID.memory".into());
            return;
        };
        if file.size() <= 0.0
            || file.size() > chat_local::archive::MAX_ENCRYPTED_SNAPSHOT_BYTES as f64
        {
            state
                .status
                .set("文件过大或为空 / File is empty or too large".into());
            return;
        }
        let password = zeroize::Zeroizing::new(state.memory_archive_passphrase.get_untracked());
        if password.is_empty() || password.len() > 1024 {
            state
                .status
                .set("请输入记忆快照口令 / Enter the memory snapshot passphrase".into());
            return;
        }
        state.memory_archive_passphrase.set(String::new());
        state.memory_archive_confirm.set(String::new());
        state.memory_import.set(None);
        let (owner, revision) = state
            .memory
            .with_untracked(|memory| (memory.owner(), memory.revision()));
        let job = Uuid::new_v4();
        state.image_job.set(Some(job));
        state.status.set("正在解密记忆 / Decrypting memory".into());
        spawn_local(async move {
            let read = JsFuture::from(file.array_buffer()).await;
            if state.image_job.get_untracked() != Some(job) {
                return;
            }
            let result = match read {
                Ok(buffer) => {
                    let bytes = js_sys::Uint8Array::new(&buffer);
                    if bytes.length() as usize > chat_local::archive::MAX_ENCRYPTED_SNAPSHOT_BYTES {
                        Err(wasm_bindgen::JsValue::NULL)
                    } else {
                        run_archive_worker("decrypt-memory", bytes, &password, &id.to_string())
                            .await
                    }
                }
                Err(error) => Err(error),
            };
            if state.image_job.get_untracked() != Some(job) {
                return;
            }
            state.image_job.set(None);
            let decoded = result.ok().and_then(|value| {
                let bytes = js_sys::Uint8Array::new(&value);
                let data = zeroize::Zeroizing::new(bytes.to_vec());
                bytes.fill(0, 0, bytes.length());
                if data.len() < 16 {
                    return None;
                }
                let imported_owner = Uuid::from_slice(&data[..16]).ok()?;
                let json = std::str::from_utf8(&data[16..]).ok()?;
                chat_core::memory::MemoryStore::from_json(imported_owner, json).ok()
            });
            let Some(mut memory) = decoded else {
                state
                    .status
                    .set("记忆解密失败 / Memory decryption failed".into());
                return;
            };
            if memory.set_enabled(false).is_err() {
                state
                    .status
                    .set("记忆快照无效 / Invalid memory snapshot".into());
                return;
            }
            if state.memory.with_untracked(|current| {
                current.owner() != owner || current.revision() != revision
            }) || state.storage.get_untracked() == Storage::Temporary
            {
                state.status.set("记忆或模式已改变，导入已丢弃 / Memory or storage mode changed; import discarded".into());
                return;
            }
            state.memory_import.set(Some((memory, owner, revision)));
            state
                .status
                .set("记忆已解密，请确认替换 / Memory decrypted; confirm replacement".into());
        });
    }

    fn refresh_local_memories(state: State) {
        spawn_local(async move {
            match memory_list()
                .await
                .ok()
                .and_then(|v| serde_json::from_str::<Vec<String>>(&v).ok())
            {
                Some(items)
                    if items.len() <= 100 && items.iter().all(|id| Uuid::parse_str(id).is_ok()) =>
                {
                    state.memory_local_snapshots.set(items);
                    state.memory_local_selected.set(String::new());
                    state.memory_local_delete.set(None);
                }
                _ => state
                    .status
                    .set("无法读取本地记忆列表 / Cannot read local memories".into()),
            }
        });
    }
    fn restore_local_memory(state: State) {
        if state.pending.get_untracked()
            || state.image_job.get_untracked().is_some()
            || state.storage.get_untracked() == Storage::Temporary
        {
            return;
        }
        let id = state.memory_local_selected.get_untracked();
        if Uuid::parse_str(&id).is_err()
            || !state
                .memory_local_snapshots
                .with_untracked(|items| items.contains(&id))
        {
            return;
        }
        let (owner, revision) = state
            .memory
            .with_untracked(|memory| (memory.owner(), memory.revision()));
        let source_mode = state.storage.get_untracked();
        let job = Uuid::new_v4();
        state.image_job.set(Some(job));
        spawn_local(async move {
            let result = memory_load(&id).await;
            if state.image_job.get_untracked() != Some(job) {
                return;
            }
            state.image_job.set(None);
            if state
                .memory
                .with_untracked(|memory| (memory.owner(), memory.revision()))
                != (owner, revision)
                || state.storage.get_untracked() != source_mode
            {
                state.status.set(
                    "记忆或模式已改变，未恢复 / Memory or storage mode changed; not restored"
                        .into(),
                );
                return;
            }
            match result {
                Ok(file) => import_memory_file(state, file),
                Err(_) => state
                    .status
                    .set("无法读取本地记忆 / Cannot read local memory".into()),
            }
        });
    }
    fn remove_local_memory(state: State) {
        if state.pending.get_untracked() || state.image_job.get_untracked().is_some() {
            return;
        }
        let Some(id) = state.memory_local_delete.get_untracked() else {
            return;
        };
        if state.memory_local_selected.get_untracked() != id
            || !state
                .memory_local_snapshots
                .with_untracked(|items| items.contains(&id))
        {
            state.memory_local_delete.set(None);
            return;
        }
        state.memory_local_delete.set(None);
        let job = Uuid::new_v4();
        state.image_job.set(Some(job));
        spawn_local(async move {
            let result = memory_remove(&id).await;
            if state.image_job.get_untracked() != Some(job) {
                return;
            }
            state.image_job.set(None);
            state.status.set(
                if result.is_ok() {
                    "本地记忆快照已删除 / Local memory snapshot deleted"
                } else {
                    "删除失败或结果未知，请刷新 / Delete failed or outcome unknown; refresh"
                }
                .into(),
            );
            refresh_local_memories(state);
        });
    }
    fn confirm_memory_import(state: State) {
        if state.pending.get_untracked()
            || state.image_job.get_untracked().is_some()
            || state.storage.get_untracked() == Storage::Temporary
        {
            return;
        }
        let Some((memory, owner, revision)) = state.memory_import.get_untracked() else {
            return;
        };
        if state
            .memory
            .with_untracked(|current| current.owner() != owner || current.revision() != revision)
        {
            state.memory_import.set(None);
            state
                .status
                .set("记忆已改变，请重新导入 / Memory changed; import again".into());
            return;
        }
        state.memory.set(memory);
        state.dream_auth.set(None);
        let dream_owner = state.memory.with_untracked(|m| m.owner());
        spawn_local(async move {
            if let Some(interval) = dream_inspect(&dream_owner.to_string())
                .await
                .ok()
                .and_then(|v| serde_json::from_str::<serde_json::Value>(&v).ok())
                .and_then(|v| v.get("interval").and_then(|v| v.as_u64()))
                .filter(|v| (60..=31_536_000).contains(v))
                && state.memory.with_untracked(|m| m.owner()) == dream_owner
            {
                state.dream_interval.set(interval.to_string());
            }
        });
        state.memory_summary_key.set(String::new());
        state.memory_import.set(None);
        state.memory_conversation_read.set(false);
        state.memory_conversation_write.set(false);
        state.memory_prompt_read.set(false);
        state.memory_prompt_write.set(false);
        state.memory_selected.set(String::new());
        state.memory_fact.set(String::new());
        state
            .status
            .set("记忆已替换，读取已关闭 / Memory replaced; reads disabled".into());
    }
    fn export_bundle(state: State) {
        if state.pending.get_untracked() || state.image_job.get_untracked().is_some() {
            return;
        }
        clear_bundle_url(state);
        let result = state
            .images
            .with_untracked(|images| {
                state
                    .conversation
                    .with_untracked(|tree| images.bundle(tree))
            })
            .and_then(|bundle| bundle.encode());
        let Ok(data) = result else {
            state
                .status
                .set("无法导出附件 / Cannot export attachments".into());
            return;
        };
        let bytes = js_sys::Uint8Array::from(data.as_slice());
        let parts = js_sys::Array::new();
        parts.push(&bytes);
        let options = web_sys::BlobPropertyBag::new();
        options.set_type("application/octet-stream");
        let url = web_sys::Blob::new_with_u8_array_sequence_and_options(&parts, &options)
            .ok()
            .and_then(|blob| web_sys::Url::create_object_url_with_blob(&blob).ok());
        if let Some(url) = url {
            state.bundle_name.set("chat-bundle.chat".into());
            state.bundle_url.set(Some(url));
            state
                .status
                .set("明文文件已准备，请点击下载 / Plaintext file ready; click download".into());
        } else {
            state
                .status
                .set("无法创建导出文件 / Could not create export file".into());
        }
    }
    fn make_download(state: State, bytes: &[u8], name: String) -> Result<(), ()> {
        let parts = js_sys::Array::new();
        parts.push(&js_sys::Uint8Array::from(bytes));
        let options = web_sys::BlobPropertyBag::new();
        options.set_type("application/octet-stream");
        let blob = web_sys::Blob::new_with_u8_array_sequence_and_options(&parts, &options)
            .map_err(|_| ())?;
        let url = web_sys::Url::create_object_url_with_blob(&blob).map_err(|_| ())?;
        state.bundle_name.set(name);
        state.bundle_url.set(Some(url));
        Ok(())
    }
    fn export_encrypted_bundle(state: State) {
        if state.pending.get_untracked() || state.image_job.get_untracked().is_some() {
            return;
        }
        let password = zeroize::Zeroizing::new(state.archive_passphrase.get_untracked());
        if password.as_str() != state.archive_confirm.get_untracked()
            || password.chars().count() < 15
            || password.len() > 1024
        {
            state
                .status
                .set("口令不一致或长度不足 / Passphrases differ or are too short".into());
            return;
        }
        let result = state
            .images
            .with_untracked(|images| {
                state
                    .conversation
                    .with_untracked(|tree| images.bundle(tree))
            })
            .and_then(|bundle| bundle.encode());
        let Ok(data) = result else {
            state
                .status
                .set("无法准备对话 / Cannot prepare chat".into());
            return;
        };
        state.archive_passphrase.set(String::new());
        state.archive_confirm.set(String::new());
        clear_bundle_url(state);
        let job = Uuid::new_v4();
        state.image_job.set(Some(job));
        state.status.set("正在加密… / Encrypting…".into());
        spawn_local(async move {
            let result = run_archive_worker(
                "encrypt",
                js_sys::Uint8Array::from(data.as_slice()),
                &password,
                "",
            )
            .await;
            if state.image_job.get_untracked() != Some(job) {
                return;
            }
            state.image_job.set(None);
            let Ok(value) = result else {
                state.status.set(
                    "加密失败：请检查口令并重试 / Encryption failed; check the passphrase".into(),
                );
                return;
            };
            let bytes = js_sys::Uint8Array::new(&value).to_vec();
            if bytes.len() < 16
                || bytes.len() > 16 + chat_local::archive::MAX_ENCRYPTED_SNAPSHOT_BYTES
            {
                state.status.set("加密失败 / Encryption failed".into());
                return;
            }
            let Ok(id) = Uuid::from_slice(&bytes[..16]) else {
                state.status.set("加密失败 / Encryption failed".into());
                return;
            };
            if make_download(state, &bytes[16..], format!("{id}.bundle")).is_ok() {
                state.status.set("加密快照已准备；请保留文件名和口令 / Encrypted snapshot ready; keep its filename and passphrase".into());
            } else {
                state
                    .status
                    .set("无法创建文件 / Could not create file".into());
            }
        });
    }
    fn import_encrypted_bundle(state: State, event: web_sys::Event) {
        if state.pending.get_untracked() || state.image_job.get_untracked().is_some() {
            return;
        }
        let Some(input) = event
            .target()
            .and_then(|target| target.dyn_into::<web_sys::HtmlInputElement>().ok())
        else {
            return;
        };
        let file = input.files().and_then(|files| files.get(0));
        input.set_value("");
        let Some(file) = file else {
            return;
        };
        import_encrypted_file(state, file, Storage::Temporary);
    }
    fn import_encrypted_file(state: State, file: web_sys::File, destination: Storage) {
        if state.pending.get_untracked() || state.image_job.get_untracked().is_some() {
            return;
        }
        let name = file.name();
        let Some(id) = name
            .strip_suffix(".bundle")
            .or_else(|| name.strip_suffix(".archive"))
            .and_then(|id| Uuid::parse_str(id).ok())
        else {
            state
                .status
                .set("文件名必须保留快照 ID / Filename must retain the snapshot ID".into());
            return;
        };
        if file.size() <= 0.0
            || file.size() > chat_local::archive::MAX_ENCRYPTED_SNAPSHOT_BYTES as f64
        {
            state.status.set("文件大小无效 / Invalid file size".into());
            return;
        }
        let password = zeroize::Zeroizing::new(state.archive_passphrase.get_untracked());
        if password.is_empty() || password.len() > 1024 {
            state
                .status
                .set("请输入快照口令 / Enter the snapshot passphrase".into());
            return;
        }
        state.archive_passphrase.set(String::new());
        state.archive_confirm.set(String::new());
        let source_tree = state.conversation.get_untracked();
        let source_leaf = state.cursor.with_untracked(|c| c.leaf());
        let source_draft = state.draft.get_untracked();
        let source_images = state.images.with_untracked(|images| images.pending());
        let source_mode = state.storage.get_untracked();
        let source_edit = state.editing.get_untracked();
        let job = Uuid::new_v4();
        state.image_job.set(Some(job));
        state.status.set("正在解密… / Decrypting…".into());
        spawn_local(async move {
            let read = wasm_bindgen_futures::JsFuture::from(file.array_buffer()).await;
            if state.image_job.get_untracked() != Some(job) {
                return;
            }
            let result = match read {
                Ok(data) => {
                    let bytes = js_sys::Uint8Array::new(&data);
                    if bytes.length() as usize > chat_local::archive::MAX_ENCRYPTED_SNAPSHOT_BYTES {
                        Err(wasm_bindgen::JsValue::NULL)
                    } else {
                        run_archive_worker("decrypt", bytes, &password, &id.to_string()).await
                    }
                }
                Err(error) => Err(error),
            };
            if state.image_job.get_untracked() != Some(job) {
                return;
            }
            state.image_job.set(None);
            let decoded = result.ok().and_then(|value| {
                let buffer = js_sys::Uint8Array::new(&value);
                let bytes = zeroize::Zeroizing::new(buffer.to_vec());
                buffer.fill(0, 0, buffer.length());
                chat_local::bundle::Bundle::decode(&bytes)
                    .ok()
                    .and_then(|bundle| Images::from_bundle(bundle).ok())
            });
            let Some((tree, images)) = decoded else {
                state.status.set("解密失败：口令、文件名或文件无效 / Decryption failed: check passphrase, filename and file".into());
                return;
            };
            if state.conversation.get_untracked() != source_tree
                || state.cursor.with_untracked(|c| c.leaf()) != source_leaf
                || state.draft.get_untracked() != source_draft
                || state.images.with_untracked(|images| images.pending()) != source_images
                || state.storage.get_untracked() != source_mode
                || state.editing.get_untracked() != source_edit
            {
                state.status.set(
                    "对话或草稿已改变，未恢复 / Chat or draft changed; snapshot not restored"
                        .into(),
                );
                return;
            }
            let tree = tree.without_memory_permissions();
            clear_bundle_url(state);
            stop_speech(state);
            clear_search(state);
            clear_asr(state);
            clear_ocr(state);
            state.skill_proposal.set(None);
            let mut cursor = ConversationCursor::new(&tree);
            if let Some(first) = tree.children(None).first() {
                let _ = cursor.select_branch(&tree, first.id);
            }
            state.cursor.set(cursor);
            state.memory_conversation_read.set(false);
            state.memory_conversation_write.set(false);
            state.memory_prompt_read.set(false);
            state.memory_prompt_write.set(false);
            state.conversation.set(tree);
            state.storage.set(destination);
            state.images.set(images);
            state.editing.set(None);
            state.saved_draft.set(String::new());
            state.draft.set(String::new());
            state
                .status
                .set("加密快照已导入 / Encrypted snapshot imported".into());
        });
    }

    fn refresh_local_snapshots(state: State) {
        spawn_local(async move {
            match local_list()
                .await
                .ok()
                .and_then(|v| serde_json::from_str::<Vec<String>>(&v).ok())
            {
                Some(items)
                    if items.len() <= 100 && items.iter().all(|id| Uuid::parse_str(id).is_ok()) =>
                {
                    state.local_snapshots.set(items);
                    state.local_selected.set(String::new());
                    state.local_delete.set(None);
                }
                _ => state
                    .status
                    .set("无法读取本地快照列表 / Cannot read local snapshots".into()),
            }
        });
    }
    fn save_local_snapshot(state: State) {
        if state.storage.get_untracked() != Storage::Local
            || state.pending.get_untracked()
            || state.image_job.get_untracked().is_some()
        {
            return;
        }
        let Some(url) = state.bundle_url.get_untracked() else {
            return;
        };
        let name = state.bundle_name.get_untracked();
        if !name.ends_with(".bundle") {
            state
                .status
                .set("请先准备加密快照 / Prepare an encrypted snapshot first".into());
            return;
        }
        let job = Uuid::new_v4();
        state.image_job.set(Some(job));
        spawn_local(async move {
            let result = local_save(&name, &url).await;
            if state.image_job.get_untracked() != Some(job) {
                return;
            }
            state.image_job.set(None);
            state.status.set(if result.is_ok() { "已保存加密本地快照 / Encrypted local snapshot saved" } else { "本地保存失败；快照可能已存在或空间不足 / Local save failed; snapshot may exist or storage may be full" }.into());
            refresh_local_snapshots(state);
        });
    }
    fn restore_local_snapshot(state: State) {
        if state.pending.get_untracked()
            || state.image_job.get_untracked().is_some()
            || state.storage.get_untracked() == Storage::Temporary
        {
            return;
        }
        let id = state.local_selected.get_untracked();
        if Uuid::parse_str(&id).is_err()
            || !state
                .local_snapshots
                .with_untracked(|items| items.contains(&id))
        {
            return;
        }
        let source_tree = state.conversation.get_untracked();
        let source_leaf = state.cursor.with_untracked(|c| c.leaf());
        let source_draft = state.draft.get_untracked();
        let source_images = state.images.with_untracked(|images| images.pending());
        let source_mode = state.storage.get_untracked();
        let source_edit = state.editing.get_untracked();
        let job = Uuid::new_v4();
        state.image_job.set(Some(job));
        spawn_local(async move {
            let result = local_load(&id).await;
            if state.image_job.get_untracked() != Some(job) {
                return;
            }
            state.image_job.set(None);
            if state.conversation.get_untracked() != source_tree
                || state.cursor.with_untracked(|c| c.leaf()) != source_leaf
                || state.draft.get_untracked() != source_draft
                || state.images.with_untracked(|images| images.pending()) != source_images
                || state.storage.get_untracked() != source_mode
                || state.editing.get_untracked() != source_edit
            {
                state.status.set(
                    "对话或草稿已改变，未恢复 / Chat or draft changed; snapshot not restored"
                        .into(),
                );
                return;
            }
            match result {
                Ok(file) => import_encrypted_file(state, file, Storage::Local),
                Err(_) => state
                    .status
                    .set("无法读取本地快照 / Cannot read local snapshot".into()),
            }
        });
    }
    fn remove_local_snapshot(state: State) {
        if state.pending.get_untracked() || state.image_job.get_untracked().is_some() {
            return;
        }
        let Some(id) = state.local_delete.get_untracked() else {
            return;
        };
        if state.local_selected.get_untracked() != id
            || !state
                .local_snapshots
                .with_untracked(|items| items.contains(&id))
        {
            state.local_delete.set(None);
            return;
        }
        state.local_delete.set(None);
        let job = Uuid::new_v4();
        state.image_job.set(Some(job));
        spawn_local(async move {
            let result = local_remove(&id).await;
            if state.image_job.get_untracked() != Some(job) {
                return;
            }
            state.image_job.set(None);
            state.status.set(
                if result.is_ok() {
                    "本地快照已删除 / Local snapshot deleted"
                } else {
                    "删除失败或结果未知，请刷新 / Delete failed or outcome unknown; refresh"
                }
                .into(),
            );
            refresh_local_snapshots(state);
        });
    }
    fn import_bundle(state: State, event: web_sys::Event) {
        if state.pending.get_untracked() || state.image_job.get_untracked().is_some() {
            return;
        }
        let Some(input) = event
            .target()
            .and_then(|target| target.dyn_into::<web_sys::HtmlInputElement>().ok())
        else {
            return;
        };
        let file = input.files().and_then(|files| files.get(0));
        input.set_value("");
        let Some(file) = file else {
            return;
        };
        if file.size() <= 0.0 || file.size() > chat_core::conversation::MAX_IMPORT_BYTES as f64 {
            state
                .status
                .set("文件过大或为空 / File is empty or too large".into());
            return;
        }
        let job = Uuid::new_v4();
        state.image_job.set(Some(job));
        spawn_local(async move {
            let read = wasm_bindgen_futures::JsFuture::from(file.array_buffer()).await;
            if state.image_job.get_untracked() != Some(job) {
                return;
            }
            state.image_job.set(None);
            let Some(data) = read.ok().map(|buffer| js_sys::Uint8Array::new(&buffer)) else {
                state
                    .status
                    .set("无法读取文件 / Could not read file".into());
                return;
            };
            if data.length() as usize > chat_core::conversation::MAX_IMPORT_BYTES {
                state.status.set("文件过大 / File too large".into());
                return;
            }
            let data = zeroize::Zeroizing::new(data.to_vec());
            let result = chat_local::bundle::Bundle::decode(&data).and_then(Images::from_bundle);
            let Ok((tree, images)) = result else {
                state
                    .status
                    .set("导入失败：文件无效 / Invalid bundle".into());
                return;
            };
            let tree = tree.without_memory_permissions();
            clear_bundle_url(state);
            stop_speech(state);
            clear_search(state);
            clear_asr(state);
            clear_ocr(state);
            state.skill_proposal.set(None);
            let mut cursor = ConversationCursor::new(&tree);
            if let Some(first) = tree.children(None).first() {
                let _ = cursor.select_branch(&tree, first.id);
            }
            state.cursor.set(cursor);
            state.memory_conversation_read.set(false);
            state.memory_conversation_write.set(false);
            state.memory_prompt_read.set(false);
            state.memory_prompt_write.set(false);
            state.conversation.set(tree);
            state.storage.set(Storage::Temporary);
            state.images.set(images);
            state.editing.set(None);
            state.saved_draft.set(String::new());
            state.draft.set(String::new());
            state
                .status
                .set("对话和图片已导入 / Chat and images imported".into());
        });
    }

    fn save_active_chat_locally(state: State) {
        if !state.storage.get_untracked().persists() {
            return;
        }
        let tree = state.conversation.get_untracked();
        let Some(leaf) = state.cursor.with_untracked(|c| c.leaf()) else {
            return;
        };
        let Ok(json) = tree.to_json() else {
            return;
        };
        if json.len() > 512 * 1024 {
            return;
        }
        let title = tree
            .branch(leaf)
            .ok()
            .and_then(|branch| {
                branch
                    .into_iter()
                    .find(|m| m.role == Role::User)
                    .and_then(|m| {
                        m.content.iter().find_map(|c| match c {
                            Content::Text { text } => {
                                let trimmed = text.trim();
                                if trimmed.is_empty() {
                                    None
                                } else {
                                    Some(trimmed.chars().take(36).collect::<String>())
                                }
                            }
                            _ => None,
                        })
                    })
            })
            .unwrap_or_else(|| tree.title.clone());
        let key = format!("chat.local.conv.{}", tree.id);
        save_setting(state, &key, &json);
        let mut list = state.recent_chats.get_untracked();
        list.retain(|(id, _)| *id != tree.id);
        list.insert(0, (tree.id, title));
        list.truncate(24);
        if let Ok(index_json) = serde_json::to_string(
            &list
                .iter()
                .map(|(id, t)| (id.to_string(), t.clone()))
                .collect::<Vec<_>>(),
        ) {
            save_setting(state, "chat.local.index.v1", &index_json);
        }
        state.recent_chats.set(list);
    }

    fn load_recent_chats() -> Vec<(Uuid, String)> {
        let Some(raw) = read_setting("chat.local.index.v1") else {
            return Vec::new();
        };
        let Ok(items) = serde_json::from_str::<Vec<(String, String)>>(&raw) else {
            return Vec::new();
        };
        items
            .into_iter()
            .filter_map(|(id, title)| Uuid::parse_str(&id).ok().map(|u| (u, title)))
            .collect()
    }

    fn switch_local_chat(state: State, id: Uuid) {
        if state.pending.get_untracked() || state.image_job.get_untracked().is_some() {
            return;
        }
        save_active_chat_locally(state);
        let key = format!("chat.local.conv.{id}");
        if let Some(raw) = read_setting(&key)
            && let Ok(tree) = Conversation::from_json(&raw)
        {
            replace_loaded_chat(state, tree, Storage::Local);
            state.sidebar_open.set(false);
        }
    }

    fn new_chat(state: State) {
        if state.pending.get_untracked() {
            return;
        }
        save_active_chat_locally(state);
        cancel_archive_worker();
        state.memory_import.set(None);
        clear_memory_archive_url(state);
        state.archive_passphrase.set(String::new());
        state.archive_confirm.set(String::new());
        stop_speech(state);
        stop_realtime(state);
        clear_search(state);
        clear_asr(state);
        clear_ocr(state);
        clear_bundle_url(state);
        state.skill_proposal.set(None);
        state.memory_conversation_read.set(false);
        state.memory_conversation_write.set(false);
        state.memory_prompt_read.set(false);
        state.memory_prompt_write.set(false);
        let tree = Conversation::new("Chat");
        state.cursor.set(ConversationCursor::new(&tree));
        state.memory_conversation_read.set(false);
        state.memory_conversation_write.set(false);
        state.memory_prompt_read.set(false);
        state.memory_prompt_write.set(false);
            state.conversation.set(tree);
        state.storage.set(Storage::Synced);
        state.image_job.set(None);
        state.images.set(Images::default());
        state.editing.set(None);
        state.saved_draft.set(String::new());
        state.draft.set(String::new());
        state.transfer.set(String::new());
        state.status.set(String::new());
    }
    fn import_history(state: State) {
        if state.pending.get_untracked() {
            return;
        }
        let source = state.transfer.get_untracked();
        match Conversation::from_json(&source) {
            Ok(tree) => {
                if tree.attachments().next().is_some() {
                    state.status.set("JSON 不含附件数据，无法导入 / JSON contains attachment references without data".into());
                    return;
                }
                let tree = tree.without_memory_permissions();
                cancel_archive_worker();
                clear_bundle_url(state);
                state.skill_proposal.set(None);
                stop_speech(state);
                clear_search(state);
                clear_asr(state);
                clear_ocr(state);
                let mut cursor = ConversationCursor::new(&tree);
                if let Some(first) = tree.children(None).first() {
                    let _ = cursor.select_branch(&tree, first.id);
                }
                state.cursor.set(cursor);
                state.memory_conversation_read.set(false);
                state.memory_conversation_write.set(false);
                state.memory_prompt_read.set(false);
                state.memory_prompt_write.set(false);
                state.conversation.set(tree);
                state.storage.set(Storage::Temporary);
                state.image_job.set(None);
                state.images.set(Images::default());
                state.editing.set(None);
                state.saved_draft.set(String::new());
                state.draft.set(String::new());
                state.status.set("导入成功 / History imported".into());
            }
            Err(_) => state
                .status
                .set("导入失败：格式或内容无效 / Invalid history".into()),
        }
    }
    fn export_history(state: State) {
        if state
            .conversation
            .with_untracked(|tree| tree.attachments().next().is_some())
        {
            state
                .status
                .set("JSON 无法包含图片，请勿丢失附件 / JSON cannot export images".into());
            return;
        }
        match state.conversation.with_untracked(Conversation::to_json) {
            Ok(json) => {
                state.transfer.set(json);
                state
                    .status
                    .set("已生成明文导出 / Plaintext export ready".into());
            }
            Err(_) => state.status.set("导出失败 / Export failed".into()),
        }
    }
    fn edit_prompt(state: State, id: Uuid) {
        if state.pending.get_untracked()
            || state.image_job.get_untracked().is_some()
            || state.editing.get_untracked().is_some()
        {
            return;
        }
        let text = state.conversation.with_untracked(|tree| {
            tree.get(id).and_then(|message| {
                if message.role != Role::User {
                    return None;
                }
                Some(
                    message
                        .content
                        .iter()
                        .filter_map(|part| match part {
                            Content::Text { text } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n"),
                )
            })
        });
        if let Some(text) = text {
            let tree = state.conversation.get_untracked();
            state
                .memory_prompt_read
                .set(tree.get(id).is_some_and(|message| message.memory.read));
            state
                .memory_prompt_write
                .set(tree.get(id).is_some_and(|message| message.memory.write));
            let mut result = Ok(());
            state
                .images
                .update(|images| result = images.begin_edit(&tree, id));
            if let Err(error) = result {
                state.status.set(error.into());
                return;
            }
            state.saved_draft.set(state.draft.get_untracked());
            state.draft.set(text);
            state.editing.set(Some(id));
            state.status.set(String::new());
        }
    }
    fn cancel_edit(state: State) {
        if state.pending.get_untracked() || state.image_job.get_untracked().is_some() {
            return;
        }
        state
            .conversation
            .with_untracked(|tree| state.images.update(|images| images.finish_edit(tree)));
        state.editing.set(None);
        state.memory_prompt_read.set(false);
        state.memory_prompt_write.set(false);
        state.draft.set(state.saved_draft.get_untracked());
        state.saved_draft.set(String::new());
    }
    fn select_branch(state: State, id: Uuid) {
        if state.pending.get_untracked()
            || state.image_job.get_untracked().is_some()
            || state.editing.get_untracked().is_some()
        {
            return;
        }
        state.conversation.with_untracked(|tree| {
            state.cursor.update(|cursor| {
                let _ = cursor.select_branch(tree, id);
            })
        });
        state.status.set(String::new());
    }
    fn regenerate(state: State, id: Uuid) {
        if state.pending.get_untracked()
            || state.image_job.get_untracked().is_some()
            || state.editing.get_untracked().is_some()
        {
            return;
        }
        if state.key.get_untracked().trim().is_empty() {
            state
                .status
                .set("请输入 API 密钥 / Enter an API key".into());
            return;
        }
        let parent = state.conversation.with_untracked(|tree| {
            state
                .cursor
                .with_untracked(|cursor| cursor.regeneration_prompt(tree, id).ok())
        });
        if let Some(parent) = parent {
            state.conversation.with_untracked(|tree| {
                state.cursor.update(|cursor| {
                    let _ = cursor.focus(tree, parent);
                })
            });
            send(state, true);
        }
    }

    fn replace_loaded_chat(state: State, tree: Conversation, mode: Storage) {
        state.memory_import.set(None);
        clear_memory_archive_url(state);
        state.memory_conversation_read.set(false);
        state.memory_conversation_write.set(false);
        state.memory_prompt_read.set(false);
        state.memory_prompt_write.set(false);
        cancel_archive_worker();
        clear_bundle_url(state);
        stop_speech(state);
        stop_realtime(state);
        clear_search(state);
        clear_asr(state);
        clear_ocr(state);
        state.archive_passphrase.set(String::new());
        state.archive_confirm.set(String::new());
        state.skill_proposal.set(None);
        let mut cursor = ConversationCursor::new(&tree);
        if let Some(first) = tree.children(None).first() {
            let _ = cursor.select_branch(&tree, first.id);
        }
        state.cursor.set(cursor);
        state.memory_conversation_read.set(false);
        state.memory_conversation_write.set(false);
        state.memory_prompt_read.set(false);
        state.memory_prompt_write.set(false);
            state.conversation.set(tree);
        state.storage.set(mode);
        state.images.set(Images::default());
        state.image_job.set(None);
        state.editing.set(None);
        state.saved_draft.set(String::new());
        state.draft.set(String::new());
        state.transfer.set(String::new());
        state.status.set(String::new());
    }

    #[component]
    fn App() -> impl IntoView {
        let embedded = include_str!("../../../config/models.example.toml");
        let saved_catalog = read_setting("chat.catalog.toml.v1");
        let valid_saved = saved_catalog
            .as_deref()
            .filter(|value| value.len() <= 512 * 1024)
            .and_then(|value| Catalog::from_toml(value).ok());
        let invalid_saved = saved_catalog.is_some() && valid_saved.is_none();
        let oversized_saved = saved_catalog
            .as_ref()
            .is_some_and(|value| value.len() > 512 * 1024);
        let catalog =
            valid_saved.unwrap_or_else(|| Catalog::from_toml(embedded).expect("embedded catalog"));
        let catalog_source = saved_catalog
            .filter(|value| value.len() <= 512 * 1024)
            .unwrap_or_else(|| embedded.to_owned());
        let models = catalog
            .by_capability(Capability::Chat)
            .filter(|(_, model)| chat_providers::supports(model, Capability::Chat))
            .map(|(id, model)| (id.to_owned(), model.name.clone()))
            .collect::<Vec<_>>();
        let selected = catalog
            .routes
            .get("conversation")
            .map(|route| route.model.clone())
            .filter(|id| models.iter().any(|(key, _)| key == id))
            .or_else(|| models.first().map(|(id, _)| id.clone()))
            .unwrap_or_default();
        let realtime_model = catalog
            .by_capability(Capability::Live)
            .find(|(_, model)| chat_providers::openai_realtime::supports_model(model))
            .map(|(id, _)| id.to_owned())
            .unwrap_or_default();
        let speech_model = catalog
            .routes
            .get("read_aloud")
            .map(|route| route.model.clone())
            .unwrap_or_default();
        let memory_summary_model = catalog
            .routes
            .get("memory_summary")
            .map(|route| route.model.clone())
            .unwrap_or_default();
        let saved_skills = read_setting("chat.skills.toml.v1");
        let search_model = default_search_model(&catalog);
        let asr_model = default_asr_model(&catalog);
        let ocr_model = default_ocr_model(&catalog);
        let picture_model = default_picture_model(&catalog);
        let loaded_skills = saved_skills
            .as_deref()
            .and_then(|source| SkillLibrary::from_toml(source).ok());
        let invalid_skills = saved_skills.is_some() && loaded_skills.is_none();
        let recent_chats = load_recent_chats();
        let (conversation, storage) = recent_chats
            .first()
            .and_then(|(id, _)| read_setting(&format!("chat.local.conv.{id}")))
            .and_then(|raw| Conversation::from_json(&raw).ok())
            .map(|conv| (conv, Storage::Local))
            .unwrap_or_else(|| (Conversation::new("Chat"), Storage::Synced));
        let server_session = StoredValue::new_local(None::<crate::passkey::Session>);
        let server_signed_in = RwSignal::new(false);
        let state = State {
            catalog: StoredValue::new(catalog),
            catalog_revision: RwSignal::new(0),
            catalog_editor: RwSignal::new(catalog_source),
            conversation: RwSignal::new(conversation.clone()),
            storage: RwSignal::new(storage),
            cursor: RwSignal::new(ConversationCursor::new(&conversation)),
            editing: RwSignal::new(None),
            saved_draft: RwSignal::new(String::new()),
            transfer: RwSignal::new(String::new()),
            model: RwSignal::new(selected),
            key: RwSignal::new(String::new()),
            provider_keys: RwSignal::new(std::collections::HashMap::new()),
            draft: RwSignal::new(String::new()),
            pending: RwSignal::new(false),
            preview: RwSignal::new(None),
            generation_abort: StoredValue::new(None),
            images: RwSignal::new(Images::default()),
            image_job: RwSignal::new(None),
            picture_model: RwSignal::new(picture_model),
            picture_key: RwSignal::new(String::new()),
            picture_prompt: RwSignal::new(String::new()),
            picture_size: RwSignal::new("auto".into()),
            picture_quality: RwSignal::new("auto".into()),
            picture_format: RwSignal::new("png".into()),
            picture_edit: RwSignal::new(false),
            picture_request: RwSignal::new(None),
            picture_abort: StoredValue::new(None),
            picture_result_url: RwSignal::new(String::new()),
            picture_result_name: RwSignal::new(String::new()),
            bundle_url: RwSignal::new(None),
            bundle_name: RwSignal::new(String::new()),
            archive_passphrase: RwSignal::new(String::new()),
            archive_confirm: RwSignal::new(String::new()),
            local_snapshots: RwSignal::new(Vec::new()),
            local_selected: RwSignal::new(String::new()),
            local_delete: RwSignal::new(None),
            status: RwSignal::new(if invalid_skills {
                "无法加载 skills；原配置未修改 / Could not load skills; original data unchanged"
                    .into()
            } else if oversized_saved {
                "保存的模型配置过大，已使用内置配置 / Saved catalog is too large; using built-in configuration.".into()
            } else if invalid_saved {
                "模型配置无效，已使用内置配置；可在编辑器中修复 / Invalid catalog; using built-in configuration. Repair it in the editor.".into()
            } else {
                String::new()
            }),
            chinese: RwSignal::new(read_setting("chat.ui.language.v1").as_deref() != Some("en")),
            theme: RwSignal::new(initial_theme()),
            answer_language: RwSignal::new(
                read_setting("chat.response.language.v1")
                    .and_then(|v| AnswerLanguage::from_key(&v))
                    .unwrap_or_default(),
            ),
            tts_language: RwSignal::new(
                read_setting("chat.tts.language.v1")
                    .and_then(|v| AnswerLanguage::from_key(&v))
                    .unwrap_or_default(),
            ),
            sidebar_open: RwSignal::new(false),
            settings_tab: RwSignal::new("all".into()),
            recent_chats: RwSignal::new(recent_chats),
            realtime_model: RwSignal::new(realtime_model),
            realtime_key: RwSignal::new(String::new()),
            realtime_voice: RwSignal::new("marin".into()),
            realtime_request: RwSignal::new(None),
            realtime_muted: RwSignal::new(false),
            realtime_transcript: RwSignal::new(String::new()),
            speech_model: RwSignal::new(speech_model),
            speech_key: RwSignal::new(String::new()),
            speech_voice: RwSignal::new("stella".into()),
            speech_selected: RwSignal::new(None),
            speech_request: RwSignal::new(None),
            speech_abort: StoredValue::new(None),
            speech_url: RwSignal::new(String::new()),
            search_model: RwSignal::new(search_model),
            search_key: RwSignal::new(String::new()),
            search_query: RwSignal::new(String::new()),
            search_url: RwSignal::new(String::new()),
            search_count: RwSignal::new("5".into()),
            search_original: RwSignal::new(String::new()),
            search_localization: RwSignal::new(String::new()),
            search_content: RwSignal::new(false),
            search_results: RwSignal::new(Vec::new()),
            search_selected: RwSignal::new(0),
            search_request: RwSignal::new(None),
            search_abort: StoredValue::new(None),
            ocr_model: RwSignal::new(ocr_model),
            ocr_key: RwSignal::new(String::new()),
            ocr_file: RwSignal::new_local(None),
            ocr_file_id: RwSignal::new(None),
            ocr_load: RwSignal::new(None),
            ocr_purpose: RwSignal::new("text_recognition".into()),
            ocr_request: RwSignal::new(None),
            ocr_abort: StoredValue::new(None),
            ocr_result: RwSignal::new(None),
            ocr_page: RwSignal::new(0),
            asr_model: RwSignal::new(asr_model),
            asr_key: RwSignal::new(String::new()),
            asr_audio: RwSignal::new(None),
            asr_load: RwSignal::new(None),
            asr_request: RwSignal::new(None),
            asr_abort: StoredValue::new(None),
            asr_result: RwSignal::new(None),
            asr_prompt: RwSignal::new(String::new()),
            asr_keywords: RwSignal::new(String::new()),
            asr_languages: RwSignal::new(String::new()),
            asr_temperature: RwSignal::new(String::new()),
            skills: RwSignal::new(loaded_skills.unwrap_or_default()),
            skill_selected: RwSignal::new(String::new()),
            skill_name: RwSignal::new(String::new()),
            skill_prompt: RwSignal::new(String::new()),
            skill_proposal: RwSignal::new(None),
            memory: RwSignal::new(chat_core::memory::MemoryStore::new(Uuid::new_v4())),
            memory_conversation_read: RwSignal::new(false),
            memory_prompt_read: RwSignal::new(false),
            memory_conversation_write: RwSignal::new(false),
            memory_prompt_write: RwSignal::new(false),
            memory_fact: RwSignal::new(String::new()),
            memory_selected: RwSignal::new(String::new()),
            dream_interval: RwSignal::new("86400".into()),
            dream_auth: RwSignal::new(None),
            dream_busy: RwSignal::new(false),
            dream_info: RwSignal::new(String::new()),
            dream_owners: RwSignal::new(Vec::new()),
            dream_selected: RwSignal::new(String::new()),
            memory_summary_model: RwSignal::new(memory_summary_model),
            memory_summary_key: RwSignal::new(String::new()),
            memory_summary_id: RwSignal::new(None),
            memory_summary_abort: StoredValue::new(None),
            memory_archive_passphrase: RwSignal::new(String::new()),
            memory_archive_confirm: RwSignal::new(String::new()),
            memory_archive_url: RwSignal::new(None),
            memory_archive_name: RwSignal::new(String::new()),
            memory_local_snapshots: RwSignal::new(Vec::new()),
            memory_local_selected: RwSignal::new(String::new()),
            memory_local_delete: RwSignal::new(None),
            memory_import: RwSignal::new(None),
            budget_policy: RwSignal::new(None),
            budget_limit_input: RwSignal::new(String::new()),
            budget_text_input: RwSignal::new(String::new()),
            budget_summary_input: RwSignal::new(String::new()),
            budget_info: RwSignal::new("请配置预算 / Configure budget".into()),
            budget_pending: RwSignal::new(Vec::new()),
            budget_settle_id: RwSignal::new(String::new()),
            budget_actual: RwSignal::new(String::new()),
            budget_busy: RwSignal::new(false),
            budget_text_approval: RwSignal::new(None),
            budget_summary_approval: RwSignal::new(None),
            budget_tool_maxima: RwSignal::new(Default::default()),
            budget_tool_task: RwSignal::new("search".into()),
            budget_tool_input: RwSignal::new(String::new()),
            budget_tool_approval: RwSignal::new(None),
            font_size: RwSignal::new(
                read_setting("chat.ui.font_size.v1")
                    .and_then(|v| v.parse::<u16>().ok())
                    .filter(|v| (12..=24).contains(v))
                    .unwrap_or(16),
            ),
        };
        refresh_budget(state);
        refresh_dream_snapshots(state);
        Effect::new(move |_| {
            let _ = state.conversation.get();
            let _ = state.storage.get();
            save_active_chat_locally(state);
        });
        let dream_callback =
            wasm_bindgen::closure::Closure::wrap(
                Box::new(move || dream_tick(state)) as Box<dyn FnMut()>
            );
        let dream_timer = web_sys::window().and_then(|window| {
            window
                .set_interval_with_callback_and_timeout_and_arguments_0(
                    dream_callback.as_ref().unchecked_ref(),
                    1000,
                )
                .ok()
        });
        let dream_callback = StoredValue::new_local(Some(dream_callback));
        let load_server_snapshot = Callback::new(move |(tree, images): (Conversation, Images)| {
            replace_loaded_chat(state, tree, Storage::Synced);
            state.images.set(images);
        });
        let load_shared_snapshot = Callback::new(move |tree: Conversation| {
            replace_loaded_chat(state, tree, Storage::Temporary)
        });
        on_cleanup(move || {
            if let (Some(window), Some(timer)) = (web_sys::window(), dream_timer) {
                window.clear_interval_with_handle(timer);
            }
            dream_callback.update_value(|callback| {
                callback.take();
            });
            state.dream_auth.set(None);
            stop_generation(state);
            cancel_memory_summary(state);
            cancel_archive_worker();
            clear_memory_archive_url(state);
            stop_speech(state);
            stop_realtime(state);
            stop_search(state);
            stop_asr(state);
            clear_ocr(state);
        });
        view! {
            <div class="app" data-theme=move || state.theme.get() data-sidebar=move || if state.sidebar_open.get() { "open" } else { "closed" } style=move || format!("--message-font-size: {}px", state.font_size.get())>
              <aside class="sidebar">
                <div class="brand-row">
                  <div class="brand">"✦ CHAT"</div>
                  <button type="button" class="sidebar-toggle" on:click=move |_| state.sidebar_open.set(false)>"×"</button>
                </div>
                <button class="primary" disabled=move || state.pending.get() on:click=move |_| { new_chat(state); state.sidebar_open.set(false); }>{move || if state.chinese.get() { "+ 新对话" } else { "+ New chat" }}</button>
                <div class="sidebar-list">
                  {move || {
                    let active_id = state.conversation.with(|c| c.id);
                    state.recent_chats.get().into_iter().map(|(id, title)| {
                      let is_active = id == active_id;
                      view! {
                        <button type="button" class=if is_active { "sidebar-item active" } else { "sidebar-item" } disabled=move || state.pending.get() on:click=move |_| switch_local_chat(state, id)>{title}</button>
                      }
                    }).collect_view()
                  }}
                </div>
                <div class="sidebar-footer">
                  <div class="subtle">{move || match state.storage.get() {
                    Storage::Synced => if state.chinese.get() { "模式：同步" } else { "Mode: Sync" },
                    Storage::Local => if state.chinese.get() { "模式：仅本地" } else { "Mode: Local" },
                    Storage::Temporary => if state.chinese.get() { "模式：临时无痕" } else { "Mode: Temporary" },
                  }}</div>
                </div>
              </aside>
              <main>
                <header><div class="header-left"><button type="button" class="sidebar-toggle" aria-label="Toggle sidebar" on:click=move |_| state.sidebar_open.update(|v| *v = !*v)>"☰"</button><h1>{move || if state.chinese.get() { "对话" } else { "Conversation" }}</h1></div><div class="tools"><button on:click=move |_| change_interface_language(state)>{move || if state.chinese.get() { "EN" } else { "中文" }}</button><button aria-label="Decrease font size" disabled=move || state.font_size.get() <= 12 on:click=move |_| change_font(state, -1)>"A−"</button><span>{move || state.font_size.get()}</span><button aria-label="Increase font size" disabled=move || state.font_size.get().ge(&24) on:click=move |_| change_font(state, 1)>"A+"</button><select class="theme-select" aria-label="Theme" prop:value=move || state.theme.get() on:change=move |ev| change_theme(state, event_target_value(&ev))><option value="system">{move || if state.chinese.get() { "跟随系统" } else { "System" }}</option><option value="light">{move || if state.chinese.get() { "极简亮色" } else { "Light" }}</option><option value="dark">{move || if state.chinese.get() { "极简暗色" } else { "Dark" }}</option><option value="macaron">{move || if state.chinese.get() { "马卡龙" } else { "Macaron" }}</option><option value="morandi">{move || if state.chinese.get() { "莫兰迪" } else { "Morandi" }}</option><option value="monet">{move || if state.chinese.get() { "莫奈" } else { "Monet" }}</option><option value="earth">{move || if state.chinese.get() { "大地" } else { "Earth" }}</option><option value="candy">{move || if state.chinese.get() { "糖果" } else { "Candy" }}</option><option value="retro">{move || if state.chinese.get() { "复古" } else { "Retro" }}</option></select><button disabled=move || state.pending.get() on:click=move |_| { new_chat(state); }>{move || if state.chinese.get() { "新对话" } else { "New" }}</button></div></header>
                <div class="config"><select aria-label="Model" prop:value=move || state.model.get() disabled=move || state.pending.get() on:change=move |ev| {
                    let prev_id = state.model.get_untracked();
                    let next_id = event_target_value(&ev);
                    let (prev_provider, next_provider) = state.catalog.with_value(|catalog| (
                        catalog.models.get(&prev_id).map(|m| m.provider.clone()).unwrap_or_default(),
                        catalog.models.get(&next_id).map(|m| m.provider.clone()).unwrap_or_default(),
                    ));
                    let current_key = state.key.get_untracked();
                    if !prev_provider.is_empty() && !current_key.is_empty() {
                        state.provider_keys.update(|map| { map.insert(prev_provider.clone(), current_key.clone()); });
                    }
                    state.model.set(next_id);
                    if prev_provider != next_provider {
                        let restored = state.provider_keys.with_untracked(|map| map.get(&next_provider).cloned()).unwrap_or_default();
                        state.key.set(restored);
                    }
                    state.budget_text_approval.set(None);
                }>{move || { let _ = state.catalog_revision.get(); state.catalog.with_value(|catalog| catalog.by_capability(Capability::Chat).filter(|(_, model)| chat_providers::supports(model, Capability::Chat)).map(|(id, model)| (id.to_owned(), model.name.clone())).collect::<Vec<_>>()).into_iter().map(|(id, name)| { let selected_id = id.clone(); view! { <option value=id selected=move || state.model.get() == selected_id>{name}</option> } }).collect_view() }}</select><input type="password" autocomplete="off" placeholder="API key" prop:value=move || state.key.get() on:input=move |ev| { let value = event_target_value(&ev); let model_id = state.model.get_untracked(); if let Some(provider) = state.catalog.with_value(|catalog| catalog.models.get(&model_id).map(|m| m.provider.clone())) { state.provider_keys.update(|map| { if value.is_empty() { map.remove(&provider); } else { map.insert(provider, value.clone()); } }); } state.key.set(value); state.budget_text_approval.set(None); } /></div>
                {move || state.skill_proposal.get().map(|proposal| view! { <section class="skill-proposal"><p>{move || if state.chinese.get() { "回复草案：请检查私人信息及指令，替换会覆盖当前编辑器草稿。" } else { "Reply proposal: review private information and instructions. Replacing will overwrite the current editor draft." }}</p><pre>{proposal}</pre><div class="tools"><button type="button" disabled=move || state.pending.get() on:click=move |_| { if let Some(proposal) = state.skill_proposal.get_untracked() { state.skill_prompt.set(proposal); state.skill_name.set(String::new()); state.skill_proposal.set(None); if let Some(element) = web_sys::window().and_then(|window| window.document()).and_then(|doc| doc.get_element_by_id("skill-settings")) { let _ = element.set_attribute("open", ""); } if let Some(element) = web_sys::window().and_then(|window| window.document()).and_then(|doc| doc.get_element_by_id("settings-drawer")) { let _ = element.set_attribute("open", ""); } state.status.set("草案已载入；命名并添加后才会生效 / Proposal loaded; name and add it before use".into()); } }>{move || if state.chinese.get() { "替换编辑器草稿" } else { "Replace editor draft" }}</button><button type="button" disabled=move || state.pending.get() on:click=move |_| state.skill_proposal.set(None)>{move || if state.chinese.get() { "丢弃回复草案" } else { "Discard proposal" }}</button></div></section> })}
                <details id="settings-drawer" class="settings-drawer"><summary>{move || if state.chinese.get() { "设置与工具" } else { "Settings & tools" }}</summary><div class="settings-tabs">{[
                  ("all", "全部", "All"),
                  ("models", "模型", "Models"),
                  ("tools", "工具", "Tools"),
                  ("memory", "记忆与技能", "Memory & Skills"),
                  ("account", "账户与服务", "Account"),
                  ("data", "数据与预算", "Data & Budget"),
                ].into_iter().map(|(key, zh_label, en_label)| {
                  view! {
                    <button type="button" class=move || if state.settings_tab.get() == key { "settings-tab active" } else { "settings-tab" } on:click=move |_| state.settings_tab.set(key.into())>{move || if state.chinese.get() { zh_label } else { en_label }}</button>
                  }
                }).collect_view()}</div><div class="settings-content" data-tab=move || state.settings_tab.get()>
                <div class="settings-section" data-section="account">
                <RegistrationPanel chinese=state.chinese/>
                <PasskeyPanel chinese=state.chinese signed_in=server_signed_in session=server_session/>
                <ServerSessions chinese=state.chinese signed_in=server_signed_in session=server_session/>
                <SecurityEvents chinese=state.chinese signed_in=server_signed_in session=server_session/>
                <PasskeyManage chinese=state.chinese signed_in=server_signed_in session=server_session/>
                <ServerModels chinese=state.chinese signed_in=server_signed_in session=server_session/>
                <ServerGeneration chinese=state.chinese signed_in=server_signed_in session=server_session conversation=state.conversation cursor=state.cursor pending=state.pending editing=state.editing image_job=state.image_job answer_language=state.answer_language skills=state.skills skill_selected=state.skill_selected images=state.images on_image=Callback::new(move |ev| choose_image(state, ev))/>
                </div>
                <div class="settings-section" data-section="data">
                <details id="budget-settings" class="skills"><summary>{move || if state.chinese.get() { "本机 BYOK 预算（实验性）" } else { "Local BYOK budget (experimental)" }}</summary>
                  <p class="subtle">{move || if state.chinese.get() { "仅约束本浏览器内接入账本的文本、记忆总结、搜索、抓取、OCR 和转写；其他工具、设备和直接 API 调用不受限。请自行核实单次上界，包括图片和多轮工具调用；上界错误仍可能超支。" } else { "Only ledger-connected text, memory summary, search, fetch, OCR, and transcription requests in this browser are covered. Other tools, devices and direct API calls are not. Verify each bound, including images and multi-round tool calls; incorrect bounds may overspend." }}</p>
                  <input aria-label="Budget limit" placeholder="Total limit (µUSD)" inputmode="numeric" disabled=move || state.pending.get() || state.budget_busy.get() prop:value=move || state.budget_limit_input.get() on:input=move |ev| state.budget_limit_input.set(event_target_value(&ev))/>
                  <input aria-label="Text maximum" placeholder="Text maximum (µUSD)" inputmode="numeric" disabled=move || state.pending.get() || state.budget_busy.get() prop:value=move || state.budget_text_input.get() on:input=move |ev| state.budget_text_input.set(event_target_value(&ev))/>
                  <input aria-label="Summary maximum" placeholder="Summary maximum (µUSD)" inputmode="numeric" disabled=move || state.pending.get() || state.budget_busy.get() prop:value=move || state.budget_summary_input.get() on:input=move |ev| state.budget_summary_input.set(event_target_value(&ev))/>
                  <select aria-label="Budget tool task" disabled=move || state.budget_busy.get() prop:value=move || state.budget_tool_task.get() on:change=move |ev| state.budget_tool_task.set(event_target_value(&ev))><option value="search">"Search"</option><option value="fetch">"Fetch"</option><option value="ocr">"OCR"</option><option value="asr">"ASR"</option><option value="tts">"TTS"</option><option value="image">"Image"</option><option value="realtime">"Realtime"</option></select>
                  <input aria-label="Tool maximum" placeholder="Tool maximum (µUSD)" inputmode="numeric" disabled=move || state.budget_busy.get() prop:value=move || state.budget_tool_input.get() on:input=move |ev| state.budget_tool_input.set(event_target_value(&ev))/>
                  <button type="button" disabled=move || state.budget_busy.get() on:click=move |_| configure_tool_budget(state)>{move || if state.chinese.get() { "保存工具上界" } else { "Save tool bound" }}</button>
                  <div class="tools"><button type="button" disabled=move || state.pending.get() || state.budget_busy.get() on:click=move |_| configure_budget(state)>{move || if state.chinese.get() { "保存预算" } else { "Save budget" }}</button><button type="button" disabled=move || state.budget_busy.get() on:click=move |_| refresh_budget(state)>{move || if state.chinese.get() { "刷新预算" } else { "Refresh budget" }}</button>
                  <button type="button" disabled=move || state.pending.get() || state.budget_busy.get() on:click=move |_| approve_text_budget(state)>{move || if state.chinese.get() { "确认文本模型和费用上界" } else { "Confirm text model and cost bound" }}</button>
</div>
                  <p aria-label="Budget status">{move || state.budget_info.get()}</p>
                  <p class="subtle">{move || if state.chinese.get() { "预留不会自动结算。只有核对供应商最终账单后才记录实际费用；停止等待不代表停止计费。" } else { "Reservations are not settled automatically. Record actual cost only after checking the final provider bill; stopping the wait does not stop billing." }}</p>
                  <select aria-label="Pending budget reservation" on:change=move |ev| { let value=event_target_value(&ev); state.budget_settle_id.set(value.split(" | ").next().unwrap_or("").to_owned()); }><option value="">{move || if state.chinese.get() { "选择待核账请求" } else { "Select pending request" }}</option>{move || state.budget_pending.get().into_iter().map(|entry| { let label=entry.clone(); view! { <option value=entry>{label}</option> } }).collect_view()}</select>
                  <input aria-label="Budget request ID" placeholder="Request UUID" prop:value=move || state.budget_settle_id.get() on:input=move |ev| state.budget_settle_id.set(event_target_value(&ev))/>
                  <input aria-label="Actual cost" placeholder="Actual cost (µUSD)" inputmode="numeric" prop:value=move || state.budget_actual.get() on:input=move |ev| state.budget_actual.set(event_target_value(&ev))/>
                  <button type="button" disabled=move || state.budget_busy.get() on:click=move |_| { let id=Uuid::parse_str(&state.budget_settle_id.get_untracked()).ok(); let actual=budget_amount(&state.budget_actual.get_untracked(),false); let (Some(id),Some(actual))=(id,actual) else { state.budget_info.set("请求 ID 或费用无效 / Invalid request ID or amount".into()); return; }; state.budget_busy.set(true); spawn_local(async move { let result=budget_settle(&id.to_string(),actual as f64).await; state.budget_busy.set(false); if result.is_ok() { state.budget_settle_id.set(String::new()); state.budget_actual.set(String::new()); refresh_budget(state); } else { state.budget_info.set("结算失败；请求可能仍在等待或已结算不同金额 / Settlement failed; request may still be active or settled differently".into()); } }); }>{move || if state.chinese.get() { "确认已核账并结算" } else { "Confirm bill and settle" }}</button>
                </details>
                </div>
                <div class="settings-section" data-section="memory">
                <details class="skills"><summary>{move || if state.chinese.get() { "记忆（仅当前页面）" } else { "Memory (this page only)" }}</summary>
                  <p class="subtle">{move || if state.chinese.get() { "仅 BYOK 文本请求可读写；全局、对话和每条消息均需分别授权。模型写入可触发多次收费请求；临时对话禁止写入。记忆默认只保留在页面，服务器记忆尚不可用。" } else { "Only BYOK text requests can read or write memory, with separate global, conversation, and message permission. Model writes can make multiple billable requests; temporary chats cannot write. Memory stays on this page by default; server memory is unavailable." }}</p>
                  <p class="subtle">{move || if state.chinese.get() { "总结会将全部 L2 发送给所选供应商并可能产生费用；请核对内容、模型和预算上界。" } else { "Summarizing sends all L2 to the selected provider and may incur charges. Review the content, model and budget bound first." }}</p>
                  <select aria-label="Memory summary model" disabled=move || state.pending.get() prop:value=move || state.memory_summary_model.get() on:change=move |ev| { state.memory_summary_model.set(event_target_value(&ev)); state.memory_summary_key.set(String::new()); }><option value="">{move || if state.chinese.get() { "选择总结模型" } else { "Select summary model" }}</option>{move || { let _=state.catalog_revision.get(); state.catalog.with_value(|catalog| catalog.by_capability(Capability::Chat).filter(|(_, model)| chat_providers::supports(model, Capability::Chat)).map(|(id, model)| (id.to_owned(),model.name.clone())).collect::<Vec<_>>()).into_iter().map(|(id,name)| { let selected=id.clone(); view! { <option value=id selected=move || state.memory_summary_model.get()==selected>{name}</option> } }).collect_view() }}</select>
                  <input aria-label="Memory summary API key" type="password" autocomplete="off" placeholder="Summary API key" disabled=move || state.pending.get() prop:value=move || state.memory_summary_key.get() on:input=move |ev| state.memory_summary_key.set(event_target_value(&ev))/>
                  <button type="button" disabled=move || state.pending.get() || state.budget_busy.get() on:click=move |_| { if let Some(policy)=state.budget_policy.get_untracked() { state.budget_summary_approval.set(Some(BudgetApproval {policy,signature:summary_budget_signature(state)})); state.budget_info.set(format!("已核实总结模型 {}、总限额 {} 和本次上界 {} 微美元 / Approved summary model {}, limit {} and maximum {} µUSD",state.memory_summary_model.get_untracked(),policy.limit,policy.summary,state.memory_summary_model.get_untracked(),policy.limit,policy.summary)); } else { state.budget_info.set("请先配置并刷新账本 / Configure and refresh the ledger first".into()); } }>{move || if state.chinese.get() { "核实总结模型和上界" } else { "Approve summary model and bound" }}</button>
                  <button type="button" disabled=move || state.pending.get() || state.image_job.get().is_some() on:click=move |_| summarize_memory(state)>{move || if state.chinese.get() { "发送全部 L2 并更新 L1" } else { "Send all L2 and update L1" }}</button>
                  <button type="button" disabled=move || state.memory_summary_id.get().is_none() on:click=move |_| cancel_memory_summary(state)>{move || if state.chinese.get() { "停止等待总结" } else { "Stop waiting for summary" }}</button>
                  <p class="subtle">{move || if state.chinese.get() { "本地模式下定期发送全部 L2，结果加密保存；页面关闭后需恢复记忆并重新输入密钥及口令。费用预留仍需核账。" } else { "In local mode, periodically send all L2 and save the result encrypted. After closing, restore memory and re-enter the key and passphrase. Reservations require reconciliation." }}</p>
                  <input aria-label="Dream interval" inputmode="numeric" placeholder="Interval in seconds (60–31536000)" prop:value=move || state.dream_interval.get() on:input=move |ev| state.dream_interval.set(event_target_value(&ev))/>
                  <button type="button" disabled=move || state.pending.get() || state.dream_busy.get() on:click=move |_| enable_dream(state)>{move || if state.chinese.get() { "启用定期总结" } else { "Enable periodic summary" }}</button>
                  <button type="button" on:click=move |_| { state.dream_auth.set(None); let owner=state.memory.with_untracked(|m|m.owner().to_string()); spawn_local(async move { let result=dream_disable(&owner).await; state.dream_info.set(if result.is_ok() { "定期总结已停用；在途请求可能继续 / Periodic summary disabled; an in-flight request may continue" } else { "无法停用计划 / Could not disable schedule" }.into()); }); }>{move || if state.chinese.get() { "停用定期总结" } else { "Disable periodic summary" }}</button>
                  <button type="button" disabled=move || state.dream_busy.get() on:click=move |_| { let owner=state.memory.with_untracked(|m|m.owner().to_string()); spawn_local(async move { match dream_inspect(&owner).await { Ok(info) => state.dream_info.set(format!("计划 / Schedule: {info}")), Err(_) => state.dream_info.set("无法查看计划 / Cannot inspect schedule".into()) } }); }>{move || if state.chinese.get() { "查看总结计划" } else { "Inspect summary schedule" }}</button>
                  <button type="button" disabled=move || state.dream_busy.get() on:click=move |_| { let owner=state.memory.with_untracked(|m|m.owner().to_string()); spawn_local(async move { let result=dream_reconcile(&owner).await; state.dream_info.set(if result.is_ok() { "已解除未决任务；费用预留仍需核账 / Run reconciled; budget reservation remains pending" } else { "无法解除等待，任务可能仍在运行 / Cannot reconcile; run may be active" }.into()); }); }>{move || if state.chinese.get() { "核对后恢复计划" } else { "Reconcile and resume schedule" }}</button>
                  <button type="button" on:click=move |_| refresh_dream_snapshots(state)>{move || if state.chinese.get() { "刷新自动总结快照" } else { "Refresh automatic snapshots" }}</button><select aria-label="Dream snapshot owner" prop:value=move || state.dream_selected.get() on:change=move |ev| state.dream_selected.set(event_target_value(&ev))><option value="">"—"</option>{move || state.dream_owners.get().into_iter().map(|id| { let value=id.clone(); view! { <option value=value>{id}</option> } }).collect_view()}</select>
                  <button type="button" disabled=move || state.dream_busy.get() || state.pending.get() || state.storage.get()!=Storage::Local || state.dream_selected.get().is_empty() on:click=move |_| { let owner=state.dream_selected.get_untracked(); state.dream_busy.set(true); spawn_local(async move { let result=dream_latest(&owner).await; state.dream_busy.set(false); match result { Ok(file)=>import_memory_file(state,file), Err(_)=>state.dream_info.set("没有可恢复的自动总结快照 / No automatic summary snapshot".into()) } }); }>{move || if state.chinese.get() { "恢复自动总结快照" } else { "Restore automatic summary snapshot" }}</button>
                  <p aria-label="Dream status">{move || state.dream_info.get()}</p>
                  <p aria-label="Memory summary">{move || state.memory.with(|m| m.user_summary().unwrap_or("").to_owned())}</p>
                  <p class="subtle">{move || if state.chinese.get() { "可导出或导入与桌面兼容的口令加密 .memory 快照；导入需确认替换。请保留 UUID 文件名，口令无法找回。临时对话禁止导入和导出记忆。" } else { "Export or import password-encrypted .memory snapshots compatible with desktop. Import requires confirmation. Keep the UUID filename; passphrases cannot be recovered. Temporary chats cannot import or export memory." }}</p>
                  <input aria-label="Memory snapshot passphrase" type="password" autocomplete="off" placeholder="Memory snapshot passphrase" prop:value=move || state.memory_archive_passphrase.get() on:input=move |ev| state.memory_archive_passphrase.set(event_target_value(&ev))/>
                  <input aria-label="Confirm memory snapshot passphrase" type="password" autocomplete="off" placeholder="Confirm memory snapshot passphrase" prop:value=move || state.memory_archive_confirm.get() on:input=move |ev| state.memory_archive_confirm.set(event_target_value(&ev))/>
                  <div class="tools"><button type="button" disabled=move || state.pending.get() || state.image_job.get().is_some() on:click=move |_| export_memory_archive(state,false)>{move || if state.chinese.get() { "准备加密记忆" } else { "Prepare encrypted memory" }}</button>
                  {move || state.memory_archive_url.get().map(|url| view! { <a href=url download=move || state.memory_archive_name.get()>{move || if state.chinese.get() { "下载加密记忆" } else { "Download encrypted memory" }}</a> })}
                  <label>{move || if state.chinese.get() { "导入加密记忆" } else { "Import encrypted memory" }}<input aria-label="Import memory snapshot" type="file" accept=".memory" disabled=move || state.pending.get() || state.image_job.get().is_some() on:change=move |ev| import_memory_archive(state,ev)/></label>
                  <p aria-label="Memory import preview">{move || state.memory_import.with(|candidate| candidate.as_ref().map(|(memory, _, _)| { let count=memory.user_facts().count(); let sample=memory.user_facts().take(5).map(|fact| fact.text.chars().take(160).collect::<String>()).collect::<Vec<_>>().join("; "); format!("{count} facts: {sample}") }).unwrap_or_default())}</p>
                  <p class="subtle">{move || if state.chinese.get() { "本地记忆仅存储加密快照，浏览器可能清除数据；请下载备份。快照不会自动更新，恢复需输入口令并确认替换。" } else { "Local memory stores encrypted snapshots only, which the browser may clear; download a backup. Snapshots do not update automatically; enter the passphrase and confirm replacement to restore." }}</p>
                  <div class="tools"><button type="button" disabled=move || state.storage.get() != Storage::Local || state.pending.get() || state.image_job.get().is_some() on:click=move |_| export_memory_archive(state,true)>{move || if state.chinese.get() { "加密并保存记忆到本地" } else { "Encrypt and save memory locally" }}</button><button type="button" on:click=move |_| refresh_local_memories(state)>{move || if state.chinese.get() { "刷新本地记忆" } else { "Refresh local memories" }}</button><select aria-label="Local memory snapshot" prop:value=move || state.memory_local_selected.get() on:change=move |ev| { state.memory_local_selected.set(event_target_value(&ev)); state.memory_local_delete.set(None); }><option value="">"—"</option>{move || state.memory_local_snapshots.get().into_iter().map(|id| { let value=id.clone(); view! { <option value=value>{id}</option> } }).collect_view()}</select><button type="button" disabled=move || state.storage.get() == Storage::Temporary || state.pending.get() || state.image_job.get().is_some() || state.memory_local_selected.get().is_empty() on:click=move |_| restore_local_memory(state)>{move || if state.chinese.get() { "解密本地记忆" } else { "Decrypt local memory" }}</button><button type="button" disabled=move || state.memory_local_selected.get().is_empty() || state.image_job.get().is_some() on:click=move |_| state.memory_local_delete.set(Some(state.memory_local_selected.get_untracked()))>{move || if state.chinese.get() { "选择删除本地记忆" } else { "Select local memory for deletion" }}</button>{move || state.memory_local_delete.get().map(|id| view! { <span>{format!("{}: {}", if state.chinese.get() { "待删除" } else { "Delete" }, id)}</span> })}<button type="button" disabled=move || state.memory_local_delete.get().is_none() || state.image_job.get().is_some() on:click=move |_| remove_local_memory(state)>{move || if state.chinese.get() { "确认删除本地记忆" } else { "Confirm local memory deletion" }}</button></div>
                  <button type="button" disabled=move || state.pending.get() || state.image_job.get().is_some() || state.memory_import.with(|value| value.is_none()) on:click=move |_| confirm_memory_import(state)>{move || if state.chinese.get() { "确认替换记忆" } else { "Confirm memory replacement" }}</button>
                  <button type="button" disabled=move || state.memory_import.with(|value| value.is_none()) on:click=move |_| { state.memory_import.set(None); state.status.set("已丢弃待导入记忆 / Pending memory import discarded".into()); }>{move || if state.chinese.get() { "丢弃待导入记忆" } else { "Discard pending memory import" }}</button></div>
                  <label><input type="checkbox" aria-label="Enable memory" disabled=move || state.pending.get() prop:checked=move || state.memory.with(|m| m.enabled()) on:change=move |ev| { let enabled=event_target_checked(&ev); state.memory.update(|m| { let _=m.set_enabled(enabled); }); }/>{move || if state.chinese.get() { "启用记忆" } else { "Enable memory" }}</label>
                  <label><input type="checkbox" aria-label="Conversation memory read" disabled=move || state.pending.get() prop:checked=move || state.memory_conversation_read.get() on:change=move |ev| state.memory_conversation_read.set(event_target_checked(&ev))/>{move || if state.chinese.get() { "本次对话允许读取" } else { "Allow reads in this conversation" }}</label>
                  <label><input type="checkbox" aria-label="Prompt memory read" disabled=move || state.pending.get() prop:checked=move || state.memory_prompt_read.get() on:change=move |ev| state.memory_prompt_read.set(event_target_checked(&ev))/>{move || if state.chinese.get() { "此条消息允许读取" } else { "Allow reads for this message" }}</label>
                  <label><input type="checkbox" aria-label="Conversation memory write" disabled=move || state.pending.get() prop:checked=move || state.memory_conversation_write.get() on:change=move |ev| state.memory_conversation_write.set(event_target_checked(&ev))/>{move || if state.chinese.get() { "本次对话允许模型写入" } else { "Allow model writes in this conversation" }}</label>
                  <label><input type="checkbox" aria-label="Prompt memory write" disabled=move || state.pending.get() prop:checked=move || state.memory_prompt_write.get() on:change=move |ev| state.memory_prompt_write.set(event_target_checked(&ev))/>{move || if state.chinese.get() { "此条消息允许模型写入" } else { "Allow model writes for this message" }}</label>
                  <TranscriptMemory memory=state.memory chinese=state.chinese status=state.status disabled=Signal::derive(move || state.pending.get() || state.image_job.get().is_some()) />
                  <select aria-label="Memory fact" disabled=move || state.pending.get() prop:value=move || state.memory_selected.get() on:change=move |ev| { let id=event_target_value(&ev); let text=Uuid::parse_str(&id).ok().and_then(|id| state.memory.with_untracked(|m| m.user_facts().find(|f| f.id == id).map(|f| f.text.clone()))).unwrap_or_default(); state.memory_selected.set(id); state.memory_fact.set(text); }><option value="">{move || if state.chinese.get() { "新建记忆" } else { "New memory" }}</option>{move || state.memory.with(|m| m.user_facts().map(|f| (f.id.to_string(), f.text.clone())).collect::<Vec<_>>()).into_iter().map(|(id,text)| view! { <option value=id>{text}</option> }).collect_view()}</select>
                  <textarea aria-label="Memory text" disabled=move || state.pending.get() prop:value=move || state.memory_fact.get() on:input=move |ev| state.memory_fact.set(event_target_value(&ev))></textarea>
                  <div class="tools"><button type="button" disabled=move || state.pending.get() on:click=move |_| { let selected=state.memory_selected.get_untracked(); let id=if selected.is_empty() { None } else { Uuid::parse_str(&selected).ok() }; if !selected.is_empty() && id.is_none() { return; } let input=chat_core::memory::FactInput { category:"preference".into(), text:state.memory_fact.get_untracked(), tags:Default::default() }; let mut result=Err(chat_core::memory::MemoryError::InvalidInput); state.memory.update(|m| result=m.user_upsert(id,input)); if result.is_ok() { state.memory_selected.set(String::new()); state.memory_fact.set(String::new()); } state.status.set(if result.is_ok() { "记忆已更新，仅保存在页面内存 / Memory updated in page memory" } else { "无法更新记忆 / Could not update memory" }.into()); }>{move || if state.chinese.get() { "保存记忆" } else { "Save memory" }}</button>
                  <button type="button" disabled=move || state.pending.get() || state.memory_selected.get().is_empty() on:click=move |_| { if let Ok(id)=Uuid::parse_str(&state.memory_selected.get_untracked()) { let mut result=Err(chat_core::memory::MemoryError::NotFound); state.memory.update(|m| result=m.user_delete(id)); if result.is_ok() { state.memory_selected.set(String::new()); state.memory_fact.set(String::new()); } state.status.set(if result.is_ok() { "记忆已删除 / Memory deleted" } else { "无法删除记忆 / Could not delete memory" }.into()); } }>{move || if state.chinese.get() { "删除记忆" } else { "Delete memory" }}</button></div>
                </details>
                <details id="skill-settings" class="skills"><summary>{move || { let selected = state.skill_selected.get(); if selected.is_empty() { if state.chinese.get() { "Skills：未启用".to_owned() } else { "Skills: off".to_owned() } } else { format!("Skills: {selected}") } }}</summary><p class="subtle">{move || if state.chinese.get() { "选择用于新建或编辑的提示词；重试使用原快照。内容会发送给供应商。保存会写入浏览器明文存储。" } else { "The selected skill is saved with new or edited prompts; retries use that snapshot. It is sent to the provider. Saving writes plaintext to browser storage." }}</p><select aria-label="Active skill" disabled=move || state.pending.get() prop:value=move || state.skill_selected.get() on:change=move |ev| { let name = event_target_value(&ev); if let Some(prompt) = state.skills.with_untracked(|skills| skills.skills.get(&name).cloned()) { state.skill_name.set(name.clone()); state.skill_prompt.set(prompt); } state.skill_selected.set(name); }><option value="">{move || if state.chinese.get() { "未启用" } else { "Off" }}</option>{move || state.skills.with(|skills| skills.skills.keys().cloned().collect::<Vec<_>>()).into_iter().map(|name| { let value = name.clone(); let selected = name.clone(); view! { <option value=value selected=move || state.skill_selected.get() == selected>{name}</option> } }).collect_view()}</select><input aria-label="Skill name" placeholder="Skill name" prop:value=move || state.skill_name.get() on:input=move |ev| state.skill_name.set(event_target_value(&ev)) /><textarea aria-label="Skill prompt" prop:value=move || state.skill_prompt.get() on:input=move |ev| state.skill_prompt.set(event_target_value(&ev))></textarea><div class="tools"><button type="button" disabled=move || state.pending.get() on:click=move |_| { let name = state.skill_name.get_untracked().trim().to_owned(); let prompt = state.skill_prompt.get_untracked(); let mut result = Ok(()); state.skills.update(|skills| result = skills.upsert(name, prompt)); state.status.set(if result.is_ok() { "Skill 已更新，尚未保存 / Skill updated, not yet saved" } else { "Skill 名称或内容无效 / Invalid skill name or content" }.into()); }>{move || if state.chinese.get() { "添加或更新" } else { "Add or update" }}</button><button type="button" disabled=move || state.pending.get() || state.skill_selected.get().is_empty() on:click=move |_| { let name = state.skill_selected.get_untracked(); state.skills.update(|skills| { skills.skills.remove(&name); }); state.skill_selected.set(String::new()); state.status.set("Skill 已删除，尚未保存 / Skill deleted, not yet saved".into()); }>{move || if state.chinese.get() { "删除已选" } else { "Delete selected" }}</button><button type="button" disabled=move || state.pending.get() on:click=move |_| { let source = state.skills.with_untracked(|skills| skills.to_toml()); let saved = source.ok().and_then(|source| web_sys::window()?.local_storage().ok()??.set_item("chat.skills.toml.v1", &source).ok()).is_some(); state.status.set(if saved { "Skills 已保存到浏览器明文存储 / Skills saved in browser plaintext storage" } else { "Skills 保存失败 / Could not save skills" }.into()); }>{move || if state.chinese.get() { "保存到本机" } else { "Save locally" }}</button></div></details>
                </div>
                <div class="settings-section" data-section="tools">
                <details id="tool-realtime" class="speech"><summary>{move || if state.chinese.get() { "实时语音" } else { "Realtime voice" }}</summary>
                  <p class="subtle">{move || if state.chinese.get() { "浏览器直接连接 OpenAI；每次会话最长 60 秒。请在预算中配置实时语音上界；麦克风和回复将发送给供应商。可能受 CORS 与浏览器权限限制。" } else { "The browser connects directly to OpenAI; sessions last at most 60 seconds. Configure a realtime cost bound first. Microphone and replies go to the provider. CORS and browser permissions may block this." }}</p>
                  <div class="speech-config"><select aria-label="Realtime model" disabled=move || state.realtime_request.get().is_some() prop:value=move || state.realtime_model.get() on:change=move |ev| { state.realtime_model.set(event_target_value(&ev)); state.realtime_key.set(String::new()); }>{move || { let _=state.catalog_revision.get(); state.catalog.with_value(|catalog| catalog.by_capability(Capability::Live).filter(|(_,m)| chat_providers::openai_realtime::supports_live_model(m)).map(|(id,m)| (id.to_owned(),m.name.clone())).collect::<Vec<_>>()).into_iter().map(|(id,name)| { let selected=id.clone(); view! { <option value=id selected=move || state.realtime_model.get()==selected>{name}</option> } }).collect_view() }}</select><input aria-label="Realtime API key" type="password" autocomplete="off" placeholder="OpenAI API key" disabled=move || state.realtime_request.get().is_some() prop:value=move || state.realtime_key.get() on:input=move |ev| state.realtime_key.set(event_target_value(&ev))/><input aria-label="Realtime voice" placeholder="Voice" disabled=move || state.realtime_request.get().is_some() prop:value=move || state.realtime_voice.get() on:input=move |ev| state.realtime_voice.set(event_target_value(&ev))/><button type="button" disabled=move || state.realtime_request.get().is_some() || state.budget_busy.get() on:click=move |_| start_realtime(state)>{move || if state.chinese.get() { "开始实时语音" } else { "Start realtime voice" }}</button><button type="button" disabled=move || state.realtime_request.get().is_none() on:click=move |_| { if let Some(id)=state.realtime_request.get_untracked() { let muted=!state.realtime_muted.get_untracked(); realtime_mute(&id.to_string(),muted); state.realtime_muted.set(muted); } }>{move || if state.realtime_muted.get() { if state.chinese.get() { "取消静音" } else { "Unmute" } } else if state.chinese.get() { "静音" } else { "Mute" }}</button><button type="button" disabled=move || state.realtime_request.get().is_none() on:click=move |_| { if let Some(id)=state.realtime_request.get_untracked() { realtime_interrupt(&id.to_string()); } }>{move || if state.chinese.get() { "打断回复" } else { "Interrupt" }}</button><button type="button" disabled=move || state.realtime_request.get().is_none() on:click=move |_| { stop_realtime(state); state.status.set("已停止实时语音，可能产生费用 / Realtime stopped; charges may apply".into()); }>{move || if state.chinese.get() { "停止实时语音" } else { "Stop realtime" }}</button></div><audio id="chat-realtime-audio" controls></audio><p aria-label="Realtime transcript">{move || state.realtime_transcript.get()}</p><button type="button" disabled=move || state.realtime_transcript.get().is_empty() || state.pending.get() || state.editing.get().is_some() on:click=move |_| { let transcript=state.realtime_transcript.get_untracked(); let current=state.draft.get_untracked(); if current.len().saturating_add(transcript.len()).saturating_add(1)<=1024*1024 { state.draft.set(format!("{current}\n{transcript}")); state.status.set("已插入草稿，请审阅 / Inserted into draft; review before sending".into()); } }>{move || if state.chinese.get() { "插入实时字幕" } else { "Insert realtime transcript" }}</button>
                </details>
                <details id="tool-image" class="speech"><summary>{move || if state.chinese.get() { "图片生成与编辑" } else { "Image generation and editing" }}</summary>
                  <p class="subtle">{move || if state.chinese.get() { "生成将发送提示词；编辑还会发送当前草稿中选中的图片。请自行核实价格和上界。取消不保证供应商停止计费。" } else { "Generation sends the prompt; editing also sends the selected draft images. Verify pricing and the cost bound. Cancellation may not stop billing." }}</p>
                  <select aria-label="Image model" disabled=move || state.pending.get() prop:value=move || state.picture_model.get() on:change=move |ev| { state.picture_model.set(event_target_value(&ev)); state.picture_key.set(String::new()); }>{move || { let _=state.catalog_revision.get(); state.catalog.with_value(|catalog| catalog.by_capability(Capability::ImageGeneration).filter(|(_,m)| chat_providers::openai_images::supports_model(m)).map(|(id,m)| (id.to_owned(),m.name.clone())).collect::<Vec<_>>()).into_iter().map(|(id,name)| { let selected=id.clone(); view! { <option value=id selected=move || state.picture_model.get()==selected>{name}</option> } }).collect_view() }}</select>
                  <input aria-label="Image API key" type="password" autocomplete="off" placeholder="Image API key" prop:value=move || state.picture_key.get() on:input=move |ev| state.picture_key.set(event_target_value(&ev))/>
                  <textarea aria-label="Image prompt" placeholder=move || if state.chinese.get() { "描述要生成或编辑的图片" } else { "Describe the image to generate or edit" } prop:value=move || state.picture_prompt.get() on:input=move |ev| state.picture_prompt.set(event_target_value(&ev))></textarea>
                  <div class="tools"><label>{move || if state.chinese.get() { "编辑当前草稿图片" } else { "Edit selected draft images" }}<input aria-label="Edit draft images" type="checkbox" prop:checked=move || state.picture_edit.get() on:change=move |ev| state.picture_edit.set(event_target_checked(&ev))/></label>
                  <input aria-label="Image size" placeholder="auto or WIDTHxHEIGHT" prop:value=move || state.picture_size.get() on:input=move |ev| state.picture_size.set(event_target_value(&ev))/>
                  <select aria-label="Image quality" prop:value=move || state.picture_quality.get() on:change=move |ev| state.picture_quality.set(event_target_value(&ev))><option value="auto">"Auto"</option><option value="low">"Low"</option><option value="medium">"Medium"</option><option value="high">"High"</option><option value="xhigh">"XHigh"</option><option value="max">"Max"</option></select>
                  <select aria-label="Image format" prop:value=move || state.picture_format.get() on:change=move |ev| state.picture_format.set(event_target_value(&ev))><option value="png">"PNG"</option><option value="jpeg">"JPEG"</option><option value="webp">"WebP"</option><option value="gif">"GIF"</option></select>
                  <button type="button" disabled=move || state.pending.get() || state.budget_busy.get() || state.image_job.get().is_some() on:click=move |_| approve_picture(state)>{move || if state.chinese.get() { "核实图片和上界" } else { "Approve image and bound" }}</button>
                  <button type="button" disabled=move || state.pending.get() || state.image_job.get().is_some() on:click=move |_| generate_picture(state)>{move || if state.chinese.get() { "生成图片" } else { "Generate image" }}</button>
                  <button type="button" disabled=move || state.picture_request.get().is_none() on:click=move |_| { stop_picture(state); state.status.set("已停止等待；供应商可能继续并计费 / Stopped waiting; provider may continue and bill".into()); }>{move || if state.chinese.get() { "停止图片生成" } else { "Stop image generation" }}</button></div>
                  {move || { let url = state.picture_result_url.get(); (!url.is_empty()).then(|| view! { <a href=url download=move || state.picture_result_name.get()>{move || if state.chinese.get() { "下载生成图片" } else { "Download generated image" }}</a> }) }}
                </details>
                <details class="speech"><summary>{move || if state.chinese.get() { "朗读设置" } else { "Speech settings" }}</summary><p class="subtle">{move || if state.chinese.get() { "使用独立 DeepSeek 密钥；朗读会发送回复并可能产生费用。服务商根据文本检测语言。" } else { "Uses a separate DeepSeek key; speech sends the response and may incur charges. The provider detects the language from text." }}</p><div class="speech-config"><button type="button" on:click=move |_| approve_speech_budget(state)>{move || if state.chinese.get() { "核实朗读和上界" } else { "Approve speech and bound" }}</button><button type="button" on:click=move |_| { if let Some(id) = state.speech_selected.get_untracked() { speak(state, id); } else { state.status.set("请先选择回复 / Select a response first".into()); } }>{move || if state.chinese.get() { "开始朗读" } else { "Start speech" }}</button><select aria-label="Speech model" disabled=move || state.speech_request.get().is_some() prop:value=move || state.speech_model.get() on:change=move |ev| { state.speech_model.set(event_target_value(&ev)); state.speech_key.set(String::new()); }>{move || { let _ = state.catalog_revision.get(); state.catalog.with_value(|catalog| catalog.by_capability(Capability::Tts).filter(|(_, model)| chat_providers::supports(model, Capability::Tts)).map(|(id, model)| (id.to_owned(), model.name.clone())).collect::<Vec<_>>()).into_iter().map(|(id, name)| { let selected_id = id.clone(); view! { <option value=id selected=move || state.speech_model.get() == selected_id>{name}</option> } }).collect_view() }}</select><input type="password" autocomplete="off" aria-label="Speech API key" placeholder="Speech API key" prop:value=move || state.speech_key.get() on:input=move |ev| state.speech_key.set(event_target_value(&ev)) /><select aria-label="Speech voice" prop:value=move || state.speech_voice.get() on:change=move |ev| state.speech_voice.set(event_target_value(&ev))><option value="stella">"Stella"</option><option value="tide">"Tide"</option></select><button type="button" disabled=move || state.speech_request.get().is_none() && state.speech_url.get().is_empty() on:click=move |_| { stop_speech(state); state.status.set("朗读已停止；已发送的请求可能产生费用 / Speech stopped; a sent request may be billed".into()); }>{move || if state.chinese.get() { "停止" } else { "Stop" }}</button></div>{move || state.speech_selected.get().and_then(|id| state.conversation.with(|tree| tree.get(id).map(|message| message.content.iter().filter_map(|part| match part { Content::Text { text } => Some(text.as_str()), _ => None }).collect::<Vec<_>>().join("\n")))).map(|text| view! { <p aria-label="Selected speech response">{format!("{}: {}", if state.chinese.get() { "已选择回复" } else { "Selected response" }, text.chars().take(200).collect::<String>())}</p> })}{move || { let url = state.speech_url.get(); (!url.is_empty()).then(|| view! { <audio id="chat-speech-audio" controls src=url></audio> }) }}</details>
                <details id="tool-ocr" class="speech" on:toggle=move |ev| { if ev.target().and_then(|target| target.dyn_into::<web_sys::Element>().ok()).is_some_and(|details| !details.has_attribute("open")) { let pending = state.ocr_request.get_untracked().is_some(); clear_ocr(state); state.status.set(if pending { "已停止等待；识别可能继续并计费 / Stopped waiting; OCR may continue and be billed" } else { "已丢弃 OCR 文件和结果 / OCR file and result discarded" }.into()); } }>
                  <summary>{move || if state.chinese.get() { "文档识别" } else { "Document OCR" }}</summary>
                  <p class="subtle">{move || if state.chinese.get() { "PDF、Word、PowerPoint 或图片，最多 100 MiB、1000 页；文件将上传至 DeepSeek 并可能计费，取消不一定停止识别。结果需要审阅；CORS 可能阻止请求。" } else { "PDF, Word, PowerPoint or images; up to 100 MiB and 1,000 pages. The file is uploaded to DeepSeek and may incur charges; cancellation may not stop recognition. Review results; CORS may block requests." }}</p>
                  <div class="speech-config"><select aria-label="OCR model" disabled=move || state.ocr_request.get().is_some() prop:value=move || state.ocr_model.get() on:change=move |ev| { clear_ocr(state); state.ocr_model.set(event_target_value(&ev)); state.ocr_key.set(String::new()); }><option value="">{move || if state.chinese.get() { "选择 OCR 模型" } else { "Select OCR model" }}</option>{move || { let _ = state.catalog_revision.get(); state.catalog.with_value(|catalog| catalog.by_capability(Capability::Ocr).filter(|(_, model)| chat_providers::supports(model, Capability::Ocr)).map(|(id, model)| (id.to_owned(), model.name.clone())).collect::<Vec<_>>()).into_iter().map(|(id, name)| { let selected_id = id.clone(); view! { <option value=id selected=move || state.ocr_model.get() == selected_id>{name}</option> } }).collect_view() }}</select>
                  <input type="password" autocomplete="off" aria-label="OCR API key" placeholder="OCR API key" disabled=move || state.ocr_request.get().is_some() prop:value=move || state.ocr_key.get() on:input=move |ev| state.ocr_key.set(event_target_value(&ev)) />
                  <select aria-label="OCR purpose" disabled=move || state.ocr_request.get().is_some() prop:value=move || state.ocr_purpose.get() on:change=move |ev| { state.ocr_purpose.set(event_target_value(&ev)); state.ocr_result.set(None); state.ocr_page.set(0); }><option value="text_recognition">{move || if state.chinese.get() { "文字识别" } else { "Text recognition" }}</option><option value="rich_layout_recognition">{move || if state.chinese.get() { "版面识别" } else { "Rich layout recognition" }}</option></select>
                  <label>{move || if state.chinese.get() { "选择文档" } else { "Choose document" }}<input aria-label="OCR file" type="file" accept=".pdf,.doc,.docx,.ppt,.pptx,.png,.jpg,.jpeg,.webp,.gif,.bmp,.tif,.tiff" disabled=move || state.ocr_request.get().is_some() || state.ocr_load.get().is_some() on:change=move |ev| choose_ocr_file(state, ev) /></label>
                  <button type="button" disabled=move || state.ocr_request.get().is_some() || state.ocr_file.get().is_none() || state.budget_busy.get() on:click=move |_| approve_file_budget(state,"ocr")>{move || if state.chinese.get() { "核实 OCR 文件和上界" } else { "Approve OCR file and bound" }}</button><button type="button" disabled=move || state.ocr_request.get().is_some() || state.ocr_file.get().is_none() on:click=move |_| start_ocr(state)>{move || if state.chinese.get() { "开始识别" } else { "Recognize" }}</button>
                  <button type="button" disabled=move || state.ocr_request.get().is_none() on:click=move |_| { clear_ocr(state); state.status.set("已停止等待；识别可能继续并计费 / Stopped waiting; OCR may continue and be billed".into()); }>{move || if state.chinese.get() { "停止等待" } else { "Stop waiting" }}</button>
                  <button type="button" on:click=move |_| { clear_ocr(state); state.ocr_key.set(String::new()); }>{move || if state.chinese.get() { "清除文件和密钥" } else { "Clear file and key" }}</button></div>
                  {move || state.ocr_file.get().map(|file| view! { <p class="subtle">{file.name().chars().filter(|ch| !ch.is_control()).take(255).collect::<String>()}</p> })}
                  {move || state.ocr_result.with(|result| result.as_ref().and_then(|r| r.pages.get(state.ocr_page.get()).map(|page| (r.pages.len(), page.clone())))).map(|(count, page)| { let index = page.index; let truncated = page.finish_reason == "length"; view! { <div class="search-result"><p>{format!("{} / {}{}", index + 1, count, if truncated { " · incomplete / 不完整" } else { "" })}</p><pre>{page.text}</pre><div class="tools"><button type="button" disabled=move || state.ocr_page.get() == 0 on:click=move |_| state.ocr_page.update(|v| *v = v.saturating_sub(1))>{move || if state.chinese.get() { "上一页" } else { "Previous" }}</button><button type="button" disabled=move || state.ocr_page.get() + 1 >= count on:click=move |_| state.ocr_page.update(|v| *v += 1)>{move || if state.chinese.get() { "下一页" } else { "Next" }}</button><button type="button" disabled=move || state.pending.get() || state.editing.get().is_some() on:click=move |_| insert_ocr_page(state)>{move || if state.chinese.get() { "插入当前页" } else { "Insert page" }}</button></div></div> } })}
                </details>
                <details id="tool-asr" class="speech" on:toggle=move |ev| { if ev.target().and_then(|target| target.dyn_into::<web_sys::Element>().ok()).is_some_and(|details| !details.has_attribute("open")) { let in_flight = state.asr_request.get_untracked().is_some(); clear_asr(state); state.status.set(if in_flight { "已停止等待并丢弃音频；请求可能仍产生费用 / Stopped waiting and discarded audio; request may still be billed" } else { "已丢弃转写音频和结果 / Transcription audio and result discarded" }.into()); } }><summary>{move || if state.chinese.get() { "音频转写" } else { "Audio transcription" }}</summary>
                  <p class="subtle">{move || if state.chinese.get() { "音频会完整上传至所选供应商并可能产生费用。DeepSeek 支持 PCM WAV 或 Ogg Opus（8 MiB、120 秒，立体声只识别左声道）；OpenAI 支持 FLAC、MP3、MP4、MPEG、MPGA、M4A、OGG、WAV、WEBM（25 MB），格式由供应商检查。浏览器 CORS 可能阻止请求。" } else { "Audio is uploaded to the selected provider and may incur charges. DeepSeek supports PCM WAV or Ogg Opus (8 MiB, 120 seconds; left stereo channel only); OpenAI supports FLAC, MP3, MP4, MPEG, MPGA, M4A, OGG, WAV and WEBM (25 MB), validated by the provider. CORS may block requests." }}</p>
                  <div class="speech-config"><select aria-label="Transcription model" disabled=move || state.asr_request.get().is_some() prop:value=move || state.asr_model.get() on:change=move |ev| { clear_asr(state); state.asr_model.set(event_target_value(&ev)); state.asr_key.set(String::new()); }><option value="">{move || if state.chinese.get() { "选择转写模型" } else { "Select transcription model" }}</option>{move || { let _ = state.catalog_revision.get(); state.catalog.with_value(|catalog| catalog.by_capability(Capability::Asr).filter(|(_, model)| supports_asr(model)).map(|(id, model)| (id.to_owned(), model.name.clone())).collect::<Vec<_>>()).into_iter().map(|(id, name)| { let selected_id = id.clone(); view! { <option value=id selected=move || state.asr_model.get() == selected_id>{name}</option> } }).collect_view() }}</select>
                  <input type="password" autocomplete="off" aria-label="Transcription API key" placeholder="Transcription API key" disabled=move || state.asr_request.get().is_some() prop:value=move || state.asr_key.get() on:input=move |ev| state.asr_key.set(event_target_value(&ev)) />
                  <label>{move || if state.chinese.get() { "选择音频" } else { "Choose audio" }}<input aria-label="Transcription file" type="file" accept=".flac,.mp3,.mp4,.mpeg,.mpga,.m4a,.ogg,.opus,.wav,.webm" disabled=move || state.asr_request.get().is_some() || state.asr_load.get().is_some() on:change=move |ev| choose_asr_audio(state, ev) /></label>
                  {move || state.catalog.with_value(|catalog| catalog.models.get(&state.asr_model.get()).is_some_and(chat_providers::openai_transcription::supports_model)).then(|| view! { <div class="speech-config"><textarea aria-label="Transcription prompt" placeholder=move || if state.chinese.get() { "上下文提示（可选）" } else { "Context prompt (optional)" } prop:value=move || state.asr_prompt.get() on:input=move |ev| state.asr_prompt.set(event_target_value(&ev))></textarea><textarea aria-label="Transcription keywords" placeholder=move || if state.chinese.get() { "关键词，每行一个" } else { "Keywords, one per line" } prop:value=move || state.asr_keywords.get() on:input=move |ev| state.asr_keywords.set(event_target_value(&ev))></textarea><input aria-label="Transcription languages" placeholder="en,fr,zh-cn" prop:value=move || state.asr_languages.get() on:input=move |ev| state.asr_languages.set(event_target_value(&ev)) /><input aria-label="Transcription temperature" type="number" min="0" max="1" step="0.1" placeholder="Temperature (0–1)" prop:value=move || state.asr_temperature.get() on:input=move |ev| state.asr_temperature.set(event_target_value(&ev)) /></div> })}
                  <button type="button" disabled=move || state.asr_request.get().is_some() || state.asr_load.get().is_some() || state.asr_audio.get().is_none() || state.budget_busy.get() on:click=move |_| approve_file_budget(state,"asr")>{move || if state.chinese.get() { "核实音频和上界" } else { "Approve audio and bound" }}</button><button type="button" disabled=move || state.asr_request.get().is_some() || state.asr_load.get().is_some() || state.asr_audio.get().is_none() on:click=move |_| start_asr(state)>{move || if state.chinese.get() { "开始转写" } else { "Transcribe" }}</button>
                  <button type="button" disabled=move || state.asr_request.get().is_none() && state.asr_load.get().is_none() on:click=move |_| { stop_asr(state); state.status.set("已停止等待；请求可能仍产生费用 / Stopped waiting; request may still be billed".into()); }>{move || if state.chinese.get() { "停止等待" } else { "Stop waiting" }}</button>
                  <button type="button" on:click=move |_| { clear_asr(state); state.asr_key.set(String::new()); }>{move || if state.chinese.get() { "清除音频和密钥" } else { "Clear audio and key" }}</button></div>
                  {move || state.asr_audio.get().map(|audio| view! { <p class="subtle">{audio.name}</p> })}
                  {move || state.asr_result.get().map(|result| view! { <div class="search-result">{result.duration_ms.map(|duration| view! { <p>{format!("{duration} ms")}</p> })}{(!result.languages.is_empty()).then(|| view! { <p>{format!("{}: {}", if state.chinese.get() { "检测语言" } else { "Detected languages" }, result.languages.join(", "))}</p> })}{result.usage.map(|usage| view! { <p>{format!("{}: {}", if state.chinese.get() { "供应商用量" } else { "Provider usage" }, usage)}</p> })}<p>{result.text}</p><button type="button" disabled=move || state.pending.get() || state.editing.get().is_some() on:click=move |_| insert_asr(state)>{move || if state.chinese.get() { "插入草稿" } else { "Insert into draft" }}</button></div> })}
                </details>
                <details id="tool-search" class="speech"><summary>{move || if state.chinese.get() { "网络搜索" } else { "Web search" }}</summary>
                  <p class="subtle">{move || if state.chinese.get() { "查询和选中网址会发送至 DeepSeek，可能产生费用；结果不可信，不会自动发送给模型。浏览器 CORS 可能阻止请求。" } else { "Queries and selected URLs are sent to DeepSeek and may incur charges. Results are untrusted and never sent to the model automatically. Browser CORS may block requests." }}</p>
                  <div class="speech-config"><select aria-label="Search model" disabled=move || state.search_request.get().is_some() prop:value=move || state.search_model.get() on:change=move |ev| { clear_search(state); state.search_model.set(event_target_value(&ev)); state.search_key.set(String::new()); }>{move || { let _ = state.catalog_revision.get(); state.catalog.with_value(|catalog| catalog.by_capability(Capability::Search).filter(|(_, model)| chat_providers::supports(model, Capability::Search)).map(|(id, model)| (id.to_owned(), model.name.clone())).collect::<Vec<_>>()).into_iter().map(|(id, name)| { let selected_id = id.clone(); view! { <option value=id selected=move || state.search_model.get() == selected_id>{name}</option> } }).collect_view() }}</select>
                  <input type="password" autocomplete="off" aria-label="Search API key" placeholder="Search API key" disabled=move || state.search_request.get().is_some() prop:value=move || state.search_key.get() on:input=move |ev| state.search_key.set(event_target_value(&ev)) />
                  <input aria-label="Search query" placeholder="Search query" maxlength="128" disabled=move || state.search_request.get().is_some() prop:value=move || state.search_query.get() on:input=move |ev| { state.search_query.set(event_target_value(&ev)); state.search_results.set(Vec::new()); state.search_selected.set(0); } />
                  <input aria-label="Search count" placeholder="Result count (1–50)" maxlength="2" disabled=move || state.search_request.get().is_some() prop:value=move || state.search_count.get() on:input=move |ev| { state.search_count.set(event_target_value(&ev)); state.search_results.set(Vec::new()); state.search_selected.set(0); } />
                  <input aria-label="Original question" placeholder="Original question (optional)" maxlength="128" disabled=move || state.search_request.get().is_some() prop:value=move || state.search_original.get() on:input=move |ev| { state.search_original.set(event_target_value(&ev)); state.search_results.set(Vec::new()); state.search_selected.set(0); } />
                  <input aria-label="Localization IP" placeholder="Localization IP (optional; sent to DeepSeek)" maxlength="45" disabled=move || state.search_request.get().is_some() prop:value=move || state.search_localization.get() on:input=move |ev| { state.search_localization.set(event_target_value(&ev)); state.search_results.set(Vec::new()); state.search_selected.set(0); } />
                  <label><input type="checkbox" disabled=move || state.search_request.get().is_some() prop:checked=move || state.search_content.get() on:change=move |ev| { state.search_content.set(event_target_checked(&ev)); state.search_results.set(Vec::new()); state.search_selected.set(0); } />{move || if state.chinese.get() { "请求网页内容" } else { "Request page content" }}</label>
                  <button type="button" disabled=move || state.search_request.get().is_some() || state.budget_busy.get() on:click=move |_| approve_search_budget(state,SearchAction::Search)>{move || if state.chinese.get() { "核实搜索和上界" } else { "Approve search and bound" }}</button>
                  <button type="button" disabled=move || state.search_request.get().is_some() on:click=move |_| search_request(state, SearchAction::Search)>{move || if state.chinese.get() { "搜索" } else { "Search" }}</button>
                  <button type="button" disabled=move || state.search_request.get().is_none() on:click=move |_| { stop_search(state); state.status.set("已停止等待；请求可能仍产生费用 / Stopped waiting; request may still be billed".into()); }>{move || if state.chinese.get() { "停止等待" } else { "Stop waiting" }}</button></div>
                  <p class="subtle">{move || if state.chinese.get() { "获取指定网址会将完整网址发送至 DeepSeek，并可能单独计费；请勿输入不愿分享的链接。" } else { "Fetching sends the full URL to DeepSeek and may be billed separately; do not enter links you cannot share." }}</p>
                  <div class="tools"><input aria-label="URL to fetch" placeholder="https://…" maxlength="8192" disabled=move || state.search_request.get().is_some() prop:value=move || state.search_url.get() on:input=move |ev| state.search_url.set(event_target_value(&ev)) /><button type="button" disabled=move || state.search_request.get().is_some() || state.budget_busy.get() on:click=move |_| approve_search_budget(state,SearchAction::FetchManual)>{move || if state.chinese.get() { "核实指定网址和上界" } else { "Approve URL and bound" }}</button><button type="button" disabled=move || state.search_request.get().is_some() on:click=move |_| search_request(state, SearchAction::FetchManual)>{move || if state.chinese.get() { "获取指定网址" } else { "Fetch URL" }}</button></div>
                  {move || { let index = state.search_selected.get(); state.search_results.get().get(index).cloned().map(|item| view! { <div class="search-result"><div class="tools"><button type="button" disabled=move || index == 0 || state.search_request.get().is_some() on:click=move |_| state.search_selected.set(index.saturating_sub(1))>"‹"</button><span>{move || format!("{} / {}", index + 1, state.search_results.get().len())}</span><button type="button" disabled=move || index + 1 >= state.search_results.get().len() || state.search_request.get().is_some() on:click=move |_| state.search_selected.set(index + 1)>"›"</button><button type="button" disabled=move || state.search_request.get().is_some() || state.budget_busy.get() on:click=move |_| approve_search_budget(state,SearchAction::FetchSelected)>{move || if state.chinese.get() { "核实选中网址和上界" } else { "Approve selected URL and bound" }}</button><button type="button" disabled=move || state.search_request.get().is_some() on:click=move |_| search_request(state, SearchAction::FetchSelected)>{move || if state.chinese.get() { "获取页面" } else { "Fetch page" }}</button><button type="button" disabled=move || state.pending.get() || state.editing.get().is_some() on:click=move |_| insert_search_result(state)>{move || if state.chinese.get() { "插入草稿" } else { "Insert into draft" }}</button></div><strong>{item.title}</strong><p>{item.url}</p><p>{item.snippet}</p><p>{item.summary}</p><pre>{item.content}</pre></div> }) }}
                </details>
                </div>
                <div class="settings-section" data-section="models">
                <CatalogForm chinese=state.chinese source=state.catalog_editor pending=state.pending/>
                <details class="catalog"><summary>{move || if state.chinese.get() { "模型配置（TOML）" } else { "Model configuration (TOML)" }}</summary><p class="subtle">{move || if state.chinese.get() { "编辑模型、能力与用途；不要写入密钥。仅已实现的协议可调用。" } else { "Edit models, capabilities, and usage routes; never put keys here. Only implemented protocols can be called." }}</p><textarea aria-label="Model catalog TOML" prop:value=move || state.catalog_editor.get() on:input=move |ev| state.catalog_editor.set(event_target_value(&ev))></textarea><button type="button" disabled=move || state.pending.get() on:click=move |_| apply_catalog(state)>{move || if state.chinese.get() { "验证、应用并保存" } else { "Validate, apply and save" }}</button></details>
                <label class="answer-language">{move || if state.chinese.get() { "默认回答语言" } else { "Default response language" }}<select aria-label="Default response language" prop:value=move || state.answer_language.get().key() disabled=move || state.pending.get() on:change=move |ev| { if let Some(language) = AnswerLanguage::from_key(&event_target_value(&ev)) { state.answer_language.set(language); save_setting(state, "chat.response.language.v1", language.key()); } }><option value="auto">{move || if state.chinese.get() { "自动" } else { "Automatic" }}</option><option value="chinese">{move || if state.chinese.get() { "中文" } else { "Chinese" }}</option><option value="english">{move || if state.chinese.get() { "英语" } else { "English" }}</option></select></label>
                <label class="answer-language">{move || if state.chinese.get() { "默认朗读语言" } else { "Default TTS language" }}<select aria-label="Default TTS language" prop:value=move || state.tts_language.get().key() disabled=move || state.pending.get() on:change=move |ev| { if let Some(language) = AnswerLanguage::from_key(&event_target_value(&ev)) { state.tts_language.set(language); save_setting(state, "chat.tts.language.v1", language.key()); } }><option value="auto">{move || if state.chinese.get() { "自动" } else { "Automatic" }}</option><option value="chinese">{move || if state.chinese.get() { "中文" } else { "Chinese" }}</option><option value="english">{move || if state.chinese.get() { "英语" } else { "English" }}</option></select></label>
                </div>
                <div class="settings-section" data-section="data">
                <OpenShare chinese=state.chinese signed_in=server_signed_in session=server_session conversation=state.conversation cursor=state.cursor draft=state.draft images=state.images storage=state.storage pending=state.pending editing=state.editing image_job=state.image_job on_load=load_shared_snapshot/>
                <ServerStorage chinese=state.chinese signed_in=server_signed_in session=server_session conversation=state.conversation storage=state.storage pending=state.pending editing=state.editing image_job=state.image_job cursor=state.cursor draft=state.draft images=state.images on_load=load_server_snapshot/>
                <label>{move || if state.chinese.get() { "对话存储" } else { "Chat storage" }}<select aria-label="Chat storage mode" disabled=move || state.pending.get() || state.image_job.get().is_some() prop:value=move || match state.storage.get() { Storage::Synced => "sync", Storage::Local => "local", Storage::Temporary => "temporary" } on:change=move |ev| { let mode = match event_target_value(&ev).as_str() { "sync" => Storage::Synced, "local" => Storage::Local, _ => Storage::Temporary }; if mode == Storage::Temporary { state.memory_import.set(None); clear_memory_archive_url(state); } state.storage.set(mode); }><option value="sync">{move || if state.chinese.get() { "同步（手动）" } else { "Sync (manual)" }}</option><option value="local">{move || if state.chinese.get() { "仅本地" } else { "Local only" }}</option><option value="temporary">{move || if state.chinese.get() { "临时" } else { "Temporary" }}</option></select></label>
                <div class="notice">{move || if state.chinese.get() { "切换模式不会删除已有副本。当前不自动保存；手动导出可能产生文件，服务商可能保留请求。部分 BYOK 调用有本机预留，其他工具仍不受限；直连受 CORS 限制。" } else { "Changing mode does not delete existing copies. Nothing is saved automatically; manual exports can create files and providers may retain requests. Some BYOK calls use local reservations; other tools remain unlimited. Direct access depends on CORS." }}</div>
                <details class="transfer"><summary>{move || if state.chinese.get() { "导入 / 导出" } else { "Import / Export" }}</summary><p class="subtle">{move || if state.chinese.get() { "JSON 为明文，包含 skill 提示词及 Gemini 原始步骤，不含附件；导入会替换当前对话并选择临时模式。" } else { "JSON is plaintext and includes skill prompts and Gemini provider steps, but excludes attachments; import replaces the current chat and selects temporary mode." }}</p><textarea aria-label="History JSON" prop:value=move || state.transfer.get() on:input=move |ev| state.transfer.set(event_target_value(&ev))></textarea><div class="tools"><button type="button" disabled=move || state.pending.get() on:click=move |_| import_history(state)>{move || if state.chinese.get() { "导入" } else { "Import" }}</button><button type="button" on:click=move |_| export_history(state)>{move || if state.chinese.get() { "导出" } else { "Export" }}</button></div><p class="subtle">{move || if state.chinese.get() { "对话文件是准备时的快照，含所有分支和图片，未加密；不含未发送草稿。导入将替换当前对话。" } else { "Chat files are snapshots from when they were prepared. They contain all branches and images in plaintext, excluding unsent drafts. Import replaces the current chat." }}</p><div class="tools"><label>{move || if state.chinese.get() { "导入对话文件" } else { "Import chat file" }}<input type="file" accept=".chat,application/octet-stream" disabled=move || state.pending.get() || state.image_job.get().is_some() on:change=move |ev| import_bundle(state, ev)/></label><button type="button" disabled=move || state.pending.get() || state.image_job.get().is_some() on:click=move |_| export_bundle(state)>{move || if state.chinese.get() { "准备对话文件" } else { "Prepare chat file" }}</button>{move || state.bundle_url.get().map(|url| view! { <a href=url download=move || state.bundle_name.get()>{move || if state.chinese.get() { "下载准备好的文件" } else { "Download prepared file" }}</a> })}</div><p class="subtle">{move || if state.chinese.get() { "支持导入桌面 .bundle 和旧版 .archive，导出 .bundle；请保留 UUID 文件名。口令无法找回；不含草稿。" } else { "Import desktop .bundle or legacy .archive; export .bundle. Keep the UUID filename. Passphrases cannot be recovered; drafts are excluded." }}</p><div class="tools"><input type="password" autocomplete="off" aria-label="Snapshot passphrase" placeholder=move || if state.chinese.get() { "快照口令" } else { "Snapshot passphrase" } prop:value=move || state.archive_passphrase.get() on:input=move |ev| state.archive_passphrase.set(event_target_value(&ev))/><input type="password" autocomplete="off" aria-label="Confirm snapshot passphrase" placeholder=move || if state.chinese.get() { "确认口令（导出时）" } else { "Confirm passphrase (export)" } prop:value=move || state.archive_confirm.get() on:input=move |ev| state.archive_confirm.set(event_target_value(&ev))/><button type="button" disabled=move || state.pending.get() || state.image_job.get().is_some() on:click=move |_| export_encrypted_bundle(state)>{move || if state.chinese.get() { "准备加密快照" } else { "Prepare encrypted snapshot" }}</button><label>{move || if state.chinese.get() { "导入加密快照" } else { "Import encrypted snapshot" }}<input type="file" accept=".bundle,.archive" disabled=move || state.pending.get() || state.image_job.get().is_some() on:change=move |ev| import_encrypted_bundle(state, ev)/></label></div><p class="subtle">{move || if state.chinese.get() { "本地快照仅在本浏览器保存密文，可能被浏览器清理；请另行下载备份。恢复会替换当前对话和草稿，不含记忆。" } else { "Local snapshots store ciphertext in this browser and may be evicted; download a backup. Restoring replaces the current chat and draft, without memory." }}</p><div class="tools"><button type="button" disabled=move || state.storage.get() != Storage::Local || state.pending.get() || state.image_job.get().is_some() on:click=move |_| save_local_snapshot(state)>{move || if state.chinese.get() { "保存已准备的加密快照到本地" } else { "Save prepared encrypted snapshot locally" }}</button><button type="button" on:click=move |_| refresh_local_snapshots(state)>{move || if state.chinese.get() { "刷新本地快照" } else { "Refresh local snapshots" }}</button><select aria-label="Local snapshot" prop:value=move || state.local_selected.get() on:change=move |ev| { state.local_selected.set(event_target_value(&ev)); state.local_delete.set(None); }><option value="">"—"</option>{move || state.local_snapshots.get().into_iter().map(|id| { let value=id.clone(); view! { <option value=value>{id}</option> } }).collect_view()}</select><button type="button" disabled=move || state.storage.get() == Storage::Temporary || state.pending.get() || state.image_job.get().is_some() || state.local_selected.get().is_empty() on:click=move |_| restore_local_snapshot(state)>{move || if state.chinese.get() { "恢复并替换当前对话" } else { "Restore and replace current chat" }}</button><button type="button" disabled=move || state.local_selected.get().is_empty() || state.image_job.get().is_some() on:click=move |_| state.local_delete.set(Some(state.local_selected.get_untracked()))>{move || if state.chinese.get() { "选择删除本地快照" } else { "Select local snapshot for deletion" }}</button>{move || state.local_delete.get().map(|id| view! { <span>{format!("{}: {}", if state.chinese.get() { "待删除" } else { "Delete" }, id)}</span> })}<button type="button" disabled=move || state.local_delete.get().is_none() || state.image_job.get().is_some() on:click=move |_| remove_local_snapshot(state)>{move || if state.chinese.get() { "确认删除本地快照" } else { "Confirm local snapshot deletion" }}</button></div></details>
                </div>
                </div></details>
                <section class="messages" aria-live="polite">{move || {
                    let Some(leaf) = state.cursor.with(|cursor| cursor.leaf()) else { return view! { <div class="empty"><strong>{if state.chinese.get() { "从一个问题开始" } else { "Start with a question" }}</strong><span>{if state.chinese.get() { "选择模型，输入密钥，然后开始对话。" } else { "Choose a model, enter your key, and start chatting." }}</span></div> }.into_any(); };
                    let items = state.conversation.with(|tree| {
                        let index = tree.children_index();
                        tree.branch(leaf).unwrap_or_default().into_iter().map(|message| {
                            let siblings = index.get(&message.parent).and_then(|ids| ids.iter().position(|id| *id == message.id).map(|position| chat_core::cursor::Siblings { index: position, ids: ids.clone() }));
                            (message.clone(), siblings)
                        }).collect::<Vec<_>>()
                    });
                    items.into_iter().map(|(message, siblings)| {
                        let role = message.role;
                        let id = message.id;
                        let skill_label = message.skill.as_ref().map(|skill| format!("Skill: {}", skill.name));
                        let can_edit = role == Role::User;
                        let attachments = message.content.iter().filter_map(|part| if let Content::Attachment { id, name, .. } = part { Some((*id, name.clone())) } else { None }).collect::<Vec<_>>();
                        let body = message.content.into_iter().filter_map(|part| if let Content::Text { text } = part { Some(text) } else { None }).collect::<Vec<_>>().join("\n");
                        let media = chat_markdown::remote_media(&body);
                        let remote_image_count = chat_markdown::remote_image_count(&body);
                        let visible_images = RwSignal::new(0usize);
                        let name = if role == Role::User { if state.chinese.get() { "你" } else { "You" } } else { "Assistant" };
                        let (previous, next, label) = if let Some(siblings) = siblings {
                            let previous = siblings.index.checked_sub(1).map(|index| siblings.ids[index]);
                            let next = siblings.ids.get(siblings.index + 1).copied();
                            let label = if siblings.ids.len() > 1 { format!("{} / {}", siblings.index + 1, siblings.ids.len()) } else { String::new() };
                            (previous, next, label)
                        } else { (None, None, String::new()) };
                        view! {
                          <article class=if role == Role::User { "message user" } else { "message" }>
                            <div class="role">{name}{skill_label.map(|label| format!(" · {label}"))}</div><div class="content markdown" inner_html=move || chat_markdown::render_with_remote_image_limit(&body, visible_images.get())></div>
                            {(remote_image_count > 0).then(|| view! { <div class="remote-image-control"><p class="subtle">{move || if state.chinese.get() { "每次增加显示最多 16 张图片；已有图片可能重新请求。图片服务器可见 IP；同源请求可能携带浏览器凭据。" } else { "Reveal up to 16 more images at a time; previously shown images may be requested again. Servers see your IP; same-origin requests may include browser credentials." }}</p><button type="button" disabled=move || visible_images.get().ge(&remote_image_count) on:click=move |_| visible_images.update(|value| *value = value.saturating_add(16).min(remote_image_count))>{move || if state.chinese.get() { "加载更多远程图片" } else { "Load more remote images" }}</button><button type="button" disabled=move || visible_images.get() == 0 on:click=move |_| visible_images.set(0)>{move || if state.chinese.get() { "隐藏远程图片" } else { "Hide remote images" }}</button></div> })}
                            {(!media.is_empty()).then(|| view! { <p class="subtle">{move || if state.chinese.get() { "加载音视频会连接媒体服务器，服务器可见 IP；同源请求可能携带浏览器凭据。媒体内容由浏览器解码。" } else { "Loading media connects to its server, which sees your IP; same-origin requests may include browser credentials. Your browser decodes the content." }}</p> })}
                            {media.into_iter().map(|item| media_preview(state, item)).collect_view()}
                            {attachments.into_iter().map(|(id, name)| attachment_preview(state, id, name)).collect_view()}
                            <div class="message-actions">
                              <button type="button" aria-label="Previous branch" disabled=move || state.pending.get() || state.editing.get().is_some() || previous.is_none() on:click=move |_| { if let Some(id) = previous { select_branch(state, id); } }>"‹"</button>
                              <span>{label}</span>
                              <button type="button" aria-label="Next branch" disabled=move || state.pending.get() || state.editing.get().is_some() || next.is_none() on:click=move |_| { if let Some(id) = next { select_branch(state, id); } }>"›"</button>
                              {if can_edit { view! { <button type="button" disabled=move || state.pending.get() || state.editing.get().is_some() on:click=move |_| edit_prompt(state, id)>{move || if state.chinese.get() { "编辑" } else { "Edit" }}</button> }.into_any() } else if role == Role::Assistant { view! { <button type="button" disabled=move || state.pending.get() || state.editing.get().is_some() on:click=move |_| regenerate(state, id)>{move || if state.chinese.get() { "重新生成" } else { "Regenerate" }}</button> }.into_any() } else { ().into_any() }}
                              {if role == Role::Assistant { view! { <button type="button" disabled=move || state.speech_request.get().is_some() on:click=move |_| select_speech(state, id)>{move || if state.chinese.get() { "朗读" } else { "Read aloud" }}</button> }.into_any() } else { ().into_any() }}
                              {if role == Role::Assistant { view! { <button type="button" disabled=move || state.pending.get() on:click=move |_| propose_skill(state, id)>{move || if state.chinese.get() { "制作 skill" } else { "Draft skill" }}</button> }.into_any() } else { ().into_any() }}
                            </div>
                          </article>
                        }
                    }).collect_view().into_any()
                }}</section>
                {move || state.preview.get().map(|preview| view! {
                  <article class="message" aria-live="polite">
                    <div class="role">{move || if state.chinese.get() { "Assistant · 生成中（暂定）" } else { "Assistant · streaming (provisional)" }}</div>
                    <div class="stream-preview content markdown" inner_html=chat_markdown::render(&preview.text)></div>
                    {(!preview.refusal.is_empty()).then(|| view! { <p class="subtle">{preview.refusal.clone()}</p> })}
                    {preview.truncated.then(|| view! { <p class="subtle">{move || if state.chinese.get() { "预览已截断，等待最终回复" } else { "Preview truncated; waiting for the final response" }}</p> })}
                    <button type="button" on:click=move |_| stop_generation(state)>{move || if state.chinese.get() { "停止生成" } else { "Stop generating" }}</button>
                  </article>
                })}
                <div class="tools chat-actions"><button type="button" disabled=move || state.pending.get() || state.editing.get().is_some() || !state.cursor.with(|cursor| cursor.leaf()).is_some_and(|id| state.conversation.with(|tree| state.cursor.with(|cursor| cursor.preferred_child(tree, id).ok().flatten().is_some()))) on:click=move |_| { let child = state.conversation.with_untracked(|tree| state.cursor.with_untracked(|cursor| cursor.leaf().and_then(|id| cursor.preferred_child(tree, id).ok().flatten()))); if let Some(id) = child { select_branch(state, id); } }>{move || if state.chinese.get() { "返回已有回答" } else { "Return to answer" }}</button><button type="button" disabled=move || state.pending.get() || state.editing.get().is_none() on:click=move |_| cancel_edit(state)>{move || if state.chinese.get() { "取消编辑" } else { "Cancel edit" }}</button><button disabled=move || state.pending.get() || state.editing.get().is_some() || !state.cursor.with(|cursor| cursor.leaf()).is_some_and(|id| state.conversation.with(|c| c.get(id).is_some_and(|m| m.role == Role::User))) on:click=move |_| send(state, true)>{move || if state.chinese.get() { "重试" } else { "Retry" }}</button><span class="status">{move || state.status.get()}</span></div>
                <details class="attachment-drawer"><summary>{move || if state.chinese.get() { "添加图片" } else { "Add images" }}</summary><p class="subtle">{move || if state.chinese.get() { "图片仅保存在当前页面内存中；发送时原始文件及元数据会交给模型供应商。" } else { "Images stay in this page's memory; sending shares the original files and metadata with the model provider." }}</p>
                <div class="tools"><label>{move || if state.chinese.get() { "添加图片 (PNG/JPEG/WebP/GIF)" } else { "Add image (PNG/JPEG/WebP/GIF)" }}<input type="file" accept="image/png,image/jpeg,image/webp,image/gif" disabled=move || state.pending.get() || state.image_job.get().is_some() on:change=move |ev| choose_image(state, ev)/></label>{move || state.images.get().pending().into_iter().map(|(id, name)| { let remove_label = format!("Remove {name}"); view! { <div class="draft-attachment">{attachment_preview(state, id, name)}<button type="button" aria-label=remove_label disabled=move || state.pending.get() || state.image_job.get().is_some() on:click=move |_| { let tree = state.conversation.get_untracked(); state.images.update(|images| images.remove(&tree, id)); }>"×"</button></div> } }).collect_view()}</div>
                </details>
                {move || (!text_budget_ready(state)).then(|| view! { <button class="text-budget-confirm" type="button" disabled=move || state.pending.get() || state.budget_busy.get() on:click=move |_| { if state.budget_policy.get_untracked().is_none() { if let Some(doc) = web_sys::window().and_then(|window| window.document()) { for id in ["settings-drawer", "budget-settings"] { if let Some(element) = doc.get_element_by_id(id) { let _ = element.set_attribute("open", ""); } } } } else { approve_text_budget(state); } }>{move || { if let Some(policy) = state.budget_policy.get() { let model_id = state.model.get(); let model = state.catalog.with_value(|catalog| catalog.models.get(&model_id).map(|model| model.name.clone()).unwrap_or(model_id)); if state.chinese.get() { format!("确认 {model} 的单次上界 {} 微美元", policy.text) } else { format!("Confirm {model} bound: {} µUSD per request", policy.text) } } else if state.chinese.get() { "设置文本预算".to_owned() } else { "Set text budget".to_owned() } }}</button> })}
                <div class="tools quick-tools">{[
                  ("tool-search", "搜索", "Search"),
                  ("tool-ocr", "文档识别", "OCR"),
                  ("tool-image", "生成图片", "Imagine"),
                  ("tool-asr", "语音转写", "ASR"),
                  ("tool-realtime", "实时语音", "Live"),
                ].into_iter().map(|(target_id, zh_label, en_label)| {
                  view! {
                    <button type="button" class="quick-tool-pill" on:click=move |_| {
                      state.settings_tab.set("tools".into());
                      if let Some(doc) = web_sys::window().and_then(|w| w.document()) {
                        for id in ["settings-drawer", target_id] {
                          if let Some(el) = doc.get_element_by_id(id) {
                            let _ = el.set_attribute("open", "");
                          }
                        }
                      }
                    }>{move || if state.chinese.get() { zh_label } else { en_label }}</button>
                  }
                }).collect_view()}</div>
                <form on:submit=move |ev: web_sys::SubmitEvent| { ev.prevent_default(); send(state, false); }><textarea aria-label="Message" placeholder=move || if state.chinese.get() { "输入消息…" } else { "Write a message…" } prop:value=move || state.draft.get() on:input=move |ev| state.draft.set(event_target_value(&ev))></textarea><button class="primary" type="submit" disabled=move || state.pending.get() || state.image_job.get().is_some()>{move || if state.pending.get() { "…" } else if state.editing.get().is_some() { if state.chinese.get() { "创建分支" } else { "Create branch" } } else if state.chinese.get() { "发送" } else { "Send" }}</button></form>
              </main>
            </div>
        }
    }
    pub fn run() {
        mount_to_body(|| view! { <App/> });
    }
}
#[cfg(target_arch = "wasm32")]
fn main() {
    // The same Wasm module is initialized inside the archive worker.
    if web_sys::window().is_some() {
        web::run();
    }
}

#[cfg(target_arch = "wasm32")]
#[wasm_bindgen::prelude::wasm_bindgen]
pub fn worker_encrypt(bytes: &[u8], passphrase: String) -> Result<Vec<u8>, wasm_bindgen::JsValue> {
    let passphrase = zeroize::Zeroizing::new(passphrase);
    let bundle =
        chat_local::bundle::Bundle::decode(bytes).map_err(|_| wasm_bindgen::JsValue::NULL)?;
    let (id, encrypted) = chat_local::archive::encrypt_bundle(&bundle, &passphrase)
        .map_err(|_| wasm_bindgen::JsValue::NULL)?;
    let mut result = Vec::with_capacity(16 + encrypted.len());
    result.extend_from_slice(id.as_bytes());
    result.extend_from_slice(&encrypted);
    Ok(result)
}

#[cfg(target_arch = "wasm32")]
#[wasm_bindgen::prelude::wasm_bindgen]
pub fn worker_decrypt(
    bytes: &[u8],
    passphrase: String,
    id: &str,
) -> Result<Vec<u8>, wasm_bindgen::JsValue> {
    let passphrase = zeroize::Zeroizing::new(passphrase);
    let id = uuid::Uuid::parse_str(id).map_err(|_| wasm_bindgen::JsValue::NULL)?;
    let bundle = chat_local::archive::decrypt_conversation_bundle(id, bytes, &passphrase)
        .map_err(|_| wasm_bindgen::JsValue::NULL)?;
    Ok(bundle
        .encode()
        .map_err(|_| wasm_bindgen::JsValue::NULL)?
        .to_vec())
}

#[cfg(target_arch = "wasm32")]
#[wasm_bindgen::prelude::wasm_bindgen]
pub fn worker_encrypt_memory(
    bytes: &[u8],
    passphrase: String,
) -> Result<Vec<u8>, wasm_bindgen::JsValue> {
    let passphrase = zeroize::Zeroizing::new(passphrase);
    if bytes.len() < 16 {
        return Err(wasm_bindgen::JsValue::NULL);
    }
    let owner = uuid::Uuid::from_slice(&bytes[..16]).map_err(|_| wasm_bindgen::JsValue::NULL)?;
    let text = std::str::from_utf8(&bytes[16..]).map_err(|_| wasm_bindgen::JsValue::NULL)?;
    let memory = chat_core::memory::MemoryStore::from_json(owner, text)
        .map_err(|_| wasm_bindgen::JsValue::NULL)?;
    let (id, encrypted) = chat_local::archive::encrypt_memory(&memory, &passphrase)
        .map_err(|_| wasm_bindgen::JsValue::NULL)?;
    let mut result = Vec::with_capacity(16 + encrypted.len());
    result.extend_from_slice(id.as_bytes());
    result.extend_from_slice(&encrypted);
    Ok(result)
}

#[cfg(target_arch = "wasm32")]
#[wasm_bindgen::prelude::wasm_bindgen]
pub fn worker_decrypt_memory(
    bytes: &[u8],
    passphrase: String,
    id: &str,
) -> Result<Vec<u8>, wasm_bindgen::JsValue> {
    let passphrase = zeroize::Zeroizing::new(passphrase);
    let id = uuid::Uuid::parse_str(id).map_err(|_| wasm_bindgen::JsValue::NULL)?;
    let memory = chat_local::archive::decrypt_memory(id, bytes, &passphrase)
        .map_err(|_| wasm_bindgen::JsValue::NULL)?;
    let json = zeroize::Zeroizing::new(memory.to_json().map_err(|_| wasm_bindgen::JsValue::NULL)?);
    let mut data = Vec::with_capacity(16 + json.len());
    data.extend_from_slice(memory.owner().as_bytes());
    data.extend_from_slice(json.as_bytes());
    Ok(data)
}
