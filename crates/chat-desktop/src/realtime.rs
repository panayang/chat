//! Bounded push-to-talk Realtime audio for desktop BYOK.
use super::{Capability, Catalog, Chat, Message as AppMessage};
use chat_providers::openai_realtime::{self, AudioSession, Connection, Event, ResponseStatus};
use iced::{
    Element, Task,
    widget::{button, column, pick_list, row, text, text_input},
};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    time::Duration,
};
use uuid::Uuid;
use zeroize::Zeroizing;

#[derive(Clone)]
pub enum Message {
    Toggle,
    Model(String),
    Key(String),
    Voice(String),
    Instructions(String),
    Record,
    StopRecording,
    Interrupt,
    Recorded(Uuid, Result<Arc<Prepared>, String>),
    Budget(super::tool_budget::Message),
    Send,
    Cancel,
    Completed(Uuid, Result<String, String>),
    Insert,
}
pub struct Prepared {
    pcm: Zeroizing<Vec<u8>>,
    digest: [u8; 32],
    duration_ms: u64,
}
impl Prepared {
    fn new(audio: crate::capture::Audio) -> Result<Self, String> {
        use sha2::{Digest, Sha256};
        let pcm = audio.realtime_pcm()?;
        let digest = Sha256::digest(pcm.as_slice()).into();
        Ok(Self {
            duration_ms: audio.duration_ms(),
            pcm,
            digest,
        })
    }
}
struct Running {
    id: Uuid,
    handle: iced::task::Handle,
    stop: Arc<AtomicBool>,
    interrupt: Arc<AtomicBool>,
}
impl Drop for Running {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.handle.abort();
    }
}
type SharedSession = Arc<tokio::sync::Mutex<Option<Connection>>>;
#[derive(Clone, Copy)]
struct Permit {
    signature: [u8; 32],
    limit: i64,
    maximum: i64,
}
const MAX_TURNS: u8 = 8;
pub struct State {
    pub open: bool,
    model: Option<String>,
    key: Zeroizing<String>,
    voice: String,
    instructions: String,
    recording: Option<(Uuid, Arc<AtomicBool>)>,
    audio: Option<Arc<Prepared>>,
    run: Option<Running>,
    transcript: String,
    session: Option<SharedSession>,
    turns: u8,
    permit: Option<Permit>,
    budget: super::tool_budget::State,
}
impl State {
    pub fn new(catalog: &Catalog) -> Self {
        let model = catalog
            .by_capability(Capability::Live)
            .chain(catalog.by_capability(Capability::Translation))
            .find(|(_, m)| {
                openai_realtime::supports_live_model(m)
                    || openai_realtime::supports_translation_model(m)
            })
            .map(|(id, _)| id.to_owned());
        Self {
            open: false,
            model,
            key: Zeroizing::new(String::new()),
            voice: "marin".into(),
            instructions: String::new(),
            recording: None,
            audio: None,
            run: None,
            transcript: String::new(),
            session: None,
            turns: 0,
            permit: None,
            budget: Default::default(),
        }
    }
    pub fn clear_chat(&mut self) {
        if let Some((_, stop)) = self.recording.take() {
            stop.store(true, Ordering::Release);
        }
        self.run = None;
        self.audio = None;
        self.transcript.clear();
        self.session = None;
        self.turns = 0;
        self.permit = None;
        self.budget.clear_approval();
    }
    fn reset_session(&mut self) {
        self.session = None;
        self.turns = 0;
        self.permit = None;
        self.budget.clear_approval();
    }
    pub fn reset_for_catalog(&mut self, catalog: &Catalog) {
        self.clear_chat();
        self.key.clear();
        self.model = Self::new(catalog).model.clone();
    }
}
impl Drop for State {
    fn drop(&mut self) {
        self.clear_chat();
    }
}
fn fingerprint(chat: &Chat) -> Option<[u8; 32]> {
    use sha2::{Digest, Sha256};
    let state = &chat.realtime;
    let (limit, max) = state.budget.settings()?;
    let id = state.model.as_ref()?;
    let model = chat.catalog.models.get(id)?;
    if !(openai_realtime::supports_live_model(model)
        || openai_realtime::supports_translation_model(model))
        || state.key.trim().is_empty()
    {
        return None;
    }
    let audio = state.audio.as_ref()?;
    AudioSession {
        instructions: state.instructions.clone(),
        voice: state.voice.clone(),
        max_output_tokens: 4096,
    }
    .update_event()
    .ok()?;
    let mut hash = Sha256::new();
    for value in [
        id.as_bytes(),
        model.model_id.as_bytes(),
        state.key.as_bytes(),
        state.voice.as_bytes(),
        state.instructions.as_bytes(),
        &audio.digest,
        &limit.to_le_bytes(),
        &max.to_le_bytes(),
    ] {
        hash.update((value.len() as u64).to_le_bytes());
        hash.update(value);
    }
    Some(hash.finalize().into())
}
fn config_fingerprint(chat: &Chat) -> Option<[u8; 32]> {
    use sha2::{Digest, Sha256};
    let state = &chat.realtime;
    let id = state.model.as_ref()?;
    let model = chat.catalog.models.get(id)?;
    if !(openai_realtime::supports_live_model(model)
        || openai_realtime::supports_translation_model(model))
        || state.key.trim().is_empty()
    {
        return None;
    }
    AudioSession {
        instructions: state.instructions.clone(),
        voice: state.voice.clone(),
        max_output_tokens: 4096,
    }
    .update_event()
    .ok()?;
    let mut hash = Sha256::new();
    for value in [
        id.as_bytes(),
        model.model_id.as_bytes(),
        state.key.as_bytes(),
        state.voice.as_bytes(),
        state.instructions.as_bytes(),
    ] {
        hash.update((value.len() as u64).to_le_bytes());
        hash.update(value);
    }
    Some(hash.finalize().into())
}
struct CountingSource<S> {
    inner: S,
    samples: Arc<AtomicU64>,
}
impl<S: Iterator<Item = f32>> Iterator for CountingSource<S> {
    type Item = f32;
    fn next(&mut self) -> Option<f32> {
        let value = self.inner.next()?;
        self.samples.fetch_add(1, Ordering::Relaxed);
        Some(value)
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.inner.size_hint()
    }
}
impl<S: rodio::Source<Item = f32>> rodio::Source for CountingSource<S> {
    fn current_span_len(&self) -> Option<usize> {
        self.inner.current_span_len()
    }
    fn channels(&self) -> rodio::ChannelCount {
        self.inner.channels()
    }
    fn sample_rate(&self) -> rodio::SampleRate {
        self.inner.sample_rate()
    }
    fn total_duration(&self) -> Option<Duration> {
        self.inner.total_duration()
    }
}
/// Rodio may queue samples ahead of the DAC; subtract a conservative margin.
fn heard_ms(samples: u64) -> u64 {
    (samples / 24).saturating_sub(250)
}
// Runs outside the async runtime because platform audio devices are not Send.
fn play(
    rx: mpsc::Receiver<Vec<i16>>,
    stop: Arc<AtomicBool>,
    interrupt: Arc<AtomicBool>,
    played: Arc<AtomicU64>,
) -> Result<(), String> {
    let device = rodio::DeviceSinkBuilder::open_default_sink()
        .map_err(|_| "无法打开音频设备 / Could not open audio device")?;
    let player = rodio::Player::connect_new(device.mixer());
    let mut ended = false;
    while !stop.load(Ordering::Acquire) && !interrupt.load(Ordering::Acquire) {
        if ended && player.empty() {
            break;
        }
        match rx.recv_timeout(Duration::from_millis(25)) {
            Ok(samples) => player.append(CountingSource {
                samples: played.clone(),
                inner: rodio::buffer::SamplesBuffer::new(
                    std::num::NonZeroU16::new(1).unwrap(),
                    std::num::NonZeroU32::new(24_000).unwrap(),
                    samples
                        .into_iter()
                        .map(|x| f32::from(x) / 32768.0)
                        .collect::<Vec<_>>(),
                ),
            }),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => ended = true,
        }
        if ended {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    player.stop();
    Ok(())
}
async fn confirm_interruption(
    socket: &mut Connection,
    cancelled: bool,
    item: Option<&str>,
) -> Result<(), String> {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut cancel_seen = !cancelled;
        let mut truncated = item.is_none();
        while !cancel_seen || !truncated {
            match socket
                .next_event()
                .await
                .map_err(|e| format!("打断中断 / Interruption failed: {e}"))?
            {
                Event::ResponseDone {
                    status: ResponseStatus::Cancelled,
                    ..
                } if cancelled => cancel_seen = true,
                Event::ResponseDone { .. } if cancelled => {
                    return Err("打断结果不确定 / Interruption outcome unknown".into());
                }
                Event::Other(value)
                    if value.get("type").and_then(|v| v.as_str())
                        == Some("conversation.item.truncated")
                        && value.get("item_id").and_then(|v| v.as_str()) == item =>
                {
                    truncated = true
                }
                Event::ProviderError(_) => {
                    return Err("供应商拒绝打断 / Provider rejected interruption".into());
                }
                _ => {}
            }
        }
        Ok(())
    })
    .await
    .map_err(|_| "打断确认超时 / Interruption confirmation timed out".to_owned())?
}
async fn exchange(
    model: chat_core::Model,
    key: Zeroizing<String>,
    pcm: Zeroizing<Vec<u8>>,
    session: AudioSession,
    stop: Arc<AtomicBool>,
    interrupt: Arc<AtomicBool>,
    shared: SharedSession,
) -> Result<String, String> {
    let mut slot = shared.lock().await;
    let existing = slot.take();
    let fresh = existing.is_none();
    let mut socket = match existing {
        Some(socket) => socket,
        None => Connection::connect(&model, key.to_string())
            .await
            .map_err(|e| format!("连接失败 / Connection failed: {e}"))?,
    };
    if fresh {
        socket
            .configure(&session)
            .await
            .map_err(|e| format!("配置失败 / Configuration failed: {e}"))?;
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                match socket
                    .next_event()
                    .await
                    .map_err(|e| format!("配置中断 / Configuration interrupted: {e}"))?
                {
                    Event::SessionUpdated(_) => break Ok::<(), String>(()),
                    Event::ProviderError(_) => {
                        break Err("供应商拒绝配置 / Provider rejected configuration".into());
                    }
                    _ => {}
                }
            }
        })
        .await
        .map_err(|_| "配置超时 / Configuration timed out")??;
    }
    for chunk in pcm.chunks(24_000) {
        socket
            .append_pcm(chunk)
            .await
            .map_err(|e| format!("上传失败 / Audio upload failed: {e}"))?;
    }
    socket
        .commit_audio()
        .await
        .map_err(|e| format!("提交失败 / Commit failed: {e}"))?;
    socket
        .create_response()
        .await
        .map_err(|e| format!("请求失败 / Request failed: {e}"))?;
    let (tx, rx) = mpsc::sync_channel::<Vec<i16>>(64);
    let stop_play = stop.clone();
    let interrupt_play = interrupt.clone();
    let played = Arc::new(AtomicU64::new(0));
    let played_out = played.clone();
    let playback = std::thread::spawn(move || play(rx, stop_play, interrupt_play, played_out));
    let result = tokio::time::timeout(Duration::from_secs(300), async {
        let mut transcript = String::new();
        let mut total = 0usize;
        let mut part: Option<openai_realtime::OutputPart> = None;
        loop {
            let event = tokio::select! {
                event = socket.next_event() => event.map_err(|e| format!("实时响应中断 / Realtime response interrupted: {e}"))?,
                _ = tokio::time::sleep(Duration::from_millis(20)), if !interrupt.load(Ordering::Acquire) => continue,
                _ = async {}, if interrupt.load(Ordering::Acquire) => {
                    socket.cancel_response().await.map_err(|e| format!("打断失败 / Cancel failed: {e}"))?;
                    if let Some(part) = &part {
                        if part.content_index != 0 { return Err("不支持的音频片段 / Unsupported audio part".into()); }
                        socket.truncate_audio(&part.item_id, heard_ms(played.load(Ordering::Acquire))).await.map_err(|e| format!("截断失败 / Truncation failed: {e}"))?;
                    }
                    confirm_interruption(&mut socket, true, part.as_ref().map(|p| p.item_id.as_str())).await?;
                    if part.is_none() {
                        // Audio may have arrived after cancel with an unknown
                        // item ID. Do not retain potentially unheard context.
                        return Err("已打断；请开始新会话 / Interrupted; start a new session".into());
                    }
                    return Ok((String::new(), true, part));
                }
            };
            match event {
                Event::AudioDelta { part: current, pcm } => {
                    if part.as_ref().is_some_and(|p| p != &current) { return Err("多个音频片段暂不支持 / Multiple audio parts unsupported".into()); }
                    part = Some(current);
                    if !pcm.len().is_multiple_of(2) {
                        return Err("音频数据无效 / Invalid audio".into());
                    }
                    total = total.saturating_add(pcm.len());
                    if total > 8 * 1024 * 1024 {
                        return Err("音频超出限制 / Audio exceeds limit".into());
                    }
                    let samples = pcm
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|p| i16::from_le_bytes(*p))
                        .collect();
                    tx.try_send(samples).map_err(
                        |_| "播放队列已满或设备不可用 / Playback queue full or device unavailable",
                    )?;
                }
                Event::TranscriptDelta { text, .. } => {
                    if transcript.len().saturating_add(text.len()) > 128 * 1024 {
                        return Err("文本超出限制 / Transcript exceeds limit".into());
                    }
                    transcript.push_str(&text);
                }
                Event::ResponseDone { status, .. } => {
                    if status != ResponseStatus::Completed {
                        return Err(
                            "回复未完成；可能产生费用 / Response incomplete; charges may apply"
                                .into(),
                        );
                    }
                    break Ok((transcript, false, part));
                }
                Event::ProviderError(_) => {
                    return Err(
                        "实时服务出错；可能产生费用 / Realtime provider error; charges may apply"
                            .into(),
                    );
                }
                _ => {}
            }
        }
    })
    .await
    .map_err(|_| "响应超时；可能产生费用 / Response timed out; charges may apply".to_owned())
    .and_then(|v| v);
    drop(tx);
    if result.is_err() {
        stop.store(true, Ordering::Release);
    }
    let playback_result = tokio::task::spawn_blocking(move || {
        playback
            .join()
            .map_err(|_| "播放线程失败 / Playback worker failed".to_owned())?
    })
    .await
    .map_err(|_| "播放线程失败 / Playback worker failed".to_owned())?;
    playback_result?;
    let (transcript, interrupted, part) = result?;
    if !interrupted && interrupt.load(Ordering::Acquire) {
        if let Some(part) = &part {
            if part.content_index != 0 {
                return Err("不支持的音频片段 / Unsupported audio part".into());
            }
            socket
                .truncate_audio(&part.item_id, heard_ms(played.load(Ordering::Acquire)))
                .await
                .map_err(|e| format!("截断失败 / Truncation failed: {e}"))?;
            confirm_interruption(&mut socket, false, Some(&part.item_id)).await?;
        }
        *slot = Some(socket);
        return Ok(String::new());
    }
    *slot = Some(socket);
    Ok(transcript)
}
pub fn update(chat: &mut Chat, message: Message) -> Task<AppMessage> {
    match message {
        Message::Toggle => {
            if chat.realtime.open {
                chat.realtime.clear_chat();
            }
            chat.realtime.open = !chat.realtime.open;
        }
        Message::Model(id) if chat.realtime.run.is_none() => {
            if chat.realtime.model.as_ref() != Some(&id) {
                chat.realtime.key.clear();
            }
            chat.realtime.model = Some(id);
            chat.realtime.reset_session();
        }
        Message::Key(value) if chat.realtime.run.is_none() => {
            chat.realtime.key = Zeroizing::new(value);
            chat.realtime.reset_session();
        }
        Message::Voice(value) if chat.realtime.run.is_none() => {
            chat.realtime.voice = value;
            chat.realtime.reset_session();
        }
        Message::Instructions(value) if chat.realtime.run.is_none() && value.len() <= 64 * 1024 => {
            chat.realtime.instructions = value;
            chat.realtime.reset_session();
        }
        Message::Budget(event)
            if chat.realtime.run.is_none() && chat.realtime.recording.is_none() =>
        {
            if matches!(
                &event,
                super::tool_budget::Message::Limit(_)
                    | super::tool_budget::Message::Maximum(_)
                    | super::tool_budget::Message::Apply
                    | super::tool_budget::Message::Confirm(false)
            ) {
                chat.realtime.permit = None;
            }
            let fp = fingerprint(chat);
            return super::tool_budget::update(
                &mut chat.realtime.budget,
                event,
                "realtime",
                fp,
                &mut chat.status,
            )
            .map(|m| AppMessage::Realtime(Message::Budget(m)));
        }
        Message::Record if chat.realtime.run.is_none() && chat.realtime.recording.is_none() => {
            if chat.realtime.turns >= MAX_TURNS {
                chat.status = "已达到会话轮数上限，请结束并重新开始 / Session turn limit reached; end and restart".into();
                return Task::none();
            }
            let id = Uuid::new_v4();
            let stop = Arc::new(AtomicBool::new(false));
            chat.realtime.recording = Some((id, stop.clone()));
            chat.realtime.audio = None;
            chat.realtime.transcript.clear();
            chat.realtime.budget.clear_approval();
            return Task::perform(
                async move {
                    tokio::task::spawn_blocking(move || {
                        crate::capture::record(stop).and_then(Prepared::new)
                    })
                    .await
                    .map_err(|_| "录音线程失败 / Recording worker failed".to_owned())?
                    .map(Arc::new)
                },
                move |r| AppMessage::Realtime(Message::Recorded(id, r)),
            );
        }
        Message::Interrupt => {
            if let Some(run) = &chat.realtime.run {
                run.interrupt.store(true, Ordering::Release);
                chat.status = "正在打断并停止播放 / Interrupting and stopping playback".into();
            }
        }
        Message::StopRecording => {
            if let Some((_, stop)) = &chat.realtime.recording {
                stop.store(true, Ordering::Release);
            }
        }
        Message::Recorded(id, result)
            if chat
                .realtime
                .recording
                .as_ref()
                .is_some_and(|(current, _)| *current == id) =>
        {
            chat.realtime.recording = None;
            match result {
                Ok(audio) => {
                    chat.realtime.audio = Some(audio);
                    chat.status = "录音已准备；请核实费用 / Recording ready; verify cost".into()
                }
                Err(e) => chat.status = e,
            }
        }
        Message::Send if chat.realtime.run.is_none() && chat.realtime.recording.is_none() => {
            let Some(model) = chat
                .realtime
                .model
                .as_ref()
                .and_then(|id| chat.catalog.models.get(id))
                .filter(|m| {
            openai_realtime::supports_live_model(m)
                || openai_realtime::supports_translation_model(m)
        })
                .cloned()
            else {
                return Task::none();
            };
            let Some(audio) = chat.realtime.audio.as_ref() else {
                return Task::none();
            };
            let pcm = Zeroizing::new(audio.pcm.to_vec());
            if chat.realtime.turns >= MAX_TURNS {
                chat.status = "已达到会话轮数上限，请结束并重新开始 / Session turn limit reached; end and restart".into();
                return Task::none();
            }
            let Some(signature) = config_fingerprint(chat) else {
                return Task::none();
            };
            let (limit, max) =
                if let Some(permit) = chat.realtime.permit.filter(|p| p.signature == signature) {
                    (permit.limit, permit.maximum)
                } else {
                    let fp = fingerprint(chat);
                    let Ok((limit, maximum)) = chat.realtime.budget.consume(fp) else {
                        chat.status = "请先核实会话及费用 / Approve session and cost first".into();
                        return Task::none();
                    };
                    chat.realtime.permit = Some(Permit {
                        signature,
                        limit,
                        maximum,
                    });
                    (limit, maximum)
                };
            let config = AudioSession {
                instructions: chat.realtime.instructions.clone(),
                voice: chat.realtime.voice.clone(),
                max_output_tokens: 4096,
            };
            let key = Zeroizing::new(chat.realtime.key.to_string());
            let id = Uuid::new_v4();
            let stop = Arc::new(AtomicBool::new(false));
            let worker_stop = stop.clone();
            let interrupt = Arc::new(AtomicBool::new(false));
            let worker_interrupt = interrupt.clone();
            let shared = chat
                .realtime
                .session
                .get_or_insert_with(|| Arc::new(tokio::sync::Mutex::new(None)))
                .clone();
            chat.realtime.transcript.clear();
            chat.status="正在发送录音并播放回复；可能产生费用 / Sending recording and playing response; charges may apply".into();
            let (task, handle) = Task::perform(
                async move {
                    let _lease = super::tool_budget::reserve("realtime", id, limit, max).await?;
                    exchange(
                        model,
                        key,
                        pcm,
                        config,
                        worker_stop,
                        worker_interrupt,
                        shared,
                    )
                    .await
                },
                move |r| AppMessage::Realtime(Message::Completed(id, r)),
            )
            .abortable();
            chat.realtime.run = Some(Running {
                id,
                handle,
                stop,
                interrupt,
            });
            return task;
        }
        Message::Cancel => {
            chat.realtime.clear_chat();
            chat.status =
                "已停止；供应商可能仍处理并计费 / Stopped; provider may still process and bill"
                    .into();
        }
        Message::Completed(id, result)
            if chat.realtime.run.as_ref().is_some_and(|run| run.id == id) =>
        {
            chat.realtime.run = None;
            match result {
                Ok(text) => {
                    chat.realtime.turns = chat.realtime.turns.saturating_add(1);
                    chat.realtime.transcript = text;
                    chat.status = if chat.realtime.transcript.is_empty() {
                        "已打断，可继续录音 / Interrupted; record to continue"
                    } else {
                        "语音回复完成，可继续录音 / Voice response complete; record to continue"
                    }
                    .into();
                }
                Err(e) => {
                    chat.realtime.reset_session();
                    chat.status = e;
                }
            }
        }
        Message::Insert
            if !chat.pending && chat.editing.is_none() && !chat.realtime.transcript.is_empty() =>
        {
            let text = chat.draft.text();
            if text.len() + chat.realtime.transcript.len() < 1024 * 1024 {
                chat.draft = iced::widget::text_editor::Content::with_text(&format!(
                    "{text}\n{}",
                    chat.realtime.transcript
                ));
            }
        }
        _ => {}
    }
    Task::none()
}
pub fn view(chat: &Chat) -> Element<'_, AppMessage> {
    let s = &chat.realtime;
    let zh = chat.chinese;
    let mut panel = column![
        button(if zh {
            "实时语音（实验）"
        } else {
            "Realtime voice (experimental)"
        })
        .on_press(AppMessage::Realtime(Message::Toggle))
    ]
    .spacing(6);
    if s.open {
        let models: Vec<_> = chat
            .catalog
            .by_capability(Capability::Live)
            .chain(chat.catalog.by_capability(Capability::Translation))
            .filter(|(_, m)| {
                openai_realtime::supports_live_model(m)
                    || openai_realtime::supports_translation_model(m)
            })
            .map(|(id, _)| id.to_owned())
            .collect();
        panel=panel.push(text(if zh {"按键录音，多轮共享会话（最多 8 轮）；确认一次配置和单轮费用上界，每轮发送前单独预留。上界需覆盖最大对话上下文；打断或停止可能仍计费。"} else {"Push-to-talk conversation (up to 8 turns). Approve configuration and per-turn cost once; each turn reserves separately. Bound must cover the largest conversation context; interruption or stopping may still be billed."}).size(12));
        if s.permit.is_some() {
            panel = panel.push(
                text(if zh {
                    "会话费用上界已确认；更改配置会重新确认。"
                } else {
                    "Session cost bound approved; configuration changes require reapproval."
                })
                .size(12),
            );
        }
        panel = panel.push(
            text(format!(
                "{}: {} / {}",
                if zh { "会话轮数" } else { "Session turns" },
                s.turns,
                MAX_TURNS
            ))
            .size(12),
        );
        panel = panel.push(
            row![
                pick_list(models, s.model.clone(), |v| AppMessage::Realtime(
                    Message::Model(v)
                )),
                text_input("API key", &s.key)
                    .secure(true)
                    .on_input(|v| AppMessage::Realtime(Message::Key(v))),
                text_input("Voice", &s.voice).on_input(|v| AppMessage::Realtime(Message::Voice(v)))
            ]
            .spacing(4),
        );
        panel = panel.push(
            text_input(
                if zh {
                    "对话指令（可选）"
                } else {
                    "Instructions (optional)"
                },
                &s.instructions,
            )
            .on_input(|v| AppMessage::Realtime(Message::Instructions(v))),
        );
        panel = panel.push(
            row![
                button(if zh { "开始录音" } else { "Record" }).on_press_maybe(
                    (s.recording.is_none() && s.run.is_none() && s.turns < MAX_TURNS)
                        .then_some(AppMessage::Realtime(Message::Record))
                ),
                button(if zh { "结束录音" } else { "Stop recording" }).on_press_maybe(
                    s.recording
                        .is_some()
                        .then_some(AppMessage::Realtime(Message::StopRecording))
                ),
                button(if zh { "发送语音" } else { "Send voice" }).on_press_maybe(
                    (s.audio.is_some() && s.run.is_none() && s.recording.is_none())
                        .then_some(AppMessage::Realtime(Message::Send))
                ),
                button(if zh { "打断回复" } else { "Interrupt" }).on_press_maybe(
                    s.run
                        .as_ref()
                        .filter(|run| !run.interrupt.load(Ordering::Acquire))
                        .map(|_| AppMessage::Realtime(Message::Interrupt))
                ),
                button(if zh { "结束会话" } else { "End session" }).on_press_maybe(
                    (s.run.is_some() || s.recording.is_some() || s.session.is_some())
                        .then_some(AppMessage::Realtime(Message::Cancel))
                )
            ]
            .spacing(4),
        );
        if let Some(audio) = &s.audio {
            panel = panel.push(text(format!("{} ms", audio.duration_ms)).size(12));
        }
        panel = panel.push(
            super::tool_budget::view(
                &s.budget,
                zh,
                "Realtime",
                fingerprint(chat),
                s.run.is_some() || s.recording.is_some(),
            )
            .map(|m| AppMessage::Realtime(Message::Budget(m))),
        );
        if !s.transcript.is_empty() {
            panel = panel.push(text(&s.transcript)).push(
                button(if zh {
                    "将回复插入草稿"
                } else {
                    "Insert response in draft"
                })
                .on_press(AppMessage::Realtime(Message::Insert)),
            );
        }
    }
    panel.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cancelling_recording_signals_worker_and_discards_late_result() {
        let mut chat = Chat::default();
        let id = Uuid::new_v4();
        let stop = Arc::new(AtomicBool::new(false));
        chat.realtime.recording = Some((id, stop.clone()));
        drop(update(&mut chat, Message::Cancel));
        assert!(stop.load(Ordering::Acquire));
        let prepared = Prepared::new(crate::capture::Audio::for_test(vec![1, 2], 24_000)).unwrap();
        drop(update(
            &mut chat,
            Message::Recorded(id, Ok(Arc::new(prepared))),
        ));
        assert!(chat.realtime.audio.is_none());
    }
    #[test]
    fn session_approval_binds_configuration_not_each_new_recording() {
        let mut chat = Chat::default();
        chat.realtime.model = Some("openai_realtime".into());
        chat.realtime.key = Zeroizing::new("test-key".into());
        let signature = config_fingerprint(&chat).unwrap();
        chat.realtime.permit = Some(Permit {
            signature,
            limit: 100,
            maximum: 10,
        });
        chat.realtime.audio = Some(Arc::new(
            Prepared::new(crate::capture::Audio::for_test(vec![1, 2], 24_000)).unwrap(),
        ));
        assert_eq!(config_fingerprint(&chat), Some(signature));
        chat.realtime.audio = Some(Arc::new(
            Prepared::new(crate::capture::Audio::for_test(vec![3, 4], 24_000)).unwrap(),
        ));
        assert_eq!(config_fingerprint(&chat), Some(signature));
        drop(update(&mut chat, Message::Voice("cedar".into())));
        assert!(chat.realtime.permit.is_none());
        assert_ne!(config_fingerprint(&chat), Some(signature));
        chat.realtime.turns = MAX_TURNS;
        drop(update(&mut chat, Message::Record));
        assert!(chat.realtime.recording.is_none());
    }
    #[test]
    fn playback_counter_uses_conservative_truncation_offset() {
        let count = Arc::new(AtomicU64::new(0));
        let mut source = CountingSource {
            inner: rodio::buffer::SamplesBuffer::new(
                std::num::NonZeroU16::new(1).unwrap(),
                std::num::NonZeroU32::new(24_000).unwrap(),
                vec![0.0; 24_000],
            ),
            samples: count.clone(),
        };
        assert_eq!(source.by_ref().take(12_000).count(), 12_000);
        assert_eq!(heard_ms(count.load(Ordering::Relaxed)), 250);
        assert_eq!(heard_ms(100), 0);
    }
    #[test]
    fn approval_is_bound_to_audio_model_voice_and_instructions() {
        let mut chat = Chat::default();
        chat.realtime.model = Some("openai_realtime".into());
        chat.realtime.key = Zeroizing::new("test-key".into());
        chat.realtime.audio = Some(Arc::new(
            Prepared::new(crate::capture::Audio::for_test(vec![1, 2, 3], 24_000)).unwrap(),
        ));
        super::super::tool_budget::approve_for_test(&mut chat.realtime.budget, [0; 32]);
        let approved = fingerprint(&chat).expect("valid request");
        super::super::tool_budget::approve_for_test(&mut chat.realtime.budget, approved);
        chat.realtime.voice = "different".into();
        let changed = fingerprint(&chat);
        assert!(chat.realtime.budget.consume(changed).is_err());
        chat.realtime.voice = "marin".into();
        assert_eq!(fingerprint(&chat), Some(approved));
        chat.realtime.audio = Some(Arc::new(
            Prepared::new(crate::capture::Audio::for_test(vec![1, 2, 4], 24_000)).unwrap(),
        ));
        assert_ne!(fingerprint(&chat), Some(approved));
        chat.realtime.clear_chat();
        assert!(chat.realtime.audio.is_none());
    }
}
