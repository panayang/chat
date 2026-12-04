//! Budget approval for manual and scheduled memory summaries.
use super::{Chat, Message as AppMessage};
use iced::{
    Element, Task,
    widget::{button, checkbox, column, row, text, text_input},
};
use sha2::{Digest, Sha256};
use uuid::Uuid;

#[derive(Clone)]
pub enum Message {
    Limit(String),
    Maximum(String),
    Apply,
    Refresh,
    Confirm(bool),
    Loaded(Uuid, Result<(i64, i64, i64), String>),
}
#[derive(Default)]
pub struct State {
    limit: String,
    maximum: String,
    balance: Option<(i64, i64, i64)>,
    approved: Option<[u8; 32]>,
    job: Option<Uuid>,
}
fn fingerprint(chat: &Chat) -> Option<[u8; 32]> {
    let (limit, _, maximum) = chat.summary_budget.balance?;
    if chat.summary_budget.limit.parse::<i64>().ok()? != limit
        || chat.summary_budget.maximum.parse::<i64>().ok()? != maximum
    {
        return None;
    }
    let id = chat.summary_model.as_ref()?;
    let model = chat.catalog.models.get(id)?;
    let settings = serde_json::json!({"model":id,"provider":model.provider,"model_id":model.model_id,"protocol":model.protocol,"limit":limit,"maximum":maximum,"storage":format!("{:?}",chat.storage),"max_data_bytes":100000,"max_output_tokens":2048});
    let mut hash = Sha256::new();
    hash.update(serde_json::to_vec(&settings).ok()?);
    hash.update(chat.summary_key.as_bytes());
    Some(hash.finalize().into())
}
pub fn approved(chat: &Chat) -> bool {
    chat.summary_budget.job.is_none()
        && chat.summary_budget.approved.is_some()
        && chat.summary_budget.approved == fingerprint(chat)
}
pub fn consume(chat: &mut Chat, automatic: bool) -> Result<(i64, i64), &'static str> {
    if !approved(chat) {
        return Err("请刷新并核实记忆总结额度 / Refresh and verify the memory summary budget");
    }
    let (limit, _, maximum) = chat
        .summary_budget
        .balance
        .ok_or("记忆总结额度不可用 / Summary budget unavailable")?;
    if !automatic && !chat.summary_auto {
        chat.summary_budget.approved = None;
    }
    Ok((limit, maximum))
}
pub async fn reserve(
    id: Uuid,
    limit: i64,
    maximum: i64,
) -> Result<chat_byok_budget::RequestLease, String> {
    super::tool_budget::reserve("memory_summary", id, limit, maximum).await
}
pub fn update(chat: &mut Chat, message: Message) -> Task<AppMessage> {
    match message {
        Message::Limit(value) if chat.summary_budget.job.is_none() && value.len() <= 19 => {
            if chat.summary_budget.limit != value {
                super::disable_auto_summary(chat);
                chat.summary_budget.approved = None;
            }
            chat.summary_budget.limit = value;
        }
        Message::Maximum(value) if chat.summary_budget.job.is_none() && value.len() <= 19 => {
            if chat.summary_budget.maximum != value {
                super::disable_auto_summary(chat);
                chat.summary_budget.approved = None;
            }
            chat.summary_budget.maximum = value;
        }
        Message::Confirm(value) if chat.summary_budget.job.is_none() && !chat.pending => {
            chat.summary_budget.approved = if value { fingerprint(chat) } else { None };
            if value && chat.summary_budget.approved.is_none() {
                chat.status = "请先刷新记忆总结额度并选择模型 / Refresh summary budget and select a model first".into();
            }
            if !value {
                super::disable_auto_summary(chat);
            }
        }
        Message::Apply | Message::Refresh if chat.summary_budget.job.is_none() && !chat.pending => {
            chat.summary_budget.approved = None;
            super::disable_auto_summary(chat);
            let config = if matches!(message, Message::Apply) {
                match (
                    chat.summary_budget.limit.parse::<i64>(),
                    chat.summary_budget.maximum.parse::<i64>(),
                ) {
                    (Ok(limit), Ok(maximum)) if limit >= 0 && maximum > 0 => Some((limit, maximum)),
                    _ => {
                        chat.status = "请输入非负总限额与正数总结上界（微美元） / Enter a nonnegative limit and positive summary bound (micro-USD)".into();
                        return Task::none();
                    }
                }
            } else {
                None
            };
            let id = Uuid::new_v4();
            chat.summary_budget.job = Some(id);
            return Task::perform(
                async move {
                    let ledger = super::imagegen::budget_ledger().await?;
                    if let Some((limit, maximum)) = config {
                        ledger
                            .configure_task("memory_summary", limit, maximum)
                            .await
                            .map_err(|e| {
                                format!("总结额度设置失败 / Summary budget setup failed: {e}")
                            })?;
                    }
                    let (balance, maximum) = ledger
                        .task_settings("memory_summary")
                        .await
                        .map_err(|e| format!("总结额度不可用 / Summary budget unavailable: {e}"))?;
                    Ok((balance.limit_microusd, balance.committed_microusd, maximum))
                },
                move |result| AppMessage::SummaryBudget(Message::Loaded(id, result)),
            );
        }
        Message::Loaded(id, result) if chat.summary_budget.job == Some(id) => {
            chat.summary_budget.job = None;
            match result {
                Ok((limit, committed, maximum)) => {
                    chat.summary_budget.limit = limit.to_string();
                    chat.summary_budget.maximum = maximum.to_string();
                    chat.summary_budget.balance = Some((limit, committed, maximum));
                    chat.status="请核实记忆总结最大输入和输出的费用 / Verify the maximum summary input and output cost".into();
                }
                Err(error) => {
                    chat.summary_budget.balance = None;
                    chat.status = error;
                }
            }
        }
        _ => {}
    }
    Task::none()
}
pub fn view(chat: &Chat) -> Element<'_, AppMessage> {
    let state = &chat.summary_budget;
    let zh = chat.chinese;
    let mut panel=column![text(if zh { "记忆总结共用本机文本与图片总限额。单次上界须覆盖最多 100,000 字节记忆数据、固定提示词和最多 2,048 输出 token。自动总结可反复调用，费用、价格或输入估算有误仍可能超支；失败或取消保留预留。" } else { "Memory summaries share the local text and image total limit. The bound must cover up to 100,000 bytes of memory data, the fixed prompt and up to 2,048 output tokens. Automatic summaries may make repeated calls; incorrect pricing or estimates can still overspend. Failed or cancelled operations remain reserved." }).size(12)].spacing(6);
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
            .on_input(|v| AppMessage::SummaryBudget(Message::Limit(v))),
            text_input(
                if zh {
                    "单次总结上界"
                } else {
                    "Per-summary bound"
                },
                &state.maximum
            )
            .on_input(|v| AppMessage::SummaryBudget(Message::Maximum(v))),
            button(if zh { "保存" } else { "Save" }).on_press_maybe(
                (state.job.is_none() && !chat.pending)
                    .then_some(AppMessage::SummaryBudget(Message::Apply))
            ),
            button(if zh { "刷新" } else { "Refresh" }).on_press_maybe(
                (state.job.is_none() && !chat.pending)
                    .then_some(AppMessage::SummaryBudget(Message::Refresh))
            )
        ]
        .spacing(6),
    );
    if let Some((limit, committed, maximum)) = state.balance {
        panel=panel.push(text(format!("已结算与预留 / Settled + reserved: {committed} / {limit} µUSD · 上界 / Bound: {maximum} µUSD")).size(12));
    }
    panel = panel.push(
        checkbox(approved(chat))
            .label(if zh {
                "已核实所选模型在上述最大输入和输出下的单次费用上界"
            } else {
                "Verified the selected model's bound for the maximum input and output"
            })
            .on_toggle(|v| AppMessage::SummaryBudget(Message::Confirm(v))),
    );
    panel.into()
}
#[cfg(test)]
pub(crate) fn approve_for_test(chat: &mut Chat) {
    chat.summary_budget.limit = "100".into();
    chat.summary_budget.maximum = "10".into();
    chat.summary_budget.balance = Some((100, 0, 10));
    chat.summary_budget.approved = fingerprint(chat);
    assert!(approved(chat));
}
#[cfg(test)]
mod tests {
    use super::*;
    use zeroize::Zeroizing;
    #[test]
    fn automatic_approval_binds_model_key_and_configuration() {
        let mut chat = Chat {
            summary_key: Zeroizing::new("key".into()),
            ..Chat::default()
        };
        assert!(!approved(&chat));
        approve_for_test(&mut chat);
        assert_eq!(consume(&mut chat, true).unwrap(), (100, 10));
        assert!(approved(&chat));
        chat.summary_key = Zeroizing::new("other".into());
        assert!(!approved(&chat));
        approve_for_test(&mut chat);
        assert_eq!(consume(&mut chat, false).unwrap(), (100, 10));
        assert!(!approved(&chat));
    }
}
