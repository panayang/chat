//! Explicit BYOK OCR workflow. Files and results stay in memory until the user
//! chooses to insert a page into the current draft.
use super::{Capability, Catalog, Chat, Message as AppMessage};
use chat_providers::deepseek_tools::{DeepSeekTools, OcrPurpose, OcrResponse};
use iced::{
    Element, Length, Task,
    widget::{button, column, pick_list, row, scrollable, text, text_input},
};
use std::{fmt, path::PathBuf, sync::Arc};
use uuid::Uuid;
use zeroize::Zeroizing;

const MAX_FILE: usize = 100 * 1024 * 1024;
const MAX_DRAFT: usize = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    Text,
    Layout,
}
impl fmt::Display for Purpose {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Text => "文字识别 / Text",
            Self::Layout => "版面识别 / Layout",
        })
    }
}
impl Purpose {
    const ALL: [Self; 2] = [Self::Text, Self::Layout];
    fn provider(self) -> OcrPurpose {
        match self {
            Self::Text => OcrPurpose::Text,
            Self::Layout => OcrPurpose::RichLayout,
        }
    }
}
#[derive(Clone)]
pub enum Message {
    Toggle,
    Model(String),
    Key(String),
    Purpose(Purpose),
    Choose,
    Chosen(Uuid, Option<PathBuf>),
    Prepared(Uuid, Result<Prepared, String>),
    Budget(super::tool_budget::Message),
    Run,
    Cancel,
    Completed(Uuid, Result<ResultPages, String>),
    Previous,
    Next,
    Insert,
}
#[derive(Clone)]
pub struct ResultPages {
    pages: Vec<(String, bool)>,
}
#[derive(Clone)]
pub struct Prepared {
    bytes: Arc<Zeroizing<Vec<u8>>>,
    digest: [u8; 32],
}

pub struct State {
    pub open: bool,
    model: Option<String>,
    key: Zeroizing<String>,
    purpose: Purpose,
    path: Option<PathBuf>,
    choosing: Option<Uuid>,
    task: Option<(Uuid, iced::task::Handle)>,
    result: Option<ResultPages>,
    page: usize,
    loading: Option<Uuid>,
    prepared: Option<Prepared>,
    budget: super::tool_budget::State,
}
impl State {
    pub fn new(catalog: &Catalog) -> Self {
        Self {
            open: false,
            model: default_model(catalog),
            key: Zeroizing::new(String::new()),
            purpose: Purpose::Text,
            path: None,
            choosing: None,
            task: None,
            result: None,
            page: 0,
            loading: None,
            prepared: None,
            budget: super::tool_budget::State::default(),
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
        self.page = 0;
        self.choosing = None;
        self.loading = None;
        self.prepared = None;
        self.budget.clear_approval();
    }
    fn cancel(&mut self) {
        if let Some((_, handle)) = self.task.take() {
            handle.abort();
        }
    }
}
impl Drop for State {
    fn drop(&mut self) {
        self.cancel();
    }
}
fn default_model(catalog: &Catalog) -> Option<String> {
    if let Some(route) = catalog.routes.get("ocr") {
        return Some(route.model.clone()).filter(|id| {
            catalog
                .models
                .get(id)
                .is_some_and(|m| chat_providers::supports(m, Capability::Ocr))
        });
    }
    catalog
        .by_capability(Capability::Ocr)
        .find(|(_, m)| chat_providers::supports(m, Capability::Ocr))
        .map(|(id, _)| id.to_owned())
}
fn pages(response: OcrResponse) -> Result<ResultPages, String> {
    if response.pages.is_empty() {
        return Err("未返回页面 / No pages returned".into());
    }
    Ok(ResultPages {
        pages: response
            .pages
            .into_iter()
            .map(|page| (page.text, page.finish_reason == "length"))
            .collect(),
    })
}
fn prepare(bytes: Vec<u8>) -> Result<Prepared, String> {
    use sha2::{Digest, Sha256};
    let bytes = Zeroizing::new(bytes);
    if bytes.is_empty() || bytes.len() > MAX_FILE {
        return Err("文件为空或超过大小限制 / File is empty or exceeds size limit".into());
    }
    let digest = Sha256::digest(bytes.as_slice()).into();
    Ok(Prepared {
        bytes: Arc::new(bytes),
        digest,
    })
}
fn budget_fingerprint(chat: &Chat) -> Option<[u8; 32]> {
    use sha2::{Digest, Sha256};
    let state = &chat.ocr;
    let (limit, maximum) = state.budget.settings()?;
    let file = state.prepared.as_ref()?;
    let model_key = state.model.as_ref()?;
    let model = chat.catalog.models.get(model_key)?;
    if state.key.trim().is_empty() || !chat_providers::supports(model, Capability::Ocr) {
        return None;
    }
    let data = serde_json::json!({"task":"ocr","model":model_key,"provider":model.provider,"protocol":model.protocol,"endpoint":model.endpoint,"digest":file.digest,"bytes":file.bytes.len(),"purpose":format!("{:?}",state.purpose),"limit":limit,"maximum":maximum});
    let mut hash = Sha256::new();
    hash.update(serde_json::to_vec(&data).ok()?);
    hash.update(state.key.as_bytes());
    Some(hash.finalize().into())
}
pub fn update(chat: &mut Chat, message: Message) -> Task<AppMessage> {
    match message {
        Message::Budget(event) if chat.ocr.task.is_none() && chat.ocr.loading.is_none() => {
            let fingerprint = budget_fingerprint(chat);
            return super::tool_budget::update(
                &mut chat.ocr.budget,
                event,
                "ocr",
                fingerprint,
                &mut chat.status,
            )
            .map(|event| AppMessage::Ocr(Message::Budget(event)));
        }
        Message::Toggle => {
            if chat.ocr.open {
                let was_pending = chat.ocr.task.is_some();
                chat.ocr.clear_chat();
                chat.status = if was_pending {
                    "已停止等待；供应商可能仍处理并计费 / Stopped waiting; provider may still process and bill"
                } else {
                    "已丢弃 OCR 文件和结果 / OCR file and result discarded"
                }.into();
            }
            chat.ocr.open = !chat.ocr.open;
        }
        Message::Model(id) if chat.ocr.task.is_none() => {
            if chat.ocr.model.as_ref() != Some(&id) {
                chat.ocr.key.clear();
                chat.ocr.result = None;
                chat.ocr.page = 0;
            }
            chat.ocr.model = Some(id);
        }
        Message::Key(value) if chat.ocr.task.is_none() => chat.ocr.key = Zeroizing::new(value),
        Message::Purpose(purpose) if chat.ocr.task.is_none() => {
            if chat.ocr.purpose != purpose {
                chat.ocr.result = None;
                chat.ocr.page = 0;
            }
            chat.ocr.purpose = purpose;
        }
        Message::Choose
            if chat.ocr.task.is_none()
                && chat.ocr.choosing.is_none()
                && chat.ocr.loading.is_none() =>
        {
            let picker_id = Uuid::new_v4();
            chat.ocr.choosing = Some(picker_id);
            return Task::perform(
                async {
                    rfd::AsyncFileDialog::new()
                        .add_filter(
                            "Documents and images",
                            &[
                                "pdf", "doc", "docx", "ppt", "pptx", "png", "jpg", "jpeg", "webp",
                                "gif", "bmp", "tif", "tiff",
                            ],
                        )
                        .pick_file()
                        .await
                        .map(|file| file.path().to_owned())
                },
                move |path| AppMessage::Ocr(Message::Chosen(picker_id, path)),
            );
        }
        Message::Chosen(id, path) if chat.ocr.choosing == Some(id) => {
            chat.ocr.choosing = None;
            if let Some(path) = path {
                chat.ocr.path = Some(path.clone());
                chat.ocr.result = None;
                chat.ocr.page = 0;
                chat.ocr.prepared = None;
                chat.ocr.budget.clear_approval();
                chat.ocr.loading = Some(id);
                chat.status = "正在读取文档快照 / Preparing a document snapshot".into();
                return Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            prepare(crate::tool_file::read_file(&path, MAX_FILE)?.1)
                        })
                        .await
                        .map_err(|_| "文件读取失败 / File worker failed".to_owned())?
                    },
                    move |result| AppMessage::Ocr(Message::Prepared(id, result)),
                );
            }
        }
        Message::Prepared(id, result) if chat.ocr.loading == Some(id) => {
            chat.ocr.loading = None;
            match result {
                Ok(file) => {
                    chat.ocr.prepared = Some(file);
                    chat.status =
                        "文档快照已加载；请核实识别费用 / Document snapshot ready; verify OCR cost"
                            .into();
                }
                Err(error) => {
                    chat.ocr.prepared = None;
                    chat.status = error;
                }
            }
        }
        Message::Run
            if chat.ocr.task.is_none()
                && chat.ocr.choosing.is_none()
                && chat.ocr.loading.is_none() =>
        {
            let Some(file) = chat.ocr.prepared.clone() else {
                chat.status = "请先准备文件 / Prepare a file first".into();
                return Task::none();
            };
            let Some(model) = chat
                .ocr
                .model
                .as_ref()
                .and_then(|id| chat.catalog.models.get(id))
                .filter(|m| chat_providers::supports(m, Capability::Ocr))
                .cloned()
            else {
                chat.status = "OCR 模型不可用 / OCR model unavailable".into();
                return Task::none();
            };
            if chat.ocr.key.trim().is_empty() {
                chat.status = "请输入 OCR 密钥 / Enter an OCR key".into();
                return Task::none();
            }
            let fingerprint = budget_fingerprint(chat);
            let (limit, maximum) = match chat.ocr.budget.consume(fingerprint) {
                Ok(values) => values,
                Err(error) => {
                    chat.status = error.into();
                    return Task::none();
                }
            };
            let key = Zeroizing::new(chat.ocr.key.to_string());
            let purpose = chat.ocr.purpose;
            let id = Uuid::new_v4();
            chat.ocr.result = None;
            chat.status = "正在上传并识别；取消后供应商仍可能计费 / Uploading and recognizing; cancellation may still be billed".into();
            let (task, handle) = Task::perform(
                async move {
                    let client = DeepSeekTools::new("https://api.deepseek.com", key.to_string())
                        .map_err(|e| format!("OCR 配置错误 / OCR configuration error: {e}"))?;
                    let _budget_lease =
                        super::tool_budget::reserve("ocr", id, limit, maximum).await?;
                    let response = client
                        .ocr(
                            &model,
                            "document",
                            file.bytes.as_slice().to_vec(),
                            purpose.provider(),
                        )
                        .await
                        .map_err(|e| format!("OCR 失败 / OCR failed: {e}"))?;
                    pages(response)
                },
                move |result| AppMessage::Ocr(Message::Completed(id, result)),
            )
            .abortable();
            chat.ocr.task = Some((id, handle));
            return task;
        }
        Message::Cancel => {
            chat.ocr.cancel();
            chat.status = "已停止等待；供应商可能仍处理并计费 / Stopped waiting; provider may still process and bill".into();
        }
        Message::Completed(id, result)
            if chat
                .ocr
                .task
                .as_ref()
                .is_some_and(|(current, _)| *current == id) =>
        {
            chat.ocr.task = None;
            match result {
                Ok(pages) => {
                    chat.ocr.result = Some(pages);
                    chat.ocr.page = 0;
                    chat.status = "OCR 完成；检查页面后可插入草稿 / OCR complete; review pages before inserting".into();
                }
                Err(error) => chat.status = error,
            }
        }
        Message::Previous => chat.ocr.page = chat.ocr.page.saturating_sub(1),
        Message::Next => {
            if let Some(result) = &chat.ocr.result {
                chat.ocr.page = (chat.ocr.page + 1).min(result.pages.len().saturating_sub(1));
            }
        }
        Message::Insert if !chat.pending && chat.editing.is_none() => {
            if let Some((value, truncated)) = chat
                .ocr
                .result
                .as_ref()
                .and_then(|r| r.pages.get(chat.ocr.page))
            {
                let old = chat.draft.text();
                let marker = if *truncated {
                    "\n[OCR page incomplete / OCR 页面不完整]\n"
                } else {
                    "\n"
                };
                if old
                    .len()
                    .saturating_add(value.len())
                    .saturating_add(marker.len())
                    > MAX_DRAFT
                {
                    chat.status = "页面过大，无法插入草稿 / Page too large for draft".into();
                } else {
                    chat.draft = iced::widget::text_editor::Content::with_text(&format!(
                        "{old}{marker}{value}"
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
    let state = &chat.ocr;
    let zh = chat.chinese;
    let mut panel = column![
        button(if zh { "文档识别" } else { "Document OCR" })
            .on_press(AppMessage::Ocr(Message::Toggle))
    ]
    .spacing(6);
    if state.open {
        let models: Vec<_> = chat
            .catalog
            .by_capability(Capability::Ocr)
            .filter(|(_, model)| chat_providers::supports(model, Capability::Ocr))
            .map(|(id, _)| id.to_owned())
            .collect();
        panel = panel.push(text(if zh { "文件将直接发送到 DeepSeek；可能产生费用，停止等待不会取消已提交的识别。结果可能不完整或含不可信内容。" } else { "The file is sent directly to DeepSeek and may incur charges. Stopping does not cancel submitted recognition. Output may be incomplete or untrusted." }).size(12));
        panel = panel.push(
            row![
                pick_list(models, state.model.clone(), |v| AppMessage::Ocr(
                    Message::Model(v)
                ))
                .placeholder("OCR"),
                text_input(
                    if zh {
                        "OCR 密钥（仅内存）"
                    } else {
                        "OCR key (memory only)"
                    },
                    &state.key
                )
                .secure(true)
                .on_input(|v| AppMessage::Ocr(Message::Key(v))),
                pick_list(Purpose::ALL, Some(state.purpose), |v| AppMessage::Ocr(
                    Message::Purpose(v)
                ))
            ]
            .spacing(6),
        );
        panel = panel.push(text(if zh { "所选文件先读取到内存，后续文件变化不会改变上传内容；上传时可能额外复制文件。请自行核对页数和识别用途，确保单次上界覆盖全部费用。" } else { "The selected file is snapshotted in memory; later changes do not affect the upload. Uploading may require another copy. Verify the page count and OCR purpose so the bound covers the entire request." }).size(12));
        panel = panel.push(
            super::tool_budget::view(
                &state.budget,
                zh,
                if zh { "文档识别" } else { "Document OCR" },
                budget_fingerprint(chat),
                state.task.is_some() || state.loading.is_some(),
            )
            .map(|event| AppMessage::Ocr(Message::Budget(event))),
        );
        panel = panel.push(
            row![
                button(if zh { "选择文件" } else { "Choose file" }).on_press_maybe(
                    (state.task.is_none() && state.choosing.is_none() && state.loading.is_none())
                        .then_some(AppMessage::Ocr(Message::Choose))
                ),
                button(if zh { "开始识别" } else { "Recognize" }).on_press_maybe(
                    (state.task.is_none()
                        && state.choosing.is_none()
                        && state.loading.is_none()
                        && state.prepared.is_some())
                    .then_some(AppMessage::Ocr(Message::Run))
                ),
                button(if zh { "停止等待" } else { "Stop waiting" }).on_press_maybe(
                    state
                        .task
                        .is_some()
                        .then_some(AppMessage::Ocr(Message::Cancel))
                )
            ]
            .spacing(6),
        );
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
        if let Some(result) = &state.result
            && let Some((value, incomplete)) = result.pages.get(state.page)
        {
            let mut preview: String = value.chars().take(1500).collect();
            if value.chars().count() > 1500 {
                preview.push_str("\n…");
            }
            panel = panel.push(
                row![
                    button("‹").on_press_maybe(
                        (state.page > 0).then_some(AppMessage::Ocr(Message::Previous))
                    ),
                    text(format!(
                        "{} / {}{}",
                        state.page + 1,
                        result.pages.len(),
                        if *incomplete {
                            " · incomplete / 不完整"
                        } else {
                            ""
                        }
                    ))
                    .size(12),
                    button("›").on_press_maybe(
                        (state.page + 1 < result.pages.len())
                            .then_some(AppMessage::Ocr(Message::Next))
                    ),
                    button(if zh {
                        "插入本页草稿"
                    } else {
                        "Insert page into draft"
                    })
                    .on_press_maybe(
                        (!chat.pending && chat.editing.is_none())
                            .then_some(AppMessage::Ocr(Message::Insert))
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

    #[test]
    fn document_snapshot_and_purpose_are_bound_to_budget_confirmation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("page.pdf");
        std::fs::write(&path, b"first version").unwrap();
        let mut chat = Chat::default();
        chat.ocr.key = Zeroizing::new("key".into());
        chat.ocr.prepared =
            Some(prepare(crate::tool_file::read_file(&path, MAX_FILE).unwrap().1).unwrap());
        super::super::tool_budget::approve_for_test(&mut chat.ocr.budget, [0; 32]);
        let _ = update(
            &mut chat,
            Message::Budget(super::super::tool_budget::Message::Confirm(true)),
        );
        assert!(budget_fingerprint(&chat).is_some());
        std::fs::write(&path, b"changed content").unwrap();
        assert_eq!(
            chat.ocr.prepared.as_ref().unwrap().bytes.as_slice(),
            b"first version"
        );
        let _ = update(&mut chat, Message::Purpose(Purpose::Layout));
        let _ = update(&mut chat, Message::Run);
        assert!(chat.ocr.task.is_none());
        let _ = update(
            &mut chat,
            Message::Budget(super::super::tool_budget::Message::Confirm(true)),
        );
        let task = update(&mut chat, Message::Run);
        assert!(chat.ocr.task.is_some());
        drop(task);
    }
    #[test]
    fn cleared_context_rejects_late_document_snapshot() {
        let mut chat = Chat::default();
        let id = Uuid::new_v4();
        chat.ocr.loading = Some(id);
        chat.ocr.clear_chat();
        let _ = update(
            &mut chat,
            Message::Prepared(id, Ok(prepare(b"document".to_vec()).unwrap())),
        );
        assert!(chat.ocr.prepared.is_none());
    }

    #[test]
    fn files_are_bounded_and_regular() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("page.pdf");
        std::fs::write(&path, b"sample").unwrap();
        assert_eq!(
            crate::tool_file::read_file(&path, MAX_FILE).unwrap().1,
            b"sample"
        );
        assert!(crate::tool_file::read_file(dir.path(), MAX_FILE).is_err());
        std::fs::File::create(&path)
            .unwrap()
            .set_len((MAX_FILE + 1) as u64)
            .unwrap();
        assert!(crate::tool_file::read_file(&path, MAX_FILE).is_err());
        std::fs::File::create(&path).unwrap();
        assert!(crate::tool_file::read_file(&path, MAX_FILE).is_err());
        #[cfg(target_os = "linux")]
        {
            let fifo = dir.path().join("pipe.pdf");
            assert!(
                std::process::Command::new("mkfifo")
                    .arg(&fifo)
                    .status()
                    .unwrap()
                    .success()
            );
            assert!(crate::tool_file::read_file(&fifo, MAX_FILE).is_err());
        }
    }

    #[test]
    fn page_insertion_is_explicit_and_stale_results_are_rejected() {
        let mut chat = Chat {
            draft: iced::widget::text_editor::Content::with_text("Question:"),
            ..Chat::default()
        };
        let id = Uuid::new_v4();
        let (_, handle) = Task::<AppMessage>::none().abortable();
        chat.ocr.task = Some((id, handle));
        let pages = ResultPages {
            pages: vec![("first page".into(), false), ("partial page".into(), true)],
        };
        let _ = update(&mut chat, Message::Completed(id, Ok(pages.clone())));
        assert_eq!(chat.draft.text(), "Question:");
        let _ = update(&mut chat, Message::Next);
        let _ = update(&mut chat, Message::Insert);
        assert!(chat.draft.text().contains("partial page"));
        assert!(chat.draft.text().contains("OCR page incomplete"));
        chat.ocr.clear_chat();
        let _ = update(&mut chat, Message::Completed(id, Ok(pages)));
        assert!(chat.ocr.result.is_none());
        let picker = Uuid::new_v4();
        chat.ocr.choosing = Some(Uuid::new_v4());
        let _ = update(&mut chat, Message::Chosen(picker, Some("stale.pdf".into())));
        assert!(chat.ocr.path.is_none());
    }

    #[test]
    fn closing_or_replacing_context_discards_pending_ocr() {
        let mut chat = Chat::default();
        chat.ocr.open = true;
        let id = Uuid::new_v4();
        let (_, handle) = Task::<AppMessage>::none().abortable();
        chat.ocr.task = Some((id, handle));
        chat.ocr.path = Some("private.pdf".into());
        let _ = update(&mut chat, Message::Toggle);
        assert!(chat.ocr.task.is_none());
        assert!(chat.ocr.path.is_none());
        let _ = update(
            &mut chat,
            Message::Completed(
                id,
                Ok(ResultPages {
                    pages: vec![("stale".into(), false)],
                }),
            ),
        );
        assert!(chat.ocr.result.is_none());

        chat.ocr.path = Some("other.pdf".into());
        chat.ocr.result = Some(ResultPages {
            pages: vec![("private".into(), false)],
        });
        chat.pending = true;
        let imported = super::super::Conversation::new("Imported")
            .to_json()
            .unwrap();
        let _ = super::super::update(&mut chat, AppMessage::ClipboardRead(Some(imported)));
        assert!(chat.ocr.path.is_none());
        assert!(chat.ocr.result.is_none());
    }

    #[test]
    fn changing_ocr_purpose_discards_previous_result() {
        let mut chat = Chat::default();
        chat.ocr.result = Some(ResultPages {
            pages: vec![("previous".into(), false)],
        });
        let _ = update(&mut chat, Message::Purpose(Purpose::Layout));
        assert!(chat.ocr.result.is_none());
    }
}
