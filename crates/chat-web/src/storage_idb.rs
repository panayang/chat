//! Browser persistence (IndexedDB / localStorage), Web Worker archive crypto,
//! BYOK budget ledger, Dreaming scheduler, and WebRTC / Web Audio bridges.
use chat_core::Storage;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct LocalConvMeta {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) storage_mode: String,
    pub(crate) leaf_id: Option<String>,
    pub(crate) updated_unix: u64,
}

impl LocalConvMeta {
    pub(crate) fn storage_enum(&self) -> Storage {
        match self.storage_mode.as_str() {
            "synced" => Storage::Synced,
            "temporary" => Storage::Temporary,
            _ => Storage::Local,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub(crate) struct LedgerSnapshot {
    #[serde(default)]
    pub(crate) spent: i64,
    #[serde(default)]
    pub(crate) reserved: i64,
    #[serde(default)]
    pub(crate) limit: Option<i64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub(crate) struct SavedFileInfo {
    pub(crate) id: String,
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) created: i64,
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn storage_get(key: &str) -> Option<String> {
    web_sys::window()?
        .local_storage()
        .ok()??
        .get_item(key)
        .ok()?
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn storage_set(key: &str, value: &str) -> bool {
    web_sys::window()
        .and_then(|w| w.local_storage().ok().flatten())
        .is_some_and(|s| s.set_item(key, value).is_ok())
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn now_unix() -> u64 {
    (js_sys::Date::now() / 1000.0).max(0.0) as u64
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn storage_str(storage: Storage) -> &'static str {
    match storage {
        Storage::Synced => "synced",
        Storage::Local => "local",
        Storage::Temporary => "temporary",
    }
}

#[cfg(target_arch = "wasm32")]
mod wasm_bridge {
    use super::*;
    use chat_providers::{Error, browser::SynthesizedAudio};
    use js_sys::{Array, Uint8Array};
    use wasm_bindgen::{JsCast, JsValue, prelude::wasm_bindgen};
    use wasm_bindgen_futures::JsFuture;

    #[wasm_bindgen(inline_js = r#"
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
function sameOriginUrl(name) {
    const url = new URL(name, document.baseURI);
    if (url.origin !== location.origin) throw new Error('origin');
    return url.href;
}
let ledgerMod, convMod, snapMod, memMod, dreamMod;
const ledger = () => (ledgerMod ||= import(sameOriginUrl('byok-ledger.js')));
const convs = () => (convMod ||= import(sameOriginUrl('local-conversations.js')));
const snaps = () => (snapMod ||= import(sameOriginUrl('local-snapshots.js')));
const mems = () => (memMod ||= import(sameOriginUrl('local-memory.js')));
const dreams = () => (dreamMod ||= import(sameOriginUrl('dreaming.js')));

export async function localSave(name, url) { await (await snaps()).save(name, url); }
export async function localList() { return await (await snaps()).list(); }
export async function localLoad(id) { return await (await snaps()).load(id); }
export async function localRemove(id) { await (await snaps()).remove(id); }

export async function memorySave(name, url) { await (await mems()).save(name, url); }
export async function memoryList() { return await (await mems()).list(); }
export async function memoryLoad(id) { return await (await mems()).load(id); }
export async function memoryRemove(id) { await (await mems()).remove(id); }

export async function convSave(id, title, storageMode, leafId, conversationJson, updatedUnix) {
    return JSON.stringify(await (await convs()).saveConversation(id, title, storageMode, leafId, conversationJson, updatedUnix));
}
export async function convList() { return await (await convs()).listConversations(); }
export async function convLoad(id) { return await (await convs()).loadConversation(id); }
export async function convDelete(id) { await (await convs()).deleteConversation(id); }
export async function settingSave(key, value) { await (await convs()).saveSetting(key, value); }
export async function settingsLoadAll() { return JSON.stringify(await (await convs()).loadAllSettings()); }

export async function dreamConfigure(owner, interval) { return (await dreams()).configure(owner, interval); }
export async function dreamClaim(owner) { return (await dreams()).claim(owner); }
export async function dreamComplete(owner, run, snapshot, bytes) { return (await dreams()).complete(owner, run, snapshot, bytes); }
export async function dreamNotSent(owner, run) { return (await dreams()).notSent(owner, run); }
export async function dreamRelease(owner) { (await dreams()).release(owner); }
export async function dreamInspect(owner) { return (await dreams()).inspect(owner); }
export async function dreamReconcile(owner) { return (await dreams()).reconcile(owner); }
export async function dreamLatest(owner) { return (await dreams()).latest(owner); }
export async function dreamDisable(owner) { return (await dreams()).disable(owner); }
export async function dreamList() { return (await dreams()).list(); }

export async function budgetInspect() { return JSON.stringify(await (await ledger()).inspect()); }
export async function budgetSetLimit(limitMicrousd) {
    return JSON.stringify(await (await ledger()).setLimit(limitMicrousd < 0 ? null : limitMicrousd));
}
export async function budgetCheckAllowed(estimated) {
    return Boolean(await (await ledger()).checkAllowed(estimated));
}
export async function budgetRecordSpend(id, task, actual) {
    return JSON.stringify(await (await ledger()).recordSpend(id, task, actual));
}
export async function budgetConfigure(limit, text, summary) { await (await ledger()).configure(limit, text, summary); }
export async function budgetConfigureTool(task, maximum) { await (await ledger()).configureTool(task, maximum); }
const cancelledBudgetJobs = new Set();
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

let realtimeJob = null;
export function realtimeStop(id) { if (realtimeJob?.id === id) realtimeJob.stop(); }
export function realtimeMute(id, muted) {
    if (realtimeJob?.id === id && realtimeJob.stream) {
        for (const track of realtimeJob.stream.getAudioTracks()) track.enabled = !muted;
    }
}
export function realtimeInterrupt(id) {
    const j = realtimeJob;
    if (j?.id === id && j.channel?.readyState === 'open') {
        j.channel.send(JSON.stringify({ type: 'response.cancel' }));
        j.channel.send(JSON.stringify({ type: 'output_audio_buffer.clear' }));
    }
}
export async function realtimeStartWebRtc(id, secretUrl, callsUrl, key, sessionJson, directMultipart, callback) {
  if (realtimeJob || !globalThis.isSecureContext || !navigator.mediaDevices?.getUserMedia) throw Error('unavailable');
  const controller = new AbortController(); let resolveStop;
  const stopped = new Promise(resolve => resolveStop = resolve);
  const job = { id, controller, stream: null, pc: null, channel: null, done: false, timer: null,
    stop() {
      if (this.done) return; this.done = true; clearTimeout(this.timer); controller.abort();
      this.stream?.getTracks().forEach(t => t.stop()); this.channel?.close(); this.pc?.close();
      const audio = document.getElementById('chat-realtime-audio');
      if (audio) { audio.pause(); audio.srcObject = null; }
      if (realtimeJob === this) realtimeJob = null;
      resolveStop();
    }
  };
  realtimeJob = job;
  const ensure = () => { if (job.done) throw Error('stopped'); };
  const fetchText = async (url, init, max) => {
    const response = await fetch(url, { ...init, signal: controller.signal, mode: 'cors', credentials: 'omit', cache: 'no-store', redirect: 'error', referrerPolicy: 'no-referrer' });
    if (!response.ok || !response.body) throw Error('request failed');
    const reader = response.body.getReader(); let chunks = [], total = 0;
    for (;;) {
      const { done, value } = await reader.read(); if (done) break;
      total += value.byteLength;
      if (total > max) { await reader.cancel(); throw Error('response too large'); }
      chunks.push(value);
    }
    const bytes = new Uint8Array(total); let offset = 0;
    for (const c of chunks) { bytes.set(c, offset); offset += c.byteLength; }
    return new TextDecoder('utf-8', { fatal: true }).decode(bytes);
  };
  try {
    job.timer = setTimeout(() => job.stop(), 180000);
    const stream = await navigator.mediaDevices.getUserMedia({ audio: true });
    if (job.done) { stream.getTracks().forEach(t => t.stop()); throw Error('stopped'); }
    job.stream = stream;
    const pc = new RTCPeerConnection(); job.pc = pc;
    pc.ontrack = event => {
      const audio = document.getElementById('chat-realtime-audio');
      if (audio && event.streams[0] && !job.done) { audio.srcObject = event.streams[0]; audio.play().catch(() => {}); }
    };
    pc.onconnectionstatechange = () => { if (['failed', 'closed', 'disconnected'].includes(pc.connectionState)) job.stop(); };
    for (const track of stream.getAudioTracks()) pc.addTrack(track, stream);
    const channel = pc.createDataChannel('oai-events'); job.channel = channel;
    channel.onmessage = event => {
      if (job.done || typeof event.data !== 'string' || event.data.length > 262144) return;
      try {
        const msg = JSON.parse(event.data);
        if ((msg.type === 'response.output_audio_transcript.delta' || msg.type === 'response.audio_transcript.delta') && typeof msg.delta === 'string') {
          callback(msg.delta.slice(0, 4096));
        } else if (msg.type === 'conversation.item.input_audio_transcription.completed' && typeof msg.transcript === 'string') {
          callback('\n[You] ' + msg.transcript.slice(0, 4096) + '\n');
        } else if (msg.type === 'error') { job.stop(); }
      } catch (_) {}
    };
    const offer = await pc.createOffer(); ensure();
    await pc.setLocalDescription(offer); ensure();
    let answer;
    if (directMultipart) {
      const form = new FormData();
      form.append('sdp', new Blob([offer.sdp], { type: 'application/sdp' }), 'offer.sdp');
      form.append('session', sessionJson);
      answer = await fetchText(callsUrl, { method: 'POST', headers: { Authorization: `Bearer ${key}` }, body: form }, 1024 * 1024);
    } else {
      const secret = JSON.parse(await fetchText(secretUrl, {
        method: 'POST',
        headers: { Authorization: `Bearer ${key}`, 'Content-Type': 'application/json' },
        body: sessionJson,
      }, 65536));
      ensure();
      const token = secret.value || secret.client_secret?.value;
      if (typeof token !== 'string' || !token) throw Error('invalid secret');
      answer = await fetchText(callsUrl, {
        method: 'POST',
        headers: { Authorization: `Bearer ${token}`, 'Content-Type': 'application/sdp' },
        body: offer.sdp,
      }, 1024 * 1024);
    }
    ensure();
    await pc.setRemoteDescription({ type: 'answer', sdp: answer });
    ensure();
    callback('');
    await stopped;
  } finally { job.stop(); }
}

export async function copyClipboard(text) {
    if (navigator.clipboard?.writeText) { await navigator.clipboard.writeText(text); return; }
    throw new Error('clipboard unavailable');
}

export function triggerDownload(filename, url) {
    const a = document.createElement('a');
    a.href = url;
    a.download = filename;
    a.rel = 'noopener';
    document.body.appendChild(a);
    a.click();
    a.remove();
}

export async function uploadServerAsr(token, meta, audioBytes) {
    const metaBytes = new TextEncoder().encode(meta);
    const body = new Uint8Array(12 + metaBytes.length + audioBytes.length);
    body.set(new TextEncoder().encode('CHATASR1'));
    new DataView(body.buffer).setUint32(8, metaBytes.length, true);
    body.set(metaBytes, 12);
    body.set(audioBytes, 12 + metaBytes.length);
    const resp = await fetch('/api/audio/transcriptions', {
        method: 'POST',
        headers: { Authorization: `Bearer ${token}`, 'Content-Type': 'application/octet-stream' },
        body,
        mode: 'same-origin', credentials: 'omit', cache: 'no-store', redirect: 'error', referrerPolicy: 'no-referrer'
    });
    if (!resp.ok) throw new Error('asr request failed');
    return await resp.text();
}
"#)]
    extern "C" {
        #[wasm_bindgen(catch, js_name = runArchiveWorker)]
        pub(crate) async fn run_archive_worker(
            operation: &str,
            bytes: Uint8Array,
            passphrase: &str,
            id: &str,
        ) -> Result<JsValue, JsValue>;
        #[wasm_bindgen(js_name = cancelArchiveWorker)]
        pub(crate) fn cancel_archive_worker();

        #[wasm_bindgen(catch, js_name = localSave)]
        pub(crate) async fn local_save(name: &str, url: &str) -> Result<(), JsValue>;
        #[wasm_bindgen(catch, js_name = localList)]
        pub(crate) async fn local_list() -> Result<String, JsValue>;
        #[wasm_bindgen(catch, js_name = localLoad)]
        pub(crate) async fn local_load(id: &str) -> Result<web_sys::File, JsValue>;
        #[wasm_bindgen(catch, js_name = localRemove)]
        pub(crate) async fn local_remove(id: &str) -> Result<(), JsValue>;

        #[wasm_bindgen(catch, js_name = memorySave)]
        pub(crate) async fn memory_save(name: &str, url: &str) -> Result<(), JsValue>;
        #[wasm_bindgen(catch, js_name = memoryList)]
        pub(crate) async fn memory_list() -> Result<String, JsValue>;
        #[wasm_bindgen(catch, js_name = memoryLoad)]
        pub(crate) async fn memory_load(id: &str) -> Result<web_sys::File, JsValue>;
        #[wasm_bindgen(catch, js_name = memoryRemove)]
        pub(crate) async fn memory_remove(id: &str) -> Result<(), JsValue>;

        #[wasm_bindgen(catch, js_name = convSave)]
        pub(crate) async fn conv_save(
            id: &str,
            title: &str,
            storage_mode: &str,
            leaf_id: Option<&str>,
            conversation_json: &str,
            updated_unix: f64,
        ) -> Result<String, JsValue>;
        #[wasm_bindgen(catch, js_name = convList)]
        pub(crate) async fn conv_list() -> Result<String, JsValue>;
        #[wasm_bindgen(catch, js_name = convLoad)]
        pub(crate) async fn conv_load(id: &str) -> Result<String, JsValue>;
        #[wasm_bindgen(catch, js_name = convDelete)]
        pub(crate) async fn conv_delete(id: &str) -> Result<(), JsValue>;
        #[wasm_bindgen(catch, js_name = settingSave)]
        pub(crate) async fn setting_save(key: &str, value: &str) -> Result<(), JsValue>;
        #[wasm_bindgen(catch, js_name = settingsLoadAll)]
        pub(crate) async fn settings_load_all() -> Result<String, JsValue>;

        #[wasm_bindgen(catch, js_name = dreamConfigure)]
        pub(crate) async fn dream_configure(owner: &str, interval: f64) -> Result<String, JsValue>;
        #[wasm_bindgen(catch, js_name = dreamClaim)]
        pub(crate) async fn dream_claim(owner: &str) -> Result<String, JsValue>;
        #[wasm_bindgen(catch, js_name = dreamComplete)]
        pub(crate) async fn dream_complete(
            owner: &str,
            run: &str,
            snapshot: &str,
            bytes: Uint8Array,
        ) -> Result<(), JsValue>;
        #[wasm_bindgen(catch, js_name = dreamNotSent)]
        pub(crate) async fn dream_not_sent(owner: &str, run: &str) -> Result<(), JsValue>;
        #[wasm_bindgen(catch, js_name = dreamRelease)]
        pub(crate) async fn dream_release(owner: &str) -> Result<(), JsValue>;
        #[wasm_bindgen(catch, js_name = dreamInspect)]
        pub(crate) async fn dream_inspect(owner: &str) -> Result<String, JsValue>;
        #[wasm_bindgen(catch, js_name = dreamReconcile)]
        pub(crate) async fn dream_reconcile(owner: &str) -> Result<(), JsValue>;
        #[wasm_bindgen(catch, js_name = dreamLatest)]
        pub(crate) async fn dream_latest(owner: &str) -> Result<web_sys::File, JsValue>;
        #[wasm_bindgen(catch, js_name = dreamDisable)]
        pub(crate) async fn dream_disable(owner: &str) -> Result<(), JsValue>;
        #[wasm_bindgen(catch, js_name = dreamList)]
        pub(crate) async fn dream_list() -> Result<String, JsValue>;

        #[wasm_bindgen(catch, js_name = budgetInspect)]
        pub(crate) async fn budget_inspect() -> Result<String, JsValue>;
        #[wasm_bindgen(catch, js_name = budgetSetLimit)]
        pub(crate) async fn budget_set_limit(limit_microusd: f64) -> Result<String, JsValue>;
        #[wasm_bindgen(catch, js_name = budgetCheckAllowed)]
        pub(crate) async fn budget_check_allowed(estimated: f64) -> Result<bool, JsValue>;
        #[wasm_bindgen(catch, js_name = budgetRecordSpend)]
        pub(crate) async fn budget_record_spend(
            id: &str,
            task: &str,
            actual: f64,
        ) -> Result<String, JsValue>;

        #[wasm_bindgen(catch, js_name = realtimeStartWebRtc)]
        pub(crate) async fn realtime_start_webrtc(
            id: &str,
            secret_url: &str,
            calls_url: &str,
            key: &str,
            session_json: &str,
            direct_multipart: bool,
            callback: &wasm_bindgen::closure::Closure<dyn FnMut(String)>,
        ) -> Result<(), JsValue>;
        #[wasm_bindgen(js_name = realtimeStop)]
        pub(crate) fn realtime_stop(id: &str);
        #[wasm_bindgen(js_name = realtimeMute)]
        pub(crate) fn realtime_mute(id: &str, muted: bool);
        #[wasm_bindgen(js_name = realtimeInterrupt)]
        pub(crate) fn realtime_interrupt(id: &str);

        #[wasm_bindgen(catch, js_name = copyClipboard)]
        pub(crate) async fn copy_clipboard(text: &str) -> Result<(), JsValue>;
        #[wasm_bindgen(js_name = triggerDownload)]
        pub(crate) fn trigger_download(filename: &str, url: &str);
        #[wasm_bindgen(catch, js_name = uploadServerAsr)]
        pub(crate) async fn upload_server_asr(token: &str, meta: &str, audio: Uint8Array) -> Result<String, JsValue>;
    }

    pub(crate) fn bytes_to_blob_url(bytes: &[u8], mime_type: &str) -> Result<String, Error> {
        let array = Uint8Array::from(bytes);
        let parts = Array::new();
        parts.push(&array);
        let options = web_sys::BlobPropertyBag::new();
        options.set_type(mime_type);
        let blob = web_sys::Blob::new_with_u8_array_sequence_and_options(&parts, &options)
            .map_err(|_| Error::InvalidResponse)?;
        web_sys::Url::create_object_url_with_blob(&blob).map_err(|_| Error::InvalidResponse)
    }

    pub(crate) fn synthesized_audio_url(audio: SynthesizedAudio) -> Result<String, Error> {
        match audio {
            SynthesizedAudio::Pcm16(pcm) => {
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
                wav.extend_from_slice(&pcm);
                bytes_to_blob_url(&wav, "audio/wav")
            }
            SynthesizedAudio::Encoded { mime_type, bytes } => {
                if bytes.is_empty() {
                    return Err(Error::InvalidResponse);
                }
                bytes_to_blob_url(&bytes, &mime_type)
            }
        }
    }

    pub(crate) async fn read_file_bytes(
        file: &web_sys::File,
        max_bytes: usize,
    ) -> Result<Vec<u8>, &'static str> {
        let size = file.size();
        if size < 0.0 || size > max_bytes as f64 {
            return Err("File too large");
        }
        let buf = JsFuture::from(file.array_buffer())
            .await
            .map_err(|_| "Cannot read file")?;
        let arr = Uint8Array::new(&buf);
        let bytes = arr.to_vec();
        arr.fill(0, 0, arr.length());
        if bytes.len() > max_bytes {
            return Err("File too large");
        }
        Ok(bytes)
    }

    pub(crate) fn encode_base64(bytes: &[u8]) -> String {
        data_encoding::BASE64.encode(bytes)
    }

    pub(crate) fn decode_base64(text: &str) -> Result<Vec<u8>, ()> {
        data_encoding::BASE64
            .decode(text.trim().as_bytes())
            .map_err(|_| ())
    }

    pub(crate) fn parse_meta_list(raw: &str) -> Vec<LocalConvMeta> {
        serde_json::from_str::<Vec<LocalConvMeta>>(raw).unwrap_or_default()
    }

    pub(crate) fn parse_ledger_snapshot(raw: &str) -> LedgerSnapshot {
        serde_json::from_str::<LedgerSnapshot>(raw).unwrap_or_default()
    }
}

#[cfg(target_arch = "wasm32")]
pub(crate) use wasm_bridge::*;

#[allow(dead_code)]
pub(crate) fn dummy_uuid_for_tests(s: &str) -> Option<Uuid> {
    Uuid::parse_str(s).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ledger_and_conversation_meta() {
        let meta: Vec<LocalConvMeta> = serde_json::from_str(
            r#"[{"id":"11111111-1111-1111-1111-111111111111","title":"Hello","storage_mode":"local","leaf_id":null,"updated_unix":100}]"#,
        )
        .unwrap();
        assert_eq!(meta.len(), 1);
        assert_eq!(meta[0].storage_enum(), Storage::Local);

        let snap: LedgerSnapshot =
            serde_json::from_str(r#"{"spent":4200,"reserved":0,"limit":null}"#).unwrap();
        assert_eq!(snap.spent, 4200);
        assert_eq!(snap.limit, None);
    }
}
