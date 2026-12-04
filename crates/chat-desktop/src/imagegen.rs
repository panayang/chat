//! Explicit, experimental BYOK image generation.
use super::{
    Capability, Catalog, Chat, ConnectionChoice, Content, MemoryPolicy, Message as AppMessage,
    Role, StorageChoice,
};
use chat_providers::{
    ImageResolver,
    openai_images::{self, CreateRequest, EditImage, EditRequest, Format, ImageClient},
};
use iced::{
    Element, Task,
    widget::{button, checkbox, column, pick_list, row, text, text_input},
};
use std::{fmt, path::PathBuf, sync::Arc};
use uuid::Uuid;
use zeroize::Zeroizing;

#[derive(Clone)]
pub enum Message {
    Toggle,
    Model(String),
    Key(String),
    Prompt(String),
    Format(ImageFormat),
    Quality(Quality),
    Size(String),
    EditMode(bool),
    Streaming(bool),
    BudgetLimit(String),
    BudgetMaximum(String),
    BudgetApply,
    BudgetRefresh,
    BudgetConfirm(bool),
    BudgetLoaded(Uuid, Result<(i64, i64, i64), String>),
    BudgetList(bool),
    BudgetListLoaded(Uuid, Result<chat_byok_budget::ReservationPage, String>),
    SettleId(String),
    SettleAmount(String),
    SettleConfirmed(bool),
    Settle,
    Settled(Uuid, Result<(), String>),
    Generate,
    Cancel,
    ClearRegeneration,
    SaveUnattached,
    SavePath(Uuid, Option<PathBuf>),
    Saved(Uuid, Result<(), String>),
    DiscardUnattached,
    Completed(Uuid, Result<Arc<Zeroizing<Vec<u8>>>, String>),
    Partial(Uuid, u8, Arc<Zeroizing<Vec<u8>>>),
    PreviewReady(Uuid, u8, Result<(u32, u32, Vec<u8>), String>),
}
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum ImageFormat {
    #[default]
    Png,
    Jpeg,
    Webp,
    Gif,
}
impl ImageFormat {
    const ALL: [Self; 4] = [Self::Png, Self::Jpeg, Self::Webp, Self::Gif];
    fn provider(self) -> Format {
        match self {
            Self::Png => Format::Png,
            Self::Jpeg => Format::Jpeg,
            Self::Webp => Format::Webp,
            Self::Gif => Format::Gif,
        }
    }
    fn name(self) -> &'static str {
        match self {
            Self::Png => "generated.png",
            Self::Jpeg => "generated.jpg",
            Self::Webp => "generated.webp",
            Self::Gif => "generated.gif",
        }
    }
    fn mime(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Webp => "image/webp",
            Self::Gif => "image/gif",
        }
    }
}
impl fmt::Display for ImageFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self)
    }
}
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Quality {
    #[default]
    Auto,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}
impl Quality {
    const ALL: [Self; 6] = [
        Self::Auto,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::Xhigh,
        Self::Max,
    ];
    fn api(self) -> Option<String> {
        match self {
            Self::Auto => None,
            Self::Low => Some("low"),
            Self::Medium => Some("medium"),
            Self::High => Some("high"),
            Self::Xhigh => Some("xhigh"),
            Self::Max => Some("max"),
        }
        .map(str::to_owned)
    }
}
impl fmt::Display for Quality {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self)
    }
}
struct Pending {
    id: Uuid,
    handle: iced::task::Handle,
    conversation: Uuid,
    parent: Option<Uuid>,
    prompt: String,
    regenerate: Option<Regeneration>,
    format: ImageFormat,
    sources: Vec<Content>,
}
struct Unattached {
    id: Uuid,
    bytes: Arc<Zeroizing<Vec<u8>>>,
    format: ImageFormat,
}
#[derive(Clone)]
struct Regeneration {
    conversation: Uuid,
    anchor: Option<Uuid>,
    source: Uuid,
    user: Uuid,
    sources: Vec<Content>,
}
pub struct State {
    pub open: bool,
    model: Option<String>,
    key: Zeroizing<String>,
    prompt: String,
    task: Option<Pending>,
    regenerate: Option<Regeneration>,
    format: ImageFormat,
    quality: Quality,
    size: String,
    edit_mode: bool,
    unattached: Option<Unattached>,
    save_job: Option<Uuid>,
    streaming: bool,
    preview_job: Option<(Uuid, u8)>,
    preview: Option<iced::widget::image::Handle>,
    budget_limit: String,
    budget_maximum: String,
    budget_job: Option<Uuid>,
    budget_balance: Option<(i64, i64, i64)>,
    budget_attestation: Option<[u8; 32]>,
    budget_items: Vec<chat_byok_budget::Reservation>,
    budget_next: Option<Uuid>,
    settle_id: String,
    settle_amount: String,
    settle_confirmed: bool,
}
impl State {
    pub fn in_flight(&self) -> bool {
        self.task.is_some()
    }
    pub fn new(catalog: &Catalog) -> Self {
        Self {
            open: false,
            model: default_model(catalog),
            key: Zeroizing::new(String::new()),
            prompt: String::new(),
            task: None,
            regenerate: None,
            format: ImageFormat::default(),
            quality: Quality::default(),
            size: String::new(),
            edit_mode: false,
            unattached: None,
            save_job: None,
            streaming: false,
            preview_job: None,
            preview: None,
            budget_limit: String::new(),
            budget_maximum: String::new(),
            budget_job: None,
            budget_balance: None,
            budget_attestation: None,
            budget_items: Vec::new(),
            budget_next: None,
            settle_id: String::new(),
            settle_amount: String::new(),
            settle_confirmed: false,
        }
    }
    pub fn reset_for_catalog(&mut self, catalog: &Catalog) {
        self.clear_chat();
        self.key.clear();
        self.model = default_model(catalog);
    }
    pub fn clear_chat(&mut self) {
        if let Some(task) = self.task.take() {
            task.handle.abort();
        }
        self.prompt.clear();
        self.budget_attestation = None;
        self.regenerate = None;
        self.edit_mode = false;
        self.unattached = None;
        self.save_job = None;
        self.preview_job = None;
        self.preview = None;
    }
}
/// Prepare a new branch without starting a billable request.
pub fn prepare_regeneration(chat: &mut Chat, source: Uuid) -> Result<(), String> {
    let answer = chat
        .conversation
        .get(source)
        .ok_or("图片回复不存在 / Image response not found")?;
    if answer.role != Role::Assistant
        || !matches!(answer.content.as_slice(), [Content::Attachment { .. }])
    {
        return Err(
            "只能重新生成单张图片回复 / Only single-image responses can be regenerated".into(),
        );
    }
    let user = answer.parent.ok_or("提示词不存在 / Prompt not found")?;
    let prompt = chat
        .conversation
        .get(user)
        .ok_or("提示词不存在 / Prompt not found")?;
    let [Content::Text { text }, sources @ ..] = prompt.content.as_slice() else {
        return Err("原提示词格式不支持重新生成 / Original prompt cannot be regenerated".into());
    };
    if sources.len() > 16 || sources.iter().any(|source| !matches!(source, Content::Attachment { media_type, .. } if matches!(media_type.as_str(), "image/png" | "image/jpeg" | "image/webp"))) {
        return Err("原图片格式或数量不支持编辑 / Original images cannot be edited".into());
    }
    if prompt.role != Role::User {
        return Err("提示词无效 / Invalid prompt".into());
    }
    chat.imagegen.prompt = text.clone();
    chat.imagegen.edit_mode = false;
    chat.imagegen.regenerate = Some(Regeneration {
        conversation: chat.conversation.id,
        anchor: chat.cursor.leaf(),
        source,
        user,
        sources: sources.to_vec(),
    });
    chat.imagegen.open = true;
    chat.status = "请在图片面板选择模型并开始重新生成 / Choose a model and start regeneration in the image panel".into();
    Ok(())
}
fn valid_regeneration(chat: &Chat, job: &Regeneration, prompt: &str) -> bool {
    chat.conversation.id == job.conversation
        && chat.cursor.leaf() == job.anchor
        && chat.conversation.get(job.source).is_some_and(|m| {
            m.role == Role::Assistant
                && m.parent == Some(job.user)
                && matches!(m.content.as_slice(), [Content::Attachment { .. }])
        })
        && chat.conversation.get(job.user).is_some_and(|m| {
            m.role == Role::User
                && matches!(m.content.as_slice(), [Content::Text { text }, sources @ ..] if text == prompt && sources == job.sources)
        })
}
fn selected_sources(chat: &Chat) -> Vec<Content> {
    if let Some(job) = &chat.imagegen.regenerate {
        job.sources.clone()
    } else if chat.imagegen.edit_mode {
        chat.images.content()
    } else {
        Vec::new()
    }
}
fn budget_fingerprint(chat: &Chat) -> Option<[u8; 32]> {
    use sha2::{Digest, Sha256};
    let (limit, _, maximum) = chat.imagegen.budget_balance?;
    if chat.imagegen.budget_limit.parse::<i64>().ok()? != limit
        || chat.imagegen.budget_maximum.parse::<i64>().ok()? != maximum
    {
        return None;
    }
    let model_key = chat.imagegen.model.as_ref()?;
    let model = chat.catalog.models.get(model_key)?;
    let data = serde_json::json!({
        "model": model_key, "provider_model": model.model_id, "provider": model.provider,
        "prompt": chat.imagegen.prompt, "format": format!("{:?}", chat.imagegen.format),
        "quality": format!("{:?}", chat.imagegen.quality), "size": chat.imagegen.size,
        "edit": chat.imagegen.edit_mode, "sources": selected_sources(chat),
        "stream": chat.imagegen.streaming, "limit": limit, "maximum": maximum,
        "conversation": chat.conversation.id, "leaf": chat.cursor.leaf(),
        "regeneration": chat.imagegen.regenerate.as_ref().map(|r| r.source),
        "connection": format!("{:?}", chat.connection), "storage": format!("{:?}", chat.storage)
    });
    let mut hash = Sha256::new();
    hash.update(serde_json::to_vec(&data).ok()?);
    hash.update(chat.imagegen.key.as_bytes());
    Some(hash.finalize().into())
}
pub(crate) async fn budget_ledger() -> Result<chat_byok_budget::Ledger, String> {
    let directory = crate::preferences::data_path()
        .ok_or("费用账本路径不可用 / Budget path unavailable")?
        .join("byok-budget");
    chat_local::archive::create_private_directory(&directory)
        .map_err(|_| "无法创建私有费用账本目录 / Could not create private budget directory")?;
    chat_byok_budget::Ledger::open(&directory.join("image.sqlite3"))
        .await
        .map_err(|e| format!("费用账本不可用 / Budget ledger unavailable: {e}"))
}
async fn reserve_image(
    id: Uuid,
    expected_limit: i64,
    expected_maximum: i64,
) -> Result<chat_byok_budget::RequestLease, String> {
    let ledger = budget_ledger().await?;
    let lease = ledger
        .acquire_request_lease(id)
        .map_err(|e| format!("费用请求锁失败 / Budget request lock failed: {e}"))?;
    ledger.reserve_image_checked(id, expected_limit, expected_maximum).await.map_err(|e| format!("图片费用预留失败，请检查限额设置 / Image budget reservation failed; check limits: {e}"))?;
    Ok(lease)
}
impl Drop for State {
    fn drop(&mut self) {
        self.clear_chat();
    }
}
fn default_model(catalog: &Catalog) -> Option<String> {
    catalog
        .routes
        .get("image_generation")
        .map(|r| r.model.clone())
        .filter(|id| {
            catalog
                .models
                .get(id)
                .is_some_and(openai_images::supports_model)
        })
        .or_else(|| {
            catalog
                .by_capability(Capability::ImageGeneration)
                .find(|(_, model)| openai_images::supports_model(model))
                .map(|(id, _)| id.to_owned())
        })
}
fn request(prompt: String, format: ImageFormat, quality: Quality, size: &str) -> CreateRequest {
    CreateRequest {
        prompt,
        n: 1,
        output_format: format.provider(),
        size: (!size.trim().is_empty()).then(|| size.trim().to_owned()),
        quality: quality.api(),
        background: None,
        complexity: None,
        moderation: None,
        output_compression: None,
        frame_count: None,
        frame_duration_ms: None,
        safety_identifier: None,
        svg: None,
    }
}
fn commit(chat: &mut Chat, pending: &Pending, bytes: Vec<u8>) -> Result<(), String> {
    if chat.conversation.id != pending.conversation
        || chat.cursor.leaf() != pending.parent
        || chat.connection != ConnectionChoice::Byok
        || chat.storage == StorageChoice::Synced
    {
        return Err("对话已改变，未保存图片 / Conversation changed; image not saved".into());
    }
    let mut tree = chat.conversation.clone();
    let mut images = chat.images.clone();
    let mut cursor = chat.cursor.clone();
    let policy = MemoryPolicy {
        read: false,
        write: false,
    };
    let user = if let Some(job) = &pending.regenerate {
        if !valid_regeneration(chat, job, &pending.prompt) {
            return Err("原分支已改变 / Original branch changed".into());
        }
        job.user
    } else {
        let mut content = vec![Content::Text {
            text: pending.prompt.clone(),
        }];
        for source in &pending.sources {
            let Content::Attachment { id, media_type, .. } = source else {
                return Err("图片输入无效 / Invalid image input".into());
            };
            let image = images
                .resolve(*id)
                .map_err(|_| "图片输入不可用 / Image input unavailable")?;
            if image.media_type != *media_type {
                return Err("图片类型不一致 / Image type mismatch".into());
            }
            content.push(source.clone());
        }
        tree.append(pending.parent, Role::User, content, policy)?
    };
    let attachment = images.add_generated(&tree, pending.format.name().into(), bytes)?;
    if !matches!(&attachment, Content::Attachment { media_type, .. } if media_type == pending.format.mime())
    {
        return Err("图片格式不匹配 / Image format mismatch".into());
    }
    let answer = tree.append(Some(user), Role::Assistant, vec![attachment], policy)?;
    cursor.focus(&tree, answer).map_err(str::to_owned)?;
    chat.conversation = tree;
    chat.images = images;
    chat.cursor = cursor;
    Ok(())
}
pub fn update(chat: &mut Chat, message: Message) -> Task<AppMessage> {
    match message {
        Message::Toggle => {
            if chat.imagegen.open {
                let active = chat.imagegen.task.is_some();
                chat.imagegen.clear_chat();
                if active {
                    chat.pending = false;
                    chat.status = "已停止等待；供应商可能仍处理并计费 / Stopped waiting; provider may still process and bill".into();
                }
            }
            chat.imagegen.open = !chat.imagegen.open;
        }
        Message::Model(id) if chat.imagegen.task.is_none() => {
            if chat.imagegen.model.as_ref() != Some(&id) {
                chat.imagegen.key.clear();
            }
            chat.imagegen.model = Some(id);
        }
        Message::Key(value) if chat.imagegen.task.is_none() => {
            chat.imagegen.key = Zeroizing::new(value)
        }
        Message::Format(value) if chat.imagegen.task.is_none() => chat.imagegen.format = value,
        Message::Quality(value) if chat.imagegen.task.is_none() => chat.imagegen.quality = value,
        Message::Size(value) if chat.imagegen.task.is_none() && value.len() <= 32 => {
            chat.imagegen.size = value
        }
        Message::EditMode(value)
            if chat.imagegen.task.is_none() && chat.imagegen.regenerate.is_none() =>
        {
            chat.imagegen.edit_mode = value
        }
        Message::Streaming(value) if chat.imagegen.task.is_none() => {
            chat.imagegen.streaming = value
        }
        Message::BudgetConfirm(value)
            if chat.imagegen.task.is_none() && chat.imagegen.budget_job.is_none() =>
        {
            chat.imagegen.budget_attestation = if value {
                budget_fingerprint(chat)
            } else {
                None
            };
            if value && chat.imagegen.budget_attestation.is_none() {
                chat.status =
                    "请先刷新已保存的图片额度 / Refresh the saved image budget first".into();
            }
        }
        Message::BudgetLimit(value) if chat.imagegen.budget_job.is_none() && value.len() <= 19 => {
            chat.imagegen.budget_limit = value
        }
        Message::BudgetMaximum(value)
            if chat.imagegen.budget_job.is_none() && value.len() <= 19 =>
        {
            chat.imagegen.budget_maximum = value
        }
        Message::BudgetApply | Message::BudgetRefresh
            if chat.imagegen.budget_job.is_none()
                && chat.imagegen.task.is_none()
                && !chat.pending =>
        {
            chat.imagegen.budget_attestation = None;
            let config = if matches!(message, Message::BudgetApply) {
                match (
                    chat.imagegen.budget_limit.parse::<i64>(),
                    chat.imagegen.budget_maximum.parse::<i64>(),
                ) {
                    (Ok(limit), Ok(maximum)) if limit >= 0 && maximum > 0 => Some((limit, maximum)),
                    _ => {
                        chat.status = "请输入非负总限额和正数单次上界（微美元） / Enter a nonnegative limit and positive per-request bound (micro-USD)".into();
                        return Task::none();
                    }
                }
            } else {
                None
            };
            let id = Uuid::new_v4();
            chat.imagegen.budget_job = Some(id);
            return Task::perform(
                async move {
                    let ledger = budget_ledger().await?;
                    if let Some((limit, maximum)) = config {
                        ledger.configure_images(limit, maximum).await.map_err(|e| {
                            format!("费用设置失败 / Budget configuration failed: {e}")
                        })?;
                    }
                    let (balance, maximum) = ledger.image_settings().await.map_err(|e| {
                        format!("费用设置不可用 / Budget settings unavailable: {e}")
                    })?;
                    Ok((balance.limit_microusd, balance.committed_microusd, maximum))
                },
                move |result| AppMessage::Imagegen(Message::BudgetLoaded(id, result)),
            );
        }
        Message::BudgetLoaded(id, result) if chat.imagegen.budget_job == Some(id) => {
            chat.imagegen.budget_job = None;
            match result {
                Ok((limit, committed, maximum)) => {
                    chat.imagegen.budget_limit = limit.to_string();
                    chat.imagegen.budget_maximum = maximum.to_string();
                    chat.imagegen.budget_balance = Some((limit, committed, maximum));
                    chat.status = "图片额度已读取；单次上界须由用户核实 / Image budget loaded; verify the per-request bound".into();
                }
                Err(error) => {
                    chat.imagegen.budget_balance = None;
                    chat.status = error;
                }
            }
        }
        Message::BudgetList(next) if chat.imagegen.budget_job.is_none() && !chat.pending => {
            let after = if next {
                chat.imagegen.budget_next
            } else {
                None
            };
            if next && after.is_none() {
                return Task::none();
            }
            let id = Uuid::new_v4();
            chat.imagegen.budget_job = Some(id);
            return Task::perform(
                async move {
                    budget_ledger()
                        .await?
                        .unsettled(after, 25)
                        .await
                        .map_err(|e| {
                            format!("无法读取待核账请求 / Could not load pending requests: {e}")
                        })
                },
                move |result| AppMessage::Imagegen(Message::BudgetListLoaded(id, result)),
            );
        }
        Message::BudgetListLoaded(id, result) if chat.imagegen.budget_job == Some(id) => {
            chat.imagegen.budget_job = None;
            match result {
                Ok(page) => {
                    chat.imagegen.budget_items = page.items;
                    chat.imagegen.budget_next = page.next;
                    chat.status = "已读取待核账请求 / Pending requests loaded".into();
                }
                Err(error) => {
                    chat.imagegen.budget_items.clear();
                    chat.imagegen.budget_next = None;
                    chat.status = error;
                }
            }
        }
        Message::SettleId(value) if chat.imagegen.budget_job.is_none() && value.len() <= 36 => {
            chat.imagegen.settle_id = value;
            chat.imagegen.settle_confirmed = false;
        }
        Message::SettleAmount(value) if chat.imagegen.budget_job.is_none() && value.len() <= 19 => {
            chat.imagegen.settle_amount = value;
            chat.imagegen.settle_confirmed = false;
        }
        Message::SettleConfirmed(value) if chat.imagegen.budget_job.is_none() => {
            chat.imagegen.settle_confirmed = value
        }
        Message::Settle if chat.imagegen.budget_job.is_none() && !chat.pending => {
            let (Ok(request_id), Ok(amount), true) = (
                Uuid::parse_str(&chat.imagegen.settle_id),
                chat.imagegen.settle_amount.parse::<i64>(),
                chat.imagegen.settle_confirmed,
            ) else {
                chat.status = "请填写请求 ID、已核实金额并确认 / Enter request ID, verified amount and confirmation".into();
                return Task::none();
            };
            if amount < 0 {
                chat.status = "金额不能为负 / Amount cannot be negative".into();
                return Task::none();
            }
            chat.imagegen.settle_confirmed = false;
            let id = Uuid::new_v4();
            chat.imagegen.budget_job = Some(id);
            return Task::perform(
                async move {
                    budget_ledger()
                        .await?
                        .settle(request_id, amount)
                        .await
                        .map_err(|e| format!("核账失败 / Settlement failed: {e}"))
                },
                move |result| AppMessage::Imagegen(Message::Settled(id, result)),
            );
        }
        Message::Settled(id, result) if chat.imagegen.budget_job == Some(id) => {
            chat.imagegen.budget_job = None;
            match result {
                Ok(()) => {
                    chat.imagegen.budget_balance = None;
                    chat.imagegen.budget_items.clear();
                    chat.imagegen.budget_next = None;
                    chat.imagegen.settle_id.clear();
                    chat.imagegen.settle_amount.clear();
                    chat.status =
                        "已记录核实金额；请刷新额度 / Verified charge recorded; refresh balance"
                            .into();
                }
                Err(error) => chat.status = error,
            }
        }
        Message::Prompt(value)
            if chat.imagegen.task.is_none() && chat.imagegen.regenerate.is_none() =>
        {
            chat.imagegen.prompt = value
        }
        Message::ClearRegeneration if chat.imagegen.task.is_none() => {
            chat.imagegen.regenerate = None;
            chat.imagegen.prompt.clear();
        }
        Message::SaveUnattached if chat.imagegen.save_job.is_none() => {
            let Some(result) = &chat.imagegen.unattached else {
                return Task::none();
            };
            let id = result.id;
            let name = result.format.name();
            chat.imagegen.save_job = Some(id);
            return Task::perform(
                async move {
                    rfd::AsyncFileDialog::new()
                        .set_file_name(name)
                        .save_file()
                        .await
                        .map(|file| file.path().to_owned())
                },
                move |path| AppMessage::Imagegen(Message::SavePath(id, path)),
            );
        }
        Message::SavePath(id, path) if chat.imagegen.save_job == Some(id) => {
            let Some(path) = path else {
                chat.imagegen.save_job = None;
                return Task::none();
            };
            let Some(result) = chat
                .imagegen
                .unattached
                .as_ref()
                .filter(|result| result.id == id)
            else {
                chat.imagegen.save_job = None;
                return Task::none();
            };
            let bytes = result.bytes.clone();
            return Task::perform(
                async move {
                    tokio::task::spawn_blocking(move || {
                        crate::transfer::write_bytes_new(&path, bytes.as_slice())
                    })
                    .await
                    .map_err(|_| "文件保存失败 / File save worker failed".to_owned())?
                },
                move |result| AppMessage::Imagegen(Message::Saved(id, result)),
            );
        }
        Message::Saved(id, result) if chat.imagegen.save_job == Some(id) => {
            chat.imagegen.save_job = None;
            match result {
                Ok(()) => {
                    chat.imagegen.unattached = None;
                    chat.status = "图片已明文保存 / Image saved without encryption".into();
                }
                Err(error) => {
                    chat.status = error;
                }
            }
        }
        Message::DiscardUnattached if chat.imagegen.save_job.is_none() => {
            chat.imagegen.unattached = None;
        }
        Message::Generate
            if !chat.pending && chat.editing.is_none() && chat.imagegen.task.is_none() =>
        {
            if chat.imagegen.budget_job.is_some() {
                chat.status = "正在更新图片费用设置 / Updating image budget".into();
                return Task::none();
            }
            if chat.imagegen.unattached.is_some() {
                chat.status =
                    "请先保存或丢弃未加入对话的图片 / Save or discard the unattached image first"
                        .into();
                return Task::none();
            }
            if chat.imagegen.streaming && chat.imagegen.format == ImageFormat::Gif {
                chat.status =
                    "GIF 暂不支持流式预览 / GIF does not support streaming preview".into();
                return Task::none();
            }
            if chat.connection != ConnectionChoice::Byok || chat.storage == StorageChoice::Synced {
                chat.status = "图片生成仅支持 BYOK 的本地或临时模式 / Image generation requires BYOK local or temporary mode".into();
                return Task::none();
            }
            let parent = chat.cursor.leaf();
            if chat.imagegen.regenerate.is_none()
                && parent
                    .and_then(|id| chat.conversation.get(id))
                    .is_some_and(|m| m.role != Role::Assistant)
            {
                chat.status =
                    "请先选择助手回复或新对话 / Select an assistant response or a new conversation"
                        .into();
                return Task::none();
            }
            let Some(model) = chat
                .imagegen
                .model
                .as_ref()
                .and_then(|id| chat.catalog.models.get(id))
                .filter(|m| openai_images::supports_model(m))
                .cloned()
            else {
                chat.status = "图片模型不可用 / Image model unavailable".into();
                return Task::none();
            };
            let request = request(
                chat.imagegen.prompt.clone(),
                chat.imagegen.format,
                chat.imagegen.quality,
                &chat.imagegen.size,
            );
            if request.body(&model).is_err() || chat.imagegen.key.trim().is_empty() {
                chat.status = "请输入有效提示词、密钥和尺寸（如 1024x1024） / Enter a valid prompt, key and size (e.g. 1024x1024)".into();
                return Task::none();
            }
            let sources = selected_sources(chat);
            let edit = if chat.imagegen.edit_mode || !sources.is_empty() {
                let images = sources
                    .iter()
                    .map(|source| {
                        let Content::Attachment { id, media_type, .. } = source else {
                            return Err("图片输入无效 / Invalid image input".to_owned());
                        };
                        let image = chat
                            .images
                            .resolve(*id)
                            .map_err(|_| "图片输入不可用 / Image input unavailable".to_owned())?;
                        if image.media_type != *media_type {
                            return Err("图片类型不一致 / Image type mismatch".to_owned());
                        }
                        Ok(EditImage::Inline {
                            media_type: image.media_type,
                            bytes: image.bytes,
                        })
                    })
                    .collect::<Result<Vec<_>, String>>();
                let images = match images {
                    Ok(images) => images,
                    Err(error) => {
                        chat.status = error;
                        return Task::none();
                    }
                };
                let edit = EditRequest {
                    options: request.clone(),
                    images,
                    mask: None,
                    markup: None,
                    input_fidelity: None,
                };
                if edit.body(&model).is_err() {
                    chat.status = "请选择 1–16 张 PNG、JPEG 或 WebP 草稿图片并检查模型设置 / Select 1–16 PNG, JPEG or WebP draft images and check model settings".into();
                    return Task::none();
                }
                Some(edit)
            } else {
                None
            };
            // Validate that both nodes can be inserted before sending a billable request.
            let mut probe = chat.conversation.clone();
            let policy = MemoryPolicy {
                read: false,
                write: false,
            };
            let regenerate = chat.imagegen.regenerate.clone();
            if regenerate
                .as_ref()
                .is_some_and(|job| !valid_regeneration(chat, job, &request.prompt))
            {
                chat.status = "原分支已改变，请重新选择图片回复 / Original branch changed; select the image response again".into();
                return Task::none();
            }
            let user = if let Some(job) = &regenerate {
                Ok(job.user)
            } else {
                let mut content = vec![Content::Text {
                    text: request.prompt.clone(),
                }];
                content.extend(sources.iter().cloned());
                probe.append(parent, Role::User, content, policy)
            };
            let valid = user
                .and_then(|id| {
                    probe.append(
                        Some(id),
                        Role::Assistant,
                        vec![Content::Text {
                            text: "image".into(),
                        }],
                        policy,
                    )
                })
                .is_ok();
            if !valid {
                chat.status = "无法在当前分支添加图片 / Cannot add image to this branch".into();
                return Task::none();
            }
            let Some((expected_limit, _, expected_maximum)) = chat.imagegen.budget_balance else {
                chat.status = "请先刷新图片额度并核实本次上界 / Refresh the image budget and verify this request's bound".into();
                return Task::none();
            };
            if chat.imagegen.budget_attestation.is_none()
                || chat.imagegen.budget_attestation != budget_fingerprint(chat)
            {
                chat.status = "请按当前模型、参数与输入重新核实费用上界 / Verify the cost bound for the current model, settings and inputs".into();
                return Task::none();
            }
            chat.imagegen.budget_attestation = None;
            let id = Uuid::new_v4();
            let key = Zeroizing::new(chat.imagegen.key.to_string());
            let prompt = request.prompt.clone();
            let (task, handle) = if chat.imagegen.streaming {
                Task::run(
                    iced::stream::channel(2, async move |mut sender| {
                        use futures_util::SinkExt;
                        let result: Result<Arc<Zeroizing<Vec<u8>>>, String> = async {
                            let client = ImageClient::new(key.to_string())
                                .map_err(|e| {
                                    format!("图片配置错误 / Image configuration error: {e}")
                                })?
                                .with_client_request_id(id);
                            let _budget_lease =
                                reserve_image(id, expected_limit, expected_maximum).await?;
                            let mut partial_sender = sender.clone();
                            let mut callback = move |partial: openai_images::PartialImage| {
                                if partial.bytes.len() <= chat_local::bundle::MAX_ATTACHMENT_BYTES {
                                    // Previews are optional. Drop them under backpressure rather than
                                    // buffering large images or interrupting a billable request.
                                    let _ = partial_sender.try_send(AppMessage::Imagegen(
                                        Message::Partial(
                                            id,
                                            partial.index,
                                            Arc::new(Zeroizing::new(partial.bytes)),
                                        ),
                                    ));
                                }
                            };
                            let result = if let Some(edit) = edit {
                                client.edit_stream(&model, &edit, 3, &mut callback).await
                            } else {
                                client
                                    .generate_stream(&model, &request, 3, &mut callback)
                                    .await
                            }
                            .map_err(|e| format!("图片生成失败 / Image generation failed: {e}"))?;
                            Ok(Arc::new(Zeroizing::new(result.bytes)))
                        }
                        .await;
                        let _ = sender
                            .send(AppMessage::Imagegen(Message::Completed(id, result)))
                            .await;
                    }),
                    |message| message,
                )
                .abortable()
            } else {
                Task::perform(
                    async move {
                        let client = ImageClient::new(key.to_string())
                            .map_err(|e| format!("图片配置错误 / Image configuration error: {e}"))?
                            .with_client_request_id(id);
                        let _budget_lease =
                            reserve_image(id, expected_limit, expected_maximum).await?;
                        let result = if let Some(edit) = edit {
                            client.edit(&model, &edit).await
                        } else {
                            client.generate(&model, &request).await
                        }
                        .map_err(|e| format!("图片生成失败 / Image generation failed: {e}"))?;
                        let image = result
                            .images
                            .into_iter()
                            .next()
                            .ok_or("未返回图片 / No image returned")?;
                        Ok(Arc::new(Zeroizing::new(image.bytes)))
                    },
                    move |result| AppMessage::Imagegen(Message::Completed(id, result)),
                )
                .abortable()
            };
            chat.imagegen.task = Some(Pending {
                id,
                handle,
                conversation: chat.conversation.id,
                parent,
                prompt,
                regenerate,
                format: chat.imagegen.format,
                sources,
            });
            chat.pending = true;
            chat.imagegen.budget_balance = None;
            chat.imagegen.preview = None;
            chat.imagegen.preview_job = None;
            chat.status = format!(
                "请求 {id} 正在生成；停止等待不保证停止计费 / Request {id} generating; stopping may not stop billing"
            );
            return task;
        }
        Message::Cancel if chat.imagegen.task.is_some() => {
            chat.imagegen.clear_chat();
            chat.pending = false;
            chat.status = "已停止等待；供应商可能仍处理并计费 / Stopped waiting; provider may still process and bill".into();
        }
        Message::Partial(id, index, bytes)
            if chat.imagegen.task.as_ref().is_some_and(|job| job.id == id)
                && chat.imagegen.preview_job.is_none() =>
        {
            chat.imagegen.preview_job = Some((id, index));
            return Task::perform(
                async move { crate::thumbnail::generate_isolated(bytes).await },
                move |result| AppMessage::Imagegen(Message::PreviewReady(id, index, result)),
            );
        }
        Message::PreviewReady(id, index, result)
            if chat.imagegen.preview_job == Some((id, index)) =>
        {
            chat.imagegen.preview_job = None;
            if chat.imagegen.task.as_ref().is_some_and(|job| job.id == id)
                && let Ok((width, height, pixels)) = result
                && (1..=160).contains(&width)
                && (1..=160).contains(&height)
                && pixels.len() == width as usize * height as usize * 4
            {
                chat.imagegen.preview = Some(iced::widget::image::Handle::from_rgba(
                    width, height, pixels,
                ));
            }
        }
        Message::Completed(id, result)
            if chat.imagegen.task.as_ref().is_some_and(|p| p.id == id) =>
        {
            let pending = chat.imagegen.task.take().expect("checked task");
            chat.pending = false;
            chat.imagegen.preview = None;
            chat.imagegen.preview_job = None;
            match result {
                Ok(bytes) => match commit(chat, &pending, bytes.as_slice().to_vec()) {
                    Ok(()) => {
                        chat.imagegen.prompt.clear();
                        chat.imagegen.regenerate = None;
                        chat.status =
                        "图片已添加到对话；请手动保存 / Image added to conversation; save manually"
                            .into();
                    }
                    Err(error) => {
                        if chat.conversation.id == pending.conversation
                            && chat.cursor.leaf() == pending.parent
                        {
                            chat.imagegen.unattached = Some(Unattached {
                                id: Uuid::new_v4(),
                                bytes,
                                format: pending.format,
                            });
                            chat.status = format!(
                                "{error}；图片未加入对话，可在面板另存 / Image not added to chat; save it from the panel"
                            );
                        } else {
                            chat.status = format!(
                                "{error}；生成请求可能已计费 / The request may have been billed"
                            );
                        }
                    }
                },
                Err(error) => {
                    chat.status =
                        format!("{error}；生成请求可能已计费 / The request may have been billed")
                }
            }
        }
        _ => {}
    }
    Task::none()
}
pub fn view(chat: &Chat) -> Element<'_, AppMessage> {
    let state = &chat.imagegen;
    let zh = chat.chinese;
    let mut panel = column![
        button(if zh { "生成图片" } else { "Generate image" })
            .on_press(AppMessage::Imagegen(Message::Toggle))
    ]
    .spacing(6);
    if state.open {
        if let Some(result) = &state.unattached {
            panel = panel.push(text(if zh { "图片未加入对话，暂存在内存中；另存会写入未加密文件。关闭面板或切换对话会丢弃它；已开始的文件写入可能继续。" } else { "The image was not added to the conversation and is held in memory. Saving writes an unencrypted file. Closing the panel or switching chats discards it; a file write already started may continue." }).size(12));
            panel = panel.push(
                row![
                    text(format!(
                        "{} · {} bytes",
                        result.format.name(),
                        result.bytes.len()
                    ))
                    .size(12),
                    button(if zh {
                        "明文另存"
                    } else {
                        "Save unencrypted"
                    })
                    .on_press_maybe(
                        state
                            .save_job
                            .is_none()
                            .then_some(AppMessage::Imagegen(Message::SaveUnattached))
                    ),
                    button(if zh { "丢弃" } else { "Discard" }).on_press_maybe(
                        state
                            .save_job
                            .is_none()
                            .then_some(AppMessage::Imagegen(Message::DiscardUnattached))
                    )
                ]
                .spacing(6),
            );
        }
        let models: Vec<_> = chat
            .catalog
            .by_capability(Capability::ImageGeneration)
            .filter(|(_, m)| openai_images::supports_model(m))
            .map(|(id, _)| id.to_owned())
            .collect();
        panel = panel.push(text(if zh { "图片、普通文本对话、记忆总结、搜索和抓取共用本机总额度；其他 BYOK 功能不受此额度限制。须自行核实单次上界覆盖所选模型与参数的所有费用，否则实际费用可能超限。失败或取消也保留预留。额度不覆盖其他设备、应用或供应商直接调用。提示词发送给 OpenAI；仅限 BYOK 本地/临时模式。附件合计最多 10 MiB。GIF 预览仅显示首帧。" } else { "Images, ordinary text chats, memory summaries, search and fetch share this device's total budget; other BYOK features are not covered. Verify the per-request bound covers all costs for the selected model and settings or actual charges may exceed it. Reservations remain on failure or cancellation. Other devices, applications and direct provider calls are not covered. Prompts are sent to OpenAI; BYOK local/temporary mode only. Attachments total at most 10 MiB. GIF previews show only the first frame." }).size(12));
        panel = panel.push(
            text(if zh {
                "本机总额度及图片上界（微美元；1 美元 = 1,000,000 微美元）"
            } else {
                "Local total and image bound (micro-USD; 1 USD = 1,000,000 micro-USD)"
            })
            .size(12),
        );
        panel = panel.push(
            row![
                text_input(
                    if zh { "总限额" } else { "Total limit" },
                    &state.budget_limit
                )
                .on_input(|v| AppMessage::Imagegen(Message::BudgetLimit(v))),
                text_input(
                    if zh {
                        "单次上界"
                    } else {
                        "Per-request bound"
                    },
                    &state.budget_maximum
                )
                .on_input(|v| AppMessage::Imagegen(Message::BudgetMaximum(v))),
                button(if zh { "保存限额" } else { "Save limit" }).on_press_maybe(
                    (state.budget_job.is_none() && !chat.pending)
                        .then_some(AppMessage::Imagegen(Message::BudgetApply))
                ),
                button(if zh { "刷新" } else { "Refresh" }).on_press_maybe(
                    (state.budget_job.is_none() && !chat.pending)
                        .then_some(AppMessage::Imagegen(Message::BudgetRefresh))
                )
            ]
            .spacing(6),
        );
        if let Some((limit, committed, maximum)) = state.budget_balance {
            panel = panel.push(
                text(format!(
                    "已结算与预留 / Settled + reserved: {committed} / {limit} µUSD · 上界 / Bound: {maximum} µUSD"
                ))
                .size(12),
            );
        }
        panel = panel.push(text(if zh { "只有在供应商确认此请求最终费用、且不会再产生费用后才能核账；不要把失败或取消视为零费用。本机 ID 仅供排查，供应商不保证可在账单中逐笔匹配。" } else { "Settle only after the provider confirms the final charge and no further charge can occur. Failure or cancellation does not imply zero cost. The local ID is for investigation; the provider may not expose it on individual invoices." }).size(12));
        panel = panel.push(
            row![
                button(if zh {
                    "待核账首页"
                } else {
                    "Pending first page"
                })
                .on_press_maybe(
                    (state.budget_job.is_none() && !chat.pending)
                        .then_some(AppMessage::Imagegen(Message::BudgetList(false)))
                ),
                button(if zh { "下一页" } else { "Next page" }).on_press_maybe(
                    (state.budget_job.is_none() && !chat.pending && state.budget_next.is_some())
                        .then_some(AppMessage::Imagegen(Message::BudgetList(true)))
                )
            ]
            .spacing(6),
        );
        for item in &state.budget_items {
            panel = panel.push(
                row![
                    button(text(item.request_id.to_string())).on_press_maybe(
                        (state.budget_job.is_none() && !chat.pending).then_some(
                            AppMessage::Imagegen(Message::SettleId(item.request_id.to_string()))
                        )
                    ),
                    text(format!(
                        "{} µUSD · UTC unix {}",
                        item.maximum_microusd,
                        item.created_unix
                            .map_or_else(|| "?".into(), |v| v.to_string())
                    ))
                    .size(12)
                ]
                .spacing(6),
            );
        }
        panel = panel.push(
            row![
                text_input(if zh { "请求 ID" } else { "Request ID" }, &state.settle_id)
                    .on_input(|v| AppMessage::Imagegen(Message::SettleId(v))),
                text_input(
                    if zh {
                        "已核实金额（微美元）"
                    } else {
                        "Verified charge (micro-USD)"
                    },
                    &state.settle_amount
                )
                .on_input(|v| AppMessage::Imagegen(Message::SettleAmount(v)))
            ]
            .spacing(6),
        );
        panel = panel.push(
            checkbox(state.settle_confirmed)
                .label(if zh {
                    "我已核实该请求的最终费用且不会再计费"
                } else {
                    "I verified the final charge and no further charge can occur"
                })
                .on_toggle(|v| AppMessage::Imagegen(Message::SettleConfirmed(v))),
        );
        panel = panel.push(
            button(if zh {
                "记录核实金额"
            } else {
                "Record verified charge"
            })
            .on_press_maybe(
                (state.budget_job.is_none() && !chat.pending && state.settle_confirmed)
                    .then_some(AppMessage::Imagegen(Message::Settle)),
            ),
        );
        panel = panel.push(
            row![
                pick_list(models, state.model.clone(), |v| AppMessage::Imagegen(
                    Message::Model(v)
                ))
                .placeholder("Image model"),
                text_input(
                    if zh {
                        "图片密钥（仅内存）"
                    } else {
                        "Image key (memory only)"
                    },
                    &state.key
                )
                .secure(true)
                .on_input(|v| AppMessage::Imagegen(Message::Key(v)))
            ]
            .spacing(6),
        );
        panel = panel.push(
            checkbox(state.streaming)
                .label(if zh {
                    "流式预览（GIF 不支持）"
                } else {
                    "Streaming preview (not available for GIF)"
                })
                .on_toggle(|v| AppMessage::Imagegen(Message::Streaming(v))),
        );
        if state.task.is_some() && state.streaming {
            panel = panel.push(
                text(if zh {
                    "预览只是暂定结果，完成前不会加入对话。"
                } else {
                    "Preview is provisional and is not added to the conversation before completion."
                })
                .size(12),
            );
            if let Some(handle) = &state.preview {
                panel = panel.push(iced::widget::image(handle.clone()).width(160).height(160));
            }
        }
        panel = panel.push(
            row![
                pick_list(ImageFormat::ALL, Some(state.format), |v| {
                    AppMessage::Imagegen(Message::Format(v))
                }),
                pick_list(Quality::ALL, Some(state.quality), |v| AppMessage::Imagegen(
                    Message::Quality(v)
                )),
                text_input(
                    if zh {
                        "尺寸：自动或 1024x1024"
                    } else {
                        "Size: auto or 1024x1024"
                    },
                    &state.size
                )
                .on_input(|v| AppMessage::Imagegen(Message::Size(v))),
            ]
            .spacing(6),
        );
        if let Some(regenerate) = &state.regenerate {
            panel = panel.push(
                text(if zh {
                    "重新生成原提示词（生成新分支）："
                } else {
                    "Regenerating the original prompt (new branch):"
                })
                .size(12),
            );
            panel = panel.push(text(&state.prompt).size(14));
            if !regenerate.sources.is_empty() {
                panel = panel.push(
                    text(if zh {
                        "将再次发送原始输入图片及其元数据："
                    } else {
                        "The original input images and metadata will be sent again:"
                    })
                    .size(12),
                );
                for source in &regenerate.sources {
                    if let Content::Attachment { name, .. } = source {
                        panel = panel.push(text(format!("📎 {name}")).size(12));
                    }
                }
            }
            panel = panel.push(
                button(if zh {
                    "取消重新生成"
                } else {
                    "Cancel regeneration"
                })
                .on_press_maybe(
                    state
                        .task
                        .is_none()
                        .then_some(AppMessage::Imagegen(Message::ClearRegeneration)),
                ),
            );
        } else {
            panel = panel.push(
                checkbox(state.edit_mode)
                    .label(if zh {
                        "编辑当前草稿中的图片"
                    } else {
                        "Edit images selected in the current draft"
                    })
                    .on_toggle(|v| AppMessage::Imagegen(Message::EditMode(v))),
            );
            if state.edit_mode {
                panel = panel.push(text(if zh { "以下图片及其元数据将发送给 OpenAI。仅支持 PNG、JPEG 和 WebP。" } else { "These images and their metadata will be sent to OpenAI. PNG, JPEG and WebP only." }).size(12));
                for (_, name) in chat.images.pending() {
                    panel = panel.push(text(format!("📎 {name}")).size(12));
                }
            }
            panel = panel.push(
                text_input(
                    if zh {
                        "描述要生成的图片"
                    } else {
                        "Describe the image"
                    },
                    &state.prompt,
                )
                .on_input(|v| AppMessage::Imagegen(Message::Prompt(v))),
            );
        }
        let verified = state.budget_attestation.is_some()
            && state.budget_attestation == budget_fingerprint(chat);
        panel = panel.push(
            checkbox(verified)
                .label(if zh {
                    "我已核实单次上界覆盖本次模型、参数与全部输入的费用"
                } else {
                    "I verified the bound covers this model, settings and all inputs"
                })
                .on_toggle(|v| AppMessage::Imagegen(Message::BudgetConfirm(v))),
        );
        panel = panel.push(
            row![
                button(if zh { "生成" } else { "Generate" }).on_press_maybe(
                    (!chat.pending && chat.editing.is_none() && state.unattached.is_none())
                        .then_some(AppMessage::Imagegen(Message::Generate))
                ),
                button(if zh { "停止等待" } else { "Stop waiting" }).on_press_maybe(
                    state
                        .task
                        .is_some()
                        .then_some(AppMessage::Imagegen(Message::Cancel))
                )
            ]
            .spacing(6),
        );
    }
    panel.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chat_providers::ImageResolver;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\nexample";
    fn pending(chat: &Chat) -> Pending {
        let (_, handle) = Task::<AppMessage>::none().abortable();
        Pending {
            id: Uuid::new_v4(),
            handle,
            conversation: chat.conversation.id,
            parent: chat.cursor.leaf(),
            prompt: "draw a bird".into(),
            regenerate: None,
            format: ImageFormat::Png,
            sources: Vec::new(),
        }
    }
    #[test]
    fn generated_attachment_round_trips_without_consuming_draft() {
        let mut chat = Chat {
            storage: StorageChoice::Local,
            ..Chat::default()
        };
        let draft_id = chat
            .images
            .add(&chat.conversation, "draft.png".into(), PNG.to_vec())
            .unwrap();
        let job = pending(&chat);
        commit(&mut chat, &job, PNG.to_vec()).unwrap();
        assert_eq!(chat.images.pending().next().unwrap().0, draft_id);
        let answer = chat.conversation.get(chat.cursor.leaf().unwrap()).unwrap();
        assert_eq!(answer.role, Role::Assistant);
        let Content::Attachment { id, .. } = &answer.content[0] else {
            panic!("expected image")
        };
        assert_eq!(chat.images.resolve(*id).unwrap().bytes, PNG);
        let bundle = chat.images.make_bundle(&chat.conversation).unwrap();
        let (tree, restored) = super::super::images::State::from_bundle(bundle).unwrap();
        let (restored_id, _, _) = tree.attachments().next().unwrap();
        assert_eq!(restored.resolve(restored_id).unwrap().bytes, PNG);
    }
    #[test]
    fn invalid_or_stale_result_does_not_change_conversation() {
        let mut chat = Chat {
            storage: StorageChoice::Local,
            ..Chat::default()
        };
        let job = pending(&chat);
        assert!(commit(&mut chat, &job, b"not an image".to_vec()).is_err());
        assert!(chat.cursor.leaf().is_none());
        assert_eq!(chat.conversation.attachments().count(), 0);
        assert!(commit(&mut chat, &job, b"\xff\xd8\xffjpeg".to_vec()).is_err());
        assert_eq!(chat.conversation.attachments().count(), 0);
        chat.storage = StorageChoice::Synced;
        assert!(commit(&mut chat, &job, PNG.to_vec()).is_err());
        assert!(chat.cursor.leaf().is_none());
    }
    #[test]
    fn image_settings_flow_into_request_and_saved_attachment() {
        let mut chat = Chat {
            storage: StorageChoice::Local,
            ..Chat::default()
        };
        let req = request("bird".into(), ImageFormat::Jpeg, Quality::High, "1536x1024");
        assert_eq!(req.output_format, Format::Jpeg);
        assert_eq!(req.quality.as_deref(), Some("high"));
        assert_eq!(req.size.as_deref(), Some("1536x1024"));
        let mut job = pending(&chat);
        job.format = ImageFormat::Jpeg;
        commit(&mut chat, &job, b"\xff\xd8\xffjpeg".to_vec()).unwrap();
        let (id, mime, name) = chat.conversation.attachments().next().unwrap();
        assert_eq!(mime, "image/jpeg");
        assert_eq!(name, "generated.jpg");
        assert_eq!(chat.images.resolve(id).unwrap().bytes, b"\xff\xd8\xffjpeg");
    }
    #[test]
    fn edited_branch_keeps_input_and_output_after_draft_is_cleared() {
        let mut chat = Chat {
            storage: StorageChoice::Local,
            ..Chat::default()
        };
        let source = chat
            .images
            .add(&chat.conversation, "source.png".into(), PNG.to_vec())
            .unwrap();
        let mut job = pending(&chat);
        job.sources = chat.images.content();
        commit(&mut chat, &job, PNG.to_vec()).unwrap();
        chat.images.remove(&chat.conversation, source);
        let bundle = chat.images.make_bundle(&chat.conversation).unwrap();
        let (tree, bytes) = bundle.into_parts();
        assert_eq!(tree.attachments().count(), 2);
        assert_eq!(bytes.len(), 2);
        assert_eq!(bytes.get(&source).unwrap().as_slice(), PNG);
    }
    #[test]
    fn regenerating_edit_uses_original_images_not_current_draft() {
        let mut chat = Chat {
            storage: StorageChoice::Local,
            ..Chat::default()
        };
        let original_image = chat
            .images
            .add(&chat.conversation, "original.png".into(), PNG.to_vec())
            .unwrap();
        let mut first = pending(&chat);
        first.sources = chat.images.content();
        commit(&mut chat, &first, PNG.to_vec()).unwrap();
        let original_answer = chat.cursor.leaf().unwrap();
        let user = chat
            .conversation
            .get(original_answer)
            .unwrap()
            .parent
            .unwrap();
        chat.images.remove(&chat.conversation, original_image);
        let other = chat
            .images
            .add(&chat.conversation, "other.png".into(), PNG.to_vec())
            .unwrap();
        let _ = super::super::update(&mut chat, AppMessage::Regenerate(original_answer));
        let sources = selected_sources(&chat);
        assert!(
            matches!(sources.as_slice(), [Content::Attachment { id, .. }] if *id == original_image)
        );
        assert_ne!(other, original_image);
        let mut retry = pending(&chat);
        retry.regenerate = chat.imagegen.regenerate.clone();
        retry.sources = sources;
        commit(&mut chat, &retry, PNG.to_vec()).unwrap();
        assert_eq!(chat.conversation.children(Some(user)).len(), 2);
        assert_eq!(chat.images.pending().next().unwrap().0, other);
        let (_, bytes) = chat
            .images
            .make_bundle(&chat.conversation)
            .unwrap()
            .into_parts();
        assert_eq!(bytes.len(), 3);
        assert!(bytes.contains_key(&original_image));
        assert!(!bytes.contains_key(&other));
    }
    #[test]
    fn missing_edit_source_does_not_leave_partial_branch() {
        let mut chat = Chat {
            storage: StorageChoice::Local,
            ..Chat::default()
        };
        let source = chat
            .images
            .add(&chat.conversation, "source.png".into(), PNG.to_vec())
            .unwrap();
        let mut job = pending(&chat);
        job.sources = chat.images.content();
        chat.images.remove(&chat.conversation, source);
        assert!(commit(&mut chat, &job, PNG.to_vec()).is_err());
        assert!(chat.cursor.leaf().is_none());
        assert_eq!(chat.conversation.attachments().count(), 0);
    }
    #[test]
    fn cancelled_result_is_ignored() {
        let mut chat = Chat {
            storage: StorageChoice::Local,
            ..Chat::default()
        };
        let job = pending(&chat);
        let id = job.id;
        chat.imagegen.task = Some(job);
        chat.pending = true;
        let _ = update(&mut chat, Message::Cancel);
        let _ = update(
            &mut chat,
            Message::Completed(id, Ok(Arc::new(Zeroizing::new(PNG.to_vec())))),
        );
        assert!(!chat.pending);
        assert!(chat.cursor.leaf().is_none());
    }
    #[test]
    fn settlement_requires_new_confirmation_when_amount_or_request_changes() {
        let mut chat = Chat::default();
        let _ = update(&mut chat, Message::SettleId(Uuid::new_v4().to_string()));
        let _ = update(&mut chat, Message::SettleAmount("5".into()));
        let _ = update(&mut chat, Message::SettleConfirmed(true));
        let _ = update(&mut chat, Message::SettleAmount("0".into()));
        assert!(!chat.imagegen.settle_confirmed);
        let _ = update(&mut chat, Message::Settle);
        assert!(chat.imagegen.budget_job.is_none());
        let _ = update(&mut chat, Message::SettleConfirmed(true));
        let _ = update(&mut chat, Message::SettleId(Uuid::new_v4().to_string()));
        assert!(!chat.imagegen.settle_confirmed);
    }
    #[test]
    fn image_bound_confirmation_tracks_inputs_and_saved_policy() {
        let mut chat = Chat {
            storage: StorageChoice::Local,
            ..Chat::default()
        };
        chat.imagegen.budget_balance = Some((100, 0, 40));
        chat.imagegen.budget_limit = "100".into();
        chat.imagegen.budget_maximum = "40".into();
        chat.imagegen.prompt = "bird".into();
        let _ = update(&mut chat, Message::BudgetConfirm(true));
        assert!(chat.imagegen.budget_attestation.is_some());
        assert_eq!(chat.imagegen.budget_attestation, budget_fingerprint(&chat));
        chat.imagegen.prompt = "a different image".into();
        assert_ne!(chat.imagegen.budget_attestation, budget_fingerprint(&chat));
        chat.imagegen.prompt = "bird".into();
        chat.imagegen.edit_mode = true;
        assert_ne!(chat.imagegen.budget_attestation, budget_fingerprint(&chat));
        chat.imagegen.edit_mode = false;
        chat.imagegen.budget_maximum = "1".into();
        assert!(budget_fingerprint(&chat).is_none());
    }
    #[test]
    fn preview_is_provisional_and_late_results_are_discarded() {
        let mut chat = Chat {
            storage: StorageChoice::Local,
            ..Chat::default()
        };
        let job = pending(&chat);
        let id = job.id;
        chat.imagegen.task = Some(job);
        chat.pending = true;
        let _ = update(
            &mut chat,
            Message::Partial(id, 0, Arc::new(Zeroizing::new(PNG.to_vec()))),
        );
        assert_eq!(chat.imagegen.preview_job, Some((id, 0)));
        let _ = update(
            &mut chat,
            Message::PreviewReady(id, 0, Ok((1, 1, vec![0, 0, 0, 255]))),
        );
        assert!(chat.imagegen.preview.is_some());
        assert!(chat.cursor.leaf().is_none());
        let _ = update(
            &mut chat,
            Message::Partial(id, 1, Arc::new(Zeroizing::new(PNG.to_vec()))),
        );
        let _ = update(&mut chat, Message::Cancel);
        let _ = update(
            &mut chat,
            Message::PreviewReady(id, 1, Ok((1, 1, vec![0, 0, 0, 255]))),
        );
        assert!(chat.imagegen.preview.is_none());
        assert!(chat.cursor.leaf().is_none());
    }
    #[test]
    fn oversized_result_is_recoverable_without_mutating_the_tree() {
        let mut chat = Chat {
            storage: StorageChoice::Local,
            ..Chat::default()
        };
        let job = pending(&chat);
        let id = job.id;
        chat.imagegen.task = Some(job);
        chat.pending = true;
        let mut bytes = vec![0; chat_local::bundle::MAX_ATTACHMENT_BYTES + 1];
        bytes[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        let _ = update(
            &mut chat,
            Message::Completed(id, Ok(Arc::new(Zeroizing::new(bytes)))),
        );
        assert!(chat.cursor.leaf().is_none());
        assert!(!chat.pending);
        let result = chat.imagegen.unattached.as_ref().unwrap();
        assert_eq!(
            result.bytes.len(),
            chat_local::bundle::MAX_ATTACHMENT_BYTES + 1
        );
        let recovery_id = result.id;
        chat.imagegen.save_job = Some(recovery_id);
        let _ = update(&mut chat, Message::Saved(recovery_id, Err("failed".into())));
        assert!(chat.imagegen.unattached.is_some());
        let _ = update(&mut chat, Message::DiscardUnattached);
        assert!(chat.imagegen.unattached.is_none());
    }
    #[test]
    fn regeneration_keeps_original_branch_and_rejects_stale_selection() {
        let mut chat = Chat {
            storage: StorageChoice::Local,
            ..Chat::default()
        };
        let first = pending(&chat);
        commit(&mut chat, &first, PNG.to_vec()).unwrap();
        let original = chat.cursor.leaf().unwrap();
        let user = chat.conversation.get(original).unwrap().parent.unwrap();
        let _ = super::super::update(&mut chat, AppMessage::Regenerate(original));
        assert!(chat.imagegen.open);
        assert!(!chat.pending);
        assert_eq!(chat.imagegen.prompt, "draw a bird");
        let mut retry = pending(&chat);
        retry.regenerate = chat.imagegen.regenerate.clone();
        commit(&mut chat, &retry, PNG.to_vec()).unwrap();
        let new_answer = chat.cursor.leaf().unwrap();
        assert_ne!(original, new_answer);
        assert_eq!(
            chat.conversation.get(new_answer).unwrap().parent,
            Some(user)
        );
        assert_eq!(chat.conversation.children(Some(user)).len(), 2);
        assert_eq!(
            chat.images
                .make_bundle(&chat.conversation)
                .unwrap()
                .into_parts()
                .1
                .len(),
            2
        );
        assert!(commit(&mut chat, &retry, PNG.to_vec()).is_err());
        assert_eq!(chat.conversation.children(Some(user)).len(), 2);
    }
}
