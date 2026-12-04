//! Explicit BYOK transcription of a user-selected audio file.
use super::{Capability, Catalog, Chat, Message as AppMessage};
use chat_providers::deepseek_tools::DeepSeekTools;
use iced::{
    Element, Length, Task,
    widget::{button, column, pick_list, row, scrollable, text, text_input},
};
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use uuid::Uuid;
use zeroize::Zeroizing;

const MAX_FILE: usize = 8 * 1024 * 1024;
const MAX_DRAFT: usize = 1024 * 1024;

#[derive(Clone)]
pub enum Message {
    Toggle,
    Model(String),
    RefreshServer,
    ServerLoaded(Uuid, Uuid, Result<Vec<chat_client::AsrQuote>, String>),
    ServerUsage(String),
    Key(String),
    Choose,
    Chosen(Uuid, Option<PathBuf>),
    Prepared(Uuid, Result<Prepared, String>),
    Budget(super::tool_budget::Message),
    Run,
    Cancel,
    Record,
    StopRecording,
    RecordingCompleted(Uuid, Result<Arc<crate::capture::Audio>, String>),
    Preview,
    StopPreview,
    PreviewCompleted(Uuid, Result<(), String>),
    Completed(Uuid, Result<Transcript, String>),
    Insert,
}
#[derive(Clone)]
pub struct Transcript {
    text: String,
    duration_ms: u64,
}
#[derive(Clone)]
pub struct Prepared {
    name: String,
    bytes: Arc<Zeroizing<Vec<u8>>>,
    digest: [u8; 32],
}
pub struct State {
    pub open: bool,
    model: Option<String>,
    key: Zeroizing<String>,
    path: Option<PathBuf>,
    choosing: Option<Uuid>,
    task: Option<(Uuid, iced::task::Handle)>,
    result: Option<Transcript>,
    recording: Option<(Uuid, Arc<AtomicBool>)>,
    audio: Option<Arc<crate::capture::Audio>>,
    playback: Option<(Uuid, Arc<AtomicBool>)>,
    loading: Option<Uuid>,
    prepared: Option<Prepared>,
    budget: super::tool_budget::State,
    server_quotes: Vec<chat_client::AsrQuote>,
    server_session: Option<Uuid>,
    server_loading: Option<Uuid>,
    server_usage: Option<String>,
}
impl State {
    pub fn new(catalog: &Catalog) -> Self {
        Self {
            open: false,
            model: default_model(catalog),
            key: Zeroizing::new(String::new()),
            path: None,
            choosing: None,
            task: None,
            result: None,
            recording: None,
            audio: None,
            playback: None,
            loading: None,
            prepared: None,
            budget: super::tool_budget::State::default(),
            server_quotes: Vec::new(),
            server_session: None,
            server_loading: None,
            server_usage: None,
        }
    }
    pub fn reset_for_catalog(&mut self, catalog: &Catalog) {
        self.clear_chat();
        self.key.clear();
        self.model = default_model(catalog);
    }
    pub fn clear_chat(&mut self) {
        self.cancel();
        self.path = None;
        self.result = None;
        self.choosing = None;
        self.stop_audio();
        self.audio = None;
        self.loading = None;
        self.prepared = None;
        self.budget.clear_approval();
        self.server_quotes.clear();
        self.server_session = None;
        self.server_loading = None;
        self.server_usage = None;
    }
    fn cancel(&mut self) {
        if let Some((_, handle)) = self.task.take() {
            handle.abort();
        }
    }
    fn stop_audio(&mut self) {
        if let Some((_, stop)) = self.recording.take() {
            stop.store(true, Ordering::Release);
        }
        if let Some((_, stop)) = self.playback.take() {
            stop.store(true, Ordering::Release);
        }
    }
}
impl Drop for State {
    fn drop(&mut self) {
        self.cancel();
        self.stop_audio();
    }
}
fn supports_byok_asr(m: &chat_core::Model) -> bool {
    chat_providers::openai_transcription::supports_model(m)
        || chat_providers::openai_realtime::supports_transcription_model(m)
        || (m.provider == "deepseek" && chat_providers::supports(m, Capability::Asr))
}

fn default_model(catalog: &Catalog) -> Option<String> {
    if let Some(route) = catalog.routes.get("transcription") {
        return Some(route.model.clone()).filter(|id| {
            catalog
                .models
                .get(id)
                .is_some_and(supports_byok_asr)
        });
    }
    catalog
        .by_capability(Capability::Asr)
        .find(|(_, m)| supports_byok_asr(m))
        .map(|(id, _)| id.to_owned())
}
fn prepare(bytes: Vec<u8>) -> Result<Prepared, String> {
    use sha2::{Digest, Sha256};
    let bytes = Zeroizing::new(bytes);
    let kind = chat_providers::audio::validate_asr(&bytes)
        .map_err(|_| "音频格式无效或超限 / Invalid or oversized audio")?;
    let name = match kind {
        chat_providers::audio::Kind::Wav => "audio.wav",
        chat_providers::audio::Kind::OggOpus => "audio.ogg",
    }
    .to_owned();
    let digest: [u8; 32] = Sha256::digest(bytes.as_slice()).into();
    Ok(Prepared {
        name,
        bytes: Arc::new(bytes),
        digest,
    })
}
fn budget_fingerprint(chat: &Chat) -> Option<[u8; 32]> {
    use sha2::{Digest, Sha256};
    let state = &chat.asr;
    let (limit, maximum) = state.budget.settings()?;
    let audio = state.prepared.as_ref()?;
    let mut hash = Sha256::new();
    if chat.connection == super::ConnectionChoice::LocalServer {
        let session = chat.sync_session.as_ref()?;
        let quote = server_quote(chat)?;
        if maximum < quote.reservation_microusd {
            return None;
        }
        let data = serde_json::json!({"task":"server_asr","session":session.id,"usage":quote.usage,"model":quote.model_id,"quote":quote.quote_id,"reservation":quote.reservation_microusd,"digest":audio.digest,"bytes":audio.bytes.len(),"limit":limit,"maximum":maximum});
        hash.update(serde_json::to_vec(&data).ok()?);
    } else {
        let model_key = state.model.as_ref()?;
        let model = chat.catalog.models.get(model_key)?;
        if state.key.trim().is_empty() || !supports_byok_asr(model) {
            return None;
        }
        let data = serde_json::json!({"task":"asr","model":model_key,"provider":model.provider,"protocol":model.protocol,"endpoint":model.endpoint,"digest":audio.digest,"bytes":audio.bytes.len(),"limit":limit,"maximum":maximum});
        hash.update(serde_json::to_vec(&data).ok()?);
        hash.update(state.key.as_bytes());
    }
    Some(hash.finalize().into())
}
fn server_quote(chat: &Chat) -> Option<&chat_client::AsrQuote> {
    let state = &chat.asr;
    if state.server_session != Some(chat.sync_session.as_ref()?.id) {
        return None;
    }
    let usage = state.server_usage.as_ref()?;
    state
        .server_quotes
        .iter()
        .find(|quote| &quote.usage == usage)
}
enum Source {
    File(PathBuf),
    Recording(Arc<crate::capture::Audio>),
}
fn prepare_task(id: Uuid, source: Source) -> Task<AppMessage> {
    Task::perform(
        async move {
            tokio::task::spawn_blocking(move || {
                let bytes = match source {
                    Source::File(path) => crate::tool_file::read_file(&path, MAX_FILE)?.1,
                    Source::Recording(audio) => audio.wav()?,
                };
                prepare(bytes)
            })
            .await
            .map_err(|_| "音频读取失败 / Audio preparation failed".to_owned())?
        },
        move |result| AppMessage::Asr(Message::Prepared(id, result)),
    )
}
pub fn update(chat: &mut Chat, message: Message) -> Task<AppMessage> {
    match message {
        Message::Budget(event) if chat.asr.task.is_none() && chat.asr.loading.is_none() => {
            let fingerprint = budget_fingerprint(chat);
            return super::tool_budget::update(
                &mut chat.asr.budget,
                event,
                "asr",
                fingerprint,
                &mut chat.status,
            )
            .map(|event| AppMessage::Asr(Message::Budget(event)));
        }
        Message::Toggle => {
            if chat.asr.open {
                chat.asr.clear_chat();
            }
            chat.asr.open = !chat.asr.open;
        }
        Message::RefreshServer if chat.asr.task.is_none() && chat.asr.server_loading.is_none() => {
            let Some(session) = chat.sync_session.clone() else {
                chat.status = "请先登录服务器 / Sign in to the server first".into();
                return Task::none();
            };
            let id = Uuid::new_v4();
            chat.asr.server_loading = Some(id);
            chat.asr.server_quotes.clear();
            chat.asr.server_session = None;
            chat.asr.budget.clear_approval();
            let session_id = session.id;
            return Task::perform(
                async move {
                    super::server_connection::client()
                        .map_err(str::to_owned)?
                        .asr_usages(&session.token)
                        .await
                },
                move |result| AppMessage::Asr(Message::ServerLoaded(id, session_id, result)),
            );
        }
        Message::ServerLoaded(id, session_id, result) if chat.asr.server_loading == Some(id) => {
            chat.asr.server_loading = None;
            if chat.sync_session.as_ref().map(|session| session.id) != Some(session_id) {
                return Task::none();
            }
            match result {
                Ok(quotes) => {
                    if !quotes
                        .iter()
                        .any(|q| Some(&q.usage) == chat.asr.server_usage.as_ref())
                    {
                        chat.asr.server_usage = quotes
                            .iter()
                            .find(|q| q.usage == "transcription")
                            .or_else(|| quotes.first())
                            .map(|q| q.usage.clone());
                    }
                    chat.asr.server_quotes = quotes;
                    chat.asr.server_session = Some(session_id);
                    chat.status =
                        "服务器转写用途已更新 / Server transcription routes refreshed".into();
                }
                Err(error) => {
                    chat.status =
                        format!("获取转写用途失败 / Could not load transcription routes: {error}")
                }
            }
        }
        Message::ServerUsage(usage) if chat.asr.task.is_none() => {
            if chat.asr.server_quotes.iter().any(|q| q.usage == usage) {
                chat.asr.server_usage = Some(usage);
                chat.asr.budget.clear_approval();
            }
        }
        Message::Model(id) if chat.asr.task.is_none() => {
            if chat.asr.model.as_ref() != Some(&id) {
                chat.asr.key.clear();
            }
            chat.asr.model = Some(id);
        }
        Message::Key(value) if chat.asr.task.is_none() => chat.asr.key = Zeroizing::new(value),
        Message::Choose
            if chat.asr.task.is_none()
                && chat.asr.choosing.is_none()
                && chat.asr.loading.is_none()
                && chat.asr.recording.is_none() =>
        {
            let id = Uuid::new_v4();
            chat.asr.choosing = Some(id);
            return Task::perform(
                async {
                    rfd::AsyncFileDialog::new()
                        .add_filter("Audio (WAV or Ogg Opus)", &["wav", "ogg", "opus"])
                        .pick_file()
                        .await
                        .map(|file| file.path().to_owned())
                },
                move |path| AppMessage::Asr(Message::Chosen(id, path)),
            );
        }
        Message::Chosen(id, path) if chat.asr.choosing == Some(id) => {
            chat.asr.choosing = None;
            if let Some(path) = path {
                chat.asr.stop_audio();
                chat.asr.audio = None;
                chat.asr.path = Some(path.clone());
                chat.asr.result = None;
                chat.asr.prepared = None;
                chat.asr.budget.clear_approval();
                chat.asr.loading = Some(id);
                chat.status = "正在读取音频快照 / Preparing an audio snapshot".into();
                return prepare_task(id, Source::File(path));
            }
        }
        Message::Prepared(id, result) if chat.asr.loading == Some(id) => {
            chat.asr.loading = None;
            match result {
                Ok(audio) => {
                    chat.asr.prepared = Some(audio);
                    chat.status="音频快照已加载；请核实转写费用 / Audio snapshot ready; verify transcription cost".into();
                }
                Err(error) => {
                    chat.asr.prepared = None;
                    chat.status = error;
                }
            }
        }
        Message::Record
            if chat.asr.task.is_none()
                && chat.asr.choosing.is_none()
                && chat.asr.loading.is_none()
                && chat.asr.recording.is_none() =>
        {
            chat.asr.stop_audio();
            chat.asr.audio = None;
            chat.asr.prepared = None;
            chat.asr.budget.clear_approval();
            chat.asr.path = None;
            chat.asr.result = None;
            let id = Uuid::new_v4();
            let stop = Arc::new(AtomicBool::new(false));
            let worker_stop = stop.clone();
            chat.asr.recording = Some((id, stop));
            chat.status =
                "正在启动麦克风；停止后可试听 / Starting microphone; preview after stopping".into();
            return Task::perform(
                async move {
                    tokio::task::spawn_blocking(move || crate::capture::record(worker_stop))
                        .await
                        .map_err(|_| "录音线程失败 / Recording worker failed".to_owned())?
                        .map(Arc::new)
                },
                move |result| AppMessage::Asr(Message::RecordingCompleted(id, result)),
            );
        }
        Message::StopRecording => {
            if let Some((_, stop)) = &chat.asr.recording {
                stop.store(true, Ordering::Release);
                chat.status = "正在结束录音 / Stopping recording".into();
            }
        }
        Message::RecordingCompleted(id, result)
            if chat
                .asr
                .recording
                .as_ref()
                .is_some_and(|(current, _)| *current == id) =>
        {
            chat.asr.recording = None;
            match result {
                Ok(audio) => {
                    chat.asr.audio = Some(audio.clone());
                    let preparation_id = Uuid::new_v4();
                    chat.asr.loading = Some(preparation_id);
                    chat.status = "正在准备录音快照 / Preparing a recording snapshot".into();
                    return prepare_task(preparation_id, Source::Recording(audio));
                }
                Err(error) => chat.status = error,
            }
        }
        Message::Preview if chat.asr.recording.is_none() && chat.asr.playback.is_none() => {
            if let Some(audio) = chat.asr.audio.clone() {
                let id = Uuid::new_v4();
                let stop = Arc::new(AtomicBool::new(false));
                let worker_stop = stop.clone();
                chat.asr.playback = Some((id, stop));
                return Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            crate::capture::play(audio, worker_stop)
                        })
                        .await
                        .map_err(|_| "试听线程失败 / Preview worker failed".to_owned())?
                    },
                    move |result| AppMessage::Asr(Message::PreviewCompleted(id, result)),
                );
            }
        }
        Message::StopPreview => {
            if let Some((_, stop)) = chat.asr.playback.take() {
                stop.store(true, Ordering::Release);
            }
        }
        Message::PreviewCompleted(id, result)
            if chat
                .asr
                .playback
                .as_ref()
                .is_some_and(|(current, _)| *current == id) =>
        {
            chat.asr.playback = None;
            chat.status = result
                .err()
                .unwrap_or_else(|| "试听完成 / Preview complete".into());
        }
        Message::Run
            if chat.asr.task.is_none()
                && chat.asr.choosing.is_none()
                && chat.asr.loading.is_none()
                && chat.asr.recording.is_none() =>
        {
            let Some(audio) = chat.asr.prepared.clone() else {
                chat.status = "请先准备有效音频 / Prepare valid audio first".into();
                return Task::none();
            };
            if chat.connection == super::ConnectionChoice::LocalServer {
                let (Some(session), Some(quote)) =
                    (chat.sync_session.clone(), server_quote(chat).cloned())
                else {
                    chat.status = "请先登录并刷新服务器转写用途 / Sign in and refresh server transcription routes".into();
                    return Task::none();
                };
                let fingerprint = budget_fingerprint(chat);
                let (limit, maximum) = match chat.asr.budget.consume(fingerprint) {
                    Ok(values) => values,
                    Err(error) => {
                        chat.status = error.into();
                        return Task::none();
                    }
                };
                let id = Uuid::new_v4();
                let format = if audio.name.ends_with(".ogg") {
                    "ogg"
                } else {
                    "wav"
                }
                .to_owned();
                chat.asr.result = None;
                chat.status = format!(
                    "正在上传转写；服务器预留 {} µUSD / Transcribing; server reserves {} µUSD",
                    quote.reservation_microusd, quote.reservation_microusd
                );
                let (task, handle) = Task::perform(
                    async move {
                        let client = super::server_connection::client().map_err(str::to_owned)?;
                        let _lease = super::tool_budget::reserve("asr", id, limit, maximum).await?;
                        let result = client
                            .transcribe(
                                &session.token,
                                id,
                                Zeroizing::new(audio.bytes.as_slice().to_vec()),
                                &chat_client::AsrOptions {
                                    format,
                                    ..Default::default()
                                },
                                &quote,
                            )
                            .await?;
                        Ok(Transcript {
                            text: result.text,
                            duration_ms: result.duration_ms.unwrap_or(0),
                        })
                    },
                    move |result| AppMessage::Asr(Message::Completed(id, result)),
                )
                .abortable();
                chat.asr.task = Some((id, handle));
                return task;
            }
            let Some(model) = chat
                .asr
                .model
                .as_ref()
                .and_then(|id| chat.catalog.models.get(id))
                .filter(|m| supports_byok_asr(m))
                .cloned()
            else {
                chat.status = "转写模型不可用 / Transcription model unavailable".into();
                return Task::none();
            };
            if chat.asr.key.trim().is_empty() {
                chat.status = "请输入转写密钥 / Enter a transcription key".into();
                return Task::none();
            }
            let fingerprint = budget_fingerprint(chat);
            let (limit, maximum) = match chat.asr.budget.consume(fingerprint) {
                Ok(values) => values,
                Err(error) => {
                    chat.status = error.into();
                    return Task::none();
                }
            };
            let key = Zeroizing::new(chat.asr.key.to_string());
            let id = Uuid::new_v4();
            chat.asr.result = None;
            chat.status = "正在上传并转写音频 / Uploading audio for transcription".into();
            let (task, handle) = Task::perform(
                async move {
                    if chat_providers::openai_realtime::supports_transcription_model(&model) {
                        if audio.name.ends_with(".ogg") {
                            return Err("实时转写仅支持 PCM WAV 音频 / Realtime transcription requires PCM WAV audio".into());
                        }
                        let _budget_lease =
                            super::tool_budget::reserve("asr", id, limit, maximum).await?;
                        let mut conn = chat_providers::openai_realtime::Connection::connect(
                            &model,
                            key.to_string(),
                        )
                        .await
                        .map_err(|e| format!("实时转写连接失败 / Realtime transcription connect failed: {e}"))?;
                        conn.configure_transcription(&chat_providers::openai_realtime::TranscriptionSession {
                            model_id: model.model_id.clone(),
                            language: None,
                            prompt: None,
                        })
                        .await
                        .map_err(|e| format!("实时转写配置失败 / Realtime transcription config failed: {e}"))?;
                        let pcm = if audio.bytes.len() > 44 && audio.bytes.starts_with(b"RIFF") {
                            &audio.bytes[44..]
                        } else {
                            audio.bytes.as_slice()
                        };
                        for chunk in pcm.chunks(48_000) {
                            let aligned_len = chunk.len() - (chunk.len() % 2);
                            if aligned_len > 0 {
                                conn.append_pcm(&chunk[..aligned_len])
                                    .await
                                    .map_err(|e| format!("实时转写发送失败 / Realtime audio send failed: {e}"))?;
                            }
                        }
                        conn.commit_audio()
                            .await
                            .map_err(|e| format!("实时转写提交失败 / Realtime audio commit failed: {e}"))?;
                        let mut text = String::new();
                        loop {
                            match conn.next_event().await {
                                Ok(chat_providers::openai_realtime::Event::InputTranscriptDelta { text: delta, .. }) => {
                                    text.push_str(&delta);
                                }
                                Ok(chat_providers::openai_realtime::Event::InputTranscriptDone { text: final_text, .. }) => {
                                    if !final_text.is_empty() {
                                        text = final_text;
                                    }
                                    break;
                                }
                                Ok(chat_providers::openai_realtime::Event::ProviderError(_)) => {
                                    return Err("实时转写服务端错误 / Realtime transcription provider error".into());
                                }
                                Ok(_) => {}
                                Err(e) => {
                                    return Err(format!("实时转写中断 / Realtime transcription interrupted: {e}"));
                                }
                            }
                        }
                        let _ = conn.close().await;
                        Ok(Transcript {
                            text,
                            duration_ms: 0,
                        })
                    } else if chat_providers::openai_transcription::supports_model(&model) {
                        let client = chat_providers::openai_transcription::Client::new(key.to_string())
                            .map_err(|e| {
                                format!("转写配置错误 / Transcription configuration error: {e}")
                            })?;
                        let format = if audio.name.ends_with(".ogg") {
                            chat_providers::openai_transcription::AudioFormat::Ogg
                        } else {
                            chat_providers::openai_transcription::AudioFormat::Wav
                        };
                        let _budget_lease =
                            super::tool_budget::reserve("asr", id, limit, maximum).await?;
                        let result = client
                            .transcribe(
                                &model,
                                Zeroizing::new(audio.bytes.as_slice().to_vec()),
                                format,
                                &chat_providers::openai_transcription::Options::default(),
                            )
                            .await
                            .map_err(|e| format!("转写失败 / Transcription failed: {e}"))?;
                        Ok(Transcript {
                            text: result.text,
                            duration_ms: 0,
                        })
                    } else {
                        let client = DeepSeekTools::new("https://api.deepseek.com", key.to_string())
                            .map_err(|e| {
                                format!("转写配置错误 / Transcription configuration error: {e}")
                            })?;
                        let _budget_lease =
                            super::tool_budget::reserve("asr", id, limit, maximum).await?;
                        let result = client
                            .transcribe(&model, &audio.name, audio.bytes.as_slice().to_vec())
                            .await
                            .map_err(|e| format!("转写失败 / Transcription failed: {e}"))?;
                        Ok(Transcript {
                            text: result.text,
                            duration_ms: result.duration_ms,
                        })
                    }
                },
                move |result| AppMessage::Asr(Message::Completed(id, result)),
            )
            .abortable();
            chat.asr.task = Some((id, handle));
            return task;
        }
        Message::Cancel => {
            chat.asr.cancel();
            chat.status = "已停止等待；供应商可能仍处理并计费 / Stopped waiting; provider may still process and bill".into();
        }
        Message::Completed(id, result)
            if chat
                .asr
                .task
                .as_ref()
                .is_some_and(|(current, _)| *current == id) =>
        {
            chat.asr.task = None;
            match result {
                Ok(value) => {
                    chat.asr.result = Some(value);
                    chat.status = "转写完成；检查后可插入草稿 / Transcription complete; review before inserting".into();
                }
                Err(error) => chat.status = error,
            }
        }
        Message::Insert if !chat.pending && chat.editing.is_none() => {
            if let Some(result) = &chat.asr.result {
                let old = chat.draft.text();
                if old
                    .len()
                    .saturating_add(result.text.len())
                    .saturating_add(1)
                    > MAX_DRAFT
                {
                    chat.status = "转写结果过大 / Transcript too large for draft".into();
                } else {
                    chat.draft = iced::widget::text_editor::Content::with_text(&format!(
                        "{old}\n{}",
                        result.text
                    ));
                    chat.status =
                        "已插入草稿；请检查后再发送 / Inserted into draft; review before sending"
                            .into();
                }
            }
        }
        _ => {}
    }
    Task::none()
}
pub fn view(chat: &Chat) -> Element<'_, AppMessage> {
    let state = &chat.asr;
    let zh = chat.chinese;
    let mut panel = column![
        button(if zh {
            "音频转写"
        } else {
            "Audio transcription"
        })
        .on_press(AppMessage::Asr(Message::Toggle))
    ]
    .spacing(6);
    if state.open {
        if chat.connection == super::ConnectionChoice::LocalServer {
            let active = chat
                .sync_session
                .as_ref()
                .is_some_and(|session| state.server_session == Some(session.id));
            let usages: Vec<String> = if active {
                state
                    .server_quotes
                    .iter()
                    .map(|q| q.usage.clone())
                    .collect()
            } else {
                Vec::new()
            };
            panel = panel.push(
                row![
                    button(if zh {
                        "刷新服务器用途"
                    } else {
                        "Refresh server routes"
                    })
                    .on_press_maybe(
                        (chat.sync_session.is_some()
                            && state.server_loading.is_none()
                            && state.task.is_none())
                        .then_some(AppMessage::Asr(Message::RefreshServer))
                    ),
                    pick_list(
                        usages,
                        if active {
                            state.server_usage.clone()
                        } else {
                            None
                        },
                        |v| AppMessage::Asr(Message::ServerUsage(v))
                    )
                    .placeholder(if zh {
                        "选择用途"
                    } else {
                        "Select usage"
                    })
                ]
                .spacing(6),
            );
            if let Some(quote) = server_quote(chat) {
                panel = panel.push(
                    text(format!(
                        "{} · {} · {} · {} µUSD",
                        quote.name, quote.model_id, quote.protocol, quote.reservation_microusd
                    ))
                    .size(12),
                );
            }
            panel = panel.push(text(if zh { "音频将发送到服务器和其配置的供应商。服务器及本机均预留额度；失败或取消也可能产生费用。" } else { "Audio is sent to the server and its configured provider. Server and device budgets reserve funds; failures or cancellations may still incur charges." }).size(12));
        } else {
            let models: Vec<_> = chat
                .catalog
                .by_capability(Capability::Asr)
                .filter(|(_, model)| supports_byok_asr(model))
                .map(|(id, _)| id.to_owned())
                .collect();
            panel = panel.push(text(if zh { "整段音频将发送至 DeepSeek 并可能产生费用。支持 16 位 PCM WAV 或 Ogg Opus，最多 8 MiB、120 秒；双声道仅识别左声道。录音仅存内存，关闭面板会丢弃。" } else { "The entire file is sent to DeepSeek and may incur charges. Use 16-bit PCM WAV or Ogg Opus, up to 8 MiB and 120 seconds; only the left stereo channel is recognized. Recordings stay in memory and are discarded when closing this panel." }).size(12));
            panel = panel.push(
                row![
                    pick_list(models, state.model.clone(), |v| AppMessage::Asr(
                        Message::Model(v)
                    ))
                    .placeholder("ASR"),
                    text_input(
                        if zh {
                            "转写密钥（仅内存）"
                        } else {
                            "Transcription key (memory only)"
                        },
                        &state.key
                    )
                    .secure(true)
                    .on_input(|v| AppMessage::Asr(Message::Key(v)))
                ]
                .spacing(6),
            );
            panel = panel.push(text(if zh { "音频在选择或录音结束后读取为内存快照；后续文件变化不会改变上传内容。转写共用本机总额度，上界需覆盖当前音频的全部费用；失败或取消保留预留。" } else { "The selected file or recording is loaded as an in-memory snapshot; later file changes do not change the upload. Transcription shares the local total budget. Verify the bound covers this audio; failure or cancellation keeps the reservation." }).size(12));
        }
        panel = panel.push(
            super::tool_budget::view(
                &state.budget,
                zh,
                if zh { "音频转写" } else { "Transcription" },
                budget_fingerprint(chat),
                state.task.is_some() || state.loading.is_some(),
            )
            .map(|event| AppMessage::Asr(Message::Budget(event))),
        );
        panel = panel.push(
            row![
                button(if zh { "选择音频" } else { "Choose audio" }).on_press_maybe(
                    (state.task.is_none()
                        && state.choosing.is_none()
                        && state.loading.is_none()
                        && state.recording.is_none())
                    .then_some(AppMessage::Asr(Message::Choose))
                ),
                button(if zh { "开始转写" } else { "Transcribe" }).on_press_maybe(
                    (state.task.is_none()
                        && state.choosing.is_none()
                        && state.loading.is_none()
                        && state.recording.is_none()
                        && state.prepared.is_some())
                    .then_some(AppMessage::Asr(Message::Run))
                ),
                button(if zh { "停止等待" } else { "Stop waiting" }).on_press_maybe(
                    state
                        .task
                        .is_some()
                        .then_some(AppMessage::Asr(Message::Cancel))
                )
            ]
            .spacing(6),
        );
        panel = panel.push(
            row![
                button(if zh { "录音" } else { "Record" }).on_press_maybe(
                    (state.task.is_none()
                        && state.choosing.is_none()
                        && state.loading.is_none()
                        && state.recording.is_none())
                    .then_some(AppMessage::Asr(Message::Record))
                ),
                button(if zh { "结束录音" } else { "Stop recording" }).on_press_maybe(
                    state
                        .recording
                        .is_some()
                        .then_some(AppMessage::Asr(Message::StopRecording))
                ),
                button(if zh { "试听" } else { "Preview" }).on_press_maybe(
                    (state.audio.is_some()
                        && state.recording.is_none()
                        && state.playback.is_none())
                    .then_some(AppMessage::Asr(Message::Preview))
                ),
                button(if zh { "停止试听" } else { "Stop preview" }).on_press_maybe(
                    state
                        .playback
                        .is_some()
                        .then_some(AppMessage::Asr(Message::StopPreview))
                )
            ]
            .spacing(6),
        );
        if state.recording.is_some() {
            panel = panel.push(text(if zh { "麦克风正在启动或录音；达到时间或大小上限会自动停止。" } else { "Microphone starting or recording; stops automatically at the time or size limit." }).size(12));
        }
        if let Some(audio) = &state.audio {
            panel = panel.push(text(format!("{} ms · WAV PCM", audio.duration_ms())).size(12));
        }
        if let Some(path) = &state.path {
            panel = panel.push(
                text(
                    path.file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .to_string(),
                )
                .size(12),
            );
        }
        if let Some(result) = &state.result {
            let mut preview: String = result.text.chars().take(1500).collect();
            if result.text.chars().count() > 1500 {
                preview.push_str("\n…");
            }
            panel = panel.push(
                row![
                    text(format!("{} ms", result.duration_ms)).size(12),
                    button(if zh {
                        "插入草稿"
                    } else {
                        "Insert into draft"
                    })
                    .on_press_maybe(
                        (!chat.pending && chat.editing.is_none() && !result.text.trim().is_empty())
                            .then_some(AppMessage::Asr(Message::Insert))
                    )
                ]
                .spacing(6),
            );
            panel = panel.push(scrollable(text(preview).size(12)).height(Length::Fixed(110.0)));
        }
    }
    panel.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    fn wav(sample: i16) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&38u32.to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&16000u32.to_le_bytes());
        bytes.extend_from_slice(&32000u32.to_le_bytes());
        bytes.extend_from_slice(&2u16.to_le_bytes());
        bytes.extend_from_slice(&16u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&2u32.to_le_bytes());
        bytes.extend_from_slice(&sample.to_le_bytes());
        bytes
    }
    #[test]
    fn audio_snapshot_and_confirmation_bind_the_uploaded_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("input.wav");
        let original = wav(100);
        std::fs::write(&path, &original).unwrap();
        let mut chat = Chat::default();
        chat.asr.model = Some("deepseek_asr".into());
        chat.asr.key = Zeroizing::new("key".into());
        chat.asr.prepared =
            Some(prepare(crate::tool_file::read_file(&path, MAX_FILE).unwrap().1).unwrap());
        super::super::tool_budget::approve_for_test(&mut chat.asr.budget, [0; 32]);
        let _ = update(
            &mut chat,
            Message::Budget(super::super::tool_budget::Message::Confirm(true)),
        );
        assert!(budget_fingerprint(&chat).is_some());
        std::fs::write(&path, wav(200)).unwrap();
        assert_eq!(
            chat.asr.prepared.as_ref().unwrap().bytes.as_slice(),
            original
        );
        let task = update(&mut chat, Message::Run);
        assert!(chat.asr.task.is_some());
        drop(task);
        chat.asr.cancel();
        chat.asr.prepared = Some(prepare(wav(200)).unwrap());
        let _ = update(&mut chat, Message::Run);
        assert!(chat.asr.task.is_none());
    }
    #[test]
    fn server_quote_and_approval_are_bound_to_session_and_reservation() {
        let mut chat = Chat::default();
        chat.connection = super::super::ConnectionChoice::LocalServer;
        let session_id = Uuid::new_v4();
        chat.sync_session = Some(chat_client::LoginSession {
            id: session_id,
            token: Zeroizing::new("token".into()),
        });
        chat.asr.server_session = Some(session_id);
        chat.asr.server_usage = Some("transcription".into());
        chat.asr.server_quotes = vec![chat_client::AsrQuote {
            usage: "transcription".into(),
            name: "Server ASR".into(),
            model_id: "m".into(),
            protocol: "openai_transcription".into(),
            quote_id: Uuid::new_v4(),
            reservation_microusd: 5,
        }];
        chat.asr.prepared = Some(prepare(wav(100)).unwrap());
        super::super::tool_budget::approve_for_test(&mut chat.asr.budget, [0; 32]);
        let original = budget_fingerprint(&chat).unwrap();
        chat.asr.server_quotes[0].quote_id = Uuid::new_v4();
        assert_ne!(budget_fingerprint(&chat), Some(original));
        chat.asr.server_quotes[0].reservation_microusd = 11;
        assert!(budget_fingerprint(&chat).is_none());
        chat.sync_session.as_mut().unwrap().id = Uuid::new_v4();
        assert!(server_quote(&chat).is_none());
    }
    #[test]
    fn late_prepared_audio_does_not_replace_a_cleared_context() {
        let mut chat = Chat::default();
        let id = Uuid::new_v4();
        chat.asr.loading = Some(id);
        chat.asr.clear_chat();
        let _ = update(
            &mut chat,
            Message::Prepared(id, Ok(prepare(wav(100)).unwrap())),
        );
        assert!(chat.asr.prepared.is_none());
    }
    #[test]
    fn transcript_requires_explicit_insertion_and_stale_results_are_ignored() {
        let mut chat = Chat {
            draft: iced::widget::text_editor::Content::with_text("Question:"),
            ..Chat::default()
        };
        assert_eq!(chat.asr.model.as_deref(), Some("openai_transcribe"));
        let id = Uuid::new_v4();
        let (_, handle) = Task::<AppMessage>::none().abortable();
        chat.asr.task = Some((id, handle));
        let result = Transcript {
            text: "hello".into(),
            duration_ms: 500,
        };
        let _ = update(&mut chat, Message::Completed(id, Ok(result.clone())));
        assert_eq!(chat.draft.text(), "Question:");
        let _ = update(&mut chat, Message::Insert);
        assert!(chat.draft.text().contains("hello"));
        chat.asr.clear_chat();
        let _ = update(&mut chat, Message::Completed(id, Ok(result)));
        assert!(chat.asr.result.is_none());
        chat.asr.choosing = Some(Uuid::new_v4());
        let _ = update(
            &mut chat,
            Message::Chosen(Uuid::new_v4(), Some("stale.wav".into())),
        );
        assert!(chat.asr.path.is_none());
    }

    #[test]
    fn configured_transcription_route_is_never_silently_substituted() {
        let mut catalog = Chat::default().catalog;
        assert_eq!(default_model(&catalog).as_deref(), Some("openai_transcribe"));
        catalog.routes.get_mut("transcription").unwrap().model = "gemini_35_transcribe".into();
        assert_eq!(default_model(&catalog), None);
        catalog.routes.get_mut("transcription").unwrap().model = "deepseek_asr".into();
        assert_eq!(default_model(&catalog).as_deref(), Some("deepseek_asr"));
        catalog.routes.remove("transcription");
        assert!(default_model(&catalog).is_some());
    }

    #[test]
    fn replacing_context_discards_transcript_and_pending_request() {
        let mut chat = Chat::default();
        let id = Uuid::new_v4();
        let (_, handle) = Task::<AppMessage>::none().abortable();
        chat.asr.task = Some((id, handle));
        chat.asr.path = Some("private.wav".into());
        chat.asr.result = Some(Transcript {
            text: "private".into(),
            duration_ms: 20,
        });
        super::super::clear_tool_context(&mut chat);
        assert!(chat.asr.path.is_none());
        assert!(chat.asr.result.is_none());
        assert!(chat.asr.task.is_none());
        let _ = update(
            &mut chat,
            Message::Completed(
                id,
                Ok(Transcript {
                    text: "stale".into(),
                    duration_ms: 20,
                }),
            ),
        );
        assert!(chat.asr.result.is_none());
    }

    #[test]
    fn closing_panel_or_changing_chat_stops_recording_and_preview() {
        let mut chat = Chat::default();
        chat.asr.open = true;
        let record_stop = Arc::new(AtomicBool::new(false));
        let preview_stop = Arc::new(AtomicBool::new(false));
        chat.asr.recording = Some((Uuid::new_v4(), record_stop.clone()));
        chat.asr.playback = Some((Uuid::new_v4(), preview_stop.clone()));
        let _ = update(&mut chat, Message::Toggle);
        assert!(record_stop.load(Ordering::Acquire));
        assert!(preview_stop.load(Ordering::Acquire));
        assert!(chat.asr.recording.is_none());
        assert!(chat.asr.playback.is_none());
        assert!(!chat.asr.open);
        let drop_stop = Arc::new(AtomicBool::new(false));
        chat.asr.recording = Some((Uuid::new_v4(), drop_stop.clone()));
        drop(chat);
        assert!(drop_stop.load(Ordering::Acquire));
    }
}
