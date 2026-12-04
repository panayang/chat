//! Per-operation reservation with reusable approval for a model and budget.
use super::{Chat, ConnectionChoice, Message as AppMessage};
use iced::{
    Element, Task,
    widget::{button, checkbox, column, row, text, text_input},
};
use sha2::{Digest, Sha256};
use uuid::Uuid;

#[derive(Clone)]
pub enum Message {
    Toggle,
    Limit(String),
    Maximum(String),
    Apply,
    Refresh,
    Confirm(bool),
    Loaded(Uuid, Result<(i64, i64, i64), String>),
}
#[derive(Default)]
pub struct State {
    open: bool,
    limit: String,
    maximum: String,
    balance: Option<(i64, i64, i64)>,
    attestation: Option<[u8; 32]>,
    job: Option<Uuid>,
}
fn fingerprint(chat: &Chat) -> Option<[u8; 32]> {
    let (limit, _, maximum) = chat.text_budget.balance?;
    if chat.text_budget.limit.parse::<i64>().ok()? != limit
        || chat.text_budget.maximum.parse::<i64>().ok()? != maximum
        || chat.connection != ConnectionChoice::Byok
    {
        return None;
    }
    let model_key = chat.selected.as_ref()?;
    let model = chat.catalog.models.get(model_key)?;
    if chat.key.trim().is_empty() {
        return None;
    }
    let settings = serde_json::json!({"model":model_key,"model_id":model.model_id,"provider":model.provider,"protocol":model.protocol,"limit":limit,"maximum":maximum});
    let mut hash = Sha256::new();
    hash.update(serde_json::to_vec(&settings).ok()?);
    hash.update(chat.key.as_bytes());
    Some(hash.finalize().into())
}
pub fn consume(chat: &mut Chat) -> Result<(i64, i64), &'static str> {
    if chat.text_budget.job.is_some() {
        return Err("正在更新文本费用设置 / Updating text budget");
    }
    let Some((limit, _, maximum)) = chat.text_budget.balance else {
        return Err(
            "请先设置文本额度并确认模型上界 / Configure the text budget and approve the model bound",
        );
    };
    if chat.text_budget.attestation.is_none() || chat.text_budget.attestation != fingerprint(chat) {
        return Err("请确认所选模型的费用上界 / Approve the cost bound for the selected model");
    }
    Ok((limit, maximum))
}
pub async fn reserve(
    id: Uuid,
    limit: i64,
    maximum: i64,
) -> Result<chat_byok_budget::RequestLease, String> {
    super::tool_budget::reserve("chat", id, limit, maximum).await
}
#[cfg(test)]
pub(crate) fn approve_current_for_test(chat: &mut Chat) {
    chat.text_budget.limit = "100".into();
    chat.text_budget.maximum = "10".into();
    chat.text_budget.balance = Some((100, 0, 10));
    chat.text_budget.attestation = fingerprint(chat);
    assert!(chat.text_budget.attestation.is_some());
}
pub fn update(chat: &mut Chat, message: Message) -> Task<AppMessage> {
    match message {
        Message::Toggle => chat.text_budget.open = !chat.text_budget.open,
        Message::Limit(value) if chat.text_budget.job.is_none() && value.len() <= 19 => {
            chat.text_budget.limit = value
        }
        Message::Maximum(value) if chat.text_budget.job.is_none() && value.len() <= 19 => {
            chat.text_budget.maximum = value
        }
        Message::Confirm(value) if chat.text_budget.job.is_none() && !chat.pending => {
            chat.text_budget.attestation = if value { fingerprint(chat) } else { None };
            if value && chat.text_budget.attestation.is_none() {
                chat.status = "先选择模型、输入密钥并刷新额度 / Select a model, enter its key and refresh the budget first".into();
            }
        }
        Message::Apply | Message::Refresh if chat.text_budget.job.is_none() && !chat.pending => {
            let config = if matches!(message, Message::Apply) {
                match (
                    chat.text_budget.limit.parse::<i64>(),
                    chat.text_budget.maximum.parse::<i64>(),
                ) {
                    (Ok(limit), Ok(maximum)) if limit >= 0 && maximum > 0 => Some((limit, maximum)),
                    _ => {
                        chat.status = "请输入非负总限额与正数文本上界（微美元） / Enter a nonnegative limit and positive text bound (micro-USD)".into();
                        return Task::none();
                    }
                }
            } else {
                None
            };
            let id = Uuid::new_v4();
            chat.text_budget.job = Some(id);
            return Task::perform(
                async move {
                    let ledger = super::imagegen::budget_ledger().await?;
                    if let Some((limit, maximum)) = config {
                        ledger
                            .configure_task("chat", limit, maximum)
                            .await
                            .map_err(|e| {
                                format!("文本额度设置失败 / Text budget setup failed: {e}")
                            })?;
                    }
                    let (balance, maximum) = ledger
                        .task_settings("chat")
                        .await
                        .map_err(|e| format!("文本额度不可用 / Text budget unavailable: {e}"))?;
                    Ok((balance.limit_microusd, balance.committed_microusd, maximum))
                },
                move |result| AppMessage::TextBudget(Message::Loaded(id, result)),
            );
        }
        Message::Loaded(id, result) if chat.text_budget.job == Some(id) => {
            chat.text_budget.job = None;
            match result {
                Ok((limit, committed, maximum)) => {
                    chat.text_budget.limit = limit.to_string();
                    chat.text_budget.maximum = maximum.to_string();
                    chat.text_budget.balance = Some((limit, committed, maximum));
                    chat.status = "文本额度已读取；核实模型的单次费用上界 / Budget loaded; verify the model's per-operation bound".into();
                }
                Err(error) => {
                    chat.text_budget.balance = None;
                    chat.status = error;
                }
            }
        }
        _ => {}
    }
    Task::none()
}
pub fn view(chat: &Chat) -> Element<'_, AppMessage> {
    let state = &chat.text_budget;
    let zh = chat.chinese;
    let mut panel = column![
        button(if zh {
            "文本费用限额"
        } else {
            "Text budget"
        })
        .on_press(AppMessage::TextBudget(Message::Toggle))
    ]
    .spacing(6);
    if state.open {
        panel = panel.push(text(if zh { "文本、图片、记忆总结、搜索和抓取共用本机总限额；设置总限额会同时影响图片。其他 BYOK 功能和设备未受限。单次上界须覆盖所选模型、全部上下文以及记忆工具可能触发的所有轮次；填写过低仍可能超支。失败或取消保留预留。" } else { "Text, images, memory summaries, search and fetch share this device's total limit; changing it affects images. Other BYOK features and devices are not covered. The bound must cover the selected model, all context and all memory tool rounds; an underestimate can still overspend. Failed or cancelled operations remain reserved." }).size(12));
        panel = panel.push(
            row![
                text_input(
                    if zh {
                        "总限额（微美元）"
                    } else {
                        "Total limit (micro-USD)"
                    },
                    &state.limit
                )
                .on_input(|v| AppMessage::TextBudget(Message::Limit(v))),
                text_input(
                    if zh {
                        "单次操作上界"
                    } else {
                        "Per-operation bound"
                    },
                    &state.maximum
                )
                .on_input(|v| AppMessage::TextBudget(Message::Maximum(v))),
                button(if zh { "保存" } else { "Save" }).on_press_maybe(
                    (state.job.is_none() && !chat.pending)
                        .then_some(AppMessage::TextBudget(Message::Apply))
                ),
                button(if zh { "刷新" } else { "Refresh" }).on_press_maybe(
                    (state.job.is_none() && !chat.pending)
                        .then_some(AppMessage::TextBudget(Message::Refresh))
                )
            ]
            .spacing(6),
        );
        if let Some((limit, committed, maximum)) = state.balance {
            panel = panel.push(text(format!("上次刷新时已结算与预留 / Settled + reserved at last refresh: {committed} / {limit} µUSD · 上界 / Bound: {maximum} µUSD")).size(12));
        }
        panel = panel.push(text(if zh { "为所选模型确认一次费用上界，之后可直接发送；模型、密钥或限额变化后需重新确认。每次请求仍会单独预留，显示余额需手动刷新。" } else { "Approve the bound once for the selected model, then send normally. Changes to model, key or limits require approval again. Each request reserves separately; refresh to update the displayed balance." }).size(12));
        let checked = state.attestation.is_some() && state.attestation == fingerprint(chat);
        panel = panel.push(
            checkbox(checked)
                .label(if zh {
                    "已核实此模型每次操作的费用上界"
                } else {
                    "Verified the per-operation bound for this model"
                })
                .on_toggle(|v| AppMessage::TextBudget(Message::Confirm(v))),
        );
    }
    panel.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chat_core::conversation::{Content, MemoryPolicy};
    #[test]
    fn approved_model_sends_first_prompt_without_a_retry() {
        let mut chat = Chat {
            key: "example-key".to_owned().into(),
            ..Chat::default()
        };
        chat.text_budget.limit = "100".into();
        chat.text_budget.maximum = "20".into();
        chat.text_budget.balance = Some((100, 0, 20));
        let _ = update(&mut chat, Message::Confirm(true));
        chat.draft = iced::widget::text_editor::Content::with_text("hello");
        let task = super::super::update(&mut chat, AppMessage::Send);
        assert!(chat.pending, "the first send should start without a retry");
        assert!(chat.server_preview.is_some());
        drop(task);
    }
    #[test]
    fn approval_is_reusable_for_the_same_model_and_invalidated_by_configuration_changes() {
        let mut chat = Chat {
            key: "example-key".to_owned().into(),
            ..Chat::default()
        };
        chat.text_budget.limit = "100".into();
        chat.text_budget.maximum = "20".into();
        chat.text_budget.balance = Some((100, 0, 20));
        let _ = update(&mut chat, Message::Confirm(true));
        assert!(chat.text_budget.attestation.is_some());
        assert_eq!(consume(&mut chat).unwrap(), (100, 20));
        chat.memory_prompt_read = !chat.memory_prompt_read;
        let id = chat
            .conversation
            .append(
                None,
                chat_core::conversation::Role::User,
                vec![Content::Text {
                    text: "a different prompt".into(),
                }],
                MemoryPolicy {
                    read: false,
                    write: false,
                },
            )
            .unwrap();
        chat.cursor.focus(&chat.conversation, id).unwrap();
        assert_eq!(consume(&mut chat).unwrap(), (100, 20));
        chat.key = "different-key".to_owned().into();
        assert!(consume(&mut chat).is_err());
        chat.key = "example-key".to_owned().into();
        chat.text_budget.maximum = "21".into();
        assert!(consume(&mut chat).is_err());
    }
}
