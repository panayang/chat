//! Explicit BYOK search; results are untrusted and are inserted only on request.
use super::{Capability, Catalog, Chat, Message as AppMessage};
use chat_providers::deepseek_tools::{DeepSeekTools, SearchRequest, SearchResponse};
use chat_providers::search::bounded;
use iced::{
    Element, Length, Task,
    widget::{button, checkbox, column, pick_list, row, scrollable, text, text_input},
};
use uuid::Uuid;
use zeroize::Zeroizing;

const MAX_DRAFT: usize = 1024 * 1024;
#[derive(Clone)]
pub enum Message {
    Toggle,
    Model(String),
    Key(String),
    Query(String),
    ManualUrl(String),
    Count(String),
    OriginalQuestion(String),
    Localization(String),
    IncludeContent(bool),
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    SearchBudget(super::tool_budget::Message),
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    FetchBudget(super::tool_budget::Message),
    Run,
    Cancel,
    Completed(Uuid, Result<Vec<Item>, String>),
    Fetch,
    FetchManual,
    Fetched(
        Uuid,
        Option<usize>,
        String,
        Result<(String, String), String>,
    ),
    Previous,
    Next,
    Insert,
}
#[derive(Clone)]
pub struct Item {
    title: String,
    url: String,
    snippet: String,
    summary: String,
    content: String,
}
pub struct State {
    pub open: bool,
    model: Option<String>,
    key: Zeroizing<String>,
    query: String,
    manual_url: String,
    count: String,
    original_question: String,
    localization: String,
    include_content: bool,
    task: Option<(Uuid, iced::task::Handle)>,
    results: Vec<Item>,
    selected: usize,
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    search_budget: super::tool_budget::State,
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    fetch_budget: super::tool_budget::State,
}
impl State {
    pub fn new(catalog: &Catalog) -> Self {
        Self {
            open: false,
            model: default_model(catalog),
            key: Zeroizing::new(String::new()),
            query: String::new(),
            manual_url: String::new(),
            count: "5".into(),
            original_question: String::new(),
            localization: String::new(),
            include_content: false,
            task: None,
            results: Vec::new(),
            selected: 0,
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            search_budget: super::tool_budget::State::default(),
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            fetch_budget: super::tool_budget::State::default(),
        }
    }
    pub fn clear_chat(&mut self) {
        self.cancel();
        self.query.clear();
        self.manual_url.clear();
        self.original_question.clear();
        self.localization.clear();
        self.results.clear();
        self.selected = 0;
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        {
            self.search_budget.clear_approval();
            self.fetch_budget.clear_approval();
        }
    }
    pub fn reset_for_catalog(&mut self, catalog: &Catalog) {
        self.clear_chat();
        self.key.clear();
        self.model = default_model(catalog);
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
    if let Some(route) = catalog.routes.get("search") {
        return Some(route.model.clone()).filter(|id| {
            catalog
                .models
                .get(id)
                .is_some_and(|model| chat_providers::supports(model, Capability::Search))
        });
    }
    catalog
        .by_capability(Capability::Search)
        .find(|(_, model)| chat_providers::supports(model, Capability::Search))
        .map(|(id, _)| id.to_owned())
}
fn items(response: SearchResponse, requested: u8) -> Result<Vec<Item>, String> {
    if !(1..=50).contains(&requested) || response.results.len() > usize::from(requested) {
        return Err("搜索结果数量无效 / Invalid search result count".into());
    }
    Ok(response
        .results
        .into_iter()
        .map(|item| Item {
            title: bounded(&item.title, 300),
            url: chat_providers::search::result_url(&item.url),
            snippet: bounded(&item.snippet, 1500),
            summary: bounded(&item.summary, 4000),
            content: bounded(&item.content, 32000),
        })
        .collect())
}
#[cfg(any(target_os = "linux", target_os = "windows"))]
fn budget_fingerprint(chat: &Chat, fetch: bool) -> Option<[u8; 32]> {
    use sha2::{Digest, Sha256};
    let state = &chat.search;
    let (limit, maximum) = if fetch {
        state.fetch_budget.settings()?
    } else {
        state.search_budget.settings()?
    };
    let model_key = state.model.as_ref()?;
    let model = chat.catalog.models.get(model_key)?;
    if state.key.trim().is_empty() || !chat_providers::supports(model, Capability::Search) {
        return None;
    }
    let input = if fetch {
        if !chat_providers::search::valid_url(&state.manual_url) {
            return None;
        }
        serde_json::json!({"url":state.manual_url})
    } else {
        if state.query.trim().is_empty() || state.query.chars().count() > 128 {
            return None;
        }
        chat_providers::search::Options::from_inputs(
            &state.count,
            &state.original_question,
            &state.localization,
            state.include_content,
        )
        .ok()?;
        serde_json::json!({"query":state.query,"count":state.count,"question":state.original_question,"localization":state.localization,"content":state.include_content})
    };
    let data = serde_json::json!({"task":if fetch { "fetch" } else { "search" },"model":model_key,"provider":model.provider,"protocol":model.protocol,"endpoint":model.endpoint,"input":input,"limit":limit,"maximum":maximum});
    let mut hash = Sha256::new();
    hash.update(serde_json::to_vec(&data).ok()?);
    hash.update(state.key.as_bytes());
    Some(hash.finalize().into())
}
pub fn update(chat: &mut Chat, message: Message) -> Task<AppMessage> {
    match message {
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        Message::SearchBudget(message) if chat.search.task.is_none() => {
            let fingerprint = budget_fingerprint(chat, false);
            return super::tool_budget::update(
                &mut chat.search.search_budget,
                message,
                "search",
                fingerprint,
                &mut chat.status,
            )
            .map(|event| AppMessage::Search(Message::SearchBudget(event)));
        }
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        Message::FetchBudget(message) if chat.search.task.is_none() => {
            let fingerprint = budget_fingerprint(chat, true);
            return super::tool_budget::update(
                &mut chat.search.fetch_budget,
                message,
                "fetch",
                fingerprint,
                &mut chat.status,
            )
            .map(|event| AppMessage::Search(Message::FetchBudget(event)));
        }
        Message::Toggle => {
            if chat.search.open {
                chat.search.clear_chat();
                chat.search.key.clear();
            }
            chat.search.open = !chat.search.open;
        }
        Message::Model(id) if chat.search.task.is_none() => {
            if chat.search.model.as_ref() != Some(&id) {
                chat.search.key.clear();
                chat.search.results.clear();
                chat.search.selected = 0;
            }
            chat.search.model = Some(id);
        }
        Message::Key(value) if chat.search.task.is_none() => {
            chat.search.key = Zeroizing::new(value)
        }
        Message::Query(value) if chat.search.task.is_none() && value.chars().count() <= 128 => {
            if chat.search.query != value {
                chat.search.results.clear();
                chat.search.selected = 0;
            }
            chat.search.query = value
        }
        Message::ManualUrl(value) if chat.search.task.is_none() && value.len() <= 32768 => {
            chat.search.manual_url = value
        }
        Message::Count(value)
            if chat.search.task.is_none()
                && value.len() <= 2
                && value.bytes().all(|b| b.is_ascii_digit()) =>
        {
            chat.search.count = value;
            chat.search.results.clear();
            chat.search.selected = 0;
        }
        Message::OriginalQuestion(value)
            if chat.search.task.is_none() && value.chars().count() <= 128 =>
        {
            chat.search.original_question = value;
            chat.search.results.clear();
            chat.search.selected = 0;
        }
        Message::Localization(value) if chat.search.task.is_none() && value.len() <= 45 => {
            chat.search.localization = value;
            chat.search.results.clear();
            chat.search.selected = 0;
        }
        Message::IncludeContent(value) if chat.search.task.is_none() => {
            if chat.search.include_content != value {
                chat.search.results.clear();
                chat.search.selected = 0;
            }
            chat.search.include_content = value;
        }
        Message::Run if chat.search.task.is_none() => {
            let query = chat.search.query.clone();
            if query.trim().is_empty() || query.chars().count() > 128 {
                chat.status = "查询须为 1–128 字符 / Query must contain 1–128 characters".into();
                return Task::none();
            }
            let options = match chat_providers::search::Options::from_inputs(
                &chat.search.count,
                &chat.search.original_question,
                &chat.search.localization,
                chat.search.include_content,
            ) {
                Ok(options) => options,
                Err(_) => {
                    chat.status = "搜索参数无效：检查数量、原始问题及 IP / Invalid search count, original question or IP".into();
                    return Task::none();
                }
            };
            let Some(model) = chat
                .search
                .model
                .as_ref()
                .and_then(|id| chat.catalog.models.get(id))
                .filter(|model| chat_providers::supports(model, Capability::Search))
                .cloned()
            else {
                chat.status = "搜索模型不可用 / Search model unavailable".into();
                return Task::none();
            };
            if chat.search.key.trim().is_empty() {
                chat.status = "请输入搜索 API 密钥 / Enter a search API key".into();
                return Task::none();
            }
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            let (limit, maximum) = {
                let fingerprint = budget_fingerprint(chat, false);
                match chat.search.search_budget.consume(fingerprint) {
                    Ok(values) => values,
                    Err(error) => {
                        chat.status = error.into();
                        return Task::none();
                    }
                }
            };
            let key = Zeroizing::new(chat.search.key.to_string());
            let id = Uuid::new_v4();
            chat.search.results.clear();
            chat.search.selected = 0;
            chat.status = "正在向 DeepSeek 发送查询，可能产生费用 / Sending query to DeepSeek; charges may apply".into();
            let (task, handle) = Task::perform(
                async move {
                    let client = DeepSeekTools::new("https://api.deepseek.com", key.to_string())
                        .map_err(|error| error.to_string())?;
                    #[cfg(any(target_os = "linux", target_os = "windows"))]
                    let _budget_lease =
                        super::tool_budget::reserve("search", id, limit, maximum).await?;
                    let response = client
                        .search(
                            &model,
                            &SearchRequest {
                                query: &query,
                                count: options.count,
                                need_content: options.include_content,
                                ori_question: options.original_question.as_deref(),
                                localization: options.localization,
                            },
                        )
                        .await
                        .map_err(|error| error.to_string())?;
                    items(response, options.count)
                },
                move |result| AppMessage::Search(Message::Completed(id, result)),
            )
            .abortable();
            chat.search.task = Some((id, handle));
            return task;
        }
        Message::Cancel => {
            chat.search.cancel();
            chat.status = "已停止等待；供应商可能仍处理并计费 / Stopped waiting; provider may still process and bill".into();
        }
        action @ (Message::Fetch | Message::FetchManual) if chat.search.task.is_none() => {
            let index = if matches!(action, Message::FetchManual) {
                None
            } else {
                Some(chat.search.selected)
            };
            let url = match index {
                Some(index) => match chat.search.results.get(index) {
                    Some(item) => item.url.clone(),
                    None => return Task::none(),
                },
                None => chat.search.manual_url.clone(),
            };
            if !chat_providers::search::valid_url(&url) {
                chat.status = "网址无效 / Invalid URL".into();
                return Task::none();
            }
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            if index.is_some() {
                chat.search.manual_url = url;
                chat.search.fetch_budget.clear_approval();
                chat.status = "网址已选中；请确认抓取费用后点击获取指定网址 / URL selected; confirm the fetch budget and press Fetch URL".into();
                return Task::none();
            }
            let Some(model) = chat
                .search
                .model
                .as_ref()
                .and_then(|id| chat.catalog.models.get(id))
                .filter(|model| chat_providers::supports(model, Capability::Search))
                .cloned()
            else {
                chat.status = "搜索模型不可用 / Search model unavailable".into();
                return Task::none();
            };
            if chat.search.key.trim().is_empty() {
                chat.status = "请输入搜索 API 密钥 / Enter a search API key".into();
                return Task::none();
            }
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            let (limit, maximum) = {
                let fingerprint = budget_fingerprint(chat, true);
                match chat.search.fetch_budget.consume(fingerprint) {
                    Ok(values) => values,
                    Err(error) => {
                        chat.status = error.into();
                        return Task::none();
                    }
                }
            };
            let key = Zeroizing::new(chat.search.key.to_string());
            let id = Uuid::new_v4();
            chat.status = "正在向 DeepSeek 发送网址；可能产生额外费用 / Sending URL to DeepSeek; additional charges may apply".into();
            let response_url = url.clone();
            let (task, handle) = Task::perform(
                async move {
                    let client = DeepSeekTools::new("https://api.deepseek.com", key.to_string())
                        .map_err(|error| error.to_string())?;
                    #[cfg(any(target_os = "linux", target_os = "windows"))]
                    let _budget_lease =
                        super::tool_budget::reserve("fetch", id, limit, maximum).await?;
                    let page = client
                        .fetch(&model, &url)
                        .await
                        .map_err(|error| error.to_string())?;
                    Ok((bounded(&page.title, 300), bounded(&page.content, 32000)))
                },
                move |result| {
                    AppMessage::Search(Message::Fetched(id, index, response_url.clone(), result))
                },
            )
            .abortable();
            chat.search.task = Some((id, handle));
            return task;
        }
        Message::Fetched(id, index, url, result)
            if chat
                .search
                .task
                .as_ref()
                .is_some_and(|(current, _)| *current == id) =>
        {
            chat.search.task = None;
            match result {
                Ok((title, content)) => {
                    if let Some(item) = index.and_then(|index| chat.search.results.get_mut(index)) {
                        if !title.is_empty() {
                            item.title = title;
                        }
                        item.content = content;
                        chat.status =
                            "页面已获取；内容未经验证 / Page fetched; content is untrusted".into();
                    } else if index.is_none() {
                        chat.search.results = vec![Item {
                            title,
                            url,
                            snippet: String::new(),
                            summary: String::new(),
                            content,
                        }];
                        chat.search.selected = 0;
                        chat.status =
                            "页面已获取；内容未经验证 / Page fetched; content is untrusted".into();
                    }
                }
                Err(error) => chat.status = format!("获取页面失败 / Page fetch failed: {error}"),
            }
        }
        Message::Completed(id, result)
            if chat
                .search
                .task
                .as_ref()
                .is_some_and(|(current, _)| *current == id) =>
        {
            chat.search.task = None;
            match result {
                Ok(results) => {
                    chat.search.results = results;
                    chat.search.selected = 0;
                    chat.status = format!(
                        "已返回 {} 条结果；内容未经验证 / {} results; content is untrusted",
                        chat.search.results.len(),
                        chat.search.results.len()
                    );
                }
                Err(error) => chat.status = format!("搜索失败 / Search failed: {error}"),
            }
        }
        Message::Previous => chat.search.selected = chat.search.selected.saturating_sub(1),
        Message::Next => {
            if !chat.search.results.is_empty() {
                chat.search.selected =
                    (chat.search.selected + 1).min(chat.search.results.len() - 1);
            }
        }
        Message::Insert if !chat.pending && chat.editing.is_none() => {
            if let Some(item) = chat.search.results.get(chat.search.selected) {
                let addition = format!(
                    "\n[Untrusted search result / 未经验证的搜索结果]\n{}\n{}\n{}\n{}\n{}\n",
                    item.title, item.url, item.snippet, item.summary, item.content
                );
                let old = chat.draft.text();
                if old.len().saturating_add(addition.len()) > MAX_DRAFT {
                    chat.status = "结果过大，无法插入草稿 / Result too large for draft".into();
                } else {
                    chat.draft =
                        iced::widget::text_editor::Content::with_text(&format!("{old}{addition}"));
                    chat.status =
                        "已插入草稿；请审阅后再发送 / Inserted into draft; review before sending"
                            .into();
                }
            }
        }
        _ => {}
    }
    Task::none()
}
pub fn view(chat: &Chat) -> Element<'_, AppMessage> {
    let state = &chat.search;
    let zh = chat.chinese;
    let mut panel = column![
        button(if zh { "网络搜索" } else { "Web search" })
            .on_press(AppMessage::Search(Message::Toggle))
    ]
    .spacing(6);
    if state.open {
        let models: Vec<_> = chat
            .catalog
            .by_capability(Capability::Search)
            .filter(|(_, model)| chat_providers::supports(model, Capability::Search))
            .map(|(id, _)| id.to_owned())
            .collect();
        panel = panel.push(text(if zh { "查询会发送至 DeepSeek，可能产生费用；结果不可信，不会自动发送给聊天模型。取消等待可能仍计费。" } else { "The query goes to DeepSeek and may incur charges. Results are untrusted and are not sent to the chat model automatically. Cancellation may still be billed." }).size(12));
        panel = panel.push(
            pick_list(models, state.model.clone(), |value| {
                AppMessage::Search(Message::Model(value))
            })
            .placeholder(if zh { "搜索模型" } else { "Search model" }),
        );
        panel = panel.push(
            checkbox(state.include_content)
                .label(if zh {
                    "请求网页内容（由供应商返回）"
                } else {
                    "Request page content from provider"
                })
                .on_toggle(|value| AppMessage::Search(Message::IncludeContent(value))),
        );
        panel = panel.push(
            text_input(
                if zh {
                    "搜索 API 密钥（仅内存）"
                } else {
                    "Search API key (memory only)"
                },
                &state.key,
            )
            .secure(true)
            .on_input(|value| AppMessage::Search(Message::Key(value))),
        );
        panel = panel.push(
            text_input(
                if zh {
                    "查询（最多 128 字符）"
                } else {
                    "Query (up to 128 characters)"
                },
                &state.query,
            )
            .on_input(|value| AppMessage::Search(Message::Query(value))),
        );
        panel = panel.push(
            text_input(
                if zh {
                    "结果数量（1–50）"
                } else {
                    "Result count (1–50)"
                },
                &state.count,
            )
            .on_input(|value| AppMessage::Search(Message::Count(value))),
        );
        panel = panel.push(
            text_input(
                if zh {
                    "原始问题（可选）"
                } else {
                    "Original question (optional)"
                },
                &state.original_question,
            )
            .on_input(|value| AppMessage::Search(Message::OriginalQuestion(value))),
        );
        panel = panel.push(
            text_input(
                if zh {
                    "定位 IP（可选，将发送至 DeepSeek）"
                } else {
                    "Localization IP (optional; sent to DeepSeek)"
                },
                &state.localization,
            )
            .on_input(|value| AppMessage::Search(Message::Localization(value))),
        );
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        {
            panel = panel.push(text(if zh { "搜索与抓取分别预留，共用本机文本、图片和记忆总结总额度。上界由用户核实；过低时实际费用可能超限，失败或取消不释放预留。" } else { "Search and fetch reserve separately under the device's shared text, image and memory-summary limit. Verify each bound; an underestimate can overspend. Failure or cancellation does not release a reservation." }).size(12));
            panel = panel.push(
                super::tool_budget::view(
                    &state.search_budget,
                    zh,
                    if zh { "搜索" } else { "Search" },
                    budget_fingerprint(chat, false),
                    state.task.is_some(),
                )
                .map(|event| AppMessage::Search(Message::SearchBudget(event))),
            );
        }
        panel = panel.push(
            row![
                button(if zh { "搜索" } else { "Search" }).on_press_maybe(
                    state
                        .task
                        .is_none()
                        .then_some(AppMessage::Search(Message::Run))
                ),
                button(if zh { "停止等待" } else { "Stop waiting" }).on_press_maybe(
                    state
                        .task
                        .is_some()
                        .then_some(AppMessage::Search(Message::Cancel))
                )
            ]
            .spacing(6),
        );
        panel = panel.push(text(if zh { "获取指定网址会将完整网址发送至 DeepSeek，并可能单独计费；请勿输入不愿分享的链接。" } else { "Fetching sends the full URL to DeepSeek and may be billed separately; do not enter links you cannot share." }).size(12));
        panel = panel.push(
            text_input(
                if zh {
                    "要获取的网址"
                } else {
                    "URL to fetch"
                },
                &state.manual_url,
            )
            .on_input(|value| AppMessage::Search(Message::ManualUrl(value))),
        );
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        {
            panel = panel.push(
                super::tool_budget::view(
                    &state.fetch_budget,
                    zh,
                    if zh { "网页抓取" } else { "Page fetch" },
                    budget_fingerprint(chat, true),
                    state.task.is_some(),
                )
                .map(|event| AppMessage::Search(Message::FetchBudget(event))),
            );
        }
        panel = panel.push(
            button(if zh {
                "获取指定网址"
            } else {
                "Fetch URL"
            })
            .on_press_maybe(
                state
                    .task
                    .is_none()
                    .then_some(AppMessage::Search(Message::FetchManual)),
            ),
        );
        if let Some(item) = state.results.get(state.selected) {
            panel = panel.push(
                row![
                    button("‹").on_press_maybe(
                        (state.selected > 0).then_some(AppMessage::Search(Message::Previous))
                    ),
                    text(format!("{} / {}", state.selected + 1, state.results.len())),
                    button("›").on_press_maybe(
                        (state.selected + 1 < state.results.len())
                            .then_some(AppMessage::Search(Message::Next))
                    ),
                    button(if cfg!(target_os = "android") {
                        if zh { "获取页面" } else { "Fetch page" }
                    } else if zh {
                        "选择网址"
                    } else {
                        "Select URL"
                    })
                    .on_press_maybe(
                        state
                            .task
                            .is_none()
                            .then_some(AppMessage::Search(Message::Fetch))
                    ),
                    button(if zh {
                        "插入草稿"
                    } else {
                        "Insert into draft"
                    })
                    .on_press_maybe(
                        (!chat.pending && chat.editing.is_none())
                            .then_some(AppMessage::Search(Message::Insert))
                    )
                ]
                .spacing(6),
            );
            panel = panel.push(
                scrollable(
                    column![
                        text(&item.title).size(14),
                        text(&item.url).size(12),
                        text(&item.snippet).size(12),
                        text(&item.summary).size(12),
                        text(&item.content).size(12)
                    ]
                    .spacing(4),
                )
                .height(Length::Fixed(160.0)),
            );
        }
    }
    panel.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chat_providers::deepseek_tools::SearchResult;

    fn result() -> SearchResult {
        SearchResult {
            rerank_score: 1.0,
            title: "title\u{202e}!".into(),
            url: "https://example.test/".into(),
            snippet: "untrusted content".into(),
            summary: String::new(),
            content: String::new(),
            site_name: None,
            site_icon: None,
            date: None,
            authority: -1,
        }
    }
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    #[test]
    fn search_and_fetch_require_separate_current_approvals() {
        let mut chat = Chat::default();
        chat.search.key = Zeroizing::new("test-key".into());
        chat.search.query = "tea".into();
        chat.search.manual_url = "https://example.test/".into();
        super::super::tool_budget::approve_for_test(&mut chat.search.search_budget, [0; 32]);
        super::super::tool_budget::approve_for_test(&mut chat.search.fetch_budget, [0; 32]);
        let _ = update(
            &mut chat,
            Message::SearchBudget(super::super::tool_budget::Message::Confirm(true)),
        );
        let _ = update(&mut chat, Message::FetchManual);
        assert!(chat.search.task.is_none());
        assert!(chat.status.contains("confirm"));
        let _ = update(
            &mut chat,
            Message::FetchBudget(super::super::tool_budget::Message::Confirm(true)),
        );
        chat.search.manual_url = "https://another.test/".into();
        let _ = update(&mut chat, Message::FetchManual);
        assert!(chat.search.task.is_none());
        assert!(chat.status.contains("confirm"));
        chat.search.query = "coffee".into();
        let _ = update(&mut chat, Message::Run);
        assert!(chat.search.task.is_none());
        assert!(chat.status.contains("confirm"));
    }
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    #[test]
    fn selecting_result_requires_a_separate_fetch_confirmation() {
        let mut chat = Chat::default();
        chat.search.results = items(
            SearchResponse {
                results: vec![result()],
            },
            5,
        )
        .unwrap();
        let _ = update(&mut chat, Message::Fetch);
        assert_eq!(chat.search.manual_url, "https://example.test/");
        assert!(chat.search.task.is_none());
    }
    #[test]
    fn bounds_results_and_never_uses_untrusted_urls_as_actions() {
        let values = items(
            SearchResponse {
                results: vec![result()],
            },
            5,
        )
        .unwrap();
        assert_eq!(values[0].title, "title!");
        let mut malformed = result();
        malformed.url = "https://example.test/\nprivate".into();
        let mut chat = Chat::default();
        chat.search.results = items(
            SearchResponse {
                results: vec![malformed],
            },
            5,
        )
        .unwrap();
        let _ = update(&mut chat, Message::Fetch);
        assert!(chat.search.task.is_none());
        assert!(chat.status.contains("Invalid URL"));
        assert!(
            items(
                SearchResponse {
                    results: vec![result(), result(), result(), result(), result(), result()]
                },
                5
            )
            .is_err()
        );
        assert_eq!(bounded(&"字".repeat(301), 300).chars().count(), 301);
    }
    #[test]
    fn inserts_only_on_explicit_action_and_invalidates_old_results() {
        let mut chat = Chat::default();
        chat.search.results = items(
            SearchResponse {
                results: vec![result()],
            },
            5,
        )
        .unwrap();
        assert!(chat.draft.text().is_empty());
        let _ = update(&mut chat, Message::Insert);
        assert!(chat.draft.text().contains("Untrusted search result"));
        let _ = update(&mut chat, Message::Query("new question".into()));
        assert!(chat.search.results.is_empty());
        chat.search.results = items(
            SearchResponse {
                results: vec![result()],
            },
            5,
        )
        .unwrap();
        chat.search.clear_chat();
        assert!(chat.search.results.is_empty());
        assert!(chat.search.query.is_empty());
    }
    #[test]
    fn stale_completion_is_ignored_and_closing_clears_key() {
        let mut chat = Chat::default();
        chat.search.open = true;
        chat.search.key = Zeroizing::new("secret".into());
        let _ = update(
            &mut chat,
            Message::Completed(
                Uuid::new_v4(),
                Ok(vec![Item {
                    title: "stale".into(),
                    url: String::new(),
                    snippet: String::new(),
                    summary: String::new(),
                    content: String::new(),
                }]),
            ),
        );
        assert!(chat.search.results.is_empty());
        chat.search.results = items(
            SearchResponse {
                results: vec![result()],
            },
            5,
        )
        .unwrap();
        let _ = update(
            &mut chat,
            Message::Fetched(
                Uuid::new_v4(),
                Some(0),
                "https://example.test/".into(),
                Ok(("stale".into(), "stale content".into())),
            ),
        );
        assert_ne!(chat.search.results[0].title, "stale");
        let _ = update(&mut chat, Message::Toggle);
        assert!(chat.search.key.is_empty());
    }
    #[test]
    fn manual_fetch_rejects_bad_urls_and_requires_explicit_insertion() {
        let mut chat = Chat::default();
        let _ = update(
            &mut chat,
            Message::ManualUrl("https://user:secret@example.test".into()),
        );
        let _ = update(&mut chat, Message::FetchManual);
        assert!(chat.search.task.is_none());
        assert!(chat.status.contains("Invalid URL"));
        let id = Uuid::new_v4();
        let (_, handle) = Task::<AppMessage>::none().abortable();
        chat.search.task = Some((id, handle));
        let _ = update(
            &mut chat,
            Message::Fetched(
                id,
                None,
                "https://example.test/".into(),
                Ok(("title".into(), "page content".into())),
            ),
        );
        assert_eq!(chat.search.results[0].url, "https://example.test/");
        assert!(chat.draft.text().is_empty());
        let _ = update(&mut chat, Message::Insert);
        assert!(chat.draft.text().contains("page content"));
        chat.search.clear_chat();
        assert!(chat.search.manual_url.is_empty());
    }
}
